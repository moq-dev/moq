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
	/// Audio reserves but does not follow its share: Opus can retune live and PCM
	/// can't at all, and at `hang`'s priorities audio outranks video, so it is only
	/// ever squeezed on a link that can't carry audio alone.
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
		self.bitrate = encoder.bitrate();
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
/// ([`Start::Live`](moq_net::track::Start::Live) with no end) starts its lag behind the live edge,
/// which a player states as its playout delay plus the codec's warmup, bounded by the join's own
/// max, so when every range is one the furthest of those bounds it. A join with no lag limit, as
/// every join before moq-lite-07 is, starts from the oldest group but drops anything older than its
/// max, so its max alone bounds it. Any other range is history, such as one from the oldest group
/// (as moq-transport carries every join), which wants everything kept, as does a join bounded by
/// neither: `None` leaves the retention.
#[cfg(any(feature = "capture", test))]
fn replay_budget(subscription: &moq_net::track::Subscription) -> Option<std::time::Duration> {
	let joins: Option<Vec<std::time::Duration>> = subscription
		.ranges
		.iter()
		.map(|range| match (range.start, range.end) {
			// Unbounded by both, it wants everything kept.
			(moq_net::track::Start::Live { min, max }, None) => min.into_iter().chain(max).min(),
			_ => None,
		})
		.collect();
	joins?.into_iter().max()
}

#[cfg(test)]
mod tests {
	async fn decoded_frame(consumer: &mut crate::decode::Consumer) -> Result<Option<Frame>, Error> {
		loop {
			match consumer.read().await? {
				Some(crate::decode::Read::Frame(frame)) => return Ok(Some(frame)),
				Some(crate::decode::Read::Gap { .. } | crate::decode::Read::End { .. }) => {}
				None => return Ok(None),
			}
		}
	}

	use std::task::Poll;
	use std::time::Duration;

	use super::*;
	use crate::decode::{Consumer as AudioConsumer, Options as DecodeOptions};
	use crate::{Activity, Format, Layout};

	/// The next published packet, passing over gaps and ends.
	async fn packet<F: moq_mux::container::Container>(reader: &mut moq_mux::container::Consumer<F>) -> Option<MuxFrame>
	where
		F::Error: std::fmt::Debug,
	{
		loop {
			if let moq_mux::container::Read::Frame { frame, .. } = reader.read().await.unwrap()? {
				return Some(frame);
			}
		}
	}

	/// A track asked for again after its producer dropped while read is served by a producer on
	/// the request, published with the same options, and its reader reads on.
	#[tokio::test(start_paused = true)]
	async fn a_requested_producer_serves_a_renewal() {
		let input = Input::default();
		let options = Options {
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		// Only a track a handler served is asked for again, so the first producer serves one too.
		let name = "audio";
		let track = consumer.track(name).unwrap().subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let mut producer = Producer::requested(request, catalog.clone(), input.clone(), &options).unwrap();
		let track = track.await.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		producer.write(&pcm_frame(&[0.5; 1920], 0)).unwrap();
		assert_eq!(
			packet(&mut reader).await.unwrap().timestamp,
			Timestamp::from_micros(0).unwrap()
		);
		drop(producer);

		let request = requests.requested_track().await.unwrap();
		assert_eq!(request.name(), name);
		assert!(!catalog.snapshot().audio.renditions.contains_key(name));
		let mut next = Producer::requested(request, catalog.clone(), input, &options).unwrap();
		assert!(catalog.snapshot().audio.renditions.contains_key(name));
		next.write(&pcm_frame(&[0.25; 1920], 20_000)).unwrap();
		assert_eq!(
			packet(&mut reader).await.unwrap().timestamp,
			Timestamp::from_micros(20_000).unwrap()
		);
	}

	/// The clock is an option, so a requested producer follows capture stamps as a new one does:
	/// stamps that jump forward and stay there for a window move its PTS with them, where
	/// [`Clock::Samples`] counts on from the first frame.
	#[kio::test]
	async fn a_requested_producer_follows_the_clock_it_is_given() {
		let last_pts = |clock: Clock| async move {
			let input = Input::default();
			let options = Options {
				config: Config::from_input(super::super::Codec::Pcm, &input),
				clock: Some(clock),
				..Options::default()
			};
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let mut requests = broadcast.requests();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let track = consumer.track("audio").unwrap().subscribe(None);
			let request = requests.requested_track().await.unwrap();
			let mut producer = Producer::requested(request, catalog, input, &options).unwrap();
			let mut reader = moq_mux::container::Consumer::new(
				track.await.unwrap(),
				moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
			);
			let mut last = 0;
			// 20 ms frames, 4 s in all, whose stamps jump 10 s forward after the first 2 s.
			for index in 0..200_u64 {
				let jump = if index >= 100 { 10_000_000 } else { 0 };
				producer.write(&pcm_frame(&[0.5; 1920], index * 20_000 + jump)).unwrap();
				while let Some(Some(packet)) = now_or_never(packet(&mut reader)) {
					last = packet.timestamp.as_micros().unwrap();
				}
				kio::clock::sim::yield_now().await;
			}
			last
		};
		assert!(last_pts(Clock::Samples).await < 5_000_000);
		assert!(last_pts(Clock::Host).await > 10_000_000);
	}

	/// A packet that fails to publish drops the track and releases its catalog rendition while the
	/// producer is still held, and every later call reports the same cause.
	#[tokio::test(start_paused = true)]
	async fn a_failed_publish_releases_the_rendition() {
		let input = Input::default();
		let options = Options {
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
		let name = producer.track_name().to_owned();
		assert!(catalog.snapshot().audio.renditions.contains_key(&name));

		// Another handle ends the track, so the next packet has nowhere to go.
		drop(producer.track().unwrap().clone().finish().unwrap());
		let err = producer.write(&pcm_frame(&[0.5; 1920], 0)).unwrap_err();
		assert!(!catalog.snapshot().audio.renditions.contains_key(&name));
		let again = producer.write(&pcm_frame(&[0.5; 1920], 20_000)).unwrap_err();
		assert_eq!(again.to_string(), err.to_string());
		assert_eq!(producer.track_name(), name);
		assert!(producer.finish().is_err());
	}

	/// A renewal served with options that change its track info ends the track with
	/// `MalformedTrack`, so the producer fails rather than advertise a rendition nothing will carry.
	#[tokio::test(start_paused = true)]
	async fn a_requested_producer_refuses_a_renewal_it_would_change() {
		let input = Input::default();
		let options = Options {
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let reader = broadcast.consume().track("audio").unwrap().subscribe(None);
		let track = requests
			.requested_track()
			.await
			.unwrap()
			.accept(catalog.track_info(hang::catalog::PRIORITY.audio - 1));
		let mut reader = reader.await.unwrap();
		drop(track);

		let request = requests.requested_track().await.unwrap();
		let refused = Producer::requested(request, catalog.clone(), input, &options);
		assert!(matches!(refused, Err(Error::Net(moq_net::Error::MalformedTrack))));
		assert!(!catalog.snapshot().audio.renditions.contains_key("audio"));
		assert!(matches!(reader.recv_group().await, Err(moq_net::Error::MalformedTrack)));
	}

	/// A name the catalog already gives another producer is refused before the request is
	/// accepted, rejecting it with `NotFound` rather than a drop its reader would ask again for.
	#[tokio::test(start_paused = true)]
	async fn a_requested_producer_rejects_a_name_the_catalog_refuses() {
		let input = Input::default();
		let options = Options {
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let other = moq_net::broadcast::Info::new().produce();
		let claimed = Options {
			track: Some("audio".into()),
			..options.clone()
		};
		let _claim = Producer::new(&other, catalog.clone(), input.clone(), &claimed).unwrap();

		let reader = broadcast.consume().track("audio").unwrap().subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let refused = Producer::requested(request, catalog, input, &options);
		assert!(matches!(refused, Err(Error::Hang(hang::Error::Duplicate(_)))));
		assert!(matches!(
			reader.await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
		));
	}

	/// A request names its track, so a requested producer given a name of its own fails and
	/// rejects the request, ending the subscriber waiting on it.
	#[tokio::test(start_paused = true)]
	async fn a_requested_producer_refuses_another_name() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let pending = broadcast.consume().track("audio").unwrap().subscribe(None);
		let request = requests.requested_track().await.unwrap();
		let options = Options {
			track: Some("other".into()),
			..Options::default()
		};
		assert!(Producer::requested(request, catalog, Input::default(), &options).is_err());
		assert!(matches!(
			pending.await,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))
		));
	}

	#[cfg(feature = "capture")]
	mod capture;
	mod interval;

	/// The catalog's stats follow the encoder's target from the first rendition on.
	#[tokio::test(start_paused = true)]
	async fn stats_follow_the_target_bitrate() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = Options {
			track: Some("audio".into()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog.clone(), Input::default(), &options).unwrap();
		let reported = || catalog.stats().remove("audio").and_then(|stats| stats.bitrate);
		assert_eq!(reported(), Some(producer.bitrate().as_bps()));

		let initial = producer.bitrate();
		producer
			.set_bitrate(moq_net::bandwidth::Rate::from_bps(initial.as_bps() / 2))
			.unwrap();
		assert_ne!(producer.bitrate(), initial);
		assert_eq!(reported(), Some(producer.bitrate().as_bps()));
	}

	#[tokio::test]
	#[ignore = "measures real codec CPU; release benchmark, run by nightly"]
	async fn benchmark_raw_audio() {
		println!("tracks,retention_secs,always_on,idle_ms,catchup_ms");
		for tracks in [1, 8] {
			for seconds in [1, 30] {
				for active in [true, false] {
					let mut broadcast = moq_net::broadcast::Info::new().produce();
					let catalog = moq_mux::catalog::Producer::new(
						&mut broadcast,
						moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(seconds)),
					)
					.unwrap();
					let mut producers: Vec<_> = (0..tracks)
						.map(|_| {
							Producer::new(&broadcast, catalog.clone(), Input::default(), &Options::default()).unwrap()
						})
						.collect();
					for producer in &mut producers {
						producer.set_active(active, Timestamp::ZERO).unwrap();
					}
					let pcm: Vec<_> = (0..1920).map(|index| (index as f32 * 0.1).sin() * 0.1).collect();
					let start = kio::clock::now();
					for index in 0..3000 {
						let frame = pcm_frame(&pcm, index * 20_000);
						for producer in &mut producers {
							producer.write(&frame).unwrap();
						}
					}
					let idle = start.elapsed();
					let start = kio::clock::now();
					for producer in &mut producers {
						loop {
							producer
								.set_active(true, Timestamp::from_micros(60_000_000).unwrap())
								.unwrap();
							if !producer.backlog_ready() {
								break;
							}
						}
					}
					let catchup = start.elapsed();
					println!(
						"{tracks},{seconds},{active},{:.3},{:.3}",
						idle.as_secs_f64() * 1e3,
						catchup.as_secs_f64() * 1e3
					);
					let _finished: Vec<_> = producers
						.into_iter()
						.map(|producer| producer.finish().unwrap())
						.collect();
				}
			}
		}
	}

	#[tokio::test(start_paused = true)]
	async fn raw_history_keeps_codec_boundaries_capture_time_and_the_live_edge() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(1)),
		)
		.unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let at = |index: u64| Timestamp::from_micros(1_000_000 + index * 20_000).unwrap();
		producer.set_active(false, at(0)).unwrap();
		for index in 0..150 {
			// Capture buffers need not coincide with a codec frame, even across a demand gap.
			producer
				.write(&pcm_frame(
					&vec![index as f32; 274],
					at(index).as_micros().unwrap() as u64,
				))
				.unwrap();
			producer
				.write(&pcm_frame(
					&vec![index as f32; 1646],
					at(index).as_micros().unwrap() as u64 + 2854,
				))
				.unwrap();
		}
		assert!(!producer.encoder.started(), "no codec work without demand");
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(Duration::from_secs(1)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		loop {
			producer.set_active(true, at(150)).unwrap();
			if !producer.backlog_ready() {
				break;
			}
		}
		// History expiring before anything was published leaves no epoch to end with a marker.
		let first = reader.read().await.unwrap().unwrap();
		assert!(
			matches!(&first, moq_mux::container::Read::Frame { frame, .. } if frame.timestamp == at(100)),
			"{first:?}"
		);
		for index in 101..150 {
			let frame = packet(&mut reader).await.unwrap();
			assert_eq!(frame.timestamp, at(index));
			assert_eq!(frame.payload.len(), 1920 * 4);
			assert_eq!(f32::from_le_bytes(frame.payload[..4].try_into().unwrap()), index as f32);
		}
		producer.set_active(false, at(150)).unwrap();
		producer
			.write(&pcm_frame(&vec![0.5; 1920], at(150).as_micros().unwrap() as u64))
			.unwrap();
		producer.set_active(true, at(151)).unwrap();
		assert_eq!(packet(&mut reader).await.unwrap().timestamp, at(150));
		producer
			.write(&pcm_frame(&vec![0.5; 1920], at(151).as_micros().unwrap() as u64))
			.unwrap();
		assert_eq!(packet(&mut reader).await.unwrap().timestamp, at(151));
		let _finished = producer.finish().unwrap();
	}

	/// A group the join left open when encoding stops ends where its last packet does, so a reader
	/// of it, such as a fetch, finishes while the audio is retained rather than waiting for a
	/// subscriber to return. The replay that follows opens the next group with no marker.
	#[tokio::test(start_paused = true)]
	async fn stopping_ends_the_open_group() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			join: Duration::from_millis(100),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(30)),
		)
		.unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let at = |index: u64| Timestamp::from_micros(1_000_000 + index * 20_000).unwrap();
		producer.set_active(true, at(0)).unwrap();
		producer
			.write(&pcm_frame(&vec![0.5; 1920], at(0).as_micros().unwrap() as u64))
			.unwrap();
		let open = producer.track().unwrap().largest().expect("a group opened").group;
		producer.set_active(false, at(1)).unwrap();
		producer
			.write(&pcm_frame(&vec![0.5; 1920], at(1).as_micros().unwrap() as u64))
			.unwrap();

		let mut group = consumer.track("audio").unwrap().fetch_group(open, None).await.unwrap();
		assert!(group.read_frame().await.unwrap().is_some());
		let end = now_or_never(group.read_frame()).expect("the open group ended");
		assert!(end.unwrap().is_none());

		producer.set_active(true, at(2)).unwrap();
		assert_eq!(
			producer.track().unwrap().largest().unwrap().group,
			at(1).as_micros().unwrap() as u64
		);
		let _finished = producer.finish().unwrap();
	}

	/// Stopping partway through a replay ends the open group where its last published packet does,
	/// not where the newest retained frame does, so the next replayed frame opens the next group at
	/// its own timestamp.
	#[tokio::test(start_paused = true)]
	async fn stopping_mid_replay_ends_the_group_at_its_last_packet() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			join: Duration::from_millis(100),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(30)),
		)
		.unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let at = |index: u64| Timestamp::from_micros(1_000_000 + index * 20_000).unwrap();
		producer.set_active(false, at(0)).unwrap();
		for index in 0..3 {
			producer
				.write(&pcm_frame(&vec![0.5; 1920], at(index).as_micros().unwrap() as u64))
				.unwrap();
		}
		// Each turn replays one retained frame.
		producer.set_active(true, at(3)).unwrap();
		assert_eq!(
			producer.track().unwrap().largest().unwrap().group,
			at(0).as_micros().unwrap() as u64
		);
		producer.set_active(false, at(3)).unwrap();
		producer.set_active(true, at(3)).unwrap();
		assert_eq!(
			producer.track().unwrap().largest().unwrap().group,
			at(1).as_micros().unwrap() as u64
		);
		let _finished = producer.finish().unwrap();
	}

	/// Replayed groups reach the track as fresh arrivals, so only the encoder can tell they are old:
	/// a live viewer rejoining after seconds idle would otherwise receive all of them first. A live
	/// join states how far back it plays as its lag, which bounds the replay however far its max
	/// reaches, and its max bounds the replay however far its lag reaches, as with a join a wire
	/// before lite-07 makes of its one max age.
	#[tokio::test(start_paused = true)]
	async fn demand_replays_only_the_history_its_live_join_wants() {
		let budget = Duration::from_millis(130);
		let long = Duration::from_secs(10);
		for (min, max) in [(budget, long), (long, budget)] {
			replays_from(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(min),
						max: Some(max),
					},
				)]),
				143,
			)
			.await;
		}
	}

	/// A join with no lag limit, as one before moq-lite-07 is, starts from the oldest group but drops
	/// anything older than its max, so its max alone bounds the replay.
	#[tokio::test(start_paused = true)]
	async fn a_join_with_no_lag_limit_replays_its_max() {
		replays_from(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(Duration::from_millis(130)),
				},
			)]),
			143,
		)
		.await;
	}

	/// A join bounded by neither lag nor max drops nothing, so it replays the whole retention.
	#[tokio::test(start_paused = true)]
	async fn a_join_bounded_by_neither_replays_the_whole_retention() {
		replays_from(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live { min: None, max: None },
			)]),
			0,
		)
		.await;
	}

	/// Replays 150 retained frames to `subscription` and checks the first one it reads is `first`.
	async fn replays_from(subscription: moq_net::track::Subscription, first: u64) {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let at = |index: u64| Timestamp::from_micros(1_000_000 + index * 20_000).unwrap();
		producer.set_active(false, at(0)).unwrap();
		for index in 0..150 {
			producer
				.write(&pcm_frame(
					&vec![index as f32; 1920],
					at(index).as_micros().unwrap() as u64,
				))
				.unwrap();
		}
		let track = consumer.track("audio").unwrap().subscribe(subscription).await.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		// One replay turn, read at once as a network subscriber is served: the group it wrote is
		// the newest the track holds, so the subscriber's own budget cannot judge it stale.
		producer.set_active(true, at(150)).unwrap();
		// A 130 ms budget at frame 150 still wants the frames ending after it, 143 onward, and the
		// whole retention starts at 0.
		let Some(moq_mux::container::Read::Frame { frame, .. }) = reader.read().await.unwrap() else {
			panic!("expected a replayed frame");
		};
		assert_eq!(frame.timestamp, at(first));
		let _finished = producer.finish().unwrap();
	}

	/// Replay catches up behind the live edge another track already reached; advertising that as
	/// delay would buffer playback by the replayed history for the rest of the broadcast.
	#[tokio::test(start_paused = true)]
	async fn replayed_history_raises_no_catalog_delay() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = |track: &str| Options {
			track: Some(track.into()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog.clone(), Input::default(), &options("audio")).unwrap();
		let mut other = Producer::new(&broadcast, catalog, Input::default(), &options("other")).unwrap();
		let at = |index: u64| Timestamp::from_micros(1_000_000 + index * 20_000).unwrap();
		producer.set_active(false, at(0)).unwrap();
		for index in 0..50 {
			producer
				.write(&pcm_frame(&vec![0.1; 1920], at(index).as_micros().unwrap() as u64))
				.unwrap();
		}
		// Another track already reached the live edge.
		for index in 45..50 {
			other
				.write(&pcm_frame(&vec![0.1; 1920], at(index).as_micros().unwrap() as u64))
				.unwrap();
		}
		loop {
			producer.set_active(true, at(50)).unwrap();
			if !producer.backlog_ready() {
				break;
			}
		}
		for index in 50..55 {
			producer
				.write(&pcm_frame(&vec![0.1; 1920], at(index).as_micros().unwrap() as u64))
				.unwrap();
		}
		let producer = producer.finish().unwrap();
		let delay = producer.track.estimate().delay;
		assert!(
			delay.is_none_or(|delay| delay < Duration::from_millis(100)),
			"{delay:?}"
		);
		let _finished = other.finish().unwrap();
	}

	/// History expiring right before capture ends still marks the gap before the final partial frame.
	#[tokio::test(start_paused = true)]
	async fn finish_marks_a_gap_no_full_frame_carried() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
		producer
			.set_active(false, Timestamp::from_micros(1_020_000).unwrap())
			.unwrap();
		producer.write(&pcm_frame(&vec![0.1; 1920], 1_020_000)).unwrap();
		// Half a codec frame stays pending, then the retention expires the backlog as capture stops.
		producer.write(&pcm_frame(&vec![0.1; 960], 1_040_000)).unwrap();
		// The full frames' retention ended at 31.04 s; the partial one's runs to 31.05 s.
		producer
			.set_active(false, Timestamp::from_micros(31_045_000).unwrap())
			.unwrap();
		let _finished = producer.finish().unwrap();

		let first = reader.read().await.unwrap().unwrap();
		assert!(matches!(first, moq_mux::container::Read::Frame { .. }), "{first:?}");
		// The terminal packet carries its own end; the marker ends the epoch before the gap, ahead of it.
		let next = reader.read().await.unwrap().unwrap();
		assert!(
			matches!(next, moq_mux::container::Read::End { end, .. } if end.as_micros().unwrap() < 1_040_000),
			"the final partial frame joined the epoch before the gap: {next:?}"
		);
	}

	#[kio::test]
	async fn the_partial_frame_expires_with_the_history_before_it() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
		producer
			.set_active(false, Timestamp::from_micros(1_020_000).unwrap())
			.unwrap();
		// A full retained frame, then half of one.
		producer.write(&pcm_frame(&vec![0.1; 2880], 1_020_000)).unwrap();
		// Past the partial frame's retention too.
		producer
			.set_active(false, Timestamp::from_micros(31_100_000).unwrap())
			.unwrap();
		let _finished = producer.finish().unwrap();

		let first = reader.read().await.unwrap().unwrap();
		assert!(
			matches!(first, moq_mux::container::Read::Frame { ref frame, .. } if frame.timestamp.as_micros().unwrap() == 1_000_000),
			"{first:?}"
		);
		// Nothing retained reaches the track after it expired.
		loop {
			match reader.read().await.unwrap() {
				Some(moq_mux::container::Read::Frame { frame, .. }) => {
					panic!("expired audio at {:?} reached the track", frame.timestamp)
				}
				Some(_) => {}
				None => break,
			}
		}
	}

	#[test]
	fn raw_history_expires_without_more_capture() {
		let _clock =
			kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, Input::default(), &Options::default()).unwrap();
		producer.set_active(false, Timestamp::ZERO).unwrap();
		producer.write(&pcm_frame(&vec![0.1; 1920], 0)).unwrap();
		assert_eq!(producer.backlog_deadline(), Some(Duration::from_millis(30_020)));
		producer
			.set_active(true, Timestamp::from_micros(30_020_000).unwrap())
			.unwrap();
		assert!(producer.backlog.is_empty());
		assert!(!producer.encoder.started());
		let _finished = producer.finish().unwrap();
	}

	/// A zero-epoch AAC timeline starts its packets 44 ms late to make room for the priming, but
	/// its input was captured on time, so retention ages from the capture clock.
	#[test]
	fn retention_ignores_the_priming_room() {
		let _clock =
			kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			config: Config::from_input(crate::encode::Codec::Aac, &input),
			..Options::default()
		};
		let _stub = crate::encode::backend::stub::install();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		producer.set_active(false, Timestamp::ZERO).unwrap();
		producer.write(&pcm_frame(&[0.1; 1024], 0)).unwrap();
		// 1024 frames at 48 kHz end at 21_333 us, not 65_333 us.
		assert_eq!(producer.backlog_deadline(), Some(Duration::from_micros(30_021_333)));
	}

	/// A replay that published the audio before a break, then lost the frame carrying the break to
	/// expiry, still declares the end right away: a muted capture writes nothing that would.
	#[tokio::test(start_paused = true)]
	async fn an_expired_end_still_follows_the_replayed_audio() {
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			config: Config::from_input(super::super::Codec::Pcm, &input),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));
		producer
			.set_active(false, Timestamp::from_micros(1_000_000).unwrap())
			.unwrap();
		producer.write(&pcm_frame(&vec![0.1; 1920], 1_000_000)).unwrap();
		producer.write(&pcm_frame(&vec![0.2; 1920], 1_020_000)).unwrap();
		// The mute marks the newest retained frame.
		producer.discontinuity().unwrap();
		// One replay turn publishes the first frame, then the second expires before the next turn.
		producer
			.set_active(true, Timestamp::from_micros(1_040_000).unwrap())
			.unwrap();
		producer
			.set_active(true, Timestamp::from_micros(31_040_000).unwrap())
			.unwrap();

		let first = reader.read().await.unwrap().unwrap();
		assert!(
			matches!(&first, moq_mux::container::Read::Frame { frame, .. } if frame.timestamp.as_micros().unwrap() == 1_000_000),
			"{first:?}"
		);
		let next = now_or_never(reader.read()).expect("the end follows the replayed audio");
		assert!(
			matches!(next, Ok(Some(moq_mux::container::Read::End { .. }))),
			"{next:?}"
		);
		let _finished = producer.finish().unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn demand_follows_subscribers_and_closes_with_the_producer() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = Options {
			track: Some("audio".into()),
			..Options::default()
		};
		let producer = Producer::new(&broadcast, catalog, Input::default(), &options).unwrap();
		let mut demand = producer.demand();

		assert_eq!(demand.name(), "audio");
		assert!(!demand.wanted());
		let subscriber = consumer.track("audio").unwrap().subscribe(None).await.unwrap();
		let wanted = async {
			while !demand.wanted_changed().await? {}
			moq_net::Result::Ok(())
		};
		kio::clock::timeout(Duration::from_secs(1), wanted)
			.await
			.expect("subscription demand")
			.unwrap();
		assert!(demand.wanted());

		drop(subscriber);
		drop(consumer);
		let unwanted = async {
			while demand.wanted_changed().await? {}
			moq_net::Result::Ok(())
		};
		kio::clock::timeout(Duration::from_secs(1), unwanted)
			.await
			.expect("subscription released")
			.unwrap();
		assert!(!demand.wanted());

		drop(producer.finish().unwrap());
		let closed = kio::clock::timeout(Duration::from_secs(1), demand.closed())
			.await
			.expect("producer closed");
		assert!(closed.is_ok(), "{closed:?}");
	}

	/// A finished publication may live as long as its broadcast; the codec and input
	/// allocation count must stay flat as more tracks retire on it.
	#[tokio::test(start_paused = true)]
	async fn finished_publications_release_encoding_resources() {
		let backend = crate::encode::backend::stub::install();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut retired = Vec::new();
		for index in 0..16 {
			let input = Input {
				format: Format::F32,
				sample_rate: 44_100,
				layout: Layout::Stereo,
			};
			let options = Options {
				track: Some(format!("audio-{index}")),
				config: Config::from_input(crate::encode::Codec::Aac, &Input::new(48_000, Layout::Mono)),
				..Options::default()
			};
			let mut producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
			assert_eq!(backend.resources(), 1);
			producer.write(&pcm_frame(&vec![0.1; 4096], 0)).unwrap();
			assert!(producer.pending.capacity() > 0);
			assert!(producer.remix.is_some());
			retired.push(producer.finish().unwrap());
			assert_eq!(backend.resources(), 0, "retired {index} codecs");

			// Retention still owns both the published track and its catalog rendition.
			let mut reader = consumer
				.track(&format!("audio-{index}"))
				.unwrap()
				.subscribe(None)
				.await
				.unwrap();
			let mut frames = 0;
			while let Some(mut group) = reader.recv_group().await.unwrap() {
				while group.read_frame().await.unwrap().is_some() {
					frames += 1;
				}
			}
			assert!(frames > 0);
			assert_eq!(catalog.snapshot().audio.renditions.len(), index + 1);
		}
		assert_eq!(backend.resources(), 0);
		assert_eq!(retired.len(), 16);
	}

	/// Each utterance shorter than an Opus packet goes out as a group its end opens, so the second
	/// one's end arrives behind the first's: the decoder still treats it as a fresh encoder,
	/// trimming its pre-skip so its audio lands at its own stamp.
	#[kio::test]
	async fn consecutive_sub_frame_utterances_each_trim_the_pre_skip() {
		const FRAMES: usize = 860;
		const IMPULSE: usize = 700;
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let options = Options {
			track: Some("audio".to_string()),
			config: Config {
				layout: Layout::Mono,
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(128_000)),
				..Config::default()
			},
			..Options::default()
		};
		let mut decoder_config = Encoder::new(&options.config).unwrap().catalog();
		decoder_config.warmup = None;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let mut audio = AudioConsumer::new(
			&consumer,
			&decoder_config,
			"audio",
			DecodeOptions {
				delay: crate::decode::Delay {
					max: Some(Duration::from_secs(10)),
					..Default::default()
				},
				..DecodeOptions::new()
			},
		)
		.await
		.unwrap();

		let mut pcm = vec![0.0f32; FRAMES];
		pcm[IMPULSE] = 1.0;
		producer.write(&pcm_frame(&pcm, 0)).unwrap();
		producer.discontinuity().unwrap();
		producer.write(&pcm_frame(&pcm, 1_000_000)).unwrap();
		let _finished = producer.finish().unwrap();

		// Each utterance's samples, by where they land relative to its start.
		let mut utterances = [Vec::new(), Vec::new()];
		while let Some(frame) = decoded_frame(&mut audio).await.unwrap() {
			let micros = frame.timestamp.as_micros().unwrap();
			let (utterance, start) = if micros < 1_000_000 { (0, 0) } else { (1, 1_000_000) };
			let offset = usize::try_from((micros - start) * 48_000 / 1_000_000).unwrap();
			let samples = &mut utterances[utterance];
			let pcm = Format::F32.as_interleaved_f32(&frame.data, 1).unwrap();
			samples.resize(offset, 0.0);
			samples.extend_from_slice(&pcm);
		}
		for (utterance, samples) in utterances.iter().enumerate() {
			assert_eq!(samples.len(), FRAMES, "utterance {utterance} length");
			let peak = (0..samples.len())
				.max_by(|&a, &b| samples[a].abs().total_cmp(&samples[b].abs()))
				.unwrap();
			assert!(
				peak.abs_diff(IMPULSE) <= 4,
				"utterance {utterance} impulse landed at {peak}, not {IMPULSE}"
			);
		}
	}

	/// Terminal Opus lookahead samples survive both exact-frame and partial-frame input.
	#[kio::test]
	async fn finish_publishes_the_opus_lookahead_tail() {
		for (group_ms, frames) in [(1, 960), (1, 860), (100, 2_880), (100, 2_780)] {
			let input = Input {
				format: Format::F32,
				sample_rate: 48_000,
				layout: Layout::Mono,
			};
			let options = Options {
				track: Some("audio".to_string()),
				join: Duration::from_millis(group_ms),
				config: Config {
					layout: Layout::Mono,
					bitrate: Some(moq_net::bandwidth::Rate::from_bps(128_000)),
					..Config::default()
				},
				..Options::default()
			};
			let mut decoder_config = Encoder::new(&options.config).unwrap().catalog();
			// Every packet counts here; the consumer's warmup tests cover trimming.
			decoder_config.warmup = None;

			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let mut audio = AudioConsumer::new(
				&consumer,
				&decoder_config,
				"audio",
				DecodeOptions {
					delay: crate::decode::Delay {
						max: Some(Duration::from_secs(1)),
						..Default::default()
					},
					..DecodeOptions::new()
				},
			)
			.await
			.unwrap();

			let mut pcm = vec![0.0f32; frames];
			let impulse = pcm.len() - 100;
			pcm[impulse] = 1.0;
			let data: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
			producer.write(&Frame::new(Timestamp::ZERO, Bytes::from(data))).unwrap();
			let _finished = producer.finish().unwrap();

			let mut decoded = Vec::new();
			while let Some(frame) = decoded_frame(&mut audio).await.unwrap() {
				let pcm = Format::F32.as_interleaved_f32(&frame.data, 1).unwrap();
				decoded.extend_from_slice(&pcm);
			}
			assert_eq!(decoded.len(), frames, "terminal padding extended the source");
			let peak = decoded.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
			assert!(peak > 0.1, "the {frames}-frame Opus tail lost the impulse: peak {peak}");
		}
	}

	/// A clip that ends while the source stays live is heard whole: `discontinuity` publishes its
	/// partial last frame and the codec's lookahead, and the clip after it decodes on its own.
	#[kio::test]
	async fn discontinuity_publishes_the_clip_tail() {
		for (codec, rate) in [(super::super::Codec::Opus, 48_000), (super::super::Codec::Pcm, 44_100)] {
			let options = Options {
				track: Some("audio".to_string()),
				config: Config { codec, ..mono(None) },
				..Options::default()
			};
			let mut decoder_config = Encoder::new(&options.config).unwrap().catalog();
			decoder_config.warmup = None;
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();
			let input = Input {
				format: Format::F32,
				sample_rate: rate,
				layout: Layout::Mono,
			};
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let mut audio = AudioConsumer::new(
				&consumer,
				&decoder_config,
				"audio",
				DecodeOptions {
					delay: crate::decode::Delay::default().with_max(Duration::from_secs(60)),
					..DecodeOptions::new()
				},
			)
			.await
			.unwrap();

			// Not a whole number of codec frames, with an impulse in the partial last one.
			let frames = rate as usize / 10 + 123;
			let mut clip = vec![0.0f32; frames];
			clip[frames - 50] = 1.0;
			producer.write(&pcm_frame(&clip, 0)).unwrap();
			producer.discontinuity().unwrap();
			producer.write(&pcm_frame(&tone(), 50_000)).unwrap();
			let _finished = producer.finish().unwrap();

			// The clip's padded tail decodes after the End that bounds it, so its frames are told apart
			// from the next clip's by where they start.
			let clip_end = frames as u64 * 1_000_000 / u64::from(rate);
			let (mut first, mut second, mut ends) = (Vec::new(), Vec::new(), 0);
			let mut resumed_at = None;
			while let Some(read) = audio.read().await.unwrap() {
				match read {
					crate::decode::Read::Frame(frame) => {
						let pcm = Format::F32.as_interleaved_f32(&frame.data, 1).unwrap().into_owned();
						if micros(frame.timestamp) < clip_end {
							first.extend(pcm);
						} else {
							resumed_at.get_or_insert(micros(frame.timestamp));
							second.extend(pcm);
						}
					}
					crate::decode::Read::End { .. } => ends += 1,
					crate::decode::Read::Gap { .. } => panic!("{codec:?}: the flush read as lost media"),
				}
			}
			let output = audio.sample_rate() as usize;
			let expected = frames * output / rate as usize;
			assert!(
				first.len().abs_diff(expected) <= 1,
				"{codec:?}: the clip decoded {} of {expected} samples",
				first.len()
			);
			let peak = first[first.len() - 200..]
				.iter()
				.fold(0.0f32, |peak, sample| peak.max(sample.abs()));
			assert!(peak > 0.1, "{codec:?}: the clip's tail lost its impulse: peak {peak}");
			assert!(!second.is_empty(), "{codec:?}: nothing decoded after the discontinuity");
			// The next clip was stamped inside the flushed one, so it starts right where that ends.
			let resumed_at = resumed_at.unwrap();
			assert!(
				(clip_end..clip_end + 1_000).contains(&resumed_at),
				"{codec:?}: resumed at {resumed_at} after a clip ending at {clip_end}"
			);
			// The clip's tail and the marker each end it, then the track's own finish does.
			assert_eq!(ends, 3, "{codec:?}");
		}
	}

	/// The codec's terminal flush joins the open group, end marker included, so a subscriber with no
	/// delay budget cannot give that group up for the tail's. Only a full group leaves the tail its own.
	#[kio::test]
	async fn the_terminal_flush_joins_the_open_group() {
		// Samples written, and the group the tail lands in, with five frames filling a group.
		for (samples, tail_group) in [(1_920, 0), (2_400, 0), (4_800, 100_000)] {
			for discontinuity in [false, true] {
				let case = format!("samples={samples} discontinuity={discontinuity}");
				let options = Options {
					track: Some("audio".to_string()),
					join: Duration::from_millis(100),
					config: mono(None),
					..Options::default()
				};
				let mut broadcast = moq_net::broadcast::Info::new().produce();
				let catalog =
					moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
				let consumer = broadcast.consume();
				let input = Input::new(48_000, Layout::Mono);
				let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
				let track = consumer
					.track("audio")
					.unwrap()
					.subscribe(
						moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
							moq_net::track::Start::Live {
								min: Some(Duration::from_secs(60)),
								max: Some(Duration::from_secs(60)),
							},
						)]),
					)
					.await
					.unwrap();
				let mut reader = moq_mux::container::Consumer::new(
					track,
					moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
				);

				producer.write(&pcm_frame(&vec![0.1; samples], 0)).unwrap();
				if discontinuity {
					producer.discontinuity().unwrap();
				}
				let _finished = producer.finish().unwrap();

				let mut full = 0;
				let (end_group, end) = loop {
					match reader.read().await.unwrap().expect("no end was published") {
						moq_mux::container::Read::Frame { .. } => full += 1,
						moq_mux::container::Read::End { group, end, .. } => break (group, end),
						other => panic!("{case}: {other:?}"),
					}
				};
				assert_eq!(full, samples / 960, "{case}: full packets before the end");
				assert_eq!(micros(end), samples as u64 * 1_000_000 / 48_000, "{case}");
				assert_eq!(end_group, tail_group, "{case}: the end's group");
				let tail = reader.read().await.unwrap().expect("no tail was published");
				assert!(
					matches!(tail, moq_mux::container::Read::Frame { group, .. } if group == tail_group),
					"{case}: {tail:?}"
				);
			}
		}
	}

	/// Batching cannot change what is published: every packet, timestamp, group boundary
	/// and the flushed tail match whether PCM arrives a frame at a time or in one burst,
	/// with or without resampling.
	#[kio::test]
	async fn batch_size_does_not_change_the_published_track() {
		for input_rate in [48_000u32, 44_100] {
			let input = Input::new(input_rate, Layout::Stereo);
			// Not a whole number of codec frames, so finish flushes a partial tail.
			let frames = input_rate as usize + 123;
			let samples: Vec<f32> = (0..frames * 2)
				.map(|index| (index as f32 * 0.01).sin() * 0.25)
				.collect();
			let mut reference = None;
			for batch in [1, 7, 959, 961, 1921, 4410, frames] {
				let mut broadcast = moq_net::broadcast::Info::new().produce();
				let catalog =
					moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
				let consumer = broadcast.consume();
				let mut options = Options {
					track: Some("audio".to_string()),
					config: Config::from_input(super::super::Codec::Pcm, &input),
					..Options::default()
				};
				options.config.sample_rate = 48_000;
				let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();
				let track = consumer
					.track("audio")
					.unwrap()
					.subscribe(
						moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
							moq_net::track::Start::Live {
								min: Some(Duration::from_secs(60)),
								max: Some(Duration::from_secs(60)),
							},
						)]),
					)
					.await
					.unwrap();
				let mut reader = moq_mux::container::Consumer::new(
					track,
					moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
				);

				for (index, chunk) in samples.chunks(batch * 2).enumerate() {
					let at = (index * batch) as u64 * 1_000_000 / input_rate as u64;
					producer.write(&pcm_frame(chunk, 1_000_000 + at)).unwrap();
				}
				let _finished = producer.finish().unwrap();

				let mut published = Vec::new();
				while let Some(read) = reader.read().await.unwrap() {
					published.push(match read {
						moq_mux::container::Read::Frame { group, frame, .. } => (
							format!("{group} {:?} {}", frame.timestamp, frame.keyframe),
							frame.payload,
						),
						other => (format!("{other:?}"), Bytes::new()),
					});
				}
				if input_rate == 48_000 {
					// PCM at the codec rate publishes exactly the input, its final frame zero-padded.
					let payload: Vec<u8> = published.iter().flat_map(|(_, payload)| payload.to_vec()).collect();
					let expected: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
					assert_eq!(
						payload.len(),
						expected.len().next_multiple_of(1920 * 4),
						"batch={batch}"
					);
					assert_eq!(payload[..expected.len()], expected[..], "batch={batch}");
					assert!(payload[expected.len()..].iter().all(|&byte| byte == 0), "batch={batch}");
				}
				assert_eq!(
					&published,
					reference.get_or_insert_with(|| published.clone()),
					"{input_rate} Hz, batch={batch}"
				);
			}
		}
	}

	/// A resampled publisher used to end its track early: `finish` flushed the
	/// encoder's own buffer but left the resampler holding its last partial chunk,
	/// plus the audio its filter runs behind on.
	#[kio::test]
	async fn finish_publishes_the_resampled_tail() {
		let input = Input {
			format: Format::F32,
			sample_rate: 44_100,
			layout: Layout::Mono,
		};

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::new(48_000, Layout::Mono),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();

		// Subscribe before the track ends, or there is nothing left to subscribe to.
		let mut track = moq_mux::container::Consumer::new(
			consumer
				.track("audio")
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(1)),
							max: Some(Duration::from_secs(1)),
						},
					)]),
				)
				.await
				.unwrap(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		// Chosen so the tail decides a whole packet: 8838 frames at 44.1 kHz is ~9620
		// at 48 kHz, just past ten 960-sample Opus frames. Losing the resampler's
		// remainder and its filter delay drops back under ten, costing a packet.
		let data: Vec<u8> = vec![0.25f32; 8_838].iter().flat_map(|s| s.to_le_bytes()).collect();
		producer
			.write(&Frame::new(moq_net::Timestamp::ZERO, data.into()))
			.unwrap();
		let _finished = producer.finish().unwrap();

		let mut packets = 0;
		while packet(&mut track).await.is_some() {
			packets += 1;
		}
		assert_eq!(packets, 11);
	}

	/// `reanchor` promises to drop buffered samples, and the resampler buffers
	/// samples of its own. Leaving those behind let `finish` flush pre-reset audio
	/// onto the track, stamped at an anchor that no longer exists.
	#[kio::test]
	async fn reanchor_drops_the_resampler_buffer_too() {
		let input = Input {
			format: Format::F32,
			sample_rate: 44_100,
			layout: Layout::Mono,
		};

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let options = Options {
			track: Some("audio".to_string()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input.clone(), &options).unwrap();

		let mut track = moq_mux::container::Consumer::new(
			consumer
				.track("audio")
				.unwrap()
				.subscribe(moq_net::track::Subscription::default())
				.await
				.unwrap(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		// Too little to publish a packet, so it all sits in the resampler.
		let data: Vec<u8> = vec![0.25f32; 441].iter().flat_map(|s| s.to_le_bytes()).collect();
		producer
			.write(&Frame::new(moq_net::Timestamp::ZERO, data.into()))
			.unwrap();

		producer.reanchor();
		let _finished = producer.finish().unwrap();

		// The reset dropped everything, so the track ends without a packet.
		assert!(track.read().await.unwrap().is_none());
	}

	/// Resetting after a full frame drops codec lookahead as well as producer buffers.
	#[kio::test]
	async fn reanchor_drops_the_encoder_lookahead() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let options = Options {
			track: Some("audio".to_string()),
			..Options::default()
		};
		let mut producer = Producer::new(
			&broadcast,
			catalog,
			Input {
				layout: Layout::Mono,
				..Input::default()
			},
			&options,
		)
		.unwrap();
		let mut track = moq_mux::container::Consumer::new(
			consumer
				.track("audio")
				.unwrap()
				.subscribe(moq_net::track::Subscription::default())
				.await
				.unwrap(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);

		producer.write(&full_frame(1_000_000)).unwrap();
		producer.reanchor();
		let _finished = producer.finish().unwrap();

		assert!(packet(&mut track).await.is_some());
		assert!(packet(&mut track).await.is_none());
	}

	/// A codec reset starts a new pre-skip interval at the receiver too.
	#[kio::test]
	async fn reanchor_restarts_the_decoder() {
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::new(48_000, Layout::Mono),
			..Options::default()
		};
		let mut decoder_config = Encoder::new(&options.config).unwrap().catalog();
		// Every packet counts here; the consumer's warmup tests cover trimming.
		decoder_config.warmup = None;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let subscriber = broadcast.consume();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let mut audio = AudioConsumer::new(
			&subscriber,
			&decoder_config,
			"audio",
			DecodeOptions {
				delay: crate::decode::Delay {
					max: Some(Duration::from_millis(500)),
					..Default::default()
				},
				..DecodeOptions::new()
			},
		)
		.await
		.unwrap();

		producer.write(&full_frame(0)).unwrap();
		let first = decoded_frame(&mut audio)
			.await
			.unwrap()
			.expect("first packet before the reanchor");
		assert_eq!(first.data.len() / size_of::<f32>(), 960 - 312);

		producer.reanchor();
		producer.write(&full_frame(1_000_000)).unwrap();
		let _finished = producer.finish().unwrap();

		let mut resumed_frames = 0;
		while let Some(frame) = decoded_frame(&mut audio).await.unwrap() {
			if frame.timestamp.as_micros().unwrap() >= 1_000_000 {
				resumed_frames += frame.data.len() / size_of::<f32>();
			}
		}
		assert!(resumed_frames > 0, "the reanchored audio still decodes");
	}

	/// A 20 ms frame of a tone libopus codes as speech.
	fn tone() -> Vec<f32> {
		(0..960)
			.map(|sample| (sample as f32 * 440.0 * 2.0 * std::f32::consts::PI / 48_000.0).sin() * 0.5)
			.collect()
	}

	/// One second of tone, two of silence, one of tone, and one of silence, in 20 ms frames.
	fn talk() -> Vec<Vec<f32>> {
		let (tone, silence) = (tone(), vec![0.0; 960]);
		[(50, &tone), (100, &silence), (50, &tone), (50, &silence)]
			.into_iter()
			.flat_map(|(count, frame)| std::iter::repeat_n(frame.clone(), count))
			.collect()
	}

	fn micros(timestamp: Timestamp) -> u64 {
		timestamp.as_micros().unwrap() as u64
	}

	fn mono(kind: Option<super::super::Kind>) -> Config {
		Config {
			kind,
			..Config::new(48_000, Layout::Mono)
		}
	}

	/// What a mono 48 kHz producer of `kind` publishes for `frames`, 20 ms each from zero, then a
	/// 10 ms partial frame of silence before it finishes, with the activity it reported after
	/// each frame.
	async fn gated(
		kind: Option<super::super::Kind>,
		join: Duration,
		frames: &[Vec<f32>],
	) -> (Vec<moq_mux::container::Read>, Vec<Activity>) {
		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			track: Some("audio".to_string()),
			config: mono(kind),
			join,
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		let mut activity = Vec::new();
		for (index, frame) in frames.iter().enumerate() {
			producer.write(&pcm_frame(frame, index as u64 * 20_000)).unwrap();
			activity.push(producer.activity());
		}
		producer
			.write(&pcm_frame(&[0.0; 480], frames.len() as u64 * 20_000))
			.unwrap();
		let _finished = producer.finish().unwrap();

		let mut read = Vec::new();
		while let Some(item) = reader.read().await.unwrap() {
			read.push(item);
		}
		(read, activity)
	}

	/// A voice encode publishes push-to-talk's wire shape: libopus's hangover, an end where its
	/// discontinuous transmission starts, nothing for the rest of the silence, and resumed speech
	/// in a new group on the same timeline. Every join bounds the group speech ended in.
	#[tokio::test(start_paused = true)]
	async fn voice_sends_nothing_while_its_talker_is_silent() {
		use moq_mux::container::Read;

		let frames = talk();
		// The bare encoder returns libopus's keep-alives, coded frames amid the no-transmit ones,
		// so the producer has some to drop.
		let mut encoder = Encoder::new(&mono(Some(super::super::Kind::Voice))).unwrap();
		let raw: Vec<Encoded> = frames
			.iter()
			.map(|frame| crate::single(encoder.encode_all(frame).unwrap()))
			.collect();
		let first_dtx = raw.iter().position(|packet| packet.activity.is_dtx()).unwrap();
		assert!(
			raw[first_dtx..150].iter().any(|packet| packet.activity.is_active()),
			"no keep-alive in two seconds of silence"
		);
		let paused = first_dtx as u64 * 20_000;
		let second_dtx = 150 + raw[150..].iter().position(|packet| packet.activity.is_dtx()).unwrap();

		for join in [Duration::from_millis(20), Duration::from_millis(100)] {
			let (read, activity) = gated(Some(super::super::Kind::Voice), join, &frames).await;
			let ends: Vec<(usize, u64)> = (read.iter().enumerate())
				.filter_map(|(index, item)| match item {
					Read::End { end, .. } => Some((index, micros(*end))),
					_ => None,
				})
				.collect();
			assert_eq!(ends.len(), 2, "one end per pause: {read:?}");

			// The end is where libopus stopped transmitting, after its hangover.
			let (first, end) = ends[0];
			assert!(
				(paused - 20_000..=paused).contains(&end),
				"end at {end} us, transmission stopped at {paused} us"
			);
			let frame = |index: usize| match &read[index] {
				Read::Frame { group, frame, .. } => Some((*group, micros(frame.timestamp))),
				_ => None,
			};
			let (_, last) = frame(first - 1).expect("a frame before the end");
			assert_eq!(last, paused - 20_000, "the hangover is published whole");

			// Speech resumes on the running timeline, in a group of its own.
			let (resumed, at) = frame(first + 1).expect("speech after the end");
			assert_eq!(at, 3_000_000);
			assert!(
				!read[..first]
					.iter()
					.any(|item| matches!(item, Read::Frame { group, .. } if *group == resumed))
			);
			assert_eq!(
				ends[1].0 - first - 1,
				second_dtx - 150,
				"the speech and the hangover after it"
			);

			// Nothing follows the second end: the finish is silence too.
			assert_eq!(ends[1].0, read.len() - 1, "{:?}", &read[ends[1].0..]);

			// The local indicator follows what the track carries.
			assert_eq!(activity[first_dtx - 1], Activity::Active);
			assert!(activity[first_dtx..150].iter().all(|activity| activity.is_dtx()));
			assert!(activity[150..200].iter().all(|activity| activity.is_active()));
		}
	}

	/// Only voice suppresses silence: music, and audio of no known kind, publish every frame.
	#[tokio::test(start_paused = true)]
	async fn other_kinds_send_their_silence() {
		let frames = talk();
		for kind in [None, Some(super::super::Kind::Music)] {
			let (read, activity) = gated(kind, Duration::from_millis(20), &frames).await;
			let published: Vec<u64> = (read.iter())
				.filter_map(|item| match item {
					moq_mux::container::Read::Frame { frame, .. } => Some(micros(frame.timestamp)),
					_ => None,
				})
				.collect();
			let every: Vec<u64> = (0..frames.len() as u64).map(|index| index * 20_000).collect();
			assert_eq!(published[..frames.len()], every, "{kind:?}");
			// The only end is the finish's, which bounds the padded final frame.
			let ends = (read.iter())
				.filter(|item| matches!(item, moq_mux::container::Read::End { .. }))
				.count();
			assert_eq!(ends, 1, "{kind:?}");
			assert!(activity.iter().all(|activity| activity.is_active()), "{kind:?}");
		}
	}

	/// A mute while the talker is silent ends nothing new: the pause already declared its end.
	#[kio::test]
	async fn a_mute_in_a_voice_pause_adds_no_end() {
		let options = Options {
			track: Some("audio".to_string()),
			config: mono(Some(super::super::Kind::Voice)),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();
		let mut producer = Producer::new(&broadcast, catalog, Input::new(48_000, Layout::Mono), &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		for (index, frame) in talk()[..150].iter().enumerate() {
			producer.write(&pcm_frame(frame, index as u64 * 20_000)).unwrap();
		}
		assert!(producer.activity().is_dtx());
		producer.discontinuity().unwrap();
		producer.write(&pcm_frame(&tone(), 3_000_000)).unwrap();
		drop(producer);

		let mut ends = 0;
		while let Ok(Some(item)) = reader.read().await {
			match item {
				moq_mux::container::Read::End { .. } => ends += 1,
				moq_mux::container::Read::Frame { frame, .. } if ends > 0 => {
					assert_eq!(micros(frame.timestamp), 3_000_000);
				}
				_ => {}
			}
		}
		assert_eq!(ends, 1);
	}

	/// A player hears a voice pause as declared silence and decodes the speech after it.
	#[kio::test]
	async fn a_voice_pause_decodes_as_an_end() {
		let options = Options {
			track: Some("audio".to_string()),
			config: mono(Some(super::super::Kind::Voice)),
			..Options::default()
		};
		let decoder_config = Encoder::new(&options.config).unwrap().catalog();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let subscriber = broadcast.consume();
		let input = Input::new(48_000, Layout::Mono);
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		// Everything is published before the first read, so the player keeps it all.
		let decode = DecodeOptions {
			delay: crate::decode::Delay::default().with_max(Duration::from_secs(60)),
			..DecodeOptions::new()
		};
		let mut consumer = AudioConsumer::new(&subscriber, &decoder_config, "audio", decode)
			.await
			.unwrap();

		for (index, frame) in talk()[..200].iter().enumerate() {
			producer.write(&pcm_frame(frame, index as u64 * 20_000)).unwrap();
		}
		let _finished = producer.finish().unwrap();

		// Decoded frame timestamps, split at each end: the pause's, then the finish's.
		let mut spans = vec![Vec::new()];
		while let Some(read) = consumer.read().await.unwrap() {
			match read {
				crate::decode::Read::Frame(frame) => spans.last_mut().unwrap().push(micros(frame.timestamp)),
				crate::decode::Read::End { .. } => spans.push(Vec::new()),
				crate::decode::Read::Gap { .. } => panic!("a declared pause read as loss"),
			}
		}
		assert_eq!(spans.len(), 3, "{spans:?}");
		assert!(spans[0].iter().all(|at| *at < 1_400_000), "{:?}", spans[0]);
		assert_eq!(spans[1].first(), Some(&3_000_000), "speech after the pause decodes");
		assert!(spans[1].iter().all(|at| *at < 4_000_000), "{:?}", spans[1]);
	}

	// One 20 ms Opus frame at 48 kHz mono is exactly 960 f32 samples, so each
	// `write` of this drains precisely one packet (no resampler, no leftover).
	fn full_frame(timestamp_us: u64) -> Frame {
		pcm_frame(&vec![0.1; 960], timestamp_us)
	}

	fn pcm_frame(samples: &[f32], timestamp_us: u64) -> Frame {
		let data: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
		Frame::new(Timestamp::from_micros(timestamp_us).unwrap(), Bytes::from(data))
	}

	/// Publish each frame and read back the resulting packet PTS (microseconds).
	/// If `reset_before` contains an index, `reanchor()` is called before that
	/// frame's `write`.
	async fn published_pts(frames: &[Frame], reset_before: Option<usize>) -> Vec<u128> {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();

		// Input rate == Opus codec rate, so there's no resampler and sample
		// counts stay exact, making the PTS assertions deterministic.
		let input = Input {
			format: Format::F32,
			sample_rate: 48_000,
			layout: Layout::Mono,
		};
		let options = Options {
			track: Some("audio".to_string()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();

		let track = consumer.track("audio").unwrap().subscribe(None).await.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		let mut pts = Vec::new();
		for (i, frame) in frames.iter().enumerate() {
			if reset_before == Some(i) {
				producer.reanchor();
			}
			producer.write(frame).unwrap();
			let read = packet(&mut reader).await.expect("a packet per full frame");
			pts.push(read.timestamp.as_micros().unwrap());
		}
		pts
	}

	/// A join of zero would open a group per packet, so the producer refuses it
	/// before advertising a track that would never carry the requested layout.
	#[tokio::test(start_paused = true)]
	async fn a_zero_join_is_refused() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = Options {
			join: Duration::ZERO,
			..Options::default()
		};
		let Err(err) = Producer::new(&broadcast, catalog.clone(), Input::default(), &options) else {
			panic!("a zero join cannot open");
		};
		assert!(matches!(err, Error::Unsupported(_)), "unexpected error: {err:?}");
		assert!(catalog.snapshot().audio.renditions.is_empty());
	}

	/// The packet that reaches the join closes its group, so a join that isn't a
	/// whole number of packets rounds up, and one shorter than a packet groups each.
	#[kio::test]
	async fn join_packs_packets_per_group() {
		for (group_ms, expected) in [(1, [1, 1]), (30, [2, 2]), (100, [5, 5])] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();
			let input = Input {
				format: Format::F32,
				sample_rate: 48_000,
				layout: Layout::Mono,
			};
			let options = Options {
				track: Some("audio".to_string()),
				join: Duration::from_millis(group_ms),
				..Options::default()
			};
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let mut track = consumer
				.track("audio")
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(1)),
							max: Some(Duration::from_secs(1)),
						},
					)]),
				)
				.await
				.unwrap();

			for index in 0..10 {
				producer.write(&full_frame(index * 20_000)).unwrap();
			}

			let mut sizes = Vec::new();
			for _ in expected {
				let mut group = track.recv_group().await.unwrap().expect("a group");
				let mut frames = 0;
				while group.read_frame().await.unwrap().is_some() {
					frames += 1;
				}
				sizes.push(frames);
			}
			assert_eq!(sizes, expected, "group duration {group_ms} ms");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn default_groups_carry_one_hundred_milliseconds() {
		for (frame_us, packets) in [(2_500, 40), (10_000, 10), (20_000, 5), (40_000, 3)] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let input = Input {
				format: Format::F32,
				sample_rate: 48_000,
				layout: Layout::Mono,
			};
			let mut options = Options {
				track: Some("audio".into()),
				..Default::default()
			};
			options.config.layout = Layout::Mono;
			options.config.frame_duration = Duration::from_micros(frame_us);
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let mut track = consumer
				.track("audio")
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(1)),
							max: Some(Duration::from_secs(1)),
						},
					)]),
				)
				.await
				.unwrap();
			for index in 0..packets * 2 {
				producer
					.write(&pcm_frame(
						&vec![0.1; (frame_us * 48_000 / 1_000_000) as usize],
						1_000_000 + index * frame_us,
					))
					.unwrap();
			}
			for _ in 0..2 {
				let mut group = track.recv_group().await.unwrap().unwrap();
				let mut count = 0;
				while group.read_frame().await.unwrap().is_some() {
					count += 1;
				}
				assert_eq!(count, packets, "{frame_us} us packets");
			}
			let _finished = producer.finish().unwrap();
		}
	}

	/// Timeline breaks close a partial group and reset the resumed group's packet count.
	#[kio::test]
	async fn join_restarts_after_a_timeline_break() {
		for deferred in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();
			let input = Input {
				format: Format::F32,
				sample_rate: 48_000,
				layout: Layout::Mono,
			};
			let options = Options {
				track: Some("audio".to_string()),
				join: Duration::from_millis(100),
				..Options::default()
			};
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let mut track = consumer.track("audio").unwrap().subscribe(None).await.unwrap();

			for index in 0..2 {
				producer.write(&full_frame(index * 20_000)).unwrap();
			}
			let mut partial = track.recv_group().await.unwrap().expect("partial group");
			for _ in 0..2 {
				assert!(
					partial.read_frame().await.unwrap().is_some(),
					"packets forward before the group fills"
				);
			}
			assert!(partial.poll_read_frame(&kio::Waiter::noop()).is_pending());

			if deferred {
				producer.reanchor();
				assert!(partial.poll_read_frame(&kio::Waiter::noop()).is_pending());
			} else {
				producer.discontinuity().unwrap();
				for _ in 0..2 {
					assert!(
						partial.read_frame().await.unwrap().is_some(),
						"the flush's end and tail packet join the group"
					);
				}
				assert!(partial.read_frame().await.unwrap().is_none());
			}
			for index in 0..5 {
				producer.write(&full_frame(1_000_000 + index * 20_000)).unwrap();
			}
			assert!(partial.read_frame().await.unwrap().is_none());
			let mut resumed = track.recv_group().await.unwrap().expect("resumed group");
			assert_eq!(
				resumed.start, 1_000_000,
				"the resumed group starts at its first packet, in the track's microseconds"
			);
			for _ in 0..5 {
				assert!(resumed.read_frame().await.unwrap().is_some());
			}
			assert!(resumed.read_frame().await.unwrap().is_none());
		}
	}

	#[kio::test]
	async fn anchors_to_first_frame_timestamp() {
		// The first frame's timestamp becomes the anchor (regression guard: the
		// old code derived PTS purely from the sample count, always near 0).
		let pts = published_pts(&[full_frame(1_000_000)], None).await;
		assert_eq!(pts, vec![1_000_000]);
	}

	/// AAC can't signal its encoder delay, so each packet is stamped that much
	/// earlier and the first input sample still decodes at the anchor.
	#[kio::test]
	async fn aac_folds_the_encoder_delay_into_timestamps() {
		async fn pts(anchor_us: u64) -> Vec<u128> {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();

			let input = Input::new(48_000, Layout::Mono);
			let options = Options {
				track: Some("audio".to_string()),
				config: Config::from_input(crate::encode::Codec::Aac, &input),
				..Options::default()
			};
			let stub = crate::encode::backend::stub::install();
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			drop(stub);

			let track = consumer
				.track("audio")
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(1)),
							max: Some(Duration::from_secs(1)),
						},
					)]),
				)
				.await
				.unwrap();
			let mut reader = moq_mux::container::Consumer::new(
				track,
				moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
			);

			producer.write(&pcm_frame(&[0.1; 4 * 1024], anchor_us)).unwrap();
			let mut pts = Vec::new();
			for _ in 0..4 {
				pts.push(
					packet(&mut reader)
						.await
						.expect("a packet")
						.timestamp
						.as_micros()
						.unwrap(),
				);
			}
			pts
		}

		// 2112 frames of delay at 48 kHz is 44 ms, rounded down per packet.
		assert_eq!(pts(1_000_000).await, vec![956_000, 977_333, 998_666, 1_020_000]);
		// Priming can't start before zero, so a zero anchor shifts the whole timeline by the
		// deficit rather than squeezing the priming onto one stamp a decoder reads as duplicates.
		assert_eq!(pts(0).await, vec![0, 21_333, 42_666, 64_000]);
	}

	/// Group starts strictly increase, so a reanchor never stamps below where the packets before
	/// it end: an AAC resume closer than its encoder delay, or one that rewinds, shifts its
	/// timeline so the priming starts there, keeping each packet's spacing.
	#[kio::test]
	async fn a_reanchor_resumes_no_earlier_than_the_packets_before_it_end() {
		async fn pts(resume_us: u64) -> Vec<u128> {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let consumer = broadcast.consume();

			let input = Input::new(48_000, Layout::Mono);
			let options = Options {
				track: Some("audio".to_string()),
				config: Config::from_input(crate::encode::Codec::Aac, &input),
				// A group per packet, so the break follows a group that ended whole.
				join: Duration::from_millis(20),
				..Options::default()
			};
			let stub = crate::encode::backend::stub::install();
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			drop(stub);

			let track = consumer
				.track("audio")
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: Some(Duration::from_secs(1)),
							max: Some(Duration::from_secs(1)),
						},
					)]),
				)
				.await
				.unwrap();
			let mut reader = moq_mux::container::Consumer::new(
				track,
				moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
			);

			// Stamped 956_000 to 1_020_000, the last packet ending at 1_041_333.
			producer.write(&pcm_frame(&[0.1; 4 * 1024], 1_000_000)).unwrap();
			producer.reanchor();
			producer.write(&pcm_frame(&[0.1; 4 * 1024], resume_us)).unwrap();
			let mut pts = Vec::new();
			for _ in 0..8 {
				pts.push(
					packet(&mut reader)
						.await
						.expect("a packet")
						.timestamp
						.as_micros()
						.unwrap(),
				);
			}
			pts.split_off(4)
		}

		// Priming would start at 1_006_000, so the timeline shifts to start it at 1_041_333. The
		// break's marker starts there, so the group after it starts a microsecond later.
		let shifted = vec![1_041_334, 1_062_666, 1_083_999, 1_105_333];
		assert_eq!(pts(1_050_000).await, shifted);
		assert_eq!(pts(1_000_000).await, shifted);
	}

	/// Priming starting where the packets before a reanchor end lands on the break's marker, so the
	/// muxer writes its first packet a unit later. Stopping with only priming in the open group
	/// still cuts it at or past its packets, keeping the track.
	#[tokio::test(start_paused = true)]
	async fn stopping_after_priming_on_a_marker_keeps_the_track() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::from_input(crate::encode::Codec::Aac, &input),
			..Options::default()
		};
		let stub = crate::encode::backend::stub::install();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		drop(stub);

		producer.write(&pcm_frame(&[0.1; 4 * 1024], 1_000_000)).unwrap();
		producer.reanchor();
		// The codec returns two priming packets, the first stamped at 1_041_333 and written at 1_041_334.
		producer.write(&pcm_frame(&[0.1; 2 * 1024], 1_000_000)).unwrap();
		producer
			.set_active(false, Timestamp::from_micros(1_100_000).unwrap())
			.unwrap();
		producer
			.set_active(true, Timestamp::from_micros(1_100_000).unwrap())
			.unwrap();
		producer.write(&pcm_frame(&[0.1; 3 * 1024], 1_021_333)).unwrap();
		let _finished = producer.finish().unwrap();
	}

	/// A codec that holds frames returns their packets late, and each still goes out at the stamp
	/// of the frame it encoded, including the one only `finish`'s drain releases.
	#[kio::test]
	async fn held_packets_keep_their_frames_stamps() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();

		let input = Input::new(48_000, Layout::Mono);
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::from_input(crate::encode::Codec::Aac, &input),
			..Options::default()
		};
		let stub = crate::encode::backend::stub::install();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		drop(stub);

		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(Duration::from_secs(1)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		// The stub holds the third frame, so only `finish` releases it.
		producer.write(&pcm_frame(&[0.1; 3 * 1024], 1_000_000)).unwrap();
		let _finished = producer.finish().unwrap();

		let mut published = Vec::new();
		while let Some(frame) = packet(&mut reader).await {
			let index = u64::from_be_bytes(frame.payload[..].try_into().unwrap());
			published.push((index, frame.timestamp.as_micros().unwrap()));
		}
		// Each frame is stamped 2112 frames of priming early, the drain's three silent ones too.
		assert_eq!(
			published,
			vec![
				(0, 956_000),
				(1, 977_333),
				(2, 998_666),
				(3, 1_020_000),
				(4, 1_041_333),
				(5, 1_062_666),
			]
		);
	}

	/// Media Foundation restarts its stream at a flush, so `finish` codes a partial tail in the
	/// stream the full frames are in: a tail coded as a fresh stream's first frame would decode
	/// as a fade-in, overlapped wrongly with the frame before it.
	#[cfg(target_os = "windows")]
	#[kio::test]
	async fn aac_tail_joins_the_codec_stream() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();

		let input = Input::new(48_000, Layout::Mono);
		let config = Config::from_input(crate::encode::Codec::Aac, &input);
		let options = Options {
			track: Some("audio".to_string()),
			config: config.clone(),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(Duration::from_secs(1)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		let (full, tail) = (8 * 1024, 300);
		let source: Vec<f32> = (0..full + tail)
			.map(|i| 0.4 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
			.collect();
		producer.write(&pcm_frame(&source, 1_000_000)).unwrap();
		let _finished = producer.finish().unwrap();

		let catalog = crate::encode::Encoder::new(&config).unwrap().catalog();
		let mut decoder = crate::decode::Decoder::new(&catalog, &crate::decode::Config::default()).unwrap();
		let mut decoded = Vec::new();
		while let Some(frame) = packet(&mut reader).await {
			decoded.extend(
				decoder
					.decode_all(&frame.payload)
					.unwrap()
					.into_iter()
					.flat_map(|d| d.samples),
			);
		}
		decoded.extend(decoder.flush_all().unwrap().into_iter().flat_map(|d| d.samples));
		assert!(decoded.len() >= full + tail, "{} samples", decoded.len());

		let (signal, noise) = source[full..].iter().zip(&decoded[full..full + tail]).fold(
			(0.0f64, 0.0f64),
			|(signal, noise), (&a, &b)| {
				let (a, b) = (f64::from(a), f64::from(b));
				(signal + a * a, noise + (a - b) * (a - b))
			},
		);
		let snr = 10.0 * (signal / noise).log10();
		assert!(snr > 30.0, "the tail decodes at {snr:.1} dB");
	}

	/// The encoder needs no correction for the resampler's own delay: it anchors
	/// the anchor to the first input timestamp and advances by emitted samples,
	/// while `Resampler::process` drops its startup silence rather than passing it
	/// on, so the first sample published is the first sample written. Anything
	/// that let that delay through would shift every PTS on a resampled track,
	/// which no `reanchor` would ever correct.
	#[kio::test]
	async fn resampling_does_not_shift_the_first_pts() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let consumer = broadcast.consume();

		// 44.1 kHz in, and Opus only runs at 48 kHz, so this one resamples.
		let input = Input {
			format: Format::F32,
			sample_rate: 44_100,
			layout: Layout::Mono,
		};
		let options = Options {
			track: Some("audio".to_string()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();

		// A whole second goes out before the first read, so the default budget of zero
		// would shed all but the last packet and the first PTS read would be the tail's.
		let track = consumer
			.track("audio")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(1)),
						max: Some(Duration::from_secs(1)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		// A second of audio, so the filter's delay is nowhere near the whole write.
		producer.write(&pcm_frame(&vec![0.1; 44_100], 1_000_000)).unwrap();

		let first = packet(&mut reader).await.expect("a packet");
		assert_eq!(first.timestamp.as_micros().unwrap(), 1_000_000);
	}

	#[kio::test]
	async fn pts_advances_by_frame_duration_ignoring_later_timestamps() {
		// Second frame's own timestamp (way ahead) is ignored; PTS advances by
		// exactly one 20 ms frame from the anchor.
		let pts = published_pts(&[full_frame(1_000), full_frame(999_999)], None).await;
		assert_eq!(pts, vec![1_000, 1_000 + 20_000]);
	}

	#[kio::test]
	async fn reanchor_lets_the_gap_land_in_pts() {
		// Frame at t=0, then reanchor + a frame at t=5s: the 5 s idle gap must
		// appear in the PTS (otherwise audio drifts behind a wall-clock video track).
		let pts = published_pts(&[full_frame(0), full_frame(5_000_000)], Some(1)).await;
		assert_eq!(pts, vec![0, 5_000_000]);
	}

	/// `Options::track = None` derives a codec-suffixed name rather than making
	/// the caller invent one, mirroring the video side. Pins the exact name the
	/// docs promise, and that a second producer doesn't collide with the first.
	#[tokio::test(start_paused = true)]
	async fn default_options_derive_the_track_name() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

		let first = Producer::new(&broadcast, catalog.clone(), Input::default(), &Options::default()).unwrap();
		assert_eq!(first.track_name(), "0.opus");

		let second = Producer::new(&broadcast, catalog, Input::default(), &Options::default()).unwrap();
		assert_eq!(second.track_name(), "1.opus");
	}

	#[tokio::test(start_paused = true)]
	async fn retuning_updates_the_published_bitrate_in_place() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let options = Options {
			track: Some("audio".into()),
			..Options::default()
		};
		let mut producer = Producer::new(&broadcast, catalog.clone(), Input::default(), &options).unwrap();
		let before = catalog.snapshot().audio.renditions["audio"].clone();
		let bitrate = moq_net::bandwidth::Rate::from_bps(64_000);
		producer.set_bitrate(bitrate).unwrap();
		let after = catalog.snapshot();
		assert_eq!(after.audio.renditions.len(), 1);
		let mut expected = before;
		expected.bitrate = Some(64_000);
		assert_eq!(after.audio.renditions["audio"], expected);
		assert_eq!(producer.track_name(), "audio");
		assert_eq!(producer.bitrate(), bitrate);
		// Encoded-byte detection must not replace the newly configured target.
		for timestamp in [0, 20_000, 40_000] {
			producer.write(&pcm_frame(&vec![0.1; 1920], timestamp)).unwrap();
		}
		assert_eq!(catalog.snapshot().audio.renditions["audio"].bitrate, Some(64_000));
	}

	/// The rendition a producer publishes is the encoder's own catalog, so neither can drift.
	#[tokio::test(start_paused = true)]
	async fn publishes_the_encoder_catalog() {
		for codec in [crate::encode::Codec::Opus, crate::encode::Codec::Pcm] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Options {
				track: Some("audio".into()),
				config: Config {
					codec,
					..Config::default()
				},
				..Options::default()
			};
			let _producer = Producer::new(&broadcast, catalog.clone(), Input::default(), &options).unwrap();
			let published = catalog.snapshot().audio.renditions.remove("audio").unwrap();
			assert_eq!(published, Encoder::new(&options.config).unwrap().catalog(), "{codec:?}");
		}
	}

	/// A resampler holds input past the frame it completes, so a resampled rendition leaves its
	/// delay to measurement instead of stating the encoder's zero.
	#[tokio::test(start_paused = true)]
	async fn a_resampled_rendition_measures_its_delay() {
		for (rate, delay) in [(48_000, Some(Duration::ZERO)), (44_100, None)] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let options = Options {
				track: Some("audio".into()),
				..Options::default()
			};
			let input = Input::new(rate, crate::Layout::Stereo);
			let _producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
			assert_eq!(catalog.snapshot().audio.renditions["audio"].delay, delay, "{rate} Hz");
		}
	}

	/// Captured audio for [`capture_offsets`]: a device clock `ppm` fast of the host's, 10 ms
	/// buffers stamped late by up to `late_us`, and from `jump.0` seconds in, stamps moved by
	/// `jump.1` microseconds, as a host suspend (forward) or a burst of queued audio (backward).
	struct Capture {
		input_rate: u32,
		codec_rate: u32,
		ppm: f64,
		seconds: u64,
		late_us: u64,
		jump: Option<(u64, i64)>,
	}

	/// How far each packet's PTS lands from the host instant its first sample was captured, in
	/// microseconds, by when that sample was captured, in seconds.
	///
	/// The input is a ramp of its own sample index, so each packet's first sample names the input
	/// sample it holds, whatever was resampled, slipped, or dropped. PCM keeps it exact.
	async fn capture_offsets(capture: Capture) -> Vec<(f64, f64)> {
		let input = Input {
			format: Format::F32,
			sample_rate: capture.input_rate,
			layout: Layout::Mono,
		};
		let mut config = Config::from_input(super::super::Codec::Pcm, &input);
		config.sample_rate = capture.codec_rate;
		let options = Options {
			track: Some("audio".into()),
			config,
			clock: Some(Clock::Host),
			..Options::default()
		};
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		let track = consumer.track("audio").unwrap().subscribe(None).await.unwrap();
		let mut reader =
			moq_mux::container::Consumer::new(track, moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio));

		let device_rate = f64::from(capture.input_rate) * (1.0 + capture.ppm * 1e-6);
		let captured = |index: f64| {
			let at = 1.0 + index / device_rate;
			let jump = capture.jump.filter(|(from, _)| at - 1.0 >= *from as f64);
			at + jump.map_or(0.0, |(_, by)| by as f64 / 1e6)
		};
		let block = capture.input_rate as usize / 100;
		let total = capture.input_rate as usize * capture.seconds as usize;
		assert!(total < 1 << 24, "the ramp must stay exact in f32");
		// A fixed LCG, so the jitter is the same every run.
		let mut seed = 0x2545_f491_u64;
		let mut offsets = Vec::new();
		for start in (0..total).step_by(block) {
			seed = seed
				.wrapping_mul(6_364_136_223_846_793_005)
				.wrapping_add(1_442_695_040_888_963_407);
			let late = (seed >> 33) % capture.late_us.max(1);
			let at = (captured(start as f64) * 1e6) as u64 + late;
			let ramp: Vec<f32> = (start..start + block).map(|index| index as f32).collect();
			producer.write(&pcm_frame(&ramp, at)).unwrap();
			while let Some(Some(packet)) = now_or_never(packet(&mut reader)) {
				let first = captured(f64::from(f32::from_le_bytes(packet.payload[..4].try_into().unwrap())));
				offsets.push((first, packet.timestamp.as_micros().unwrap() as f64 - first * 1e6));
			}
			// One task poll per block: the simulator panics on a poll that reads ready too often.
			kio::clock::sim::yield_now().await;
		}
		offsets
	}

	/// Poll `future` once, for a reader that must not wait on packets not yet written.
	fn now_or_never<F: std::future::Future>(future: F) -> Option<F::Output> {
		let mut future = std::pin::pin!(future);
		match future
			.as_mut()
			.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
		{
			Poll::Ready(output) => Some(output),
			Poll::Pending => None,
		}
	}

	/// The worst offset from `after` seconds on, against the first packet's, in milliseconds.
	fn drift(offsets: &[(f64, f64)], after: f64) -> f64 {
		let start = offsets[0].1;
		let offsets = offsets.iter().filter(|(at, _)| *at >= after);
		offsets
			.map(|(_, offset)| (offset - start).abs() / 1e3)
			.fold(0.0, f64::max)
	}

	/// One 20 ms PCM frame: how far captured audio may drift from its video.
	const FRAME_MS: f64 = 20.0;

	/// A device clock at the 1000 ppm bound, either way, stays within a frame of its capture
	/// stamps, slipping frames at the codec's rate and resampling onto another. Uncorrected, it
	/// drifts 30 ms in these 30 s.
	#[kio::test]
	async fn capture_follows_the_device_clock_onto_the_host_clock() {
		for (input_rate, ppm) in [(48_000, 1000.0), (48_000, -1000.0), (44_100, 1000.0), (44_100, -1000.0)] {
			let offsets = capture_offsets(Capture {
				input_rate,
				codec_rate: 48_000,
				ppm,
				seconds: 30,
				late_us: 2_000,
				jump: None,
			})
			.await;
			let drift = drift(&offsets, 0.0);
			assert!(drift < FRAME_MS, "{input_rate} Hz at {ppm} ppm drifted {drift:.2} ms");
		}
	}

	/// Stamps that jump further than a ratio can slew put the PTS back on them within a second: a
	/// suspended host re-anchors so the gap lands in the PTS, and audio queued past its time is
	/// dropped until the stamps catch up, so the timeline never runs backwards.
	#[kio::test]
	async fn capture_recovers_from_a_jump_in_its_stamps() {
		for jump in [2_000_000, -500_000] {
			let offsets = capture_offsets(Capture {
				input_rate: 48_000,
				codec_rate: 48_000,
				ppm: 0.0,
				seconds: 12,
				late_us: 2_000,
				jump: Some((5, jump)),
			})
			.await;
			let recovered = 1.0 + 5.0 + jump.max(0) as f64 / 1e6 + 1.1;
			let drift = drift(&offsets, recovered);
			assert!(drift < FRAME_MS, "a {jump} us jump left {drift:.2} ms");
			let stamps: Vec<f64> = offsets.iter().map(|(at, offset)| at * 1e6 + offset).collect();
			assert!(stamps.is_sorted(), "a {jump} us jump moved the PTS backwards");
		}
	}

	/// The room a zero-epoch AAC timeline makes for its priming is a fixed offset, not drift: a
	/// device on the host clock resamples the same number of frames whether its timeline shifted
	/// or not. Steering the 44 ms out would slew it at the ratio bound for some 20 s and wind a
	/// false rate into the loop.
	#[kio::test]
	async fn capture_steers_past_the_priming_room() {
		fn produced(epoch_us: u64) -> u64 {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let input = Input::new(48_000, Layout::Mono);
			let options = Options {
				track: Some("audio".to_string()),
				config: Config::from_input(crate::encode::Codec::Aac, &input),
				clock: Some(Clock::Host),
				..Options::default()
			};
			let _stub = crate::encode::backend::stub::install();
			let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
			let block = [0.1; 480];
			for index in 0..2_000u64 {
				producer.write(&pcm_frame(&block, epoch_us + index * 10_000)).unwrap();
			}
			producer.frames_produced
		}

		let shifted = produced(0);
		let unshifted = produced(1_000_000);
		assert!(
			shifted.abs_diff(unshifted) < 1024,
			"the priming room was steered out: {shifted} frames against {unshifted}"
		);
	}
}
