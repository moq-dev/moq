//! Receive encoded video independently of the paced decoder and window.
#![cfg_attr(
	not(test),
	expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")
)]

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::task::Poll;

use super::VideoQueue;
use crate::media::delay_changed;
use std::time::Duration;

use kio::clock::Instant;
use moq_mux::container::{DELAY_MAX, Frame, Read};
#[cfg(test)]
use moq_mux::estimate::Mode;
use moq_mux::estimate::Target;

use crate::buffer::Buffer;
use crate::output::{Event, Output};
use moq_mux::sync::Producer as Presentation;

/// A few surfaces, independent of the requested playout delay. A codec batch
/// that overflows it waits beside the queue rather than pushing out pictures
/// the window has yet to show.
pub(crate) const MAX_FRAMES: usize = 3;
/// How long before the earliest owed picture is due to feed the codec.
const DECODE_AHEAD: Duration = Duration::from_millis(100);

/// One playback of a rendition, which tells its pictures from those of the rendition it replaced.
#[derive(Clone, Default)]
pub(crate) struct Run(Arc<()>);

impl PartialEq for Run {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

/// A decoded picture waiting for its turn, and the run that decoded it.
pub(crate) struct Picture {
	pub run: Run,
	pub kind: PictureKind,
}

/// The display keeps the poster texture. Its queue entry still follows the shared clock.
pub(crate) enum PictureKind {
	First { frame: moq_video::Frame, restart: bool },
	Next { frame: moq_video::Frame, restart: bool },
	Poster(moq_net::Timestamp),
}

impl Picture {
	pub fn into_frame(self) -> Option<moq_video::Frame> {
		match self.kind {
			PictureKind::First { frame, .. } | PictureKind::Next { frame, .. } => Some(frame),
			PictureKind::Poster(_) => None,
		}
	}

	pub fn timestamp(&self) -> moq_net::Timestamp {
		match &self.kind {
			PictureKind::First { frame, .. } | PictureKind::Next { frame, .. } => frame.timestamp,
			PictureKind::Poster(at) => *at,
		}
	}

	pub(crate) fn restart(&self) -> bool {
		matches!(
			self.kind,
			PictureKind::First { restart: true, .. } | PictureKind::Next { restart: true, .. }
		)
	}

	fn mark_restart(&mut self) {
		match &mut self.kind {
			PictureKind::First { restart, .. } | PictureKind::Next { restart, .. } => *restart = true,
			PictureKind::Poster(_) => {}
		}
	}
}

/// What the decode loop does next.
enum Step {
	/// Sleep until the instant, or until the buffer or the window changes.
	Wait(Option<Instant>),
	Decode,
	/// The track ended: drain what the codec still holds.
	Flush,
	/// The front segment drained: start the next one.
	Next,
}

/// When the window's queue has room for another picture, or `None` if it does
/// now.
///
/// The window presents the newest due picture, so a full queue's oldest one
/// is skipped anyway once the next falls due. Making room then keeps a
/// stalled window from stalling decode without dropping a picture a live one
/// would show.
fn vacancy(queue: &VecDeque<Picture>, presentation: &moq_mux::sync::VideoSchedule) -> Option<Instant> {
	if queue.len() < MAX_FRAMES {
		return None;
	}
	queue.get(1).and_then(|frame| presentation.due(frame.timestamp()))
}

type Track = moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>;

/// The window's shared state and the subscription's encoded retention budget.
pub(crate) struct Video<O> {
	pub report: Option<Arc<moq_mux::report::Received>>,
	pub presentation: Presentation,
	pub frames: kio::Shared<VideoQueue>,
	pub output: O,
	pub max_delay: Duration,
	/// The fixed playout delay, zero under auto; a shared delay past it grows every budget by the excess.
	pub min_delay: Duration,
	/// The encoded memory held before reading stops: [`MAX_HELD`](crate::buffer::MAX_HELD).
	pub max_held: usize,
	/// The rendition's catalog `delay`, added to the measured target.
	pub delay: kio::Consumer<Option<Duration>>,
	/// The rendition's inclusive presentation start.
	pub start: Option<Duration>,
	/// The rendition's exclusive presentation end, which may tighten while it plays.
	pub control: Control,
}

/// Live presentation end for a native video rendition.
#[derive(Clone)]
pub(crate) struct Control(kio::Shared<Option<Duration>>);

impl Control {
	pub(crate) fn new(end: Option<Duration>) -> Self {
		Self(kio::Shared::new(end))
	}

	pub(crate) fn set_end(&self, end: Option<Duration>) {
		let Some(end) = end else {
			return;
		};
		let mut current = self.0.lock();
		if current.is_some_and(|current| end >= current) {
			return;
		}
		*current = Some(end);
	}

	pub(crate) fn end(&self) -> Option<Duration> {
		*self.0.read()
	}

	pub(crate) async fn end_changed(&self, seen: Option<Duration>) -> Option<Duration> {
		*self
			.0
			.wait(|end| if **end != seen { Poll::Ready(()) } else { Poll::Pending })
			.await
	}
}

/// Resolves once the clock passes `end`, after which nothing before it can still show.
async fn window_closed(clock: &moq_mux::sync::Consumer, end: Option<Duration>) {
	let Some(end) = end.and_then(|end| moq_net::Timestamp::try_from(end).ok()) else {
		return std::future::pending().await;
	};
	loop {
		let schedule = clock.schedule();
		let due = schedule.due(end);
		tokio::select! {
			() = kio::clock::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => return,
			_ = clock.changed(schedule) => {}
		}
	}
}

/// The production sink and the deterministic decoders used by tests.
pub(crate) trait Decoder: Send {
	/// Submit one frame, whose pictures `receive` returns.
	fn decode(&mut self, frame: Frame) -> impl Future<Output = anyhow::Result<()>> + Send;
	/// Mark the end of input, so `receive` returns every picture the codec holds.
	fn flush(&mut self) -> impl Future<Output = anyhow::Result<()>> + Send;
	/// Pop the next ready picture, in display order.
	fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>>;
	/// The backend decoding, for logs.
	fn name(&self) -> &str {
		std::any::type_name::<Self>()
	}
}

impl Decoder for moq_video::decode::Sink {
	async fn decode(&mut self, frame: Frame) -> anyhow::Result<()> {
		Ok(self.decode(frame.payload, frame.timestamp, frame.keyframe).await?)
	}

	async fn flush(&mut self) -> anyhow::Result<()> {
		Ok(self.flush().await?)
	}

	fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
		Ok(self.receive()?)
	}

	fn name(&self) -> &str {
		moq_video::decode::Sink::name(self)
	}
}

/// One encoder's media between declared ends. The codec drains each one before
/// decoding the next, which a fresh encoder opens with a keyframe.
#[derive(Default)]
struct Segment {
	media: Buffer,
	/// When its first picture arrived.
	arrived: Option<Instant>,
	restart: bool,
}

impl std::ops::Deref for Segment {
	type Target = Buffer;

	fn deref(&self) -> &Buffer {
		&self.media
	}
}

impl std::ops::DerefMut for Segment {
	fn deref_mut(&mut self) -> &mut Buffer {
		&mut self.media
	}
}

/// The earlier of two timestamps, `a` when they don't compare: [`moq_net::Timestamp`] has no `Ord`.
fn earlier(a: moq_net::Timestamp, b: moq_net::Timestamp) -> moq_net::Timestamp {
	if b < a { b } else { a }
}

/// A presentation timestamp, ordered by time.
///
/// [`moq_net::Timestamp`] has no `Ord`, since an unscaled one orders against no scaled one.
/// Video timestamps are scaled, and scaled ones order totally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ordered(moq_net::Timestamp);

impl Ord for Ordered {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.0.partial_cmp(&other.0).unwrap_or(std::cmp::Ordering::Equal)
	}
}

impl PartialOrd for Ordered {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl<O: Output> Video<O> {
	/// How much longer than its own budgets video retains media once playback
	/// trails the reference by `shared`, whichever track's target set it.
	fn held(&self, shared: Duration) -> Duration {
		shared.saturating_sub(self.min_delay)
	}

	/// A subscription's budget with `held` on top of its own.
	fn budget(&self, held: Duration) -> moq_mux::container::Delay {
		moq_mux::container::Delay {
			min: Some(self.min_delay + held),
			max: Some(self.max_delay.saturating_add(held)),
		}
	}

	/// Play `track` through `decoder`.
	#[cfg(test)]
	pub async fn run<D: Decoder>(self, track: Track, decoder: D) -> anyhow::Result<bool> {
		let target = Target::new(Mode::Fixed(self.min_delay), None);
		self.resume(None, track, decoder, kio::Lock::new(target)).await
	}

	/// Play `track` through `decoder`, starting with `first`, already read from it. Reports whether
	/// playback stopped at the end [`Control`] declares, rather than with the track.
	pub fn resume<D: Decoder>(
		self,
		first: Option<Read>,
		track: Track,
		decoder: D,
		estimate: kio::Lock<Target>,
	) -> impl Future<Output = anyhow::Result<bool>> {
		// Take over the target before the outgoing rendition stops, even
		// though its decoder must release the picture queue before we run.
		let role = self.presentation.track(moq_mux::container::Kind::Video);
		let delay = *self.delay.read();
		self.target(&role, &estimate.lock(), delay);
		self.play(first, track, decoder, estimate, role, delay)
	}

	fn target(&self, role: &moq_mux::sync::Track, estimate: &Target, delay: Option<Duration>) {
		if !estimate.is_auto() {
			return;
		}
		let total = estimate.playout(delay);
		let network = estimate.delay().min(total);
		let delay = moq_mux::sync::Delay {
			network,
			extra: total.saturating_sub(network),
		};
		if role.set_estimated_delay(delay, Duration::ZERO, Instant::now()) {
			self.frames.lock().wake();
			self.output.send(Event::Wake);
		}
	}

	async fn play<D: Decoder>(
		self,
		mut first: Option<Read>,
		mut track: Track,
		mut decoder: D,
		estimate: kio::Lock<Target>,
		role: moq_mux::sync::Track,
		mut encoder: Option<Duration>,
	) -> anyhow::Result<bool> {
		struct Screen<'a, O: Output>(&'a O);
		impl<O: Output> Drop for Screen<'_, O> {
			fn drop(&mut self) {
				self.0.send(Event::VideoReport(None));
			}
		}
		let _screen = self.report.as_ref().map(|report| {
			self.output.send(Event::VideoReport(Some(report.clone())));
			Screen(&self.output)
		});
		let run = Run::default();
		let control = self.control.clone();
		let closed = std::sync::atomic::AtomicBool::new(false);
		// One segment per encoder between declared ends, oldest first.
		let buffers = kio::Shared::new(VecDeque::from([Segment::default()]));
		let receive = async {
			let auto = estimate.lock().is_auto();
			// The receiver can drain several pictures in one turn before the
			// decoder runs. Keep its decode lead locally so a short target
			// cannot evict their keyframe. The wire still follows the clock.
			let retention = |held| {
				let budget: Duration = self.max_delay.saturating_add(held);
				if auto { budget.max(DECODE_AHEAD) } else { budget }
			};
			let target = |delay| self.target(&role, &estimate.lock(), delay);
			// Every budget follows the shared delay, whichever track set it, or media
			// the later schedule still waits for would be evicted first.
			let schedule = self.presentation.consume();
			let mut shared = schedule.delay();
			let mut held = Duration::ZERO;
			let mut declared_end = control.end();
			let follow = |track: &mut Track, held: &mut Duration, shared: Duration| {
				let next = self.held(shared);
				if next != *held {
					*held = next;
					track.set_delay(self.budget(next));
				}
			};
			follow(&mut track, &mut held, shared);
			// The group of a declared end no later group has followed yet. The media
			// buffered before the end still plays out.
			let mut end = None;
			// The first group opening at or past the window's end. Its leading pictures may still
			// present before the end, but no later group's do.
			let mut beyond = None;
			// Whether reading stopped at the window's end.
			let mut window = false;
			// The latest picture read, and the shortest step between two that were each the latest.
			let mut last: Option<Duration> = None;
			let mut step: Option<Duration> = None;
			// Whether the track finished with its last picture lasting to the window's end, which the
			// clock has yet to pass.
			let mut finished = false;
			// Track error deferred until decode drains already-buffered encoded pictures.
			let mut receive_err = None;

			loop {
				// Stop reading while media queued behind the front segment arrived more
				// than the age budget ago, as behind a decoder slower than real time, so
				// the subscription evicts the excess. Each segment ages out only its own
				// media, so without this the queue would grow a segment per restart. The front
				// segment keeps a group past the budget until a later keyframe, so one that
				// spans the longest delay a player may ask for stops the reading too. So does
				// what every segment holds together: timestamps can repeat or crowd, so no span
				// bounds memory. Nothing held is shed for it, since the oldest is due next.
				let full = |buffers: &VecDeque<Segment>, held| {
					buffers
						.iter()
						.skip(1)
						.filter(|segment| segment.oldest().is_some())
						.filter_map(|segment| segment.arrived)
						.min()
						.is_some_and(|arrived| arrived.elapsed() > retention(held))
						|| buffers
							.iter()
							.any(|segment| segment.span() > retention(held).max(DELAY_MAX))
						|| buffers.iter().map(|segment| segment.held()).sum::<usize>() > self.max_held
				};
				let mut over = false;
				while !over && full(&buffers.read(), held) {
					tokio::select! {
						_ = buffers.wait(|queue| if full(queue, held) { Poll::Pending } else { Poll::Ready(()) }) => {}
						Ok(next) = delay_changed(&self.delay, encoder) => {
							encoder = next;
							target(encoder);
						}
						delay = role.delay_changed(shared) => {
							shared = delay;
							follow(&mut track, &mut held, shared);
						}
						_end = control.end_changed(declared_end) => {
							declared_end = control.end();
							continue;
						}
						() = window_closed(&schedule, declared_end) => over = true,
					}
				}
				let read = if over {
					window = true;
					None
				} else if let Some(read) = first.take() {
					Some(read)
				} else {
					let read = tokio::select! {
						read = track.read(), if !finished => match read {
							Ok(read) => read,
							Err(err) => {
								receive_err = Some(err);
								None
							}
						},
						Ok(next) = delay_changed(&self.delay, encoder) => {
							encoder = next;
							target(encoder);
							continue;
						}
						delay = role.delay_changed(shared) => {
							shared = delay;
							follow(&mut track, &mut held, shared);
							continue;
						}
						_end = control.end_changed(declared_end) => {
							declared_end = control.end();
							continue;
						}
						() = window_closed(&schedule, declared_end) => {
							window = true;
							None
						}
					};
					if let Some(item) = &read
						&& auto
					{
						let changed = {
							let mut current = estimate.lock();
							let before = current.delay();
							current.read(&track, item);
							current.delay() != before
						};
						if changed {
							encoder = *self.delay.read();
							target(encoder);
							shared = schedule.delay();
							follow(&mut track, &mut held, shared);
						}
					}
					read
				};
				// A finished track that filled its window leaves it at the end, as an open one does. Only
				// one that finished sooner leaves the rest to another rendition.
				if read.is_none()
					&& !window && receive_err.is_none()
					&& let Some((last, end)) = last.zip(declared_end)
					&& last.saturating_add(step.unwrap_or_default().max(DECODE_AHEAD)) >= end
				{
					finished = true;
					buffers.lock().back_mut().unwrap().ended = true;
					self.frames.lock().wake();
					continue;
				}
				if let Some(Read::Frame { frame, .. }) = &read
					&& let Ok(at) = Duration::try_from(frame.timestamp)
					&& last.is_none_or(|last| at > last)
				{
					let since = last.map(|last| at - last);
					step = step.into_iter().chain(since).min();
					last = Some(at);
				}
				let read = read.filter(|read| {
					if let (Read::Frame { group, frame, .. }, Some(end)) = (read, declared_end)
						&& frame.keyframe && Duration::try_from(frame.timestamp).is_ok_and(|at| at >= end)
					{
						window = *beyond.get_or_insert(*group) < *group;
					}
					!window
				});
				let pictures_restart = self
					.frames
					.read()
					.pictures
					.iter()
					.any(|picture| picture.restart() && picture.run == run);
				let mut buffers = buffers.lock();
				let before = buffers.front().unwrap().generation;
				let ended = match read {
					Some(Read::Frame { group, frame, .. }) => {
						// Only a group later than a declared end's starts the next encoder, as
						// in `@moq/watch`: the stopped encoder's own group may still follow it.
						if end.take_if(|end| group > *end).is_some() {
							// A superseded segment never receives another picture, so one still
							// waiting for its keyframe has nothing to decode.
							let mut index = 1;
							while index < buffers.len() {
								if buffers[index].oldest().is_some() {
									index += 1;
								} else {
									buffers.remove(index);
								}
							}
							let generation = buffers.back().unwrap().generation.saturating_add(1);
							buffers.push_back(Segment::default());
							buffers.back_mut().unwrap().generation = generation;
							buffers.back_mut().unwrap().restart = true;
							// Another timeline: its arrivals stop holding the clock until this one.
							role.reset();
						}
						if let Some(report) = &self.report {
							report.frame(frame.timestamp, frame.payload.len());
						}
						if role.received(frame.timestamp, track.arrival().unwrap_or_else(Instant::now)) {
							self.output.send(Event::Wake);
						}
						let back = buffers.back_mut().unwrap();
						let late = back.push(frame, retention(held));
						if let Some(report) = &self.report {
							report.late(late as u64);
						}
						back.arrived.get_or_insert_with(Instant::now);
						false
					}
					// Lost media discards every picture still buffered. An end declared
					// before the loss still holds, as on the audio side: a later group comes
					// from the replacement encoder.
					Some(Read::Gap { .. }) => {
						let restart = buffers.iter().any(|buffer| buffer.restart) || pictures_restart;
						buffers.clear();
						buffers.push_back(Segment::default());
						let front = buffers.front_mut().unwrap();
						front.generation = before + 1;
						front.restart = restart;
						front.ended = end.is_some();
						role.reset();
						false
					}
					Some(Read::End { group, .. }) => {
						end = Some(group);
						buffers.back_mut().unwrap().ended = true;
						false
					}
					// A read kind added later carries no picture.
					Some(_) => false,
					None => {
						closed.store(true, std::sync::atomic::Ordering::Relaxed);
						if let Some(end) = declared_end {
							for segment in buffers.iter_mut() {
								segment.truncate(end);
							}
						}
						buffers.back_mut().unwrap().ended = true;
						true
					}
				};
				let buffer = buffers.front().unwrap();
				let generation_changed = buffer.generation != before;
				let bytes = buffer.bytes;
				let frame_count = buffer.frames.len();
				drop(buffers);
				if generation_changed {
					self.frames.lock().pictures.clear();
					self.output.send(Event::Wake);
				}
				tracing::trace!(bytes, frames = frame_count, "buffered encoded video");
				self.frames.lock().wake();
				if ended {
					break;
				}
			}
			Ok::<_, anyhow::Error>((window, receive_err))
		};
		let decode = async {
			let mut between_segments = false;
			// Loss and eviction keep the current timeline. Only a new encoder gets a new poster.
			let mut first = true;
			let mut restart_pending = false;
			let on_error = |_: &anyhow::Error| {
				if let Some(report) = &self.report {
					report.error();
				}
			};
			let receive_picture = |decoder: &mut D| {
				let picture = decoder.receive().inspect_err(on_error)?;
				if picture.is_some()
					&& let Some(report) = &self.report
				{
					report.decoded();
				}
				Ok::<_, anyhow::Error>(picture)
			};
			// The generation the decoder's output belongs to, while it holds any.
			let mut generation = None;
			// Presentation times fed to the decoder that it has not returned yet.
			let mut held = BTreeSet::new();
			// Decoded pictures waiting for room in the window's queue.
			let mut pending = VecDeque::new();
			loop {
				let (current, oldest, ended) = {
					let buffers = buffers.lock();
					let buffer = buffers.front().unwrap();
					(buffer.generation, buffer.oldest(), buffer.ended)
				};
				if generation.is_some_and(|generation| generation != current) {
					// Whatever the codec still holds sits below the new floor, so it is
					// filtered on the way out and owes the window nothing.
					generation = None;
					held.clear();
					pending.clear();
					restart_pending = buffers.lock().front().unwrap().restart;
				}
				// Capture before checking room and the clock. A change between
				// this decision and parking must also cause a fresh decision.
				let seen;
				let step = {
					let mut frames = self.frames.lock();
					seen = frames.wake;
					let queue = &mut frames.pictures;
					// An end tightened since they were decoded takes them off the screen's queue too.
					if let Some(end) = control.end() {
						let outside = |at| Duration::try_from(at).is_ok_and(|at| at >= end);
						pending.retain(|frame: &moq_video::Frame| !outside(frame.timestamp));
						queue.retain(|picture| picture.run != run || !outside(picture.timestamp()));
					}
					let presentation = &self.presentation.consume().video();
					let now = Instant::now();
					let mut placed = false;
					while !pending.is_empty() && vacancy(queue, presentation).is_none_or(|at| at <= now) {
						if queue.len() >= MAX_FRAMES {
							let skipped = queue.pop_front();
							if let Some(skipped) = skipped.as_ref().filter(|skipped| skipped.restart()) {
								match queue.iter_mut().find(|picture| picture.run == skipped.run) {
									Some(next) => next.mark_restart(),
									None => restart_pending |= skipped.run == run,
								}
							}
							if let Some(report) = &self.report
								&& skipped.is_some_and(|skipped| !matches!(skipped.kind, PictureKind::Poster(_)))
							{
								report.late(1);
							}
						}
						let frame: moq_video::Frame = pending.pop_front().expect("checked by the loop");
						let index = queue.partition_point(|queued| queued.timestamp() <= frame.timestamp);
						let restart = restart_pending;
						restart_pending = false;
						if restart {
							buffers.lock().front_mut().unwrap().restart = false;
						}
						let kind = if first && queue.is_empty() {
							PictureKind::First { frame, restart }
						} else {
							PictureKind::Next { frame, restart }
						};
						first = false;
						queue.insert(index, Picture { run: run.clone(), kind });
						placed = true;
					}
					if placed {
						self.output.send(Event::Wake);
					}
					if !pending.is_empty() {
						Step::Wait(vacancy(queue, presentation))
					} else if first && queue.is_empty() && oldest.is_some() {
						// A reordering codec may need several inputs before it yields a poster.
						Step::Decode
					} else if let Some(oldest) = oldest {
						// Every access unit up to the earliest picture still owed must be
						// decoded before that picture is due, however deep the stream
						// reorders or the codec holds pictures back.
						let owed = held.first().map_or(oldest, |held: &Ordered| earlier(oldest, held.0));
						let at = presentation
							.due(owed)
							.and_then(|at| at.checked_sub(DECODE_AHEAD))
							.max(vacancy(queue, presentation));
						match at.filter(|at| *at > now) {
							Some(at) => Step::Wait(Some(at)),
							None => Step::Decode,
						}
					} else if !ended {
						Step::Wait(None)
					} else if generation.is_some() {
						Step::Flush
					} else if closed.load(std::sync::atomic::Ordering::Relaxed) && buffers.lock().len() == 1 {
						break;
					} else {
						Step::Next
					}
				};
				let changed = self.frames.wait(|frames| {
					if frames.wake != seen {
						Poll::Ready(())
					} else {
						Poll::Pending
					}
				});
				match step {
					Step::Wait(Some(at)) => {
						tokio::select! {
							_ = kio::clock::sleep_until(at) => {},
							_ = changed => {},
						}
						continue;
					}
					Step::Wait(None) => {
						changed.await;
						continue;
					}
					Step::Decode => {
						let frame = buffers
							.lock()
							.front_mut()
							.unwrap()
							.pop()
							.expect("no await since inspecting the buffer");
						generation = Some(current);
						held.insert(Ordered(frame.timestamp));
						// Never race a codec call: cancelling Sink::decode poisons it. The
						// joined receiver continues observing arrivals during this await.
						decoder.decode(frame).await.inspect_err(on_error)?;
					}
					Step::Next => {
						let next = {
							let mut buffers = buffers.lock();
							// A replacement is empty until its first keyframe; one a later
							// replacement already follows never gets it.
							while buffers.len() > 2 && buffers[1].oldest().is_none() {
								buffers.remove(1);
							}
							let next = buffers.get(1).is_some_and(|next| next.oldest().is_some());
							if next {
								buffers.pop_front();
							}
							next
						};
						if next {
							first = true;
							restart_pending = buffers.lock().front().unwrap().restart;
							if between_segments && let Some(report) = &self.report {
								self.output.send(Event::VideoReport(Some(report.clone())));
							}
							between_segments = false;
						} else {
							if closed.load(std::sync::atomic::Ordering::Relaxed) {
								break;
							}
							if !between_segments && self.report.is_some() {
								self.output.send(Event::VideoReport(None));
								between_segments = true;
							}
							changed.await;
						}
						continue;
					}
					Step::Flush => {
						let flushed = generation.take();
						held.clear();
						decoder.flush().await.inspect_err(on_error)?;
						// A gap during the await already discarded these pictures' generation.
						if flushed != Some(buffers.lock().front().unwrap().generation) {
							while receive_picture(&mut decoder)?.is_some() {}
							continue;
						}
					}
				}
				// A codec may return pictures it held across the keyframe that resumed a
				// skipped timeline, which no longer have a slot.
				let floor = buffers.lock().front().unwrap().floor;
				// A picture that doesn't compare with the floor isn't known to precede it.
				let below = |at: moq_net::Timestamp| {
					floor.is_some_and(
						|floor| matches!((at.as_micros(), floor.as_micros()), (Ok(at), Ok(floor)) if at < floor),
					)
				};
				while let Some(frame) = receive_picture(&mut decoder)? {
					// A codec returns display order, so a picture held before one it
					// returned was dropped rather than delayed.
					held.retain(|held| held.0 > frame.timestamp);
					let at = Duration::try_from(frame.timestamp).ok();
					let end = self.control.end();
					let in_window = at.is_none_or(|at| self.start.is_none_or(|start| at >= start))
						&& at.is_none_or(|at| end.is_none_or(|end| at < end));
					if in_window && !below(frame.timestamp) {
						pending.push_back(frame);
					}
				}
			}
			Ok::<_, anyhow::Error>(())
		};
		let ((window, receive_err), ()) = tokio::try_join!(receive, decode)?;
		if let Some(err) = receive_err {
			return Err(err.into());
		}
		Ok(window)
	}
}

#[cfg(test)]
pub(crate) mod tests;
