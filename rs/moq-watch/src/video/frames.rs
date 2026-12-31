//! The presenter's end of the picture queue: which decoded picture is due, and the
//! feedback its schedule produces.

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use moq_mux::sync::Consumer;

use super::{Picture, PictureKind, Run, VideoQueue};
use crate::player::{Shared, State};

/// How early a frame may be shown rather than waiting another wakeup for it.
/// Under a display's frame interval, so it can't be seen, but enough that timer
/// slop doesn't push every frame a whole refresh late.
const VIDEO_EARLY_TOLERANCE: Duration = Duration::from_millis(2);
/// What a successful present will show, preserved across surface retries.
#[derive(Default)]
enum Paint {
	#[default]
	Repeat,
	Poster(Floor),
	Scheduled(Floor),
}

/// A picture handed to the screen, which nothing at or before it replaces.
struct Floor {
	at: moq_net::Timestamp,
	/// The run that decoded it. Only this one starting over ends the timeline the picture is on.
	run: Run,
}

/// Decoded pictures, each handed out once the shared clock says it is due.
///
/// A presenter with a refresh of its own, such as a window, asks [`select`](Self::select)
/// for the picture to draw whenever it redraws, sleeps until [`deadline`](Self::deadline),
/// and reports with [`shown`](Self::shown) or [`discard`](Self::discard) whether the
/// picture reached the screen. One without, such as a recorder, awaits
/// [`next`](Self::next) instead. Either way the first picture of each new encoder
/// arrives at once as a poster, before it is due, so a join shows something while its
/// buffer fills; it keeps its scheduled turn in the queue.
///
/// The player keeps one queue, so take one of these per player.
pub struct Frames {
	video: kio::Shared<VideoQueue>,
	presentation: Consumer,
	shared: Arc<Shared>,
	wake: Wake,
	report: Option<Screen>,
	paint: Paint,
	/// The last picture handed to the screen on this continuous timeline.
	floor: Option<Floor>,
	/// The broadcast identity generation whose timeline the floor belongs to.
	identity_generation: u64,
	next: Option<Instant>,
	/// Armed by [`poll_next`](Self::poll_next) for the next picture or stall.
	sleep: Option<kio::clock::Sleep>,
}

impl Frames {
	pub(crate) fn new(video: kio::Shared<VideoQueue>, presentation: Consumer, shared: Arc<Shared>) -> Self {
		let wake = Wake::new(shared.state.consume());
		Self {
			video,
			presentation,
			shared,
			wake,
			report: None,
			paint: Paint::Repeat,
			floor: None,
			identity_generation: 0,
			next: None,
			sleep: None,
		}
	}

	/// What wakes a presenter that sleeps on another thread, such as a window's event loop.
	pub fn wake(&self) -> Wake {
		self.wake.clone()
	}

	/// Whether playback ended or failed and every picture queued before it was handed out.
	pub fn ended(&self) -> bool {
		let over = self.wake.state.read().status.is_over();
		over && self.video.read().pictures.is_empty()
	}

	/// When to [`select`](Self::select) again: once the next picture is due, or once a
	/// stalled picture counts as a stall.
	pub fn deadline(&mut self) -> Option<Instant> {
		self.follow_report();
		if let Some(screen) = &mut self.report {
			screen.sample(Instant::now());
		}
		self.next
			.into_iter()
			.chain(self.report.as_ref().and_then(Screen::deadline))
			.min()
	}

	/// The picture to draw now, or `None` to keep the one on screen: the newest one due,
	/// skipping those it passed, or a new encoder's first picture as a poster.
	pub fn select(&mut self) -> Option<moq_video::Frame> {
		self.follow_report();
		let mut video = self.video.lock();
		let mut index = 0;
		while let Some(picture) = video.pictures.get(index) {
			// A replacement's encoder may restart below the picture still up from the rendition it
			// replaced, which holds until the replacement has a newer one.
			let restart = picture.restart();
			let same_run = self.floor.as_ref().is_some_and(|floor| floor.run == picture.run);
			let poster = matches!(picture.kind, PictureKind::Poster(_));
			if restart && same_run {
				self.floor = None;
			}
			let Some(floor) = &self.floor else { break };
			if poster {
				// Keep the poster in place, but inspect what follows it. A replacement can decode
				// the same timestamp before the poster becomes due, and that duplicate must not
				// escape the floor filter.
				index += 1;
				continue;
			}
			if picture.timestamp() > floor.at {
				break;
			}
			video.pictures.remove(index);
			video.wake();
		}
		self.next = None;
		let front = video.pictures.front()?;
		let now = Instant::now();
		let cutoff = match front.kind {
			PictureKind::First { .. } | PictureKind::Poster(_) => now,
			PictureKind::Next { .. } => now.saturating_add(VIDEO_EARLY_TOLERANCE),
		};
		let frame = if let Some(index) = self
			.presentation
			.present_video(video.pictures.iter().map(Picture::timestamp), cutoff)
		{
			if let Some(screen) = &self.report
				&& index > 0
			{
				// The poster was already shown, even if we missed its scheduled turn.
				let skipped = index - usize::from(matches!(front.kind, PictureKind::Poster(_)));
				screen.report.late(skipped as u64);
			}
			let due = video.pictures.drain(..=index).next_back();
			video.wake();
			due.and_then(|picture| {
				self.paint = Paint::Scheduled(Floor {
					at: picture.timestamp(),
					run: picture.run.clone(),
				});
				picture.into_frame()
			})
		} else if let Some(first) =
			(video.pictures.front_mut()).filter(|front| matches!(front.kind, PictureKind::First { .. }))
		{
			let (at, run) = (first.timestamp(), first.run.clone());
			self.paint = Paint::Poster(Floor { at, run: run.clone() });
			let kind = PictureKind::Poster(at);
			std::mem::replace(first, Picture { run, kind }).into_frame()
		} else {
			None
		};
		self.next = video
			.pictures
			.front()
			.and_then(|frame| self.presentation.video().due(frame.timestamp()));
		frame
	}

	/// The picture [`select`](Self::select) handed out reached the screen.
	pub fn shown(&mut self) {
		let paint = std::mem::take(&mut self.paint);
		if let Some(screen) = &mut self.report {
			match paint {
				Paint::Repeat => {}
				Paint::Poster(_) => {
					// A fresh encoder can start in the same rendition.
					screen.report.resume();
					screen.state = ScreenState::Starting;
				}
				Paint::Scheduled(_) => screen.shown(Instant::now()),
			}
		}
		if let Paint::Poster(floor) | Paint::Scheduled(floor) = paint {
			self.floor = Some(floor);
		}
	}

	/// The picture [`select`](Self::select) handed out never reached the screen.
	pub fn discard(&mut self) {
		self.paint = Paint::Repeat;
	}

	/// The next picture once it is due, already counted as shown, or `None` once playback
	/// is over and every picture was handed out.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<moq_video::Frame>> {
		loop {
			// Taken before the queue is read, so media queued after it wakes this.
			let woken = matches!(self.wake.poll_changed(waiter), Poll::Ready(true));
			let frame = self.select();
			if !matches!(self.paint, Paint::Repeat) {
				self.shown();
			}
			if frame.is_some() {
				return Poll::Ready(frame);
			}
			if self.ended() {
				return Poll::Ready(None);
			}
			if woken {
				continue;
			}
			let Some(at) = self.deadline() else {
				self.sleep = None;
				return Poll::Pending;
			};
			let sleep = self.sleep.get_or_insert_with(|| kio::clock::sleep_until(at));
			if sleep.deadline() != at {
				sleep.reset(at);
			}
			if std::pin::Pin::new(sleep).poll(&mut waiter.context()).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// The rendition whose pictures this presents, as the player last reported it.
	fn follow_report(&mut self) {
		let identity = self.wake.state.read().identity_generation;
		if identity != self.identity_generation {
			self.identity_generation = identity;
			self.floor = None;
		}
		let report = self.shared.report.lock().unwrap().clone();
		let same = match (&report, &self.report) {
			(Some(report), Some(screen)) => Arc::ptr_eq(report, &screen.report),
			(None, None) => true,
			_ => false,
		};
		if !same {
			self.report = report.map(|report| Screen {
				report,
				state: ScreenState::Starting,
			});
		}
	}
}

/// Resolves each time a [`Frames`] may have something new: a picture queued, the clock
/// moved, or playback ended. Cheap to clone, so a presenter can wait on another thread.
#[derive(Clone)]
pub struct Wake {
	state: kio::Consumer<State>,
	/// The change last reported.
	seen: (u64, u64),
}

impl Wake {
	fn new(state: kio::Consumer<State>) -> Self {
		let seen = {
			let state = state.read();
			(state.woken, state.revision)
		};
		Self { state, seen }
	}

	/// Resolves with `true` once something changed since the last time it did, or with
	/// `false` once the player and its [`Frames`] are gone.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<bool> {
		let seen = self.seen;
		match self.state.poll(waiter, |state| {
			let now = (state.woken, state.revision);
			if now != seen { Poll::Ready(now) } else { Poll::Pending }
		}) {
			Poll::Ready(Ok(now)) => {
				self.seen = now;
				Poll::Ready(true)
			}
			Poll::Ready(Err(_)) => Poll::Ready(false),
			Poll::Pending => Poll::Pending,
		}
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
