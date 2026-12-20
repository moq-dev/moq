use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Mutex;

use base64::{Engine, engine::general_purpose::STANDARD};
use futures::FutureExt;
use moq_net::Timestamp;
use moq_video::{Frame, I420, Size, Surface};
use vt100::Color;

use super::*;

#[derive(Clone, Default)]
struct Capture(Rc<RefCell<Vec<u8>>>);

impl Write for Capture {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		self.0.borrow_mut().extend(bytes);
		Ok(bytes.len())
	}
	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl Capture {
	fn take(&self) -> String {
		String::from_utf8(self.0.take()).unwrap()
	}
}

fn frame(ms: u64, width: u32, height: u32, luma: u8) -> Frame {
	let size = Size::new(width, height);
	let mut data = vec![128; I420::len(size).unwrap()];
	data[..size.pixels() as usize].fill(luma);
	Frame::new(
		Timestamp::from_millis(ms).unwrap(),
		Surface::I420(I420::new(size, data).unwrap()),
	)
}

#[tokio::test(start_paused = true)]
async fn probe_handles_fragmented_responses_and_silent_terminals() {
	assert!(probe(Render::Terminal, true, false));
	assert!(!probe(Render::Terminal, true, true));
	assert!(!probe(Render::Terminal, false, false));
	for mode in [Render::Kitty, Render::Halfblock] {
		assert!(!probe(mode, true, false));
	}
	for (reply, expected) in [
		("\x1b_Gi=31;OK\x1b\\\x1b[?62;4c", Some(true)),
		("\x1b[?1;2c", Some(false)),
		("\x1b_Gi=31;ERROR\x1b\\\x1b[?6c", Some(false)),
		("\x1b_Gi=30;OK\x1b\\\x1b[?6c", Some(false)),
		("", Some(false)),
		("q", None),
		("\x03", None),
		("\x1b", None),
	] {
		let mut bytes = reply.bytes();
		let result = query(async |buf| {
			if bytes.len() == reply.len() {
				clock::sleep(Duration::from_millis(150)).await;
			}
			let Some(byte) = bytes.next() else {
				return std::future::pending().await;
			};
			buf[0] = byte;
			Ok(1)
		})
		.await
		.unwrap();
		assert_eq!(result, expected, "{reply:?}");
		assert_eq!(bytes.next(), None);
	}
}

#[test]
fn orientation_prefers_reported_pixels_over_cell_proportions() {
	use hang::catalog::Orientation::{Landscape, Portrait};
	assert_eq!(Pane::new(80, 24, 360, 640).orientation(), Some(Portrait));
	assert_eq!(Pane::new(80, 24, 0, 0).orientation(), Some(Landscape));
	assert_eq!(Pane::new(40, 24, 0, 0).orientation(), Some(Portrait));
	assert_eq!(Pane::new(48, 24, 0, 0).orientation(), None);
}

#[test]
fn blocks_diff_letterbox_resize_and_restore_the_shell() {
	let output = Capture::default();
	let mut term = vt100::Parser::default();
	term.process(b"shell");
	let mut display = Display::enter(output.clone(), Pane::new(80, 24, 0, 0), false).unwrap();
	display.show(frame(0, 16, 18, 235)).unwrap();
	let first = output.take();
	term.process(first.as_bytes());
	assert!(term.screen().alternate_screen());
	assert!(term.screen().hide_cursor());
	assert_eq!(first.matches('▀').count(), 80 * 24);
	assert!(first.contains("\x1b[?2026h"));
	assert!(first.ends_with("\x1b[?2026l"));
	assert!(first.matches("\x1b[38;").count() < 80);
	display.show(frame(1, 16, 18, 235)).unwrap();
	assert!(output.take().is_empty());
	display.show(frame(2, 16, 18, 16)).unwrap();
	let diff = output.take();
	assert_eq!(diff.matches('▀').count(), 43 * 24);
	term.process(diff.as_bytes());

	// The 45-pixel picture starts one pixel down. The first cell straddles black and white.
	display.show(frame(3, 32, 18, 235)).unwrap();
	term.process(output.take().as_bytes());
	let top = term.screen().cell(0, 0).unwrap();
	assert_eq!(top.contents(), "▀");
	assert_eq!(top.fgcolor(), Color::Rgb(0, 0, 0));
	assert_eq!(top.bgcolor(), Color::Rgb(255, 255, 255));
	assert_eq!(term.screen().cell(23, 79).unwrap().fgcolor(), Color::Rgb(0, 0, 0));
	display.resize(Pane::new(79, 24, 0, 0)).unwrap();
	assert_eq!(output.take().matches('▀').count(), 79 * 24);
	display.resize(Pane::new(1, 1, 0, 0)).unwrap();
	assert!(!output.take().contains('▀'));
	display.resize(Pane::new(80, 24, 0, 0)).unwrap();
	assert_eq!(output.take().matches('▀').count(), 80 * 24);
	drop(display);
	term.process(output.take().as_bytes());
	assert!(!term.screen().alternate_screen());
	assert!(!term.screen().hide_cursor());
	assert_eq!(term.screen().contents(), "shell");
}

/// Until the first picture, the pane says what it waits for, re-centered on resize, and the
/// first picture clears it on either renderer. Quitting before then restores the shell.
#[test]
fn a_waiting_line_holds_the_pane_until_the_first_picture() {
	const WAITING: &str = "Waiting for the broadcast. Press q to quit.";
	for kitty in [false, true] {
		let output = Capture::default();
		let mut term = vt100::Parser::default();
		term.process(b"shell");
		let mut display = Display::enter(output.clone(), Pane::new(80, 24, 0, 0), kitty).unwrap();
		term.process(output.take().as_bytes());
		assert!(term.screen().alternate_screen());
		assert_eq!(term.screen().contents().trim(), WAITING);
		assert_eq!(term.screen().cell(12, 18).unwrap().contents(), "W");

		display.resize(Pane::new(20, 5, 0, 0)).unwrap();
		term.process(output.take().as_bytes());
		assert_eq!(term.screen().contents().trim(), &WAITING[..20]);

		display.resize(Pane::new(80, 24, 0, 0)).unwrap();
		display.show(frame(0, 32, 18, 235)).unwrap();
		term.process(output.take().as_bytes());
		assert!(!term.screen().contents().contains("Waiting"), "kitty={kitty}");
		display.resize(Pane::new(79, 24, 0, 0)).unwrap();
		term.process(output.take().as_bytes());
		assert!(!term.screen().contents().contains("Waiting"), "kitty={kitty}");
		drop(display);
	}

	let output = Capture::default();
	let mut term = vt100::Parser::default();
	term.process(b"shell");
	drop(Display::enter(output.clone(), Pane::new(80, 24, 0, 0), false).unwrap());
	term.process(output.take().as_bytes());
	assert!(!term.screen().alternate_screen());
	assert_eq!(term.screen().contents(), "shell");
}

#[test]
fn kitty_chunks_rgb_and_places_the_capped_image_in_cells() {
	let output = Capture::default();
	let mut display = Display::enter(output.clone(), Pane::new(160, 60, 3840, 2880), true).unwrap();
	display.show(frame(0, 32, 18, 235)).unwrap();
	let first = output.take();
	assert!(first.contains("\x1b[8;1H\x1b_Ga=T,i=1,p=1,C=1,c=160,r=45,q=2,f=24,s=640,v=360,m=1;"));
	let mut chunks = first.split("\x1b_G").skip(1).peekable();
	let mut bytes = Vec::new();
	while let Some(chunk) = chunks.next() {
		let (header, payload) = chunk.split_once(';').unwrap();
		let payload = payload.split_once("\x1b\\").unwrap().0;
		if chunks.peek().is_some() {
			assert!(header.ends_with("m=1"));
			assert_eq!(payload.len(), 4096);
		} else {
			assert_eq!(header, "m=0");
			assert!(payload.len() <= 4096);
		}
		STANDARD.decode_vec(payload, &mut bytes).unwrap();
	}
	assert_eq!(bytes, vec![255; 640 * 360 * 3]);
	const DELETE: &str = "\x1b_Ga=d,d=i,i=1,q=2\x1b\\";
	display.show(frame(1, 16, 16, 16)).unwrap();
	let square = output.take();
	assert!(square.contains(DELETE));
	assert!(square.contains("\x1b[1;21H\x1b_Ga=T,i=1,p=1,C=1,c=120,r=60"));
	display.resize(Pane::new(80, 24, 0, 0)).unwrap();
	let resized = output.take();
	assert!(resized.contains(DELETE));
	assert!(resized.contains("c=48,r=24"));
	drop(display);
	assert!(output.take().contains(DELETE));
}

#[tokio::test(start_paused = true)]
async fn presentation_paces_skips_reports_and_drains_the_tail() {
	let output = Capture::default();
	let display = Display::enter(output.clone(), Pane::new(2, 1, 0, 0), false).unwrap();
	output.take();
	let schedule = Presentation::new(Duration::from_millis(40));
	let track = schedule.track(moq_mux::container::Kind::Video);
	let start = Instant::now();
	track.received(Timestamp::from_millis(0).unwrap(), start);
	use super::super::video::Picture;
	let video = Arc::new(Mutex::new(VecDeque::from([
		Picture::First(frame(0, 2, 2, 16)),
		Picture::Next(frame(20, 2, 2, 128)),
		Picture::Next(frame(40, 2, 2, 235)),
		Picture::Next(frame(1000, 2, 2, 16)),
	])));
	let drained = Arc::new(Notify::new());
	let pictures = Pictures::new(video.clone(), schedule.consume(), drained.clone());
	let (events, received) = watch::channel(Event::Wake);
	let remote = Remote {
		events,
		wake: Arc::default(),
	};
	let mut playback = Playback {
		pictures,
		display,
		received,
		wake: remote.wake.clone(),
	};
	let report = Arc::new(moq_mux::report::Received::default());
	remote.send(Event::VideoReport(Some(report.clone())));
	assert!(playback.next().await.unwrap());
	assert!(output.take().contains('▀'));
	assert_eq!(start.elapsed(), Duration::ZERO);
	assert!(drained.notified().now_or_never().is_none());
	assert!(playback.next().await.unwrap());
	assert_eq!(start.elapsed(), Duration::from_millis(40));
	assert!(drained.notified().now_or_never().is_some());
	assert!(output.take().is_empty());
	tokio::time::advance(Duration::from_millis(50)).await;
	assert!(playback.next().await.unwrap());
	assert_eq!(report.stats().late, 1);
	assert_eq!(video.lock().unwrap().len(), 1);
	assert!(output.take().contains("255;255;255"));
	remote.send(Event::Ended);
	// A cancelled video's guard can drop after the media task has exited.
	remote.send(Event::VideoReport(None));
	drop(remote);
	assert!(playback.next().await.unwrap());
	assert!(playback.next().await.unwrap());
	assert_eq!(start.elapsed(), Duration::from_millis(590));
	assert!(!playback.next().await.unwrap());
	assert!(video.lock().unwrap().is_empty());
	assert_eq!(report.stats().stalls, 1);
	assert_eq!(report.stats().stalled, Duration::from_millis(450));
}
