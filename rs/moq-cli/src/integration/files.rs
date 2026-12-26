//! `import raw --video-file --audio-file` into `play --output-video --output-audio`, with no
//! device on either side: the publisher paces a Y4M and a WAV file through the software H.264
//! and Opus encoders, and the player writes what it presents back to files with its metrics.
//!
//! Run both directly, the player dialing the publisher's listener, and through a relay.
#![cfg(all(unix, any(feature = "openh264", feature = "kodecs-h264-encode")))]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::{wav, y4m};

const TIMEOUT: Duration = Duration::from_secs(60);
const WIDTH: u32 = 128;
const HEIGHT: u32 = 72;
const FPS: u32 = 30;
/// Two seconds of each, so playback has a sustained tone after startup.
const FRAMES: u64 = 2 * FPS as u64;
const SAMPLES: u64 = FRAMES * wav::SAMPLE_RATE as u64 / FPS as u64;
/// Existing playout bounds that absorb a bounded scheduler stall without changing the timeout.
const PLAYBACK_DELAY: &str = "2s";
const PLAYBACK_STRETCH: &str = "2s";

/// A `moq` with none of the test harness's or the developer's settings.
fn moq(log: &str) -> tokio::process::Command {
	let mut command = super::moq();
	command
		.env("RUST_LOG", log)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped());
	command
}

/// The side of each square that stamps one bit of a picture's index across its top.
const BIT: usize = 16;
/// Bits in the stamp: as many squares as fit across the picture.
const BITS: usize = WIDTH as usize / BIT;

/// Stamp `index` across the top of a luma plane, one black or white square per bit, so it
/// survives an encoder's quantization where a small brightness step would not.
fn stamp(luma: &mut [u8], index: u64) {
	for bit in 0..BITS {
		let value = if (index >> bit) & 1 == 1 { 235 } else { 16 };
		for y in 0..BIT {
			let row = y * WIDTH as usize + bit * BIT;
			luma[row..row + BIT].fill(value);
		}
	}
}

/// Read back the index [`stamp`] wrote, from each square's mean brightness.
fn stamped(luma: &[u8]) -> u64 {
	(0..BITS)
		.filter(|bit| {
			let sum: usize = (0..BIT)
				.flat_map(|y| &luma[y * WIDTH as usize + bit * BIT..][..BIT])
				.map(|&value| usize::from(value))
				.sum();
			sum / (BIT * BIT) >= 128
		})
		.map(|bit| 1 << bit)
		.sum()
}

/// Write the inputs: pictures stamped with their index over a scrolling gradient, and a
/// 440 Hz tone.
fn inputs(directory: &Path) -> (PathBuf, PathBuf) {
	let video = directory.join("in.y4m");
	let mut writer = y4m::Writer::new(
		std::io::BufWriter::new(std::fs::File::create(&video).unwrap()),
		moq_video::FrameRate::new(FPS, 1).unwrap(),
	);
	let size = moq_video::Size::new(WIDTH, HEIGHT);
	let luma = (WIDTH * HEIGHT) as usize;
	for index in 0..FRAMES {
		let mut data = vec![128; luma + luma / 2];
		// A diagonal gradient that scrolls, so every picture differs.
		for y in 0..HEIGHT as usize {
			for x in 0..WIDTH as usize {
				data[y * WIDTH as usize + x] = ((x + y + index as usize * 4) % 256) as u8;
			}
		}
		stamp(&mut data[..luma], index);
		writer.write(&moq_video::I420::new(size, data).unwrap()).unwrap();
	}
	writer.finish().unwrap();

	let audio = directory.join("in.wav");
	let mut writer = wav::Writer::new(std::fs::File::create(&audio).unwrap(), 2).unwrap();
	let tone: Vec<f32> = (0..SAMPLES)
		.flat_map(|n| {
			let sample = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / wav::SAMPLE_RATE as f32).sin();
			[sample, sample]
		})
		.collect();
	writer.write(&tone).unwrap();
	writer.finish().unwrap();
	(video, audio)
}

/// Collect a child's stderr until it closes, for the failure message and the encoder log.
fn stderr(child: &mut tokio::process::Child) -> tokio::task::JoinHandle<String> {
	let mut stderr = BufReader::new(child.stderr.take().unwrap());
	tokio::spawn(async move {
		let mut output = String::new();
		stderr.read_to_string(&mut output).await.unwrap();
		output
	})
}

/// Wait for `child` to exit successfully, returning its stderr.
async fn exits(what: &str, mut child: tokio::process::Child, output: tokio::task::JoinHandle<String>) -> String {
	let status = kio::clock::timeout(TIMEOUT, child.wait())
		.await
		.unwrap_or_else(|_| panic!("{what} never exited"))
		.unwrap();
	let output = output.await.unwrap();
	assert!(status.success(), "{what} exited with {status}: {output}");
	output
}

/// Play back what `publisher` publishes, dialing with `connection`, and check what the player
/// wrote. `transport` is the session transport the manifest should report, and `layout` the
/// channels asked of the audio file.
async fn round_trip(
	directory: &Path,
	publisher: tokio::process::Child,
	published: tokio::task::JoinHandle<String>,
	connection: &[String],
	transport: &str,
	layout: moq_audio::Layout,
	broadcast: &str,
) {
	let context = format!("{transport} combined");
	let (video, audio, metrics) = (
		directory.join("out.y4m"),
		directory.join("out.wav"),
		directory.join("out.ndjson"),
	);
	let mut player = moq("warn")
		.args(connection)
		.args([
			"--broadcast",
			broadcast,
			"play",
			"--delay",
			PLAYBACK_DELAY,
			"--stretch",
			PLAYBACK_STRETCH,
			"--output-video",
		])
		.arg(&video)
		.arg("--output-audio")
		.arg(&audio)
		// Stereo is the default.
		.args((layout == moq_audio::Layout::Mono).then_some("--output-audio-channels=mono"))
		.arg("--metrics")
		.arg(&metrics)
		.spawn()
		.unwrap();
	let played = stderr(&mut player);
	exits(&format!("the {context} player"), player, played).await;
	// The player samples the connected transport when it writes the final
	// manifest. Only now can the listening publisher leave its linger.
	let pid = publisher.id().expect("publisher still serving") as libc::pid_t;
	// SAFETY: our child has not been reaped, so its PID cannot have been reused.
	assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
	let published = exits(&format!("the {context} publisher"), publisher, published).await;
	// openh264 or kodecs-h264, depending on which software encoder feature is enabled. The log may
	// be colored, so match the line's words rather than its field syntax.
	let encoder = published
		.lines()
		.find(|line| line.contains("encoding the video file"))
		.unwrap_or_else(|| panic!("{context}: the video encoder never opened: {published}"));
	assert!(
		encoder.contains("\"kodecs-h264\"") || encoder.contains("\"openh264\""),
		"{context}: not the software encoder: {encoder}"
	);

	// Every picture is one the publisher sent, at its size.
	let mut reader = y4m::Reader::new(std::io::BufReader::new(
		std::fs::File::open(&video).unwrap_or_else(|err| panic!("{context}: video {video:?}: {err}")),
	))
	.unwrap();
	assert_eq!(reader.header().size, moq_video::Size::new(WIDTH, HEIGHT), "{context}");
	assert_eq!(
		reader.header().framerate,
		moq_video::FrameRate::new(FPS, 1).unwrap(),
		"{context}"
	);
	// Which source picture each written one is, read back from its stamp.
	let mut indices = Vec::new();
	while let Some(picture) = reader.next().unwrap() {
		indices.push(stamped(picture.data()));
	}
	let pictures = indices.len() as u64;
	assert!(
		indices.is_sorted_by(|a, b| a < b),
		"{context}: pictures out of order: {indices:?}"
	);
	// Ending drains what the player still held, so the clip's last picture is written.
	assert_eq!(
		indices.last(),
		Some(&(FRAMES - 1)),
		"{context}: the tail was cut: {indices:?}"
	);
	// The player presents the newest picture due and skips any it passed, as when the first
	// two decode before it looks, so a few may be missing, as a screen would miss them.
	assert!((1..=FRAMES).contains(&pictures), "{context}: {pictures} pictures");

	let (samples, _) = audio_samples(&audio, layout, &context);

	// One frame line per picture, in presentation order, then the manifest.
	let metrics = std::fs::read_to_string(&metrics).unwrap();
	let lines: Vec<serde_json::Value> = metrics
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let (manifest, frames) = lines.split_last().expect("no metrics");
	assert_eq!(frames.len() as u64, pictures, "{context}");
	let mut last = None;
	let mut presented = 0;
	for (index, frame) in frames.iter().enumerate() {
		assert_eq!(frame["type"], "frame", "{context}");
		assert_eq!(frame["index"], index as u64, "{context}");
		let pts = frame["pts"].as_u64().unwrap();
		assert!(
			last.is_none_or(|last| pts > last),
			"{context}: PTS {pts} after {last:?}"
		);
		last = Some(pts);
		let at = frame["at"].as_u64().unwrap();
		assert!(at >= presented, "{context}: presented at {at} after {presented}");
		presented = at;
	}
	assert_eq!(manifest["type"], "manifest", "{context}: {manifest}");
	assert_eq!(manifest["transport"], transport, "{context}: {manifest}");
	assert!(manifest["version"].is_string(), "{context}: {manifest}");
	// A relay names itself ahead of the library.
	assert!(
		manifest["peer_implementation"]
			.as_str()
			.is_some_and(|peer| peer.ends_with(moq_net::IMPLEMENTATION)),
		"{context}: {manifest}"
	);
	assert!(manifest["clock"].is_u64(), "{context}: {manifest}");
	assert_eq!(manifest["video"]["frames"], pictures, "{context}: {manifest}");
	assert!(
		manifest["video"]["codec"].as_str().unwrap().starts_with("avc"),
		"{context}: {manifest}"
	);
	assert!(manifest["video"]["decoder"].is_string(), "{context}: {manifest}");
	assert!(manifest["video"]["rendition"].is_string(), "{context}: {manifest}");
	assert_eq!(manifest["audio"]["codec"], "opus", "{context}: {manifest}");
	assert!(manifest["audio"]["decoder"].is_string(), "{context}: {manifest}");
	assert_eq!(manifest["audio"]["frames"], samples, "{context}: {manifest}");
	assert_eq!(
		manifest["audio"]["sample_rate"],
		wav::SAMPLE_RATE,
		"{context}: {manifest}"
	);
	assert_eq!(
		manifest["audio"]["channels"],
		layout.channels(),
		"{context}: {manifest}"
	);
	for count in ["at", "skips", "trimmed", "underruns", "accelerated"] {
		assert!(manifest["audio"][count].is_u64(), "{context}: no {count}: {manifest}");
	}
}

/// Check the sample count and strict loudness invariant shared by A/V and audio-only players.
fn audio_samples(path: &Path, layout: moq_audio::Layout, medium: &str) -> (u64, i16) {
	let mut reader = wav::Reader::new(std::fs::File::open(path).unwrap()).unwrap();
	assert_eq!(reader.header().layout, layout, "{medium}: wrong WAV layout");
	let mut samples = 0u64;
	let mut loudest = 0i16;
	while let Some(block) = reader.next(4800).unwrap() {
		samples += (block.len() / reader.header().frame_len()) as u64;
		for sample in block.as_chunks::<2>().0 {
			loudest = loudest.max(i16::from_le_bytes(*sample).saturating_abs());
		}
	}
	assert!(
		samples >= SAMPLES,
		"{medium}: {samples} sample frames, short of the {SAMPLES} sent"
	);
	// This is deliberately strict. A silent path has loudest == 0 and must fail here.
	assert!(loudest > i16::MAX / 8, "{medium}: the audio peaks at {loudest}");
	(samples, loudest)
}

/// Play an audio-only publisher. It has exactly one demanded track, so video scheduling cannot
/// race the audio check.
async fn round_trip_audio(
	directory: &Path,
	publisher: tokio::process::Child,
	published: tokio::task::JoinHandle<String>,
	connection: &[String],
	transport: &str,
	layout: moq_audio::Layout,
	broadcast: &str,
) {
	let context = format!("{transport} audio");
	let (audio, metrics) = (directory.join("out.wav"), directory.join("out.ndjson"));
	let mut player = moq("warn")
		.args(connection)
		.args([
			"--broadcast",
			broadcast,
			"play",
			"--video",
			"off",
			"--delay",
			PLAYBACK_DELAY,
			"--stretch",
			PLAYBACK_STRETCH,
			"--output-audio",
		])
		.arg(&audio)
		.args((layout == moq_audio::Layout::Mono).then_some("--output-audio-channels=mono"))
		.arg("--metrics")
		.arg(&metrics)
		.spawn()
		.unwrap();
	let played = stderr(&mut player);
	exits(&format!("the {context} player"), player, played).await;
	let pid = publisher.id().expect("publisher still serving") as libc::pid_t;
	// SAFETY: the child has not been reaped, so its PID cannot have been reused.
	assert_eq!(
		unsafe { libc::kill(pid, libc::SIGTERM) },
		0,
		"{context}: stopping publisher"
	);
	let _published = exits(&format!("the {context} publisher"), publisher, published).await;
	let (samples, _) = audio_samples(&audio, layout, &context);

	let lines: Vec<serde_json::Value> = std::fs::read_to_string(&metrics)
		.unwrap()
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let (manifest, frames) = lines.split_last().expect("no metrics");
	assert!(frames.is_empty(), "{context}: audio-only player wrote video frames");
	assert_eq!(manifest["type"], "manifest", "{context}: {manifest}");
	assert_eq!(manifest["transport"], transport, "{context}: {manifest}");
	assert!(manifest["version"].is_string(), "{context}: {manifest}");
	assert!(
		manifest["peer_implementation"]
			.as_str()
			.is_some_and(|peer| peer.ends_with(moq_net::IMPLEMENTATION)),
		"{context}: {manifest}"
	);
	assert!(manifest["clock"].is_u64(), "{context}: {manifest}");
	assert!(manifest["video"].is_null(), "{context}: unexpected video: {manifest}");
	assert_eq!(manifest["audio"]["codec"], "opus", "{context}: {manifest}");
	assert!(manifest["audio"]["decoder"].is_string(), "{context}: {manifest}");
	assert_eq!(manifest["audio"]["frames"], samples, "{context}: {manifest}");
	assert_eq!(
		manifest["audio"]["sample_rate"],
		wav::SAMPLE_RATE,
		"{context}: {manifest}"
	);
	assert_eq!(
		manifest["audio"]["channels"],
		layout.channels(),
		"{context}: {manifest}"
	);
}

/// Start once watched and serve the finished files through the player's time budget.
fn raw(video: &Path, audio: &Path, broadcast: &str) -> Vec<std::ffi::OsString> {
	let linger = format!("{}s", TIMEOUT.as_secs());
	let mut args: Vec<std::ffi::OsString> = ["--broadcast", broadcast, "import", "--linger", &linger, "raw"]
		.map(Into::into)
		.into();
	args.extend(["--software", "--demand", "--video-file"].map(Into::into));
	args.push(video.into());
	args.push("--audio-file".into());
	args.push(audio.into());
	args
}

/// The isolated publisher exposes only the demanded audio track.
fn raw_audio(audio: &Path, broadcast: &str) -> Vec<std::ffi::OsString> {
	let linger = format!("{}s", TIMEOUT.as_secs());
	let mut args: Vec<std::ffi::OsString> = ["--broadcast", broadcast, "import", "--linger", &linger, "raw"]
		.map(Into::into)
		.into();
	args.extend(["--software", "--demand", "--audio-file"].map(Into::into));
	args.push(audio.into());
	args
}

/// Start a Unix publisher and wait for its listener before returning it to a round trip.
async fn unix_publisher(
	socket: &Path,
	args: Vec<std::ffi::OsString>,
) -> (tokio::process::Child, tokio::task::JoinHandle<String>) {
	let mut publish = moq("info");
	publish
		.args(["--listen-unix-bind", socket.to_str().unwrap(), "--auth-public", ""])
		.args(args);
	let mut publisher = publish.spawn().unwrap();
	let mut lines = BufReader::new(publisher.stderr.take().unwrap());
	let mut log = String::new();
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let mut line = String::new();
			assert_ne!(
				lines.read_line(&mut line).await.unwrap(),
				0,
				"moq stopped before listening: {log}"
			);
			log.push_str(&line);
			if line.contains("listening (unix)") {
				break;
			}
		}
	})
	.await
	.expect("listener never bound");
	let published = tokio::spawn(async move {
		lines.read_to_string(&mut log).await.unwrap();
		log
	});
	(publisher, published)
}

/// Give each path its own demand-driven import so one player cannot start
/// the files before the other has joined.
#[tokio::test]
async fn files_play_back_directly_and_through_a_relay() {
	let directory = tempfile::tempdir().unwrap();
	let (video, audio) = inputs(directory.path());
	let socket = directory.path().join("moq.sock");

	let (publisher, published) = unix_publisher(&socket, raw(&video, &audio, "demo-av-direct")).await;
	let direct = [format!("--connect=unix://{}", socket.display())];
	let local = round_trip(
		directory.path(),
		publisher,
		published,
		&direct,
		"unix",
		moq_audio::Layout::Mono,
		"demo-av-direct",
	);
	let audio_directory = tempfile::tempdir().unwrap();
	let audio_socket = audio_directory.path().join("moq.sock");
	let (publisher, published) = unix_publisher(&audio_socket, raw_audio(&audio, "demo-audio-direct")).await;
	let direct_audio = [format!("--connect=unix://{}", audio_socket.display())];
	let audio_local = round_trip_audio(
		audio_directory.path(),
		publisher,
		published,
		&direct_audio,
		"unix",
		moq_audio::Layout::Mono,
		"demo-audio-direct",
	);

	let connection = super::Relay::start(moq_relay::test_config()).await.connect();
	let relayed = tempfile::tempdir().unwrap();
	let mut publisher = moq("info")
		.args(&connection)
		.args(raw(&video, &audio, "demo-av-relay"))
		.spawn()
		.unwrap();
	let published = stderr(&mut publisher);
	let remote = round_trip(
		relayed.path(),
		publisher,
		published,
		&connection,
		"webtransport",
		moq_audio::Layout::Stereo,
		"demo-av-relay",
	);
	let audio_relay_directory = tempfile::tempdir().unwrap();
	let mut publisher = moq("info")
		.args(&connection)
		.args(raw_audio(&audio, "demo-audio-relay"))
		.spawn()
		.unwrap();
	let published = stderr(&mut publisher);
	let audio_remote = round_trip_audio(
		audio_relay_directory.path(),
		publisher,
		published,
		&connection,
		"webtransport",
		moq_audio::Layout::Stereo,
		"demo-audio-relay",
	);
	tokio::join!(local, audio_local, remote, audio_remote);
}
