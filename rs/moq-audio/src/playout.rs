//! Play a decoded track on a shared presentation clock.
//!
//! A [`Playout`] reads a [`decode::Consumer`] and places its audio where a
//! [`sync::Producer`] says each sample is due, so a native player's audio and
//! video share one clock, as `doc/concept/audio-jitter.md` describes. It holds the
//! track's jitter target on that clock, anchors each write to when its media is
//! due, fills holes with silence and skips those too long to fill, plays a
//! declared silence as comfort noise until the next utterance is due, and resumes
//! a replacement track where the one it replaces ended.
//!
//! It writes to an [`Output`]: a [`playback::Engine`](crate::playback::Engine),
//! whose sinks mix on a device, or a [`Mix`], whose channels mix on a
//! [`bus`](crate::bus) a program clock advances.
//!
//! ```no_run
//! # async fn example(audio: moq_audio::decode::Consumer) -> Result<(), moq_audio::Error> {
//! use moq_audio::{playback, playout};
//!
//! let engine = playback::Engine::open(playback::Config::default()).await?;
//! let clock = moq_mux::sync::Producer::new(std::time::Duration::from_millis(100));
//! let playout = playout::Playout::new(audio, clock, engine, playout::Config::default());
//! // Plays until the track ends, then hands back the sink still holding its delay.
//! let tail = playout.run(std::future::pending()).await?;
//! tail.sink.finish().await;
//! # Ok(())
//! # }
//! ```

mod mix;
mod output;
mod timeline;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// The ambient clock, which follows tokio's paused clock when a test drives it.
use kio::clock::Instant;
use moq_mux::sync;

pub use mix::{Channel, Mix};
pub use output::{Output, Sink};

use crate::decode::{self, Read};
use crate::playback::Input;
use crate::{Error, Format};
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

/// Frames of silence written at a time, so a long hole never allocates its
/// whole duration.
const SILENCE: usize = 960;

/// How often counters reach [`Config::report`] while nothing else folds them:
/// about once a second, as the hang draft asks of a producer.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// How a [`Playout`] places its track.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// The depth each sink opens on, which also sizes its ring: a fixed playout
	/// delay, or the floor under an estimated one. At least [`MIN_LATENCY`].
	pub latency: Duration,
	/// How far audio may trail the clock before it skips ahead; zero turns the
	/// time stretch off.
	pub stretch: Duration,
	/// How far past the shared delay the subscription still waits on and
	/// observes media, so every frame late enough to move the target is measured.
	pub reach: Duration,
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
			stretch: Duration::ZERO,
			reach: Duration::from_secs(2),
			resume: None,
			report: None,
		}
	}
}

/// What a [`Playout`] reports as it plays, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
	/// The shared clock moved, so anything asleep on a deadline computed from it
	/// is due earlier or later now.
	Moved,
	/// A fresh sink opened, on a timeline unrelated to what was written before.
	Restarted,
	/// Media written so far ends at `end` on the track's timeline, of which
	/// `buffered` was still queued at `at`.
	#[non_exhaustive]
	Wrote {
		/// Where the media written ends, holes included.
		end: Duration,
		/// How much of it was still queued.
		buffered: Duration,
		/// When it was written.
		at: Instant,
	},
	/// Audio resumed after a declared silence, starting at this media time.
	Utterance(Duration),
	/// Received audio discarded rather than played, to bound the delay.
	#[non_exhaustive]
	Trimmed {
		/// How much was discarded.
		audio: Duration,
		/// The first discard of a spell, one jump however many frames it spans.
		skip: bool,
	},
}

/// The events a [`Playout`] reports, read in order. Ends once the playout does.
///
/// Unread events queue until read, so drop this rather than leave it unread.
pub struct Events(tokio::sync::mpsc::UnboundedReceiver<Event>);

impl Events {
	/// The next event, or `None` once the playout ended and every event was read.
	pub async fn next(&mut self) -> Option<Event> {
		self.0.recv().await
	}
}

/// Sets the rendition's catalog `delay` a [`Playout`] holds on top of its jitter
/// target. Cheap to clone.
#[derive(Clone)]
pub struct Delay(Arc<tokio::sync::watch::Sender<Option<Duration>>>);

impl Delay {
	/// Hold `delay` on top of the jitter target, at most
	/// [`DELAY_MAX`](moq_mux::container::DELAY_MAX) together with it.
	pub fn set(&self, delay: Option<Duration>) {
		self.0.send_if_modified(|held| std::mem::replace(held, delay) != delay);
	}
}

/// What a played-out track leaves: its sink, still holding a delay of audio, and
/// the media time where what it wrote ends.
#[non_exhaustive]
pub struct Tail<S> {
	/// The last sink, which plays what it holds once [`finish`](Sink::finish)ed
	/// and cuts it off if dropped.
	pub sink: S,
	/// Where the media written ends, or the [`Config::resume`] point inherited
	/// when nothing was written. A replacement on the same timeline resumes here.
	pub end: Option<Duration>,
}

/// Plays one decoded track on a shared clock. See the [module docs](self).
pub struct Playout<O: Output> {
	consumer: decode::Consumer,
	clock: sync::Producer,
	output: O,
	config: Config,
	delay: Delay,
	events: Option<tokio::sync::mpsc::UnboundedSender<Event>>,
}

impl<O: Output> Playout<O> {
	/// Play `consumer` on `clock` through `output`.
	///
	/// The clock keeps one track per kind, so one playout holds its audio track at a time.
	pub fn new(consumer: decode::Consumer, clock: sync::Producer, output: O, config: Config) -> Self {
		Self {
			consumer,
			clock,
			output,
			config,
			delay: Delay(Arc::new(tokio::sync::watch::channel(None).0)),
			events: None,
		}
	}

	/// The handle that sets the rendition's catalog delay.
	pub fn delay(&self) -> Delay {
		self.delay.clone()
	}

	/// What it reports as it plays. A second call ends the first's events.
	pub fn events(&mut self) -> Events {
		let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
		self.events = Some(sender);
		Events(receiver)
	}

	/// Play until the track ends, or until `retire` resolves, which ends it where
	/// it stands. Either way it hands back the sink with the delay it still holds.
	///
	/// Fails if the track does, or a sink can't be opened or written.
	pub async fn run(self, retire: impl Future<Output = ()>) -> Result<Tail<O::Sink>, Error> {
		let Self {
			consumer,
			clock: presentation,
			output,
			config,
			delay,
			events,
		} = self;
		let Config {
			latency,
			stretch,
			reach: subscribed,
			resume,
			report,
		} = config;
		let latency = latency.max(MIN_LATENCY);
		let emit = |event: Event| {
			if let Some(events) = &events {
				let _ = events.send(event);
			}
		};
		let stated = delay.0.subscribe();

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
		let received = Mutex::new(VecDeque::new());
		let arrived = tokio::sync::Notify::new();
		let popped = tokio::sync::Notify::new();
		let max_delay = consumer.max_delay();
		let estimate = consumer.options().estimate;
		// The furthest this track's Latest join reaches back: its playout delay, which an estimate
		// keeps within DELAY_MAX, plus a warmup capped at DELAY_MAX.
		let join_reach = consumer
			.options()
			.delay
			.min
			.unwrap_or_default()
			.max(moq_mux::container::DELAY_MAX)
			+ moq_mux::container::DELAY_MAX;
		let sample_rate = consumer.sample_rate();
		let layout = consumer.layout();
		let channels = layout.channels();
		let mut input = Input::default();
		input.format = Format::F32;
		input.sample_rate = sample_rate;
		input.layout = layout;
		// The floor the sink opens on, and what sizes its ring, so a fixed delay
		// must fit from setup. An estimated target moves: update the callback's
		// target on each write and let it stretch received PCM to converge.
		input.latency = latency;
		let mut sink = Reported::new(output.sink(input.clone(), stretch)?, report.clone());

		// One sample across every channel, the unit a write has to stay aligned to.
		let stride = channels as usize * size_of::<f32>();
		let samples = |duration: Duration| (duration.as_secs_f64() * sample_rate as f64).round() as u64;
		let mut silence = Vec::new();

		// The most the sink holds, within what it has room for. A shared delay past
		// it, such as a slow video encoder's, stays encoded in the consumer until it
		// is due instead, so the sink never grows with the delay.
		let cap = max_delay
			.max(MIN_LATENCY)
			.min(sink.room())
			.min(moq_mux::container::DELAY_MAX);

		// The longest hole worth playing through, in samples. A hole this player would
		// rather sit through is one it is already willing to buffer, which is what the
		// decoder's latency budget says, within what the sink holds: anything longer
		// is what that budget chose to skip, or silence the ring would drop along with
		// the frame after it. Past it the sink skips the hole and the clock re-anchors.
		let fill_max = samples(cap);

		let mut timeline = Timeline::default();

		// The device's output latency the clock holds for.
		let peak = Mutex::new(Peak::default());
		// Audio is placed on the clock where it is heard, so the device's output
		// latency is part of the delay video waits for too. A fixed delay is floored
		// at it instead, since audio cannot sound any sooner. Capped as the catalog
		// delay is, so a hostile advertised jitter cannot make playback retain media
		// without bound.
		let audible = |delay: Duration| {
			let device = peak.lock().unwrap().peak();
			if estimate {
				delay + device.unwrap_or_default()
			} else {
				delay.max(device.unwrap_or(MIN_LATENCY))
			}
			.min(moq_mux::container::DELAY_MAX)
		};

		// How far ahead of its due time a write may sound: what the sink holds, at
		// most its cap, plus the device's latency after it.
		let reach = || cap + peak.lock().unwrap().peak().unwrap_or_default();

		// A replacement's opening cushion and its timeline plan must agree. The
		// callback now owns target convergence, rather than write-time padding
		// subtracting the incoming frame before it reaches the sink. Like a hole,
		// the cushion is silence the sink must hold, and a write ahead of its due
		// time leads it by the device's latency too.
		let lead = |delay: Duration| latency.max(audible(delay).min(reach()).max(MIN_LATENCY));

		let schedule = presentation.consume();
		// The consumer decodes a packet once the sink has room for it. Its playhead is
		// where the shared clock says the last write sounds, rather than what the sink
		// is sounding: audio follows that clock, so a raised delay holds media encoded
		// until it is due instead of decoding toward a sink that would play it early.
		let backpressure = consumer.backpressure();
		let steer = |wrote: Option<(moq_net::Timestamp, Duration)>| {
			let shared = schedule.delay();
			backpressure.set_latency(shared.min(cap), shared.saturating_sub(cap));
			if let Some((end, mapped)) = wrote
				&& let Some(due) = moq_net::Timestamp::try_from(mapped)
					.ok()
					.and_then(|end| presentation.due(end))
			{
				backpressure.observe(end, due);
			}
		};
		steer(None);
		// What the sink holds: the shared delay, which counts the device's own
		// latency, never below that latency, and capped last at what the sink was
		// sized for, so a device reporting more than that cannot get it refused.
		let target = |sink: &O::Sink| {
			schedule
				.delay()
				.max(sink.output_latency().unwrap_or(MIN_LATENCY))
				.min(cap)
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
				Some(at) => sink.due(at, stretch),
				None => Ok(()),
			}
		};

		// The jitter target the last write held, so a rise in the stated delay applies
		// at once rather than waiting on the next write.
		let jitter = Mutex::new(None);
		// The jitter target and the catalog delay are each capped, and so is their sum,
		// so one ceiling bounds the clock however the publisher splits its advertisement.
		let capped = |jitter: Duration, delay: Option<Duration>| {
			(jitter + delay.unwrap_or_default()).min(moq_mux::container::DELAY_MAX)
		};
		let retarget = |delay: Option<Duration>| {
			let Some(jitter) = *jitter.lock().unwrap() else { return };
			if role.set_target(capped(jitter, delay)) {
				emit(Event::Moved);
			}
		};
		let receive = async {
			let mut stated = stated.clone();
			let mut retire = std::pin::pin!(retire);
			let mut resume = resume;
			// Media went missing since the last frame, so the next one does not continue it.
			let mut lost = None;
			// Declared ends no frame has crossed yet. A short utterance can declare its
			// end before its first PCM, so ends queue until a frame crosses them.
			let mut ends = VecDeque::new();
			// The newest end the trimmed reach-back declared, until a trimmed frame crosses it.
			let mut paused = None;
			// The subscription reaches the estimator's ceiling past the shared delay wherever that
			// moves, never below what it opened with, so every frame late enough to move the target
			// is observed, whatever the stretch.
			let floor = consumer.options().delay.max.unwrap_or_default();
			let mut asked = floor;
			// A raised delay can hold packets inside one long read, so what it counted reaches the
			// feedback on the report interval rather than only when the read returns.
			let mut folding = kio::clock::interval(REPORT_INTERVAL);
			loop {
				let seen = schedule.delay();
				let max = seen.saturating_add(subscribed).max(floor);
				if max != asked {
					consumer.set_max_delay(max);
					asked = max;
				}
				// Stop reading while play is held with more than the age budget queued,
				// so the subscription evicts the excess instead of this queue growing
				// without bound.
				while received
					.lock()
					.unwrap()
					.front()
					.is_some_and(|received: &Received| received.queued.elapsed() > max_delay + schedule.delay())
				{
					tokio::select! {
						() = popped.notified() => {}
						Ok(()) = stated.changed() => retarget(*stated.borrow_and_update()),
					}
				}
				let read = tokio::select! {
					read = consumer.read() => read,
					() = &mut retire => Ok(None),
					Ok(()) = stated.changed() => {
						retarget(*stated.borrow_and_update());
						continue;
					}
					_ = role.delay_changed(seen) => continue,
					_ = folding.tick(), if report.is_some() => {
						consumer.fold();
						continue;
					}
				};
				consumer.fold();
				let read = read?;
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
				received.lock().unwrap().push_back(Received {
					item,
					delay: consumer.delay(),
					queued: consumer.arrival().unwrap_or_else(Instant::now),
				});
				arrived.notify_one();
				if ended {
					// A switch point no frame passed is still where the timeline was last heard.
					return Ok::<_, Error>(resume);
				}
			}
		};
		let play = async {
			let mut catalog = stated.clone();
			// Sleep until `deadline`, recomputing it whenever the shared or the catalog delay
			// changes, so a change while asleep never leaves audio on a stale deadline.
			// Reports whether it slept at all. The speaker may run dry meanwhile, so its underruns
			// fold on the report interval here too.
			let wait = async |catalog: &mut tokio::sync::watch::Receiver<Option<Duration>>,
			                  sink: &mut Reported<O::Sink>,
			                  folding: &mut kio::clock::Interval,
			                  deadline: &(dyn Fn() -> Option<Instant> + Sync)| {
				let mut slept = false;
				loop {
					let seen = schedule.delay();
					let Some(at) = deadline().filter(|at| *at > Instant::now()) else {
						return slept;
					};
					slept = true;
					tokio::select! {
						() = kio::clock::sleep_until(at) => {}
						_ = role.delay_changed(seen) => {}
						Ok(()) = catalog.changed() => retarget(*catalog.borrow_and_update()),
						_ = folding.tick(), if report.is_some() => sink.fold(),
					}
				}
			};
			let mut phase = Phase::Fresh { silent: false };
			// The last frame written was trimmed, so a trim of this one continues that skip.
			let mut trimming = false;
			// Where the media written so far ends, on the consumer's timeline and mapped.
			let mut wrote: Option<(moq_net::Timestamp, Duration)> = None;
			let mut folding = kio::clock::interval(REPORT_INTERVAL);
			loop {
				let Received { item, delay, queued } = loop {
					if let Some(received) = received.lock().unwrap().pop_front() {
						popped.notify_one();
						break received;
					}
					let seen = schedule.delay();
					tokio::select! {
						() = arrived.notified() => {}
						// A speaker running dry while nothing arrives reaches the feedback as it reports,
						// on a period no other wake restarts.
						_ = folding.tick(), if report.is_some() => sink.fold(),
						// No write may come to carry a delay change, so the speaker follows it now.
						_ = role.delay_changed(seen) => {
							steer(wrote);
							let latency = target(&sink);
							sink.set_latency(latency)?;
							if let Some((_, end)) = wrote {
								anchor(&mut sink, end)?;
							}
						}
					}
				};
				// A replacement sink must open with the current cushion, not the
				// old floor and a target update after its initial silence was fixed.
				input.latency = lead(delay);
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
							}
						}
						continue;
					}
					None => break,
				};

				let length = frame.data.len() / stride;
				let start = Duration::try_from(frame.timestamp)?;
				let timing = timeline.push(start, length, sample_rate, fill_max);

				// A rewind or a hole too large to fill starts a new playback sink. The old
				// sink has no media clock, so its buffered audio cannot be carried across a
				// timeline region the player skipped.
				if timing.reset_sink {
					drop(sink);
					// The media either side of the break is unrelated, so its arrivals
					// stop holding the clock and the playhead starts over.
					role.reset();
					emit(Event::Restarted);
					sink = Reported::new(output.sink(input.clone(), stretch)?, report.clone());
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
				let mut moved = role.received(frame.timestamp, queued);
				// The publisher's encoder delay is on top of the arrival jitter, so the
				// clock holds both while the sink keeps sizing for jitter alone. The
				// clock holds the whole measured target, which the subscription follows,
				// though the sink holds no more of it than its cap: the rest stays encoded.
				peak.lock().unwrap().observe(sink.output_latency(), Instant::now());
				let held = audible(delay);
				*jitter.lock().unwrap() = Some(held);
				moved |= role.set_target(capped(held, *stated.borrow()));
				// The consumer releases media due further out than the sink holds only
				// when its timeline ends before the media behind it covers the hold, so
				// that little waits here instead of overflowing the sink.
				let held_back = wait(&mut catalog, &mut sink, &mut folding, &|| {
					presentation
						.due(frame.timestamp)
						.and_then(|due| due.checked_sub(reach()))
				})
				.await;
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
				silence.resize(length.min(SILENCE) * stride, 0);
				let mut quiet = timing.silence.max(short);
				while quiet > 0 && !silence.is_empty() {
					let frames = quiet.min((silence.len() / stride) as u64) as usize;
					let written = sink.write(&silence[..frames * stride])?;
					// Once full, padding is dropped just like live media. A catalog's
					// rate must not make us walk seconds of refused input samples.
					if written.dropped_sample_frames != 0 {
						break;
					}
					quiet -= frames as u64;
				}
				let written = sink.write(&frame.data)?;
				sink.fold();
				anchor(&mut sink, timing.end)?;
				let trimmed = written.dropped_sample_frames as u64;
				if trimmed > 0 {
					if let Some(report) = &report {
						report.late(1);
					}
					emit(Event::Trimmed {
						audio: Duration::from_secs_f64(trimmed as f64 / sample_rate as f64),
						skip: !std::mem::replace(&mut trimming, true),
					});
				} else {
					trimming = false;
				}
				// A dropped write leaves the sink where it was: a fresh one still opens on
				// its next write, and an utterance starts on the next frame it accepts.
				if written.accepted_sample_frames > 0 {
					phase = match phase {
						Phase::Resuming { declared } => {
							emit(Event::Utterance(start));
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
				}

				let end = start + Duration::from_secs_f64(length as f64 / sample_rate as f64);
				wrote = moq_net::Timestamp::try_from(end).ok().map(|end| (end, timing.end));
				steer(wrote);
				emit(Event::Wrote {
					end: timing.end,
					buffered: sink.buffered(),
					at: Instant::now(),
				});
				// A move has to wake whatever sleeps on a deadline computed from the old
				// schedule, since every queued frame is due earlier now.
				if moved {
					emit(Event::Moved);
				}
			}

			let end = wrote.map(|(end, _)| Duration::try_from(end)).transpose()?;
			Ok::<_, Error>(Tail {
				sink: sink.into_inner(),
				end,
			})
		};
		let (unpassed, mut tail) = tokio::try_join!(receive, play)?;
		// A replacement that wrote nothing hands on the switch point it inherited.
		tail.end = tail.end.or(unpassed);
		Ok(tail)
	}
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

/// One read the receiver queued for the player: `None` once the track ended.
struct Received {
	item: Option<Item>,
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
	if start >= at || start + reach < at {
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

/// A sink whose underruns reach its rendition's feedback: folded in after each write, on the
/// report interval while it waits for media, and when it goes, however the track ends.
struct Reported<S: Sink> {
	/// `None` only once [`into_inner`](Self::into_inner) took it.
	sink: Option<S>,
	report: Option<Arc<moq_mux::report::Received>>,
	/// The sink's underruns as of the last fold.
	underruns: u64,
}

impl<S: Sink> Reported<S> {
	fn new(sink: S, report: Option<Arc<moq_mux::report::Received>>) -> Self {
		Self {
			sink: Some(sink),
			report,
			underruns: 0,
		}
	}

	/// Add the underruns the sink counted since the last fold.
	fn fold(&mut self) {
		let (Some(report), Some(sink)) = (&self.report, &self.sink) else {
			return;
		};
		let underruns = sink.underruns();
		let mut delta = hang::echo::Rendition::default();
		delta.underruns = underruns.saturating_sub(self.underruns);
		if delta.underruns != 0 {
			report.add(&delta);
		}
		self.underruns = underruns;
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
