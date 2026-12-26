//! Exporting an imported playlist, whose segments each arrive whole, on a mocked clock.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use moq_mux::catalog::{CatalogFormat, Consumer};
use moq_mux::container::{Delay, Frame, flv, fmp4, mkv, ts};

/// Frames a second.
const RATE: u64 = 10;
/// How many segments the playlist lists before the import joins it, and by the time it ends.
const JOINED: u64 = 3;
const SEGMENTS: u64 = 24;

/// How long the playlist's segments run, in frames, and its target duration in seconds. A segment
/// shorter than the target waits ever longer for the next reload, until one brings two.
#[derive(Clone, Copy, Debug)]
struct Shape {
	frames: u64,
	target: u64,
}

const SHAPES: [Shape; 4] = [
	Shape { frames: 20, target: 2 },
	Shape { frames: 40, target: 4 },
	Shape { frames: 15, target: 2 },
	Shape { frames: 50, target: 6 },
];

const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde, 0xad, 0xbe, 0xef];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

#[derive(Clone, Copy, Debug)]
enum Format {
	Ts,
	Flv,
	Mkv,
}

const FORMATS: [Format; 3] = [Format::Ts, Format::Flv, Format::Mkv];

/// An H.264 rendition under the parameter sets above.
fn config() -> hang::catalog::VideoConfig {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		profile: SPS[1],
		constraints: SPS[2],
		level: SPS[3],
		in_band: false,
	});
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(RATE as f64);
	let mut avcc = vec![1, SPS[1], SPS[2], SPS[3], 0xff, 0xe1, 0, SPS.len() as u8];
	avcc.extend_from_slice(SPS);
	avcc.extend_from_slice(&[1, 0, PPS.len() as u8]);
	avcc.extend_from_slice(PPS);
	config.description = Some(avcc.into());
	config
}

/// The byte that fills the slice of frame `index`.
fn mark(index: u64) -> u8 {
	u8::try_from(index % 200).unwrap() + 1
}

/// The mark of each slice in `bytes`, in order.
fn marks(bytes: &[u8]) -> Vec<u8> {
	bytes
		.windows(6)
		.filter(|w| matches!(w[0], 0x65 | 0x41) && w[1] == 0x88 && w[2] != 0 && w[2..].iter().all(|b| *b == w[2]))
		.map(|w| w[2])
		.collect()
}

/// Segment `number`, one GOP of `frames`.
fn segment(number: u64, frames: u64) -> Vec<Frame> {
	let time = |frame: u64| moq_net::Timestamp::from_micros(frame * 1_000_000 / RATE).unwrap();
	(number * frames..(number + 1) * frames)
		.map(|index| {
			let keyframe = index.is_multiple_of(frames);
			let mark = mark(index);
			let kind = if keyframe { 0x65 } else { 0x41 };
			Frame::new(time(index), vec![0, 0, 0, 7, kind, 0x88, mark, mark, mark, mark, 0x80])
				.with_keyframe(keyframe)
				.with_duration(Some(time(1)))
		})
		.collect()
}

/// Write segment `number` to `dir` and list it, as its last frame ends.
fn publish(dir: &Path, muxer: &fmp4::Muxer, number: u64, shape: Shape) {
	// Half-second fragments, so none of them shows how long the segment is.
	let mut bytes = Vec::new();
	for frames in segment(number, shape.frames).chunks(RATE as usize / 2) {
		bytes.extend_from_slice(&muxer.fragment(number as u32, frames, None).unwrap());
	}
	std::fs::write(dir.join(format!("{number}.m4s")), bytes).unwrap();
	let mut playlist = format!(
		"#EXTM3U\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MAP:URI=\"init.mp4\"\n",
		shape.target
	);
	for number in 0..=number {
		playlist.push_str(&format!(
			"#EXTINF:{:.1},\n{number}.m4s\n",
			shape.frames as f64 / RATE as f64
		));
	}
	if number + 1 == SEGMENTS {
		playlist.push_str("#EXT-X-ENDLIST\n");
	}
	std::fs::write(dir.join("media.m3u8"), playlist).unwrap();
}

/// Export `source` to its end, `delay` behind it or sized from its catalog.
async fn export(format: Format, source: moq_mux::Source, delay: Option<Duration>) -> moq_mux::Result<Vec<u8>> {
	let catalog: Consumer = source.catalog(CatalogFormat::Hang).await?;
	let fixed = |delay| Delay::default().with_min(delay).with_max(delay);
	let mut out = Vec::new();
	match format {
		Format::Ts => {
			let mut export = ts::Export::new(source, catalog, delay.unwrap_or_default());
			if delay.is_none() {
				export = export.with_auto_delay();
			}
			while let Some(frame) = export.next().await? {
				out.extend_from_slice(&frame.payload);
			}
		}
		Format::Flv => {
			let export = flv::Export::new(source, catalog);
			let mut export = match delay {
				Some(delay) => export.with_delay(fixed(delay)),
				None => export.with_auto_delay(),
			};
			while let Some(chunk) = export.next().await? {
				out.extend_from_slice(&chunk);
			}
		}
		Format::Mkv => {
			let export = mkv::Export::new(source, catalog);
			let mut export = match delay {
				Some(delay) => export.with_delay(fixed(delay)),
				None => export.with_auto_delay(),
			};
			while let Some(chunk) = export.next().await? {
				out.extend_from_slice(&chunk);
			}
		}
	}
	Ok(out)
}

/// Import a live playlist of `shape`, exporting it as it comes. Returns the slices the
/// export wrote and the jitter the catalog declared.
async fn run(format: Format, shape: Shape, delay: Option<Duration>) -> (moq_mux::Result<Vec<u8>>, Option<Duration>) {
	let dir = tempfile::tempdir().unwrap();
	let path: PathBuf = dir.path().into();
	let muxer = fmp4::Muxer::video(&config()).unwrap();
	std::fs::write(path.join("init.mp4"), muxer.init().unwrap().unwrap()).unwrap();
	for number in 0..JOINED {
		publish(&path, &muxer, number, shape);
	}

	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	tokio::spawn(moq_net::clock::run(driver));
	let route = origin.route("live", Default::default()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let playlist = url::Url::from_file_path(path.join("media.m3u8")).unwrap();
	let config = moq_hls::import::Config::new(playlist);
	let mut import = moq_hls::import::Import::new(broadcast, catalog.clone(), config).unwrap();
	route.announce().unwrap();

	let writer = tokio::spawn(async move {
		for number in JOINED..SEGMENTS {
			kio::clock::sleep(Duration::from_millis(shape.frames * 1000 / RATE)).await;
			publish(&path, &muxer, number, shape);
		}
	});
	let importer = tokio::spawn(async move {
		// Between two segments, so each waits a while to be polled.
		kio::clock::sleep(Duration::from_millis(300)).await;
		import.init().await.unwrap();
		import.run().await.unwrap();
		let finished = import.finish().unwrap();
		// Served until the export is through with it.
		std::future::pending::<()>().await;
		drop(finished);
	});

	let consumer = origin.consume();
	let resolved = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let source = moq_mux::Source::new(consumer, resolved);
	let out = kio::clock::timeout(Duration::from_secs(200), export(format, source, delay))
		.await
		.expect("the export ends with its source");
	let jitter = (catalog.snapshot().video.renditions.values().next()).and_then(|config| config.jitter);
	writer.abort();
	importer.abort();
	(out.map(|out| marks(&out)), jitter)
}

/// Every segment from the one joined on, and all of each.
#[tokio::test(start_paused = true)]
async fn an_auto_delay_carries_every_segment() {
	for format in FORMATS {
		for shape in SHAPES {
			let (out, jitter) = run(format, shape, None).await;
			let out = out.unwrap();
			assert!(jitter.unwrap() >= Duration::from_secs(2 * shape.target), "{jitter:?}");
			let frames = SEGMENTS * shape.frames;
			let first = frames - out.len() as u64;
			assert!(
				first < JOINED * shape.frames && first.is_multiple_of(shape.frames),
				"{format:?}, {shape:?}: {} of {frames} frames",
				out.len()
			);
			let expected: Vec<_> = (first..frames).map(mark).collect();
			assert_eq!(out, expected, "{format:?}, {shape:?}");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_delay_shorter_than_every_segment_fails() {
	for format in FORMATS {
		for shape in SHAPES {
			let (out, _) = run(format, shape, Some(Duration::from_millis(500))).await;
			assert!(
				matches!(out, Err(moq_mux::Error::EmptyTrack { .. })),
				"{format:?}, {shape:?}: {out:?}"
			);
		}
	}
}
