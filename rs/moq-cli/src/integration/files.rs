//! `import raw --video-file --audio-file` into `play --output-video --output-audio`, with no
//! device on either side: the publisher paces a Y4M and a WAV file through the software H.264
//! and Opus encoders, and the player writes what it presents back to files with its metrics.
//!
//! Run combined and audio-only pairs directly over Unix sockets and through a relay.
#![cfg(all(unix, any(feature = "openh264", feature = "kodecs-h264-encode")))]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::sync::Mutex;

use crate::wav::test::{PLAYBACK_DELAY, PLAYBACK_STRETCH, Playback};
use crate::{wav, y4m};

const TIMEOUT: Duration = Duration::from_secs(30);
const WIDTH: u32 = 128;
const HEIGHT: u32 = 72;
const FPS: u32 = 30;
/// Two seconds of each, so playback has a sustained tone after startup.
const FRAMES: u64 = 2 * FPS as u64;
const SAMPLES: u64 = FRAMES * wav::SAMPLE_RATE as u64 / FPS as u64;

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
	let tone: Vec<f32> = (0..SAMPLES).flat_map(|n| [wav::test::tone(n); 2]).collect();
	writer.write(&tone).unwrap();
	writer.finish().unwrap();
	(video, audio)
}

/// Collect a child's stderr until it closes, for the failure message and the encoder log.
struct ChildStderr {
	task: tokio::task::JoinHandle<String>,
	collected: Arc<Mutex<Vec<u8>>>,
	eof: Arc<AtomicBool>,
}

impl ChildStderr {
	async fn snapshot(&self) -> (String, bool) {
		let collected = self.collected.lock().await;
		(
			String::from_utf8_lossy(&collected).into_owned(),
			self.eof.load(Ordering::Acquire),
		)
	}
}

fn collect_stderr<R>(mut stderr: R, initial: impl Into<Vec<u8>>) -> ChildStderr
where
	R: AsyncRead + Unpin + Send + 'static,
{
	let collected = Arc::new(Mutex::new(initial.into()));
	let output = collected.clone();
	let eof = Arc::new(AtomicBool::new(false));
	let reached_eof = eof.clone();
	let task = tokio::spawn(async move {
		let mut buffer = [0; 4096];
		loop {
			let length = stderr.read(&mut buffer).await.unwrap();
			if length == 0 {
				reached_eof.store(true, Ordering::Release);
				break;
			}
			output.lock().await.extend_from_slice(&buffer[..length]);
		}
		let output = output.lock().await;
		String::from_utf8_lossy(&output).into_owned()
	});
	ChildStderr { task, collected, eof }
}

fn stderr(child: &mut tokio::process::Child) -> ChildStderr {
	collect_stderr(BufReader::new(child.stderr.take().unwrap()), Vec::new())
}

/// Wait for `child` to exit successfully, returning its stderr.
async fn exits(what: &str, mut child: tokio::process::Child, output: ChildStderr) -> String {
	exits_with_peer(what, &mut child, output, None).await
}

async fn exits_with_peer(
	what: &str,
	child: &mut tokio::process::Child,
	output: ChildStderr,
	peer: Option<(&str, &mut tokio::process::Child, &ChildStderr)>,
) -> String {
	let pid = child.id();
	let status = match kio::clock::timeout(TIMEOUT, child.wait()).await {
		Ok(status) => status.unwrap(),
		Err(_) => {
			let exit = child.try_wait().unwrap();
			let (collected, stderr_eof) = output.snapshot().await;
			let peer = if let Some((peer_what, peer, peer_output)) = peer {
				let peer_pid = peer.id();
				let peer_exit = peer.try_wait().unwrap();
				let (peer_stderr, peer_stderr_eof) = peer_output.snapshot().await;
				format!(
					"; peer {peer_what} (pid {:?}) exit={peer_exit:?}; stderr_eof={peer_stderr_eof}; collected stderr:\n{peer_stderr}",
					peer_pid
				)
			} else {
				String::new()
			};
			panic!(
				"{what} (pid {pid:?}) never exited after {TIMEOUT:?}; exit={exit:?}; stderr_eof={stderr_eof}; collected stderr:\n{collected}{peer}"
			);
		}
	};
	let output = output.task.await.unwrap();
	assert!(status.success(), "{what} (pid {pid:?}) exited with {status}: {output}");
	output
}

/// Use a separate demand-driven publisher for each player. Even on the same relay,
/// starting the combined tracks cannot start the isolated audio before its reader joins.
async fn round_trip(relay: Option<&super::Relay>, video: Option<&Path>, audio: &Path, linger: Duration) {
	kio::clock::host_time(); // real sockets and processes
	let directory = tempfile::tempdir().unwrap();
	let socket = directory.path().join("moq.sock");
	let wav = directory.path().join("out.wav");
	let metrics = directory.path().join("out.ndjson");
	let (transport, layout) = match relay {
		Some(_) => ("webtransport", moq_audio::Layout::Stereo),
		None => ("unix", moq_audio::Layout::Mono),
	};
	let broadcast = if video.is_some() { "combined" } else { "audio-only" };
	let context = format!("{transport} {broadcast} player");
	let mut publish = moq("info");
	let mut play = moq("warn");
	if let Some(relay) = relay {
		publish.args(relay.connect());
		play.args(relay.connect());
	} else {
		publish
			.arg("--listen-unix-bind")
			.arg(&socket)
			.args(["--auth-public", ""]);
		play.arg(format!("--connect=unix://{}", socket.display()));
	}
	publish
		.args(["--broadcast", broadcast, "import", "--linger"])
		.arg(format!("{}s", linger.as_secs()))
		.args(["raw", "--software", "--demand", "--audio-file"])
		.arg(audio);
	play.args(["--broadcast", broadcast, "play"])
		.arg(format!("--delay={}ms", PLAYBACK_DELAY.as_millis()))
		.arg(format!("--stretch={}ms", PLAYBACK_STRETCH.as_millis()))
		.arg("--output-audio")
		.arg(&wav)
		.args((layout == moq_audio::Layout::Mono).then_some("--output-audio-channels=mono"))
		.arg("--metrics")
		.arg(&metrics);
	let y4m = directory.path().join("out.y4m");
	if let Some(video) = video {
		publish.arg("--video-file").arg(video);
		play.arg("--output-video").arg(&y4m);
	} else {
		play.args(["--video", "off"]);
	}
	let mut publisher = publish
		.spawn()
		.unwrap_or_else(|err| panic!("{context}: publisher: {err}"));
	let published = match relay {
		Some(_) => stderr(&mut publisher),
		None => listening(&mut publisher, &context).await,
	};
	let mut player = play.spawn().unwrap_or_else(|err| panic!("{context}: {err}"));
	let played = stderr(&mut player);
	exits_with_peer(
		&context,
		&mut player,
		played,
		Some(("publisher", &mut publisher, &published)),
	)
	.await;
	// A lingering publisher stays connected through the player's final manifest, and one that
	// left stays unreaped until here.
	let pid = publisher.id().expect("publisher still serving") as libc::pid_t;
	assert_eq!(
		// SAFETY: our child has not been reaped, so its PID cannot have been reused.
		unsafe { libc::kill(pid, libc::SIGTERM) },
		0,
		"{context}: stopping publisher"
	);
	let published = exits(&format!("{transport} {broadcast} publisher"), publisher, published).await;

	let metrics =
		std::fs::read_to_string(&metrics).unwrap_or_else(|err| panic!("{context}: metrics {metrics:?}: {err}"));
	let lines: Vec<serde_json::Value> = metrics
		.lines()
		.map(|line| serde_json::from_str(line).unwrap_or_else(|err| panic!("{context}: metrics {line}: {err}")))
		.collect();
	let (summary, frames) = lines.split_last().unwrap_or_else(|| panic!("{context}: no metrics"));
	assert_eq!(summary["type"], "summary", "{context}: {summary}");
	assert_eq!(summary["schema"]["version"], 1, "{context}: {summary}");
	assert_eq!(summary["schema"]["command"], "play", "{context}: {summary}");
	assert_eq!(
		summary["schema"]["transport"]["kind"], transport,
		"{context}: {summary}"
	);
	assert!(
		summary["schema"]["transport"]["version"].is_string(),
		"{context}: {summary}"
	);
	// A relay names itself ahead of the library.
	assert!(
		summary["schema"]["transport"]["peerImplementation"]
			.as_str()
			.is_some_and(|peer| peer.ends_with(moq_net::IMPLEMENTATION)),
		"{context}: {summary}"
	);
	let manifest = &summary["schema"]["media"];
	assert!(manifest["clock"].is_number(), "{context}: {manifest}");

	if video.is_some() {
		check_video(&y4m, &published, frames, manifest, &format!("{context} video {y4m:?}"));
	} else {
		assert!(
			frames.is_empty() && manifest["video"].is_null(),
			"{context}: unexpected video: {manifest}"
		);
	}

	let context = format!("{context} audio {wav:?}");
	let playback = Playback::read(&wav, layout, &context);
	playback.check(SAMPLES, &format!("{context}: {manifest}"));
	assert_eq!(manifest["audio"]["codec"], "opus", "{context}: {manifest}");
	assert!(manifest["audio"]["decoder"].is_string(), "{context}: {manifest}");
	assert_eq!(manifest["audio"]["frames"], playback.frames, "{context}: {manifest}");
	assert_eq!(
		manifest["audio"]["sampleRate"],
		wav::SAMPLE_RATE,
		"{context}: {manifest}"
	);
	assert_eq!(
		manifest["audio"]["channels"],
		layout.channels(),
		"{context}: {manifest}"
	);
	for count in ["at", "skips", "trimmed", "underruns", "accelerated"] {
		assert!(
			manifest["audio"][count].is_number(),
			"{context}: no {count}: {manifest}"
		);
	}
}

fn check_video(
	video: &Path,
	published: &str,
	frames: &[serde_json::Value],
	manifest: &serde_json::Value,
	context: &str,
) {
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
		std::fs::File::open(video).unwrap_or_else(|err| panic!("{context}: video {video:?}: {err}")),
	))
	.unwrap_or_else(|err| panic!("{context}: video {video:?}: {err}"));
	assert_eq!(reader.header().size, moq_video::Size::new(WIDTH, HEIGHT), "{context}");
	assert_eq!(
		reader.header().framerate,
		moq_video::FrameRate::new(FPS, 1).unwrap(),
		"{context}"
	);
	// Which source picture each written one is, read back from its stamp.
	let mut indices = Vec::new();
	while let Some(picture) = reader
		.next()
		.unwrap_or_else(|err| panic!("{context}: video {video:?}: {err}"))
	{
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

	assert_eq!(frames.len() as u64, pictures, "{context}");
	let mut last = None;
	let mut presented = 0.0;
	for (index, frame) in frames.iter().enumerate() {
		assert_eq!(frame["type"], "frame", "{context}");
		assert_eq!(frame["index"], index as u64, "{context}");
		let pts = frame["pts"]
			.as_f64()
			.unwrap_or_else(|| panic!("{context}: missing pts: {frame}"));
		assert!(
			last.is_none_or(|last| pts > last),
			"{context}: PTS {pts} after {last:?}"
		);
		last = Some(pts);
		let at = frame["at"]
			.as_f64()
			.unwrap_or_else(|| panic!("{context}: missing at: {frame}"));
		assert!(at >= presented, "{context}: presented at {at} after {presented}");
		presented = at;
	}
	assert_eq!(manifest["video"]["frames"], pictures, "{context}: {manifest}");
	assert!(
		manifest["video"]["codec"]
			.as_str()
			.is_some_and(|codec| codec.starts_with("avc")),
		"{context}: {manifest}"
	);
	assert!(manifest["video"]["decoder"].is_string(), "{context}: {manifest}");
	assert!(manifest["video"]["rendition"].is_string(), "{context}: {manifest}");
}

/// Wait for the Unix listener before the player dials it, keeping all of stderr.
async fn listening(publisher: &mut tokio::process::Child, context: &str) -> ChildStderr {
	let mut lines = BufReader::new(publisher.stderr.take().unwrap());
	let mut log = String::new();
	kio::clock::timeout(TIMEOUT, async {
		loop {
			let mut line = String::new();
			assert_ne!(
				lines.read_line(&mut line).await.unwrap(),
				0,
				"{context}: moq stopped before listening: {log}"
			);
			log.push_str(&line);
			if line.contains("listening (unix)") {
				break;
			}
		}
	})
	.await
	.unwrap_or_else(|_| {
		panic!(
			"{context}: listener never bound (pid {:?}); collected stderr:\n{log}",
			publisher.id()
		)
	});
	collect_stderr(lines, log.into_bytes())
}

#[tokio::test]
async fn files_play_back_directly_and_through_a_relay() {
	let directory = tempfile::tempdir().unwrap();
	let (video, audio) = inputs(directory.path());
	let relay = super::Relay::start(moq_relay::test_config()).await;
	tokio::join!(
		round_trip(None, Some(&video), &audio, TIMEOUT),
		round_trip(None, None, &audio, TIMEOUT),
		round_trip(Some(&relay), Some(&video), &audio, TIMEOUT),
		round_trip(Some(&relay), None, &audio, TIMEOUT),
	);
}

/// A peer that leaves while its tail still plays is the one the metrics name.
#[tokio::test]
async fn metrics_name_a_peer_that_left() {
	let directory = tempfile::tempdir().unwrap();
	let (_, audio) = inputs(directory.path());
	round_trip(None, None, &audio, Duration::ZERO).await;
}
