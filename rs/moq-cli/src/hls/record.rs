//! Record a broadcast's HLS playlists and segments into a directory as they complete.
//!
//! The layout mirrors the served one without the identity: `master.m3u8`, then
//! `{kind}/{rendition}/media.m3u8` with its `init.{n}.mp4` and `{segment}.m4s` files. Each
//! rendition keeps one continuous media playlist across decoder reconfigurations, so the whole
//! recording stays playable from its master playlist. Its segments are numbered from the first
//! one recorded, so a replacement reading another media track continues the numbering.

use std::collections::{BTreeMap, BTreeSet, VecDeque, btree_map};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use moq_hls::export::{Broadcaster, Kind, Rendition, master, renditions, segments};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// RFC 3986 unreserved characters, safe as both a file name and a URL path segment. Catalog
/// admission refuses the names `.` and `..`, which this leaves as they are.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// fMP4 segments via `EXT-X-MAP` require protocol version 6, and `EXT-X-GAP` version 8.
const VERSION: u32 = 6;
const VERSION_GAP: u32 = 8;

type Key = (Kind, String);

/// A recording in progress, written into its directory as segments complete.
pub struct Recording {
	_lock: DirectoryLock,
	dir: PathBuf,
	slots: BTreeMap<Key, Slot>,
	/// What the master playlist as last written lists.
	master: Vec<Listed>,
}

/// One rendition's playlist, recorded from each catalog identity of it in turn.
struct Slot {
	/// The directory holding the playlist, init, and segment files.
	dir: PathBuf,
	/// The playlist's URI relative to the master playlist.
	uri: String,
	/// The newest identity while one is recording or queued. Released once every identity has
	/// drained, so a removed rendition holds no subscriptions for the rest of the recording.
	rendition: Option<Arc<Rendition>>,
	/// What the master playlist lists, as the newest identity last described it.
	variant: Variant,
	codecs: BTreeSet<String>,
	playlist: Playlist,
	/// The identity being recorded, if its cursor is in flight.
	recording: Option<Identity>,
	/// Replacements whose cursors wait for the current identity to drain, oldest first, each
	/// with the media track it reads.
	queued: VecDeque<(Arc<str>, String, segments::Consumer)>,
	/// How many identities started, which numbers their init files.
	identities: u64,
	/// The last segment recorded, by any identity.
	last: Option<Last>,
}

/// What the master playlist lists of a slot that can change.
#[derive(PartialEq)]
struct Listed {
	variant: Variant,
	/// Codecs are only ever added.
	codecs: usize,
}

/// A rendition's master playlist attributes.
#[derive(Clone, PartialEq)]
struct Variant {
	bandwidth: u64,
	width: Option<u32>,
	height: Option<u32>,
	autoselect: bool,
	codec: String,
	lang: Option<String>,
	label: Option<String>,
	caption: bool,
}

impl Variant {
	fn of(rendition: &Rendition) -> Self {
		Self {
			bandwidth: rendition.bandwidth(),
			width: rendition.width,
			height: rendition.height,
			autoselect: rendition.autoselect(),
			codec: rendition.codec.clone(),
			lang: rendition.lang(),
			label: rendition.label(),
			caption: rendition.caption(),
		}
	}
}

/// The progress of one identity's cursor.
struct Identity {
	codec: String,
	/// Numbers its init file, `init.{index}.mp4`.
	index: u64,
	/// The init file name, once written.
	init: Option<String>,
	/// The media track its segments come from.
	track: Arc<str>,
	/// The last segment the previous identity recorded, which this one must continue.
	after: Option<Last>,
	/// It yielded the segment `after` names, so its next one directly follows.
	overlapped: bool,
	/// It recorded a segment.
	started: bool,
}

/// The source of the last segment recorded.
#[derive(Clone)]
struct Last {
	track: Arc<str>,
	segment: u64,
	discontinuity: u64,
}

/// What a recording does with an identity's next segment.
#[derive(Debug, PartialEq, Eq)]
enum Admit {
	/// The previous identity recorded it already.
	Discard,
	/// Record it, switching from the previous identity first when `transition`.
	Record { transition: bool },
}

impl Identity {
	/// Admit the next segment. Every track numbers its segments on the broadcast's grid, so a
	/// replacement's numbers name the same spans as its predecessor's, and those it repeats, since
	/// its cursor can start at the oldest row retained, are discarded. On the same track numbers
	/// only increase within a broadcaster run, so a repeated number with a newer discontinuity is a
	/// source reset, and a jump past the next number is a gap nothing recorded. Another track may
	/// start a few slots later, since it lists only the segments it saw start.
	fn admit(&mut self, segment: u64, discontinuity: u64) -> anyhow::Result<Admit> {
		let Some(after) = self.after.as_ref().filter(|_| !self.started) else {
			self.started = true;
			return Ok(Admit::Record { transition: false });
		};
		if segment <= after.segment {
			anyhow::ensure!(
				after.track != self.track || discontinuity <= after.discontinuity,
				"the source restarted its timeline at segment {segment}"
			);
			self.overlapped |= segment == after.segment;
			return Ok(Admit::Discard);
		}
		if after.track == self.track {
			anyhow::ensure!(
				self.overlapped || segment == after.segment + 1,
				"missed segments {} to {}",
				after.segment + 1,
				segment - 1
			);
		}
		self.started = true;
		Ok(Admit::Record { transition: true })
	}
}

/// A cursor read to make: the next segment of the rendition `key`, and its init with it while
/// the identity has none written yet.
struct Read {
	key: Key,
	cursor: segments::Consumer,
	init: bool,
}

/// A cursor read, handed back with the cursor that made it.
struct Step {
	key: Key,
	cursor: segments::Consumer,
	result: moq_hls::Result<Option<(segments::Segment, Option<Bytes>)>>,
}

async fn advance(read: Read) -> Step {
	let Read { key, mut cursor, init } = read;
	let result: moq_hls::Result<_> = async {
		let Some(segment) = cursor.next().await? else {
			return Ok(None);
		};
		let init = if init && segment.media.is_some() {
			cursor.init().await?
		} else {
			None
		};
		Ok(Some((segment, init)))
	}
	.await;
	Step { key, cursor, result }
}

/// Hold the OS lock until the recorder drops. A crash can leave an empty file behind.
struct DirectoryLock {
	path: PathBuf,
	_file: Option<std::fs::File>,
}

impl DirectoryLock {
	fn acquire(dir: &Path) -> anyhow::Result<Self> {
		let path = dir.join(".lock");
		let check_empty = || -> anyhow::Result<()> {
			for entry in std::fs::read_dir(dir)? {
				let entry = entry?;
				anyhow::ensure!(
					entry.path() == path && entry.file_type()?.is_file() && entry.metadata()?.len() == 0,
					"refusing to record into {}: the directory is not empty",
					dir.display()
				);
			}
			Ok(())
		};
		check_empty()?;
		let mut options = std::fs::File::options();
		options.create(true).truncate(false).read(true).write(true);
		// Deny deletion by a previous recorder between closing its handle and removing the file.
		#[cfg(windows)]
		std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
		let file = options.open(&path)?;
		file.try_lock()?;
		// A previous owner may have unlinked our open file before we acquired its lock.
		#[cfg(unix)]
		anyhow::ensure!(
			same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(&path)?,
			"the recording lock changed"
		);
		let lock = Self {
			path: path.clone(),
			_file: Some(file),
		};
		check_empty()?;
		Ok(lock)
	}
}

impl Drop for DirectoryLock {
	fn drop(&mut self) {
		#[cfg(windows)]
		drop(self._file.take());
		let _ = std::fs::remove_file(&self.path);
	}
}

impl Recording {
	/// Record into `dir`, creating it, and refusing one that holds anything already.
	pub fn create(dir: PathBuf) -> anyhow::Result<Self> {
		std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
		Ok(Self {
			_lock: DirectoryLock::acquire(&dir).with_context(|| format!("failed to reserve {}", dir.display()))?,
			dir,
			slots: BTreeMap::new(),
			master: Vec::new(),
		})
	}

	/// Record `broadcaster` until it finishes, failing if the recording ends abruptly or misses
	/// a segment. Only a complete recording ends its playlists with `EXT-X-ENDLIST`.
	pub async fn run(mut self, broadcaster: &Broadcaster) -> anyhow::Result<()> {
		let mut changes = broadcaster.renditions();
		let mut steps = FuturesUnordered::new();
		let mut listing = true;
		loop {
			tokio::select! {
				change = changes.next(), if listing => match change.context("recording failed")? {
					Some(renditions::Event::Added(rendition)) => steps.extend(self.add(rendition)?.map(advance)),
					// A removed identity's cursor drains and ends on its own.
					Some(_) => {}
					None => listing = false,
				},
				Some(step) = steps.next() => steps.extend(self.step(step).await?.map(advance)),
				else => break,
			}
		}
		self.finish().await
	}

	/// Start recording a new identity of a rendition, or queue it behind the one recording.
	fn add(&mut self, rendition: Arc<Rendition>) -> anyhow::Result<Option<Read>> {
		let key = (rendition.kind, rendition.name.clone());
		// Subscribe now: the cursor starts at the oldest row retained when it is created.
		let cursor = rendition.segments();
		let track = Arc::from(rendition.track());
		let slot = match self.slots.entry(key.clone()) {
			btree_map::Entry::Occupied(entry) => entry.into_mut(),
			btree_map::Entry::Vacant(entry) => {
				let name = utf8_percent_encode(&rendition.name, PATH_SEGMENT).to_string();
				let dir = self.dir.join(rendition.kind.as_str()).join(&name);
				create_slot_dir(&dir)?;
				entry.insert(Slot {
					dir,
					uri: format!(
						"{}/{}/media.m3u8",
						rendition.kind.as_str(),
						utf8_percent_encode(&name, PATH_SEGMENT)
					),
					rendition: None,
					variant: Variant::of(&rendition),
					codecs: BTreeSet::new(),
					playlist: Playlist::new(rendition.target_duration(), rendition.kind == Kind::Text),
					recording: None,
					queued: VecDeque::new(),
					identities: 0,
					last: None,
				})
			}
		};
		// A reconfigure keeps the exporter's target, but a rendition removed and re-added derives
		// its own, while the recording's header can't change: the exporter judges overruns
		// against a target this playlist doesn't carry.
		if rendition.target_duration() != slot.playlist.target {
			tracing::warn!(
				kind = rendition.kind.as_str(),
				rendition = %rendition.name,
				served = rendition.target_duration(),
				recorded = slot.playlist.target,
				"rendition returned with another HLS target duration; the recording keeps its own"
			);
		}
		slot.queued.push_back((track, rendition.codec.clone(), cursor));
		slot.rendition = Some(rendition);
		Ok(match slot.recording {
			Some(_) => None,
			None => slot.begin(key),
		})
	}

	/// Record what one cursor read, returning its next read.
	async fn step(&mut self, step: Step) -> anyhow::Result<Option<Read>> {
		let Step { key, cursor, result } = step;
		let (kind, name) = (key.0.as_str(), &key.1);
		let failed = || format!("failed to record {kind} rendition {name}");
		let read = result.with_context(failed)?;
		let slot = self.slots.get_mut(&key).expect("a cursor's slot outlives it");

		let Some((segment, init)) = read else {
			// This identity drained: its replacement, if any, continues the playlist.
			slot.recording = None;
			let next = slot.begin(key);
			if next.is_none()
				&& let Some(rendition) = slot.rendition.take()
			{
				slot.variant = Variant::of(&rendition);
			}
			return Ok(next);
		};

		let identity = slot.recording.as_mut().expect("a cursor in flight is recording");
		let first = !identity.started;
		match identity
			.admit(segment.segment, segment.discontinuity)
			.with_context(failed)?
		{
			Admit::Discard => {
				let init = identity.init.is_none();
				return Ok(Some(Read { key, cursor, init }));
			}
			Admit::Record { transition: false } => {}
			Admit::Record { transition: true } => slot.playlist.transition(),
		}

		if first {
			slot.codecs.insert(identity.codec.clone());
		}
		let number = slot.playlist.next(segment.segment);
		let mut map = None;
		if let Some(media) = &segment.media {
			if key.0 == Kind::Text {
				write(&slot.dir.join(format!("{number}.vtt")), media).await?;
			} else {
				if identity.init.is_none() {
					let init = init.with_context(|| format!("{kind} rendition {name} has no init segment"))?;
					let file = format!("init.{}.mp4", identity.index);
					write(&slot.dir.join(&file), &init).await?;
					identity.init = Some(file.clone());
					map = Some(file);
				}
				write(&slot.dir.join(format!("{number}.m4s")), media).await?;
			}
		}
		let init = identity.init.is_none() && key.0 != Kind::Text;
		slot.last = Some(Last {
			track: identity.track.clone(),
			segment: segment.segment,
			discontinuity: segment.discontinuity,
		});
		slot.playlist.push(Entry {
			segment: number,
			duration: segment.duration,
			gap: segment.media.is_none(),
			discontinuity: segment.discontinuity,
			program_date_time: segment.program_date_time,
			map,
		});

		self.flush().await?;
		Ok(Some(Read { key, cursor, init }))
	}

	/// Write every playlist that changed, then the master playlist if its listing did.
	async fn flush(&mut self) -> anyhow::Result<()> {
		for slot in self.slots.values_mut() {
			slot.playlist.flush(&slot.dir).await?;
		}
		// Slots are only ever added, so an equal listing is of the same ones.
		let listed = self.written().map(|(_, slot)| Listed {
			variant: slot.variant(),
			codecs: slot.codecs.len(),
		});
		let listed: Vec<_> = listed.collect();
		if self.master != listed {
			write(&self.dir.join("master.m3u8"), self.render_master()?.as_bytes()).await?;
			self.master = listed;
		}
		Ok(())
	}

	/// The renditions with a media playlist written, which the master playlist lists.
	fn written(&self) -> impl Iterator<Item = (&Key, &Slot)> {
		self.slots.iter().filter(|(_, slot)| slot.playlist.written.is_some())
	}

	/// The master playlist over every rendition with a media playlist written.
	fn render_master(&self) -> anyhow::Result<String> {
		let mut video = Vec::new();
		let mut audio = Vec::new();
		let mut subtitles = Vec::new();
		for ((kind, name), slot) in self.written() {
			let variant = slot.variant();
			let codec = slot.codecs.iter().map(String::as_str).collect::<Vec<_>>().join(",");
			match kind {
				Kind::Video => video.push(
					master::VideoVariant::new(&slot.uri, variant.bandwidth, codec)
						.with_resolution(variant.width, variant.height),
				),
				Kind::Audio => audio.push(
					master::AudioVariant::new(name, &slot.uri, variant.bandwidth, codec)
						.with_autoselect(variant.autoselect)
						.with_lang(variant.lang),
				),
				Kind::Text => subtitles.push(
					master::TextVariant::new(variant.label.unwrap_or_else(|| name.clone()), &slot.uri)
						.with_lang(variant.lang)
						.with_autoselect(variant.autoselect)
						.with_caption(variant.caption),
				),
				_ => anyhow::bail!("cannot record {} rendition {name}", kind.as_str()),
			}
		}
		Ok(master::render(
			master::Playlist::new(&video, &audio).with_subtitles(&subtitles),
		))
	}

	/// End every playlist with `EXT-X-ENDLIST`: the broadcast finished and every cursor drained.
	async fn finish(mut self) -> anyhow::Result<()> {
		self.flush().await?;
		anyhow::ensure!(
			self.slots.values().any(|slot| slot.playlist.written.is_some()),
			"the broadcast finished before recording a segment"
		);
		for slot in self.slots.values() {
			if slot.playlist.written.is_some() {
				append(&slot.dir.join("media.m3u8"), "#EXT-X-ENDLIST\n").await?;
			}
		}
		tracing::info!(dir = %self.dir.display(), "HLS recording complete");
		Ok(())
	}
}

impl Slot {
	/// Its attributes now, or as the last identity left them.
	fn variant(&self) -> Variant {
		match &self.rendition {
			Some(rendition) => Variant::of(rendition),
			None => self.variant.clone(),
		}
	}

	/// Start recording the next queued identity of `key`, continuing after the last segment
	/// recorded.
	fn begin(&mut self, key: Key) -> Option<Read> {
		let (track, codec, cursor) = self.queued.pop_front()?;
		self.recording = Some(Identity {
			index: self.identities,
			codec,
			init: None,
			track,
			after: self.last.clone(),
			overlapped: false,
			started: false,
		});
		self.identities += 1;
		Some(Read {
			key,
			cursor,
			init: true,
		})
	}
}

/// A media playlist, appended to as segments are recorded and rewritten whole only when a line
/// already written changes.
#[derive(Default)]
struct Playlist {
	pending: String,
	last: Option<Previous>,
	/// Whether this playlist contains WebVTT text segments rather than CMAF media.
	text: bool,
	/// The highest `EXT-X-VERSION` the entries need.
	version: u32,
	/// `EXT-X-TARGETDURATION`, in whole seconds: the first identity's, which the exporter serves
	/// too, kept through reconfigurations so the header never changes (RFC 8216 6.2.1).
	target: u64,
	/// Protocol version on disk.
	written: Option<u32>,
	/// Added to each entry's source sequence, so a switch to another identity is a discontinuity
	/// past the last entry whatever that identity's own sequence starts at.
	offset: u64,
	/// The next entry comes from another identity.
	switching: bool,
}

struct Previous {
	covered: bool,
	segment: u64,
	discontinuity: u64,
	/// The wall clock a player derives for the next segment.
	derived: Option<kio::clock::Wall>,
}

struct Entry {
	/// The recording's number for the segment, which names its file.
	segment: u64,
	duration: Duration,
	gap: bool,
	/// The rendition's discontinuity sequence for the segment; the playlist adds its offset.
	discontinuity: u64,
	/// Written on the first entry, after each discontinuity, and wherever the entry before's plus
	/// its duration doesn't give it.
	program_date_time: Option<kio::clock::Wall>,
	/// The init file the identity's first media segment maps.
	map: Option<String>,
}

impl Playlist {
	/// A playlist whose `EXT-X-TARGETDURATION` is `target` seconds.
	fn new(target: u64, text: bool) -> Self {
		Self {
			target,
			text,
			..Default::default()
		}
	}

	/// The number of the next entry: the source's for the first, then consecutive.
	fn next(&self, source: u64) -> u64 {
		self.last.as_ref().map_or(source, |last| last.segment + 1)
	}

	/// Append `entry`.
	///
	/// RFC 8216 4.3.3.1 requires every EXTINF, rounded to the nearest second, to fit the target
	/// duration. An entry past it is listed anyway, as the exporter lists it (and warns): refusing
	/// it loses content, and raising the target would rewrite a header players already read.
	fn push(&mut self, mut entry: Entry) {
		self.version = self.version.max(if entry.gap {
			VERSION_GAP
		} else if self.text {
			3
		} else {
			VERSION
		});
		if std::mem::take(&mut self.switching)
			&& let Some(last) = self.last.as_ref()
		{
			self.offset = (last.discontinuity + 1).saturating_sub(entry.discontinuity);
		}
		entry.discontinuity += self.offset;
		use std::fmt::Write;
		let out = &mut self.pending;
		let discontinuity = entry.discontinuity;
		if let Some(last) = &self.last {
			// A skipped discontinuity still counts, so playlists starting anywhere agree.
			for _ in last.discontinuity..discontinuity {
				out.push_str("#EXT-X-DISCONTINUITY\n");
			}
		} else {
			writeln!(
				out,
				"#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}",
				self.target, entry.segment
			)
			.unwrap();
			if discontinuity > 0 {
				writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{discontinuity}").unwrap();
			}
		}
		if let Some(map) = entry.map {
			writeln!(out, "#EXT-X-MAP:URI=\"{map}\"").unwrap();
		}
		if let Some(pdt) = entry.program_date_time
			&& self
				.last
				.as_ref()
				.is_none_or(|last| last.discontinuity != discontinuity || last.derived != Some(pdt))
		{
			writeln!(
				out,
				"#EXT-X-PROGRAM-DATE-TIME:{}",
				humantime::format_rfc3339_millis(pdt.into())
			)
			.unwrap();
		}
		if entry.gap {
			out.push_str("#EXT-X-GAP\n");
		}
		let extension = if self.text { "vtt" } else { "m4s" };
		writeln!(
			out,
			"#EXTINF:{:.5},\n{}.{}",
			entry.duration.as_secs_f64(),
			entry.segment,
			extension
		)
		.unwrap();
		self.last = Some(Previous {
			covered: entry.gap && entry.duration.is_zero(),
			segment: entry.segment,
			discontinuity,
			// Past `Wall`'s range, the next segment restates its own.
			derived: entry.program_date_time.and_then(|pdt| pdt.checked_add(entry.duration)),
		});
	}

	/// The next entry comes from a reconfigured identity, under a new init: a discontinuity.
	fn transition(&mut self) {
		self.switching = true;
	}

	async fn flush(&mut self, dir: &Path) -> anyhow::Result<()> {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		// Keep a covered slot numbered, but never offer it as the live edge to hls.js.
		if self.pending.is_empty() || self.last.as_ref().is_some_and(|last| last.covered) {
			return Ok(());
		}
		let path = dir.join("media.m3u8");
		let prefix = |version| format!("#EXTM3U\n#EXT-X-VERSION:{version}\n");
		match self.written {
			None => write(&path, (prefix(self.version) + &self.pending).as_bytes()).await?,
			Some(version) if version == self.version => append(&path, &self.pending).await?,
			Some(version) => {
				// Only the first gap changes an existing header. Stream everything after the version.
				let partial = dir.join("media.m3u8.partial");
				let mut source = tokio::fs::File::open(&path).await?;
				let old = prefix(version);
				let mut actual = vec![0; old.len()];
				source.read_exact(&mut actual).await?;
				anyhow::ensure!(actual == old.as_bytes(), "unexpected header in {}", path.display());
				let mut dest = tokio::fs::File::create(&partial).await?;
				dest.write_all(prefix(self.version).as_bytes()).await?;
				tokio::io::copy(&mut source, &mut dest).await?;
				dest.write_all(self.pending.as_bytes()).await?;
				dest.flush().await?;
				drop((source, dest));
				tokio::fs::rename(partial, path).await?;
			}
		}
		self.written = Some(self.version);
		self.pending.clear();
		Ok(())
	}
}

/// Create a rendition's directory, refusing one that already exists.
///
/// Rendition names are case-sensitive, but a filesystem may fold case or trailing dots, so two
/// renditions can name one directory. The recording starts in an empty directory, so an
/// existing one is another rendition's.
fn create_slot_dir(dir: &Path) -> anyhow::Result<()> {
	let parent = dir.parent().expect("a rendition directory has a kind directory");
	std::fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
	match std::fs::create_dir(dir) {
		Ok(()) => Ok(()),
		Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
			"refusing to record into {}: another rendition already records there",
			dir.display()
		),
		Err(err) => Err(err).with_context(|| format!("failed to create {}", dir.display())),
	}
}

/// Replace `path` with `contents` in one step, so a reader never sees a partial file.
async fn write(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
	if let Some(parent) = path.parent() {
		tokio::fs::create_dir_all(parent)
			.await
			.with_context(|| format!("failed to create {}", parent.display()))?;
	}
	let mut partial = path.as_os_str().to_owned();
	partial.push(".partial");
	tokio::fs::write(&partial, contents)
		.await
		.with_context(|| format!("failed to write {}", path.display()))?;
	tokio::fs::rename(&partial, path)
		.await
		.with_context(|| format!("failed to write {}", path.display()))
}

async fn append(path: &Path, contents: &str) -> anyhow::Result<()> {
	use tokio::io::AsyncWriteExt;
	let mut file = tokio::fs::OpenOptions::new()
		.append(true)
		.open(path)
		.await
		.with_context(|| format!("failed to open {}", path.display()))?;
	// A tokio file writes in the background until flushed, which would race the next rewrite.
	let written = async {
		file.write_all(contents.as_bytes()).await?;
		file.flush().await
	};
	written
		.await
		.with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod test;
