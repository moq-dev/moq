//! Encode raw frames and publish them as a moq video track, following the uplink's grant.

use std::sync::Arc;
use std::task::Poll;

use moq_mux::catalog::hang::CatalogExt;
use moq_mux::rate;
use moq_net::bandwidth::Rate;

use super::Sink;
use super::encoder::{Codec, Config};
use super::publisher::Publisher;
use crate::{Error, Frame};

/// Encode and publication policy for [`Producer`].
///
/// `#[non_exhaustive]`: construct via [`Options::new`] and set fields, so new knobs can be added
/// without breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Options {
	/// Track name to publish under. `None` derives a unique one from the codec (`0.avc3`, then
	/// `1.avc3`, ...). Subscribers find it through the catalog either way.
	pub track: Option<String>,
	/// The encoder: the geometry every written frame has, the codec, the backend, and the
	/// [`bitrate`](Config::bitrate), which is the ceiling the grant never raises it past.
	pub config: Config,
	/// The connection's bandwidth, as an allocator over
	/// [`Session::send_bandwidth`](moq_net::Session::send_bandwidth) (or
	/// `moq_tokio::Connection::send_bandwidth`, which survives reconnects).
	///
	/// The track reserves its ceiling against it and, while someone watches, retunes the encoder
	/// to its share between frames, per the default [`rate::Policy`], so a closing uplink gets a
	/// softer picture instead of a stalled one. Pass the same allocator to every sender on the
	/// connection, audio included, so their bitrates sum to the uplink instead of each matching it.
	///
	/// Defaults to [`Allocator::unlimited`](moq_net::bandwidth::Allocator::unlimited), which holds
	/// the ceiling regardless of congestion.
	pub bandwidth: moq_net::bandwidth::Allocator,
	/// The next lower rendition of the same source, when this one is encoded beside it.
	///
	/// Makes this rendition a simulcast rung: while the grant can no longer fund it, it stops
	/// encoding, drops what is written to it, and advertises itself disabled, so the lower
	/// renditions keep their share, and it resumes on a keyframe once the grant recovers. It takes
	/// the track priority one below the lower rendition's, so the allocator fills that one first.
	/// Needs a [`bandwidth`](Self::bandwidth) to follow, and a ceiling above the lower one's.
	/// While nobody watches it, it still follows the grant, so the catalog keeps saying whether the
	/// connection could fund it, but closes its encoder unless it [retains](Self::retain).
	pub lower: Option<Rung>,
	/// Encode frames written while nobody watches, so a late viewer or fetch finds the recent
	/// past in the track's cache, as an always-on capture does.
	///
	/// Off by default: an unwatched rendition drops what is written and closes its encoder until
	/// the next viewer. One with a [`lower`](Self::lower) rendition still follows its grant while
	/// retaining, so it keeps nothing written while the connection cannot fund it.
	pub retain: bool,
}

impl Options {
	/// Encode with `config`, holding its bitrate.
	pub fn new(config: Config) -> Self {
		Self {
			track: None,
			config,
			bandwidth: moq_net::bandwidth::Allocator::unlimited(),
			lower: None,
			retain: false,
		}
	}
}

/// A rendition's place in a simulcast ladder, from [`Producer::rung`], which the next
/// rendition up takes as its [`Options::lower`].
///
/// Watches the rendition without keeping it publishing: once it finishes or drops, the rung
/// above has nothing to fall back to and never disables.
#[derive(Clone)]
pub struct Rung {
	ceiling: kio::Consumer<Rate>,
	priority: i8,
}

impl std::fmt::Debug for Rung {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Rung")
			.field("ceiling", &*self.ceiling.read())
			.field("priority", &self.priority)
			.finish()
	}
}

impl Rung {
	/// The rendition's current ceiling, or `None` once it ended. Arms `waiter` for either change.
	fn ceiling(&self, waiter: &kio::Waiter) -> Option<Rate> {
		match self.ceiling.poll(waiter, |_| Poll::<()>::Pending) {
			Poll::Pending => Some(*self.ceiling.read()),
			// The closure never completes, so this is the channel closing.
			Poll::Ready(_) => None,
		}
	}
}

/// What a [`Producer`]'s encoder is doing.
enum Encoding {
	/// Encoding every frame written.
	Open(Sink),
	/// Between viewers or sources, or after a break. The next frame to encode reopens it.
	Idle,
	/// Stopped while the grant cannot fund this rung: frames written are dropped until it resumes.
	Disabled,
}

/// Encode raw [`Frame`]s and publish them as a moq video track (avc3 / hev1 by codec).
///
/// The counterpart of `moq_audio::encode::Producer`: it owns its encoder, registers the catalog
/// rendition at construction, probed from the encoder so a subscriber can discover the track
/// before a frame is written, and follows the [`bandwidth`](Options::bandwidth) grant between
/// frames. [`Publisher`] is the layer below, for frames you encoded yourself.
///
/// While nobody watches, writes close the encoder and leave the rendition advertised, unless it
/// [retains](Options::retain) the recent past. The first write with a viewer reopens on a keyframe
/// at the current grant. An unwatched [simulcast rung](Options::lower) keeps following its share,
/// so one disabled under congestion is advertised again once it is funded.
///
/// The `async` methods are not cancel-safe, as [`Sink`]'s are not: a cancelled one leaves the
/// encoder refusing every later call, so drop the producer instead.
pub struct Producer {
	publisher: Publisher,
	encoding: Encoding,
	/// The encoder settings, whose bitrate is the ceiling, to reopen with.
	config: Config,
	/// The ceiling, which caps every grant. A channel, so a rung above this rendition wakes when
	/// it moves and when this rendition ends.
	ceiling: kio::Producer<Rate>,
	/// The track priority, which a higher rung takes one below.
	priority: i8,
	lower: Option<Rung>,
	/// Reserves against the track a decoder identity change moves the rendition to.
	allocator: moq_net::bandwidth::Allocator,
	/// This rendition's claim on the track named by `demand`.
	reservation: Arc<moq_net::bandwidth::Reservation>,
	/// The track `reservation` claims on, which stays the published one until a frame moves it.
	demand: moq_net::track::Demand,
	/// `None` once retired: the grant ended for good, so the encoder holds its rate.
	grant: Option<rate::Grant>,
	/// What the encoder produces, or reopens at.
	target: rate::Target,
	/// Whether the last write had a viewer, to mark the break and settle the grant once it leaves.
	watched: bool,
	/// Whether nothing has been published since the last break marker, which a second break
	/// would only repeat.
	marked: bool,
	/// Whether a resume's encoder refused the funded rate, so this rung now resumes only at its
	/// full ceiling, which needs no retune, rather than overshoot a partial grant.
	ceiling_only: bool,
	/// The soonest a resume at the ceiling that failed is tried again, a grant's retry step later.
	resume_retry: Option<kio::clock::Instant>,
	/// Whether the grant is being followed with nothing written, so a resume re-enables the rung
	/// without opening an encoder nobody would feed.
	unwritten: bool,
	/// [`Options::retain`].
	retain: bool,
}

/// An encoder opened for a track not yet published: the slow, fallible half of
/// [`Producer::new`].
///
/// Opening a codec, a hardware one above all, can take long enough that a caller serializing
/// its publishes behind a lock should not hold it meanwhile. Open here first, then
/// [`publish`](Self::publish) or serve a [`requested`](Self::requested) track under the lock.
/// Success never waits on the codec. On failure, dropping the encoder can wait for its worker
/// to shut down while the caller still holds the lock.
pub struct Opened {
	track: Option<String>,
	config: Config,
	/// Probed from the encoder, so it says what the first keyframe will.
	rendition: hang::catalog::VideoConfig,
	sink: Sink,
	bandwidth: moq_net::bandwidth::Allocator,
	lower: Option<Rung>,
	retain: bool,
}

impl Opened {
	/// Open the encoder `options` describe. An unsupported codec, resolution, or backend fails
	/// here, before any track exists.
	pub async fn new(options: Options) -> Result<Self, Error> {
		let Options {
			track,
			config,
			bandwidth,
			lower,
			retain,
		} = options;
		let ceiling = config.resolved_bitrate();
		if let Some(below) = lower.as_ref().and_then(|lower| lower.ceiling(&kio::Waiter::noop()))
			&& below >= ceiling
		{
			return Err(Error::UnsupportedConfig(format!(
				"the lower rendition's {} bps is not below this one's {} bps",
				below.as_bps(),
				ceiling.as_bps()
			)));
		}
		// Both before the track exists: a config this machine can't encode fails without leaving
		// a track advertised that will never carry frames. The probe closes its encoder before this
		// one opens, so only one codec session is live.
		let rendition = config.probe().await?;
		let sink = Sink::open(&config).await?;
		Ok(Self {
			track,
			config,
			rendition,
			sink,
			bandwidth,
			lower,
			retain,
		})
	}

	/// Publish a track for the encoder in `broadcast`, registering its rendition in `catalog`
	/// immediately, as [`Producer::new`] does.
	pub fn publish<E: CatalogExt>(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer<E>,
	) -> Result<Producer, Error> {
		let name = self.track.clone();
		let codec = self.config.codec;
		self.publish_on(catalog, |info| match name {
			Some(name) => Ok(broadcast.create_track(name, info).ok_or(moq_net::Error::Duplicate)?),
			None => Ok(broadcast.unique_track(suffix(codec), info)),
		})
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
			Some(_) => Err(Error::UnsupportedConfig("a requested track is already named".into())),
			None => self.publish_on(catalog, |info| {
				let name = request.as_ref().expect("accepted once").name();
				if claims.is_claimed::<hang::catalog::VideoConfig>(name) {
					return Err(moq_mux::Error::from(hang::Error::Duplicate(name.to_owned())).into());
				}
				Ok(accepted(request.take().expect("accepted once"), info)?)
			}),
		};
		// Not accepted: the subscribers waiting on it learn it won't be served. `NotFound`, not
		// `Unsupported`, which moq-lite sends as a retryable `Internal`, so a relay would ask again.
		if let (Err(_), Some(request)) = (&published, request) {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
		}
		published
	}

	/// Publish the encoder on the track `create` makes from its info.
	fn publish_on<E: CatalogExt>(
		self,
		catalog: moq_mux::catalog::Producer<E>,
		create: impl FnOnce(moq_net::track::Info) -> Result<moq_net::track::Producer, Error>,
	) -> Result<Producer, Error> {
		let priority = self
			.lower
			.as_ref()
			.map_or(hang::catalog::PRIORITY.video, |lower| lower.priority.saturating_sub(1));
		let track = create(catalog.track_info(priority))?;
		let mut producer =
			Producer::with_track(track, &catalog, self.config, self.rendition, self.bandwidth, self.lower)?;
		producer.retain = self.retain;
		producer.encoding = Encoding::Open(self.sink);
		Ok(producer)
	}
}

impl Producer {
	/// Open the encoder and publish a track for it in `broadcast`, registering its rendition in
	/// `catalog` immediately.
	///
	/// The rendition comes from [`Config::probe`], so it says what the first keyframe will. An
	/// unsupported codec, resolution, or backend fails here, before the track exists. [`Opened`]
	/// splits the codec open from the publish.
	pub async fn new<E: CatalogExt>(
		broadcast: &moq_net::broadcast::Producer,
		catalog: moq_mux::catalog::Producer<E>,
		options: Options,
	) -> Result<Self, Error> {
		Opened::new(options).await?.publish(broadcast, catalog)
	}

	/// Open the encoder and publish the track a subscriber's `request` asks for, registering its
	/// rendition in `catalog` immediately, as [`new`](Self::new) does.
	///
	/// This is how an on-demand publisher serves a track asked for again after its last producer
	/// dropped while read: serve it with the options it was first published with. Its readers
	/// hold the track info they set, so options that change it (such as the priority a
	/// [`lower`](Options::lower) rung sets) end the track with
	/// [`MalformedTrack`](moq_net::Error::MalformedTrack) and fail here. Nothing checks the rest: its
	/// readers also decode with the codec settings they were first given, so keep those too. The
	/// request names the track, so [`Options::track`] must be `None`. A config this machine can't
	/// encode, or a name the catalog already gives another rendition, rejects the request with
	/// [`NotFound`](moq_net::StreamError::NotFound) before it is accepted.
	pub async fn requested<E: CatalogExt>(
		request: moq_net::track::Request,
		catalog: moq_mux::catalog::Producer<E>,
		options: Options,
	) -> Result<Self, Error> {
		// Checked before the codec opens, which would be wasted.
		let opened = match options.track {
			Some(_) => Err(Error::UnsupportedConfig("a requested track is already named".into())),
			None => Opened::new(options).await,
		};
		match opened {
			Ok(opened) => opened.requested(request, catalog),
			Err(err) => {
				request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
				Err(err)
			}
		}
	}

	/// Publish `rendition` on `track` with no encoder open yet: the next frame written, or
	/// [`open`](Self::open), opens one.
	pub(crate) fn with_track<E: CatalogExt>(
		track: moq_net::track::Producer,
		catalog: &moq_mux::catalog::Producer<E>,
		mut config: Config,
		rendition: hang::catalog::VideoConfig,
		allocator: moq_net::bandwidth::Allocator,
		lower: Option<Rung>,
	) -> Result<Self, Error> {
		let priority = track.info().priority;
		// A refused rendition drops the track unfinished.
		let publisher = Publisher::new(
			track,
			catalog.reserve().with_interval(config.effective_join()),
			rendition,
		)?;
		let ceiling = config.resolved_bitrate();
		config.bitrate = Some(ceiling);
		let demand = publisher.demand();
		let reservation = Arc::new(allocator.reserve(&demand, ceiling));
		let grant = rate::Grant::new(reservation.consume(), policy(ceiling, lower.as_ref()));
		publisher.report_bitrate(ceiling);
		Ok(Self {
			publisher,
			encoding: Encoding::Idle,
			config,
			ceiling: kio::Producer::new(ceiling),
			priority,
			lower,
			allocator,
			reservation,
			demand,
			grant: Some(grant),
			target: rate::Target::Enabled(ceiling),
			watched: false,
			marked: false,
			ceiling_only: false,
			resume_retry: None,
			unwritten: false,
			retain: false,
		})
	}

	/// A watch-only handle to the published track's subscriber demand. A frame that changes the
	/// decoder identity, such as a resume at a ceiling past the declared level, moves the
	/// rendition to a newly named track, so read this again after [`write`](Self::write).
	pub fn demand(&self) -> moq_net::track::Demand {
		self.publisher.demand()
	}

	/// The open encoder's backend name, such as `openh264` or `vaapi`, or `None` while no
	/// encoder is open.
	pub fn name(&self) -> Option<&str> {
		match &self.encoding {
			Encoding::Open(sink) => Some(sink.name()),
			Encoding::Idle | Encoding::Disabled => None,
		}
	}

	/// The open encoder's effective settings, or `None` while no encoder is open.
	/// Like [`name`](Self::name), this can change when a write reopens the encoder.
	pub fn applied(&self) -> Option<super::Applied> {
		match &self.encoding {
			Encoding::Open(sink) => Some(sink.applied()),
			Encoding::Idle | Encoding::Disabled => None,
		}
	}

	/// This rendition's place in a simulcast ladder, for the next rendition up to take as its
	/// [`Options::lower`].
	pub fn rung(&self) -> Rung {
		Rung {
			ceiling: self.ceiling.consume(),
			priority: self.priority,
		}
	}

	/// This track's claim on the [`bandwidth`](Options::bandwidth) allocator, whose
	/// [`rate`](moq_net::bandwidth::Reservation::rate) is the grant the encoder follows. A frame
	/// that moves the rendition to a new track claims on that one instead, so read this again
	/// after [`write`](Self::write).
	pub fn reservation(&self) -> &Arc<moq_net::bandwidth::Reservation> {
		&self.reservation
	}

	/// The bitrate the encoder produces at, or `None` while a rung is disabled.
	pub fn bitrate(&self) -> Option<Rate> {
		match self.target {
			rate::Target::Enabled(bitrate) => Some(bitrate),
			rate::Target::Disabled => None,
		}
	}

	/// Encode and publish one frame at its own timestamp, at the configured size.
	///
	/// Follows any grant change first, so the encoder retunes between frames rather than mid-
	/// encode. A backend that pipelines publishes an earlier frame's output here, so a call that
	/// publishes nothing is normal. A disabled rung drops the frame. Unless the rendition
	/// [retains](Options::retain) them, unwatched writes drop the frame and close the encoder until
	/// the next viewer, so wait for [`demand`](Self::demand) before writing a finite clip.
	///
	/// Takes the frame as anything that can become an [`Arc`], like [`Sink::encode`], so a
	/// source fanning one frame out to a ladder hands each rung a clone of the handle.
	pub async fn write(&mut self, frame: impl Into<Arc<Frame>>) -> Result<(), Error> {
		if self.retain {
			return self.write_captured(frame.into()).await;
		}
		if !self.demand.wanted() {
			// Construction already opened an encoder, even before the first viewer.
			let drained = self.close().await;
			self.unwatched().await?;
			return drained;
		}
		self.write_watched(frame).await
	}

	/// Keep the rendition ready for its next viewer once its encoder closed.
	///
	/// A rung keeps following the grant: one disabled under congestion loses its viewers to the
	/// rendition below, so it re-enables once funded for them to come back. Its encoder opens on
	/// the next watched write. A rendition with no [`lower`](Options::lower) one ignores the grant
	/// until then.
	async fn unwatched(&mut self) -> Result<(), Error> {
		// Only a viewer leaving a running stream needs a break in the timeline.
		if std::mem::take(&mut self.watched) {
			if self.lower.is_none() {
				self.rest().await;
			}
			self.mark()?;
		}
		if self.lower.is_some() {
			self.unwritten = true;
			self.follow().await;
			self.unwritten = false;
		}
		Ok(())
	}

	/// Encode whether or not anyone watches, for a [retained](Options::retain) rendition and for
	/// a capture, which selects its own frames.
	///
	/// History nobody watches is encoded at the ceiling, except a simulcast rung's: its share
	/// decides whether it encodes at all, so it follows the grant throughout.
	pub(super) async fn write_captured(&mut self, frame: Arc<Frame>) -> Result<(), Error> {
		if self.lower.is_none() && !self.demand.wanted() {
			if std::mem::take(&mut self.watched) {
				self.rest().await;
			}
			return self.encode(frame).await;
		}
		self.write_watched(frame).await
	}

	async fn write_watched(&mut self, frame: impl Into<Arc<Frame>>) -> Result<(), Error> {
		self.watched = true;
		self.follow().await;
		self.encode(frame).await
	}

	async fn encode(&mut self, frame: impl Into<Arc<Frame>>) -> Result<(), Error> {
		if let Encoding::Idle = self.encoding {
			let wanted = self.bitrate().unwrap_or(*self.ceiling.read());
			if let Some(sink) = self.reopen(wanted).await? {
				self.encoding = Encoding::Open(sink);
			}
		}
		let Encoding::Open(sink) = &mut self.encoding else {
			return Ok(());
		};
		// Publish earlier frames drained during a failed input wait before returning the error.
		let encoded = sink.encode(frame).await;
		encoded.and(self.publish_ready())
	}

	/// Cut a new group at the next written frame.
	///
	/// Optional: the encoder already keyframes every [`join`](Config::join), and each of those cuts
	/// a group. Reach for it to place a boundary the encoder cannot see, such as a scene change.
	/// Fails when the encoder cannot force a keyframe, leaving groups to that interval. A stopped
	/// encoder opens with a keyframe anyway, so this does nothing then.
	pub async fn cut(&mut self) -> Result<(), Error> {
		match &mut self.encoding {
			Encoding::Open(sink) => sink.cut().await,
			Encoding::Idle | Encoding::Disabled => Ok(()),
		}
	}

	/// Set the ceiling to `bitrate`, retuning the encoder to it from roughly the next frame. No
	/// keyframe is forced. The reservation moves with it, so a later grant never retunes above it.
	///
	/// Some backends cannot raise past the bitrate they opened at (openh264), so configure the
	/// highest you will ask for and adapt downwards. A refused rate, such as
	/// [`Error::BitrateUnsupported`] or openh264's raise past its opening rate, changes nothing:
	/// the encoder keeps encoding at its current rate. Only [`Error::CodecGone`] means it stopped.
	pub async fn set_bitrate(&mut self, bitrate: Rate) -> Result<(), Error> {
		if let Encoding::Open(sink) = &mut self.encoding {
			sink.set_bitrate(bitrate).await?;
		}
		if !matches!(self.encoding, Encoding::Disabled) {
			self.target = rate::Target::Enabled(bitrate);
			self.publisher.report_bitrate(bitrate);
		}
		self.config.bitrate = Some(bitrate);
		if let Ok(mut ceiling) = self.ceiling.write() {
			*ceiling = bitrate;
		}
		self.reservation.update(bitrate);
		// The grant follows from the rate the encoder applied itself, even when the ceiling is
		// unchanged and the policy with it, so a grant below it retunes back down.
		if let Some(grant) = self.grant.as_mut() {
			grant.set_policy(policy(bitrate, self.lower.as_ref()));
			if !matches!(self.encoding, Encoding::Disabled) {
				grant.assume(rate::Target::Enabled(bitrate));
			}
		}
		Ok(())
	}

	/// Mark a break in the published timeline: what is written next does not continue what came
	/// before.
	///
	/// Call this when the source stops rather than merely pausing between frames, such as a
	/// paused game or a source switch. The encoder drains into the track and closes, so what
	/// resumes opens a group with a keyframe from a fresh one. Errors when the drain fails, after
	/// the break is marked anyway: only those last frames are lost.
	pub async fn discontinuity(&mut self) -> Result<(), Error> {
		let drained = self.close().await;
		self.mark()?;
		drained
	}

	/// Drain the encoder into the track and finish it.
	///
	/// Consumes the producer, releasing the encoder and the bandwidth claim.
	/// A returned [`moq_mux::Hold`] keeps an unretained track published. A catalog-retained track
	/// returns `None` and is released by history eviction. A drain that fails drops the track
	/// unfinished instead, since a clean end promises a subscriber everything the publisher produced.
	///
	/// `end` declares where the video stops, exclusive, when the source knows: later than every
	/// frame, those the drain publishes included, or the finish fails. Without it nothing guesses
	/// one from the framerate, so a track with frames returns a hold. A track nobody watched has no
	/// frames, so with an `end` it leaves the catalog at once and frees its name.
	pub async fn finish(self, end: impl Into<Option<moq_net::Timestamp>>) -> Result<Option<moq_mux::Hold>, Error> {
		let end = end.into();
		let Self {
			mut publisher,
			encoding,
			ceiling,
			reservation,
			..
		} = self;
		// The claim goes before the drain, so siblings can take the room while the last frames go
		// out, and the ceiling closes, so a rung above stops counting on this one now.
		drop((ceiling, reservation));
		let drained = match encoding {
			Encoding::Open(mut sink) => {
				async {
					sink.flush().await?;
					while let Some(encoded) = sink.receive()? {
						publisher.publish(&encoded)?;
					}
					Ok::<_, Error>(())
				}
				.await
			}
			Encoding::Idle | Encoding::Disabled => Ok(()),
		};
		// A failed drain drops the publisher, and with it the track, unfinished.
		drained?;
		// Only now, so `end` is checked against the frames the encoder still held.
		publisher.finish(end)
	}
}

/// What the capture driver needs beyond the public API: it sizes the encoder to each camera it
/// opens, and releases the encoder with its camera rather than on a drain.
#[cfg(capture)]
impl Producer {
	/// Encode at `config` from the next frame written, for a capture's source reopened at
	/// whatever mode it negotiated. Call it once the encoder stopped: the next write opens one.
	///
	/// The ceiling and its claim follow the mode, and rate control starts over from the ceiling,
	/// enabled, since what the link did while the source was closed says little about now.
	pub(crate) fn configure(&mut self, mut config: Config) -> Result<(), Error> {
		let ceiling = config.resolved_bitrate();
		config.bitrate = Some(ceiling);
		self.config = config;
		if let Ok(mut current) = self.ceiling.write() {
			*current = ceiling;
		}
		self.reservation.update(ceiling);
		if self.grant.is_some() {
			self.grant = Some(rate::Grant::new(
				self.reservation.consume(),
				policy(ceiling, self.lower.as_ref()),
			));
		}
		if let Encoding::Disabled = self.encoding {
			self.publisher.set_enabled(true)?;
		}
		self.encoding = Encoding::Idle;
		self.target = rate::Target::Enabled(ceiling);
		self.watched = false;
		// Another mode can land on another backend, which may retune where this one refused.
		self.ceiling_only = false;
		self.resume_retry = None;
		self.publisher.report_bitrate(ceiling);
		Ok(())
	}

	/// [`discontinuity`](Self::discontinuity), for a capture whose source stopped. A failed drain
	/// only logs, as [`skip`](Self::skip)'s does. Errors only when the break cannot be marked, as
	/// the track has closed.
	pub(crate) async fn stop(&mut self) -> Result<(), Error> {
		self.close_logged().await;
		self.mark()
	}

	/// Pass over a source frame nobody watches, as an unwatched [`write`](Self::write) does. A
	/// failed drain only logs: it costs the last frames, and the next frame written opens a fresh
	/// encoder, so it never takes down the renditions beside this one.
	pub(crate) async fn skip(&mut self) -> Result<(), Error> {
		self.close_logged().await;
		self.unwatched().await
	}

	async fn close_logged(&mut self) {
		if let Err(err) = self.close().await {
			tracing::warn!(track = %self.demand.name(), error = %err, "failed to drain a stopped rendition's encoder");
		}
	}

	/// Close the encoder without draining it and mark the break, for a capture that cancelled an
	/// encode mid-call: the encoder refuses every call after that, so it cannot drain.
	pub(crate) fn release(&mut self) -> Result<(), Error> {
		if let Encoding::Open(_) = self.encoding {
			self.encoding = Encoding::Idle;
		}
		self.mark()
	}

	/// The group a subscriber wants past the largest published; see [`Publisher::wanted`].
	pub(crate) fn wanted(&self) -> Option<u64> {
		self.publisher.wanted()
	}

	/// Report source frames the encoder never saw, in the catalog's stats.
	pub(crate) fn report_skipped(&self, frames: u64) {
		self.publisher.report_skipped(frames);
	}
}

impl Producer {
	/// Publish every access unit the encoder has ready, then move the claim to the track the
	/// rendition is on now, even when publishing failed, so it never stays on an ended track.
	fn publish_ready(&mut self) -> Result<(), Error> {
		let published = match &mut self.encoding {
			Encoding::Open(sink) => Self::publish_from(sink, &mut self.publisher, &mut self.marked),
			Encoding::Idle | Encoding::Disabled => Ok(()),
		};
		self.follow_track();
		published
	}

	fn publish_from(sink: &mut Sink, publisher: &mut Publisher, marked: &mut bool) -> Result<(), Error> {
		while let Some(encoded) = sink.receive()? {
			publisher.publish(&encoded)?;
			*marked = false;
		}
		Ok(())
	}

	/// Drain the encoder and close it, so the next frame written opens a fresh one. A disabled
	/// rung stays disabled, still dropping what is written until the grant resumes it.
	async fn close(&mut self) -> Result<(), Error> {
		match std::mem::replace(&mut self.encoding, Encoding::Idle) {
			Encoding::Open(sink) => self.drain(sink).await,
			Encoding::Idle => Ok(()),
			Encoding::Disabled => {
				self.encoding = Encoding::Disabled;
				Ok(())
			}
		}
	}

	/// Flush `sink` and publish its tail, closing it.
	async fn drain(&mut self, mut sink: Sink) -> Result<(), Error> {
		sink.flush().await?;
		let published = Self::publish_from(&mut sink, &mut self.publisher, &mut self.marked);
		self.follow_track();
		published
	}

	/// Publish the break marker, unless nothing was published since the last one.
	fn mark(&mut self) -> Result<(), Error> {
		if !self.marked {
			self.publisher.discontinuity()?;
			self.marked = true;
		}
		Ok(())
	}

	/// A frame whose decoder identity differs from the declared one publishes under a new name
	/// and ends the old track. The claim moves there, following on from the current target.
	fn follow_track(&mut self) {
		let demand = self.publisher.demand();
		if demand.name() == self.demand.name() {
			return;
		}
		tracing::info!(track = %demand.name(), "video moved to a new track");
		let ceiling = *self.ceiling.read();
		self.reservation = Arc::new(self.allocator.reserve(&demand, ceiling));
		self.demand = demand;
		if let Some(grant) = self.grant.as_mut() {
			let mut moved = rate::Grant::new(self.reservation.consume(), grant.policy().clone());
			moved.assume(self.target);
			*grant = moved;
		}
		// The new track's stats start empty.
		if let rate::Target::Enabled(bitrate) = self.target {
			self.publisher.report_bitrate(bitrate);
		}
	}

	/// Apply every target the grant has due.
	///
	/// A target that fails to apply is taken back and asked for again a ramp step later, so an
	/// encoder that cannot retune at all costs one attempt per step while the grant moves.
	async fn follow(&mut self) {
		self.resume_at_ceiling().await;

		let noop = kio::Waiter::noop();
		// Each target is one the grant would not hand out again without a new grant, a deadline,
		// or a failure, all of which leave it pending until the next write.
		loop {
			// Copied out first, so this rung's lock is released before the lower rung's is taken.
			let ceiling = *self.ceiling.read();
			let policy = policy(ceiling, self.lower.as_ref());
			let Some(grant) = self.grant.as_mut() else { return };
			grant.set_policy(policy);
			let target = match grant.poll_next(&noop) {
				Poll::Pending => return,
				Poll::Ready(Ok(target)) => target,
				Poll::Ready(Err(_)) => {
					tracing::debug!("bandwidth grant ended; holding the current encoder bitrate");
					self.grant = None;
					return;
				}
			};
			if let Err(err) = self.apply(target).await {
				tracing::warn!(error = %err, ?target, "failed to follow the bandwidth grant");
				if let Some(grant) = self.grant.as_mut() {
					grant.failed();
				}
				return;
			}
			// A deferred resume told the grant the rung is still off, so it would only offer the
			// same resume again: wait for the next write.
			if matches!(target, rate::Target::Enabled(_)) && matches!(self.encoding, Encoding::Disabled) {
				return;
			}
			tracing::debug!(?target, "followed the bandwidth grant");
		}
	}

	/// Resume a rung that only resumes at its ceiling, once its slice of the grant covers it.
	async fn resume_at_ceiling(&mut self) {
		if !self.ceiling_only || self.grant.is_none() || !matches!(self.encoding, Encoding::Disabled) {
			return;
		}
		let ceiling = *self.ceiling.read();
		if !self.reservation.rate().is_some_and(|rate| rate >= ceiling) {
			return;
		}
		let now = kio::clock::now();
		if self.resume_retry.is_some_and(|retry| now < retry) {
			return;
		}
		let target = rate::Target::Enabled(ceiling);
		match self.apply(target).await {
			Ok(()) => {
				self.resume_retry = None;
				if let Some(grant) = self.grant.as_mut() {
					grant.assume(target);
				}
			}
			// Retried a step later, as a failed grant target is, rather than on every frame.
			Err(err) => {
				tracing::warn!(error = %err, bitrate = ceiling.as_bps(), "failed to resume at the ceiling");
				self.resume_retry = now.checked_add(rate::RETRY);
			}
		}
	}

	/// Leave a rung disabled and tell the grant so, which then offers its resume again from the
	/// current estimate.
	fn defer_resume(&mut self) {
		if let Some(grant) = self.grant.as_mut() {
			grant.assume(rate::Target::Disabled);
		}
	}

	/// Reset the target and rate control for the next viewer, without reopening an idle encoder.
	async fn rest(&mut self) {
		// Retired: the grant is gone, and the encoder holds its rate.
		if self.grant.is_none() {
			return;
		}
		let ceiling = *self.ceiling.read();
		if let Err(err) = self.apply(rate::Target::Enabled(ceiling)).await {
			// The grant still matches the rate the encoder kept, so the next viewer follows on from it.
			tracing::warn!(error = %err, bitrate = ceiling.as_bps(), "failed to rest the encoder bitrate");
			return;
		}
		self.grant = Some(rate::Grant::new(self.reservation.consume(), policy(ceiling, None)));
	}

	/// Apply a rate-control target, leaving the rendition as it was when that fails.
	///
	/// A disable drains the encoder into the track and closes it; a resume reopens one, whose
	/// first frame is a keyframe on every backend.
	async fn apply(&mut self, target: rate::Target) -> Result<(), Error> {
		match (target, &mut self.encoding) {
			(rate::Target::Disabled, Encoding::Disabled) => Ok(()),
			(rate::Target::Disabled, _) => {
				// The catalog first, the only step that leaves the rendition as it was when it fails.
				// After it the encoder goes whatever the drain reports, so the catalog never
				// advertises a rendition whose frames are dropped.
				self.publisher.set_enabled(false)?;
				self.target = rate::Target::Disabled;
				let drained = match std::mem::replace(&mut self.encoding, Encoding::Disabled) {
					Encoding::Open(sink) => self.drain(sink).await,
					Encoding::Idle | Encoding::Disabled => Ok(()),
				};
				// The encoder is gone either way, so a lost tail only costs those frames.
				if let Err(err) = drained {
					tracing::warn!(error = %err, "failed to drain a disabled rendition's encoder");
				}
				self.mark()
			}
			(rate::Target::Enabled(bitrate), Encoding::Open(sink)) => {
				sink.set_bitrate(bitrate).await?;
				self.target = target;
				self.publisher.report_bitrate(bitrate);
				Ok(())
			}
			// Applied when the next frame reopens the encoder.
			(rate::Target::Enabled(bitrate), Encoding::Idle) => {
				self.target = target;
				self.publisher.report_bitrate(bitrate);
				Ok(())
			}
			// A resume. One deferred leaves the grant agreeing the rung is off, and
			// `resume_at_ceiling` resumes it once its slice covers the ceiling.
			(rate::Target::Enabled(bitrate), Encoding::Disabled) => {
				let ceiling = *self.ceiling.read();
				let bitrate = bitrate.min(ceiling);
				if self.ceiling_only && bitrate < ceiling {
					self.defer_resume();
					return Ok(());
				}
				// Nothing is written, so the next frame opens the encoder, which disables the rung
				// again rather than overshoot if the backend refuses this rate.
				if self.unwritten {
					self.publisher.set_enabled(true)?;
					self.target = rate::Target::Enabled(bitrate);
					self.publisher.report_bitrate(bitrate);
					self.encoding = Encoding::Idle;
					return Ok(());
				}
				let mut sink = Sink::open(&self.config).await?;
				if bitrate < ceiling
					&& let Err(err) = sink.set_bitrate(bitrate).await
				{
					// Opening at the ceiling would overshoot the grant, and retrying would reopen
					// an encoder every ramp step on a backend that can never retune.
					tracing::warn!(error = %err, bitrate = bitrate.as_bps(), "resumed encoder refused the funded bitrate; resuming only at the ceiling");
					self.ceiling_only = true;
					self.defer_resume();
					return Ok(());
				}
				self.publisher.set_enabled(true)?;
				self.target = rate::Target::Enabled(bitrate);
				self.publisher.report_bitrate(bitrate);
				self.encoding = Encoding::Open(sink);
				Ok(())
			}
		}
	}

	/// Open an encoder at the ceiling and retune it to `wanted`, which becomes the target once it
	/// opens. A failed open changes nothing.
	///
	/// One that cannot retune still opens, at the ceiling, which the grant then follows on from.
	/// A rung whose lower rendition still serves disables instead, as a refused resume does, since
	/// the ceiling would overshoot its grant, and from then on resumes only at its full ceiling:
	/// `None` then.
	async fn reopen(&mut self, wanted: Rate) -> Result<Option<Sink>, Error> {
		let mut sink = Sink::open(&self.config).await?;
		let ceiling = *self.ceiling.read();
		let wanted = wanted.min(ceiling);
		let applied = match wanted < ceiling {
			true => match sink.set_bitrate(wanted).await {
				Ok(()) => wanted,
				// Only while a lower rendition still serves below this one, as the grant disables.
				Err(err)
					if self
						.lower
						.as_ref()
						.and_then(|lower| lower.ceiling(&kio::Waiter::noop()))
						.is_some_and(|lower| lower < ceiling) =>
				{
					tracing::warn!(error = %err, bitrate = wanted.as_bps(), "reopened encoder refused the funded bitrate; resuming only at the ceiling");
					self.ceiling_only = true;
					self.publisher.set_enabled(false)?;
					self.target = rate::Target::Disabled;
					self.encoding = Encoding::Disabled;
					self.mark()?;
					self.defer_resume();
					return Ok(None);
				}
				Err(err) => {
					tracing::warn!(error = %err, bitrate = wanted.as_bps(), "reopened encoder kept its ceiling");
					ceiling
				}
			},
			false => ceiling,
		};
		self.target = rate::Target::Enabled(applied);
		if applied != wanted
			&& let Some(grant) = self.grant.as_mut()
		{
			grant.assume(self.target);
		}
		self.publisher.report_bitrate(applied);
		Ok(Some(sink))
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
		Poll::Ready(Err(err)) => Err(err),
		_ => Ok(track),
	}
}

/// The track name suffix for `codec`: avc3, hev1 or av01, which carry their parameter sets in band.
pub(crate) fn suffix(codec: Codec) -> &'static str {
	match codec {
		Codec::H264 => ".avc3",
		Codec::H265 => ".hev1",
		Codec::Av1 => ".av01",
	}
}

/// The policy a rendition follows: its `ceiling`, above the `lower` rendition's current ceiling.
fn policy(ceiling: Rate, lower: Option<&Rung>) -> rate::Policy {
	let mut policy = rate::Policy::new(ceiling);
	policy.lower = lower.and_then(|lower| lower.ceiling(&kio::Waiter::noop()));
	policy
}

#[cfg(test)]
mod test;
