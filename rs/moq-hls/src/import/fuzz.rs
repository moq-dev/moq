//! The HLS importer, reading playlists and media from a source outside the relay: the body of the
//! `playlist` fuzz target (see [`crate::fuzz`]).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::task::Poll;

use super::*;

/// The files an input writes, named by the low three bits of a record's tag.
const NAMES: [&str; 8] = [
	"index.m3u8",
	"video.m3u8",
	"audio.m3u8",
	"media.mp4",
	"init.mp4",
	"0.m4s",
	"1.m4s",
	"2.m4s",
];

/// The tag bit that holds a file back until the second pass.
const SECOND: u8 = 0x80;

/// One file an input writes.
struct File<'a> {
	name: &'static str,
	/// Written before the second pass, replacing any file of the same name.
	second: bool,
	data: &'a [u8],
}

/// Read records until the input runs out: a tag byte, a little-endian `u16` length, and that many
/// bytes.
fn files(mut data: &[u8]) -> Vec<File<'_>> {
	let mut files = Vec::new();
	while let Some((&[tag, low, high], rest)) = data.split_first_chunk::<3>() {
		let (file, rest) = rest.split_at(usize::from(u16::from_le_bytes([low, high])).min(rest.len()));
		data = rest;
		files.push(File {
			name: NAMES[usize::from(tag & 7)],
			second: tag & SECOND != 0,
			data: file,
		});
	}
	files
}

/// The runtime every input's fetches block on.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("a runtime builds")
});

thread_local! {
	/// The files the input importing on this thread wrote, the only ones its fetches may open. A
	/// playlist naming any other path would read the host's files, so the input would replay
	/// differently elsewhere.
	static READABLE: RefCell<Option<Vec<PathBuf>>> = const { RefCell::new(None) };
}

/// Whether a fetch may open `path`: any path, unless this thread is importing an input, and then
/// only a file that input wrote.
pub(super) fn readable(path: &Path) -> bool {
	READABLE.with_borrow(|files| files.as_ref().is_none_or(|files| files.iter().any(|file| file == path)))
}

/// Confines this thread's fetches to the input's own files until dropped.
struct Confined;

impl Confined {
	fn to(dir: &Path) -> Self {
		READABLE.set(Some(NAMES.iter().map(|name| dir.join(name)).collect()));
		Self
	}
}

impl Drop for Confined {
	fn drop(&mut self) {
		READABLE.set(None);
	}
}

/// See [`crate::fuzz::playlist`].
pub(crate) fn playlist(data: &[u8]) -> bool {
	let Some((&selector, data)) = data.split_first() else {
		return false;
	};
	let files = files(data);
	// A fresh directory of the input's own, since the tests replay inputs in parallel.
	let scratch = tempfile::Builder::new()
		.prefix("moq-hls-fuzz-")
		.tempdir()
		.expect("a scratch directory");
	let write = |file: &File| std::fs::write(scratch.path().join(file.name), file.data).expect("a scratch file");
	files.iter().filter(|file| !file.second).for_each(write);
	let _confined = Confined::to(scratch.path());

	let clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START);
	let _entered = clock.enter();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default())
		.expect("a fresh broadcast takes a catalog");
	let mut config = Config::new(Url::from_file_path(scratch.path().join(NAMES[0])).expect("an absolute path"));
	config.cmaf = selector & 1 != 0;
	let mut import = Import::new(broadcast, catalog.clone(), config).expect("a file playlist builds no client");

	let accepted = RUNTIME.block_on(import.init()).is_ok();
	listed(&import, &catalog);
	if !accepted {
		return false;
	}

	// The playlists move on, as a live source's do between refreshes.
	files.iter().filter(|file| file.second).for_each(write);
	let stepped = RUNTIME.block_on(import.step(OnFailure::Warn));
	listed(&import, &catalog);
	if let Ok(StepOutcome { ended: true, .. }) = stepped {
		let _finished = import.finish().expect("an ended import finishes");
	}
	true
}

/// Assert every rendition the catalog lists is a track the broadcast publishes, so the track a
/// subscriber picks from it exists. It may hold no group: a track lists once its config is out, and
/// a source whose init declares a track it never sends ends it empty.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn listed(import: &Import, catalog: &CatalogProducer) {
	let snapshot = catalog.snapshot();
	let broadcast = import.sink.broadcast.consume();
	for name in snapshot
		.video
		.renditions
		.keys()
		.chain(snapshot.audio.renditions.keys())
		.chain(snapshot.text.renditions.keys())
	{
		let published = broadcast
			.track(name)
			.map(|track| track.info().poll_ok(&kio::Waiter::noop()));
		if let Err(err) | Ok(Poll::Ready(Err(err))) = published {
			panic!("the catalog lists {name}, which is not published: {err}");
		}
	}
}

/// The init segment plus `count` media fragments carved out of the fMP4 fixture.
pub(crate) fn fmp4_parts(count: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
	let data = include_bytes!("../../../moq-mux/src/container/fmp4/test_data/bbb.mp4");
	let mut moofs = Vec::new();
	let mut position = 0usize;
	while position + 8 <= data.len() {
		let size = u32::from_be_bytes(data[position..position + 4].try_into().unwrap()) as usize;
		if size < 8 || position + size > data.len() {
			break;
		}
		if &data[position + 4..position + 8] == b"moof" {
			moofs.push(position);
		}
		position += size;
	}
	// `windows(2)` yields one fragment per adjacent moof pair.
	assert!(moofs.len() > count, "fixture has too few fragments for {count}");

	let init = data[..moofs[0]].to_vec();
	let fragments = moofs
		.windows(2)
		.take(count)
		.map(|window| data[window[0]..window[1]].to_vec())
		.collect();
	(init, fragments)
}

/// One record of an input.
fn record(name: &str, second: bool, data: &[u8]) -> Vec<u8> {
	let index = NAMES.iter().position(|known| *known == name).expect("a known name") as u8;
	let tag = index | if second { SECOND } else { 0 };
	[&[tag][..], &(data.len() as u16).to_le_bytes(), data].concat()
}

/// A media playlist of `segments`, each an `(uri, byterange)`, after `map`, ended or not.
fn media(map: &str, segments: &[(&str, Option<String>)], end: bool) -> String {
	let mut playlist = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n{map}\n");
	for (uri, range) in segments {
		playlist.push_str("#EXTINF:1,\n");
		if let Some(range) = range {
			playlist.push_str(&format!("#EXT-X-BYTERANGE:{range}\n"));
		}
		playlist.push_str(&format!("{uri}\n"));
	}
	if end {
		playlist.push_str("#EXT-X-ENDLIST\n");
	}
	playlist
}

/// Live playlists that grow and end on the second pass: one file of byte ranges, separate segment
/// files behind a master playlist, and a separate audio rendition.
pub(crate) fn seeds() -> Vec<Vec<u8>> {
	let (init, fragments) = fmp4_parts(3);

	// The whole recording in one file, its fragments addressed by byte range.
	let mut resource = init.clone();
	let mut ranged = Vec::new();
	for fragment in &fragments {
		ranged.push(("media.mp4", Some(format!("{}@{}", fragment.len(), resource.len()))));
		resource.extend_from_slice(fragment);
	}
	let map = format!("#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"{}@0\"", init.len());
	let ranges = [
		vec![0],
		record("index.m3u8", false, media(&map, &ranged[..2], false).as_bytes()),
		record("media.mp4", false, &resource),
		record("index.m3u8", true, media(&map, &ranged, true).as_bytes()),
	]
	.concat();

	// Each fragment its own file, behind a master playlist.
	let files: Vec<_> = (0..fragments.len()).map(|index| (NAMES[5 + index], None)).collect();
	let map = "#EXT-X-MAP:URI=\"init.mp4\"";
	let segments = [
		record("init.mp4", false, &init),
		record("0.m4s", false, &fragments[0]),
		record("1.m4s", false, &fragments[1]),
		record("2.m4s", false, &fragments[2]),
	]
	.concat();
	let variant =
		"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.4d401f\"\nvideo.m3u8\n";
	let master = [
		vec![1],
		record("index.m3u8", false, variant.as_bytes()),
		record("video.m3u8", false, media(map, &files[..1], false).as_bytes()),
		segments.clone(),
		record("video.m3u8", true, media(map, &files, true).as_bytes()),
	]
	.concat();

	// A separate audio rendition beside the variant.
	let grouped = "#EXTM3U\n\
		#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
		#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\"\nvideo.m3u8\n";
	let audio = [
		vec![0],
		record("index.m3u8", false, grouped.as_bytes()),
		record("video.m3u8", false, media(map, &files[..2], false).as_bytes()),
		record("audio.m3u8", false, media(map, &files[..2], false).as_bytes()),
		segments,
		record("video.m3u8", true, media(map, &files, false).as_bytes()),
	]
	.concat();

	vec![ranges, master, audio]
}

/// Every playlist the seeds write.
#[cfg(test)]
pub(super) fn playlists() -> Vec<Vec<u8>> {
	let playlists = |seed: Vec<u8>| -> Vec<Vec<u8>> {
		let files = files(&seed[1..]).into_iter();
		files
			.filter(|file| file.name.ends_with(".m3u8"))
			.map(|file| file.data.to_vec())
			.collect()
	};
	seeds().into_iter().flat_map(playlists).collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A playlist naming files the input did not write reads none of them, however its URI reaches
	/// them, while the same files written by the input import.
	#[test]
	fn an_input_reads_only_its_own_files() {
		let (init, fragments) = fmp4_parts(1);
		let variant = media("#EXT-X-MAP:URI=\"init.mp4\"", &[("0.m4s", None)], false);
		let files = [
			("video.m3u8", variant.as_bytes()),
			("init.mp4", &init[..]),
			("0.m4s", &fragments[0][..]),
		];
		let outside = tempfile::Builder::new().prefix("moq-hls-fuzz-").tempdir().unwrap();
		for (name, data) in files {
			std::fs::write(outside.path().join(name), data).unwrap();
		}
		let input = |uri: &str| {
			let master = format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"avc1.4d401f\"\n{uri}\n");
			let mut input = [vec![0], record("index.m3u8", false, master.as_bytes())].concat();
			for (name, data) in files {
				input.extend(record(name, false, data));
			}
			input
		};

		assert!(playlist(&input("video.m3u8")), "the input's own files import");
		let dir = outside.path().file_name().unwrap().to_str().unwrap();
		let absolute = Url::from_file_path(outside.path().join("video.m3u8")).unwrap();
		for uri in [
			absolute.to_string(),
			format!("../{dir}/video.m3u8"),
			format!("%2e%2e/{dir}/video.m3u8"),
		] {
			assert!(!playlist(&input(&uri)), "{uri} was read");
		}
	}
}
