//! Where the media task's output goes: a window or terminal and speaker in `moq play`,
//! a recorder in tests.
//!
//! This seam is what lets the task logic in `media.rs` run without a device.

use super::video::Picture;
use kio::clock::Instant;
use moq_mux::sync::Consumer;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// How early a frame may be shown rather than waiting another wakeup for it.
/// Under a display's frame interval, so it can't be seen, but enough that timer
/// slop doesn't push every frame a whole refresh late.
const VIDEO_EARLY_TOLERANCE: Duration = Duration::from_millis(2);

/// What the media, transport, and signal tasks tell the event loop.
#[derive(Clone)]
pub(super) enum Event {
	/// The rendition whose pictures are reaching the screen.
	VideoReport(Option<Arc<moq_mux::report::Received>>),
	/// New media is queued; redraw.
	Wake,
	/// Stop now: Ctrl-C, or the transport is gone and there is nothing more coming.
	Finished,
	/// The origin closed, so the broadcast can never come back. Present what is
	/// still queued, then stop.
	Ended,
	Failed(String),
	/// Audio resumed after a declared silence.
	Utterance(moq_audio::playout::Utterance),
	/// Received audio the player discarded rather than played to bound its
	/// delay: skipped at the fast threshold, or refused by a full sink. `skips`
	/// counts the spells it started, each one jump however many frames it spans.
	Trimmed {
		audio: Duration,
		skips: u64,
	},
}

/// The presenter the media task wakes, and the speaker it opens.
pub(super) trait Output: Clone + Send + Sync + 'static {
	/// An open speaker, closed once it and every sink from it are dropped. Every
	/// sink opened from one mixes on the same device stream.
	type Speaker: moq_audio::playout::Output + Clone;

	/// Open the speaker.
	fn speaker(&self) -> impl Future<Output = anyhow::Result<Self::Speaker>> + Send;

	/// Wake the presenter if it is still running.
	fn send(&self, event: Event);

	/// What to decode video as for the renderer, once its device is open.
	fn render(&self) -> impl Future<Output = moq_video::Output> + Send;
}

/// One stream of PCM on its way to the speaker.
pub(super) type Sink<O> = <<O as Output>::Speaker as moq_audio::playout::Output>::Sink;

/// What a successful present will show, preserved across surface retries.
#[derive(Default)]
enum Paint {
	#[default]
	Repeat,
	Poster,
	Scheduled,
}

/// The window and terminal use the same schedule, queue backpressure and feedback.
pub(super) struct Pictures {
	video: Arc<Mutex<VecDeque<Picture>>>,
	presentation: Consumer,
	drained: Arc<Notify>,
	report: Option<Screen>,
	paint: Paint,
	next: Option<Instant>,
	pub(super) ending: bool,
}

impl Pictures {
	pub fn new(video: Arc<Mutex<VecDeque<Picture>>>, presentation: Consumer, drained: Arc<Notify>) -> Self {
		Self {
			video,
			presentation,
			drained,
			report: None,
			paint: Paint::Repeat,
			next: None,
			ending: false,
		}
	}

	/// Whether to continue presenting, including draining the tail on EOF.
	pub fn event(&mut self, event: Event) -> anyhow::Result<bool> {
		match event {
			Event::VideoReport(report) => {
				self.report = report.map(|report| Screen {
					report,
					state: ScreenState::Starting,
				})
			}
			Event::Finished => return Ok(false),
			Event::Ended => self.ending = true,
			Event::Failed(err) => anyhow::bail!(err),
			Event::Wake | Event::Utterance(_) | Event::Trimmed { .. } => {}
		}
		Ok(true)
	}

	pub fn ended(&self, visible: bool) -> bool {
		self.ending && (!visible || self.video.lock().unwrap().is_empty())
	}

	pub fn deadline(&mut self, now: Instant) -> Option<Instant> {
		if let Some(screen) = &mut self.report {
			screen.sample(now);
		}
		self.next
			.into_iter()
			.chain(self.report.as_ref().and_then(Screen::deadline))
			.min()
	}

	/// Select a new frame, keeping a poster's scheduled turn in the queue.
	pub fn select(&mut self) -> Option<moq_video::Frame> {
		let mut video = self.video.lock().unwrap();
		self.next = None;
		let front = video.front()?;
		let now = Instant::now();
		let cutoff = match front {
			Picture::First(_) | Picture::Poster(_) => now,
			Picture::Next(_) => now.saturating_add(VIDEO_EARLY_TOLERANCE),
		};
		let frame = if let Some(index) = self.presentation.present(video.iter().map(Picture::timestamp), cutoff) {
			if let Some(screen) = &self.report
				&& index > 0
			{
				// The poster was already shown, even if we missed its scheduled turn.
				let skipped = index - usize::from(matches!(front, Picture::Poster(_)));
				screen.report.late(skipped as u64);
			}
			self.paint = Paint::Scheduled;
			let due = video.drain(..=index).next_back();
			self.drained.notify_one();
			due.and_then(Picture::into_frame)
		} else if let Some(first @ Picture::First(_)) = video.front_mut() {
			let at = first.timestamp();
			self.paint = Paint::Poster;
			std::mem::replace(first, Picture::Poster(at)).into_frame()
		} else {
			None
		};
		self.next = video.front().and_then(|frame| self.presentation.due(frame.timestamp()));
		frame
	}

	pub fn shown(&mut self) {
		let paint = std::mem::take(&mut self.paint);
		if let Some(screen) = &mut self.report {
			match paint {
				Paint::Repeat => {}
				Paint::Poster => {
					// A fresh encoder can start in the same rendition.
					screen.report.resume();
					screen.state = ScreenState::Starting;
				}
				Paint::Scheduled => screen.shown(Instant::now()),
			}
		}
	}

	pub fn discard(&mut self) {
		self.paint = Paint::Repeat;
	}
}

/// Video feedback starts at the first scheduled picture and ends with the rendition.
struct Screen {
	report: Arc<moq_mux::report::Received>,
	state: ScreenState,
}

enum ScreenState {
	Starting,
	Playing { deadline: Instant },
	Stalled,
}

impl Screen {
	fn deadline(&self) -> Option<Instant> {
		match self.state {
			ScreenState::Playing { deadline } => Some(deadline),
			_ => None,
		}
	}

	fn sample(&mut self, now: Instant) {
		if let Some(deadline) = self.deadline()
			&& now >= deadline
		{
			self.report.stall(deadline);
			self.state = ScreenState::Stalled;
		}
	}

	fn shown(&mut self, now: Instant) {
		self.sample(now);
		if matches!(self.state, ScreenState::Stalled) {
			self.report.resume();
		}
		// As in @moq/watch: half a second without another picture after playback starts.
		self.state = ScreenState::Playing {
			deadline: now.saturating_add(Duration::from_millis(500)),
		};
	}
}

impl Drop for Screen {
	fn drop(&mut self) {
		self.sample(Instant::now());
		if matches!(self.state, ScreenState::Stalled) {
			self.report.resume();
		}
	}
}

#[cfg(test)]
mod test;
