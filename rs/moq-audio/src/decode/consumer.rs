//! Subscribe to an encoded audio track and emit raw PCM.
#![cfg_attr(
	not(test),
	expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")
)]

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
	/// reads as no gap at all. A longer loss that began [`Consumer::max_delay`] behind the live
	/// edge is all gap, since audio concealing it would play that late. A loss across a declared
	/// [`Read::End`] is never concealed.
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

/// The delay a reader for `options` keeps: theirs, with the playout delay `stated` as the min,
/// where a live join starts. [`Start::Oldest`] states none, which reaches back as far as the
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
	/// Lost packets the codec's packet-loss concealment synthesized audio for, each assumed as
	/// long as the last packet decoded. None of them counts as [`decoded`](Self::decoded), and
	/// loss left unconcealed is a [`Read::Gap`] instead. A refused packet leaves a hole like a
	/// lost one, so concealing it counts here as well as in [`errors`](Self::errors).
	pub concealed: u64,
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
	/// [`Start::Latest`] consumer joins no further back than whichever delay the player holds,
	/// following the estimate, needs; a [`Start::Oldest`] one reaches back by [`Delay::max`]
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
	/// The playout delay the container holds as its [`Delay::min`] in place of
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
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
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
		// A live join reaches back by the playout delay, the estimate's cold start included (see
		// `next`).
		let stated = target.delay();
		let playout = moq_mux::container::Playout::new(subscribed(&options, stated), warmup);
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
					options.delay.max.map(|max| max.saturating_add(warmup)),
					options.start == Start::Latest,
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
		let kept = max.saturating_add(self.warmup);
		if let Some(observer) = self.timing.observer() {
			observer.set_max(Some(kept));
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
	/// cannot conceal, a later packet already went to the decoder ahead of the loss, or a loss
	/// too long to conceal whole began the max delay behind the live edge.
	fn conceal(&mut self, resume: moq_net::Timestamp) -> Result<Option<moq_net::Timestamp>, Error> {
		let Some(start) = self.next_start else {
			return Ok(None);
		};
		if self.end.is_some() || self.frame.is_zero() || !self.decoder.conceals() || !self.steps.is_empty() {
			return Ok(None);
		}
		let began = Duration::try_from(start)?;
		// A millisecond-stamped resume may land up to a millisecond before the packet ending there.
		let lost = Duration::try_from(resume)?
			.saturating_sub(began)
			.saturating_add(Duration::from_millis(1));
		// Concealment starts where the loss did, so past the max delay it is as stale as the media
		// the reader gave up on, and playing it would hold back everything after it. A loss short
		// enough to conceal whole is anyway: playback runs on with no gap.
		let late = self.track.newest().map(|newest| newest.saturating_sub(began));
		if lost > CONCEAL_MAX.saturating_add(Duration::from_millis(1))
			&& late.is_some_and(|late| late >= self.max_delay)
		{
			return Ok(None);
		}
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
			self.stats.concealed += 1;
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
			// A join starts the playout delay back, and the subscription keeps groups that long;
			// the container gives a missing group up by the max delay alone. Checked before every poll,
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
						Encoded::Frame { group, frame, .. } => {
							if let Some(observer) = self.timing.observer() {
								observer.read(*group);
							}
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
pub(crate) mod tests;

#[cfg(test)]
mod history;
