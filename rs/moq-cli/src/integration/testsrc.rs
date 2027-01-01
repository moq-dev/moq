//! `import testsrc` through an in-process relay: into `play --output-video --output-audio`,
//! whose files must show the pattern's own clock and counter, and into `play --render
//! halfblock` on a pseudo-terminal, which a default build plays with no device stack.
#![cfg(all(unix, any(feature = "openh264", feature = "kodecs-h264-encode")))]

use std::time::Duration;

use crate::publish::testsrc::test::{self as testsrc, shown};
use crate::{wav, y4m};

const LENGTH: Duration = Duration::from_secs(3);
const DELAY: Duration = Duration::from_secs(1);
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FPS: u32 = 15;

/// The codecs and file writer run on other threads. Advance only after the encoders and
/// writer have processed the media due at this instant, even if a worker was descheduled.
async fn drive(clock: kio::clock::Installed, progress: &kio::Shared<super::Progress>) -> anyhow::Result<()> {
	use std::task::Poll;

	// Match the PCM mixer's 10 ms blocks. Require each picture halfway through its display
	// interval, before the next can replace it. The first appears immediately as a poster.
	const BLOCK: Duration = Duration::from_millis(10);
	let mut now = Duration::ZERO;
	while now < LENGTH + DELAY {
		let samples = (now.as_millis() as u64 * u64::from(wav::SAMPLE_RATE)) / 1000;
		let picture = now.as_millis() as u64 * u64::from(FPS) / 1000;
		let elapsed = now.saturating_sub(DELAY);
		let presented = (elapsed.as_millis() as u64 * u64::from(FPS) + 500) / 1000;
		progress
			.wait(|state| {
				let published = if now < LENGTH {
					state.captured > samples && state.encoded > picture
				} else {
					state.flushed
				};
				if published && state.presented >= presented.max(1) && state.mixed >= samples {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
			.await;
		now += BLOCK;
		clock.advance(BLOCK).unwrap();
	}
	Ok(())
}

/// Every picture played is one the source drew, showing the time its timestamp names, and the
/// beep is heard at its length.
#[tokio::test]
async fn the_pattern_survives_a_relay() {
	let _signals = crate::tests::SIGNALS.lock().await;
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let directory = tempfile::tempdir().unwrap();
	let path = |name: &str| directory.path().join(name);
	let (publisher, viewer, _sessions) = crate::publish::tests::passthrough_relay(moq_net::Version::ALL[0]).await;
	let name = "test.hang";
	// Retain the first picture even if the audio subscription reaches the publisher first.
	let source = testsrc::args(&[
		&format!("--duration={}s", LENGTH.as_secs()),
		&format!("--width={WIDTH}"),
		&format!("--height={HEIGHT}"),
		&format!("--fps={FPS}"),
	]);
	let cli = crate::Invocation::try_parse_from([
		"moq",
		"--connect",
		"http://localhost",
		"--broadcast",
		name,
		"play",
		&format!("--delay={}s", DELAY.as_secs()),
		"--stretch=0",
		"--decoder=software",
		"--output-video",
		path("out.y4m").to_str().unwrap(),
		"--output-audio",
		path("out.wav").to_str().unwrap(),
		"--metrics",
		path("out.ndjson").to_str().unwrap(),
	])
	.unwrap();
	cli.validate().unwrap();
	let Some(crate::Command::Play(args)) = cli.stages.into_iter().next() else {
		panic!("expected play")
	};

	let progress = kio::Shared::default();
	let stop = moq_mux::Stop::default();
	let publish = async {
		let route = publisher.route(name, moq_net::origin::RouteOptions::hidden())?;
		let mut publish = crate::Publish::testsrc(route, &source, moq_net::bandwidth::Allocator::unlimited(), None)?;
		publish.announce()?;
		publish.run(stop.clone()).await
	};
	let connection = crate::play::Connection {
		monitor: None,
		network: Default::default(),
		viewers: None,
	};
	let play = async {
		crate::play::run(viewer.consume(), name.into(), args, None, connection).await?;
		stop.stop();
		anyhow::Ok(())
	};
	super::PROGRESS
		.scope(progress.clone(), async {
			tokio::try_join!(publish, play, drive(clock, &progress))
		})
		.await
		.unwrap();

	let metrics = std::fs::read_to_string(path("out.ndjson")).unwrap();
	let lines: Vec<serde_json::Value> = metrics
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let (summary, frames) = lines.split_last().expect("a summary");
	let media = &summary["schema"]["media"];
	assert_eq!(media["audio"]["underruns"], 0, "{media}");
	assert_eq!(media["audio"]["skips"], 0, "{media}");
	let epoch = Duration::from_secs_f64(media["clock"].as_f64().expect("the catalog's clock") / 1_000.0);

	let open = |name: &str| std::io::BufReader::new(std::fs::File::open(path(name)).unwrap());
	let mut video = y4m::Reader::new(open("out.y4m")).unwrap();
	let size = video.header().size;
	assert_eq!(size, moq_video::Size::new(WIDTH, HEIGHT));
	assert_eq!(frames.len() as u64, LENGTH.as_secs() * u64::from(FPS), "{media}");
	for (expected, frame) in frames.iter().enumerate() {
		let picture = video.next().unwrap().expect("a picture per frame line");
		let (time, index) = shown(picture.data(), size).expect("a readable clock and counter");
		assert_eq!(index, expected as u64);
		let wall = epoch + Duration::from_secs_f64(frame["pts"].as_f64().unwrap() / 1_000.0);
		let midnight = Duration::from_secs(wall.as_secs() / 86_400 * 86_400);
		assert!(
			(wall - midnight).abs_diff(time) <= Duration::from_millis(1),
			"{time:?} at {wall:?}"
		);
	}
	assert!(video.next().unwrap().is_none());

	// Three seconds hold at least two whole beeps. The windows are longer than half a cycle, so a
	// sounding one always holds a peak.
	const WINDOW: usize = 96;
	let mut audio = wav::Reader::new(open("out.wav")).unwrap();
	assert_eq!(audio.header().layout, moq_audio::Layout::Stereo);
	let mut beeps = Vec::new();
	let mut run = 0;
	while let Some(block) = audio.next(WINDOW).unwrap() {
		let sounding = block
			.as_chunks()
			.0
			.iter()
			.any(|&sample| i16::from_le_bytes(sample).unsigned_abs() > 2_000);
		match sounding {
			true => run += WINDOW as u32,
			false if run > 0 => beeps.push(std::mem::take(&mut run)),
			false => {}
		}
	}
	let whole = wav::SAMPLE_RATE * 9 / 100..=wav::SAMPLE_RATE * 11 / 100;
	assert!(
		beeps.iter().filter(|beep| whole.contains(beep)).count() >= 2,
		"{beeps:?}: {media}"
	);
}

/// A pseudo-terminal of `cols` by `rows` cells: its controlling end, and the end a process gets.
#[cfg(feature = "play-terminal")]
fn pty(cols: u16, rows: u16) -> (std::fs::File, std::os::fd::OwnedFd) {
	use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

	let mut size = libc::winsize {
		ws_row: rows,
		ws_col: cols,
		ws_xpixel: 0,
		ws_ypixel: 0,
	};
	let (mut controller, mut terminal) = (-1, -1);
	// SAFETY: openpty fills both descriptors on success and only reads the size, and a null name
	// and termios ask for neither.
	let (controller, terminal) = unsafe {
		let opened = libc::openpty(
			&mut controller,
			&mut terminal,
			std::ptr::null_mut(),
			std::ptr::null_mut(),
			std::ptr::from_mut(&mut size),
		);
		assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
		(OwnedFd::from_raw_fd(controller), OwnedFd::from_raw_fd(terminal))
	};
	for fd in [&controller, &terminal] {
		assert_eq!(
			// SAFETY: sets a flag on a descriptor owned above. The child keeps only the copies it gets
			// as its stdio, so the terminal closes when it exits.
			unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
			0
		);
	}
	(controller.into(), terminal)
}

/// The pattern draws on a terminal, and `q` hands the shell back. The broadcast carries no
/// audio, so a build with the speaker opens none.
#[cfg(feature = "play-terminal")]
#[tokio::test]
async fn the_pattern_plays_in_a_terminal() {
	use std::io::{Read, Write};
	use std::process::Stdio;
	use tokio::io::AsyncReadExt;

	const TIMEOUT: Duration = Duration::from_secs(60);
	// What `vt100::Parser::default` emulates.
	const COLS: u16 = 80;
	const ROWS: u16 = 24;
	let relay = super::Relay::start(moq_relay::test_config()).await;
	let mut publisher = super::moq()
		.args(relay.connect())
		.args(["--broadcast", "test.hang", "import", "testsrc", "--audio=off"])
		.arg(format!("--width={WIDTH}"))
		.arg(format!("--height={HEIGHT}"))
		.arg(format!("--fps={FPS}"))
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::inherit())
		.spawn()
		.expect("spawn the publisher");

	let (mut controller, terminal) = pty(COLS, ROWS);
	let mut player = super::moq()
		.args(relay.connect())
		.args(["--broadcast", "test.hang", "play", "--render", "halfblock"])
		.stdin(terminal.try_clone().unwrap())
		.stdout(terminal)
		.stderr(Stdio::piped())
		.spawn()
		.expect("spawn the player");

	let (output, mut screen) = tokio::sync::mpsc::unbounded_channel();
	let mut reader = controller.try_clone().unwrap();
	let reader = std::thread::spawn(move || {
		let mut buf = [0; 4096];
		// Linux fails the read once the player closed the terminal; macOS ends it.
		while let Ok(read @ 1..) = reader.read(&mut buf) {
			if output.send(buf[..read].to_vec()).is_err() {
				break;
			}
		}
	});

	let mut term = vt100::Parser::default();
	term.process(b"shell");
	kio::clock::timeout(TIMEOUT, async {
		loop {
			term.process(&screen.recv().await.expect("the player quit before drawing"));
			// A row above the clock crosses all eight bars, whatever they scrolled to.
			let colors: std::collections::HashSet<_> = (0..COLS)
				.filter_map(|col| term.screen().cell(3, col))
				.filter(|cell| cell.contents() == "▀")
				.filter_map(|cell| match cell.fgcolor() {
					vt100::Color::Rgb(r, g, b) => Some([r, g, b].map(|value| value > 96)),
					_ => None,
				})
				.collect();
			if colors.len() == 8 {
				break;
			}
		}
	})
	.await
	.expect("the bars never drew");
	assert!(term.screen().alternate_screen());

	controller.write_all(b"q").unwrap();
	let mut stderr = player.stderr.take().expect("a piped stderr");
	let mut log = String::new();
	let (read, status) = kio::clock::timeout(TIMEOUT, async {
		tokio::join!(stderr.read_to_string(&mut log), player.wait())
	})
	.await
	.expect("the player never exited");
	// Reap the publisher before returning so its inherited stderr closes for nextest.
	publisher.kill().await.expect("kill the publisher");
	read.unwrap();
	let status = status.unwrap();
	assert!(status.success(), "the player exited with {status}: {log}");
	assert_eq!(
		log.contains("Playing without sound"),
		cfg!(not(feature = "play")),
		"{log}"
	);
	while let Some(bytes) = screen.recv().await {
		term.process(&bytes);
	}
	reader.join().unwrap();
	assert!(!term.screen().alternate_screen());
	assert_eq!(term.screen().contents(), "shell");
}
