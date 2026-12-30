//! An async, latest-frame channel shared by every capture backend.
//!
//! Backends produce frames from a foreign thread (the macOS delegate dispatch
//! queue, or the V4L2 / Media Foundation pump thread) via the synchronous
//! [`push_at`](FrameChannel::push_at); the encode loop consumes them with the async
//! [`recv`](FrameChannel::recv). Because `recv` is a real `.await`, dropping the
//! capture future cancels it promptly, which is what makes capture cancel-safe:
//! the [`Stream`](super::Stream) drops, the device is released, and no
//! blocking thread is left pinned.
//!
//! A screen delivers only when its picture changes, so its channel
//! [repeats](FrameChannel::repeating) the last frame while the screen is still.

use kio::clock::Instant;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::frame::{Frame, Surface};
use crate::{Error, Size};
use moq_net::Timestamp;

/// The longest a still screen goes without a frame. A player shows a stall after
/// 500 ms without one, and a viewer joining mid-stillness waits for the next
/// frame to open its group. An unchanged picture encodes as a skip frame of a
/// few dozen bytes, so this costs next to nothing.
const REPEAT: Duration = Duration::from_millis(250);

/// Lets frames through at most once per interval while tolerating ordinary
/// delivery jitter. The next slot advances from the previous deadline, so
/// frames arriving slightly early do not halve the requested rate.
struct Pace {
	interval: Duration,
	next: Option<Instant>,
}

impl Pace {
	#[cfg(any(apple_camera, linux_camera, windows_camera, test))]
	fn new(framerate: crate::FrameRate) -> Self {
		Self {
			interval: framerate.interval(),
			next: None,
		}
	}

	/// Whether a frame arriving at `now` may use the next slot.
	fn take(&mut self, now: Instant) -> bool {
		let slot = self.next.unwrap_or(now);
		if now.saturating_add(self.interval / 8) < slot {
			return false;
		}
		self.next = Some(next_slot(slot, now, self.interval));
		true
	}
}

/// How long a live camera or screen can take to deliver its first frame.
#[cfg(any(apple_capture, all(target_os = "linux", feature = "pipewire"), test))]
pub(super) const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Host PTS and kio count from different origins. Transfer only the age of
/// the sample. A live frame older than the entire first-frame wait is more
/// likely on a different clock (e.g. a PipeWire stream starting at zero).
/// Use arrival for those samples and for missing or invalid times.
#[cfg(any(apple_capture, all(target_os = "linux", feature = "pipewire"), test))]
pub(super) fn captured_at(pts: Option<Duration>, host: Option<Duration>, now: Instant) -> Instant {
	host.and_then(|host| host.checked_sub(pts?))
		.filter(|&age| age <= FIRST_FRAME_TIMEOUT)
		.and_then(|age| now.checked_sub(age))
		.unwrap_or(now)
}

/// The producer/consumer rendezvous for a single capture session.
pub(super) struct FrameChannel {
	state: Mutex<State>,
	notify: Notify,
	epoch: Instant,
	/// Spacing between slots, including repeats. Cameras have their own cadence.
	interval: Option<Duration>,
}

struct Preview {
	width: Option<u32>,
	height: Option<u32>,
	pace: Option<Pace>,
	resize: crate::resize::Config,
}

impl Preview {
	fn prepare(&mut self, mut frame: Frame) -> Result<Option<Frame>, Error> {
		let now = Instant::now();
		if let Some(pace) = &mut self.pace
			&& !pace.take(now)
		{
			return Ok(None);
		}
		if self.width.is_some() || self.height.is_some() {
			let target = preview_size(frame.size(), self.width, self.height);
			if frame.size() != target {
				frame = frame.resize(target, &self.resize)?;
			}
		}
		Ok(Some(frame))
	}
}

/// Fit a camera frame inside the requested dimensions, preserving its aspect
/// ratio and never enlarging it. Camera surfaces and encoder sizes are even.
pub(super) fn preview_size(source: Size, width: Option<u32>, height: Option<u32>) -> Size {
	let even = |value: u64| (value.min(u64::from(u32::MAX)) as u32 & !1).max(2);
	let bound = Size::new(
		even(u64::from(width.unwrap_or(source.width)).min(u64::from(source.width))),
		even(u64::from(height.unwrap_or(source.height)).min(u64::from(source.height))),
	);
	let source_width = u64::from(source.width.max(1));
	let source_height = u64::from(source.height.max(1));
	if u64::from(bound.width) * source_height <= u64::from(bound.height) * source_width {
		Size::new(bound.width, even(u64::from(bound.width) * source_height / source_width))
	} else {
		Size::new(
			even(u64::from(bound.height) * source_width / source_height),
			bound.height,
		)
	}
}

/// The last frame [`recv`](FrameChannel::recv) returned, kept to repeat.
struct Held {
	/// `None` once [forgotten](FrameChannel::forget).
	surface: Option<Surface>,
	/// The next change and the next still-picture repeat, respectively.
	next: Instant,
	repeat: Instant,
}

struct Pending {
	frame: Frame,
	slot: Instant,
}

struct State {
	preview: Option<Preview>,
	frame: Option<Pending>,
	/// The last timestamp delivered, including repeats.
	last: Option<Timestamp>,
	/// Only a repeating channel holds one.
	held: Option<Held>,
	#[cfg(any(linux_camera, target_os = "windows", test))]
	native: Option<Native>,
	closed: bool,
	error: Option<Error>,
	/// Frames replaced before the consumer reached them.
	skipped: u64,
}

impl State {
	/// A late sample can predate a repeat or a camera frame stamped at arrival.
	/// Only frames the consumer actually saw constrain the next timestamp.
	fn advance(&mut self, mut timestamp: Timestamp) -> Result<Timestamp, Error> {
		if let Some(last) = self.last
			&& timestamp <= last
		{
			timestamp = last.checked_add(Timestamp::from_micros(1).unwrap())?;
		}
		self.last = Some(timestamp);
		Ok(timestamp)
	}
}

/// How a device's own timeline maps onto this stream's.
#[cfg(any(linux_camera, target_os = "windows", test))]
#[derive(Clone, Copy)]
struct Native {
	/// A device timestamp and the local time it was anchored to.
	source: Timestamp,
	local: Timestamp,
	/// The previous device timestamp, which the next must exceed to keep the anchor.
	last: Timestamp,
	/// The previous mapped timestamp, which a re-anchor must exceed.
	mapped: Timestamp,
}

impl FrameChannel {
	#[cfg(any(feature = "capture-camera", linux_screen, test))]
	pub(super) fn new() -> Arc<Self> {
		Self::build(None)
	}

	/// A change waits for the next slot, where the latest picture wins. When
	/// nothing changes, repeat after 250 ms or the frame interval, whichever is longer.
	#[cfg(any(repeating_screen, test))]
	pub(super) fn repeating(interval: Duration) -> Arc<Self> {
		Self::build(Some(interval))
	}

	fn build(interval: Option<Duration>) -> Arc<Self> {
		Arc::new(Self {
			state: Mutex::new(State {
				preview: None,
				frame: None,
				last: None,
				held: None,
				#[cfg(any(linux_camera, target_os = "windows", test))]
				native: None,
				closed: false,
				error: None,
				skipped: 0,
			}),
			notify: Notify::new(),
			epoch: Instant::now(),
			interval,
		})
	}

	#[cfg(any(apple_camera, linux_camera, windows_camera, test))]
	pub(super) fn preview(&self, config: &super::Config) {
		if !config.preview && config.framerate.is_none() {
			return;
		}
		self.state.lock().unwrap().preview = Some(Preview {
			width: config.preview.then_some(config.width).flatten(),
			height: config.preview.then_some(config.height).flatten(),
			pace: config.framerate.map(Pace::new),
			resize: crate::resize::Config {
				output: config.output,
				..Default::default()
			},
		});
	}

	/// Publish the latest frame, replacing one the consumer has not reached. Safe
	/// to call from the foreign producer thread; a no-op once closed.
	#[cfg(any(target_os = "linux", windows_camera, test))]
	pub(super) fn push(&self, frame: Surface) {
		self.push_at(frame, Instant::now());
	}

	#[cfg(any(apple_capture, target_os = "linux", windows_camera, test))]
	pub(super) fn push_at(&self, surface: Surface, captured: Instant) {
		self.publish(Frame::new(self.at(captured), surface));
	}

	/// Map a device-local timestamp into this stream's private timeline. The
	/// source epoch never escapes: its first sample is anchored to arrival.
	/// The blocking-device pump and WGC feed native timestamps; the mapping is
	/// also compiled for its host-side tests.
	///
	/// A device timeline that steps back or stalls (a driver restarting its clock
	/// at zero, or one reporting a constant) re-anchors that sample to arrival, or
	/// just past the last delivered timestamp if that is later, so the stream
	/// never rewinds or repeats a timestamp it already delivered.
	#[cfg(any(linux_camera, target_os = "windows", test))]
	pub(super) fn push_native(&self, surface: Surface, source: Timestamp) {
		self.push_native_at(surface, source, Instant::now());
	}

	#[cfg(any(linux_camera, target_os = "windows", test))]
	fn push_native_at(&self, surface: Surface, source: Timestamp, arrived: Instant) {
		let arrived = self.at(arrived);
		let mut state = self.state.lock().unwrap();
		if state.closed {
			return;
		}
		// A backlog drained faster than real time maps ahead of arrival, so a
		// re-anchor floors strictly above the last delivered timestamp. A device
		// clock that jumped to the end of the timeline leaves no room above it.
		let floor = match state.native {
			None => arrived,
			Some(native) => match native.mapped.checked_add(Timestamp::from_micros(1).unwrap()) {
				Ok(next) if next > arrived => next,
				Ok(_) => arrived,
				Err(err) => {
					drop(state);
					return self.fail(err.into());
				}
			},
		};
		let anchor = match state.native {
			Some(native) if source > native.last => native,
			_ => Native {
				source,
				local: floor,
				last: source,
				mapped: floor,
			},
		};
		let timestamp = source
			.checked_sub(anchor.source)
			.and_then(|elapsed| anchor.local.checked_add(elapsed))
			.unwrap_or(floor);
		state.native = Some(Native {
			last: source,
			mapped: timestamp,
			..anchor
		});
		self.publish_locked(&mut state, Frame::new(timestamp, surface));
		drop(state);
		self.notify.notify_one();
	}

	#[cfg(any(apple_capture, target_os = "linux", windows_camera, test))]
	fn publish(&self, frame: Frame) {
		let mut state = self.state.lock().unwrap();
		if state.closed {
			return;
		}
		self.publish_locked(&mut state, frame);
		drop(state);
		self.notify.notify_one();
	}

	/// Transform a camera frame before it enters the latest-frame slot, so a
	/// slow preview never retains an oversized picture.
	fn publish_locked(&self, state: &mut State, frame: Frame) {
		let frame = match &mut state.preview {
			Some(preview) => match preview.prepare(frame) {
				Ok(Some(frame)) => frame,
				Ok(None) => return,
				Err(error) => {
					state.frame = None;
					state.error = Some(error);
					state.closed = true;
					return;
				}
			},
			None => frame,
		};
		self.queue(state, frame);
	}

	fn queue(&self, state: &mut State, frame: Frame) {
		let now = Instant::now();
		let slot = state.held.as_ref().map_or(now, |held| held.next.max(now));
		// A change replaced before its slot was held back on purpose, not missed.
		if state.frame.replace(Pending { frame, slot }).is_some() && slot == now {
			state.skipped += 1;
		}
	}

	/// How many frames a newer one replaced before [`recv`](Self::recv) reached them.
	pub(super) fn skipped(&self) -> u64 {
		self.state.lock().unwrap().skipped
	}

	/// Whether [`recv`](Self::recv) reached the last frame pushed.
	#[cfg(all(test, feature = "openh264"))]
	pub(super) fn taken(&self) -> bool {
		self.state.lock().unwrap().frame.is_none()
	}

	/// Stop repeating until the next frame, because the last picture no longer
	/// stands: the source resized, minimized, or blanked, or freed the buffer it
	/// lives in. A frame the consumer has not reached yet is the same stale
	/// picture, so it goes too.
	#[cfg(any(repeating_screen, test))]
	pub(super) fn forget(&self) {
		let mut state = self.state.lock().unwrap();
		state.frame = None;
		if let Some(held) = &mut state.held {
			held.surface = None;
		}
	}

	/// Mark the source ended, so a parked [`recv`](Self::recv) returns `None`.
	#[cfg(any(feature = "capture-camera", desktop_screen, test))]
	pub(super) fn close(&self) {
		let mut state = self.state.lock().unwrap();
		state.closed = true;
		drop(state);
		self.wake();
	}

	/// Whether the source ended, by [`close`](Self::close) or [`fail`](Self::fail).
	#[cfg(any(desktop_screen, test))]
	pub(super) fn closed(&self) -> bool {
		self.state.lock().unwrap().closed
	}

	/// End the source with an error. Any pending frame is discarded so source
	/// removal or revoked permission reaches the consumer immediately.
	pub(super) fn fail(&self, error: Error) {
		let mut state = self.state.lock().unwrap();
		if state.closed {
			return;
		}
		state.frame = None;
		state.error = Some(error);
		state.closed = true;
		drop(state);
		self.wake();
	}

	/// Wake the single consumer, retaining a permit if it has not parked yet.
	///
	/// `notify_waiters` would drop the wakeup on the floor here: `recv` builds
	/// its `Notified` before taking the lock but only registers it when the
	/// future is first polled, so a terminal state set from the producer thread
	/// in that window would leave the consumer asleep forever.
	fn wake(&self) {
		self.notify.notify_one();
	}

	/// Await the latest frame, the terminal backend error, or `None` once closed.
	/// A repeating channel returns its last frame again, stamped now, once its
	/// interval passes without a new one.
	pub(super) async fn recv(&self) -> Result<Option<Frame>, Error> {
		loop {
			// Register for a wakeup before checking, so a `push` that races the
			// check still wakes this future (tokio's documented Notify pattern).
			let notified = self.notify.notified();
			let due = {
				let mut state = self.state.lock().unwrap();
				if let Some(error) = state.error.take() {
					return Err(error);
				}
				let now = Instant::now();
				if let Some(pending) = state.frame.take_if(|pending| now >= pending.slot) {
					return Ok(Some(self.hold(&mut state, pending, now)?));
				}
				if let Some(pending) = &state.frame {
					Some(pending.slot)
				} else if state.closed {
					return Ok(None);
				} else if let (
					Some(interval),
					Some(Held {
						surface: Some(surface),
						next,
						repeat,
					}),
				) = (self.interval, &mut state.held)
				{
					if now >= *repeat {
						// A repeat starts a fresh interval even when the consumer woke late.
						let surface = surface.retain().expect("only a retained surface is held");
						*next = now.saturating_add(interval);
						*repeat = now.saturating_add(interval.max(REPEAT));
						return Ok(Some(Frame::new(state.advance(self.at(now))?, surface)));
					}
					Some(*repeat)
				} else {
					None
				}
			};
			match due {
				Some(due) => drop(kio::clock::timeout_at(due, notified).await),
				None => notified.await,
			}
		}
	}

	/// Keep a copy of `frame` to repeat, if this channel repeats.
	fn hold(&self, state: &mut State, pending: Pending, now: Instant) -> Result<Frame, Error> {
		let Pending { mut frame, slot } = pending;
		frame.timestamp = state.advance(frame.timestamp)?;
		let Some(interval) = self.interval else {
			return Ok(frame);
		};
		state.held = Some(Held {
			surface: frame.surface.retain(),
			// Advance from the scheduled slot so timer rounding does not accumulate.
			// A consumer that missed a whole interval starts over without a burst.
			next: next_slot(slot, now, interval),
			repeat: now.saturating_add(interval.max(REPEAT)),
		});
		Ok(frame)
	}

	pub(super) fn now(&self) -> Timestamp {
		self.at(Instant::now())
	}

	/// An instant on this stream's timeline, clamped to its epoch.
	fn at(&self, instant: Instant) -> Timestamp {
		let micros = instant.saturating_duration_since(self.epoch).as_micros();
		let micros = u64::try_from(micros).unwrap_or(u64::MAX);
		Timestamp::from_micros(micros).expect("capture timestamp fits")
	}
}

/// Advance from the scheduled slot unless a whole interval was missed.
pub(super) fn next_slot(slot: Instant, now: Instant, interval: Duration) -> Instant {
	let next = slot.saturating_add(interval);
	if next <= now {
		now.saturating_add(interval)
	} else {
		next
	}
}

#[cfg(test)]
mod test;
