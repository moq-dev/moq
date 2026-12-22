//! Subscribe to an encoded audio track and emit raw PCM.

use std::collections::VecDeque;
use std::task::Poll;

#[cfg(test)]
use kio::clock::Instant;
use moq_mux::container::Read as Encoded;
use std::time::Duration;

use bytes::Bytes;

use super::backpressure::{self, Backpressure};
use super::decoder::{Config, Decoder};
use super::observer::Observer;
use super::{Rejected, Submitted};
use crate::resample::{Remix, Resampler};
use crate::{Activity, Error, Format, Frame, Layout};
pub use moq_mux::container::Delay;
use moq_mux::estimate::{Mode, Target};

/// The most lost media concealed per gap; the rest is a [`Read::Gap`]. libopus CELT turns to
/// noise past five lost packets (100 ms at 20 ms), still about -20 dB below the speech it
/// replaces, and the audio after a longer concealment recovers twice as far from the original.
/// SILK fades to near silence over the same span.
const CONCEAL_MAX: Duration = Duration::from_millis(100);

/// One item of a [`Consumer`] read, in delivery order: decoded PCM, or a break in it.
///
/// The decoded counterpart of [`moq_mux::container::Read`], and the same shape
/// `moq_video::decode::Read` has, so a player handles loss and ends alike for
/// every media type.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Read {
	/// Decoded PCM.
	Frame(Frame),
	/// Media after what was already read was lost: a group was skipped or never arrived,
	/// or a packet's timestamp did not continue the previous one. What follows does not
	/// continue what came before, and every sample decoded before the loss precedes it.
	///
	/// A codec that conceals loss (Opus) fills up to the first 100 ms of the
	/// loss with [`Read::Frame`]s first, so the gap covers only the rest, and a shorter loss
	/// reads as no gap at all. A loss across a declared [`Read::End`] is never concealed.
	///
	/// The span is an upper bound, and `timestamp` is in the scale of the frame that follows.
	#[non_exhaustive]
	Gap {
		/// The furthest presentation point already read.
		timestamp: moq_net::Timestamp,
		/// How long until the next frame resumes.
		duration: Duration,
	},
	/// The publisher stopped its encoder: it paused, switched source, or finished.
	///
	/// Frames that follow and start before `end` are the stopped encoder's remaining
	/// media: its codec drain, trimmed at `end`, and the resampler's tail. The first frame
	/// at or past `end` comes from a fresh encoder, since a timeline only moves forward.
	#[non_exhaustive]
	End {
		/// Where the stopped encoder's media stops.
		end: moq_net::Timestamp,
	},
}

/// Where a consumer starts on a track that already holds groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Start {
	/// Start as far back as [`Delay::max`] (zero by default) plus the track's warmup allows.
	/// To decode every cached group, leave [`Delay::min`] unset and set [`Delay::max`] to `None`.
	#[default]
	Oldest,
	/// Start at the group covering the live edge less the playout delay and the catalog's
	/// warmup, skipping the older cached groups. Opening waits for the track's live edge, or
	/// its end.
	Latest,
}

/// The delay a subscription for `options` carries: theirs, with the playout delay `stated` as the
/// min, where a live join starts. [`Start::Oldest`] states none, which reaches back as far as the
/// max delay allows rather than join the live edge.
fn subscribed(options: &Options, stated: Duration) -> Delay {
	match options.start {
		Start::Oldest => options.delay.with_min(None),
		Start::Latest => options.delay.with_min(stated),
	}
}

/// PCM output conversion requested from [`Consumer`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Output {
	/// How to pack samples in each emitted frame.
	pub format: Format,
	/// Output sample rate, or the codec rate when absent.
	pub sample_rate: Option<u32>,
	/// Output layout, or the codec layout when absent.
	pub layout: Option<Layout>,
}

/// What a [`Consumer`] has read and decoded, cumulative for its life.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Stats {
	/// Packets read off the track, including any a [`Backpressure`] gate still holds encoded.
	pub frames: u64,
	/// Payload bytes of those packets.
	pub bytes: u64,
	/// Packets decoded.
	pub decoded: u64,
	/// Packets the decoder refused.
	pub errors: u64,
	/// The newest packet's media timestamp and the wall time it was read, once one was.
	pub arrival: Option<hang::echo::Arrival>,
}

/// Subscription, decoder, and output policy for [`Consumer`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// Low-level decoder configuration.
	pub decoder: Config,
	/// PCM output conversion.
	pub output: Output,
	/// How far behind the live edge playback runs.
	///
	/// [`Delay::min`] is the playout delay: the jitter buffer a player holds ahead of the
	/// playhead, reported by [`Consumer::delay`], and where a cold join starts. With
	/// [`estimate`](Self::estimate) it is a floor under the measured delay instead. A
	/// [`Start::Latest`] subscription states whichever delay the player holds as its min,
	/// following the estimate; a [`Start::Oldest`] one states none, reaching back by [`Delay::max`]
	/// plus the track's warmup.
	/// A `min` beyond the track's max age is refused. [`Delay::max`] is how far a group may fall
	/// behind the live edge before the subscription skips it, and how long a missing group is
	/// waited for; it adds no buffering.
	pub delay: Delay,
	/// Measure the playout delay from arrival timing, never below [`Delay::min`] (default:
	/// `true`). `false` holds exactly `delay.min`.
	pub estimate: bool,
	/// Initial cached-group policy.
	pub start: Start,
	/// The subscription priority, ordering this track against the others on the session under
	/// congestion: higher is sent first. Defaults to hang's `PRIORITY.audio`;
	/// [`Consumer::set_priority`] moves it while running.
	pub priority: i8,
}

impl Default for Options {
	fn default() -> Self {
		Self {
			decoder: Config::default(),
			output: Output::default(),
			delay: Delay::default(),
			estimate: true,
			start: Start::default(),
			priority: hang::catalog::PRIORITY.audio,
		}
	}
}

impl Options {
	/// Build default real-time consumer options.
	pub fn new() -> Self {
		Self::default()
	}
}

// Before the first read, playout can give the ordered reader its own
// budget. A standalone decoder measures arrivals on the ordered reader.
#[derive(Default)]
enum Timing {
	#[default]
	Ordered,
	Pending(Box<Observer>),
	Playout {
		observer: Box<Observer>,
		budget: Duration,
	},
}

impl Timing {
	fn observer(&mut self) -> Option<&mut Observer> {
		match self {
			Self::Ordered => None,
			Self::Pending(observer) | Self::Playout { observer, .. } => Some(observer),
		}
	}
}

/// Subscribe to a moq-mux audio track and emit decoded PCM in the requested
/// [`Output`].
///
/// The mirror of [`encode::Producer`](crate::encode::Producer): output format /
/// sample rate / layout are fixed at construction, and
/// [`read`](Self::read) returns [`Read`] events carrying decoded samples and track boundaries.
pub struct Consumer {
	decoder: Decoder,
	timing: Timing,
	track: moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
	/// The subscription's preferences, for a priority change, until the track ends: holding them
	/// past that would keep the publisher's demand the container released.
	control: Option<moq_net::track::Control>,
	resampler: Option<Resampler>,
	/// Converts the decoded layout to the output's, when they differ.
	remix: Option<Remix>,
	options: Options,
	max_delay: std::time::Duration,
	/// The track's max age, which clamps the max delay.
	max_age: Option<std::time::Duration>,
	/// Prime after a join or loss, never after a declared endpoint or at the track's
	/// first packet, which the codec's own delay already primes.
	warmup: Duration,
	warmup_pending: bool,
	/// Media decoded so far, up to the warmup. A gap keeps the codec's history, which primes
	/// it as the browser's pre-roll does, so only what this falls short of is trimmed.
	primed: Duration,
	/// Whether a packet was read or lost yet, so the track's first packet can be told apart.
	started: bool,
	warmup_until: Option<Warmup>,
	resolved_sample_rate: u32,
	resolved_layout: Layout,
	/// Where the next packet's timestamp should land: the last packet's timestamp
	/// plus the media it covered, including the codec delay the decoder trimmed off
	/// the front. A packet that misses it is a hole nobody declared.
	next_start: Option<moq_net::Timestamp>,
	/// Frames decoded and not yet handed back, so a gap's tail can be returned
	/// ahead of the packet that exposed it, each frame with when the packet it
	/// begins in arrived.
	ready: VecDeque<(Read, Option<kio::clock::Instant>)>,
	/// Codec activity spans the resampler's buffered output still covers.
	spans: VecDeque<ActivitySpan>,
	/// Activity and arrival of the last span the output ran past, for the rounding
	/// samples the filter leaves beyond the final input boundary.
	trailing: (Activity, Option<kio::clock::Instant>),
	/// Timestamp of the first encoded packet in this decoder epoch, used to
	/// interpret codec delay and a terminal marker.
	epoch: Option<moq_net::Timestamp>,
	/// Codec delay trimmed since the current decoder epoch began.
	delay_trimmed: usize,
	/// Codec-rate terminal frames emitted since `terminal_start`.
	frames_decoded: usize,
	/// Logical endpoint carried by an empty legacy frame before terminal packets.
	end: Option<moq_net::Timestamp>,
	/// The group `end` came from: it bounds only the terminal packets that follow it there.
	end_group: u64,
	/// Presentation time of the first decoded terminal frame.
	terminal_start: Option<moq_net::Timestamp>,
	/// The playout delay, fixed or estimated from arrivals.
	target: Target,
	/// The playout delay the subscription states as its [`Delay::min`] in place of
	/// [`Options::delay`]'s.
	stated: Duration,
	/// Packets read and observed but not yet decoded, held by the [`Backpressure`] gate,
	/// each with when it arrived, and how many of them are gaps or ends.
	pending: VecDeque<(Encoded, kio::clock::Instant)>,
	breaks: usize,
	/// When the latest packet taken off the gate arrived.
	popped: Option<kio::clock::Instant>,
	/// When the packet the latest frame read begins in arrived.
	arrived: Option<kio::clock::Instant>,
	/// The track ended, or failed with this error, behind whatever is pending.
	ended: Option<Option<Error>>,
	/// The gate, while its [`Backpressure`] handle lives.
	gate: Option<kio::Consumer<backpressure::State>>,
	/// The latest gap or end handed over: a playhead at or before it is from the timeline it ended.
	boundary: Option<Duration>,
	/// The duration of the latest decoded packet, which the next one is taken to match.
	frame: Duration,
	/// What [`stats`](Self::stats) reports.
	stats: Stats,
	/// Whether the latest packet was rejected, so a run of rejections warns once.
	rejecting: bool,
	/// Packets the decoder holds output for, and the breaks read behind them, in
	/// stream order. Empty whenever the decoder readies each packet at once.
	steps: VecDeque<Step>,
}

/// What [`Consumer::next`] hands [`Consumer::read`].
enum Next {
	Read(Encoded),
	/// Flush the decoder: nothing has arrived to follow the output it holds ahead of a break.
	Flush,
	/// The track failed: hand over what the decoder and resampler still hold before the error.
	Drain,
}

/// A packet the decoder was handed and has not readied output for.
#[derive(Clone)]
struct Held {
	/// The last concealed packet before residual silence.
	fade: bool,
	timestamp: moq_net::Timestamp,
	/// The group it arrived in, or `None` for a concealed loss.
	group: Option<u64>,
	origin: Origin,
	/// Whether it was checked against the timeline yet, which waits for every
	/// earlier packet's output.
	begun: bool,
	/// When it arrived, or for a concealed loss the packet that exposed it.
	arrived: Option<kio::clock::Instant>,
}

/// Where a packet stands against the start of its track.
#[derive(Clone, Copy)]
enum Origin {
	/// The encoder's first packet.
	Start,
	/// The first packet read, from this group. It proves the encoder's first once the publisher
	/// skips every group below, which can arrive after the packet does.
	First(u64),
	/// It follows another packet or a loss.
	Later,
}

/// The output being trimmed while the codec warms up.
struct Warmup {
	until: moq_net::Timestamp,
	/// The group of the first packet read, until any of its output is trimmed: nothing is owed if
	/// that turns out to be the track's first.
	first: Option<u64>,
}

/// What the decoder's output still has to be placed against, in stream order.
enum Step {
	Packet(Held),
	Gap {
		timestamp: moq_net::Timestamp,
		duration: Duration,
	},
	End {
		group: u64,
		end: moq_net::Timestamp,
	},
}

struct ActivitySpan {
	end: moq_net::Timestamp,
	activity: Activity,
	/// When the packet it came from arrived.
	arrived: Option<kio::clock::Instant>,
}

impl Consumer {
	/// Subscribe to `name` in `broadcast`, using the catalog entry to pick the
	/// codec.
	pub async fn new(
		broadcast: &moq_net::broadcast::Consumer,
		catalog: &hang::catalog::AudioConfig,
		name: impl Into<String>,
		options: Options,
	) -> Result<Self, Error> {
		Self::from_binding(&moq_mux::Binding::new(broadcast.clone()), catalog, name, options).await
	}

	/// [`new`](Self::new), subscribing through `binding`, which follows a cold on-demand claim
	/// onto its job (see [`moq_mux::Binding::subscribe`]).
	pub async fn from_binding(
		binding: &moq_mux::Binding,
		catalog: &hang::catalog::AudioConfig,
		name: impl Into<String>,
		options: Options,
	) -> Result<Self, Error> {
		Self::prepare(catalog, options)?.subscribe(binding, name).await
	}

	/// Open the decoder before requesting the rendition's broadcast.
	pub fn prepare(catalog: &hang::catalog::AudioConfig, options: Options) -> Result<Prepared<'_>, Error> {
		// Only a codec, layout, or description the decoder refuses is a capability refusal.
		// Codec faults and conditions learned from the subscription, such as retention,
		// keep their original errors.
		let setup = |err| match err {
			Error::Unsupported(reason) => Error::UnsupportedConfig(reason),
			err => err,
		};
		let decoder = Decoder::new(catalog, &options.decoder).map_err(setup)?;
		let sample_rate = options.output.sample_rate.unwrap_or_else(|| decoder.sample_rate());
		let layout = options.output.layout.unwrap_or_else(|| decoder.layout());
		let remix = (decoder.layout() != layout)
			.then(|| Remix::new(decoder.layout(), layout))
			.transpose()
			.map_err(setup)?;

		if sample_rate == 0 {
			return Err(Error::Unsupported("output sample rate must be > 0".into()));
		}

		Ok(Prepared {
			catalog,
			options,
			decoder,
			sample_rate,
			layout,
			remix,
		})
	}
}

/// An open decoder ready to subscribe to its catalog rendition.
pub struct Prepared<'a> {
	catalog: &'a hang::catalog::AudioConfig,
	options: Options,
	decoder: Decoder,
	sample_rate: u32,
	layout: Layout,
	remix: Option<Remix>,
}

impl Prepared<'_> {
	/// Subscribe through the resolved binding, reusing the open decoder.
	pub async fn subscribe(self, binding: &moq_mux::Binding, name: impl Into<String>) -> Result<Consumer, Error> {
		let Self {
			catalog,
			options,
			decoder,
			sample_rate,
			layout,
			remix,
		} = self;
		let name = name.into();
		let warmup = catalog.warmup.unwrap_or_default().min(moq_mux::container::DELAY_MAX);
		let delay = options.delay.min.unwrap_or_default();
		let mode = if options.estimate {
			Mode::Auto(delay)
		} else {
			Mode::Fixed(delay)
		};
		let mut target = Target::new(mode, catalog.jitter);
		// Seed fixed clocks before the first observation. Explicit packet
		// durations (including an AAC AudioSpecificConfig) take precedence.
		use hang::catalog::AudioCodec;
		let samples = match &catalog.codec {
			AudioCodec::Mp3 if catalog.sample_rate >= 32_000 => Some(1152),
			AudioCodec::Mp3 => Some(576),
			AudioCodec::AAC(aac) if aac.profile == 2 => Some(1024),
			AudioCodec::AAC(aac) if matches!(aac.profile, 5 | 29) => Some(2048),
			AudioCodec::Mp2 => Some(1152),
			_ => None,
		};
		if let Some(samples) = samples
			&& catalog.sample_rate > 0
		{
			target.set_frame(Duration::from_secs_f64(samples as f64 / catalog.sample_rate as f64));
		}
		// The subscription states the playout delay as its min from the start, the estimate's cold
		// start included, so a live join reaches back by it (see `next`).
		let stated = target.delay();
		let playout = moq_mux::container::Playout::new(subscribed(&options, stated), warmup);
		// The whole delay from the start, as the container keeps it: the transport enforces the
		// max too, so a narrower one while joining would drop the groups queued behind a reader
		// slow to take its first, and the publisher should never see a stated zero min first.
		let name = hang::catalog::Reference::track(catalog, &name).to_owned();
		let timing = options.estimate && (options.start == Start::Latest || options.delay.max.is_some());
		let subscription = playout.subscription(
			moq_net::track::Subscription::default()
				.with_ranges([moq_net::track::Range::ALL.with_priority(options.priority)]),
		);
		let (_, (mut subscriber, timing)) = binding
			.open(move |broadcast| {
				let track = broadcast.track(&name)?;
				Ok(super::observer::Open {
					primary: track.subscribe(subscription.clone()).into_inner(),
					timing: timing.then(|| track.unmetered().subscribe(subscription.clone()).into_inner()),
				})
			})
			.await
			.map_err(Error::from_mux)?;
		// The live edge is known only once the feed is live, so wait for it rather than read the
		// backlog of a warm copy still waiting on its source; the wait ends with the track.
		if options.start == Start::Latest {
			subscriber.largest().await;
		}
		let control = subscriber.control();
		let track = subscriber;
		let max_age = track.info().max_age;
		let max_delay = options
			.delay
			.max
			.unwrap_or(Duration::MAX)
			.min(max_age.unwrap_or(Duration::MAX));
		// Holding longer than the publisher's max age would wait on groups that go stale
		// before they play, so the caller asked for something impossible.
		let delay = options.delay.min.unwrap_or_default();
		if let Some(max_age) = max_age
			&& delay > max_age
		{
			return Err(Error::Unsupported(format!(
				"playout delay {delay:?} exceeds the track's max age of {max_age:?}"
			)));
		}
		// The catalog says how the track is framed, and it is not always the legacy
		// wire: `moq import fmp4` publishes CMAF. Reading a moof+mdat fragment as a
		// varint timestamp plus a payload decodes to garbage rather than failing.
		let container = moq_mux::catalog::hang::Wire::try_from(catalog)?;
		// The start reaches the playout delay plus the warmup back, while the container skips at
		// the max delay alone.
		let track = playout.consumer(track, container);

		Ok(Consumer {
			timing: match timing {
				Some(track) => Timing::Pending(Box::new(Observer::new(
					track,
					moq_mux::catalog::hang::Wire::try_from(catalog)?,
				))),
				None => Timing::Ordered,
			},
			target,
			stated,
			decoder,
			track,
			control: Some(control),
			resampler: None,
			remix,
			options,
			max_delay,
			max_age,
			warmup,
			warmup_pending: !warmup.is_zero(),
			primed: Duration::ZERO,
			warmup_until: None,
			started: false,
			resolved_sample_rate: sample_rate,
			resolved_layout: layout,
			next_start: None,
			ready: VecDeque::new(),
			spans: VecDeque::new(),
			trailing: (Activity::Active, None),
			epoch: None,
			delay_trimmed: 0,
			frames_decoded: 0,
			end: None,
			end_group: 0,
			terminal_start: None,
			pending: VecDeque::new(),
			breaks: 0,
			popped: None,
			arrived: None,
			ended: None,
			gate: None,
			boundary: None,
			frame: Duration::ZERO,
			steps: VecDeque::new(),
			stats: Stats::default(),
			rejecting: false,
		})
	}
}

impl Consumer {
	/// The decoder backend name in use, e.g. `"libopus"`, `"symphonia"`, or `"mediafoundation"`.
	pub fn name(&self) -> &str {
		self.decoder.name()
	}

	/// The options this consumer was built with.
	pub fn options(&self) -> &Options {
		&self.options
	}

	/// The effective skip budget after clamping to the track's max age, excluding decoder warmup.
	pub fn max_delay(&self) -> std::time::Duration {
		self.max_delay
	}

	/// Move [`Delay::max`] mid-stream, clamped to the track's max age like [`Options::delay`].
	///
	/// A player whose playout delay moves calls this to keep the subscription reaching as far
	/// behind it. Native playout uses this for arrival observation and gives
	/// ordered playback its own shorter budget.
	///
	/// A history subscription, [`Start::Oldest`] with no [`Delay::max`], reads every group in
	/// order and ignores it: the transport delivers nothing past a missing group, so there is no
	/// budget to skip at.
	pub fn set_max_delay(&mut self, max: std::time::Duration) {
		if self.options.start == Start::Oldest && self.options.delay.max.is_none() {
			return;
		}
		self.options.delay = self.options.delay.with_max(max);
		if let Some(observer) = self.timing.observer() {
			let current = observer.track.subscription();
			let updated = self
				.options
				.delay
				.with_max(max.saturating_add(self.warmup))
				.subscription(current.clone());
			if updated != current {
				let _ = observer.track.update(updated);
			}
		}
		self.track.set_delay(self.current_delay());
		self.max_delay = max.min(self.max_age.unwrap_or(std::time::Duration::MAX));
	}

	/// Give up on a missing group once a later group has waited this long.
	pub(crate) fn skip_after(&mut self, budget: Duration) {
		if matches!(self.timing, Timing::Playout { budget: held, .. } if held == budget) {
			return;
		}
		let observer = match std::mem::take(&mut self.timing) {
			Timing::Ordered => return,
			Timing::Pending(observer) | Timing::Playout { observer, .. } => observer,
		};
		self.timing = Timing::Playout { observer, budget };
		self.track.set_delay(self.current_delay());
	}

	/// Move [`Options::priority`] mid-stream, updating the subscription in place rather than
	/// resubscribing, so nothing already fetched is dropped or fetched again.
	pub fn set_priority(&mut self, priority: i8) {
		self.options.priority = priority;
		self.update_ranges(|range| range.priority = priority);
	}

	/// Prefer the next audible group over the furthest one in the buffer.
	pub(crate) fn oldest_first(&mut self) {
		self.update_ranges(|range| range.order = moq_net::track::Order::Ascending);
	}

	fn update_ranges(&mut self, update: impl Fn(&mut moq_net::track::Range)) {
		let timing = self.timing.observer().map(|observer| observer.track.control());
		for control in self.control.iter().chain(timing.iter()) {
			let current = control.subscription();
			let mut subscription = current.clone();
			for range in &mut subscription.ranges {
				update(range);
			}
			if subscription != current {
				// A closed track has nothing left to schedule.
				let _ = control.update(subscription);
			}
		}
	}

	/// The playout delay to hold ahead of the playhead right now: the fixed
	/// [`Delay::min`], or with [`Options::estimate`] the estimate from every frame read so far.
	///
	/// The estimate measures when each packet landed in this node's cache
	/// ([`moq_mux::container::Consumer::arrival`]), so neither a hole the container waits out nor
	/// a late read holds the packets behind it as jitter.
	pub fn delay(&self) -> Duration {
		self.target.delay()
	}

	// The delay the subscription carries; see [`subscribed`].
	fn current_delay(&self) -> Delay {
		let delay = subscribed(&self.options, self.stated);
		match self.timing {
			Timing::Playout { budget, .. } => delay.with_max(delay.max.map_or(budget, |max| max.min(budget))),
			_ => delay,
		}
	}

	/// Sample rate samples are actually delivered at, which is
	/// [`Output::sample_rate`] resolved against the catalog.
	pub fn sample_rate(&self) -> u32 {
		self.resolved_sample_rate
	}

	/// Layout samples are actually delivered in.
	pub fn layout(&self) -> Layout {
		self.resolved_layout
	}

	/// Gate decoding behind the returned [`Backpressure`], replacing any earlier gate.
	///
	/// [`read`](Self::read) keeps reading packets as they arrive and holds them encoded
	/// until the gate admits them. Dropping the handle decodes every packet as it arrives
	/// again.
	pub fn backpressure(&mut self) -> Backpressure {
		let (backpressure, gate) = Backpressure::new();
		self.gate = Some(gate);
		backpressure
	}

	/// When the packet behind the latest decoded frame landed in this node's cache
	/// ([`moq_mux::container::Consumer::arrival`]), which a hole or a gate holding it encoded
	/// may have kept well before [`read`](Self::read) handed the frame over.
	pub fn arrival(&self) -> Option<kio::clock::Instant> {
		self.arrived
	}

	/// What this consumer has read and decoded so far.
	pub fn stats(&self) -> Stats {
		self.stats.clone()
	}

	/// Read decoded PCM or a track boundary, or `None` when the track ends.
	///
	/// [`Frame::activity`] reports whether the packet these samples came from
	/// coded audio. It describes where the frame begins, so a resampled
	/// frame that straddles a change carries the activity its first sample came
	/// from and the next frame carries the new one.
	///
	/// A timestamp that doesn't continue the previous packet is a hole in the
	/// output, not a splice: nothing is carried across it, and the frames on either
	/// side stay anchored to their own packet timeline, so the hole is there to
	/// see. "Doesn't continue" allows for the quantization the stamps carry, which
	/// on a millisecond-stamped ingest is most of a millisecond.
	///
	/// A packet the codec rejects (truncated, corrupt, or using a feature it lacks) is
	/// dropped and logged, warning once per run of them, and counted in
	/// [`Stats::errors`]; the media it held becomes such a hole. Every error returned
	/// ends the track.
	pub async fn read(&mut self) -> Result<Option<Read>, Error> {
		loop {
			if let Some(read) = self.pop_ready() {
				return Ok(Some(read));
			}

			match self.next().await? {
				Some(Next::Flush) => self.flush_held()?,
				Some(Next::Drain) => self.finish()?,
				Some(Next::Read(Encoded::Frame { group, frame, .. })) => {
					let first = !std::mem::replace(&mut self.started, true);
					// A group with nothing below it, which its publisher declares by skipping
					// every start before it, is the track's first, and a group delivers from its
					// frame 0 or not at all, so reading it first means decoding from the
					// encoder's first packet. A finished group's end marker may come first; it
					// carries no media.
					let origin = match first {
						true if self.track.is_skipped(0..group) => Origin::Start,
						true => Origin::First(group),
						false => Origin::Later,
					};
					let held = Held {
						fade: false,
						timestamp: frame.timestamp,
						group: Some(group),
						origin,
						begun: false,
						arrived: self.popped,
					};
					// A packet the codec rejects leaves it usable: drop the packet and read on,
					// and the next one that decodes starts past a hole in the timeline.
					match self.submit(&frame.payload, held)? {
						Ok(()) => {
							self.stats.decoded += 1;
							self.rejecting = false;
						}
						Err(Rejected(reason)) => {
							self.stats.errors += 1;
							if std::mem::replace(&mut self.rejecting, true) {
								tracing::debug!(%reason, "dropping an audio packet the decoder rejected");
							} else {
								tracing::warn!(%reason, "dropping an audio packet the decoder rejected");
							}
						}
					}
				}
				Some(Next::Read(Encoded::Gap {
					timestamp, duration, ..
				})) => {
					// A second break behind held output: the first one's far side is here.
					if self.held_break().is_some() {
						self.flush_held()?;
					}
					self.started = true;
					self.steps.push_back(Step::Gap { timestamp, duration });
					self.advance()?;
				}
				Some(Next::Read(Encoded::End { group, end, .. })) => {
					if self.held_break().is_some() {
						self.flush_held()?;
					}
					self.steps.push_back(Step::End { group, end });
					self.advance()?;
				}
				// A read kind added later carries nothing this decoder plays.
				Some(_) => continue,
				None => {
					self.finish()?;
					return Ok(self.pop_ready());
				}
			}
		}
	}

	/// Submit one packet, an empty one concealing a lost packet, and place whatever
	/// output the decoder readies.
	///
	/// A packet submitted while the decoder holds an earlier one's output is checked
	/// against the timeline only once that output is placed, since until then
	/// nothing says where the earlier packet ends. A packet the codec rejects is
	/// returned as such and readies nothing to place.
	fn submit(&mut self, payload: &[u8], mut packet: Held) -> Result<Submitted, Error> {
		if self.steps.is_empty() {
			self.begin(&packet)?;
			packet.begun = true;
		}
		self.decode(payload, packet)
	}

	/// Hand the decoder one packet already placed in stream order, and place whatever
	/// output it readies.
	fn decode(&mut self, payload: &[u8], packet: Held) -> Result<Submitted, Error> {
		self.steps.push_back(Step::Packet(packet));
		match self.decoder.submit(payload) {
			Ok(Ok(())) => {}
			Ok(Err(rejected)) => {
				self.steps.pop_back();
				return Ok(Err(rejected));
			}
			Err(err) => {
				self.steps.pop_back();
				return Err(err);
			}
		}
		self.advance()?;
		Ok(Ok(()))
	}

	/// Place the decoder's ready output, and the breaks between it, in stream order.
	///
	/// Each packet comes out as exactly one output, in order, though a codec that
	/// pipelines (Media Foundation) readies it only after later packets or the
	/// flush. Placing each output by the packet it came from keeps the timeline the
	/// same whether the codec holds output or not.
	fn advance(&mut self) -> Result<(), Error> {
		loop {
			match self.steps.front_mut() {
				None => {
					// One output per packet: an output past the packets has no place.
					if self.decoder.receive()?.is_some() {
						return Err(self.contract());
					}
					return Ok(());
				}
				Some(Step::Packet(packet)) if !packet.begun => {
					let held = packet.clone();
					self.begin(&held)?;
					// Only once begun: a failed begin is retried on the next read.
					if let Some(Step::Packet(packet)) = self.steps.front_mut() {
						packet.begun = true;
					}
				}
				Some(Step::Packet(_)) => {
					let delay = self.decoder.delay_remaining();
					let Some(decoded) = self.decoder.receive()? else {
						return Ok(());
					};
					// Codec delay trimmed off the front is media this packet covered even
					// though no samples came out, so it still moves the packet after it along.
					let trimmed = delay - self.decoder.delay_remaining();
					let Some(Step::Packet(packet)) = self.steps.pop_front() else {
						unreachable!("the front step is a packet");
					};
					self.place(decoded, trimmed, &packet)?;
				}
				Some(Step::Gap { .. }) => {
					let Some(Step::Gap { timestamp, duration }) = self.steps.pop_front() else {
						unreachable!("the front step is a gap");
					};
					self.lost(timestamp, duration)?;
				}
				// The resampler keeps running, unless a fresh encoder's end opens a later group
				// behind a prior end: the stopped encoder's final packets follow in the marker's
				// group and continue its media. What it still holds comes out
				// after the end, starting before it, once a fresh encoder or the track's end
				// drains it.
				Some(Step::End { .. }) => {
					let Some(Step::End { group, end }) = self.steps.pop_front() else {
						unreachable!("the front step is an end");
					};
					// A later group opening with its own end comes from a fresh encoder too,
					// before any of its packets begin.
					if self.end.is_some() && group != self.end_group {
						self.restart()?;
						self.fresh_encoder();
					}
					self.boundary = Some(Duration::try_from(end)?);
					self.end = Some(end);
					self.end_group = group;
					self.frames_decoded = 0;
					self.terminal_start = None;
					self.ready.push_back((Read::End { end }, None));
				}
			}
		}
	}

	/// The break the decoder's held output precedes: `Some(None)` for a loss, which
	/// nothing after it continues, or `Some(Some(group))` for a declared end, whose
	/// group's remaining packets still continue it. `None` when it holds nothing
	/// ahead of a break.
	fn held_break(&self) -> Option<Option<u64>> {
		if self.steps.is_empty() {
			return None;
		}
		let mut held = self.end.map(|_| Some(self.end_group));
		for step in &self.steps {
			match step {
				Step::Gap { .. } => return Some(None),
				Step::End { group, .. } => held = Some(Some(*group)),
				Step::Packet(_) => {}
			}
		}
		held
	}

	/// Hand back every output the decoder holds, and the breaks queued behind it.
	fn flush_held(&mut self) -> Result<(), Error> {
		self.decoder.flush()?;
		self.advance()?;
		if !self.steps.is_empty() {
			return Err(self.contract());
		}
		Ok(())
	}

	/// Queue what the codec still holds, then the resampler's tail, once the track is done.
	fn finish(&mut self) -> Result<(), Error> {
		self.flush_held()?;
		if let Some((frame, arrived)) = self.flush()? {
			self.ready.push_back((Read::Frame(frame), arrived));
		}
		Ok(())
	}

	/// The error for a decoder that broke the one-output-per-packet contract.
	fn contract(&self) -> Error {
		Error::Codec(format!(
			"{} did not ready exactly one output per packet, and playback places one per packet",
			self.decoder.name()
		))
	}

	/// Settle where `packet` lands once every earlier packet's output is placed: a
	/// fresh encoder past a declared end restarts the timeline, and a timestamp
	/// that misses where the last packet ended is a hole.
	fn begin(&mut self, packet: &Held) -> Result<(), Error> {
		// A later group after a declared end comes from a fresh encoder; the end's
		// own group carries the stopped encoder's final packets, trimmed below.
		if let Some(group) = packet.group
			&& self.end.is_some()
			&& group != self.end_group
		{
			self.restart()?;
			self.fresh_encoder();
		}

		// Undeclared holes are routine: a skipped stalled group, a packet the
		// decoder refused, an ingest that resynced. Drop the timeline's state at
		// the edge, before the packet after it is placed.
		//
		// Skipped once an end marker arrives, because from there the terminal
		// phase reconstructs each batch's time from the marker rather than
		// reading it off the packet, so there is nothing left to compare.
		let timestamp = packet.timestamp;
		if self.end.is_none()
			&& let Some(next) = self.next_start
			&& discontinuous(next, timestamp)?
		{
			// A hole is lost media, concealed as far as the codec can.
			let next = self.conceal(timestamp)?.unwrap_or(next);
			if discontinuous(next, timestamp)? {
				if let Some((frame, arrived)) = self.gap()? {
					self.ready.push_back((Read::Frame(frame), arrived));
				}
				// From where the timeline should have continued to where it did, which an
				// overlap leaves empty.
				let start = earlier(
					next.convert(timestamp.scale().ok_or(moq_net::TimeOverflow)?)?,
					timestamp,
				);
				let duration = timestamp.checked_sub(start)?.try_into()?;
				self.ready.push_back((
					Read::Gap {
						timestamp: start,
						duration,
					},
					None,
				));
			}
		}
		Ok(())
	}

	/// Handle media the container reports lost, behind whatever the resampler held
	/// from before the loss.
	fn lost(&mut self, timestamp: moq_net::Timestamp, duration: Duration) -> Result<(), Error> {
		let resume = resume(timestamp, duration)?;
		// Groups lost past a declared end were the fresh encoder's, so the packet
		// after them still comes from it, and decodes as its first, unprimed: a wire
		// before lite-07 names the run the publisher skipped across its silence a
		// drop, so after every pause this gap is that silence, not lost media, and
		// stays silent rather than concealed.
		let fresh = self.end.is_some();
		// Lost media continues the codec's history as far as it conceals, and only
		// the rest is a hole.
		let timestamp = match self.conceal(resume)? {
			Some(end) if !discontinuous(end, resume)? => return Ok(()),
			Some(end) => earlier(end.convert(resume.scale().ok_or(moq_net::TimeOverflow)?)?, resume),
			None => timestamp,
		};
		self.boundary = Some(Duration::try_from(timestamp)?);
		self.restart()?;
		self.warmup_pending = !self.warmup.is_zero();
		if fresh {
			self.fresh_encoder();
		}
		let duration = resume.checked_sub(timestamp)?.try_into()?;
		self.ready.push_back((Read::Gap { timestamp, duration }, None));
		Ok(())
	}

	/// Conceal the packets lost between where the timeline should continue and `resume`, up to
	/// [`CONCEAL_MAX`], returning where the concealed audio ends. `None` when nothing is
	/// concealed: nothing decoded since the last break, a declared end is pending, the codec
	/// cannot conceal, or a later packet already went to the decoder ahead of the loss.
	fn conceal(&mut self, resume: moq_net::Timestamp) -> Result<Option<moq_net::Timestamp>, Error> {
		let Some(start) = self.next_start else {
			return Ok(None);
		};
		if self.end.is_some() || self.frame.is_zero() || !self.decoder.conceals() || !self.steps.is_empty() {
			return Ok(None);
		}
		// A millisecond-stamped resume may land up to a millisecond before the packet ending there.
		let lost = Duration::try_from(resume)?
			.saturating_sub(Duration::try_from(start)?)
			.saturating_add(Duration::from_millis(1));
		let packets = (lost.min(CONCEAL_MAX).as_nanos() / self.frame.as_nanos()) as usize;
		if packets == 0 {
			return Ok(None);
		}
		// Each concealed packet is placed by the samples before it, not by the previous one's
		// stamp, which a coarse timescale would round down packet by packet.
		let rate = self.decoder.sample_rate();
		let samples = ((self.frame.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000) as usize;
		// A codec that refuses to conceal one packet conceals none after it either.
		let mut concealed = 0;
		while concealed < packets {
			let held = Held {
				fade: concealed + 1 == packets && discontinuous(advance(start, packets * samples, rate)?, resume)?,
				timestamp: advance(start, concealed * samples, rate)?,
				group: None,
				origin: Origin::Later,
				begun: true,
				arrived: self.popped,
			};
			if self.decode(&[], held)?.is_err() {
				break;
			}
			concealed += 1;
		}
		if concealed == 0 {
			return Ok(None);
		}
		let end = advance(start, concealed * samples, rate)?;
		self.next_start = Some(end);
		Ok(Some(end))
	}

	/// Place one packet's decoded output, `trimmed` frames of codec delay already
	/// cut off its front, and queue the frames it makes.
	fn place(&mut self, decoded: super::Decoded, trimmed: usize, packet: &Held) -> Result<(), Error> {
		let timestamp = packet.timestamp;
		let rate = self.decoder.sample_rate();
		let epoch = *self.epoch.get_or_insert(timestamp);
		// A concealed packet carries no group and primes nothing.
		let concealed = packet.group.is_none();
		// Anchored only once a packet decodes: a refused one primed nothing. The track's
		// first packet has no history to warm up from: the codec's pre-skip, trimmed by
		// the decoder, is all the priming its encoder declared.
		if std::mem::take(&mut self.warmup_pending) && !matches!(packet.origin, Origin::Start) {
			let warmup = self.warmup.saturating_sub(self.primed);
			if !warmup.is_zero() {
				let warmup =
					moq_net::Timestamp::try_from(warmup)?.convert(timestamp.scale().ok_or(moq_net::TimeOverflow)?)?;
				self.warmup_until = Some(Warmup {
					until: timestamp.checked_add(warmup)?,
					first: match packet.origin {
						Origin::First(group) => Some(group),
						Origin::Start | Origin::Later => None,
					},
				});
			}
		}
		self.delay_trimmed += trimmed;
		let activity = decoded.activity;
		let mut decoded = decoded.samples;
		if packet.fade {
			// Before resampling, while the end of the concealed packet is still known.
			let channels = self.decoder.layout().channels() as usize;
			let fade = (rate as usize / 500).min(decoded.len() / channels);
			for (i, frame) in decoded.rchunks_exact_mut(channels).take(fade).enumerate() {
				let gain = i as f32 / fade as f32;
				for sample in frame {
					*sample *= gain * gain * (3.0 - 2.0 * gain);
				}
			}
		}
		// The packet's duration as the codec states it, never read off the
		// timestamps: those carry every tune-in and hole along with the spacing.
		let covered = decoded.len() / self.decoder.layout().channels() as usize + trimmed;
		// Concealment is the same length as the packet before it, and primes nothing.
		if covered > 0 && !concealed {
			self.frame = Duration::from_secs_f64(covered as f64 / rate as f64);
			self.target.set_frame(self.frame);
			self.primed = self.primed.saturating_add(self.frame).min(self.warmup);
		}
		if let Some(end) = self.end {
			let terminal_start = *self
				.terminal_start
				.get_or_insert(later(rewind(timestamp, self.delay_trimmed, rate)?, epoch));
			let total = frames_between(terminal_start, end, rate)?;
			let remaining = total.saturating_sub(self.frames_decoded);
			decoded.truncate(remaining.saturating_mul(self.decoder.layout().channels() as usize));
		}

		let frames = decoded.len() / self.decoder.layout().channels() as usize;
		let decoded_at = if let Some(terminal_start) = self.terminal_start {
			advance(terminal_start, self.frames_decoded, rate)?
		} else {
			// The codec delay is padding before the epoch, not a hole after the
			// first short frame. Keep later output contiguous by moving it back over
			// everything trimmed since this decoder epoch began.
			later(rewind(timestamp, self.delay_trimmed, rate)?, epoch)
		};
		if self.end.is_some() {
			self.frames_decoded += frames;
		}
		// Packet continuity stays on the encoded timeline. `decoded_at` may be
		// earlier because codec pre-skip is padding before the decoded epoch.
		self.next_start = Some(advance(timestamp, frames + trimmed, rate)?);
		if decoded.is_empty() {
			return Ok(());
		}

		if self.resampler.is_none() && rate != self.resolved_sample_rate {
			// A decoded frame pays for the channel count. Bound the input
			// window in frames, and its duration at low rates, so neither
			// side's allocation grows with a catalog's rate declaration.
			let chunk_frames = (rate as usize / 50).clamp(1, 960);
			self.resampler = Some(Resampler::new(
				rate,
				self.resolved_sample_rate,
				self.decoder.layout().channels(),
				chunk_frames,
			)?);
		}

		let (pcm, timestamp) = match self.resampler.as_mut() {
			// The resampler works in fixed chunks, so it holds back whatever didn't
			// fill one. What comes out next starts with those held-back samples, which
			// arrived before this packet did, so it is stamped where they arrived.
			// Reading that off this packet instead would place the audio late by up to
			// a chunk, sawtoothing A/V sync, and drag it the whole way whenever the
			// source jumps forward without declaring a hole.
			Some(r) => {
				let held = if r.pending_frames() == 0 {
					decoded_at
				} else {
					r.held_at().unwrap_or(decoded_at)
				};
				let timestamp = r.output_at(held)?;
				let pcm = r.process(&decoded, decoded_at)?;
				(pcm, timestamp)
			}
			None => (decoded, decoded_at),
		};

		let decoded_end = advance(decoded_at, frames, rate)?;

		// The resampler hands back samples it was holding from earlier packets,
		// so what comes out starts before the packet that filled its chunk. Track
		// where each packet's activity ends so the output can be labelled by
		// where it actually begins, not by the packet just submitted.
		let resampled = self.resampler.is_some();
		if resampled {
			self.spans.push_back(ActivitySpan {
				end: decoded_end,
				activity,
				arrived: packet.arrived,
			});
		}

		// A packet shorter than the resampler's chunk, or wholly warmup, leaves nothing
		// to hand over yet. Read on rather than returning a frame with no samples, which
		// a caller would otherwise see as audio arriving.
		let (pcm, timestamp) = self.trim_warmup(pcm, timestamp)?;
		// Looked up where the trimmed frame begins, which trimming can move into a later
		// packet, and before the empty check so a wholly trimmed chunk still drops the
		// spans it passed.
		let (activity, arrived) = if resampled {
			self.source_at(timestamp)
		} else {
			(activity, packet.arrived)
		};
		if pcm.is_empty() {
			return Ok(());
		}
		// Queued rather than returned, so a tail drained at a gap earlier in this
		// same iteration still comes out first. The next turn of the loop pops it.
		let frame = self.frame(pcm, timestamp, activity)?;
		self.ready.push_back((Read::Frame(frame), arrived));
		Ok(())
	}

	/// The next packet or boundary the gate admits, reading and observing every packet
	/// that arrives meanwhile, or `None` once the track ends. [`Next::Drain`] before a
	/// track failure's error, and [`Next::Flush`] when nothing has arrived to follow
	/// output the decoder holds ahead of a break.
	async fn next(&mut self) -> Result<Option<Next>, Error> {
		// Standalone decoders time the ordered reader itself.
		if matches!(self.timing, Timing::Pending(_)) {
			self.timing = Timing::Ordered;
		}
		loop {
			// The subscription states the playout delay as its min, where a join starts; the
			// container gives a missing group up by the max delay alone. Checked before every poll,
			// since each arrival and each decoded frame can move it; the estimate moves in whole
			// buckets, so each move is one update.
			if self.stated != self.delay() {
				self.stated = self.delay();
				self.track.set_delay(self.current_delay());
			}
			// Read before judging the head, so any update after that wakes the wait.
			let seen = self.gate.as_ref().map_or(0, |gate| gate.read().version);
			let deadline = match self.pending.front() {
				Some((Encoded::Frame { frame, .. }, arrived)) => {
					match self.admit(Duration::try_from(frame.timestamp)?, *arrived) {
						None => return Ok(self.pop().map(Next::Read)),
						due => due,
					}
				}
				Some(_) => return Ok(self.pop().map(Next::Read)),
				None => match self.ended.as_mut() {
					// Audio the decoder or resampler holds came from packets that arrived before
					// the failure, so it goes out ahead of the error. Draining takes the
					// resampler, so this happens once.
					Some(Some(_)) if !self.steps.is_empty() || self.resampler.is_some() => {
						return Ok(Some(Next::Drain));
					}
					Some(failed) => return failed.take().map_or(Ok(None), Err),
					None => None,
				},
			};

			// A pipelining decoder holds the last packet before a declared end or a loss
			// until the next packet, which a paused publisher may not send for minutes,
			// or the gate may hold. Rather than wait, the held output and the break go out
			// once nothing more is ready or the gate holds a packet from past the break.
			// An idle wait inside an audio terminal's run flushes too: the reader can't
			// tell whether more of the group is coming.
			let flush = self.ended.is_none()
				&& match (self.held_break(), self.pending.front()) {
					(None, _) => false,
					(Some(Some(end)), Some((Encoded::Frame { group, .. }, _))) => *group != end,
					(Some(_), _) => true,
				};
			let gate = self.gate.as_ref().filter(|gate| !gate.is_closed());
			let mut sleep = std::pin::pin!(deadline.map(kio::clock::sleep_until));

			let track = &mut self.track;
			let ended = self.ended.is_some();
			// With an anchored lookahead the deadline alone releases the packet.
			// Leave the rest encoded in the bounded subscription until then.
			let paced = deadline.is_some() && gate.is_some_and(|gate| !gate.read().lookahead.is_zero());
			let read = kio::wait(|waiter| {
				if let Some(observer) = self.timing.observer() {
					observer.poll(waiter, &mut self.target, self.max_delay.saturating_add(self.warmup));
					if self.target.delay() != self.stated {
						return Poll::Ready(None);
					}
				}
				if !ended
					&& !paced && let Poll::Ready(read) = track.poll_read(waiter)
				{
					return Poll::Ready(Some(read));
				}
				if flush {
					return Poll::Ready(None);
				}
				if let Some(gate) = gate
					&& gate
						.poll(waiter, |state| match state.version != seen {
							true => Poll::Ready(()),
							false => Poll::Pending,
						})
						.is_ready()
				{
					return Poll::Ready(None);
				}
				if let Some(sleep) = sleep.as_mut().as_pin_mut()
					&& waiter.poll_future(sleep).is_ready()
				{
					return Poll::Ready(None);
				}
				Poll::Pending
			})
			.await;

			match read {
				// A scale-less track carries group keys, not times, so there is nothing to place.
				Some(Ok(Some(Encoded::Frame { frame, .. }))) if frame.timestamp.scale().is_none() => {
					self.ended = Some(Some(
						moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch).into(),
					));
				}
				Some(Ok(Some(read))) => {
					let landed = if matches!(self.timing, Timing::Playout { .. }) {
						self.track.arrival().unwrap_or_else(kio::clock::Instant::now)
					} else {
						// The wire resolves CMAF sample durations and legacy packet clocks
						// (including Opus TOC) before the decode gate can delay their PCM.
						if let Encoded::Frame { frame, .. } = &read
							&& let Some(duration) = frame.duration
							&& let Ok(duration) = Duration::try_from(duration)
							&& !duration.is_zero()
						{
							self.target.set_frame(duration);
						}
						self.target.read(&self.track, &read)
					};
					match &read {
						Encoded::Frame { frame, .. } => {
							// Counted as read, not as the gate admits it, so a packet held encoded is
							// in the stats and its arrival is not delayed by the hold.
							self.stats.frames += 1;
							self.stats.bytes += frame.payload.len() as u64;
							self.stats.arrival = Some(hang::echo::Arrival::new(frame.timestamp, kio::clock::wall()));
						}
						_ => self.breaks += 1,
					}
					self.pending.push_back((read, landed));
				}
				Some(Ok(None)) => self.ended = Some(None),
				Some(Err(err)) => self.ended = Some(Some(err.into())),
				None if flush => return Ok(Some(Next::Flush)),
				None => {}
			}
			if self.ended.is_some() {
				self.control = None;
				self.timing = Timing::Ordered;
			}
		}
	}

	/// Take the oldest pending packet or boundary.
	fn pop(&mut self) -> Option<Encoded> {
		let (read, arrived) = self.pending.pop_front()?;
		match read {
			Encoded::Frame { .. } => self.popped = Some(arrived),
			_ => self.breaks -= 1,
		}
		Some(read)
	}

	/// When the pending packet at `timestamp`, which arrived at `arrived`, may decode, or
	/// `None` if it may now.
	fn admit(&self, timestamp: Duration, arrived: kio::clock::Instant) -> Option<kio::clock::Instant> {
		let gate = self.gate.as_ref().filter(|gate| !gate.is_closed())?;
		let state = gate.read();
		if !state.lookahead.is_zero() {
			let (playhead, at) = state
				.playhead
				.filter(|(head, _)| self.boundary.is_none_or(|end| *head > end))?;
			// Let a jump beyond the window reach the clock immediately to re-anchor.
			let due = at
				.checked_add(timestamp.checked_sub(playhead)?)?
				.checked_sub(state.floor)?;
			return (due > kio::clock::Instant::now() && due.saturating_duration_since(arrived) <= state.lookahead)
				.then_some(due);
		}
		if state.hold.is_zero() || self.ended.is_some() {
			return None;
		}
		// Media queued behind the packet covers the hold, or nothing more continues it.
		let covered = self.breaks > 0
			|| matches!(self.pending.back(), Some((Encoded::Frame { frame, .. }, _))
				if Duration::try_from(frame.timestamp).is_ok_and(|end| end >= timestamp + state.hold));
		if covered {
			return None;
		}

		// A packet waits at most the hold, which bounds what the gate keeps by arrival time,
		// whatever the timestamps say.
		let mut due = arrived.checked_add(state.hold);
		let boundary = self.boundary;
		if let Some((playhead, at)) = state
			.playhead
			.filter(|(playhead, _)| boundary.is_none_or(|boundary| *playhead > boundary))
		{
			// Due once the playhead is within the floor of where this packet's output ends.
			let end = timestamp + self.frame;
			let reach = playhead + state.floor;
			let played = match end.checked_sub(reach) {
				Some(ahead) => at.checked_add(ahead),
				// Before the clock's origin is long past, so it decodes now.
				None => Some(at.checked_sub(reach - end)?),
			};
			due = due.into_iter().chain(played).min();
		}
		// Past the clock's range never comes, so decode now rather than hold it forever.
		due.filter(|due| *due > kio::clock::Instant::now())
	}

	/// Start a new timeline after a gap or past a declared end. The decoder is not reset:
	/// the next group already starts on a keyframe, and the history it keeps primes the
	/// packets after the break, so a gap trims no more warmup than the decoder still lacks,
	/// and no pre-skip, which only a fresh encoder starts with.
	///
	/// Samples the resampler still holds arrived before the break, so they are drained
	/// as their own frame first rather than filtered together with what follows it.
	fn restart(&mut self) -> Result<(), Error> {
		if let Some((frame, arrived)) = self.drain()? {
			self.ready.push_back((Read::Frame(frame), arrived));
		}
		self.next_start = None;
		self.spans.clear();
		self.trailing = (Activity::Active, None);
		self.frames_decoded = 0;
		self.end = None;
		self.terminal_start = None;
		self.epoch = None;
		self.delay_trimmed = 0;
		self.warmup_until = None;
		Ok(())
	}

	/// Expect a fresh encoder's packets: its pre-skip is trimmed again, and the stopped
	/// encoder's history primes none of its warmup. Its first packet needs no warmup either, so
	/// one a join or a gap left pending is dropped.
	fn fresh_encoder(&mut self) {
		self.decoder.reapply_delay();
		self.primed = Duration::ZERO;
		self.warmup_pending = false;
	}

	/// Reset resampling state at a hole, returning whatever the resampler was still
	/// holding from before it.
	///
	/// Those samples arrived before the hole and belong before it, so they come
	/// out as their own frame rather than being filtered together with the audio
	/// on the far side. The resampler starts over from there, which is what makes
	/// the next packet's output stamp from the packet itself: nothing is buffered
	/// to reach back over. The codec keeps its history, which primes the packets
	/// after the hole as a pre-roll would.
	fn gap(&mut self) -> Result<Option<(Frame, Option<kio::clock::Instant>)>, Error> {
		let frame = self.drain()?;

		self.next_start = None;
		self.spans.clear();
		self.trailing = (Activity::Active, None);
		self.epoch = None;
		self.delay_trimmed = 0;
		self.warmup_pending = !self.warmup.is_zero();
		self.warmup_until = None;
		Ok(frame)
	}

	/// Drain what the resampler holds while keeping it for what follows.
	fn drain(&mut self) -> Result<Option<(Frame, Option<kio::clock::Instant>)>, Error> {
		let Some(resampler) = self.resampler.as_mut() else {
			return Ok(None);
		};
		let timestamp = resampler.held_at().map(|held| resampler.output_at(held)).transpose()?;
		let pcm = resampler.drain()?;
		self.tail(pcm, timestamp)
	}

	/// The tail the resampler is still holding when the track ends, once.
	///
	/// Without it the last partial chunk is dropped, which is up to a chunk of
	/// audio missing from the end of every resampled track. Flushing consumes the
	/// resampler, which is what makes calling this on every later poll return
	/// `None` rather than more tails.
	fn flush(&mut self) -> Result<Option<(Frame, Option<kio::clock::Instant>)>, Error> {
		let Some(resampler) = self.resampler.take() else {
			return Ok(None);
		};

		let timestamp = resampler.held_at().map(|held| resampler.output_at(held)).transpose()?;
		self.tail(resampler.flush()?, timestamp)
	}

	/// Stamp and pack a tail the resampler handed back, if it handed back one, with
	/// when the packet it begins in arrived.
	///
	/// `timestamp` includes the filter's retained fractional phase. `None` means
	/// the resampler never ran, so there is nothing to place.
	fn tail(
		&mut self,
		pcm: Vec<f32>,
		timestamp: Option<moq_net::Timestamp>,
	) -> Result<Option<(Frame, Option<kio::clock::Instant>)>, Error> {
		let Some(timestamp) = timestamp else {
			return Ok(None);
		};
		let (pcm, timestamp) = self.trim_warmup(pcm, timestamp)?;
		// Looked up where the trimmed tail begins, which trimming can move into a later packet.
		let (activity, arrived) = self.source_at(timestamp);
		if pcm.is_empty() {
			return Ok(None);
		}
		Ok(Some((self.frame(pcm, timestamp, activity)?, arrived)))
	}

	/// The codec activity covering `timestamp`, and when the packet it came from
	/// arrived, dropping the spans it has passed.
	fn source_at(&mut self, timestamp: moq_net::Timestamp) -> (Activity, Option<kio::clock::Instant>) {
		while let Some(span) = self.spans.front().filter(|span| span.end <= timestamp) {
			self.trailing = (span.activity, span.arrived);
			self.spans.pop_front();
		}

		self.spans
			.front()
			.map_or(self.trailing, |span| (span.activity, span.arrived))
	}

	/// The oldest frame or break not yet handed back, publishing a frame's arrival.
	fn pop_ready(&mut self) -> Option<Read> {
		let (read, arrived) = self.ready.pop_front()?;
		if arrived.is_some() {
			self.arrived = arrived;
		}
		Some(read)
	}

	/// Drop the warmup from the front of output starting at `timestamp`, returning what
	/// remains and where it now starts.
	///
	/// Warmup must prime the resampler too, so only what reaches presentation is trimmed. A skip
	/// proving the first packet the track's first drops the warmup until then, but never after: what
	/// was already trimmed would leave a hole.
	fn trim_warmup(
		&mut self,
		mut pcm: Vec<f32>,
		mut timestamp: moq_net::Timestamp,
	) -> Result<(Vec<f32>, moq_net::Timestamp), Error> {
		if let Some(Warmup { first: Some(group), .. }) = self.warmup_until
			&& self.track.is_skipped(0..group)
		{
			self.warmup_until = None;
		}
		if let Some(warmup) = &mut self.warmup_until
			&& timestamp < warmup.until
			&& !pcm.is_empty()
		{
			warmup.first = None;
			let until = warmup.until;
			let channels = self.decoder.layout().channels() as usize;
			let frames = pcm.len() / channels;
			let duration = Duration::try_from(until.checked_sub(timestamp)?)?;
			let trim = (duration.as_nanos() * u128::from(self.resolved_sample_rate)).div_ceil(1_000_000_000);
			let trim = usize::try_from(trim).unwrap_or(usize::MAX).min(frames);
			pcm.drain(..trim * channels);
			timestamp = advance(timestamp, trim, self.resolved_sample_rate)?;
		}
		Ok((pcm, timestamp))
	}

	/// Remix and pack trimmed PCM into an output frame.
	fn frame(&self, pcm: Vec<f32>, timestamp: moq_net::Timestamp, activity: Activity) -> Result<Frame, Error> {
		let pcm = match &self.remix {
			Some(remix) => remix.process(&pcm),
			None => pcm,
		};

		let bytes = self
			.options
			.output
			.format
			.from_interleaved_f32(&pcm, self.resolved_layout.channels())?;
		Ok(Frame {
			timestamp,
			data: Bytes::from(bytes),
			activity,
		})
	}
}

/// Whether `timestamp` fails to continue `expected`, leaving a hole (or an
/// overlap) rather than the next packet in line.
///
/// Exact contiguity cannot be the test. RTMP stamps in whole milliseconds while a
/// 1024-sample AAC frame at 44.1 kHz runs 23.22 ms, so on the most common ingest
/// path every packet lands beside where its predecessor ended.
///
/// The slack is the quantization the stamps carry, and nothing else. A frame
/// duration would be far too much: a single lost packet lands exactly one frame
/// off, and Opus packets run anywhere from 2.5 ms to 60 ms with no duration
/// declared in the catalog, so a half-frame rule read off a 20 ms neighbour would
/// splice straight across a lost 2.5 ms one.
///
/// So a packet is discontinuous when it misses `expected` by more than one unit of
/// the coarsest timescale on the path, plus one unit of the stamp's own scale for
/// the rounding in the arithmetic that produced `expected`. The coarsest timescale
/// is the stamp's own scale floored at [`Timescale::MILLI`](moq_net::Timescale::MILLI):
/// the legacy hang container re-stamps every frame in microseconds whatever the
/// source used, and a wire that cannot carry a timescale at all (moq-lite before
/// 05, IETF moq-transport) falls back to milliseconds, so a millisecond is the
/// finest quantization a packet can be assumed to have kept. That floor stays under
/// the shortest packet anything here can send, 2.5 ms of Opus, so it never
/// swallows a lost one.
fn discontinuous(expected: moq_net::Timestamp, timestamp: moq_net::Timestamp) -> Result<bool, Error> {
	let unscaled = moq_net::TimeOverflow;
	let scale = expected
		.scale()
		.ok_or(unscaled)?
		.max(timestamp.scale().ok_or(unscaled)?);
	let quantum = scale.min(moq_net::Timescale::MILLI);
	let tolerance = (scale.as_u64() as u128).div_ceil(quantum.as_u64() as u128) + 1;
	Ok(expected.as_scale(scale)?.abs_diff(timestamp.as_scale(scale)?) > tolerance)
}

/// Where a gap from `timestamp` lasting `duration` resumes, in the timestamp's scale.
///
/// The span came from whole ticks of that scale, truncated to nanoseconds, so rounding it up
/// recovers them exactly for any scale no finer than a nanosecond.
fn resume(timestamp: moq_net::Timestamp, duration: Duration) -> Result<moq_net::Timestamp, Error> {
	let scale = timestamp.scale().ok_or(moq_net::TimeOverflow)?;
	let ticks = (duration.as_nanos() * scale.as_u64() as u128).div_ceil(1_000_000_000);
	let ticks = u64::try_from(ticks).map_err(|_| moq_net::TimeOverflow)?;
	Ok(timestamp.checked_add(moq_net::Timestamp::new(ticks, scale)?)?)
}

/// The later of two timestamps on one timeline, `a` when they don't compare.
fn later(a: moq_net::Timestamp, b: moq_net::Timestamp) -> moq_net::Timestamp {
	if b > a { b } else { a }
}

/// The earlier of two timestamps on one timeline, `a` when they don't compare.
fn earlier(a: moq_net::Timestamp, b: moq_net::Timestamp) -> moq_net::Timestamp {
	if b < a { b } else { a }
}

/// `timestamp` moved forward by `frames` at `sample_rate`, in its own timescale.
fn advance(timestamp: moq_net::Timestamp, frames: usize, sample_rate: u32) -> Result<moq_net::Timestamp, Error> {
	if frames == 0 {
		return Ok(timestamp);
	}

	let offset = moq_net::Timestamp::from_scale(frames as u64, sample_rate as u64)?
		.convert(timestamp.scale().ok_or(moq_net::TimeOverflow)?)?;
	Ok(timestamp.checked_add(offset)?)
}

/// Codec-rate frames in the interval, rounding a microsecond marker to the nearest frame.
fn frames_between(start: moq_net::Timestamp, end: moq_net::Timestamp, sample_rate: u32) -> Result<usize, Error> {
	let duration = end.checked_sub(start)?;
	let frames =
		(std::time::Duration::try_from(duration)?.as_nanos() * sample_rate as u128 + 500_000_000) / 1_000_000_000;
	usize::try_from(frames).map_err(|_| Error::Unsupported("audio duration does not fit in memory".into()))
}

/// `timestamp` moved back by `frames` at `sample_rate`, in its own timescale.
///
/// Saturates at zero rather than failing: a publisher whose first timestamps
/// don't advance is odd, but it isn't a reason to end the track.
fn rewind(timestamp: moq_net::Timestamp, frames: usize, sample_rate: u32) -> Result<moq_net::Timestamp, Error> {
	if frames == 0 {
		return Ok(timestamp);
	}

	let scale = timestamp.scale().ok_or(moq_net::TimeOverflow)?;
	let offset = moq_net::Timestamp::from_scale(frames as u64, sample_rate as u64)?.convert(scale)?;
	Ok(timestamp
		.checked_sub(offset)
		.unwrap_or(moq_net::Timestamp::new(0, scale)?))
}

#[cfg(test)]
pub(crate) mod tests {
	async fn next_frame(consumer: &mut Consumer) -> Result<Option<Frame>, Error> {
		loop {
			match consumer.read().await? {
				Some(Read::Frame(frame)) => return Ok(Some(frame)),
				Some(Read::Gap { .. } | Read::End { .. }) => {}
				None => return Ok(None),
			}
		}
	}

	use moq_net::Timestamp;

	use super::*;
	use crate::encode::{Config as EncodeConfig, Encoder, Input, Options as EncodeOptions, Producer};
	use crate::{Format, Layout};

	/// A gap's span, truncated to nanoseconds, resumes on the exact tick it was measured to, for
	/// every scale from seconds to nanoseconds and spans that leave a fraction of a nanosecond.
	#[test]
	fn a_gap_resumes_on_its_exact_tick() {
		for scale in [1, 1_000, 44_100, 48_000, 90_000, 1_000_000_000] {
			let scale = moq_net::Timescale::new(scale).unwrap();
			let start = Timestamp::new(12_345, scale).unwrap();
			for ticks in [0, 1, 2, 3, 1_023, 1_024, 48_000, 90_001, 1 << 40] {
				let span = Duration::try_from(Timestamp::new(ticks, scale).unwrap()).unwrap();
				let expected = start.checked_add(Timestamp::new(ticks, scale).unwrap()).unwrap();
				assert_eq!(resume(start, span).unwrap(), expected, "{ticks} ticks at {scale:?}");
			}
		}
	}

	/// The staleness budget of `subscription`'s one live join.
	fn live_max(subscription: &moq_net::track::Subscription) -> Option<Duration> {
		match subscription.ranges.as_slice() {
			[
				moq_net::track::Range {
					start: moq_net::track::Start::Live { max, .. },
					..
				},
			] => *max,
			ranges => panic!("expected one live join, got {ranges:?}"),
		}
	}

	/// The first request already states the min and max delay, each plus the warmup: a latest
	/// start waits for the live edge with its subscription open, before the container could
	/// update it.
	#[kio::test]
	async fn the_first_subscription_states_the_min_delay() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(100));
		let delay = Delay {
			min: Some(Duration::from_millis(300)),
			max: Some(Duration::from_millis(500)),
		};
		let consume = broadcast.consume();
		let mut open = Box::pin(Consumer::new(
			&consume,
			&catalog,
			"audio",
			Options {
				start: Start::Latest,
				delay,
				..Default::default()
			},
		));
		// The open waits for the live edge with its subscription open, so the first aggregate
		// the publisher sees is the request itself.
		let first = tokio::select! {
			opened = &mut open => panic!("the open finished with no live edge (ok: {})", opened.is_ok()),
			first = track.subscription_changed() => first.unwrap(),
		};
		assert_eq!(
			first.map(|sub| sub.ranges),
			Some(vec![
				moq_net::track::Range::from(moq_net::track::Start::Live {
					min: Some(Duration::from_millis(400)),
					max: Some(Duration::from_millis(600)),
				})
				.with_priority(hang::catalog::PRIORITY.audio)
			])
		);
	}

	/// The priority reaches the publisher's aggregate subscription at hang's audio default, and a
	/// change moves that subscription in place, keeping the moved delay with it.
	#[tokio::test(start_paused = true)]
	async fn priority_reaches_the_subscription_and_moves_in_place() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", Options::new())
			.await
			.unwrap();
		assert_eq!(
			track.subscription().map(|sub| sub.ranges[0].priority),
			Some(hang::catalog::PRIORITY.audio)
		);

		consumer.set_priority(-20);
		assert_eq!(consumer.options().priority, -20);
		assert_eq!(track.subscription().map(|sub| sub.ranges[0].priority), Some(-20));

		// A later delay change rewrites the subscription without undoing the priority.
		consumer.set_max_delay(Duration::from_secs(2));
		let subscription = track.subscription().unwrap();
		assert_eq!(subscription.ranges[0].priority, -20);
		assert_eq!(live_max(&subscription), Some(Duration::from_secs(2)));
	}

	/// A moved max delay reaches the subscription, plus the warmup, clamped to the max age.
	#[tokio::test(start_paused = true)]
	async fn a_moved_max_delay_reaches_the_subscription() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(
				"audio",
				hang::container::track_info(hang::catalog::PRIORITY.audio).with_max_age(Duration::from_secs(5)),
			)
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(100));
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_millis(500)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		assert_eq!(consumer.max_delay(), Duration::from_millis(500));

		consumer.set_max_delay(Duration::from_secs(2));
		assert_eq!(consumer.max_delay(), Duration::from_secs(2));
		assert_eq!(
			live_max(&track.subscription().unwrap()),
			Some(Duration::from_millis(2_100))
		);

		consumer.set_max_delay(Duration::from_secs(9));
		assert_eq!(consumer.max_delay(), Duration::from_secs(5));
	}

	/// A history subscription reads every group in order, so a moved max delay leaves it, and the
	/// budget it reports, as they were.
	#[tokio::test(start_paused = true)]
	async fn a_history_subscription_ignores_a_moved_max_delay() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				start: Start::Oldest,
				delay: Delay {
					max: None,
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let before = track.subscription().unwrap();
		let budget = consumer.max_delay();
		consumer.set_max_delay(Duration::ZERO);
		assert_eq!(consumer.options().delay.max, None);
		assert_eq!(consumer.max_delay(), budget);
		assert_eq!(track.subscription().unwrap(), before);
	}

	#[tokio::test(start_paused = true)]
	async fn conversion_waits_for_decoded_samples() {
		for (rate, channels) in [(44_100, 1), (4_000_000_000, 8), (48_000, u32::MAX)] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let _track = broadcast
				.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, channels);
			let consumer = Consumer::new(
				&broadcast.consume(),
				&catalog,
				"audio",
				Options {
					output: Output {
						sample_rate: Some(96_000),
						..Default::default()
					},
					..Default::default()
				},
			)
			.await
			.unwrap();
			assert!(consumer.resampler.is_none(), "catalog allocated the resampler");
		}
	}

	/// Every packet read counts with its payload, and lands as decoded or refused, with the newest
	/// one's media time as the arrival. A refused packet is dropped, and reading goes on.
	#[tokio::test(start_paused = true)]
	async fn stats_count_read_decoded_and_refused_packets() {
		use std::future::Future;
		use std::task::Context;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 8);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", Options::default())
			.await
			.unwrap();
		assert_eq!(consumer.stats(), Stats::default());
		let mut write = |timestamp: Timestamp, bytes: usize| {
			producer
				.write(moq_mux::container::Frame::new(timestamp, vec![0; bytes]).with_keyframe(true))
				.unwrap();
		};
		// Not a whole sample frame, so the decoder refuses it, and the read waits for the next.
		write(Timestamp::ZERO, 4);
		let read = std::pin::pin!(consumer.read()).poll(&mut Context::from_waker(std::task::Waker::noop()));
		assert!(read.is_pending(), "{read:?}");
		write(Timestamp::from_millis(20).unwrap(), 960 * 8 * 4);
		let Ok(Some(Read::Frame(frame))) = consumer.read().await else {
			panic!("the refused packet ended the read");
		};
		assert_eq!(frame.timestamp.as_millis().unwrap(), 20);

		let stats = consumer.stats();
		assert_eq!((stats.frames, stats.bytes), (2, 4 + 960 * 8 * 4));
		assert_eq!((stats.decoded, stats.errors), (1, 1));
		let arrival = stats.arrival.expect("an arrival").timestamp;
		assert_eq!(arrival.as_millis().unwrap(), 20);
	}

	#[tokio::test(start_paused = true)]
	async fn conversion_allocation_is_bounded_after_data_arrives() {
		use std::future::Future;
		use std::task::{Context, Poll};

		let mut baseline = None;
		for rate in [96_000, 4_000_000_000] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 8);
			let mut producer = moq_mux::container::Producer::new(
				track,
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
			);
			let mut consumer = Consumer::new(
				&broadcast.consume(),
				&catalog,
				"audio",
				Options {
					output: Output {
						sample_rate: Some(48_000),
						..Default::default()
					},
					..Default::default()
				},
			)
			.await
			.unwrap();
			producer
				.write(moq_mux::container::Frame::new(Timestamp::ZERO, vec![0; 4]).with_keyframe(true))
				.unwrap();
			// The refused packet is dropped, and the read waits for the next.
			let read = std::pin::pin!(consumer.read()).poll(&mut Context::from_waker(std::task::Waker::noop()));
			assert!(read.is_pending(), "{read:?}");
			assert!(consumer.resampler.is_none(), "a refused packet allocated the resampler");
			producer
				.write(moq_mux::container::Frame::new(Timestamp::ZERO, vec![0; 960 * 8 * 4]).with_keyframe(true))
				.unwrap();
			let (read, stats) = crate::allocation::measure(|| {
				let mut read = std::pin::pin!(consumer.read());
				read.as_mut().poll(&mut Context::from_waker(std::task::Waker::noop()))
			});
			assert!(!matches!(read, Poll::Ready(Err(_))), "{read:?}");
			assert!(consumer.resampler.is_some());
			let baseline = *baseline.get_or_insert(stats.bytes);
			assert!(
				stats.bytes <= baseline,
				"{rate} Hz allocated {} bytes, baseline {baseline}",
				stats.bytes
			);
		}
	}

	/// How the timeline breaks between `warmup_output`'s two runs of packets.
	#[derive(Clone, Copy, Debug)]
	enum Break {
		/// A declared end, so a fresh encoder follows.
		Declared,
		/// A lost group: a seek opens the next without declaring the starts before it skipped.
		Lost,
		/// A timestamp jump across contiguous groups.
		Undeclared,
		/// A declared end, then a seek past the starts after it, as a wire before lite-07 delivers
		/// the run a publisher skipped across a pause.
		DeclaredGap,
	}

	/// Decodes `first` packets, then six more a second later, past a `cut` in the timeline. The
	/// first run starts a second in, joined mid-stream.
	async fn warmup_output(cut: Break, first: u64) -> (Vec<u128>, usize) {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
		// Joined during a pause: the reader's first group is the end marker of what came before.
		if first == 0 {
			create_after_loss(&track, Timestamp::from_micros(1_000_000).unwrap(), Bytes::new());
		}
		for epoch in 1..3 {
			// Created rather than appended, so nothing declares the starts below it skipped: the
			// run's first packet is joined mid-stream, and one after a cut follows lost groups.
			let mut created = epoch == 1 && first > 0;
			if epoch != 1 {
				match cut {
					Break::Declared => producer.discontinuity().unwrap(),
					Break::Lost => created = true,
					Break::Undeclared => {}
					Break::DeclaredGap => {
						producer.discontinuity().unwrap();
						created = true;
					}
				}
			}
			for packet in 0..if epoch == 1 { first } else { 6 } {
				let timestamp = Timestamp::from_micros(epoch * 1_000_000 + packet * 20_000).unwrap();
				if std::mem::take(&mut created) {
					create_after_loss(&track, timestamp, payload.clone());
					continue;
				}
				producer
					.write(moq_mux::container::Frame::new(timestamp, payload.clone()).with_keyframe(true))
					.unwrap();
				producer.cut(None).unwrap();
			}
		}
		let _finished = producer.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let mut stamps = Vec::new();
		let mut frames = 0;
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			stamps.push(frame.timestamp.as_micros().unwrap());
			frames += frame.data.len() / size_of::<f32>();
		}
		(stamps, frames)
	}

	/// Publish one Legacy audio packet as its own group, naming the starts since the track's
	/// newest group lost: a reader joins it mid-stream, or reads what lies between as lost. An
	/// empty `payload` is an end marker.
	fn create_packet(track: &moq_net::track::Producer, timestamp: Timestamp, payload: Bytes) {
		let from = track.largest().map_or(0, |largest| largest.group + 1);
		let writer = track.requests();
		let group = writer.create_group(legacy(timestamp, payload)).unwrap();
		writer.drop_groups(from..group.start).unwrap();
		group.finish().unwrap();
	}

	/// [`create_packet`] for a track that appends after it: the source loses a group produced
	/// just past the newest one.
	fn create_after_loss(track: &moq_net::track::Producer, timestamp: Timestamp, payload: Bytes) {
		let from = track.largest().map_or(0, |largest| largest.group + 1);
		let writer = track.requests();
		let lost = Timestamp::from_micros(from).unwrap();
		let lost = writer
			.create_group(moq_net::frame::Frame::new(lost, Bytes::new()))
			.unwrap();
		writer.drop_groups(lost.start..lost.start + 1).unwrap();
		writer
			.create_group(legacy(timestamp, payload))
			.unwrap()
			.finish()
			.unwrap();
	}

	/// `payload` at `timestamp` in the hang `legacy` container.
	fn legacy(timestamp: Timestamp, payload: Bytes) -> moq_net::frame::Frame {
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
		moq_net::frame::Frame::new(timestamp, buf.freeze())
	}

	/// A 20 ms packet at `micros`, created through `writer`, saying no group starts between it
	/// and the packet before it when `follows`, so only a packet that never arrives is a hole,
	/// owed while `writer` lives.
	pub(crate) fn create_spaced(writer: &moq_net::track::Requests, micros: u64, follows: bool, payload: Bytes) {
		if follows {
			writer.skip_groups(micros - 19_999..micros);
		}
		let timestamp = Timestamp::from_micros(micros).unwrap();
		writer
			.create_group(legacy(timestamp, payload))
			.unwrap()
			.finish()
			.unwrap();
	}

	/// An origin, its driver spawned.
	pub(crate) fn origin() -> moq_net::origin::Producer {
		let config = moq_net::origin::Config::default();
		let (producer, driver) = moq_net::origin::Producer::new(config);
		tokio::spawn(moq_net::clock::run(driver));
		producer
	}

	/// A lite-07 session over memory carrying `from`'s broadcasts into `to`, open while held.
	pub(crate) async fn link(
		from: &moq_net::origin::Producer,
		to: &moq_net::origin::Producer,
	) -> (moq_net::Session, moq_net::Session) {
		use moq_net::transport::memory;

		let version: moq_net::Version = "moq-lite-07".parse().unwrap();
		let mut config = memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (client_transport, server_transport) = memory::pair(config);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(from.consume());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_subscriber(to.clone());
		tokio::join!(
			async {
				let (session, driver) = client
					.connect(moq_net::clock::Instant::now(), client_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server
					.accept(moq_net::clock::Instant::now(), server_transport)
					.await
					.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		)
	}

	/// A relay copy whose upstream subscription went idle keeps the groups it cached. A
	/// latest start waits for the copy to go live and joins at its live edge less the playout
	/// delay, rather than replaying that backlog.
	#[tokio::test(start_paused = true)]
	async fn latest_skips_a_warm_copys_backlog() {
		let publisher = origin();
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		broadcast.announce().unwrap();
		let mut demand = track.demand();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut write = |packet: u64| {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(packet * 20_000).unwrap(),
						vec![0; 960 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		};
		for packet in 0..4 {
			write(packet);
		}

		let relay = origin();
		let _link = link(&publisher, &relay).await;
		let consumer = relay.consume();
		let remote = consumer
			.follow("bcast", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();

		// A first reader warms the relay's copy with every group.
		{
			let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: Some(Duration::from_secs(10)),
					max: Some(Duration::from_secs(10)),
				},
			)]);
			let mut warm = remote.track("audio").unwrap().subscribe(subscription).await.unwrap();
			let mut groups = 0;
			while groups < 4 {
				warm.recv_group().await.unwrap().unwrap();
				groups += 1;
			}
		}
		// The relay cancels the unread upstream subscription; its copy keeps the groups.
		while demand.wanted_changed().await.unwrap() {}
		write(4);

		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut consumer = Consumer::new(
			&remote,
			&catalog,
			"audio",
			Options {
				start: Start::Latest,
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				// No playout delay to reach back by, so the start is the live edge's group.
				estimate: false,
				..Options::new()
			},
		)
		.await
		.unwrap();
		let frame = next_frame(&mut consumer).await.unwrap().unwrap();
		assert_eq!(frame.timestamp.as_micros().unwrap(), 80_000, "the backlog was replayed");
	}

	/// A latest join on a paused track reads its end and none of the stopped encoder's media,
	/// though the reach covers it in media time.
	#[tokio::test(start_paused = true)]
	async fn latest_on_a_paused_track_replays_nothing_before_the_end() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		for packet in 0..10u64 {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(1_000_000 + packet * 20_000).unwrap(),
						vec![0; 960 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}
		// Paused a minute ago.
		producer.discontinuity().unwrap();
		kio::clock::sleep(Duration::from_secs(60)).await;
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		let options = Options {
			start: Start::Latest,
			..Options::new()
		};
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", options)
			.await
			.unwrap();
		let read = kio::clock::timeout(Duration::from_secs(1), consumer.read()).await;
		assert!(
			matches!(read, Ok(Ok(Some(Read::End { .. })))),
			"expected the end, got {read:?}"
		);
		let read = kio::clock::timeout(Duration::from_secs(1), consumer.read()).await;
		assert!(read.is_err(), "nothing plays until media resumes, got {read:?}");
	}

	/// A cold latest join over the network starts at the group covering the live edge less the
	/// playout delay and the warmup, two groups back here, and decodes from there with the warmup
	/// trimmed. With neither, it starts at the live edge's group.
	#[tokio::test(start_paused = true)]
	async fn latest_reaches_back_by_the_min_delay_plus_the_warmup() {
		for (min, warmup, first) in [
			(Duration::from_millis(150), Duration::from_millis(80), 1_380_000),
			(Duration::ZERO, Duration::ZERO, 1_500_000),
		] {
			let publisher = origin();
			let broadcast = publisher
				.route("bcast", moq_net::origin::RouteOptions::hidden())
				.unwrap();
			let track = broadcast
				.broadcast()
				.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			broadcast.announce().unwrap();
			let mut producer = moq_mux::container::Producer::new(
				track.clone(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
			);
			// Six groups of five contiguous 20 ms packets, 100 ms each, from a second in. The live
			// edge is the newest packet at 1.58 s, so a 230 ms reach lands in the group starting at
			// 1.3 s, and the warmup trims its first 80 ms.
			for group in 0..6u64 {
				for packet in 0..5u64 {
					producer
						.write(
							moq_mux::container::Frame::new(
								Timestamp::from_micros(1_000_000 + group * 100_000 + packet * 20_000).unwrap(),
								vec![0; 960 * size_of::<f32>()],
							)
							.with_keyframe(packet == 0),
						)
						.unwrap();
				}
				producer.cut(None).unwrap();
			}

			let subscriber = origin();
			let _link = link(&publisher, &subscriber).await;
			let remote = subscriber
				.consume()
				.follow("bcast", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();

			let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
			catalog.warmup = Some(warmup);
			let mut consumer = Consumer::new(
				&remote,
				&catalog,
				"audio",
				Options {
					start: Start::Latest,
					delay: Delay {
						min: Some(min),
						max: Some(Duration::from_secs(1)),
					},
					estimate: false,
					..Options::new()
				},
			)
			.await
			.unwrap();
			let _finished = producer.finish().unwrap();

			let mut stamps = Vec::new();
			while let Some(read) = consumer.read().await.unwrap() {
				match read {
					Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
					Read::Gap { timestamp, duration } => panic!("a gap of {duration:?} after {timestamp:?}"),
					Read::End { .. } => {}
				}
			}
			let expected: Vec<u128> = (first..1_600_000).step_by(20_000).collect();
			assert_eq!(stamps, expected, "min {min:?}, warmup {warmup:?}");
		}
	}

	/// A latest join with a warmup loses no group the publisher bursts before its first
	/// frame decodes. A join that put only the warmup on the wire, widening it once the
	/// first packet was read, let the publisher skip every group of such a burst a warmup
	/// behind its newest, a gap no later update recovers.
	#[tokio::test(start_paused = true)]
	async fn latest_loses_no_group_the_publisher_bursts_before_its_first_frame() {
		let publisher = origin();
		let broadcast = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = broadcast
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		broadcast.announce().unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		// One 20 ms packet per group, a second in.
		let at = |packet: u64| Timestamp::from_micros(1_000_000 + packet * 20_000).unwrap();
		let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
		// Joined mid-stream: created rather than appended, so it isn't the track's first packet,
		// which needs no warmup.
		create_packet(&track, at(0), payload.clone());
		let mut write = |packet: u64| {
			producer
				.write(moq_mux::container::Frame::new(at(packet), payload.clone()).with_keyframe(true))
				.unwrap();
			producer.cut(None).unwrap();
		};

		let subscriber = origin();
		let _link = link(&publisher, &subscriber).await;
		let consumer = subscriber.consume();
		let remote = consumer
			.follow("bcast", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();

		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		let mut consumer = Consumer::new(
			&remote,
			&catalog,
			"audio",
			Options {
				start: Start::Latest,
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		// Written in one pass, before the publisher's session runs again.
		for packet in 1..=20 {
			write(packet);
		}
		let _finished = producer.finish().unwrap();

		let mut stamps = Vec::new();
		while let Some(read) = consumer.read().await.unwrap() {
			match read {
				Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
				Read::Gap { timestamp, duration } => panic!("a gap of {duration:?} after {timestamp:?}"),
				Read::End { .. } => {}
			}
		}
		let expected: Vec<u128> = (4..=20).map(|packet| 1_000_000 + packet * 20_000).collect();
		assert_eq!(stamps, expected, "the burst reached the decoder whole");
	}

	#[tokio::test(start_paused = true)]
	async fn the_join_trim_stops_at_the_warmup_ceiling() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_secs(3600));
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let ceiling = moq_mux::container::DELAY_MAX.as_micros() as u64;
		let payload = Bytes::from(vec![0; 960 * size_of::<f32>()]);
		// Joined mid-stream, a second in, then contiguous, so no gap re-arms the warmup.
		create_after_loss(&track, Timestamp::from_micros(1_000_000).unwrap(), payload.clone());
		for micros in (20_000..=ceiling).step_by(20_000) {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(1_000_000 + micros).unwrap(),
						payload.clone(),
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}
		let _finished = producer.finish().unwrap();
		let options = Options {
			delay: Delay {
				max: Some(moq_mux::container::DELAY_MAX),
				..Delay::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", options)
			.await
			.unwrap();
		let mut stamps = Vec::new();
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			stamps.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(
			stamps,
			[1_000_000 + ceiling as u128],
			"an hour of warmup trims only up to the ceiling"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn warmup_trims_the_join_without_trimming_groups_or_declared_returns() {
		let (stamps, frames) = warmup_output(Break::Declared, 6).await;
		assert_eq!(
			stamps,
			[
				1_080_000, 1_100_000, 2_000_000, 2_020_000, 2_040_000, 2_060_000, 2_080_000, 2_100_000
			]
		);
		assert_eq!(frames, 8 * 960);
	}

	/// A join during a pause reaches a fresh encoder's first packet, which needs no warmup, past a
	/// gap or not.
	#[tokio::test(start_paused = true)]
	async fn a_join_during_a_pause_trims_no_warmup() {
		for cut in [Break::Declared, Break::DeclaredGap] {
			let (stamps, frames) = warmup_output(cut, 0).await;
			assert_eq!(
				stamps,
				[2_000_000, 2_020_000, 2_040_000, 2_060_000, 2_080_000, 2_100_000],
				"{cut:?}"
			);
			assert_eq!(frames, 6 * 960, "{cut:?}");
		}
	}

	/// The codec's history primes it across a gap, so only the warmup it falls short of is trimmed.
	#[tokio::test(start_paused = true)]
	async fn a_gap_trims_the_warmup_the_history_leaves() {
		for cut in [Break::Lost, Break::Undeclared] {
			let (stamps, frames) = warmup_output(cut, 2).await;
			assert_eq!(stamps, [2_040_000, 2_060_000, 2_080_000, 2_100_000], "{cut:?}");
			assert_eq!(frames, 4 * 960, "{cut:?}");
			// A primed decoder trims nothing after the gap.
			let (stamps, _) = warmup_output(cut, 6).await;
			assert_eq!(
				stamps[2..],
				[2_000_000, 2_020_000, 2_040_000, 2_060_000, 2_080_000, 2_100_000],
				"{cut:?}"
			);
		}
	}

	/// A latest join skips the cached backlog its reach leaves out and primes the decoder on the
	/// live edge's own group here, as any other join does, while asking the publisher for its whole budget: the
	/// transport enforces it too, so a narrower one would drop the groups queued behind a
	/// reader slow to take its first.
	#[tokio::test(start_paused = true)]
	async fn warmup_latest_joins_at_the_live_edge_with_its_whole_budget() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		for (start, packets) in [(0, 5), (1_000_000, 6)] {
			for packet in 0..packets {
				producer
					.write(
						moq_mux::container::Frame::new(
							Timestamp::from_micros(start + packet * 20_000).unwrap(),
							vec![0; 960 * size_of::<f32>()],
						)
						.with_keyframe(packet == 0),
					)
					.unwrap();
			}
			producer.cut(None).unwrap();
		}
		let _finished = producer.finish().unwrap();

		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				start: Start::Latest,
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		assert_eq!(
			live_max(&track.subscription().unwrap()),
			Some(Duration::from_millis(10_080))
		);

		let mut stamps = Vec::new();
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			stamps.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(stamps, [1_080_000, 1_100_000]);
	}

	#[tokio::test(start_paused = true)]
	async fn warmup_primes_the_resampler_before_presenting_samples() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		// Joined mid-stream: the track's first packet needs no warmup.
		create_packet(
			&track,
			Timestamp::from_micros(1_000_000).unwrap(),
			[0, 0, 0x80, 0x3e].repeat(7680).into(),
		);
		let _finished = track.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				output: Output {
					sample_rate: Some(44_100),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let frame = next_frame(&mut consumer).await.unwrap().unwrap();
		assert!(frame.timestamp.as_micros().unwrap() >= 1_080_000);
		let first = f32::from_le_bytes(frame.data[..4].try_into().unwrap());
		assert!(
			(first - 0.25).abs() < 0.0001,
			"the resampler must be converged too: {first}"
		);
	}

	/// A resampled join's first frame reports the arrival of the packet it begins in once the
	/// warmup is trimmed, not of an earlier packet the resampler's held samples came from.
	#[tokio::test(start_paused = true)]
	async fn a_trimmed_join_reports_the_packet_its_frame_begins_in() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		// 20 ms packets landing 20 ms apart, so each has its own arrival.
		let mut arrivals = Vec::new();
		for packet in 0..8u64 {
			create_packet(
				&track,
				Timestamp::from_micros(1_000_000 + packet * 20_000).unwrap(),
				[0, 0, 0x80, 0x3e].repeat(960).into(),
			);
			arrivals.push(kio::clock::now());
			tokio::time::advance(Duration::from_millis(20)).await;
		}
		let _finished = track.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				output: Output {
					sample_rate: Some(44_100),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let frame = next_frame(&mut consumer).await.unwrap().unwrap();
		let start = frame.timestamp.as_micros().unwrap();
		assert!(start >= 1_080_000, "the warmup was trimmed: {start}");
		let packet = ((start - 1_000_000) / 20_000) as usize;
		assert_eq!(
			consumer.arrival(),
			Some(arrivals[packet]),
			"the frame starts at {start}"
		);
	}

	/// Resampled output trimmed away whole as warmup still drops the source spans it
	/// passed, so a long warmup of small packets keeps no more than a chunk's worth.
	#[tokio::test(start_paused = true)]
	async fn trimmed_warmup_drops_its_source_spans() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(500));
		// 25 packets of 10 ms, all inside the warmup.
		for packet in 0..25u64 {
			create_packet(
				&track,
				Timestamp::from_micros(1_000_000 + packet * 10_000).unwrap(),
				[0, 0, 0x80, 0x3e].repeat(480).into(),
			);
		}
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				output: Output {
					sample_rate: Some(44_100),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		// Everything read is warmup, so no frame comes.
		assert!(
			kio::clock::timeout(Duration::from_secs(5), consumer.read())
				.await
				.is_err()
		);
		assert!(consumer.spans.len() <= 2, "{} spans kept", consumer.spans.len());
	}

	/// Decodes a finished track of `packets` 20 ms Opus packets in one group, from the track's
	/// start or `joined` mid-stream a second in, keeping the encoder's declared warmup, and
	/// returns the first frame's stamp and the frames decoded.
	async fn opus_track_output(joined: bool, packets: u64) -> (Option<u128>, usize) {
		let mut encoder = Encoder::new(&EncodeConfig::new(48_000, Layout::Mono)).unwrap();
		let catalog = encoder.catalog();
		assert_eq!(catalog.warmup, Some(Duration::from_millis(80)));

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let pcm = vec![0.25f32; encoder.frame_size()];
		let base = if joined { 48_000 } else { 0 };
		let mut group: Option<moq_net::group::Producer> = None;
		for packet in 0..packets {
			let frame = hang::container::Frame {
				timestamp: Timestamp::from_scale(base + packet * encoder.frame_size() as u64, 48_000).unwrap(),
				payload: crate::single(encoder.encode_all(&pcm).unwrap()).payload,
			};
			match group.as_mut() {
				Some(group) => frame.write_to(group).unwrap(),
				None => {
					let mut buf = bytes::BytesMut::new();
					frame.encode(&mut buf).unwrap();
					// Appending skips the starts below it, the track's start; a join names them lost.
					group = Some(match joined {
						true => {
							// The history below a join is lost to this reader.
							let writer = track.requests();
							let group = writer
								.create_group(moq_net::frame::Frame::new(frame.timestamp, buf.freeze()))
								.unwrap();
							writer.drop_groups(0..group.start).unwrap();
							group
						}
						false => track
							.append_group(moq_net::frame::Frame::new(frame.timestamp, buf.freeze()))
							.unwrap(),
					});
				}
			}
		}
		group.unwrap().finish().unwrap();
		let _finished = track.finish().unwrap();

		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let (mut first, mut frames) = (None, 0);
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			first.get_or_insert(frame.timestamp.as_micros().unwrap());
			frames += frame.data.len() / size_of::<f32>();
		}
		(first, frames)
	}

	/// Decoding from the track's first packet drops only the codec's pre-skip: the encoder
	/// started there, so there is no history to warm up from. A track shorter than the
	/// warmup still decodes.
	#[tokio::test(start_paused = true)]
	async fn the_tracks_first_packet_keeps_all_but_pre_skip() {
		assert_eq!(opus_track_output(false, 2).await, (Some(0), 2 * 960 - 312));
	}

	/// A join past the track's first group still drops its warmup after the pre-skip.
	#[tokio::test(start_paused = true)]
	async fn a_mid_stream_join_drops_its_warmup() {
		assert_eq!(
			opus_track_output(true, 6).await,
			(Some(1_080_000), 6 * 960 - 312 - 3_840)
		);
	}

	/// When the publisher's skip of every group below the first arrives.
	#[derive(Clone, Copy, Debug)]
	enum Skip {
		/// Once the first packet is read, while the codec or resampler still holds its output.
		Held,
		/// Once some of the first packet's output was trimmed.
		Trimmed,
		/// Never: the join is mid-stream.
		Never,
	}

	/// Reads eight 10 ms packets of a track with a 40 ms warmup, whose first group arrives ahead of
	/// `skip`, returning the first frame's stamp and the frames decoded.
	async fn late_skip(lag: bool, sample_rate: u32, skip: Skip) -> (Option<u128>, usize) {
		super::super::backend::lag::set(Some(lag));
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(40));
		// Held throughout: appending, or dropping the last handle, declares the groups below skipped.
		let requests = track.requests();
		let write = |packet: u64| {
			let timestamp = Timestamp::from_micros(1_000_000 + packet * 10_000).unwrap();
			let mut buf = bytes::BytesMut::new();
			hang::container::Frame {
				timestamp,
				payload: vec![0u8; 480 * size_of::<f32>()].into(),
			}
			.encode(&mut buf)
			.unwrap();
			let frame = moq_net::frame::Frame::new(timestamp, buf.freeze());
			let group = requests.create_group(frame).unwrap();
			let start = group.start;
			group.finish().unwrap();
			// Nothing lies between two packets, whatever is known below the first.
			if packet > 0 {
				requests.skip_groups(start - 9_999..start);
			}
			start
		};
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			output: Output {
				sample_rate: Some(sample_rate),
				..Output::default()
			},
			..Options::new()
		};
		let start = write(0);
		// Until the skip arrives, the reader only knows it won't get the groups below.
		requests.drop_groups(0..start).unwrap();
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", options)
			.await
			.unwrap();
		let mut next = 1;
		if matches!(skip, Skip::Trimmed) {
			write(1);
			write(2);
			next = 3;
		}
		let early = kio::clock::timeout(Duration::from_millis(1), consumer.read()).await;
		assert!(
			early.is_err(),
			"nothing plays yet: {lag} {sample_rate} {skip:?} {early:?}"
		);
		assert!(consumer.started, "the first packet was read");
		assert!(!consumer.track.is_skipped(0..start), "the skip is still to come");
		if !matches!(skip, Skip::Never) {
			requests.skip_groups(0..start);
			assert!(consumer.track.is_skipped(0..start));
		}
		for packet in next..8 {
			write(packet);
		}
		drop(requests);
		let _finished = track.finish().unwrap();
		let (mut first, mut frames) = (None, 0);
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			first.get_or_insert(frame.timestamp.as_micros().unwrap());
			frames += frame.data.len() / size_of::<f32>();
		}
		super::super::backend::lag::set(None);
		(first, frames)
	}

	/// The first group can beat the skip that proves it the track's first. While the codec or the
	/// resampler still holds its output, the skip drops the warmup; after some was trimmed, or with
	/// no skip, the warmup stands.
	#[tokio::test(start_paused = true)]
	async fn a_late_skip_drops_only_an_untrimmed_warmup() {
		for (lag, rate) in [(true, 48_000), (false, 44_100), (true, 44_100)] {
			let whole = late_skip(lag, rate, Skip::Held).await;
			assert_eq!(whole, (Some(1_000_000), rate as usize * 80 / 1000), "{lag} {rate}");
			for skip in [Skip::Trimmed, Skip::Never] {
				let (first, frames) = late_skip(lag, rate, skip).await;
				let first = first.unwrap();
				assert!(
					(1_040_000..1_040_050).contains(&first),
					"{lag} {rate} {skip:?}: {first}"
				);
				assert!(
					frames.abs_diff(rate as usize * 40 / 1000) <= 1,
					"{lag} {rate} {skip:?}: {frames}"
				);
			}
		}
	}

	/// How [`opus_loss`] loses its packets.
	#[derive(Clone, Copy, Debug)]
	enum Loss {
		/// Their groups never arrive.
		Groups,
		/// Their groups are skipped from the sequence, so only the stamps jump.
		Stamps,
		/// The publisher declares an end first, then its groups never arrive.
		Declared,
	}

	/// Runs `scenario` with a decoder that readies each packet at once and with one
	/// that holds it until the next packet or the flush, concealing nothing either
	/// way, and checks both read the same.
	async fn holding_matches<T, F>(scenario: impl Fn() -> F)
	where
		T: PartialEq + std::fmt::Debug,
		F: std::future::Future<Output = T>,
	{
		super::super::backend::lag::set(Some(false));
		let ready = scenario().await;
		super::super::backend::lag::set(Some(true));
		let held = scenario().await;
		super::super::backend::lag::set(None);
		assert_eq!(held, ready);
	}

	/// A codec that holds output (Media Foundation) is placed where one that readies
	/// it at once is: across holes, losses, declared ends, warmups, and resampling.
	#[tokio::test(start_paused = true)]
	async fn held_output_lands_where_ready_output_does() {
		for loss in [Loss::Groups, Loss::Stamps, Loss::Declared] {
			holding_matches(|| opus_loss(EncodeConfig::new(48_000, Layout::Mono), 5..7, loss)).await;
		}
		for cut in [Break::Declared, Break::Lost, Break::Undeclared, Break::DeclaredGap] {
			for first in [0, 2, 6] {
				holding_matches(|| warmup_output(cut, first)).await;
			}
		}
		for joined in [false, true] {
			holding_matches(|| opus_track_output(joined, 6)).await;
		}
		for declared in [false, true] {
			holding_matches(|| after_loss(declared, None)).await;
		}
		let stamps: Vec<Timestamp> = [0, 20_000, 40_000, 90_000, 110_000, 130_400, 150_000]
			.into_iter()
			.map(|micros| Timestamp::from_micros(micros).unwrap())
			.collect();
		holding_matches(|| pcm_gaps(44_100, 48_000, 882, &stamps)).await;
		holding_matches(|| pcm_gaps(48_000, 48_000, 960, &stamps)).await;
	}

	/// A codec that holds output (Media Foundation) hands over a paused publisher's last
	/// packet and its end at once, not once the publisher resumes.
	#[tokio::test(start_paused = true)]
	async fn held_output_flushes_at_a_declared_end() {
		super::super::backend::lag::set(Some(true));
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", options).await.unwrap();
		for index in 0..2 {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(index * 20_000).unwrap(),
						vec![0u8; 960 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
		}
		// The publisher pauses and sends nothing more, leaving the track open.
		producer.discontinuity().unwrap();

		let mut stamps = Vec::new();
		loop {
			let read = kio::clock::timeout(Duration::from_secs(60), consumer.read())
				.await
				.unwrap_or_else(|_| panic!("held output stalled after {stamps:?}"))
				.unwrap()
				.unwrap();
			match read {
				Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
				Read::End { .. } => break,
				read => panic!("unexpected {read:?}"),
			}
		}
		super::super::backend::lag::set(None);
		assert_eq!(stamps, [0, 20_000]);
	}

	/// What a consumer at `sample_rate` hands over from a codec that holds output, ahead of
	/// a track failure's error: each frame's stamp and the samples in all of them.
	async fn read_before_a_track_failure(sample_rate: Option<u32>) -> (Vec<u128>, usize) {
		super::super::backend::lag::set(Some(true));
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			output: Output {
				sample_rate,
				..Output::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", options).await.unwrap();
		// The third packet opens a group that closes the second, and is lost with it open.
		for index in 0..3 {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(index * 20_000).unwrap(),
						vec![0u8; 960 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
		}
		// Dropped unfinished, so the track fails rather than ends, losing the open group.
		drop(producer);

		let (mut stamps, mut samples) = (Vec::new(), 0);
		loop {
			match consumer.read().await {
				Ok(Some(Read::Frame(frame))) => {
					stamps.push(frame.timestamp.as_micros().unwrap());
					samples += frame.data.len() / size_of::<f32>();
				}
				Ok(read) => panic!("unexpected {read:?}"),
				Err(err) => {
					assert!(
						!matches!(err, Error::Codec(_) | Error::Decode(_)),
						"the track's error, not a codec one: {err:?}"
					);
					break;
				}
			}
		}
		super::super::backend::lag::set(None);
		(stamps, samples)
	}

	/// A codec that holds output hands over what it holds before a track failure's error.
	#[tokio::test(start_paused = true)]
	async fn held_output_flushes_before_a_track_failure() {
		assert_eq!(read_before_a_track_failure(None).await, (vec![0, 20_000], 2 * 960));
	}

	/// The resampler's tail goes out ahead of a track failure's error too, so the two
	/// packets read come out whole at the output rate.
	#[tokio::test(start_paused = true)]
	async fn resampled_tail_flushes_before_a_track_failure() {
		let (_, samples) = read_before_a_track_failure(Some(44_100)).await;
		assert_eq!(samples, 2 * 882);
	}

	/// A codec that holds output hands over the last packet before an end at once while
	/// the gate holds the resumed packet past it, rather than when the gate admits that one.
	#[tokio::test(start_paused = true)]
	async fn held_output_flushes_before_a_gated_packet_past_an_end() {
		super::super::backend::lag::set(Some(true));
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", options).await.unwrap();
		let backpressure = consumer.backpressure();
		backpressure.set_latency(Duration::from_millis(100), Duration::from_secs(60));
		let write = |producer: &mut moq_mux::container::Producer<_>, micros: u64| {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(micros).unwrap(),
						vec![0u8; 960 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
		};
		write(&mut producer, 0);
		write(&mut producer, 20_000);
		producer.discontinuity().unwrap();
		// The resumed packet waits out the gate's hold: nothing queued behind it covers it.
		write(&mut producer, 1_000_000);

		let mut stamps = Vec::new();
		loop {
			let read = kio::clock::timeout(Duration::from_secs(1), consumer.read())
				.await
				.unwrap_or_else(|_| panic!("held output waited on the gate after {stamps:?}"))
				.unwrap()
				.unwrap();
			match read {
				Read::Frame(frame) => stamps.push(frame.timestamp.as_micros().unwrap()),
				Read::End { .. } => break,
				read => panic!("unexpected {read:?}"),
			}
		}
		super::super::backend::lag::set(None);
		assert_eq!(stamps, [0, 20_000]);
	}

	/// What [`opus_loss`] reads: frames as (start, samples, RMS, last sample) and gaps as (start, duration), in µs.
	#[derive(Debug, PartialEq)]
	enum Event {
		Frame(u128, usize, f32, f32),
		Gap(u128, u128),
		End(u128),
	}

	/// Publishes 20 packets of a 20 ms Opus sine, each its own group, losing the `lost`
	/// packets, and reads the track from its first packet.
	async fn opus_loss(config: EncodeConfig, lost: std::ops::Range<u64>, loss: Loss) -> Vec<Event> {
		let mut encoder = Encoder::new(&config).unwrap();
		let catalog = encoder.catalog();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let frames = encoder.frame_size() as u64;
		for packet in 0..20 {
			let pcm: Vec<f32> = (packet * frames..(packet + 1) * frames)
				.map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
				.collect();
			let payload = crate::single(encoder.encode_all(&pcm).unwrap()).payload;
			let timestamp = Timestamp::from_scale(packet * frames, 48_000).unwrap();
			// The end marker a unit before the live edge, as the producer's discontinuity places it.
			if matches!(loss, Loss::Declared) && packet == lost.start {
				let edge = timestamp.convert(hang::container::TIMESCALE).unwrap().value();
				create_packet(&track, Timestamp::from_micros(edge - 1).unwrap(), Bytes::new());
			}
			if lost.contains(&packet) {
				continue;
			}
			// Created rather than appended, so nothing declares the lost starts skipped.
			if !matches!(loss, Loss::Stamps) {
				create_packet(&track, timestamp, payload);
				continue;
			}
			producer
				.write(
					moq_mux::container::Frame::new(Timestamp::from_scale(packet * frames, 48_000).unwrap(), payload)
						.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}
		let _finished = producer.finish().unwrap();

		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", options)
			.await
			.unwrap();
		let mut events = Vec::new();
		while let Some(read) = consumer.read().await.unwrap() {
			events.push(match read {
				Read::Frame(frame) => {
					let pcm: Vec<f32> = frame
						.data
						.as_chunks::<4>()
						.0
						.iter()
						.map(|b| f32::from_le_bytes(*b))
						.collect();
					let rms = (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt();
					Event::Frame(
						frame.timestamp.as_micros().unwrap(),
						pcm.len(),
						rms,
						*pcm.last().unwrap(),
					)
				}
				Read::Gap { timestamp, duration } => Event::Gap(timestamp.as_micros().unwrap(), duration.as_micros()),
				Read::End { end } => Event::End(end.as_micros().unwrap()),
			});
		}
		events
	}

	fn gaps(events: &[Event]) -> Vec<(u128, u128)> {
		events
			.iter()
			.filter_map(|event| match event {
				Event::Gap(at, duration) => Some((*at, *duration)),
				_ => None,
			})
			.collect()
	}

	/// Each frame starts where the one before it ended, up to a microsecond of rounding.
	fn contiguous(events: &[Event]) -> bool {
		let frames: Vec<(u128, usize)> = events
			.iter()
			.filter_map(|event| match event {
				Event::Frame(at, len, _, _) => Some((*at, *len)),
				_ => None,
			})
			.collect();
		frames
			.windows(2)
			.all(|pair| (pair[0].0 + pair[0].1 as u128 * 1_000_000 / 48_000).abs_diff(pair[1].0) <= 1)
	}

	/// The samples read in total, and how loud those starting in `range` (µs) are at their quietest.
	fn heard(events: &[Event], range: std::ops::Range<u128>) -> (usize, f32) {
		let mut total = 0;
		let mut quietest = f32::MAX;
		for event in events {
			if let Event::Frame(at, len, rms, _) = event {
				total += len;
				if range.contains(at) {
					quietest = quietest.min(*rms);
				}
			}
		}
		(total, quietest)
	}

	/// CELT-coded Opus conceals a short loss whole: the audio carries on through it with no gap,
	/// by lost groups or by a hole in the stamps alike.
	#[tokio::test(start_paused = true)]
	async fn opus_conceals_a_short_loss() {
		for loss in [Loss::Groups, Loss::Stamps] {
			let events = opus_loss(EncodeConfig::new(48_000, Layout::Mono), 5..7, loss).await;
			assert_eq!(gaps(&events), [], "{loss:?}");
			assert!(contiguous(&events), "{loss:?}: {events:?}");
			let (total, quietest) = heard(&events, 93_000..133_000);
			assert_eq!(total, 20 * 960 - 312, "{loss:?}");
			// The sine runs at 0.35 RMS; silence would be zero.
			assert!(quietest > 0.1, "{loss:?}: concealed at {quietest}");
		}
	}

	/// Short packets conceal on a sample-exact timeline: four lost 2.5 ms packets play as four.
	#[tokio::test(start_paused = true)]
	async fn opus_conceals_short_packets_back_to_back() {
		let config = EncodeConfig {
			frame_duration: Duration::from_micros(2_500),
			..EncodeConfig::new(48_000, Layout::Mono)
		};
		let events = opus_loss(config, 5..9, Loss::Groups).await;
		assert_eq!(gaps(&events), []);
		assert!(contiguous(&events), "{events:?}");
		let (total, _) = heard(&events, 0..0);
		assert_eq!(total, 20 * 120 - 312);
	}

	#[tokio::test(start_paused = true)]
	async fn only_fade_concealment_into_a_remaining_gap() {
		for (ms, lost, fades) in [(20, 5..10, false), (20, 5..11, true), (60, 5..7, true)] {
			let config = EncodeConfig {
				frame_duration: Duration::from_millis(ms),
				..EncodeConfig::new(48_000, Layout::Mono)
			};
			let events = opus_loss(config, lost, Loss::Stamps).await;
			let Event::Frame(_, _, _, last) = events[5 + (100 / ms) as usize - 1] else {
				panic!("{events:?}");
			};
			assert_eq!(last == 0.0, fades, "{events:?}");
		}
	}

	/// A loss past [`CONCEAL_MAX`] conceals its first 100 ms and reads the rest as a gap.
	#[tokio::test(start_paused = true)]
	async fn opus_conceals_the_start_of_a_long_loss() {
		for loss in [Loss::Groups, Loss::Stamps] {
			let events = opus_loss(EncodeConfig::new(48_000, Layout::Mono), 5..15, loss).await;
			assert_eq!(gaps(&events), [(200_000, 100_000)], "{loss:?}");
			let (total, _) = heard(&events, 0..0);
			assert_eq!(total, 15 * 960 - 312, "{loss:?}");
		}
	}

	/// Concealment primes nothing: past a long loss, the packet after it trims the warmup that
	/// the media decoded before the loss fell short of.
	#[tokio::test(start_paused = true)]
	async fn opus_concealment_primes_no_warmup() {
		let events = opus_loss(EncodeConfig::new(48_000, Layout::Mono), 2..12, Loss::Groups).await;
		assert_eq!(gaps(&events), [(140_000, 100_000)]);
		let (total, _) = heard(&events, 0..0);
		// Two packets less the pre-skip, five concealed, and eight less the 40 ms of the 80 ms warmup
		// the first two left.
		assert_eq!(total, 2 * 960 - 312 + 5 * 960 + 8 * 960 - 1_920);
	}

	/// A declared end is silence, never concealed.
	#[tokio::test(start_paused = true)]
	async fn opus_never_conceals_across_a_declared_end() {
		let events = opus_loss(EncodeConfig::new(48_000, Layout::Mono), 5..7, Loss::Declared).await;
		assert!(events.iter().any(|event| matches!(event, Event::End(_))), "{events:?}");
		assert_eq!(gaps(&events), [(100_000, 40_000)]);
		let (total, quietest) = heard(&events, 90_000..140_000);
		assert_eq!(quietest, f32::MAX, "nothing plays in the declared silence");
		// The fresh encoder after the silence trims its own pre-skip.
		assert_eq!(total, 18 * 960 - 2 * 312);
	}

	/// SILK and hybrid Opus conceal a short loss whole too, fading the audio rather than
	/// playing it at full scale.
	#[tokio::test(start_paused = true)]
	async fn opus_conceals_a_short_silk_and_hybrid_loss() {
		// 12 kbps codes SILK, 32 kbps hybrid, as `decoder::opus_conceals_silk_and_hybrid` checks.
		for bitrate in [12_000, 32_000] {
			let config = EncodeConfig {
				kind: Some(crate::encode::Kind::Voice),
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(bitrate)),
				..EncodeConfig::new(48_000, Layout::Mono)
			};
			let events = opus_loss(config, 5..7, Loss::Groups).await;
			assert_eq!(gaps(&events), [], "{bitrate}");
			assert!(contiguous(&events), "{bitrate}: {events:?}");
			let (total, quietest) = heard(&events, 100_000..140_000);
			assert_eq!(total, 20 * 960 - 312, "{bitrate}");
			assert!(quietest > 0.02, "{bitrate}: concealed at {quietest}");
			// The sine runs at 0.35 RMS; saturated concealment reads about 1.0.
			let loudest = events
				.iter()
				.filter_map(|event| match event {
					Event::Frame(at, _, rms, _) if (100_000..140_000).contains(at) => Some(*rms),
					_ => None,
				})
				.fold(0f32, f32::max);
			assert!(loudest < 0.5, "{bitrate}: concealed at {loudest}");
		}
	}

	/// A refused packet primed nothing, so the window starts at the first one that decodes.
	#[tokio::test(start_paused = true)]
	async fn warmup_starts_at_the_first_decoded_packet() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.warmup = Some(Duration::from_millis(80));
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		for packet in 0..7 {
			let payload = if packet == 0 {
				vec![0; 3]
			} else {
				vec![0; 960 * size_of::<f32>()]
			};
			producer
				.write(
					moq_mux::container::Frame::new(Timestamp::from_micros(packet * 20_000).unwrap(), payload)
						.with_keyframe(true),
				)
				.unwrap();
		}
		let _finished = producer.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let mut stamps = Vec::new();
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			stamps.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(stamps, [100_000, 120_000]);
	}

	/// What the resampler holds at a marker belongs before it: draining it after the next
	/// packet would splice it onto the resumed audio and stamp that late.
	#[tokio::test(start_paused = true)]
	async fn resampled_tail_stays_before_a_marker() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 44_100, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				output: Output {
					sample_rate: Some(48_000),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		for index in 0..2 {
			if index != 0 {
				producer.discontinuity().unwrap();
			}
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(index * 1_000_000).unwrap(),
						vec![0u8; 1024 * size_of::<f32>()],
					)
					.with_keyframe(true),
				)
				.unwrap();
		}
		let _finished = producer.finish().unwrap();
		let mut stamps = Vec::new();
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			stamps.push(frame.timestamp.as_micros().unwrap());
		}
		assert_eq!(stamps.len(), 4, "each span's body and tail: {stamps:?}");
		assert!(
			stamps[1] < 1_000_000,
			"the old tail stays before the marker: {stamps:?}"
		);
		assert_eq!(stamps[2], 1_000_000, "the resumed span starts on its source timestamp");
	}

	#[kio::test]
	async fn remixes_mono_stream_to_stereo_output() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let subscriber = broadcast.consume();
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let options = EncodeOptions {
			track: Some("audio".to_string()),
			config: EncodeConfig::new(48_000, Layout::Mono),
			..EncodeOptions::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();
		let mut catalog = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout))
			.unwrap()
			.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				output: Output {
					layout: Some(Layout::Stereo),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let samples = vec![0.1f32; 960];
		let mut data = Vec::with_capacity(samples.len() * size_of::<f32>());
		for sample in samples {
			data.extend_from_slice(&sample.to_le_bytes());
		}
		producer.write(&Frame::new(Timestamp::ZERO, data.into())).unwrap();

		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		let samples = Format::F32.as_interleaved_f32(&frame.data, 2).unwrap();
		assert_eq!(samples.len(), (960 - 312) * 2);
		for pair in samples.as_chunks::<2>().0.iter() {
			assert_eq!(pair[0], pair[1]);
		}
	}

	/// An imported 44.1 kHz Opus stream decodes on the 48 kHz clock: the pre-skip
	/// is trimmed once as padding before the first packet, and every later frame
	/// is stamped where its samples fall.
	#[kio::test]
	async fn opus_timestamps_follow_the_48k_clock() {
		use crate::decode::decoder::tests::{opus_catalog, opus_packets};

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();

		let catalog = opus_catalog(moq_mux::codec::opus::Config::new(44_100, 1).with_pre_skip(312));
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", Options::new())
			.await
			.unwrap();
		assert_eq!(consumer.sample_rate(), 48_000);

		for (packet, payload) in opus_packets(3).into_iter().enumerate() {
			producer
				.write(
					moq_mux::container::Frame::new(Timestamp::from_micros(packet as u64 * 20_000).unwrap(), payload)
						.with_keyframe(packet == 0),
				)
				.unwrap();
		}

		// 312 samples at 48 kHz is 6.5 ms.
		for (micros, frames) in [(0, 960 - 312), (13_500, 960), (33_500, 960)] {
			let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
			assert_eq!(frame.timestamp.as_micros().unwrap(), micros);
			assert_eq!(frame.data.len() / size_of::<f32>(), frames);
		}
	}

	#[tokio::test]
	async fn an_undeclared_timestamp_hole_is_a_gap() {
		tokio::time::pause();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(1)),
				..Delay::default()
			},
			..Options::new()
		};
		let mut consumer = Consumer::new(&broadcast.consume(), &catalog, "audio", options)
			.await
			.unwrap();
		// Contiguous groups, so the container sees no gap: only the stamps jump.
		for micros in [0, 20_000, 500_000] {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(micros).unwrap(),
						(0..960).flat_map(|_| 0.25f32.to_le_bytes()).collect::<Vec<_>>(),
					)
					.with_keyframe(true)
					.with_duration(Some(Timestamp::from_micros(20_000).unwrap())),
				)
				.unwrap();
		}
		let _finished = producer.finish().unwrap();
		let mut reads = Vec::new();
		while let Some(event) = consumer.read().await.unwrap() {
			reads.push(match event {
				Read::Frame(frame) => format!("frame {}", frame.timestamp.as_micros().unwrap()),
				Read::Gap { timestamp, duration } => {
					format!("gap {}+{}", timestamp.as_micros().unwrap(), duration.as_micros())
				}
				Read::End { end } => format!("end {}", end.as_micros().unwrap()),
			});
		}
		assert_eq!(reads, ["frame 0", "frame 20000", "gap 40000+460000", "frame 500000"]);
	}

	/// What the resampler holds at a marker comes out after the end, starting before it,
	/// and ahead of the fresh encoder's first frame at or past it.
	#[tokio::test]
	async fn a_resampler_tail_after_an_end_starts_before_it() {
		tokio::time::pause();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 44_100, 1);
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				output: Output {
					sample_rate: Some(48_000),
					..Output::default()
				},
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		for (micros, sample) in [(0, 0.25f32), (30_000, 0.5)] {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(micros).unwrap(),
						(0..1024).flat_map(|_| sample.to_le_bytes()).collect::<Vec<_>>(),
					)
					.with_keyframe(true)
					.with_duration(Some(Timestamp::from_scale(1024, 44_100).unwrap())),
				)
				.unwrap();
			if micros == 0 {
				producer.discontinuity().unwrap();
			}
		}
		let _finished = producer.finish().unwrap();
		let mut before = Vec::new();
		let mut ended = None;
		let mut after = Vec::new();
		while let Some(event) = consumer.read().await.unwrap() {
			match event {
				Read::Frame(frame) if ended.is_none() => before.push(frame.timestamp),
				Read::Frame(frame) => after.push(frame.timestamp),
				Read::End { end } => ended = Some(end),
				Read::Gap { .. } => panic!("nothing was lost"),
			}
		}
		let end = ended.expect("the marker reads as an end");
		assert!(
			before.iter().all(|timestamp| *timestamp < end),
			"{before:?} past {end:?}"
		);
		let tail = after.iter().take_while(|timestamp| **timestamp < end).count();
		assert_eq!(tail, 1, "the stopped encoder's resampler tail leads: {after:?}");
		assert!(after.len() > tail, "a later group opens a fresh decoded timeline");
		assert!(
			after[tail..].iter().all(|timestamp| *timestamp >= end),
			"{after:?} before {end:?}"
		);
	}

	/// A packet whose sample count isn't a multiple of the resampler's chunk leaves
	/// samples buffered, and the next output starts with those. Stamping that
	/// output with the packet that completed the chunk puts it up to a chunk late,
	/// which is a sawtooth in A/V sync rather than a constant offset. Any codec
	/// whose frame is not a whole number of chunks reaches it: a 1024-sample frame
	/// at 44.1 kHz never fills the 882-frame chunk evenly.
	#[kio::test]
	async fn resampled_timestamps_follow_the_samples() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();

		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 44_100, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				output: Output {
					sample_rate: Some(48_000),
					..Output::default()
				},
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		// Two 1024-sample packets, back to back at the codec's own rate.
		const FRAMES: u64 = 1024;
		let payload: Bytes = vec![0u8; FRAMES as usize * size_of::<f32>()].into();
		for packet in 0..2 {
			producer
				.write(
					moq_mux::container::Frame::new(
						moq_net::Timestamp::from_scale(packet * FRAMES, 44_100).unwrap(),
						payload.clone(),
					)
					.with_keyframe(true),
				)
				.unwrap();
		}

		let first = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		assert_eq!(first.timestamp.as_micros().unwrap(), 0);

		// Continuity, not a fixed number: the second frame starts where the first
		// one's samples end, whatever they came to. Within a few frames rather than
		// exactly, because the resampler emits whole frames and its count per chunk
		// wobbles around the nominal ratio; a real hole (the samples it held back, or
		// the startup silence it dropped) is twenty times this tolerance.
		let second = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		let first_frames = (first.data.len() / size_of::<f32>()) as u128;
		let ends_at = first_frames * 1_000_000 / 48_000;
		let gap = second.timestamp.as_micros().unwrap().abs_diff(ends_at);
		assert!(gap < 100, "expected the frames to meet, got a {gap} us gap");
	}

	/// The resampler only converts whole chunks, so the last partial one has to be
	/// flushed at end of track or its audio is simply gone. A 1024-sample frame at
	/// 44.1 kHz guarantees a remainder, never filling the 882-frame chunk evenly.
	#[kio::test]
	async fn resampled_tail_survives_the_end_of_the_track() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();

		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 44_100, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				output: Output {
					sample_rate: Some(48_000),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		// One 1024-frame packet: 882 fill a chunk, 142 are left holding.
		const FRAMES: usize = 1024;
		let payload: Bytes = vec![0u8; FRAMES * size_of::<f32>()].into();
		producer
			.write(moq_mux::container::Frame::new(moq_net::Timestamp::ZERO, payload).with_keyframe(true))
			.unwrap();
		let _finished = producer.finish().unwrap();

		let first = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		let first_frames = first.data.len() / size_of::<f32>();

		let tail = next_frame(&mut consumer).await.unwrap().expect("flushed tail");
		let tail_frames = tail.data.len() / size_of::<f32>();

		// The 142 held-back frames at 44.1 kHz are ~155 at 48 kHz, plus the 69 the
		// sinc filter still owes: it runs centred, so the end of the track only
		// emerges once the flush has fed it silence to push it out.
		assert!((215..=230).contains(&tail_frames), "unexpected tail: {tail_frames}");
		// It picks up where the first frame's samples ended, within the same few
		// frames of whole-frame rounding as above.
		let ends_at = (first_frames as u128) * 1_000_000 / 48_000;
		let gap = tail.timestamp.as_micros().unwrap().abs_diff(ends_at);
		assert!(gap < 100, "expected the tail to meet the body, got a {gap} us gap");

		// Together they cover the packet and no more: 1024 frames at 44.1 kHz is
		// ~1114 at 48 kHz. The filter's delay does not extend the stream, because
		// what the drain adds here is what the start dropped off the front.
		let total = first_frames + tail_frames;
		assert!((1105..=1120).contains(&total), "unexpected total: {total}");
		assert!(next_frame(&mut consumer).await.unwrap().is_none());
	}

	#[kio::test]
	async fn resampling_keeps_the_activity_boundary_on_its_source() {
		let mut encoder = Encoder::new(&EncodeConfig {
			kind: Some(crate::encode::Kind::Voice),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(24_000)),
			frame_duration: std::time::Duration::from_millis(10),
			..EncodeConfig::new(48_000, Layout::Mono)
		})
		.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 1);

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				output: Output {
					sample_rate: Some(44_100),
					..Output::default()
				},
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let active = vec![0.5; encoder.frame_size()];
		let silence = vec![0.0; encoder.frame_size()];
		let mut first_dtx = None;
		for index in 0..40u64 {
			let packet = crate::single(encoder.encode_all(if index == 0 { &active } else { &silence }).unwrap());
			let timestamp = Timestamp::from_scale(index * encoder.frame_size() as u64, 48_000).unwrap();
			if first_dtx.is_none() && packet.activity.is_dtx() {
				first_dtx = Some(timestamp);
			}
			producer
				.write(moq_mux::container::Frame::new(timestamp, packet.payload).with_keyframe(true))
				.unwrap();
			producer.cut(None).unwrap();
		}
		let _finished = producer.finish().unwrap();

		let expected = first_dtx.expect("silence should enter Opus DTX");
		let mut actual = None;
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			// 10 ms packets do not fill the 20 ms chunk, so the resampler hands back
			// nothing every other packet. Those must not surface as frames: a frame
			// with no samples reads as audio arriving, and carries an activity
			// describing samples that are not there.
			assert!(!frame.data.is_empty(), "read returned a frame with no samples");
			if frame.activity.is_dtx() {
				actual = Some(frame.timestamp);
				break;
			}
		}
		let actual = actual.expect("consumer should report Opus DTX");

		// Each frame carries the activity its first sample came from, so the label
		// can lag its source by up to the frame it lands in, but it must never lead
		// it: leading means samples that are still active got labelled DTX. That is
		// what labelling by the packet most recently submitted does, since the
		// resampler is handing back audio from before that packet. It puts the
		// boundary a chunk early instead of a fraction of a chunk late.
		let delay = actual.as_micros().unwrap() as i128 - expected.as_micros().unwrap() as i128;
		let chunk_us = 20_000i128;
		assert!(
			(0..chunk_us).contains(&delay),
			"DTX label landed {delay} us from its source, outside [0, {chunk_us})"
		);
	}

	/// Publish PCM packets of `frames` samples each at the given stamps, and read
	/// back every decoded frame as `(microseconds, output frames)`.
	async fn pcm_gaps(rate: u32, out_rate: u32, frames: usize, stamps: &[Timestamp]) -> Vec<(u128, usize)> {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();

		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			// These tests publish a whole track up front and read it back afterwards,
			// so every packet but the last is already old by the time the consumer
			// looks. The default budget is zero, which sheds all of them.
			Options {
				output: Output {
					sample_rate: Some(out_rate),
					..Output::default()
				},
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let payload: Bytes = vec![0u8; frames * size_of::<f32>()].into();
		for stamp in stamps {
			producer
				.write(moq_mux::container::Frame::new(*stamp, payload.clone()).with_keyframe(true))
				.unwrap();
		}
		let _finished = producer.finish().unwrap();

		let mut read = Vec::new();
		while let Some(frame) = next_frame(&mut consumer).await.unwrap() {
			read.push((
				frame.timestamp.as_micros().unwrap(),
				frame.data.len() / size_of::<f32>(),
			));
		}
		read
	}

	/// Backpressure holds packets encoded while still reading and timing every one:
	/// stalled, a packet decodes once the media behind it covers the hold, with a
	/// playhead, once that is within the floor of where the packet ends, and either
	/// way once it has waited the hold, whatever its timestamp says.
	#[tokio::test(start_paused = true)]
	async fn backpressure_holds_packets_encoded_until_the_ring_has_room() {
		const PACKET: Duration = Duration::from_millis(20);
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		let backpressure = consumer.backpressure();
		backpressure.set_latency(Duration::from_millis(100), Duration::from_secs(2));

		let payload: Bytes = vec![0u8; 960 * size_of::<f32>()].into();
		let mut write = |index: u32| {
			producer
				.write(
					moq_mux::container::Frame::new(Timestamp::try_from(PACKET * index).unwrap(), payload.clone())
						.with_keyframe(true),
				)
				.unwrap();
		};
		let read = async |consumer: &mut Consumer, wait: Duration| {
			kio::clock::timeout(wait, next_frame(consumer))
				.await
				.ok()
				.map(|frame| Duration::try_from(frame.unwrap().unwrap().timestamp).unwrap())
		};

		// Ten packets cover 180 ms behind the first, short of the hold.
		for index in 0..10 {
			write(index);
		}
		assert_eq!(read(&mut consumer, Duration::from_secs(1)).await, None);
		assert_eq!(consumer.pending.len(), 10, "every packet is read and held encoded");
		let stats = consumer.stats();
		assert_eq!(
			(stats.frames, stats.decoded),
			(10, 0),
			"a held packet counts as read, not decoded"
		);
		let arrival = stats.arrival.expect("the newest read packet's arrival").timestamp;
		assert_eq!(Duration::try_from(arrival).unwrap(), PACKET * 9);
		write(100);
		assert_eq!(read(&mut consumer, Duration::ZERO).await, Some(Duration::ZERO));

		// The first packet ends sounding in half a second, so the next one, ending
		// 20 ms later, is within the 100 ms floor of the playhead 80 ms before that.
		let sounds = kio::clock::Instant::now()
			.checked_add(Duration::from_millis(500))
			.unwrap();
		backpressure.observe(Timestamp::try_from(PACKET).unwrap(), sounds);
		assert_eq!(read(&mut consumer, Duration::from_millis(419)).await, None);
		assert_eq!(read(&mut consumer, Duration::from_millis(1)).await, Some(PACKET));

		// With the playhead far off, the next packet waits out the hold from its arrival.
		let far = kio::clock::Instant::now().checked_add(Duration::from_secs(10)).unwrap();
		backpressure.observe(Timestamp::try_from(PACKET * 2).unwrap(), far);
		assert_eq!(read(&mut consumer, Duration::from_millis(579)).await, None);
		assert_eq!(read(&mut consumer, Duration::from_millis(1)).await, Some(PACKET * 2));

		// The track's end leaves nothing to wait for.
		let _finished = producer.finish().unwrap();
		let mut rest = 0;
		while next_frame(&mut consumer).await.unwrap().is_some() {
			rest += 1;
		}
		assert_eq!(rest, 8);
	}

	/// A packet that doesn't continue the last one is a hole, not a splice: the
	/// resampler hands back what it was holding from before the gap as its own
	/// frame, and the audio after it is stamped from the packet that carried it
	/// rather than rewound over samples that no longer exist.
	#[tokio::test(start_paused = true)]
	async fn a_missing_packet_leaves_a_hole() {
		const FRAMES: usize = 1024;
		// Packets at sample 0 and sample 2048: the one at 1024 never arrived.
		let stamps = [
			Timestamp::from_scale(0, 44_100).unwrap(),
			Timestamp::from_scale(2 * FRAMES as u64, 44_100).unwrap(),
		];
		let read = pcm_gaps(44_100, 48_000, FRAMES, &stamps).await;

		// The first packet's chunk, then the tail drained at the gap, then the
		// second packet's chunk. The flush at end of track adds the last tail.
		assert_eq!(read.len(), 4, "unexpected frames: {read:?}");

		// Everything the first packet carried comes out before the hole: 1024 frames
		// at 44.1 kHz is ~1114 at 48 kHz, whole-frame rounding aside.
		let before: usize = read[..2].iter().map(|(_, frames)| frames).sum();
		assert!((1105..=1120).contains(&before), "unexpected pre-gap audio: {before}");

		// The audio after the hole is stamped by its own packet. Rewinding over the
		// resampler's buffer instead would put it ~3 ms early, in the middle of the
		// hole, and splice the two sides together through the filter.
		assert_eq!(read[2].0, stamps[1].as_micros().unwrap());

		// And the hole is the packet that never arrived: 1024 frames at 44.1 kHz.
		let ends_at = read[1].0 + (read[1].1 as u128) * 1_000_000 / 48_000;
		let hole = read[2].0 - ends_at;
		assert!((23_100..=23_350).contains(&hole), "unexpected hole: {hole} us");
	}

	/// A packet can land a hair past where the last one ended without being a hole:
	/// the stamps are quantized, so `discontinuous` allows a millisecond of slack.
	/// The jump is still a jump, and the resampler is holding samples from before
	/// it. Deriving their stamp by counting back from the packet drags them forward
	/// by the whole jump; reading it off the packet they arrived with does not.
	#[tokio::test(start_paused = true)]
	async fn a_jump_inside_the_slack_leaves_the_held_samples_alone() {
		// 441 frames at 44.1 kHz is 10 ms, half of the 20 ms chunk, so the first
		// packet is held whole and the second is what completes the chunk.
		const FRAMES: usize = 441;
		// A millisecond past where the first packet ended, which is the slack the
		// legacy container's microsecond re-stamping is allowed.
		let stamps = [
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(11_000).unwrap(),
		];
		let read = pcm_gaps(44_100, 48_000, FRAMES, &stamps).await;

		// The chunk, then the flush at the end of the track: no hole was declared, so
		// nothing was drained in between.
		assert_eq!(read.len(), 2, "unexpected frames: {read:?}");
		// It starts with the first packet's samples, so it is stamped where that
		// packet was. Rewinding from the second one instead puts it a millisecond late.
		assert_eq!(read[0].0, 0, "held samples moved with the jump: {read:?}");
	}

	#[tokio::test(start_paused = true)]
	async fn a_jump_after_a_full_chunk_uses_the_new_packet_timestamp() {
		let stamps = [
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(21_000).unwrap(),
		];
		let read = pcm_gaps(44_100, 48_000, 882, &stamps).await;
		let mut r = crate::resample::Resampler::new(44_100, 48_000, 1, 882).unwrap();
		r.process(&[0.25; 882], stamps[0]).unwrap();
		let expected = r.output_at(stamps[1]).unwrap().as_micros().unwrap();
		assert_eq!(read[1].0, expected);
	}

	/// Once an end marker arrives the gap check stops running, because from there
	/// each batch's time is reconstructed from the marker rather than read off the
	/// packet. A packet that jumps forward then still moves whatever the resampler
	/// is holding, and the activity that lands with it: those samples came from
	/// before the jump and are labelled by the packet they came from.
	#[kio::test]
	async fn a_terminal_jump_leaves_the_held_samples_alone() {
		let mut encoder = Encoder::new(&EncodeConfig {
			kind: Some(crate::encode::Kind::Voice),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(24_000)),
			..EncodeConfig::new(48_000, Layout::Mono)
		})
		.unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;

		// One coded packet, then a withheld one to follow it. Taken from the same
		// encoder rather than published in between, so nothing fills the resampler's
		// chunk between the two.
		let active = crate::single(encoder.encode_all(&vec![0.5f32; encoder.frame_size()]).unwrap());
		assert!(active.activity.is_active());
		let silence = vec![0.0f32; encoder.frame_size()];
		let dtx = (0..200)
			.map(|_| crate::single(encoder.encode_all(&silence).unwrap()))
			.find(|packet| packet.activity.is_dtx())
			.expect("silence should enter Opus DTX");

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				output: Output {
					sample_rate: Some(44_100),
					..Output::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		// A 20 ms Opus packet decodes 960 frames, less the pre-skip on the first one,
		// so it doesn't fill the 960-frame chunk and is held whole.
		let write = |producer: &mut moq_mux::container::Producer<_>, frames: u64, payload: Bytes, keyframe: bool| {
			producer
				.write(
					moq_mux::container::Frame::new(Timestamp::from_scale(frames, 48_000).unwrap(), payload)
						.with_keyframe(keyframe),
				)
				.unwrap();
		};
		write(&mut producer, 0, active.payload, true);
		// The end marker, then the terminal packet a second past where it belongs.
		// Same group: a new group at 1s would sit below the marker's live edge.
		write(&mut producer, 3 * 48_000, Bytes::new(), false);
		write(&mut producer, 48_000, dtx.payload, false);
		let _finished = producer.finish().unwrap();

		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		// The output begins with the first packet's samples, so it is stamped and
		// labelled from that packet. Rewinding from the terminal one instead drops it
		// most of a second into the future, carrying the DTX label with it.
		assert_eq!(
			frame.timestamp.as_micros().unwrap(),
			0,
			"held samples moved with the jump"
		);
		assert!(
			frame.activity.is_active(),
			"held samples took the terminal packet's label"
		);
	}

	/// Every packet on the RTMP path lands beside where the last one ended: FLV
	/// stamps in whole milliseconds and a 1024-sample AAC frame at 44.1 kHz runs
	/// 23.22 ms, so the stamps drift up to a millisecond either way. Reading that as
	/// a hole would reset the codec and the resampler on nearly every packet.
	///
	/// PCM stands in for AAC, which needs an encoder this crate doesn't have: the
	/// arithmetic that matters is the packet length and the millisecond stamps.
	#[tokio::test(start_paused = true)]
	async fn millisecond_stamps_are_not_a_gap() {
		const FRAMES: u64 = 1024;
		const PACKETS: u64 = 32;

		// What an FLV ingest sends: each packet stamped in whole milliseconds.
		let stamps: Vec<_> = (0..PACKETS)
			.map(|packet| Timestamp::from_millis(packet * FRAMES * 1_000 / 44_100).unwrap())
			.collect();
		let read = pcm_gaps(44_100, 48_000, FRAMES as usize, &stamps).await;

		// One frame per packet, since 1024 frames always fill at least one 882-frame
		// chunk, plus the flush at the end of the track. Reading a gap would drain
		// the resampler as well, adding a frame at every packet it fired on.
		assert_eq!(read.len(), stamps.len() + 1, "unexpected frames: {read:?}");

		// And the output stays continuous across all of them, within the millisecond
		// the stamps themselves are quantized to.
		for pair in read.windows(2) {
			let ends_at = pair[0].0 + (pair[0].1 as u128) * 1_000_000 / 48_000;
			assert!(
				pair[1].0.abs_diff(ends_at) <= 1_100,
				"frames at {} and {} do not meet",
				pair[0].0,
				pair[1].0
			);
		}
	}

	/// The tolerance can't come from a frame duration. Opus packets run from 2.5 ms
	/// to 60 ms with nothing in the catalog to say which, so a rule read off the
	/// 20 ms packet before it would splice straight across a lost 2.5 ms one.
	#[kio::test]
	async fn a_lost_opus_packet_shorter_than_its_neighbour_is_a_gap() {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		// A 20 ms packet at 0, then the next one at 22.5 ms: the 2.5 ms packet
		// between them was lost.
		let pcm = vec![0.25f32; encoder.frame_size()];
		for timestamp in [
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(22_500).unwrap(),
			Timestamp::from_micros(42_500).unwrap(),
		] {
			producer
				.write(
					moq_mux::container::Frame::new(timestamp, crate::single(encoder.encode_all(&pcm).unwrap()).payload)
						.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}

		// The pre-skip is trimmed off the first packet, so it decodes short. That
		// shortfall is codec delay, not a hole: without counting it the packet after
		// every stream start would read as a gap.
		let first = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		let frames = first.data.len() / size_of::<f32>();
		assert!(frames < 960, "the pre-skip should be trimmed, got {frames} frames");

		// The hole is real, but stream-level pre-skip does not start over. The audio is
		// stamped where the packet says rather than 2.5 ms early.
		let second = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		assert_eq!(second.timestamp.as_micros().unwrap(), 22_500);
		assert_eq!(second.data.len() / size_of::<f32>(), 960, "pre-skip was reapplied");

		let third = next_frame(&mut consumer)
			.await
			.unwrap()
			.expect("decoded frame after gap");
		let second_frames = second.data.len() / size_of::<f32>();
		assert_eq!(
			third.timestamp,
			advance(second.timestamp, second_frames, 48_000).unwrap()
		);
	}

	/// A lost group leaves the same encoder running, so its pre-skip, trimmed once at the
	/// stream's start, is not trimmed again off the media after the loss.
	#[tokio::test(start_paused = true)]
	async fn a_lost_group_does_not_trim_the_pre_skip_again() {
		assert_eq!(after_loss(false, None).await[0], (1_000_000, 960));
	}

	/// Groups lost past a declared end were the fresh encoder's, so the packet after them
	/// still comes from it: its pre-skip is trimmed, leaving its media at the packet's stamp.
	#[tokio::test(start_paused = true)]
	async fn a_loss_after_a_declared_end_trims_the_fresh_encoders_pre_skip() {
		assert_eq!(after_loss(true, None).await[0], (1_000_000, 960 - 312));
	}

	/// A gap after a declared end reaches the fresh encoder's first packet, which plays from its
	/// own stamp rather than a warmup later: before lite-07 the run skipped across every pause
	/// arrives as a drop, so priming there would clip the start of each utterance.
	#[tokio::test(start_paused = true)]
	async fn a_gap_after_a_declared_end_trims_no_warmup() {
		let warmup = Some(Duration::from_millis(10));
		assert_eq!(after_loss(true, warmup).await[0], (1_000_000, 960 - 312));
	}

	/// Decodes two Opus packets, then, past lost groups and a declared end if `declared`, one
	/// more a second later, returning the stamp and length of each frame after the loss.
	async fn after_loss(declared: bool, warmup: Option<Duration>) -> Vec<(u128, usize)> {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let config = EncodeConfig::new(input.sample_rate, input.layout);
		let mut encoder = Encoder::new(&config).unwrap();
		let mut catalog = encoder.catalog();
		catalog.warmup = warmup;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let pcm = vec![0.25f32; encoder.frame_size()];
		for packet in 0..2 {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_micros(packet * 20_000).unwrap(),
						crate::single(encoder.encode_all(&pcm).unwrap()).payload,
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}
		if declared {
			producer.discontinuity().unwrap();
			encoder = Encoder::new(&config).unwrap();
		}
		// Created rather than appended, so nothing declares the starts before it skipped.
		let payload = crate::single(encoder.encode_all(&pcm).unwrap()).payload;
		create_packet(&track, Timestamp::from_micros(1_000_000).unwrap(), payload);
		let _finished = producer.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let mut lost = false;
		let mut after = Vec::new();
		while let Some(read) = consumer.read().await.unwrap() {
			match read {
				Read::Gap { .. } => lost = true,
				Read::Frame(frame) if lost => after.push((
					frame.timestamp.as_micros().unwrap(),
					frame.data.len() / size_of::<f32>(),
				)),
				Read::Frame(_) | Read::End { .. } => {}
			}
		}
		assert!(!after.is_empty(), "no frame after the loss");
		after
	}

	/// Replay a corpus trace through the whole decode path, one PCM packet per group
	/// written at its recorded arrival and read straight back, and return the
	/// consumer's delay after each packet in milliseconds.
	///
	/// PCM rather than Opus only for speed: the frame term comes from the decoded
	/// sample count either way, and an unoptimized Opus codec takes minutes over
	/// the whole corpus. [`opus_states_its_own_frame_duration`] covers Opus. The
	/// lowest common rate keeps each packet small, since only its duration counts.
	/// With `hole`, the publisher leaves the starts between each end marker and what resumes
	/// undeclared, so whatever lay there may have been lost: a group after the marker that never
	/// arrived.
	async fn replay(case: &crate::jitter::tests::Case, hole: bool) -> Vec<f64> {
		use crate::jitter::tests::duration;

		let rate = 8_000;
		let samples = (case.frame * rate as f64 / 1000.0) as usize;
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, rate, 1);
		catalog.jitter = case.advertised.map(duration);

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		let origin = Instant::now();
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					min: Some(case.delay.map_or(Duration::ZERO, duration)),
					..Delay::default()
				},
				estimate: case.delay.is_none(),
				..Options::new()
			},
		)
		.await
		.unwrap();

		let payload: Bytes = vec![0u8; samples * size_of::<f32>()].into();
		let mut series = Vec::with_capacity(case.arrival.len());
		for (index, (&arrival, &media)) in case.arrival.iter().zip(&case.media).enumerate() {
			// The track's timescale is microseconds, so this is also the packet group's start.
			let micros = media as u64 * 1000;
			// The marker goes out as the utterance stops, so it is read during the silence
			// rather than alongside what resumes it.
			if case.ends.contains(&index) {
				producer.discontinuity().unwrap();
				match consumer.read().await.unwrap() {
					Some(Read::End { .. }) => {}
					other => panic!("packet {index} is preceded by {other:?}, not its end"),
				}
			}
			// On tokio's paused clock, which moq-net's landing times follow.
			tokio::time::advance(duration(arrival).saturating_sub(origin.elapsed())).await;
			let timestamp = Timestamp::from_micros(micros).unwrap();
			if hole && case.ends.contains(&index) {
				// Created rather than appended, so nothing declares the starts before it skipped.
				create_packet(&track, timestamp, payload.clone());
			} else {
				producer
					.write(moq_mux::container::Frame::new(timestamp, payload.clone()).with_keyframe(true))
					.unwrap();
				producer.cut(None).unwrap();
			}

			next_frame(&mut consumer)
				.await
				.unwrap()
				.expect("one decoded frame per packet");
			series.push(crate::jitter::millis(consumer.delay()));
		}
		series
	}

	/// The decode path measures what the corpus says it should: arrival when the
	/// container hands a packet over, media from its timestamp, and the frame term
	/// from what the codec decoded. `reorder` and `backlog` are left to the
	/// estimator's own test, since the container refuses a timestamp that runs
	/// backwards. `silence` publishes a discontinuity marker ahead of each frame its
	/// `ends` lists, so the consumer has to find the declared end on its own.
	#[tokio::test(start_paused = true)]
	async fn the_decode_path_conforms_to_the_corpus() {
		for name in [
			"advertised",
			"buildup",
			"fixed",
			"flush",
			"idle",
			"paced",
			"silence",
			"spike",
			"tunein",
		] {
			let case = crate::jitter::tests::case(name);
			let expected = case.series();
			for (index, actual) in replay(&case, false).await.into_iter().enumerate() {
				// A Duration is whole nanoseconds, so the round trip through one costs up
				// to a nanosecond on top of the corpus tolerance.
				assert!(
					(actual - expected[index]).abs() <= 1e-5,
					"{name}: packet {index} delays {actual} ms, expected {}",
					expected[index]
				);
			}
		}
	}

	/// Paced packets for the first minute of `budget`'s trace: long enough to spend the
	/// prior and settle the target at its floor.
	const PACED: usize = 3000;

	/// `@moq/watch`'s `playout.test.ts` "subscription budget" trace, `(arrival, media)` in ms
	/// per packet: a minute of 20 ms packets over a 50 ms path, then six seconds of them
	/// flushed six at a time.
	fn flushes() -> Vec<(u64, u64)> {
		let base = 20 * PACED as u64;
		(0..PACED as u64)
			.map(|i| (50 + 20 * i, 20 * i))
			.chain((0..300).map(|i| (base + 50 + 20 * (i / 6 * 6 + 5), base + 20 * i)))
			.collect()
	}

	/// [`flushes`] through the whole decode path, one PCM packet per group. Every packet
	/// sharing an arrival lands before any is read, so the oldest of a flush trails the newest by
	/// 100 ms. After each arrival, `budget` turns the consumer's delay into its max delay.
	/// Returns the delay after each arrival in milliseconds, and how many packets were decoded
	/// rather than skipped.
	async fn budget(budget: impl Fn(Duration) -> Duration, skip: Option<Duration>) -> (Vec<f64>, usize) {
		use moq_mux::container::Container as _;

		let events = flushes();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let options = Options {
			delay: Delay {
				max: Some(budget(Duration::ZERO)),
				..Delay::default()
			},
			estimate: true,
			..Options::new()
		};
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", options).await.unwrap();

		if let Some(skip) = skip {
			consumer.skip_after(skip);
		}
		let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio);
		let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
		let start = kio::clock::now();
		let mut series = Vec::new();
		let mut delivered = 0;
		let mut next = 0;
		while next < events.len() {
			let at = events[next].0;
			tokio::time::advance(Duration::from_millis(at).saturating_sub(start.elapsed())).await;
			let mut newest = 0;
			for (sequence, &(_, media)) in events.iter().enumerate().skip(next) {
				if events[sequence].0 != at {
					break;
				}
				let mut group = None;
				let frame =
					moq_mux::container::Frame::new(Timestamp::from_micros(media * 1000).unwrap(), payload.clone())
						.with_keyframe(true);
				container
					.write(&mut moq_mux::container::Writer::new(&track, &mut group), &[frame])
					.unwrap();
				group.unwrap().finish().unwrap();
				newest = media;
				next = sequence + 1;
			}
			// Read through the newest packet, which the max delay never gives up; what it gives
			// up below that reads as a gap.
			loop {
				let frame = next_frame(&mut consumer).await.unwrap().expect("one frame per packet");
				delivered += 1;
				if frame.timestamp == Timestamp::from_micros(newest * 1000).unwrap() {
					break;
				}
			}
			series.push(crate::jitter::millis(consumer.delay()));
			consumer.set_max_delay(budget(consumer.delay()));
		}
		(series, delivered)
	}

	/// The targets across the first twenty flushes, 2.4 s of them.
	fn onset(series: &[f64]) -> f64 {
		series[PACED..PACED + 20].iter().copied().fold(f64::MIN, f64::max)
	}

	/// `moq play`'s subscription reaches the estimator's 2 s ceiling past its delay, never below
	/// the 2 s it opened with (`playout`'s `REACH`, here with audio's delay as the
	/// shared one), so a flush that starts after the target settled at its floor still lands
	/// whole and moves it, as the browser's does.
	#[tokio::test(start_paused = true)]
	async fn the_subscription_reaches_a_flush_that_starts_after_the_target_settled() {
		let reach = Duration::from_secs(2);
		let (series, delivered) = budget(|delay| (delay + reach).max(reach), None).await;
		assert_eq!(series[PACED - 1], 40.0);
		assert_eq!(delivered, PACED + 300);

		// Every packet observed: the estimator fed the same arrivals directly, after each one.
		let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
		target.set_frame(Duration::from_millis(20));
		let mut direct = Vec::new();
		let events = flushes();
		for (index, &(at, media)) in events.iter().enumerate() {
			target.observe(
				Instant::ZERO.saturating_add(Duration::from_millis(at)),
				Duration::from_millis(media),
			);
			if events.get(index + 1).is_none_or(|next| next.0 != at) {
				direct.push(crate::jitter::millis(target.delay()));
			}
		}
		assert_eq!(series, direct);
		// Ordered playback drops packets older than its budget, but their
		// arrivals must still drive exactly the same measured delay.
		let (observed, played) = budget(|delay| delay + reach, Some(Duration::from_millis(40))).await;
		assert!(played < delivered);
		assert_eq!(observed, direct);
		// Every flush lands whole, so its 100 ms reaches the 95th percentile within a few intervals.
		assert!(onset(&series) >= 120.0, "{:?}", &series[PACED..PACED + 20]);
	}

	/// The counter-case: a max delay that only follows the delay gives up the oldest of each
	/// flush before the consumer observes it, so the estimate only ever sees what the delay it
	/// already holds allows.
	#[tokio::test(start_paused = true)]
	async fn a_budget_following_the_delay_drops_the_flush_it_should_measure() {
		let (series, delivered) = budget(|delay| delay, None).await;
		assert!(delivered < PACED + 300, "{delivered} delivered");
		assert!(onset(&series) < 120.0, "{:?}", &series[PACED..PACED + 20]);
	}

	/// Write `events`, `(arrival, group, media)` in ms in arrival order, through the whole
	/// decode path, one PCM packet per group, reading each one `read` admits as it lands.
	/// The publisher answers that its feed starts at the first event's group, as a session's
	/// does. Returns the delay once they have all landed, and whether the container reported a
	/// backlog.
	async fn play(events: &[(u64, u64, u64)], read: impl Fn(u64) -> bool) -> (f64, bool) {
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		// Held, so the late groups below the newest may still be created. Nothing serves one
		// before it lands, so a reader that reaches it first passes it as lost.
		let writer = track.requests();
		let handler = writer.clone();
		tokio::spawn(async move {
			while let Ok(Some(fill)) = handler.requested_fill().await {
				fill.drop_groups(fill.start().group..fill.end());
			}
		});
		let subscriber = broadcast.consume();
		// The estimate's 2 s ceiling past the delay, as `moq play` subscribes.
		let options = Options {
			delay: Delay {
				max: Some(Duration::from_secs(2)),
				..Delay::default()
			},
			estimate: true,
			..Options::new()
		};
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", options).await.unwrap();

		let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
		let start = kio::clock::now();
		let first = events.iter().map(|&(_, _, media)| media).min();
		for &(at, sequence, media) in events {
			tokio::time::advance(Duration::from_millis(at).saturating_sub(start.elapsed())).await;
			create_spaced(&writer, media * 1000, Some(media) != first, payload.clone());
			if read(sequence) {
				next_frame(&mut consumer).await.unwrap().expect("one frame per packet");
			}
		}
		(
			crate::jitter::millis(consumer.delay()),
			consumer.track.backlog().is_some(),
		)
	}

	/// The live edge, group 200 onward, a packet every 20 ms over a 40 ms path, its arrivals
	/// moved by `delay`, which never lets one overtake another.
	fn live(delay: impl Fn(u64) -> u64) -> Vec<(u64, u64, u64)> {
		let mut last = 0;
		(0..300)
			.map(|k| {
				let at = delay(20 * k).max(last);
				last = at;
				(at, 200 + k, 100_000 + 20 * k)
			})
			.collect()
	}

	/// A path that delivers every fifth packet 300 ms late from the start: each lands after
	/// the cursor passed it and is dropped unread, but was produced after the subscription
	/// began, so it is no backlog and holds no join open. The estimator measures the path
	/// from what it observes, as if the late packets never arrived.
	#[tokio::test(start_paused = true)]
	async fn late_groups_dropped_from_the_start_hold_no_join_open() {
		let late = |sequence: u64| sequence > 200 && sequence.is_multiple_of(5);
		let mut events: Vec<_> = live(|produced| produced + 40)
			.into_iter()
			.map(|(at, sequence, media)| (at + if late(sequence) { 300 } else { 0 }, sequence, media))
			.collect();
		events.sort_by_key(|&(at, sequence, _)| (at, sequence));
		let (dropped, backlog) = play(&events, |sequence| !late(sequence)).await;
		assert!(!backlog);
		let never: Vec<_> = events
			.iter()
			.copied()
			.filter(|&(_, sequence, _)| !late(sequence))
			.collect();
		let (lost, _) = play(&never, |_| true).await;
		assert_eq!(dropped, lost);
	}

	/// A hole the container waits out up to the max delay holds the packets behind it, which
	/// landed on time: the estimate and [`Consumer::arrival`] use when they landed, not when
	/// they were read, so the wait reads as no jitter.
	#[tokio::test(start_paused = true)]
	async fn a_hole_waited_out_to_the_max_delay_leaves_the_estimate() {
		let publisher = origin();
		let route = publisher
			.route("bcast", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = route
			.broadcast()
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		// Held, so a packet that never arrives stays owed: a hole waited out to the max delay.
		let writer = track.requests();
		route.announce().unwrap();
		let payload: Bytes = vec![0u8; 160 * size_of::<f32>()].into();
		let write = |sequence: u64| create_spaced(&writer, sequence * 20_000, sequence > 0, payload.clone());

		// A received copy: its feed owes the missing group, so the reader waits for it.
		let relay = origin();
		let _link = link(&publisher, &relay).await;
		let remote = relay
			.consume()
			.follow("bcast", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 8_000, 1);
		let max = Duration::from_secs(2);
		let options = Options {
			delay: Delay {
				max: Some(max),
				..Delay::default()
			},
			estimate: true,
			..Options::new()
		};
		let mut consumer = Consumer::new(&remote, &catalog, "audio", options).await.unwrap();

		write(0);
		next_frame(&mut consumer).await.unwrap().expect("the first packet");
		let estimate = consumer.delay();

		// Packet 1 never arrives; the ones after it land on time, 20 ms apart.
		for sequence in 2..6 {
			tokio::time::advance(Duration::from_millis(if sequence == 2 { 40 } else { 20 })).await;
			write(sequence);
		}
		let since = kio::clock::now();
		assert!(matches!(consumer.read().await.unwrap(), Some(Read::Gap { .. })));
		assert!(
			since.elapsed() >= max / 2,
			"the hole was not waited: {:?}",
			since.elapsed()
		);
		for _ in 2..6 {
			next_frame(&mut consumer)
				.await
				.unwrap()
				.expect("a packet past the hole");
		}
		// They report when they landed too, which a gate's hold counts from.
		assert!(
			consumer.arrival().is_some_and(|arrived| arrived <= since),
			"a packet past the hole reports when it was read: {:?}, read from {since:?}",
			consumer.arrival()
		);
		// Steady arrivals after it, read as they land, close the interval that measured the wait.
		let resumed = 6 + (since.elapsed().as_millis() / 20) as u64;
		for sequence in resumed..resumed + 100 {
			write(sequence);
			next_frame(&mut consumer).await.unwrap().expect("a steady packet");
			tokio::time::advance(Duration::from_millis(20)).await;
		}
		assert!(
			consumer.delay() <= estimate,
			"the wait read as jitter: {:?} after, {estimate:?} before",
			consumer.delay()
		);
	}

	/// A group lost between a declared end and what resumes leaves the end declared, as the
	/// browser's consumer does: the estimator measures the same as when nothing was lost.
	#[tokio::test(start_paused = true)]
	async fn a_declared_end_survives_a_lost_group() {
		let case = crate::jitter::tests::case("silence");
		assert!(!case.ends.is_empty());
		assert_eq!(replay(&case, true).await, replay(&case, false).await);
	}

	/// The frame term is the packet's full duration, pre-skip included: Opus trims
	/// codec delay off the first packet, and reading the frame off what came out
	/// would shrink the term by exactly that much.
	#[kio::test]
	async fn opus_states_its_own_frame_duration() {
		let mut encoder = Encoder::new(&EncodeConfig::new(48_000, Layout::Mono)).unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", Options::new())
			.await
			.unwrap();

		producer
			.write(
				moq_mux::container::Frame::new(
					Timestamp::from_micros(0).unwrap(),
					crate::single(encoder.encode_all(&vec![0.25f32; encoder.frame_size()]).unwrap()).payload,
				)
				.with_keyframe(true),
			)
			.unwrap();
		producer.cut(None).unwrap();

		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		assert!(
			frame.data.len() / size_of::<f32>() < encoder.frame_size(),
			"pre-skip is trimmed"
		);
		// The cold-start prior reads 100 ms, plus one 20 ms packet.
		assert_eq!(consumer.delay(), std::time::Duration::from_millis(120));
	}

	#[kio::test]
	async fn a_delay_beyond_max_age_is_refused() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio)
			.with_max_age(std::time::Duration::from_millis(100));
		let _track = broadcast.create_track("audio", info).unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);

		let options = |delay| Options {
			delay: Delay {
				min: Some(std::time::Duration::from_millis(delay)),
				..Delay::default()
			},
			estimate: false,
			..Options::new()
		};
		let err = Consumer::new(&subscriber, &catalog, "audio", options(101))
			.await
			.err()
			.expect("a delay the publisher cannot hold");
		assert!(matches!(err, Error::Unsupported(_)), "{err}");

		let consumer = Consumer::new(&subscriber, &catalog, "audio", options(100))
			.await
			.unwrap();
		assert_eq!(consumer.delay(), std::time::Duration::from_millis(100));
	}

	#[kio::test]
	async fn max_delay_is_clamped_to_publisher_max_age() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio)
			.with_max_age(std::time::Duration::from_millis(100));
		let _track = broadcast.create_track("audio", info).unwrap();
		let subscriber = broadcast.consume();
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);

		let consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(std::time::Duration::from_millis(500)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		assert_eq!(consumer.max_delay(), std::time::Duration::from_millis(100));
	}

	/// Opus pre-skip is padding before the decoded epoch, not missing media after
	/// the first short frame. The second frame must meet the first or playback
	/// fills the codec delay with silence and creates a startup glitch.
	#[kio::test]
	async fn opus_pre_skip_does_not_leave_a_timestamp_hole() {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let pcm = vec![0.25f32; encoder.frame_size()];
		for packet in 0..2 {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_scale(packet * encoder.frame_size() as u64, 48_000).unwrap(),
						crate::single(encoder.encode_all(&pcm).unwrap()).payload,
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		}

		let first = next_frame(&mut consumer).await.unwrap().expect("first decoded frame");
		let second = next_frame(&mut consumer).await.unwrap().expect("second decoded frame");
		let first_frames = first.data.len() / size_of::<f32>();
		let expected = advance(first.timestamp, first_frames, 48_000).unwrap();
		assert_eq!(second.timestamp, expected);
	}

	#[kio::test]
	async fn a_playhead_event_reapplies_opus_pre_skip() {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;
		let frame_size = encoder.frame_size();

		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let subscriber = broadcast.consume();
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(std::time::Duration::from_secs(1)),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();

		let pcm = vec![0.25f32; frame_size];
		let write = |producer: &mut moq_mux::container::Producer<_>, packet: u64, payload: bytes::Bytes| {
			producer
				.write(
					moq_mux::container::Frame::new(
						Timestamp::from_scale(packet * frame_size as u64, 48_000).unwrap(),
						payload,
					)
					.with_keyframe(true),
				)
				.unwrap();
			producer.cut(None).unwrap();
		};
		write(
			&mut producer,
			0,
			crate::single(encoder.encode_all(&pcm).unwrap()).payload,
		);
		write(
			&mut producer,
			1,
			crate::single(encoder.encode_all(&pcm).unwrap()).payload,
		);
		producer.discontinuity().unwrap();
		write(
			&mut producer,
			2,
			crate::single(encoder.encode_all(&pcm).unwrap()).payload,
		);
		let _finished = producer.finish().unwrap();

		let first = next_frame(&mut consumer).await.unwrap().expect("first decoded frame");
		let _second = next_frame(&mut consumer).await.unwrap().expect("second decoded frame");
		let resumed = next_frame(&mut consumer).await.unwrap().expect("resumed decoded frame");
		let first_frames = first.data.len() / size_of::<f32>();
		let resumed_frames = resumed.data.len() / size_of::<f32>();
		assert!(first_frames < frame_size, "the first epoch trims pre-skip");
		assert_eq!(
			resumed_frames, first_frames,
			"a playhead event reapplies pre-skip without flushing the decoder"
		);
	}

	#[kio::test]
	async fn reads_the_container_the_catalog_declares() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let observed = track.clone();
		let subscriber = broadcast.consume();

		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 1);
		catalog.container = hang::catalog::Container::Loc;

		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::loc(moq_mux::container::Kind::Audio),
		);
		let max_delay = std::time::Duration::from_millis(250);
		let mut consumer = Consumer::new(
			&subscriber,
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(max_delay),
					..Delay::default()
				},
				..Options::new()
			},
		)
		.await
		.unwrap();
		assert_eq!(live_max(&observed.subscription().unwrap()), Some(max_delay));

		let samples = [0.25f32, -0.5, 0.75, -1.0];
		let payload: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
		producer
			.write(moq_mux::container::Frame::new(Timestamp::ZERO, payload).with_keyframe(true))
			.unwrap();

		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		assert_eq!(
			Format::F32.as_interleaved_f32(&frame.data, 1).unwrap().as_ref(),
			samples
		);
	}

	/// The catalog picks the framing, not this crate. Hardcoding the legacy wire
	/// read a CMAF fragment as a varint timestamp plus a payload, which handed the
	/// codec garbage instead of failing, so anything published by `moq import
	/// fmp4` was undecodable.
	#[kio::test]
	async fn decodes_a_cmaf_framed_track() {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Stereo,
		};

		// One real Opus packet, so a mis-framed read can't accidentally decode.
		let mut encoder = Encoder::new(&EncodeConfig::new(input.sample_rate, input.layout)).unwrap();
		let mut catalog = encoder.catalog();
		// Every packet counts here; the warmup tests cover trimming.
		catalog.warmup = None;
		let pcm = vec![0.0f32; encoder.frame_size() * encoder.codec_channels() as usize];
		let packet = crate::single(encoder.encode_all(&pcm).unwrap());

		// Re-describe the same rendition as CMAF and publish it that way.
		let muxer = moq_mux::container::fmp4::Muxer::audio(&catalog).unwrap();
		let init = muxer.init().unwrap().expect("an out-of-band codec has an init segment");
		catalog.container = hang::catalog::Container::Cmaf { init };

		let broadcast = moq_net::broadcast::Info::new().produce();
		let subscriber = broadcast.consume();
		// A CMAF track counts in its init's ticks.
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio).with_timescale(muxer.timescale());
		let track = broadcast.create_track("audio", info).unwrap();
		let container = moq_mux::catalog::hang::Wire::try_from(&catalog).unwrap();
		let mut producer = moq_mux::container::Producer::new(track, container);

		let mut consumer = Consumer::new(&subscriber, &catalog, "audio", Options::new())
			.await
			.unwrap();

		producer
			.write(moq_mux::container::Frame::new(Timestamp::ZERO, packet.payload).with_keyframe(true))
			.unwrap();
		producer.cut(None).unwrap();

		// The whole packet decodes: one 20 ms Opus frame at 48 kHz, less the pre-skip
		// trimmed off the first packet. Reading the fragment as legacy hands the codec
		// a slice of the moof instead, which still decodes, just to a shorter buffer.
		let frame = next_frame(&mut consumer).await.unwrap().expect("decoded frame");
		// `as_micros`, not `==`: the CMAF path carries the fmp4 timescale and
		// `Timestamp`'s equality is structural, so the scales would have to match too.
		assert_eq!(frame.timestamp.as_micros().unwrap(), 0);
		let samples = Format::F32.as_interleaved_f32(&frame.data, 2).unwrap();
		assert_eq!(samples.len(), (960 - 312) * 2);
	}
}

#[cfg(test)]
mod history;
