//! Encode raw PCM and publish it as a moq audio track.

use std::collections::VecDeque;

use bytes::Bytes;

use moq_mux::catalog::hang::CatalogExt;
use moq_mux::container::Frame as MuxFrame;
use moq_net::Timestamp;

use super::backlog::{Backlog, Raw, Stamp};
use super::drift::{Drift, Steer};
use super::encoded::Encoded;
use super::encoder::{Config, Encoder, Input};
use crate::resample::{Remix, Resampler};
use crate::{Activity, Error, Frame};

/// Encode and publication policy for [`Producer`].
///
/// `#[non_exhaustive]`: construct via [`Options::default`] and set fields, so
/// new knobs can be added without breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// Track name to publish under. `None` derives a unique one from the codec
	/// (`0.opus`, then `1.opus`, ...), matching how the video side names its
	/// track. Subscribers find it through the catalog either way.
	pub track: Option<String>,
	/// Codec input and encoded output config.
	pub config: Config,
	/// The connection's bandwidth, as an allocator over
	/// [`Session::send_bandwidth`](moq_net::Session::send_bandwidth).
	///
	/// The audio track reserves its bitrate against it, so the video encoder sharing
	/// the connection sizes itself against what's actually left rather than against
	/// the whole uplink. Pass the same allocator to both.
	///
	/// Defaults to [`Allocator::unlimited`](moq_net::bandwidth::Allocator::unlimited),
	/// which reserves nothing and leaves every sender at its configured rate.
	///
	/// In `publish_capture`, Opus follows its share up to the configured bitrate.
	/// Other codecs keep their opening rate.
	pub bandwidth: moq_net::bandwidth::Allocator,
	/// The time between join points: the minimum audio carried by each group. The
	/// packet that reaches it closes the group, and the next packet opens a new one,
	/// so a positive join shorter than a packet puts every packet in its own group.
	///
	/// Defaults to [`moq_mux::container::Join::DEFAULT`] (100 ms); [`Producer::new`] refuses zero.
	/// Each group costs the relay a stream and its bookkeeping, so raising this trades per-group
	/// overhead for coarser loss: a viewer that falls behind skips a whole group, and a lost packet
	/// stalls the rest of its group until retransmitted. Packets still forward as
	/// they are encoded rather than buffered until the group fills. A longer
	/// [`Config::frame_duration`] (up to 60 ms for Opus) also packs more audio
	/// per group, at the cost of encoder latency. An unfinished group remains open
	/// across a pause or [`Producer::reanchor`] until the next write; use
	/// [`Producer::discontinuity`] to close it when capture stops.
	pub join: std::time::Duration,
	/// Which clock stamps the published audio. `None` uses [`Clock::Samples`] for a
	/// regular producer and [`Clock::Host`] for `publish_capture`.
	pub clock: Option<Clock>,
}

/// The clock an encode follows when it stamps the audio it publishes, set by [`Options::clock`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clock {
	/// Advance the timeline by the count of samples written, taking only the first frame's
	/// timestamp as its anchor. For audio that is not captured live, such as a decoded file, or
	/// whose source has no clock of its own to follow.
	#[default]
	Samples,
	/// Follow the host's clock, for a live capture device.
	///
	/// A device counts samples on a clock of its own, so a timeline advanced by the sample count
	/// alone drifts from audio and video stamped on the host's clock (0.36 s an hour at 100 ppm).
	/// Here each frame's timestamp is read as when its first sample was captured, and the encode
	/// resamples by up to 2000 ppm to stay on it, re-anchoring when the stamps jump further than
	/// that can follow. Write each frame stamped with the capture time of its first sample, on the
	/// same clock as the broadcast's video (map it through the catalog's
	/// [`clock`](moq_mux::catalog::Producer::clock)) and without smoothing it first.
	/// `publish_capture` (the `capture` feature) sets this.
	Host,
}

impl Default for Options {
	fn default() -> Self {
		Self {
			track: None,
			config: Config::default(),
			bandwidth: moq_net::bandwidth::Allocator::unlimited(),
			join: moq_mux::container::Join::DEFAULT,
			clock: None,
		}
	}
}

/// Encode raw PCM and publish it as a moq-mux audio track.
///
/// The input PCM layout is fixed at construction via [`Input`]; the codec
/// config via [`Options`]. Subsequent [`write`](Self::write) calls just pass a
/// [`Frame`]: payload bytes and a timestamp.
///
/// The catalog rendition is registered at construction (not on first write), so
/// a subscriber that opens the catalog before any frames arrive still sees the
/// track.
pub struct Producer {
	encoder: Encoder,
	bitrate: moq_net::bandwidth::Rate,
	input: Input,
	/// Converts the input layout to the codec's, when they differ.
	remix: Option<Remix>,
	resampler: Option<Resampler>,
	/// Steers the resampler onto the input's timestamps, for a capture whose device counts
	/// samples on a clock of its own.
	drift: Option<Drift>,
	track: Publish,
	/// The published track's demand and name, still watchable once a failure dropped the mux
	/// producer. The demand is weak, so it doesn't keep a failed track alive.
	demand: moq_net::track::Demand,
	name: String,
	pending: Vec<f32>,
	backlog: Backlog,
	active: bool,
	reset_pending: bool,
	/// Codec samples a group carries before the packet reaching it closes the group.
	group_samples: u64,
	/// Codec samples in the open group.
	grouped: u64,
	/// Samples emitted since the current anchor (reset by [`reanchor`](Self::reanchor)).
	frames_produced: u64,
	/// Stamps of the frames the codec has been given but has not yet returned a packet for,
	/// oldest first: it returns one packet per frame in order, however late.
	in_flight: VecDeque<Stamp>,
	/// Taken from the first frame after each (re)start. `None` until the first write so the
	/// next frame re-anchors to its timestamp.
	anchor: Option<Anchor>,
	/// Where the latest stamped packet ends, in microseconds: the next timeline's packets start no
	/// earlier, since group starts strictly increase.
	stamped: u64,
	/// Where the newest published packet ends: the open group's end when encoding stops, since
	/// frames stamped since may still wait in the backlog or the codec. `None` until one is.
	published: Option<Timestamp>,
	/// An encoder reset that still needs a marker group before its next packet.
	pending_discontinuity: bool,
	/// Whether no packet has been published since the last marker group, or the track began, so a
	/// break needs no marker of its own.
	decoder_boundary: bool,
	/// How the encoder classified the packet it coded most recently: [`Activity::Dtx`] exactly while
	/// a voice encode is silent.
	activity: Activity,
	/// Whether a voice encode declared the end of speech, and drops packets until it resumes.
	silent: bool,
	/// Where a capture publication counts what this encode writes and discards.
	recording: Recording,
}

/// Counts a capture publication's packets and discarded input as they happen, so its stats never
/// lag a write. Records nothing for an encode no capture publishes.
#[derive(Default)]
struct Recording {
	#[cfg(feature = "capture")]
	stats: Option<kio::Producer<super::Stats>>,
}

impl Recording {
	/// Count a packet of `bytes` stamped `timestamp`, just written to the track.
	#[cfg_attr(
		not(feature = "capture"),
		expect(unused_variables, reason = "only a capture publication records")
	)]
	fn wrote(&self, bytes: usize, timestamp: Timestamp) {
		#[cfg(feature = "capture")]
		if let Some(stats) = &self.stats
			&& let Ok(mut stats) = stats.write()
		{
			stats.frames += 1;
			stats.bytes += bytes as u64;
			stats.last_write = Some(super::PacketWrite {
				timestamp,
				wall: kio::clock::wall(),
			});
		}
	}

	/// Count `samples` interleaved input samples discarded before encoding.
	#[cfg_attr(
		not(feature = "capture"),
		expect(unused_variables, reason = "only a capture publication records")
	)]
	fn discarded(&self, samples: u64) {
		#[cfg(feature = "capture")]
		if samples > 0
			&& let Some(stats) = &self.stats
			&& let Ok(mut stats) = stats.write()
		{
			stats.dropped_samples += samples;
		}
	}
}

type Mux = moq_mux::container::Producer<moq_mux::container::legacy::Wire, hang::catalog::AudioConfig>;

/// Where a producer publishes: its mux producer, until a publish fails after the codec advanced
/// past its packet.
enum Publish {
	Live(Box<Mux>),
	/// The mux producer was dropped unfinished, which released the catalog rendition: every later
	/// call reports the cause rather than stamping what follows.
	Failed(Error),
}

impl Publish {
	/// The mux producer, or the cause of the failure that dropped it.
	fn live(&mut self) -> Result<&mut Mux, Error> {
		match self {
			Self::Live(track) => Ok(track.as_mut()),
			Self::Failed(err) => Err(err.clone()),
		}
	}
}

/// Where a timeline begins: emitted PTS = `at + frames_produced / codec_rate`.
#[derive(Clone, Copy, Debug)]
struct Anchor {
	/// The first frame's timestamp in microseconds, raised so the codec priming folded below it
	/// starts no earlier than where the packets stamped before this timeline end.
	at: u64,
	/// `at` less the part of that raise that only makes room for the priming, where a capture
	/// steers the first frame to: the room is a fixed offset the device's clock has no part in,
	/// so steering it out would read as drift and wind a false rate into the loop.
	clock: u64,
}

struct Terminal {
	packets: Vec<Encoded>,
	end: Timestamp,
	start: Timestamp,
	frame_size: usize,
	codec_rate: u32,
}

/// A published track and its catalog rendition, waiting for [`encode`](Self::encode) to spend it
/// on an encoder.
struct Reserved {
	track: moq_mux::container::Producer<moq_mux::container::legacy::Wire, hang::catalog::AudioConfig>,
}

impl Reserved {
	/// Publish on the track `create` makes from the catalog's info, registering the rendition
	/// `registered` describes.
	fn new<E: CatalogExt>(
		catalog: moq_mux::catalog::Producer<E>,
		registered: &Registered,
		create: impl FnOnce(moq_net::track::Info) -> Result<moq_net::track::Producer, Error>,
	) -> Result<Self, Error> {
		// The catalog's info carries the microsecond timescale audio hang frames stamp, so
		// Lite05 subscribers know what scale to expect and the model layer accepts
		// Frame::timestamp on append, plus whatever max age the catalog declared.
		let track = create(catalog.track_info(hang::catalog::PRIORITY.audio))?;
		// Registered with its longest group, so a broadcast whose tracks all know theirs declares
		// `sync.interval` in its first catalog rather than waiting for this track to write a window,
		// which on-demand audio never does without a viewer. A rendition the catalog refuses drops
		// the track unfinished.
		let mut track = catalog.reserve().with_interval(registered.interval).audio(
			track,
			moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
			None,
		)?;
		track.set(registered.config.clone())?;
		Ok(Self { track })
	}
}

impl Registered {
	/// Build the encoder for `input` and the rendition describing it, before any track exists,
	/// so a layout the codec rejects fails before a request is accepted or a track created. A
	/// [`Clock::Host`] encode always resamples, so its ratio can follow the input's timestamps.
	fn new(input: Input, options: &Options) -> Result<Self, Error> {
		let clock = options.clock.unwrap_or_default();
		let drift = (clock == Clock::Host).then(Drift::new);
		if options.join.is_zero() {
			return Err(Error::Unsupported("a join of zero opens no group".to_owned()));
		}
		let remix = (input.layout != options.config.layout)
			.then(|| Remix::new(input.layout, options.config.layout))
			.transpose()?;
		let encoder = Encoder::new(&options.config)?;

		let resampler = if drift.is_some() {
			Some(Resampler::adjustable(
				input.sample_rate,
				encoder.codec_rate(),
				encoder.codec_channels(),
			)?)
		} else if input.sample_rate == encoder.codec_rate() {
			None
		} else {
			// Use microsecond precision so 2.5 ms frame_duration (supported by
			// libopus) doesn't truncate to 2 ms.
			let chunk_frames =
				((input.sample_rate as u128 * encoder.config().frame_duration.as_micros()) / 1_000_000) as usize;
			Some(Resampler::new(
				input.sample_rate,
				encoder.codec_rate(),
				encoder.codec_channels(),
				chunk_frames,
			)?)
		};

		let mut catalog = encoder.catalog();
		// A resampler holds input past the frame it completes, so its frames trail by more than their
		// own duration: declare no delay rather than the encoder's zero.
		if resampler.is_some() {
			catalog.delay = None;
		}

		let group_samples = options.join.as_nanos() * u128::from(encoder.codec_rate());
		let group_samples = u64::try_from(group_samples.div_ceil(1_000_000_000)).unwrap_or(u64::MAX);
		// The packet reaching `group_samples` closes the group, so the longest is that many whole packets.
		let frame_size = encoder.frame_size() as u128;
		let longest = u128::from(group_samples).div_ceil(frame_size) * frame_size;
		let nanos = (longest * 1_000_000_000).div_ceil(u128::from(encoder.codec_rate()));
		let interval = std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));

		Ok(Self {
			encoder,
			input,
			remix,
			resampler,
			drift,
			group_samples,
			interval,
			config: catalog,
		})
	}
}

impl Reserved {
	/// Spend the reservation on a registered encoder, publishing through the track.
	fn encode(self, registered: Registered) -> Producer {
		let history = self.track.track().info().max_age.unwrap_or(hang::container::MAX_AGE);
		let bitrate = registered.encoder.bitrate();
		self.track.report_bitrate(bitrate);

		Producer {
			backlog: Backlog::new(
				history,
				registered.encoder.frame_size(),
				registered.encoder.codec_rate(),
			),
			active: true,
			reset_pending: false,
			bitrate,
			encoder: registered.encoder,
			input: registered.input,
			remix: registered.remix,
			resampler: registered.resampler,
			drift: registered.drift,
			demand: self.track.demand(),
			name: self.track.name().to_string(),
			track: Publish::Live(Box::new(self.track)),
			pending: Vec::new(),
			group_samples: registered.group_samples,
			grouped: 0,
			frames_produced: 0,
			in_flight: VecDeque::new(),
			anchor: None,
			stamped: 0,
			published: None,
			pending_discontinuity: false,
			decoder_boundary: true,
			activity: Activity::Active,
			silent: false,
			recording: Recording::default(),
		}
	}
}

/// Accept `request` with `info`, failing if that ended the track, as a renewal with another
/// info does, so nothing registers a rendition for a track that will never carry frames.
fn accepted(
	request: moq_net::track::Request,
	info: moq_net::track::Info,
) -> Result<moq_net::track::Producer, moq_net::Error> {
	let track = request.accept(info);
	match track.poll_closed(&kio::Waiter::noop()) {
		std::task::Poll::Ready(Err(err)) => Err(err),
		_ => Ok(track),
	}
}

/// An encoder built for its input, with the rendition describing it, waiting for a track.
///
/// Built before the track, so [`Reserved::encode`] takes no fallible step and cannot strand the
/// track it consumes.
struct Registered {
	encoder: Encoder,
	input: Input,
	remix: Option<Remix>,
	resampler: Option<Resampler>,
	drift: Option<Drift>,
	group_samples: u64,
	/// The longest group [`group_samples`](Self::group_samples) cuts: the whole packets that reach
	/// it, which the catalog's `sync.interval` covers.
	interval: std::time::Duration,
	config: hang::catalog::AudioConfig,
}

/// An encoder opened for a track not yet published: the fallible codec half of
/// [`Producer::new`].
///
/// Opening a codec can take long enough that a caller serializing its publishes behind a lock
/// should not hold it meanwhile. Open here first, then [`publish`](Self::publish) or serve a
/// [`requested`](Self::requested) track under the lock; neither opens a codec.
pub struct Opened {
	registered: Registered,
	track: Option<String>,
	codec: super::Codec,
}

impl Opened {
	/// Open the encoder for `input` that `options` describe. A layout or config the codec
	/// rejects fails here, before any track exists.
	pub fn new(input: Input, options: &Options) -> Result<Self, Error> {
		Ok(Self {
			registered: Registered::new(input, options)?,
			track: options.track.clone(),
			codec: options.config.codec,
		})
	}

	/// Publish a track for the encoder in `broadcast`, registering its rendition in `catalog`
	/// immediately, as [`Producer::new`] does.
	pub fn publish<E: CatalogExt>(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer<E>,
	) -> Result<Producer, Error> {
		let Self {
			registered,
			track,
			codec,
		} = self;
		let reserved = Reserved::new(catalog, &registered, |info| match track {
			Some(name) => Ok(broadcast
				.create_track(name.clone(), info)
				.ok_or(hang::Error::Duplicate(name))?),
			// Mirrors the video side, which derives a unique name from the codec rather than
			// making every caller invent one.
			None => Ok(broadcast.unique_track(&format!(".{codec}"), info)),
		})?;
		Ok(reserved.encode(registered))
	}

	/// Publish the encoder on the track a subscriber's `request` asks for, as
	/// [`Producer::requested`] does, which documents what is checked and how a failure answers the
	/// request.
	pub fn requested<E: CatalogExt>(
		self,
		request: moq_net::track::Request,
		catalog: moq_mux::catalog::Producer<E>,
	) -> Result<Producer, Error> {
		let mut request = Some(request);
		let claims = catalog.clone();
		let published = match self.track {
			Some(_) => Err(Error::Unsupported("a requested track is already named".to_owned())),
			None => Reserved::new(catalog, &self.registered, |info| {
				let name = request.as_ref().expect("accepted once").name();
				if claims.is_claimed::<hang::catalog::AudioConfig>(name) {
					return Err(hang::Error::Duplicate(name.to_owned()).into());
				}
				Ok(accepted(request.take().expect("accepted once"), info)?)
			})
			.map(|reserved| reserved.encode(self.registered)),
		};
		// Not accepted: the subscribers waiting on it learn it won't be served. `NotFound`, not
		// `Unsupported`, which moq-lite sends as a retryable `Internal`, so a relay would ask again.
		if let (Err(_), Some(request)) = (&published, request) {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		}
		published
	}
}

impl Producer {
	/// Publish a track encoding `input` into `broadcast`, registering its
	/// rendition in `catalog` immediately. [`Opened`] splits the codec open from the publish.
	pub fn new<E: CatalogExt>(
		broadcast: &moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer<E>,
		input: Input,
		options: &Options,
	) -> Result<Self, Error> {
		Opened::new(input, options)?.publish(broadcast, catalog)
	}

	/// Publish a track encoding `input` on the track a subscriber's `request` asks for,
	/// registering its rendition in `catalog` immediately, as [`new`](Self::new) does.
	///
	/// This is how an on-demand publisher serves a track asked for again after its last producer
	/// dropped while read: serve it with the options it was first published with. Its readers
	/// hold the track info they set, so options that change it end the track with
	/// [`MalformedTrack`](moq_net::Error::MalformedTrack) and fail here. Nothing checks the rest: its
	/// readers also decode with the codec settings they were first given, so keep those too. The
	/// request names the track, so [`Options::track`] must be `None`. The encoder and catalog name
	/// are checked before the request is accepted, and a failure there rejects it with
	/// [`NotFound`](moq_net::StreamError::NotFound); a failure after, such as the track info
	/// changing, drops the accepted track unfinished.
	pub fn requested<E: CatalogExt>(
		request: moq_net::track::Request,
		catalog: moq_mux::catalog::Producer<E>,
		input: Input,
		options: &Options,
	) -> Result<Self, Error> {
		// Checked before the codec opens, which would be wasted.
		let opened = match options.track {
			Some(_) => Err(Error::Unsupported("a requested track is already named".to_owned())),
			None => Opened::new(input, options),
		};
		match opened {
			Ok(opened) => opened.requested(request, catalog),
			Err(err) => {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
				Err(err)
			}
		}
	}

	/// The cause of an earlier publish failure, which dropped the track.
	fn check(&self) -> Result<(), Error> {
		match &self.track {
			Publish::Live(_) => Ok(()),
			Publish::Failed(err) => Err(err.clone()),
		}
	}

	/// Drop the track unfinished and release its catalog rendition, so subscribers stop waiting
	/// on it while this producer is still held, keeping `cause` for every later call. The open
	/// group is cut first, so a local reader already draining gets every packet published before
	/// the failure.
	fn fail_track(&mut self, cause: Error) {
		if let Publish::Live(mut track) = std::mem::replace(&mut self.track, Publish::Failed(cause)) {
			let _ = track.cut(None);
		}
	}

	/// The name of the published track, which is [`Options::track`] resolved.
	pub fn track_name(&self) -> &str {
		&self.name
	}

	/// A watch-only handle to the track's subscriber demand, created eagerly so
	/// subscription state is observable before any frames arrive. Watch it via
	/// [`wanted`](moq_net::track::Demand::wanted) / [`wanted_changed`](moq_net::track::Demand::wanted_changed).
	pub fn demand(&self) -> moq_net::track::Demand {
		self.demand.clone()
	}

	/// The published track, or the cause of the failure that dropped it.
	#[cfg(any(feature = "capture", test))]
	pub(crate) fn track(&self) -> Result<&moq_net::track::Producer, Error> {
		match &self.track {
			Publish::Live(track) => Ok(track.track()),
			Publish::Failed(err) => Err(err.clone()),
		}
	}

	/// Whether a [`Kind::Voice`](super::Kind::Voice) encode is sending its talker, or
	/// withholding the silence it is in.
	///
	/// A local "am I talking" indicator without running a second voice detector
	/// over the microphone. It reads [`Activity::Dtx`] from the end of speech the
	/// track declared until speech resumes, and [`Activity::Active`] otherwise,
	/// including for every other kind.
	pub fn activity(&self) -> Activity {
		self.activity
	}

	/// Current encoder target bitrate.
	pub fn bitrate(&self) -> moq_net::bandwidth::Rate {
		self.bitrate
	}

	/// Retune the live encoder to `bitrate`.
	pub fn set_bitrate(&mut self, bitrate: moq_net::bandwidth::Rate) -> Result<(), Error> {
		self.check()?;
		let encoder = &mut self.encoder;
		let previous = encoder.bitrate();
		encoder.set_bitrate(bitrate)?;
		// Advertise the configured target in place.
		let advertised = self.track.live()?.modify().and_then(|mut config| {
			config.bitrate = Some(encoder.bitrate().as_bps());
			config.commit()
		});
		if let Err(err) = advertised {
			// Keep the encoder on what the catalog still advertises. It accepted that rate before,
			// so the publish error is the one to report.
			let _ = encoder.set_bitrate(previous);
			return Err(err.into());
		}
		self.report_bitrate()
	}

	/// Apply a capture grant without editing the advertised ceiling.
	#[cfg(feature = "capture")]
	pub(super) fn adapt_bitrate(&mut self, bitrate: moq_net::bandwidth::Rate) -> Result<(), Error> {
		self.check()?;
		self.encoder.set_bitrate(bitrate)?;
		self.report_bitrate()
	}

	fn report_bitrate(&mut self) -> Result<(), Error> {
		self.bitrate = self.encoder.bitrate();
		self.track.live()?.report_bitrate(self.bitrate);
		Ok(())
	}

	/// Re-anchor the timeline to the next frame's timestamp, dropping any
	/// partial input frame. Call this when resuming after an idle gap (e.g. a
	/// released-then-reopened microphone) so the gap appears in the PTS and
	/// audio stays aligned with a wall-clock video track, rather than the gap
	/// being compressed out by the running sample count ([`Clock::Samples`]) or
	/// left to the [`Clock::Host`] steering to notice a second later. If the codec had
	/// started, a marker group is published before the next packet so
	/// subscribers jump the playhead.
	///
	/// This is for a gap the caller learns of only once audio returns, such as
	/// a device stall: until then subscribers see an undeclared stall. A stop
	/// known as it happens, such as a mute, takes
	/// [`discontinuity`](Self::discontinuity) instead, which needs no
	/// `reanchor` after it.
	pub fn reanchor(&mut self) {
		if self.encoder.started() || !self.backlog.is_empty() {
			self.pending_discontinuity = true;
		}
		self.reset_state();
	}

	/// Count packets, their latest write, and discarded input into `stats` from now on.
	#[cfg(feature = "capture")]
	pub(super) fn record(&mut self, stats: kio::Producer<super::Stats>) {
		self.recording.stats = Some(stats);
	}

	#[cfg(feature = "capture")]
	pub(super) fn report_capture_loss(&self, samples: u64, remainder: &mut u128) {
		// Convert interleaved input samples to codec packets, carrying fractional packets
		// across gaps even when the encoder resamples.
		let denominator = u128::from(self.input.sample_rate)
			* u128::from(self.input.layout.channels())
			* self.encoder.frame_size() as u128;
		let scaled = u128::from(samples) * u128::from(self.encoder.codec_rate()) + *remainder;
		if let Publish::Live(track) = &self.track {
			track.report_skipped((scaled / denominator) as u64);
		}
		*remainder = scaled % denominator;
	}

	fn reset_state(&mut self) {
		self.anchor = None;
		self.activity = Activity::Active;
		self.frames_produced = 0;
		self.pending.clear();
		self.reset_pending = true;
		if self.backlog.is_empty() {
			self.encoder.reset();
			self.in_flight.clear();
		}
		// The resampler holds samples of its own, plus filter state primed by them.
		// Left alone, `finish` would flush that pre-reset audio onto the track
		// (stamped at an anchor that no longer exists), and the next write would run
		// the new audio through a filter still ringing with the old.
		if let Some(resampler) = self.resampler.as_mut() {
			resampler.reset();
		}
		if let Some(drift) = self.drift.as_mut() {
			drift.restart();
		}
	}

	/// [`reanchor`](Self::reanchor) after a gap, counting the input it discards as lost: what the
	/// resampler and partial frame hold, which no codec frame took.
	#[cfg(feature = "capture")]
	pub(super) fn reanchor_lost(&mut self) {
		self.recording.discarded(self.held_input());
		self.reanchor();
	}

	/// Interleaved input samples given since the last reset that no codec frame took, filter delay
	/// included, in the input's rate and layout.
	fn held_input(&self) -> u64 {
		// Codec frames everything written maps to, less those already stamped.
		let held = match &self.resampler {
			Some(resampler) => (resampler.position() - self.frames_produced as f64).max(0.0),
			None => (self.pending.len() / self.encoder.codec_channels() as usize) as f64,
		};
		let input = held * f64::from(self.input.sample_rate) / f64::from(self.encoder.codec_rate());
		input.round() as u64 * u64::from(self.input.layout.channels())
	}

	/// Push one [`Frame`] of PCM in the layout declared by [`Input`]. Encodes and
	/// publishes as many packets as the input contains; any partial trailing
	/// frame is carried to the next call.
	///
	/// The first frame after construction (or [`reanchor`](Self::reanchor))
	/// anchors the timeline: its timestamp becomes the anchor. With
	/// [`Clock::Samples`], emitted PTS then advances purely by the running sample
	/// count, so subsequent frames' timestamps are ignored, an idle gap is only
	/// reflected in the PTS if you call [`reanchor`](Self::reanchor) on resume
	/// (which re-anchors from the next frame's wall-clock stamp), and writing
	/// straight across a gap without resetting compresses it out. With
	/// [`Clock::Host`], every frame's timestamp steers the timeline, which
	/// re-anchors itself on a gap it was not told of, but only after a full second
	/// of input stays over 100 ms off, and drops input stamped behind audio already
	/// published. Call [`reanchor`](Self::reanchor) before the first buffer after a
	/// gap you know of, as `publish_capture` does, rather than rely on that.
	/// A timeline only moves forward, so an anchor whose packets, codec priming
	/// included, would start before where the packets already stamped end is
	/// raised until they start there.
	///
	/// [`Frame::activity`] is ignored: the encoder classifies what it actually
	/// produced, which [`activity`](Self::activity) reports.
	pub fn write(&mut self, frame: &Frame) -> Result<(), Error> {
		self.check()?;
		let timestamp_us = (frame.timestamp.as_micros().ok())
			.and_then(|micros| u64::try_from(micros).ok())
			.ok_or_else(|| {
				Error::Unsupported(format!(
					"frame timestamp {:?} is unscaled or out of range",
					frame.timestamp
				))
			})?;
		if let Some(anchor) = self.anchor
			&& !self.steer(anchor, frame)?
		{
			return Ok(());
		}
		let anchor = match self.anchor {
			Some(anchor) => anchor,
			None => *self.anchor.insert(self.anchor_at(timestamp_us)),
		};

		let input = &self.input;
		let (format, channels) = (input.format, input.layout.channels());
		let pcm = format.as_interleaved_f32(frame.data.as_ref(), channels)?;
		let pcm = match &self.remix {
			Some(remix) => remix.process(&pcm),
			None => pcm.into_owned(),
		};
		let pcm: Vec<f32> = match self.resampler.as_mut() {
			Some(r) => r.process(&pcm, frame.timestamp)?,
			None => pcm,
		};

		self.pending.extend(pcm);

		self.publish_full_frames(anchor)
	}

	/// Steer a capture's resampler so `frame`'s first sample is stamped when it was captured, past
	/// any room the anchor made for the codec priming, or re-anchor on it when the stamps jumped
	/// further than a ratio can follow. False for a frame to drop, whose time the published audio
	/// already covers.
	fn steer(&mut self, anchor: Anchor, frame: &Frame) -> Result<bool, Error> {
		let (Some(drift), Some(resampler)) = (self.drift.as_mut(), self.resampler.as_mut()) else {
			return Ok(true);
		};
		let channels = self.input.layout.channels() as usize;
		let bytes = self.input.format.bytes_per_sample() * channels;
		let frames = (frame.data.len() / bytes.max(1)) as u64;
		let duration = std::time::Duration::from_micros(frames * 1_000_000 / u64::from(self.input.sample_rate));
		let codec_rate = f64::from(self.encoder.codec_rate());
		let offset = (resampler.position() * 1e6 / codec_rate).round() as u64;
		let pts = Timestamp::from_micros(anchor.clock.saturating_add(offset))?;
		match drift.observe(frame.timestamp, pts, duration) {
			Steer::Hold => {}
			Steer::Ratio(relative) => resampler.adjust(relative)?,
			Steer::Resync => {
				self.recording.discarded(self.held_input());
				self.reanchor();
			}
			Steer::Drop => {
				self.recording.discarded(frames * channels as u64);
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// Encode and publish every full frame in `pending`, keeping any partial
	/// trailing frame for the next call.
	///
	/// Frames are read in place and the remainder moves to the front once, so a
	/// large batch costs linear rather than quadratic copying.
	fn publish_full_frames(&mut self, anchor: Anchor) -> Result<(), Error> {
		let frame_samples = self.encoder.frame_size() * self.encoder.codec_channels() as usize;
		// Taken so each frame can be borrowed while `self` encodes it; restored below on every path.
		let mut pending = std::mem::take(&mut self.pending);
		let mut consumed = 0;
		let mut result = Ok(());
		while result.is_ok() && pending.len() - consumed >= frame_samples {
			let frame = &pending[consumed..consumed + frame_samples];
			// A frame that fails is consumed too, so it is never encoded twice.
			consumed += frame_samples;
			result = self.publish_frame(anchor, frame);
		}
		pending.drain(..consumed);
		self.pending = pending;
		result
	}

	/// Stamp one codec frame, then encode it now or keep it in the backlog.
	fn publish_frame(&mut self, anchor: Anchor, samples: &[f32]) -> Result<(), Error> {
		let stamp = self.stamp(anchor)?;
		let end = self.input_end(anchor, self.frames_produced)?;
		let reset = std::mem::take(&mut self.reset_pending);
		let discontinuity = std::mem::take(&mut self.pending_discontinuity);
		if self.active && self.backlog.is_empty() {
			return self.encode_frame(samples, stamp, reset, discontinuity, false);
		}
		// Only a frame that waits needs its own copy.
		self.backlog.push(Raw {
			samples: samples.to_vec(),
			stamp,
			end,
			reset,
			discontinuity,
			ends: false,
		});
		Ok(())
	}

	/// Stamp the next codec frame on `anchor`, and count it produced.
	fn stamp(&mut self, anchor: Anchor) -> Result<Stamp, Error> {
		let (delay, codec_rate) = (self.encoder.unsignaled_delay(), self.encoder.codec_rate());
		let start = Self::timestamp(anchor, self.frames_produced, delay, codec_rate)?;
		self.frames_produced += self.encoder.frame_size() as u64;
		let end = Self::timestamp(anchor, self.frames_produced, delay, codec_rate)?;
		self.stamped = end.as_micros()? as u64;
		Ok(Stamp { start, end })
	}

	/// Encode and publish one codec frame. `ends` declares a break right after it, for a retained
	/// frame that was the last before a [`discontinuity`](Self::discontinuity).
	fn encode_frame(
		&mut self,
		samples: &[f32],
		stamp: Stamp,
		reset: bool,
		discontinuity: bool,
		ends: bool,
	) -> Result<(), Error> {
		self.check()?;
		// A break before anything was published, such as history expiring before the first
		// subscriber, has nothing to separate.
		if discontinuity && !self.decoder_boundary {
			self.track.live()?.discontinuity()?;
			self.decoder_boundary = true;
		}
		let encoder = &mut self.encoder;
		if reset {
			encoder.reset();
			self.in_flight.clear();
		}
		if let Err(err) = encoder.encode(samples) {
			// The encoder restarted, dropping the packets these stamps were held for, and its
			// next packet starts a new stream a decoder must not run on into.
			self.in_flight.clear();
			self.pending_discontinuity = true;
			return Err(err);
		}
		self.publish_ready(Some(stamp))?;
		if ends && !self.decoder_boundary {
			self.end_published()?;
		}
		Ok(())
	}

	/// Declare a break after the newest published packet, bounding its group there first, as a
	/// voice encode's pause does, so the marker follows a group of known span.
	/// A group ending in priming has no span to bound, so the marker closes it as it stands.
	fn end_published(&mut self) -> Result<(), Error> {
		let track = self.track.live()?;
		if !track.needs_keyframe()
			&& let Some(end) = self.published
		{
			track.cut(Some(end))?;
		}
		track.discontinuity()?;
		self.decoder_boundary = true;
		Ok(())
	}

	/// Publish every packet the codec has ready, each stamped with the frame it pairs with:
	/// the oldest held stamp, then `submitted`, the frame just encoded, which is queued only
	/// when the codec holds its packet, so a codec that holds nothing never fills the queue.
	fn publish_ready(&mut self, mut submitted: Option<Stamp>) -> Result<(), Error> {
		while let Some(packet) = self.encoder.receive()? {
			let Some(stamp) = self.in_flight.pop_front().or_else(|| submitted.take()) else {
				return Err(Error::Codec(format!(
					"{} returned more packets than it was given frames",
					self.encoder.name()
				)));
			};
			// The codec and its timestamp queue already advanced past this packet, so no later
			// write could stamp what follows: end the producer with the cause.
			if let Err(err) = self.publish_gated(packet, stamp) {
				self.fail_track(err.clone());
				return Err(err);
			}
		}
		self.in_flight.extend(submitted);
		Ok(())
	}

	/// Capture controls encoding independently of keeping its input open.
	#[cfg(any(feature = "capture", test))]
	pub(crate) fn set_active(&mut self, active: bool, now: Timestamp) -> Result<(), Error> {
		self.backlog.expire(now);
		// Replayed groups land as fresh arrivals, so only this cut keeps a rejoining live
		// subscriber from receiving all the retained audio before the live edge.
		if active
			&& let Publish::Live(track) = &self.track
			&& let Some(budget) = track.subscription().and_then(|sub| replay_budget(&sub))
		{
			self.backlog.expire_within(now, budget);
		}
		// Live input completes the partial frame within one codec frame, so only idle refreshes expire it.
		if !active {
			self.expire_partial(now)?;
		}
		if self.backlog.take_evicted() {
			self.reset_pending = true;
			self.pending_discontinuity = true;
		}
		// The frame that carried a break expired, yet the audio already replayed ahead of it still
		// ends there: declare it now, since a muted capture writes nothing that would.
		if self.backlog.take_ended() && !self.decoder_boundary {
			self.end_published()?;
		}
		// Nothing reads on, so the open group ends where its last packet does: a reader of it,
		// such as a fetch, finishes while the audio is retained. The epoch continues, so the
		// replay that follows opens the next group with no marker.
		if self.active
			&& !active
			&& !self.track.live()?.needs_keyframe()
			&& let Some(end) = self.published
		{
			self.track.live()?.cut(Some(end))?;
		}
		self.active = active;
		// One codec frame per turn lets capture keep draining while catching up.
		if active && let Some(raw) = self.backlog.pop() {
			self.track.live()?.history(raw.stamp.start);
			self.encode_frame(&raw.samples, raw.stamp, raw.reset, raw.discontinuity, raw.ends)?;
		}
		Ok(())
	}

	/// The partial codec frame and the resampler's tail follow the retained frames, so once those
	/// are gone they expire on the same window, rather than reaching the track stale when it finishes.
	#[cfg(any(feature = "capture", test))]
	fn expire_partial(&mut self, now: Timestamp) -> Result<(), Error> {
		let Some(anchor) = self.anchor else { return Ok(()) };
		if !self.backlog.is_empty() {
			return Ok(());
		}
		let channels = self.encoder.codec_channels() as usize;
		let frames = self.frames_produced + (self.pending.len() / channels) as u64;
		let end = self.input_end(anchor, frames)?;
		if self.backlog.expired(end, now) {
			self.reanchor();
		}
		Ok(())
	}

	#[cfg(any(feature = "capture", test))]
	pub(crate) fn backlog_ready(&self) -> bool {
		self.active && !self.backlog.is_empty()
	}

	#[cfg(any(feature = "capture", test))]
	pub(crate) fn backlog_deadline(&self) -> Option<std::time::Duration> {
		self.backlog.deadline()
	}

	/// A timeline whose first frame is stamped `timestamp_us`, or later where the codec priming
	/// folded before it would start below where the packets already stamped end (zero, or the
	/// previous timeline's end): group starts strictly increase, and priming squeezed onto one
	/// stamp would read as duplicates a decoder resets between. Shifting the whole timeline,
	/// terminal end included, keeps every packet its spacing.
	fn anchor_at(&self, timestamp_us: u64) -> Anchor {
		let delay = self.encoder.unsignaled_delay() as u64;
		let rate = u64::from(self.encoder.codec_rate());
		// Rounded up, as `timestamp` rounds the folded offset down.
		let priming_us = (delay * 1_000_000).div_ceil(rate);
		Anchor {
			at: timestamp_us.max(self.stamped.saturating_add(priming_us)),
			clock: timestamp_us.max(self.stamped),
		}
	}

	/// When the input `frames` samples past the anchor was captured, which retention ages from:
	/// the room the anchor made for codec priming holds no input, so it extends no retention.
	fn input_end(&self, anchor: Anchor, frames: u64) -> Result<Timestamp, Error> {
		let input = Anchor {
			at: anchor.clock,
			..anchor
		};
		Self::timestamp(input, frames, 0, self.encoder.codec_rate())
	}

	/// PTS of the frame `frames` samples past the anchor, stamped `delay` samples
	/// earlier to fold in codec priming the catalog can't signal.
	fn timestamp(anchor: Anchor, frames: u64, delay: usize, codec_rate: u32) -> Result<Timestamp, Error> {
		let frames = i128::from(frames) - delay as i128;
		let offset_us = (frames * 1_000_000).div_euclid(i128::from(codec_rate));
		let micros = i128::from(anchor.at) + offset_us;
		let micros = u64::try_from(micros).map_err(|_| moq_net::TimeOverflow)?;
		Ok(Timestamp::from_micros(micros)?)
	}

	/// Publish `encoded` unless a voice encode is silent, so a silent talker sends nothing.
	///
	/// libopus's discontinuous transmission decides what is silence: its first no-transmit packet
	/// declares the end of speech where that packet starts, as a mute's
	/// [`discontinuity`](Self::discontinuity) does, and the rest of the silence is dropped, its
	/// keep-alives included. The packet speech resumes with opens a new group on the same timeline.
	/// Only voice turns transmission off, so every other encode publishes everything.
	fn publish_gated(&mut self, encoded: Encoded, stamp: Stamp) -> Result<(), Error> {
		let silent = encoded.activity.is_dtx() || (self.silent && encoded.in_dtx);
		self.activity = match silent {
			true => Activity::Dtx,
			false => encoded.activity,
		};
		if !silent {
			self.silent = false;
			self.publish(encoded, stamp)?;
			self.decoder_boundary = false;
			return Ok(());
		}
		if !std::mem::replace(&mut self.silent, true) && !self.decoder_boundary {
			// Bound a group the join left open where speech ended, so the marker follows it.
			if !self.track.live()?.needs_keyframe() {
				self.track.live()?.cut(Some(stamp.start))?;
			}
			self.track.live()?.discontinuity()?;
			self.decoder_boundary = true;
		}
		Ok(())
	}

	fn publish(&mut self, encoded: Encoded, stamp: Stamp) -> Result<(), Error> {
		// Every packet decodes on its own, so a group may start at any of them: the first packet
		// after a cut opens one. Codecs recover independently after a dropped group.
		let keyframe = self.track.live()?.needs_keyframe();
		if keyframe {
			self.grouped = 0;
		}
		let bytes = encoded.payload.len();
		let mux_frame = MuxFrame::new(stamp.start, encoded.payload).with_keyframe(keyframe);
		self.track.live()?.write(mux_frame)?;
		self.recording.wrote(bytes, stamp.start);
		self.published = Some(stamp.end);
		self.grouped += self.encoder.frame_size() as u64;
		// Cut as soon as the group is long enough rather than when the next packet arrives, so
		// the relay sees it finish without waiting. The group ends whole where its last packet
		// ends, which is where the next one starts, so a reader can tell the group starting there
		// continues it.
		if self.grouped >= self.group_samples {
			self.track.live()?.cut(Some(stamp.end))?;
		}
		Ok(())
	}

	/// Publish terminal packets after an empty frame that carries their logical endpoint, returning
	/// where their group ends. They join the open group, since a subscriber with no delay budget
	/// drops an unfinished group once a newer one arrives; with none open they start their own.
	fn publish_terminal(
		track: &mut moq_mux::container::Producer<moq_mux::container::legacy::Wire, hang::catalog::AudioConfig>,
		recording: &Recording,
		terminal: Terminal,
	) -> Result<Timestamp, Error> {
		let keyframe = track.needs_keyframe();
		track.write(MuxFrame::new(terminal.end, Bytes::new()).with_keyframe(keyframe))?;

		// The group ends where the source does, unless the padding the codec needs to finish it
		// starts past that: a group never ends below a frame of its own.
		let mut end = terminal.end;
		for (index, packet) in terminal.packets.into_iter().enumerate() {
			let offset = Timestamp::from_scale((index * terminal.frame_size) as u64, terminal.codec_rate as u64)?
				.convert(terminal.start.scale().ok_or(moq_net::TimeOverflow)?)?;

			let timestamp = terminal.start.checked_add(offset)?;
			let bytes = packet.payload.len();
			track.write(MuxFrame::new(timestamp, packet.payload))?;
			recording.wrote(bytes, timestamp);
			if timestamp > end {
				end = timestamp;
			}
		}

		track.cut(Some(end))?;
		Ok(end)
	}

	/// Publish every sample written so far, mark a break in the published timeline, and reset
	/// codec state, keeping the track open.
	///
	/// Call this when the source stops rather than merely gapping between packets: a clip
	/// ending while the source stays live, going idle, switching source, or anything else that
	/// resumes on a new anchor. The partial frame, resampler, and codec lookahead are flushed
	/// as [`finish`](Self::finish) flushes them, so the end of the audio is heard, and the next
	/// frame sets a fresh anchor no earlier than where the flushed audio ends. A capture that
	/// still retains audio for a later subscriber drops its unencoded partial frame instead. See
	/// [`Producer::discontinuity`](moq_mux::container::Producer::discontinuity). A flush that
	/// fails ends the track with its cause, as a failed [`finish`](Self::finish) does.
	///
	/// Unlike [`reanchor`](Self::reanchor), the marker closes the open group where its last
	/// packet ends, so subscribers hear the silence as declared from its start: the decoder
	/// reports it as [`Read::End`](crate::decode::Read::End), and a player fills it with
	/// comfort noise rather than counting a gap. The marker goes out now unless the producer
	/// still retains audio for a later subscriber, as a capture encode's does: it then follows
	/// the newest retained frame out, once that is replayed, or at the next refresh after it
	/// expires unpublished, so a subscriber reading the replay hears the audio before the end.
	pub fn discontinuity(&mut self) -> Result<(), Error> {
		self.check()?;
		// Retained capture audio is not encoded yet, and an inactive capture retains what it
		// encodes next, so the partial frame can't go out ahead of either; it drops with the rest
		// of the epoch's input.
		if self.active
			&& self.backlog.is_empty()
			&& let Err(cause) = self.flush_held()
		{
			// The codec already moved past what failed to publish, so nothing could follow it.
			self.fail_track(cause.clone());
			return Err(cause);
		}
		// Only a capture retains audio for a later subscriber, which comes before the break: the
		// retained frames are kept, and the marker follows the newest of them out, once it is
		// replayed or at the next refresh after it expires unpublished.
		if !self.backlog.end() {
			// A marker already ends what was published, such as a voice encode's pause.
			if !self.decoder_boundary {
				self.end_published()?;
			}
			self.decoder_boundary = true;
		}
		self.pending_discontinuity = false;
		self.reset_state();
		Ok(())
	}

	/// Flush pending samples, resampler output, and codec lookahead, then finalize
	/// the track.
	///
	/// Consumes the producer, releasing the codec and input scratch. The returned [`Finished`]
	/// keeps the track and its catalog rendition published. A finish that fails drops the track
	/// unfinished instead.
	pub fn finish(mut self) -> Result<Finished, Error> {
		if let Err(cause) = self.check().and_then(|()| self.drain()) {
			// Subscribers get an error rather than an end that would claim the source was published
			// whole.
			self.fail_track(cause.clone());
			return Err(cause);
		}
		match self.track {
			Publish::Live(track) => Ok(Finished {
				track: (*track).finish()?,
			}),
			Publish::Failed(err) => Err(err),
		}
	}

	/// Publish everything the codec, resampler, and backlog still hold.
	fn drain(&mut self) -> Result<(), Error> {
		// Preserve the final retained history after capture ends, even without live demand.
		self.active = true;
		while let Some(raw) = self.backlog.pop() {
			self.track.live()?.history(raw.stamp.start);
			self.encode_frame(&raw.samples, raw.stamp, raw.reset, raw.discontinuity, raw.ends)?;
		}
		self.flush_held()
	}

	/// Publish what the codec, resampler, and partial frame still hold, ending the epoch on the
	/// encoder's terminal drain. Every retained frame must already be encoded.
	fn flush_held(&mut self) -> Result<(), Error> {
		if self.reset_pending {
			self.encoder.reset();
			self.in_flight.clear();
		}
		// Whatever the resampler still holds belongs to this epoch: its last partial
		// chunk, plus the audio its filter is running behind on. Dropping it here
		// would end the epoch before its source did.
		if let Some(resampler) = self.resampler.as_mut() {
			self.pending.extend(resampler.drain()?);
		}

		// The drained resampler tail can span multiple frames. Publish those first
		// so only the final partial frame reaches the encoder's terminal drain.
		// Nothing written since a reanchor: whatever is left continues where the stamps end.
		let anchor = self.anchor.unwrap_or_else(|| self.anchor_at(self.stamped));
		self.publish_full_frames(anchor)?;
		let frame_size = self.encoder.frame_size();
		let codec_rate = self.encoder.codec_rate();
		let channels = self.encoder.codec_channels() as usize;
		let source_frames = self.pending.len() / channels;
		let delay = self.encoder.unsignaled_delay();
		let start = Self::timestamp(anchor, self.frames_produced, delay, codec_rate)?;
		// The source ends where it ends: priming only moves the packets carrying it.
		let end = Self::timestamp(anchor, self.frames_produced + source_frames as u64, 0, codec_rate)?;
		// One drain on the running codec, so the input its lookahead still holds comes out in the
		// terminal packets rather than being cut off at a flush, and the tail joins the codec stream
		// the full frames are in: a codec whose flush restarts its stream (Media Foundation) would
		// otherwise code it as a fresh stream's first frame, which the decoder, reading on without a
		// reset, overlaps wrongly with the frame before.
		let finish = self.encoder.drain(&self.pending)?;
		let discard_padding = finish.discard_padding();
		let mut packets = finish.into_packets();

		// What the codec still held came from full frames, so it goes out first at their stamps,
		// leaving the rest to start where the source's partial tail does.
		if packets.len() < self.in_flight.len() {
			return Err(Error::Codec(format!(
				"{} kept {} packet(s) past its drain",
				self.encoder.name(),
				self.in_flight.len() - packets.len()
			)));
		}
		let tail = packets.split_off(self.in_flight.len());
		for (packet, stamp) in packets.into_iter().zip(std::mem::take(&mut self.in_flight)) {
			if let Err(err) = self.publish_gated(packet, stamp) {
				self.fail_track(err.clone());
				return Err(err);
			}
		}
		let packets = tail;

		// A gap no full frame carried, such as history expiring right before capture ended,
		// still separates the final partial frame from the epoch before it.
		if std::mem::take(&mut self.pending_discontinuity) && !self.decoder_boundary && !self.pending.is_empty() {
			self.track.live()?.discontinuity()?;
			self.decoder_boundary = true;
		}

		// A voice encode that ends silent already declared the end of speech, so its tail is
		// silence nobody needs.
		if self.silent && packets.iter().all(|packet| packet.activity.is_dtx() || packet.in_dtx) {
			return Ok(());
		}
		if discard_padding > 0 {
			let cut = Self::publish_terminal(
				self.track.live()?,
				&self.recording,
				Terminal {
					packets,
					end,
					start,
					frame_size,
					codec_rate,
				},
			)?;
			// What resumes after a discontinuity opens a group, which starts past the newest frame:
			// the terminal's End, at or before where its group was cut.
			self.stamped = self.stamped.max(cut.as_micros()? as u64 + 1);
			self.decoder_boundary = false;
		} else {
			for packet in packets {
				let stamp = self.stamp(anchor)?;
				self.publish_gated(packet, stamp)?;
			}
		}
		Ok(())
	}
}

/// An audio track whose [`Producer`] [finished](Producer::finish) it: every packet is published,
/// and it can still be watched, but not written to.
///
/// Dropping it releases the track like dropping a [`Producer`].
///
/// ```compile_fail,E0599
/// # fn cannot_write(track: moq_audio::encode::Finished, frame: &moq_audio::Frame) {
/// track.write(frame).unwrap();
/// # }
/// ```
#[must_use = "dropping it releases the track and its catalog rendition"]
pub struct Finished {
	track: moq_mux::container::Finished<moq_mux::container::legacy::Wire, hang::catalog::AudioConfig>,
}

impl Finished {
	/// The name of the published track, which is [`Options::track`] resolved.
	pub fn track_name(&self) -> &str {
		self.track.name()
	}

	/// A watch-only handle to the track's subscriber demand; see [`Producer::demand`].
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}
}

/// How far back a subscription wants retained audio replayed. A live join
/// ([`Start::Live`](moq_net::track::Start::Live) with no end) reaches its max age behind the live
/// edge, so when every range is one the furthest of those bounds it. Any other range is history,
/// such as one from the oldest group (as moq-transport carries every join), which wants everything
/// kept, as does a join with no max age: `None` leaves the retention.
#[cfg(any(feature = "capture", test))]
fn replay_budget(subscription: &moq_net::track::Subscription) -> Option<std::time::Duration> {
	let joins: Option<Vec<std::time::Duration>> = subscription
		.ranges
		.iter()
		.map(|range| match (range.start, range.end) {
			(moq_net::track::Start::Live { max, .. }, None) => max,
			_ => None,
		})
		.collect();
	joins?.into_iter().max()
}

#[cfg(test)]
mod tests;
