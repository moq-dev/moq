//! `import testsrc` through an in-process relay: into `play --output-video --output-audio`,
//! whose files must show the pattern's own clock and counter, and into `play --render
//! halfblock` on a pseudo-terminal, which a default build plays with no device stack.
#![cfg(all(unix, any(feature = "openh264", feature = "kodecs-h264-encode")))]

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Child;

use crate::publish::testsrc::test::shown;
use crate::{wav, y4m};

const TIMEOUT: Duration = Duration::from_secs(60);
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FPS: u32 = 15;

/// Start `moq ... import testsrc` on `relay`, small enough for a debug build to encode live.
///
/// It inherits stderr, so reap it before the test returns: `kill_on_drop` does not wait for the exit,
/// and nextest reports a pipe still open after the test as a leak.
fn publish(relay: &super::Relay, flags: &[&str]) -> Child {
	super::moq()
		.args(relay.connect())
		.args(["--broadcast", "test.hang", "import", "testsrc"])
		.arg(format!("--width={WIDTH}"))
		.arg(format!("--height={HEIGHT}"))
		.arg(format!("--fps={FPS}"))
		.args(flags)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::inherit())
		.spawn()
		.expect("spawn the publisher")
}

/// Wait for a player to exit successfully, returning its stderr.
async fn exits(mut player: Child) -> String {
	let mut stderr = player.stderr.take().expect("a piped stderr");
	let mut output = String::new();
	let (_, status) = kio::clock::timeout(TIMEOUT, async {
		tokio::join!(stderr.read_to_string(&mut output), player.wait())
	})
	.await
	.expect("the player never exited");
	let status = status.unwrap();
	assert!(status.success(), "the player exited with {status}: {output}");
	output
}

/// Every picture played is one the source drew, showing the time its timestamp names, and the
/// beep is heard at its length.
#[tokio::test]
async fn the_pattern_survives_a_relay() {
	const LENGTH: Duration = Duration::from_secs(3);
	let directory = tempfile::tempdir().unwrap();
	let path = |name: &str| directory.path().join(name);
	let relay = super::Relay::start(moq_relay::test_config()).await;
	let duration = format!("--duration={}s", LENGTH.as_secs());
	let mut publisher = publish(&relay, &["--demand", &duration]);
	let player = super::moq()
		.args(relay.connect())
		.args(["--broadcast", "test.hang", "play", "--delay=1s", "--stretch=0"])
		.arg("--output-video")
		.arg(path("out.y4m"))
		.arg("--output-audio")
		.arg(path("out.wav"))
		.arg("--metrics")
		.arg(path("out.ndjson"))
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.spawn()
		.expect("spawn the player");
	exits(player).await;
	publisher.kill().await.expect("kill the publisher");

	let metrics = std::fs::read_to_string(path("out.ndjson")).unwrap();
	let lines: Vec<serde_json::Value> = metrics
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	let (summary, frames) = lines.split_last().expect("a summary");
	let media = &summary["schema"]["media"];
	let epoch = Duration::from_secs_f64(media["clock"].as_f64().expect("the catalog's clock") / 1_000.0);

	let open = |name: &str| std::io::BufReader::new(std::fs::File::open(path(name)).unwrap());
	let mut video = y4m::Reader::new(open("out.y4m")).unwrap();
	let size = video.header().size;
	assert_eq!(size, moq_video::Size::new(WIDTH, HEIGHT));
	let mut last = None;
	for frame in frames {
		let picture = video.next().unwrap().expect("a picture per frame line");
		let (time, index) = shown(picture.data(), size).expect("a readable clock and counter");
		assert!(last.is_none_or(|last| index > last), "{index} after {last:?}");
		last = Some(index);
		let wall = epoch + Duration::from_secs_f64(frame["pts"].as_f64().unwrap() / 1_000.0);
		let midnight = Duration::from_secs(wall.as_secs() / 86_400 * 86_400);
		assert!(
			(wall - midnight).abs_diff(time) <= Duration::from_millis(1),
			"{time:?} at {wall:?}"
		);
	}
	assert!(video.next().unwrap().is_none());
	// The source skips pictures it is late for, so a busy host may miss the very last ones.
	let count = LENGTH.as_secs() * u64::from(FPS);
	assert!(
		last.is_some_and(|last| (count - u64::from(FPS) / 2..count).contains(&last)),
		"the tail was cut at {last:?}"
	);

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
		// SAFETY: sets a flag on a descriptor owned above. The child keeps only the copies it gets
		// as its stdio, so the terminal closes when it exits.
		assert_eq!(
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

	// What `vt100::Parser::default` emulates.
	const COLS: u16 = 80;
	const ROWS: u16 = 24;
	let relay = super::Relay::start(moq_relay::test_config()).await;
	let mut publisher = publish(&relay, &["--audio=off"]);

	let (mut controller, terminal) = pty(COLS, ROWS);
	let player = super::moq()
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
	let log = exits(player).await;
	publisher.kill().await.expect("kill the publisher");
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
