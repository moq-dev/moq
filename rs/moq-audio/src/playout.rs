//! Play a decoded track on a shared presentation clock.
//!
//! A [`Playout`] reads a [`decode::Consumer`] and places its audio where a
//! [`sync::Producer`] says each sample is due, so a native player's audio and
//! video share one clock, as `doc/concept/audio-jitter/SPEC.md` describes. It holds the
//! track's jitter target on that clock, anchors each write to when its media is
//! due, fills holes with silence and skips those too long to fill, plays a
//! declared silence as comfort noise until the next utterance is due, and resumes
//! a replacement track where the one it replaces ended.
//!
//! It writes to an [`Output`]: a `playback::Engine` (with the `playback`
//! feature), whose sinks mix on a device, or a [`Mix`], whose channels mix on a
//! [`bus`](crate::bus) a program clock advances. A [`Control`] steers it while it
//! runs, and an [`Observer`] reads what it played.
//!
//! ```no_run
//! # async fn example(
//! #     audio: moq_audio::decode::Consumer,
//! #     output: impl moq_audio::playout::Output,
//! # ) -> Result<(), moq_audio::Error> {
//! use moq_audio::playout::{self, Sink as _};
//!
//! let clock = moq_mux::sync::Producer::new(std::time::Duration::from_millis(100));
//! let playout = playout::Playout::new(audio, clock, output, playout::Config::default())?;
//! let control = playout.control();
//! // Plays until the track ends or `control.retire()`, then hands back the sink
//! // still holding its delay.
//! let tail = playout.run().await?;
//! tail.sink.finish().await;
//! # Ok(())
//! # }
//! ```
#![cfg_attr(
	not(test),
	expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")
)]

mod mix;
mod observe;
mod output;
mod timeline;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

// The ambient clock, which follows tokio's paused clock when a test drives it.
use kio::clock::Instant;
use moq_mux::sync;

pub use mix::{Channel, Mix};
pub use observe::{Observation, Observer, Playhead, Utterance};
pub use output::{Output, Sink, Stream};

use crate::decode::{self, Read};
use crate::{Error, Format};
use observe::Observing;
use timeline::Timeline;

/// The shallowest a sink opens: [`Config::latency`]'s floor, and the depth a sink
/// holds until its device reports a latency of its own. A ring with no depth at
/// all can never be read from.
pub const MIN_LATENCY: Duration = Duration::from_millis(50);

/// How long the device's highest reported output latency holds. A host's report
/// moves with where each callback lands, so the delay the clock holds for it
/// follows the peak rather than every reading, and falls once a lower latency,
/// as after a switch off a Bluetooth headset, has held this long.
const OUTPUT_WINDOW: Duration = Duration::from_secs(5);

/// Mono samples in a padding block. Always write at least one whole frame.
const SILENCE: usize = 960;

/// How often counters reach [`Config::report`] while nothing else folds them:
/// about once a second, as the hang draft asks of a producer.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// How far short of a catalog end the media reaching it may land: both are commonly stamped in
/// milliseconds.
const ROUNDING: Duration = Duration::from_millis(1);

/// How far past the shared delay the subscription observes
/// media, so every frame late enough to move the target is measured.
const REACH: Duration = Duration::from_secs(2);

/// The default [`Config::stretch`]: after a stall, audio trails the clock by up
/// to this much while it speeds back up, rather than skipping.
pub const DEFAULT_STRETCH: Duration = Duration::from_millis(200);

/// How a [`Playout`] places its track.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// The depth each sink opens on, which also sizes its ring: a fixed playout
	/// delay, or the floor under an estimated one. At least [`MIN_LATENCY`].
	pub latency: Duration,
	/// How far audio may trail the clock before it skips ahead, [`DEFAULT_STRETCH`]
	/// by default; zero turns the time stretch off.
	pub stretch: Duration,
	/// How far future media may arrive ahead of playback without advancing the clock.
	/// Defaults to zero. A larger lookahead on the clock takes precedence.
	pub lookahead: Duration,
	/// Where the track's presentation starts: media before it only primes the decoder.
	pub start: Option<Duration>,
	/// Where the media of the track this one replaces ended, so a join reaching
	/// back past it resumes there rather than replay what that track already played.
	pub resume: Option<Duration>,
	/// The rendition's feedback counters, which the consumer's reads and the
	/// sinks' underruns are folded into.
	pub report: Option<Arc<moq_mux::report::Received>>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			latency: MIN_LATENCY,
			stretch: DEFAULT_STRETCH,
			lookahead: Duration::ZERO,
			start: None,
			resume: None,
			report: None,
		}
	}
}

/// Steers a [`Playout`] while it runs: the catalog delay it holds, and when it
/// retires. Cheap to clone.
#[derive(Clone)]
pub struct Control(kio::Shared<Controls>);

#[derive(Default)]
struct Controls {
	delay: Option<Duration>,
	/// The live presentation end, when a catalog has tightened this rendition.
	end: Option<Duration>,
	retired: bool,
}

impl Control {
	/// Hold the rendition's catalog `delay` on top of the jitter target, at most
	/// [`DELAY_MAX`](moq_mux::container::DELAY_MAX) together with it.
	pub fn set_delay(&self, delay: Option<Duration>) {
		if self.0.read().delay != delay {
			self.0.lock().delay = delay;
		}
	}

	/// End the playout where it stands, as its track ending would: [`Playout::run`]
	/// hands back the sink with the delay it still holds.
	pub fn retire(&self) {
		if !self.0.read().retired {
			self.0.lock().retired = true;
		}
	}

	/// Tighten the rendition's exclusive presentation end while it runs. What the sink already
	/// accepted still plays.
	pub fn set_end(&self, end: Option<Duration>) {
		let current = self.0.read().end;
		let tighten = match (current, end) {
			(None, Some(_)) => true,
			(Some(current), Some(end)) => end < current,
			_ => false,
		};
		if tighten {
			self.0.lock().end = end;
		}
	}

	/// The currently declared exclusive presentation end, if any.
	pub fn end(&self) -> Option<Duration> {
		self.0.read().end
	}

	fn delay(&self) -> Option<Duration> {
		self.0.read().delay
	}

	/// The catalog delay once it differs from `seen`.
	fn poll_delay(&self, waiter: &kio::Waiter, seen: Option<Duration>) -> Poll<Option<Duration>> {
		let state = ready!(self.0.poll(waiter, |state| match state.delay != seen {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(state.delay)
	}

	fn poll_retired(&self, waiter: &kio::Waiter) -> Poll<()> {
		let _ = ready!(self.0.poll(waiter, |state| match state.retired {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(())
	}

	fn poll_end(&self, waiter: &kio::Waiter, seen: Option<Duration>) -> Poll<Option<Duration>> {
		let state = ready!(self.0.poll(waiter, |state| match state.end != seen {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(state.end)
	}
}

/// What a played-out track leaves: its sink, still holding a delay of audio, and
/// the media time where what it wrote ends. Keep the tail alive while finishing
/// its sink so video follows the automatic delay of the audio still sounding.
#[non_exhaustive]
pub struct Tail<S> {
	/// The last sink, which plays what it holds once [`finish`](Sink::finish)ed
	/// and cuts it off if dropped.
	pub sink: S,
	/// Where the media written ends, or the [`Config::resume`] point inherited
	/// when nothing was written. A replacement on the same timeline resumes here.
	pub end: Option<Duration>,
	/// Whether playback reached the end declared through [`Control::set_end`], rather than the
	/// track ending or [`Control::retire`] stopping it before then.
	pub closed: bool,
	_track: Option<sync::Track>,
}

/// Plays one decoded track on a shared clock. See the [module docs](self).
pub struct Playout<O: Output> {
	consumer: decode::Consumer,
	clock: sync::Producer,
	output: O,
	config: Config,
	control: Control,
	observing: Observing,
}

impl<O: Output> Playout<O> {
	/// Play `consumer` on `clock` through `output`.
	///
	/// The clock keeps one track per kind, so one playout holds its audio track at
	/// a time. Fails unless `consumer` decodes to [`Format::F32`], which every
	/// output takes.
	pub fn new(consumer: decode::Consumer, clock: sync::Producer, output: O, config: Config) -> Result<Self, Error> {
		let format = consumer.options().output.format;
		if format != Format::F32 {
			return Err(Error::Unsupported(format!(
				"a playout reads interleaved f32 (got {format:?})"
			)));
		}
		let mut config = config;
		config.lookahead = config.lookahead.max(clock.lookahead());
		let clock = clock.with_lookahead(config.lookahead);
		Ok(Self {
			consumer,
			clock,
			output,
			config,
			control: Control(kio::Shared::new(Controls::default())),
			observing: Observing::default(),
		})
	}

	/// The handle that steers it while it runs.
	pub fn control(&self) -> Control {
		self.control.clone()
	}

	/// The handle that reads what it played, which ends once [`run`](Self::run) returns.
	pub fn observe(&self) -> Observer {
		self.observing.observer()
	}

	/// Play until the track ends, or until [`Control::retire`], which ends it
	/// where it stands. Either way it hands back the sink with the delay it still holds.
	///
	/// Fails if the track does, or a sink can't be opened or written.
	pub async fn run(self) -> Result<Tail<O::Sink>, Error> {
		let Self {
			consumer,
			clock: presentation,
			mut output,
			config,
			control,
			mut observing,
		} = self;
		let Config {
			latency,
			stretch,
			lookahead,
			start: opens,
			resume,
			report,
		} = config;
		let latency = latency.max(MIN_LATENCY);
		let bound = stretch.max(lookahead);
		let stretch_bound = if stretch.is_zero() { Duration::ZERO } else { bound };

		// The playout delay is the consumer's to size, from how unevenly packets arrive,
		// and the sink is where it lives: a sample handed over now sounds that much
		// later. That estimate times each packet when `read` hands it over, so this
		// receiver never waits on the speaker between reads. Live playback lets
		// the callback stretch toward the target; a declared end plays comfort noise
		// until the next utterance is due. Each write anchors
		// the sink to when the shared clock says its media is due, so the callback
		// plays onto that clock in the steady state without letting a stall hold video.
		let mut consumer = Reading::new(consumer, report.clone());
		let role = presentation.track(moq_mux::container::Kind::Audio);
		// What the receiver read and the player has yet to place.
		let received = kio::Shared::new(Backlog::default());
		let max_delay = consumer.max_delay();
		let estimate = consumer.options().estimate;
		// A fixed target still includes the device floor and explicit catalog delay.
		// Hold it apart from arrivals so neither can acquire an inter-track offset.
		let fixed = (!estimate).then(|| presentation.track(moq_mux::container::Kind::Audio));
		let target_role = fixed.as_ref().unwrap_or(&role);
		let live = consumer.options().start == decode::Start::Latest;
		// The furthest this track's join reaches back, plus a warmup capped at DELAY_MAX: a Latest
		// one by its playout delay, which an estimate keeps within DELAY_MAX, and an Oldest one by
		// its max delay.
		let join_reach = match live {
			true => consumer.options().delay.min.unwrap_or_default(),
			false => max_delay,
		}
		.max(moq_mux::container::DELAY_MAX)
		.saturating_add(moq_mux::container::DELAY_MAX);
		let sample_rate = consumer.sample_rate();
		let layout = consumer.layout();
		let channels = layout.channels();
		let clock_cap = presentation.max_bound();
		let mut stream = Stream {
			sample_rate,
			layout,
			// The floor the sink opens on, and what sizes its ring, so a fixed delay
			// must fit from setup. An estimated target moves: update the callback's
			// target on each write and let it stretch received PCM to converge.
			latency,
			stretch,
			lookahead,
		};
		let mut sink = Reported::new(output.sink(stream.clone())?, report.clone(), &observing);

		// One sample across every channel, the unit a write has to stay aligned to.
		let stride = channels as usize * size_of::<f32>();
		let samples = |duration: Duration| (duration.as_secs_f64() * sample_rate as f64).round() as u64;
		let mut silence = Vec::new();

		// The most the sink holds, within what it has room for. A shared delay past
		// it, such as a slow video encoder's, stays encoded in the consumer until it
		// is due instead, so the sink never grows with the delay.
		// Keep one recovery window available to the callback, independent of
		// how far back the estimator reaches for encoded packets.
		// A fixed playout floor must also fit on a paired A/V restart so the
		// replacement can be scheduled before the old stream drains.
		let floor = consumer.options().delay.min.unwrap_or_default();
		let cap = latency
			.max(floor)
			.max(stretch)
			.min(sink.room())
			.min(moq_mux::container::DELAY_MAX);

		// The longest hole worth playing through, in samples. A hole this player would
		// rather sit through is one it is already willing to buffer, which is what the
		// decoder's latency budget says, within what the sink holds: anything longer
		// is what that budget chose to skip, or silence the ring would drop along with
		// the frame after it. Past it the sink skips the hole and the clock re-anchors.
		let fill_max = samples(max_delay.max(cap).min(sink.room()).min(moq_mux::container::DELAY_MAX));

		let mut timeline = Timeline::default();
		// Freeze the join cutoff. A retired rendition can leave a clock
		// reference behind which advances even without a live video track.
		let mut join = if (live || !lookahead.is_zero()) && resume.is_none() {
			presentation.consume().position(Instant::now())
		} else {
			None
		};

		// Audio is placed on the clock where it is heard, so the device's output
		// latency (its recent peak) is part of the delay video waits for too. A fixed
		// delay is floored at it instead, since audio cannot sound any sooner. Capped
		// as the catalog delay is, so a hostile advertised jitter cannot make playback
		// retain media without bound.
		let audible = |delay: Duration, device: Option<Duration>| {
			if estimate {
				delay.saturating_add(device.unwrap_or_default())
			} else {
				delay.max(device.unwrap_or(MIN_LATENCY))
			}
			.min(moq_mux::container::DELAY_MAX)
		};

		// How far ahead of its due time a write may sound: what the sink holds, at
		// most its cap, plus the device's latency after it.
		let reach = |device: Option<Duration>| cap.saturating_add(device.unwrap_or_default());

		// A replacement's opening cushion and its timeline plan must agree. The
		// callback now owns target convergence, rather than write-time padding
		// subtracting the incoming frame before it reaches the sink. Like a hole,
		// the cushion is silence the sink must hold, and a write ahead of its due
		// time leads it by the device's latency too.
		let lead = |delay: Duration, device: Option<Duration>| {
			latency.max(
				clock_cap
					.map_or(audible(delay, device), |max| audible(delay, device).min(max))
					.min(reach(device))
					.max(MIN_LATENCY),
			)
		};

		let schedule = presentation.consume();
		let bound_delay = |delay: Duration| clock_cap.map_or(delay, |max| delay.min(max));
		// The consumer decodes a packet once the sink has room for it. Its playhead is
		// where the shared clock says the last write sounds, rather than what the sink
		// is sounding: audio follows that clock, so a raised delay holds media encoded
		// until it is due instead of decoding toward a sink that would play it early.
		let backpressure = consumer.backpressure();
		if !lookahead.is_zero() {
			consumer.oldest_first();
			backpressure.set_lookahead(lookahead);
		}
		let steer = |device, wrote: Option<(moq_net::Timestamp, Duration)>| {
			let shared = schedule.delay();
			let ahead = reach(device);
			backpressure.set_latency(shared.min(ahead), shared.saturating_sub(ahead));
			let playhead = match wrote {
				Some((end, mapped)) => moq_net::Timestamp::try_from(mapped)
					.ok()
					.and_then(|mapped| Some((end, presentation.due(mapped)?))),
				// Before the first write the clock already says what is due, so audio arriving behind
				// the other tracks is not held for the shared delay on top of how late it came.
				None => {
					let now = Instant::now();
					schedule
						.position(now)
						.and_then(|position| Some((moq_net::Timestamp::try_from(position).ok()?, now)))
				}
			};
			if let Some((media, at)) = playhead {
				backpressure.observe(media, at);
			}
		};
		steer(sink.output_latency(), None);
		// What the sink holds: the shared delay, which counts the device's own
		// latency, never below that latency, and capped last at what the sink was
		// sized for, so a device reporting more than that cannot get it refused.
		let target = |sink: &O::Sink| {
			schedule
				.delay()
				.max(sink.output_latency().unwrap_or(MIN_LATENCY))
				.min(reach(sink.output_latency()).min(sink.room()))
		};
		// Anchor the sink to the shared clock: the media written so far ends at
		// `end`, and sounds when the clock says it is due. The callback stretches
		// onto that clock by its lag alone, and skips onto it what trails it past
		// the stretch.
		let anchor = |sink: &mut O::Sink, end: Duration| -> Result<(), Error> {
			match moq_net::Timestamp::try_from(end)
				.ok()
				.and_then(|end| presentation.due(end))
			{
				Some(at) => {
					// An explicit automatic cap can be below the device latency. Shift the
					// schedule by that constant hardware shortfall, while retaining any
					// additional lateness for skip and catch-up accounting.
					let hardware = sink.output_latency().unwrap_or(MIN_LATENCY);
					let offset = clock_cap.map_or(Duration::ZERO, |_| hardware.saturating_sub(schedule.delay()));
					sink.due(at.saturating_add(offset))
				}
				None => Ok(()),
			}
		};

		// The network target and output latency from the last write, so a rise in the
		// stated delay applies at once rather than waiting on the next write.
		let jitter = Mutex::new(None);
		// The jitter target and the catalog delay are each capped, and so is their sum,
		// so one ceiling bounds the clock however the publisher splits its advertisement.
		let capped = |network: Duration, extra: Duration| {
			let network = network.min(moq_mux::container::DELAY_MAX);
			sync::Delay {
				network,
				extra: extra.min(moq_mux::container::DELAY_MAX.saturating_sub(network)),
			}
		};
		let publish = |network: Duration, output: Duration, stated: Option<Duration>| {
			let delay = capped(network, stated.unwrap_or_default().saturating_add(output));
			*jitter.lock().unwrap() = Some((delay, output));
			if estimate {
				target_role.set_estimated_delay(delay, output, Instant::now());
			} else {
				target_role.set_delay(delay);
			}
		};
		// What stands in for the last write until there is one.
		let opening = {
			let network = bound_delay(consumer.delay());
			(network, audible(network, sink.output_latency()).saturating_sub(network))
		};
		let retarget = |delay: Option<Duration>| {
			let (network, output) = match *jitter.lock().unwrap() {
				Some((previous, output)) => (previous.network, output),
				None if delay.is_none() => return,
				None => opening,
			};
			publish(network, output, delay);
		};
		// A rendition stated to trail the others may reach audio past the join cutoff only once it has
		// made up that delay. Hold it from the start, or video plays on live until then.
		retarget(control.delay());
		// This is the receiver backlog, separate from the sink's startup cushion.
		// Even a short lookahead must stop reads once that window is full.
		let queue_limit = if lookahead.is_zero() { cap } else { lookahead.min(cap) };
		// Whether playback stopped at the window's end rather than with the track.
		let closed = std::sync::atomic::AtomicBool::new(false);
		let close = || closed.store(true, std::sync::atomic::Ordering::Relaxed);
		let receive = async {
			let mut stated = control.delay();
			let mut endpoint = control.end();
			let mut resume = resume;
			// Media went missing since the last frame, so the next one does not continue it.
			let mut lost = None;
			// Declared ends no frame has crossed yet. A short utterance can declare its
			// end before its first PCM, so ends queue until a frame crosses them.
			let mut ends = VecDeque::new();
			// The newest end the trimmed reach-back declared, until a trimmed frame crosses it.
			let mut paused = None;
			// Only estimation needs to observe arrivals past the stretch window.
			// Preserve a caller's explicit larger budget in either mode.
			let reach = if estimate { REACH.max(lookahead) } else { bound };
			let floor = consumer.options().delay.max.unwrap_or_default();
			let mut asked = floor;
			// A raised delay can hold packets inside one long read, so what it counted reaches the
			// feedback on the report interval rather than only when the read returns.
			let mut folding = kio::clock::interval(REPORT_INTERVAL);
			loop {
				let seen = schedule.delay();
				// Until the first frame publishes the audio target the shared
				// clock can still be zero. Keep the entire live join on both cursors.
				let delay = if estimate {
					bound_delay(seen.max(consumer.delay()).max(latency))
				} else {
					seen
				};
				let max = delay.saturating_add(reach).max(floor);
				if estimate {
					consumer.skip_after(delay.saturating_add(bound));
				}
				if max != asked {
					consumer.set_max_delay(max);
					asked = max;
				}
				// Stop reading while play is held with more than the age budget queued,
				// so the subscription evicts the excess instead of this queue growing
				// without bound. A history subscription may have no age budget, and its
				// media arrives all at once, so the queue's audio is bounded too: the
				// rest stays encoded until play takes some.
				let budget = max_delay.max(lookahead).saturating_add(seen);
				let stale = |queue: &Backlog| {
					queue.audio >= queue_limit
						|| queue.items.front().is_some_and(|front| front.queued.elapsed() > budget)
				};
				if stale(&received.read()) {
					let changed = kio::wait(|waiter| {
						if let Poll::Ready(delay) = control.poll_delay(waiter, stated) {
							return Poll::Ready(Some(delay));
						}
						received
							.poll(waiter, |queue| match stale(queue) {
								true => Poll::Pending,
								false => Poll::Ready(()),
							})
							.map(|_| None)
					})
					.await;
					if let Some(delay) = changed {
						stated = delay;
						retarget(delay);
					}
					continue;
				}
				// A window that closed owes nothing more, whether or not its track goes quiet.
				let clock = presentation.consume();
				let placed = clock.schedule();
				let closes = endpoint
					.and_then(|end| moq_net::Timestamp::try_from(end).ok())
					.and_then(|end| placed.due(end));
				let wake = {
					let mut read = std::pin::pin!(consumer.read());
					let mut passed = std::pin::pin!(kio::clock::sleep_until(closes.unwrap_or_else(Instant::now)));
					kio::wait(|waiter| {
						if control.poll_retired(waiter).is_ready() {
							return Poll::Ready(Wake::Retired);
						}
						if let Poll::Ready(end) = control.poll_end(waiter, endpoint) {
							return Poll::Ready(Wake::End(end));
						}
						if let Poll::Ready(delay) = control.poll_delay(waiter, stated) {
							return Poll::Ready(Wake::Delay(delay));
						}
						if role.poll_delay_changed(waiter, seen).is_ready() {
							return Poll::Ready(Wake::Moved);
						}
						if report.is_some() && folding.poll_tick(&mut waiter.context()).is_ready() {
							return Poll::Ready(Wake::Fold);
						}
						// What already arrived still plays, however far it trails the clock.
						if let Poll::Ready(read) = waiter.poll_future(read.as_mut()) {
							return Poll::Ready(Wake::Read(read));
						}
						if endpoint.is_some() && clock.poll_changed(waiter, placed).is_ready() {
							return Poll::Ready(Wake::Moved);
						}
						match closes {
							Some(_) => waiter.poll_future(passed.as_mut()).map(|()| Wake::Closed),
							None => Poll::Pending,
						}
					})
					.await
				};
				let read = match wake {
					Wake::Read(read) => read,
					Wake::Retired => Ok(None),
					Wake::Closed => {
						close();
						Ok(None)
					}
					Wake::End(end) => {
						endpoint = end;
						continue;
					}
					Wake::Delay(delay) => {
						stated = delay;
						retarget(delay);
						continue;
					}
					Wake::Moved => continue,
					Wake::Fold => {
						consumer.fold();
						continue;
					}
				};
				consumer.fold();
				let read = match read {
					Ok(read) => read,
					Err(err) => {
						received.lock().push(Received {
							audio: Duration::ZERO,
							item: None,
							delay: bound_delay(consumer.delay()),
							queued: consumer.arrival().unwrap_or_else(Instant::now),
						});
						return Ok::<_, Error>((resume, Some(err)));
					}
				};
				let read = match (read, control.end()) {
					(Some(Read::Frame(frame)), Some(end)) => {
						let frame = clipped(frame, end, sample_rate, stride)?;
						if frame.is_none() {
							close();
						}
						frame.map(Read::Frame)
					}
					(read, _) => read,
				};
				let read = match (read, opens) {
					(Some(Read::Frame(frame)), Some(at)) => {
						match resumed(frame, at, Duration::MAX, sample_rate, stride)? {
							Some(frame) => Some(Read::Frame(frame)),
							None => continue,
						}
					}
					(read, _) => read,
				};
				// The reach-back's ends and losses before the switch belong to media the retired
				// rendition already played, so they go with its frames.
				let read = match (read, resume) {
					(Some(Read::Frame(frame)), Some(at)) => {
						let start = Duration::try_from(frame.timestamp)?;
						match resumed(frame, at, join_reach, sample_rate, stride)? {
							Some(frame) => {
								resume = None;
								// A declared silence no trimmed frame closed spans the switch, so the
								// first frame after it still starts an utterance.
								ends.extend(paused.take());
								Some(Read::Frame(frame))
							}
							None => {
								paused = paused.filter(|end| start < *end);
								continue;
							}
						}
					}
					(Some(Read::Gap { .. }), Some(_)) => continue,
					(Some(Read::End { end, .. }), Some(at))
						if (at.saturating_sub(join_reach)..=at).contains(&Duration::try_from(end)?) =>
					{
						paused = Some(Duration::try_from(end)?);
						continue;
					}
					(read, _) => read,
				};
				let item = match read {
					None => None,
					Some(Read::End { end, .. }) => {
						ends.push_back(Duration::try_from(end)?);
						Some(Item::End)
					}
					// Playback restarts at the frame after it, so that is what carries it.
					Some(Read::Gap { .. }) => {
						lost = Some(Crossing::Loss);
						continue;
					}
					Some(Read::Frame(frame)) => {
						// A frame at or past an end comes from the encoder that replaced it; one
						// before it is the stopped encoder's drain. Ends it crosses together
						// closed utterances with no media.
						let at = Duration::try_from(frame.timestamp)?;
						let mut crossed = false;
						while ends.front().is_some_and(|end| at >= *end) {
							ends.pop_front();
							crossed = true;
						}
						let crossing = match crossed {
							true => Some(Crossing::End {
								ahead: !ends.is_empty(),
							}),
							false => None,
						};
						// A crossed end outranks a loss: what follows it starts an utterance either way.
						Some(Item::Frame(frame, crossing.or(lost.take())))
					}
				};
				let ended = item.is_none();
				received.lock().push(Received {
					audio: match &item {
						Some(Item::Frame(frame, _)) => {
							Duration::from_secs_f64((frame.data.len() / stride) as f64 / sample_rate as f64)
						}
						_ => Duration::ZERO,
					},
					item,
					delay: bound_delay(consumer.delay()),
					queued: consumer.arrival().unwrap_or_else(Instant::now),
				});
				if ended {
					// A switch point no frame passed is still where the timeline was last heard.
					return Ok::<_, Error>((resume, None));
				}
			}
		};
		let play = async {
			// The catalog delay as of the last write or wake.
			let mut stated;
			// The device's output latency the clock holds for.
			let mut peak = Peak::default();
			let mut phase = Phase::Fresh { silent: false };
			// The last frame written was trimmed, so a trim of this one continues that skip.
			let mut trimming = false;
			// Where the media written so far ends, on the consumer's timeline and mapped.
			let mut wrote: Option<(moq_net::Timestamp, Duration)> = None;
			let mut folding = kio::clock::interval(REPORT_INTERVAL);
			'play: loop {
				let Received {
					item, delay, queued, ..
				} = loop {
					let seen = schedule.delay();
					let next = kio::wait(|waiter| {
						if let Poll::Ready(mut queue) = received.poll(waiter, |queue| match queue.items.is_empty() {
							true => Poll::Pending,
							false => Poll::Ready(()),
						}) {
							return Poll::Ready(Next::Received(queue.pop().expect("not empty")));
						}
						// A speaker running dry while nothing arrives reaches the feedback as it reports,
						// on a period no other wake restarts.
						if report.is_some() && folding.poll_tick(&mut waiter.context()).is_ready() {
							return Poll::Ready(Next::Fold);
						}
						match role.poll_delay_changed(waiter, seen) {
							Poll::Ready(_) => Poll::Ready(Next::Moved),
							Poll::Pending => Poll::Pending,
						}
					})
					.await;
					match next {
						Next::Received(received) => break received,
						Next::Fold => sink.fold(),
						// No write may come to carry a delay change, so the speaker follows it now.
						Next::Moved => {
							steer(peak.peak(), wrote);
							let latency = target(&sink);
							sink.set_latency(latency)?;
							if let Some((_, end)) = wrote {
								anchor(&mut sink, end)?;
							}
						}
					}
				};
				if let Some(Item::Frame(frame, _)) = &item
					&& let Some(end) = control.end()
					&& Duration::try_from(frame.timestamp)? >= end
				{
					close();
					break;
				}
				// A replacement sink must open with the current cushion, not the
				// old floor and a target update after its initial silence was fixed.
				stream.latency = lead(delay, peak.peak());
				let frame = match item {
					Some(Item::Frame(frame, crossing)) => {
						match crossing {
							// What follows a declared silence starts the next utterance however many
							// groups were lost on the way, rather than filling the silence as a hole.
							Some(Crossing::Loss) if phase.silent() => {
								timeline = Timeline::default();
								sink.resume();
								phase = Phase::Resuming { declared: false };
							}
							Some(Crossing::Loss) => {}
							// A declared boundary preserves the old sink, unlike an undeclared hole:
							// its tail and then comfort noise play until this frame is due. The
							// timestamps kept moving through the silence, so the clock carries on.
							Some(Crossing::End { ahead }) => {
								timeline = Timeline::default();
								sink.resume();
								phase = Phase::Resuming { declared: ahead };
							}
							None => {}
						}
						frame
					}
					// The stopped encoder's final frames may follow, and play before the silence.
					Some(Item::End) => {
						join = None;
						match phase {
							// An end read while already silent belongs to an utterance still to start,
							// which its first frame's crossing carries.
							Phase::Silent | Phase::Fresh { silent: true } => {}
							// The utterance has yet to start, so its silence follows its first write.
							Phase::Resuming { .. } => phase = Phase::Resuming { declared: true },
							Phase::Fresh { silent: false } => {
								sink.silence();
								phase = Phase::Fresh { silent: true };
							}
							Phase::Playing => {
								sink.silence();
								phase = Phase::Silent;
								role.set_silent();
							}
						}
						continue;
					}
					None => break,
				};

				let length = frame.data.len() / stride;
				let start = Duration::try_from(frame.timestamp)?;
				// A live join may reach back for decoder warmup or observation.
				// Never let that backlog move an already running shared clock.
				if let Some(position) = join {
					let end = start.saturating_add(Duration::from_secs_f64(length as f64 / sample_rate as f64));
					// An Oldest join reaches back by the lookahead itself, so only the stretch
					// says how far behind the clock its media may still play.
					let late = if live { bound } else { stretch };
					if end >= position.saturating_sub(join_reach) && end < position.saturating_sub(late) {
						continue;
					}
				}
				join = None;
				let timing = timeline.push(start, length, sample_rate, fill_max);

				// A rewind or a hole too large to fill starts a new playback sink. The old
				// sink has no media clock, so its buffered audio cannot be carried across a
				// timeline region the player skipped.
				if timing.reset_sink {
					drop(sink);
					// The media either side of the break is unrelated, so its arrivals
					// stop holding the clock and the playhead starts over.
					role.reset();
					observing.restarted();
					sink = Reported::new(output.sink(stream.clone())?, report.clone(), &observing);
					// An utterance still starts on the new sink, which places it one cushion out.
					phase = match phase {
						Phase::Resuming { declared } => Phase::Resuming { declared },
						_ => Phase::Fresh { silent: false },
					};
				}

				// A hole in the media is a hole in the audio, not a splice. Handing the next
				// frame straight to the speaker shortens the track by the missing duration,
				// which leaves it running ahead of media time until the clock below
				// re-anchors, taking the video with it. So the hole goes in as silence ahead
				// of the frame, and the pair is fitted to the target as one write.
				// The arrival, not the write: how far the speaker trails is what the clock
				// steers, never what moves it. The target is this track's own jitter
				// target, which playback holds unless another track asks for more.
				role.received(frame.timestamp, queued);
				// The publisher's encoder delay is on top of the arrival jitter, so the
				// clock holds both while the sink keeps sizing for jitter alone. The
				// clock holds the whole measured target, which the subscription follows,
				// though the sink holds no more of it than its cap: the rest stays encoded.
				// The first latency reading can arrive several writes after a
				// device opens. It completes the join, even if no rise began yet.
				let opening = peak.peak().is_none();
				let device = peak.observe(sink.output_latency(), Instant::now());
				if opening && device.is_some() {
					role.set_silent();
				}
				let end = start + Duration::from_secs_f64(length as f64 / sample_rate as f64);
				let mut ends = moq_net::Timestamp::try_from(end).ok();
				let output = audible(delay, device).saturating_sub(delay);
				stated = control.delay();
				publish(delay, output, stated);
				// The consumer releases media due further out than the sink holds only
				// when its timeline ends before the media behind it covers the hold, so
				// that little waits here instead of overflowing the sink: until the frame
				// starts within the cap, and ends within what the sink has room for, which
				// for a bus is a hard reach. A change to the
				// shared or the catalog delay while asleep recomputes the deadline, and the
				// speaker may run dry meanwhile, so its underruns fold on the report interval.
				let room = sink.room();
				let mut held_back = false;
				let mut frame = frame;
				let mut finishes = timing.end;
				loop {
					// The end may tighten while the frame waits, and cut it short or altogether.
					let window = control.end();
					if let Some(window) = window {
						let whole = frame.data.len();
						let Some(kept) = clipped(frame, window, sample_rate, stride)? else {
							close();
							break 'play;
						};
						frame = kept;
						let cut = (whole - frame.data.len()) / stride;
						if cut > 0 {
							finishes =
								finishes.saturating_sub(Duration::from_secs_f64(cut as f64 / sample_rate as f64));
							ends = moq_net::Timestamp::try_from(window).ok();
						}
					}
					let seen = schedule.schedule();
					let starts = presentation
						.due(frame.timestamp)
						.and_then(|due| due.checked_sub(reach(device)));
					let fits = ends
						.and_then(|end| presentation.due(end))
						.and_then(|due| due.checked_sub(room));
					// A stalled device can trail its deadline. Leave room for the next
					// packet even when the schedule alone would release a whole burst.
					let drain = (!lookahead.is_zero() && matches!(phase, Phase::Playing))
						.then(|| sink.buffered().saturating_sub(reach(device)))
						.and_then(|wait| Instant::now().checked_add(wait));
					let Some(at) = starts.max(fits).max(drain).filter(|at| *at > Instant::now()) else {
						break;
					};
					held_back = true;
					let mut sleep = std::pin::pin!(kio::clock::sleep_until(at));
					let woke = kio::wait(|waiter| {
						let moved = if lookahead.is_zero() {
							role.poll_delay_changed(waiter, seen.delay()).is_ready()
						} else {
							schedule.poll_changed(waiter, seen).is_ready()
						};
						if moved || waiter.poll_future(sleep.as_mut()).is_ready() {
							return Poll::Ready(Woke::Due);
						}
						if control.poll_end(waiter, window).is_ready() {
							return Poll::Ready(Woke::Due);
						}
						if let Poll::Ready(delay) = control.poll_delay(waiter, stated) {
							return Poll::Ready(Woke::Delay(delay));
						}
						if report.is_some() && folding.poll_tick(&mut waiter.context()).is_ready() {
							return Poll::Ready(Woke::Fold);
						}
						Poll::Pending
					})
					.await;
					match woke {
						Woke::Due => {}
						Woke::Delay(delay) => {
							stated = delay;
							retarget(delay);
						}
						Woke::Fold => sink.fold(),
					}
				}
				let length = frame.data.len() / stride;
				// A fresh sink plays its first write behind an opening cushion sized before
				// the delay was known, and a held frame behind only what was already
				// written, so the rest of the lead goes in as silence ahead of the frame,
				// which already covers any hole before it. A frame starting an utterance is
				// instead placed one target out by the sink itself.
				let padded = match phase {
					Phase::Resuming { .. } => false,
					Phase::Fresh { .. } => true,
					Phase::Playing | Phase::Silent => held_back,
				};
				let short = presentation
					.due(frame.timestamp)
					.filter(|_| padded)
					.map(|due| {
						due.saturating_duration_since(Instant::now())
							.saturating_sub(sink.buffered())
					})
					.map_or(0, samples);
				// Convergence is the callback's: it slows down when its buffer runs low and
				// catches up with the clock once it holds more than its target, and only
				// skips what trails the clock past what the subscription still delivers.
				let latency = target(&sink);
				sink.set_latency(latency)?;

				// The packet pays for the channel count; the catalog cannot allocate
				// a duration's worth of silence before any samples arrive.
				if timing.silence.max(short) > 0 && length > 0 && silence.is_empty() {
					silence.resize((SILENCE * size_of::<f32>()).max(stride), 0);
				}
				let mut quiet = timing.silence.max(short);
				while quiet > 0 && !silence.is_empty() {
					let frames = quiet.min((silence.len() / stride) as u64) as usize;
					let padding = &silence[..frames * stride];
					// Keep generated padding out of both native sinks' background estimates.
					// External sinks take ordinary PCM.
					let native = &mut *sink as &mut dyn std::any::Any;
					let accepted = if let Some(channel) = native.downcast_mut::<Channel>() {
						channel.write_padding(padding)?
					} else {
						#[cfg(feature = "playback")]
						let frames = match native.downcast_mut::<crate::playback::Sink>() {
							Some(device) => device.write_pcm(padding, true)?.accepted_sample_frames,
							None => sink.write(padding)?,
						};
						#[cfg(not(feature = "playback"))]
						let frames = sink.write(padding)?;
						frames
					};
					// Once full, padding is dropped just like live media. A catalog's
					// rate must not make us walk seconds of refused input samples.
					if accepted < frames {
						break;
					}
					quiet -= frames as u64;
				}
				let accepted = sink.write(&frame.data)?;
				anchor(&mut sink, finishes)?;
				sink.fold();
				let trimmed = length.saturating_sub(accepted) as u64;
				if trimmed > 0 {
					if let Some(report) = &report {
						report.late(1);
					}
					observing.trimmed(
						Duration::from_secs_f64(trimmed as f64 / sample_rate as f64),
						!std::mem::replace(&mut trimming, true),
					);
				} else {
					trimming = false;
				}
				// A dropped write leaves the sink where it was: a fresh one still opens on
				// its next write, and an utterance starts on the next frame it accepts.
				if accepted > 0 {
					phase = match phase {
						Phase::Resuming { declared } => {
							observing.utterance(start, Instant::now());
							// Its own end is already declared, so the sink is told it is followed by silence.
							if declared {
								sink.silence();
								Phase::Silent
							} else {
								Phase::Playing
							}
						}
						Phase::Fresh { silent: false } => Phase::Playing,
						Phase::Fresh { silent: true } => Phase::Silent,
						phase => phase,
					};
					match phase {
						Phase::Playing => {
							role.set_sounding(stretch_bound, Instant::now().saturating_add(sink.buffered()));
						}
						_ => role.set_silent(),
					}
				}
				wrote = ends.map(|end| (end, finishes));
				steer(peak.peak(), wrote);
				observing.wrote(finishes, sink.buffered(), Instant::now());
			}

			let end = wrote.map(|(end, _)| Duration::try_from(end)).transpose()?;
			Ok::<_, Error>((sink.into_inner(), end, matches!(phase, Phase::Playing)))
		};

		// Run both until playback finishes, which outlasts the receiver unless the window closes on what
		// the receiver already queued, or until either fails.
		let (mut unpassed, mut receive_err, mut tail) = (None, None, None);
		{
			let mut receive = std::pin::pin!(receive);
			let mut play = std::pin::pin!(play);
			kio::wait(|waiter| {
				if unpassed.is_none()
					&& let Poll::Ready(result) = waiter.poll_future(receive.as_mut())
				{
					let (resume, err) = result?;
					unpassed = Some(resume);
					receive_err = err;
				}
				if tail.is_none()
					&& let Poll::Ready(result) = waiter.poll_future(play.as_mut())
				{
					tail = Some(result?);
				}
				match tail.is_some() {
					true => Poll::Ready(Ok::<_, Error>(())),
					false => Poll::Pending,
				}
			})
			.await?;
		}
		let (sink, end, sounding) = tail.expect("joined");
		// Keep only the delay while draining. Dropping the arrival track
		// preserves the last reference for queued pictures until another
		// broadcast anchors its own timeline.
		let hold = if estimate && !sink.buffered().is_zero() {
			jitter.into_inner().unwrap().map(|(delay, output)| {
				let track = presentation.track(moq_mux::container::Kind::Audio);
				track.set_estimated_delay(delay, output, Instant::now());
				if sounding {
					track.set_sounding(stretch_bound, Instant::now().saturating_add(sink.buffered()));
				}
				track
			})
		} else {
			None
		};
		drop(role);
		if let Some(err) = receive_err
			&& !control.0.read().retired
		{
			let buffered = sink.buffered();
			if !buffered.is_zero() {
				let mut sleep = std::pin::pin!(kio::clock::sleep(buffered));
				let mut retired = std::pin::pin!(control.0.wait(|control| {
					if control.retired {
						Poll::Ready(())
					} else {
						Poll::Pending
					}
				}));
				kio::wait(|waiter| {
					if waiter.poll_future(sleep.as_mut()).is_ready() || waiter.poll_future(retired.as_mut()).is_ready()
					{
						Poll::Ready(())
					} else {
						Poll::Pending
					}
				})
				.await;
			}
			if !control.0.read().retired {
				if !sink.buffered().is_zero() {
					let _ = kio::clock::timeout(sink.buffered() + Duration::from_secs(1), sink.finish()).await;
				}
				drop(hold);
				return Err(err);
			}
		}
		// A replacement that wrote nothing hands on the switch point it inherited.
		let end = end.or(unpassed.unwrap_or(resume));
		let wrote_all = control
			.end()
			.zip(end)
			.is_some_and(|(closes, end)| end.saturating_add(ROUNDING) >= closes);
		Ok(Tail {
			sink,
			end,
			closed: closed.into_inner() || wrote_all,
			_track: hold,
		})
	}
}

/// What woke the receiver.
enum Wake {
	Read(Result<Option<Read>, Error>),
	Retired,
	/// The clock passed the window's end.
	Closed,
	End(Option<Duration>),
	Delay(Option<Duration>),
	Moved,
	Fold,
}

/// Keep the portion of a decoded frame before a live presentation end.
fn clipped(
	mut frame: crate::Frame,
	end: Duration,
	sample_rate: u32,
	stride: usize,
) -> Result<Option<crate::Frame>, Error> {
	let start = Duration::try_from(frame.timestamp)?;
	if start >= end {
		return Ok(None);
	}
	let frames = frame.data.len() / stride;
	let keep = ((end - start).as_secs_f64() * sample_rate as f64).floor() as usize;
	if keep < frames {
		frame.data = frame.data.slice(..keep * stride);
	}
	Ok(Some(frame))
}

/// What woke the player waiting for a read.
enum Next {
	Received(Received),
	Fold,
	Moved,
}

/// What woke the player holding a frame back until it fits.
enum Woke {
	Due,
	Delay(Option<Duration>),
	Fold,
}

/// Where the sink stands between writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
	/// No write has started this sink, so its first plays one opening cushion out.
	Fresh {
		/// The sink was told it opens on a declared silence.
		silent: bool,
	},
	/// Playing media, with no declared silence the sink was told of.
	Playing,
	/// The sink was told the audio written so far ends in a declared silence, and
	/// not yet what follows it.
	Silent,
	/// The next write the sink accepts starts the utterance after a declared
	/// silence, which the sink places one target out itself.
	Resuming {
		/// The utterance's own end is already declared, so the sink is told of
		/// that silence once the utterance starts.
		declared: bool,
	},
}

impl Phase {
	/// Whether the sink was told the audio written so far ends in a declared silence.
	fn silent(self) -> bool {
		matches!(self, Self::Silent | Self::Fresh { silent: true })
	}
}

/// What a frame that starts a new decoded timeline crossed.
enum Crossing {
	/// A declared end: the frame starts the utterance after its silence.
	End {
		/// Another end is already declared past this frame, so the utterance it
		/// starts is followed by a silence too.
		ahead: bool,
	},
	/// Lost media: no end was declared.
	Loss,
}

/// What the receiver hands the player.
enum Item {
	/// PCM, and what it crossed since the frame before it.
	Frame(crate::Frame, Option<Crossing>),
	/// A declared end: the publisher stopped its encoder.
	End,
}

/// What the receiver read and the player has yet to take.
#[derive(Default)]
struct Backlog {
	items: VecDeque<Received>,
	/// The audio the items hold.
	audio: Duration,
}

impl Backlog {
	fn push(&mut self, received: Received) {
		self.audio += received.audio;
		self.items.push_back(received);
	}

	fn pop(&mut self) -> Option<Received> {
		let received = self.items.pop_front()?;
		self.audio -= received.audio;
		Some(received)
	}
}

/// One read the receiver queued for the player: `None` once the track ended.
struct Received {
	item: Option<Item>,
	/// How much audio the item holds.
	audio: Duration,
	/// The playout delay the consumer held as of the read.
	delay: Duration,
	/// When the read's media arrived.
	queued: Instant,
}

/// `frame` with whatever starts before `at` cut off, or `None` if all of it does. A frame
/// starting more than `reach` before `at` is on a timeline that does not continue the one `at`
/// is on, so it plays whole: no join reaches back that far.
fn resumed(
	mut frame: crate::Frame,
	at: Duration,
	reach: Duration,
	sample_rate: u32,
	stride: usize,
) -> Result<Option<crate::Frame>, Error> {
	let start = Duration::try_from(frame.timestamp)?;
	if start >= at || start < at.saturating_sub(reach) {
		return Ok(Some(frame));
	}
	let length = frame.data.len() / stride;
	let skip = (((at - start).as_secs_f64() * sample_rate as f64).round() as usize).min(length);
	if skip == length {
		return Ok(None);
	}
	frame.data = frame.data.slice(skip * stride..);
	frame.timestamp = moq_net::Timestamp::try_from(start + Duration::from_secs_f64(skip as f64 / sample_rate as f64))?;
	Ok(Some(frame))
}

/// The highest output latency the device reported within [`OUTPUT_WINDOW`].
#[derive(Default)]
struct Peak {
	/// Each reading that no later one is at least as high as, oldest first, so
	/// the front is the peak.
	readings: VecDeque<(Instant, Duration)>,
}

impl Peak {
	/// Fold in the latency the device reports now, if any, returning the peak.
	fn observe(&mut self, latency: Option<Duration>, now: Instant) -> Option<Duration> {
		if let Some(latency) = latency {
			while self.readings.back().is_some_and(|&(_, last)| last <= latency) {
				self.readings.pop_back();
			}
			self.readings.push_back((now, latency));
		}
		while self
			.readings
			.front()
			.is_some_and(|&(at, _)| now.saturating_duration_since(at) > OUTPUT_WINDOW)
			&& self.readings.len() > 1
		{
			self.readings.pop_front();
		}
		self.peak()
	}

	/// The peak as of the last reading.
	fn peak(&self) -> Option<Duration> {
		self.readings.front().map(|&(_, latency)| latency)
	}
}

/// An audio consumer whose counters reach its rendition's feedback: folded in after each read, and
/// when it goes, so packets a read had counted when its track is cancelled are not lost.
struct Reading {
	consumer: decode::Consumer,
	report: Option<Arc<moq_mux::report::Received>>,
	/// The consumer's stats as of the last fold.
	last: decode::Stats,
}

impl Reading {
	fn new(consumer: decode::Consumer, report: Option<Arc<moq_mux::report::Received>>) -> Self {
		Self {
			consumer,
			report,
			last: Default::default(),
		}
	}

	/// Add what the consumer read and decoded since the last fold.
	fn fold(&mut self) {
		let Some(report) = &self.report else { return };
		let now = self.consumer.stats();
		// The consumer's counters only grow.
		let mut delta = hang::echo::Rendition::default();
		delta.frames = now.frames.saturating_sub(self.last.frames);
		delta.bytes = now.bytes.saturating_sub(self.last.bytes);
		delta.decoded = now.decoded.saturating_sub(self.last.decoded);
		delta.errors = now.errors.saturating_sub(self.last.errors);
		// Only a packet read moves the arrival, so another reader's newer one is never replaced by this
		// reader's older one.
		if delta.frames != 0 {
			delta.arrival = now.arrival.clone();
		}
		report.add(&delta);
		self.last = now;
	}
}

impl std::ops::Deref for Reading {
	type Target = decode::Consumer;

	fn deref(&self) -> &Self::Target {
		&self.consumer
	}
}

impl std::ops::DerefMut for Reading {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.consumer
	}
}

impl Drop for Reading {
	fn drop(&mut self) {
		self.fold();
	}
}

/// A sink whose counters reach the playout's [`Observer`]s, and its underruns its rendition's
/// feedback: folded in after each write, on the report interval while it waits for media, and
/// when it goes, however the track ends.
struct Reported<S: Sink> {
	/// `None` only once [`into_inner`](Self::into_inner) took it.
	sink: Option<S>,
	report: Option<Arc<moq_mux::report::Received>>,
	observed: kio::Producer<Observation>,
	/// The sink's counters as of the last fold.
	last: Counts,
}

/// A sink's running counters.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
	underruns: u64,
	skips: u64,
	trimmed: Duration,
	accelerated: Duration,
}

impl Counts {
	fn of(sink: &impl Sink) -> Self {
		Self {
			underruns: sink.underruns(),
			skips: sink.skips(),
			trimmed: sink.trimmed(),
			accelerated: sink.accelerated(),
		}
	}

	/// What was counted since `last`.
	fn since(self, last: Self) -> Self {
		Self {
			underruns: self.underruns.saturating_sub(last.underruns),
			skips: self.skips.saturating_sub(last.skips),
			trimmed: self.trimmed.saturating_sub(last.trimmed),
			accelerated: self.accelerated.saturating_sub(last.accelerated),
		}
	}
}

impl<S: Sink> Reported<S> {
	fn new(sink: S, report: Option<Arc<moq_mux::report::Received>>, observing: &Observing) -> Self {
		Self {
			sink: Some(sink),
			report,
			observed: observing.state(),
			last: Counts::default(),
		}
	}

	/// Add what the sink counted since the last fold.
	fn fold(&mut self) {
		let Some(sink) = &self.sink else { return };
		let now = Counts::of(sink);
		let new = now.since(self.last);
		// A write wakes every observer, so skip one that changes nothing.
		if new == Counts::default() {
			return;
		}
		self.last = now;
		if let Some(report) = &self.report
			&& new.underruns != 0
		{
			let mut delta = hang::echo::Rendition::default();
			delta.underruns = new.underruns;
			report.add(&delta);
		}
		if let Ok(mut observed) = self.observed.write() {
			observed.underruns += new.underruns;
			observed.skips += new.skips;
			observed.trimmed += new.trimmed;
			observed.accelerated += new.accelerated;
		}
	}

	/// Fold what is left and hand the sink over.
	fn into_inner(mut self) -> S {
		self.fold();
		self.sink.take().expect("taken only here")
	}
}

impl<S: Sink> std::ops::Deref for Reported<S> {
	type Target = S;

	fn deref(&self) -> &S {
		self.sink.as_ref().expect("taken only on the way out")
	}
}

impl<S: Sink> std::ops::DerefMut for Reported<S> {
	fn deref_mut(&mut self) -> &mut S {
		self.sink.as_mut().expect("taken only on the way out")
	}
}

impl<S: Sink> Drop for Reported<S> {
	fn drop(&mut self) {
		self.fold();
	}
}
