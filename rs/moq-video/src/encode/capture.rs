//! Capture a source, encode it, and publish it as a moq video track.
//!
//! The track and its catalog rendition are advertised immediately (the rendition is probed from
//! the encoder, since nothing has been encoded yet). Capture opens its camera at startup to learn
//! the mode it negotiates, then keeps it open and encodes whether or not anyone is watching, so a
//! late subscriber can reach the recent past within its `max_delay`. With
//! `Capture::on_demand` it instead closes the camera between viewers, encoding only while
//! [`Demand::wanted`](moq_net::track::Demand::wanted): a subscriber is watching.
//!
//! Capture advertises [`track::Info::refresh`](moq_net::track::Info::refresh) when its encoder
//! is sure to honor a cut, and forces a keyframe whenever a joining subscriber asks for a group
//! past the largest. The encoder's GOP stays the upper bound between keyframes.
//!
//! The capture loop feeds a [`Producer`], which owns the encoder and follows the grant, the same
//! one a caller with its own frames writes to. [`Capture::renditions`] adds one per smaller
//! simulcast rendition, each scaling the captured frame on its encoder's thread and chained below
//! the next larger through [`Options::lower`](super::Options::lower).

use moq_mux::catalog::hang::CatalogExt;
use std::sync::{Arc, Weak};
use std::task::Poll;

use moq_net::Timestamp;

use crate::{Color, Error, FrameRate, Size, capture, thumbnail};

use super::cuts::Cuts;
use super::encoder::{self, Codec};
use super::producer::{Producer, suffix};

/// Last-resort framerate when neither the caller nor the camera reports one.
const DEFAULT_FRAMERATE: FrameRate = FrameRate::integer(30);

/// The [`track::Info::refresh`](moq_net::track::Info::refresh) ratio a capture advertises: a
/// joiner forces a keyframe once a group's deltas outweigh twice its keyframe, so later joiners
/// start near one. The joiner that asks still reads the cached group meanwhile.
///
/// Measured on realtime CBR encodes (two-second GOPs at 2 to 4 Mbps), where a GOP's deltas run
/// three to five keyframes: one join a second halves the mean joiner download for 10 to 13%
/// more bitrate, and one every ten seconds costs about 1%. A ratio scales with the keyframe,
/// so it holds for every rendition.
const REFRESH: u32 = 2;

/// Capture and encode settings for [`publish_capture`].
///
/// The encoded geometry (width / height / framerate) comes from the capture
/// source, not the caller. For the bring-your-own-frames
/// [`Encoder`](super::Encoder) path, where you specify geometry, use
/// [`Config`](super::Config) instead.
///
/// Frames are stamped on the catalog's [`clock`](moq_mux::catalog::Producer::clock), the one
/// its consumers are told about, so a concurrent audio capture on the same catalog stays aligned.
///
/// `#[non_exhaustive]`: construct via [`Capture::default`] and set fields, so
/// new settings can be added without breaking callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Capture {
	/// The source to capture.
	pub capture: capture::Config,
	/// Target bitrate; `None` derives one from the resolution.
	///
	/// This is a ceiling, not a fixed rate: with [`bandwidth`](Self::bandwidth)
	/// set, the encoder backs off below it while the uplink is congested and
	/// climbs back afterwards, but never exceeds it.
	pub bitrate: Option<moq_net::bandwidth::Rate>,
	/// Output codec. Defaults to [`Codec::H264`].
	pub codec: Codec,
	/// Encoder implementation preference.
	pub backend: encoder::Backend,
	/// The connection's bandwidth, as an allocator over
	/// [`Session::send_bandwidth`](moq_net::Session::send_bandwidth) (or
	/// `moq_tokio::Connection::send_bandwidth`, which survives reconnects).
	///
	/// Set it and the encoder reserves this track's ceiling, then tracks its share of
	/// the estimate per the default [`moq_mux::rate::Policy`], so a closing
	/// uplink gets a softer picture instead of a stalled one. Pass the same allocator
	/// to every sender on the connection, including the audio side: that's what keeps
	/// their bitrates summing to the uplink instead of each matching it.
	///
	/// Defaults to [`Allocator::unlimited`](moq_net::bandwidth::Allocator::unlimited),
	/// which holds [`bitrate`](Self::bitrate) regardless of congestion. That's what you
	/// want when the estimate isn't meaningful (a local file, a test harness) or
	/// unavailable (a publisher that only accepts inbound sessions).
	pub bandwidth: moq_net::bandwidth::Allocator,
	/// Open the source and encode only while a subscriber wants the track, closing it between
	/// viewers.
	///
	/// Off by default: capture runs for the whole publish, so a late subscriber or fetch finds
	/// the recent past in the track's cache. On demand saves the capture and encode while nobody
	/// watches, and leaves nothing to fetch from before the first viewer arrived.
	pub on_demand: bool,
	/// The hardware the encoder opens; see [`Config::device`](encoder::Config::device).
	pub device: crate::Device,
	/// Smaller renditions published beside the captured one, each scaled from the captured frame.
	///
	/// They form a simulcast ladder on [`bandwidth`](Self::bandwidth): the smallest is funded
	/// first, and a larger one, the captured rendition included, stops encoding while the grant
	/// can't fund it. Each encodes only while someone watches it, whatever
	/// [`on_demand`](Self::on_demand) says, and with `on_demand` the source stays open while any
	/// rendition is watched. A name that repeats fails [`publish_capture`].
	pub renditions: Vec<Rendition>,
	/// Publish an on-demand JPEG thumbnail rendition.
	pub thumbnail: bool,
}

/// A smaller rendition a [`Capture`] scales from its frames, published as `video/<name>`.
///
/// Its bitrate is the default for its size, frame rate, and codec, which must come out below
/// the next larger rendition's, or the capture fails once it learns the source's size.
#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
	name: String,
	scale: f64,
}

impl Rendition {
	/// A rendition named `name` holding `scale` of the captured pixels, such as 0.25 for half
	/// the width and half the height.
	///
	/// Refuses a scale outside (0, 1), and a name that is empty or holds a `/`.
	pub fn new(name: impl Into<String>, scale: f64) -> Result<Self, Error> {
		let name = name.into();
		if name.is_empty() || name.contains('/') {
			return Err(Error::UnsupportedConfig(format!(
				"rendition name `{name}` must be non-empty without a `/`"
			)));
		}
		// Written so NaN fails too.
		if !(scale > 0.0 && scale < 1.0) {
			return Err(Error::UnsupportedConfig(format!(
				"rendition `{name}` scale {scale} is not between 0 and 1"
			)));
		}
		Ok(Self { name, scale })
	}

	/// The name, which publishes as `video/<name>`.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The fraction of the captured pixels it holds.
	pub fn scale(&self) -> f64 {
		self.scale
	}

	/// The track it publishes on.
	fn track(&self) -> String {
		format!("video/{}", self.name)
	}

	/// Its size for a `source` frame: each side scaled by the square root, rounded down to even
	/// for 4:2:0 chroma.
	fn size(&self, source: Size) -> Result<Size, Error> {
		let ratio = self.scale.sqrt();
		// Truncating is the rounding down; the product never exceeds the source side.
		let side = |pixels: u32| (f64::from(pixels) * ratio) as u32 & !1;
		let size = Size::new(side(source.width), side(source.height));
		if size.width == 0 || size.height == 0 {
			return Err(Error::UnsupportedConfig(format!(
				"rendition `{}` scales a {source} source to nothing",
				self.name
			)));
		}
		Ok(size)
	}
}

/// Parses `name=scale`, as the `moq` CLI's `--rendition` takes it.
impl std::str::FromStr for Rendition {
	type Err = Error;

	fn from_str(arg: &str) -> Result<Self, Error> {
		let (name, scale) = arg
			.split_once('=')
			.ok_or_else(|| Error::UnsupportedConfig(format!("expected NAME=SCALE, got `{arg}`")))?;
		let scale = scale
			.parse()
			.map_err(|err| Error::UnsupportedConfig(format!("invalid rendition scale `{scale}`: {err}")))?;
		Self::new(name, scale)
	}
}

impl Capture {
	/// The encoder for a `width` x `height` source at `framerate`, with these options.
	fn encoder(&self, width: u32, height: u32, framerate: FrameRate) -> encoder::Config {
		let mut config = encoder::Config::new(width, height, framerate);
		config.bitrate = self.bitrate;
		config.codec = self.codec;
		config.backend = self.backend.clone();
		config.device = self.device.clone();
		config
	}

	/// The encoders for a `source` camera at `framerate` whose frames are in `color`, one per
	/// rendition in ladder order: the scaled ones smallest first, then the captured size.
	///
	/// Fails when a rendition's ceiling isn't below the next one's, since the ladder could
	/// never fund the larger without the smaller.
	fn encoders(
		&self,
		source: Size,
		framerate: FrameRate,
		color: Option<Color>,
	) -> Result<Vec<encoder::Config>, Error> {
		let mut configs = Vec::with_capacity(self.renditions.len() + 1);
		for rendition in &self.renditions {
			let size = rendition.size(source)?;
			let mut config = self.encoder(size.width, size.height, framerate);
			// Derived from the scaled size: the caller's bitrate is the captured rendition's.
			config.bitrate = None;
			// The encoder scales each frame on its own thread or device.
			config.resize = Some(crate::resize::Config::default());
			// A scaled frame keeps its source's space, which the scaled size could infer otherwise.
			config.color = Some(color.unwrap_or_else(|| Color::infer(source)));
			configs.push(config);
		}
		let mut captured = self.encoder(source.width, source.height, framerate);
		captured.color = color;
		configs.push(captured);

		let names = self.renditions.iter().map(Rendition::track);
		let names: Vec<_> = names
			.chain(std::iter::once("the captured rendition".to_string()))
			.collect();
		for (index, pair) in configs.windows(2).enumerate() {
			let (lower, upper) = (pair[0].resolved_bitrate(), pair[1].resolved_bitrate());
			if lower >= upper {
				return Err(Error::UnsupportedConfig(format!(
					"{}'s {} bps at {} is not below {}'s {} bps at {}",
					names[index],
					lower.as_bps(),
					pair[0].size(),
					names[index + 1],
					upper.as_bps(),
					pair[1].size(),
				)));
			}
		}
		Ok(configs)
	}
}

/// The capture publication's current lifecycle state.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Status {
	/// On demand, the source is closed until a subscriber wants the track.
	Waiting,
	/// The source and its encoder are opening.
	Starting,
	/// Frames are being captured, encoded, and published.
	Live,
	/// The capture, encoder, or track failed with this error, which [`Driver::run`] returns.
	Failed(Error),
	/// The MoQ track ended, so the driver has stopped.
	Ended,
	/// The [`Driver`] or its [`run`](Driver::run) future was dropped before it
	/// finished, cancelling the capture.
	Cancelled,
}

/// A snapshot of a capture publication's lifecycle.
#[derive(Clone, Debug)]
pub struct State {
	status: Status,
}

impl State {
	/// The publication's current lifecycle state.
	pub fn status(&self) -> &Status {
		&self.status
	}
}

#[derive(Clone, Debug)]
struct Published {
	state: State,
	revision: u64,
	// Observers must not keep a retired track's share of the uplink reserved.
	reservation: Weak<moq_net::bandwidth::Reservation>,
}

/// A new publication's state, before its driver runs.
fn starting() -> kio::Producer<Published> {
	kio::Producer::new(Published {
		state: State {
			status: Status::Starting,
		},
		revision: 0,
		reservation: Weak::new(),
	})
}

/// Publish a lifecycle transition, skipping one that changes nothing.
fn publish_status(state: &kio::Producer<Published>, status: Status) {
	let Ok(mut published) = state.write() else { return };
	// A repeated status changes nothing an observer can see; a failure always carries news.
	if matches!(status, Status::Failed(_))
		|| std::mem::discriminant(&published.state.status) != std::mem::discriminant(&status)
	{
		published.state.status = status;
		published.revision = published.revision.wrapping_add(1);
	}
}

/// Capture a webcam and publish it as a video track, plus one per [`Capture::renditions`].
///
/// Registers the tracks before anything about its source is known, and returns a
/// handle that observes the publication plus the [`Driver`] that captures it. The
/// driver opens the source to probe the mode it negotiates, so the catalog
/// rendition is exact before a frame is published, then captures and encodes
/// whether or not anyone is watching. Set [`Capture::on_demand`] to capture only
/// while a subscriber is watching instead.
pub fn publish_capture<E: CatalogExt>(
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer<E>,
	mut options: Capture,
) -> Result<(Publication, Driver<E>), Error> {
	let mut names = std::collections::HashSet::new();
	if let Some(repeated) = options
		.renditions
		.iter()
		.find(|rendition| !names.insert(rendition.name()))
	{
		return Err(Error::UnsupportedConfig(format!(
			"rendition `{}` is named twice",
			repeated.name()
		)));
	}
	// Ladder order, which every later step follows.
	options.renditions.sort_by(|a, b| a.scale.total_cmp(&b.scale));
	let tracks = capture_tracks(broadcast.clone(), &catalog, &options)?;
	let state = starting();
	let finish = moq_mux::Stop::default();
	let publication = Publication {
		state: state.consume(),
		finish: finish.clone(),
		observed: 0,
	};
	let driver = Driver {
		owned: Owned::Tracks(tracks),
		catalog,
		broadcast: options.thumbnail.then_some(broadcast),
		options,
		state,
		finish,
	};
	Ok((publication, driver))
}

/// A handle that observes or ends a capture publication.
///
/// Clones observe the same publication. Dropping it changes nothing: the
/// [`Driver`] owns the publication.
pub struct Publication {
	// Its own signal, so the state still closes once the driver drops.
	finish: moq_mux::Stop,
	state: kio::Consumer<Published>,
	observed: u64,
}

impl Clone for Publication {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			finish: self.finish.clone(),
			observed: self.state.read().revision,
		}
	}
}

impl std::fmt::Debug for Publication {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Publication")
			.field("state", &self.state.read().state)
			.finish_non_exhaustive()
	}
}

impl Publication {
	/// The allocator's current grant for the original capture, excluding scaled renditions.
	///
	/// Returns `None` before the probe finishes, without a bandwidth estimate, or after
	/// capture ends. While unwatched this is the share a viewer would get on joining.
	pub fn grant(&self) -> Option<moq_net::bandwidth::Rate> {
		let reservation = self.state.read().reservation.upgrade()?;
		reservation.rate()
	}

	/// Return the latest state without waiting.
	pub fn state(&self) -> State {
		self.state.read().state.clone()
	}

	/// Wait for a lifecycle change, or return `None` after the driver exits.
	pub async fn changed(&mut self) -> Option<State> {
		let observed = self.observed;
		let published = self
			.state
			.wait(move |published| {
				if published.revision != observed {
					std::task::Poll::Ready((**published).clone())
				} else {
					std::task::Poll::Pending
				}
			})
			.await
			.ok()?;
		self.observed = published.revision;
		Some(published.state)
	}

	/// Stop reading frames and finish all renditions after draining the encoder.
	/// Repeated requests are harmless. Await the driver for completion.
	pub fn finish(&self) {
		self.finish.stop();
	}

	/// Whether the driver has exited.
	pub fn is_finished(&self) -> bool {
		self.state.is_closed()
	}
}

/// The task that captures, encodes, and publishes one video track.
///
/// Dropping it, or its [`run`](Self::run) future, stops the capture, which also
/// abandons a camera open or permission prompt still in flight.
pub struct Driver<E: CatalogExt = ()> {
	owned: Owned,
	catalog: moq_mux::catalog::Producer<E>,
	broadcast: Option<moq_net::broadcast::Producer>,
	options: Capture,
	state: kio::Producer<Published>,
	finish: moq_mux::Stop,
}

/// What a [`Driver`] owns of its tracks, one phase at a time, held in the driver so a
/// dropped [`run`](Driver::run) future still cancels them. Each phase holds one per rendition, in
/// ladder order.
enum Owned {
	/// Registered, until the probe knows their renditions.
	Tracks(Vec<moq_net::track::Producer>),
	/// Probed, and wrapped in the producers that encode and publish them.
	Producers(Vec<Producer>),
	/// Ended or cancelled, so nothing is left to end.
	Done,
}

impl Owned {
	/// End the tracks cleanly, best effort: they are usually already going away.
	async fn finish(self) {
		let ended: Vec<Result<(), Error>> = match self {
			// The caller is done with the tracks, so the finished handles go with them.
			Self::Tracks(tracks) => tracks
				.into_iter()
				.map(|track| track.finish().map(drop).map_err(Error::from))
				.collect(),
			// The capture is gone, so its encoders' tails have nothing to follow. Released, an
			// encoder leaves nothing to drain, so the finish completes without waiting on it.
			Self::Producers(producers) => {
				let mut ended = Vec::with_capacity(producers.len());
				for mut producer in producers {
					ended.push(match producer.release() {
						Ok(()) => producer.finish().await.map(drop),
						Err(err) => Err(err),
					});
				}
				ended
			}
			Self::Done => Vec::new(),
		};
		for err in ended.into_iter().filter_map(Result::err) {
			tracing::debug!(error = %err, "video track finish after capture ended");
		}
	}
}

impl<E: CatalogExt> std::fmt::Debug for Driver<E> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver").finish_non_exhaustive()
	}
}

impl<E: CatalogExt> Drop for Driver<E> {
	fn drop(&mut self) {
		// Dropped before `run` finished: the tracks drop unfinished before the status says so.
		drop(std::mem::replace(&mut self.owned, Owned::Done));
		// A no-op once `run` closed the state on its own terminal status.
		publish_status(&self.state, Status::Cancelled);
	}
}

impl<E: CatalogExt> Driver<E> {
	/// Capture until the capture fails or its track ends. Closing or dropping the broadcast
	/// leaves the track running; drop the [`Driver`] or this future to stop it.
	///
	/// Frames are stamped on the catalog's clock, so a concurrent audio publish into the
	/// same catalog stays aligned. Except on iOS, the future is `Send` and can be spawned.
	pub async fn run(self) -> Result<(), Error> {
		self.run_from(DeviceSource).await
	}

	/// [`run`](Self::run) from `source`, so the fixtures can drive it from a synthetic or
	/// stalled one.
	async fn run_from<S: CaptureSource>(mut self, source: S) -> Result<(), Error> {
		let result = self.capture(source).await;
		// This runs only when the capture ends on its own; dropping the future leaves the
		// track to `Drop` instead, since async `Drop` can't finalize it.
		let owned = std::mem::replace(&mut self.owned, Owned::Done);
		match &result {
			Ok(()) => owned.finish().await,
			// A failure drops the tracks unfinished.
			Err(_) => drop(owned),
		}
		publish_status(
			&self.state,
			match &result {
				Ok(()) => Status::Ended,
				Err(err) => Status::Failed(err.clone()),
			},
		);
		let _ = self.state.close();
		result
	}

	/// Probe `source`, wrap each track in a producer for its rendition, then run the capture loop.
	async fn capture<S: CaptureSource>(&mut self, mut source: S) -> Result<(), Error> {
		let options = &self.options;

		// Open the camera to find out what it actually negotiated, since a requested size is only a
		// hint (an iPhone picks the nearest preset, a screen keeps its own) and the encoders are built from the mode, not the request.
		// This buys renditions that say exactly what the streams will carry, rather than ones every
		// consumer has to treat as provisional, and lets a consumer size itself against them without
		// waiting for an encoder that may not run yet.
		let probe = async {
			let camera = source.open(&options.capture).await?;
			let framerate = options
				.capture
				.framerate
				.or_else(|| camera.framerate())
				.unwrap_or(DEFAULT_FRAMERATE);
			let configs = options.encoders(Size::new(camera.width(), camera.height()), framerate, camera.color())?;
			// One at a time, so only one probe holds a codec session.
			let mut renditions = Vec::with_capacity(configs.len());
			for config in &configs {
				renditions.push(config.probe().await?);
			}
			// The encoders are built from the same defaults, so each probe's join is the one its
			// encoder emits, and its ceiling the one its track first claims.
			Ok::<_, Error>((renditions, configs, camera))
		};
		let (renditions, configs, camera) = tokio::select! {
			biased;
			() = self.finish.stopped() => return Ok(()),
			result = probe => result?,
		};

		// Each producer takes a clone, so a setup failure leaves the registered tracks for `run`
		// to drop, and success drops ours so they never outlive the producers'.
		let Owned::Tracks(tracks) = &self.owned else {
			unreachable!("a driver runs once")
		};
		let mut producers: Vec<Producer> = Vec::with_capacity(tracks.len());
		for ((track, config), rendition) in tracks.iter().zip(configs).zip(renditions) {
			// Each rendition is the next rung up from the one before it.
			let lower = producers.last().map(Producer::rung);
			producers.push(Producer::with_track(
				track.clone(),
				&self.catalog,
				config,
				rendition,
				options.bandwidth.clone(),
				lower,
			)?);
		}
		let thumbnail = self
			.broadcast
			.take()
			.map(|broadcast| {
				let size = Size::new(camera.width(), camera.height());
				Preview::new(
					broadcast,
					&self.catalog,
					Preview::options(&self.catalog, size, camera.rotation()),
				)
			})
			.transpose()?;
		self.owned = Owned::Producers(producers);
		let Owned::Producers(producers) = &mut self.owned else {
			unreachable!("just set")
		};
		// Capturing from the start, the loop keeps the probe's camera rather than reopening it,
		// which could mean a second permission prompt or picker. On demand it closes until a viewer.
		let mut source = Opened {
			stream: (!options.on_demand).then_some(camera),
			source,
		};
		capture_loop(
			producers,
			&mut source,
			options,
			&mut self.catalog,
			&self.state,
			thumbnail,
			&self.finish,
		)
		.await
	}
}

/// Register the capture's video tracks in ladder order, before anything about its source is known:
/// one per scaled rendition, then the captured one.
///
/// Takes `broadcast` only to mint the tracks, which outlive it.
fn capture_tracks<E: CatalogExt>(
	broadcast: moq_net::broadcast::Producer,
	catalog: &moq_mux::catalog::Producer<E>,
	options: &Capture,
) -> Result<Vec<moq_net::track::Producer>, Error> {
	// Advertised only when every backend the encoder may open honors a cut, since the info
	// is fixed before the capture learns which one it got.
	let ratio = super::backend::always_cuts(options.codec, &options.backend).then_some(REFRESH);
	let refresh = moq_net::track::Refresh::default().with_ratio(ratio);
	let mut tracks: Vec<moq_net::track::Producer> = Vec::with_capacity(options.renditions.len() + 1);
	// Each rung takes the priority one below the rendition under it, as `Options::lower` does,
	// so the allocator funds the smallest first.
	let mut priority = hang::catalog::PRIORITY.video;
	let names = options.renditions.iter().map(|rendition| Some(rendition.track()));
	for name in names.chain(std::iter::once(None)) {
		let info = catalog.track_info(priority).with_refresh(refresh);
		let created = match name {
			Some(name) => broadcast.create_track(name, info).ok_or(moq_net::Error::Duplicate),
			None => Ok(broadcast.unique_track(suffix(options.codec), info)),
		};
		// Nobody can have subscribed yet, so a failure drops the tracks made so far unfinished.
		tracks.push(created?);
		priority = priority.saturating_sub(1);
	}
	Ok(tracks)
}

/// Keep the capture driver spawnable on multi-threaded runtimes.
#[cfg(not(target_os = "ios"))]
#[expect(dead_code, reason = "compile-time Send assertion")]
fn assert_driver_send(driver: Driver) {
	fn is_send<T: Send>(_: &T) {}
	is_send(&driver.run());
}

/// Where the capture opens its camera. Kept apart from the device backends so the
/// fixtures can drive the real capture from a synthetic or stalled source.
trait CaptureSource {
	async fn open(&mut self, config: &capture::Config) -> Result<capture::Stream, Error>;
}

struct DeviceSource;

/// Hands out a stream that is already open before opening `source` again.
struct Opened<S> {
	stream: Option<capture::Stream>,
	source: S,
}

impl<S: CaptureSource> CaptureSource for Opened<S> {
	async fn open(&mut self, config: &capture::Config) -> Result<capture::Stream, Error> {
		match self.stream.take() {
			Some(stream) => Ok(stream),
			None => self.source.open(config).await,
		}
	}
}

impl CaptureSource for DeviceSource {
	async fn open(&mut self, config: &capture::Config) -> Result<capture::Stream, Error> {
		capture::open(config).await
	}
}

/// An application dropping or closing its producer ends publishing normally;
/// any other failure (such as a transport reset) stays visible in diagnostics.
fn log_track_ended(err: moq_net::Error) {
	if matches!(err, moq_net::Error::Dropped | moq_net::Error::Closed) {
		tracing::debug!("video track no longer announced; stopping capture");
	} else {
		tracing::warn!(error = %err, "video track failed; stopping capture");
	}
}

/// Wait until capture should run (`run`) or release its source (`!run`). On demand it runs
/// while some viewer wants any rendition; otherwise it runs, and never releases, while the tracks
/// are open. Errors once a rendition's track closes.
///
/// Takes each rendition's track from [`demands`], so read them again after a write, which can
/// move one.
async fn until_capturing(mut watched: Vec<Watched>, on_demand: bool, run: bool) -> Result<(), moq_net::Error> {
	kio::wait(move |waiter| {
		let mut wanted = false;
		for Watched { demand, moving } in &mut watched {
			// Drained to pending, which arms `waiter` for this track's next change.
			loop {
				match demand.poll_wanted_changed(waiter) {
					Poll::Ready(Ok(_)) => continue,
					// The write still running may have moved it to a new track. Counted as wanted
					// until it returns, which wakes the caller to read the track again.
					Poll::Ready(Err(_)) if *moving => {
						wanted = true;
						break;
					}
					Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
					Poll::Pending => break,
				}
			}
			wanted |= demand.wanted();
		}
		match (wanted || !on_demand) == run {
			true => Poll::Ready(Ok(())),
			false => Poll::Pending,
		}
	})
	.await
}

/// A rendition's track as the capture last read it.
struct Watched {
	demand: moq_net::track::Demand,
	/// Whether a write that may move it to a new track is still running.
	moving: bool,
}

/// A camera can reopen at a different aspect ratio. Each image size owns a fresh track.
struct Preview {
	broadcast: moq_net::broadcast::Producer,
	options: thumbnail::Options,
	producer: thumbnail::Producer,
}

impl Preview {
	fn options<E: CatalogExt>(
		catalog: &moq_mux::catalog::Producer<E>,
		size: Size,
		degrees: Option<u16>,
	) -> thumbnail::Options {
		let snapshot = catalog.snapshot();
		let degrees = degrees.map(f64::from).or(snapshot.video.rotation).unwrap_or_default();
		thumbnail::Options::preview_oriented(
			size,
			thumbnail::Rotation::from_degrees(degrees),
			snapshot.video.flip.unwrap_or_default(),
		)
	}

	fn new<E: CatalogExt>(
		broadcast: moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer<E>,
		options: thumbnail::Options,
	) -> Result<Self, Error> {
		Ok(Self {
			producer: thumbnail::Producer::new(&broadcast, catalog, options.clone())?,
			options,
			broadcast,
		})
	}

	fn follow<E: CatalogExt>(
		&mut self,
		catalog: &moq_mux::catalog::Producer<E>,
		options: thumbnail::Options,
	) -> Result<(), Error> {
		if self.options != options {
			let next = Self::new(self.broadcast.clone(), catalog, options)?;
			let old = std::mem::replace(self, next);
			let _ = old.producer.finish();
		}
		Ok(())
	}
}

/// The track each rendition publishes on now.
fn demands(producers: &[Producer], thumbnail: Option<&Preview>) -> Vec<Watched> {
	producers
		.iter()
		.map(Producer::demand)
		.chain(thumbnail.map(|still| still.producer.demand()))
		.map(|demand| Watched { demand, moving: false })
		.collect()
}

// Race source setup against capture releasing its source, so an on-demand capture its last
// viewer left stops waiting promptly. `None` when it released.
async fn wait_capture<T>(
	demands: Vec<Watched>,
	on_demand: bool,
	work: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<Option<T>, Error> {
	tokio::select! {
		biased;
		Ok(()) = until_capturing(demands, on_demand, false) => Ok(None),
		res = work => res.map(Some),
	}
}

/// Run `work` side by side, waiting for all of it, and return the first error.
async fn join_all<F: std::future::Future<Output = Result<(), Error>>>(
	work: impl IntoIterator<Item = F>,
) -> Result<(), Error> {
	let mut work: Vec<_> = work.into_iter().map(|work| Some(Box::pin(work))).collect();
	let mut result = Ok(());
	std::future::poll_fn(|cx| {
		let mut pending = false;
		for slot in &mut work {
			let Some(running) = slot else { continue };
			match running.as_mut().poll(cx) {
				Poll::Ready(done) => {
					if result.is_ok() {
						result = done;
					}
					*slot = None;
				}
				Poll::Pending => pending = true,
			}
		}
		match pending {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	})
	.await;
	result
}

/// The first of `steps` to finish, with its index, clearing its slot. Pending while none runs.
fn next_step<F: std::future::Future + Unpin>(
	steps: &mut [Option<F>],
) -> impl std::future::Future<Output = (usize, F::Output)> + '_ {
	std::future::poll_fn(move |cx| {
		for (index, slot) in steps.iter_mut().enumerate() {
			if let Some(step) = slot
				&& let Poll::Ready(done) = std::pin::Pin::new(step).poll(cx)
			{
				*slot = None;
				return Poll::Ready((index, done));
			}
		}
		Poll::Pending
	})
}

/// What a rendition does with one source frame.
enum Work {
	/// Nobody watches it: stop its encoder if one was encoding, and follow the grant unwritten.
	Unwatched { stop: bool },
	/// Encode the frame, cutting a group at it first when asked.
	Write {
		frame: std::sync::Arc<crate::Frame>,
		cut: bool,
	},
}

/// Do `work` on `producer`, handing it back for the next frame.
async fn step(producer: &mut Producer, work: Work) -> (&mut Producer, Result<(), Error>) {
	let result = run_step(&mut *producer, work).await;
	(producer, result)
}

async fn run_step(producer: &mut Producer, work: Work) -> Result<(), Error> {
	match work {
		Work::Unwatched { stop } => {
			// Its last viewer left: drain and close its encoder, so the next opens fresh.
			if stop {
				producer.stop().await?;
			}
			// A rung disabled under congestion loses its viewers to the one below, so it follows
			// the grant meanwhile to re-enable once funded, and they can come back.
			producer.follow_unwritten().await;
		}
		Work::Write { frame, cut } => {
			if cut {
				producer.cut().await?;
			}
			producer.write_captured(frame).await?;
		}
	}
	Ok(())
}

/// One rendition as the capture loop sees it between its steps.
struct Lane {
	/// Whether frames are going to its encoder, so it stops once nobody watches.
	encoding: bool,
	/// Its keyframe asks, fresh for every encoder it opens.
	forced: Cuts,
	/// Whether its open encoder honors a cut, once one has opened.
	cuts: Option<bool>,
	/// The last source frame it took, as its place in the camera's sequence.
	seen: Option<u64>,
	/// Its track as of its last step.
	demand: moq_net::track::Demand,
	/// Whether a write was cancelled mid-call, leaving its encoder refusing every later call.
	cancelled: bool,
}

impl Lane {
	fn new(producer: &Producer) -> Self {
		Self {
			encoding: false,
			forced: Cuts::default(),
			cuts: None,
			seen: None,
			demand: producer.demand(),
			cancelled: false,
		}
	}

	/// What `producer` does with source frame `seq`, as its `watched` rendition or not.
	fn take(&mut self, producer: &Producer, seq: u64, frame: &std::sync::Arc<crate::Frame>, watched: bool) -> Work {
		let seen = self.seen.replace(seq);
		if !watched {
			return Work::Unwatched {
				stop: std::mem::take(&mut self.encoding),
			};
		}
		match (self.encoding, seen) {
			// The frames between went to no encoder of its: the camera replaced them, or this
			// rendition was still busy with an earlier one.
			(true, Some(seen)) => producer.report_skipped(seq - seen - 1),
			(true, None) => {}
			(false, _) => {
				self.encoding = true;
				self.forced = Cuts::default();
				self.cuts = None;
			}
		}
		// A backend that cannot cut leaves every group to its cadence.
		let wanted = self.cuts.unwrap_or(false).then(|| producer.wanted()).flatten();
		Work::Write {
			frame: frame.clone(),
			cut: self.forced.due(wanted),
		}
	}
}

/// Why the capture loop stopped reading frames from its camera.
enum Stopping {
	/// The camera's stream ended, so every rendition finishes the frames already read.
	Ended,
	/// Nobody watches any rendition, so the writes in flight are cancelled.
	Released,
}

/// Async capture/encode loop over `producers`, the renditions in ladder order with the captured
/// one last. Opens the camera and keeps it open, or [`on_demand`](Capture::on_demand), opens it
/// while at least one viewer is watching a rendition and releases it when the last one leaves.
/// Every scaled rendition, and the captured one on demand, encodes only while watched. It never
/// returns on its own; dropping its future stops it.
///
/// Each rendition runs on its own: it takes the newest frame it hasn't seen whenever its last
/// one is done, so an encoder that opens, drains, or encodes slowly misses frames itself rather
/// than holding the others back. A frame it missed counts among its skipped ones.
///
/// Each [`Producer`] holds its encoder, its track's claim on the connection, and rate control,
/// so they outlive a closed camera: a reopen at another mode moves the claim's ceiling rather
/// than lapsing it.
///
/// Cancel safety: every wait here is a real `.await` (a frame read, a demand
/// transition, or an encode), so dropping this future (e.g. on Ctrl+C) drops
/// `camera`, which releases the device (LED off); the encode threads are joined
/// once the producers go. Both the capture and encode threads sit idle between
/// frames, so their joins return promptly unless the underlying device or encoder
/// is itself wedged.
async fn capture_loop<S: CaptureSource, E: CatalogExt>(
	producers: &mut [Producer],
	source: &mut S,
	options: &Capture,
	catalog: &mut moq_mux::catalog::Producer<E>,
	state: &kio::Producer<Published>,
	mut thumbnail: Option<Preview>,
	finish: &moq_mux::Stop,
) -> Result<(), Error> {
	let clock = &catalog.clock();
	let capture = &options.capture;
	let mut turn = Turn::new(catalog.clone());
	let on_demand = options.on_demand;
	// Off demand the captured rendition encodes unwatched, so a late viewer finds the recent past.
	let original = producers.len() - 1;
	let retained = (!on_demand).then_some(original);
	// The last timestamp sent to an encoder, which a reopened camera's frames must exceed.
	let mut last: Option<Timestamp> = None;

	'capture: loop {
		// Draining the previous camera can move the capture to a new track too.
		if let Ok(mut published) = state.write() {
			published.reservation = Arc::downgrade(producers[original].reservation());
		}
		// On demand, idle until a viewer subscribes. The catalog renditions were published when
		// the tracks were created, so a subscriber can get here without a frame ever having been
		// encoded. Either way a track ending is a clean exit.
		if on_demand {
			publish_status(state, Status::Waiting);
		}
		let demand = tokio::select! {
			biased;
			() = finish.stopped() => break 'capture,
			result = until_capturing(demands(producers, thumbnail.as_ref()), on_demand, true) => result,
		};
		if let Err(err) = demand {
			log_track_ended(err);
			break;
		}
		publish_status(state, Status::Starting);

		// Open the camera, and size every encoder to its negotiated mode.
		let opened = tokio::select! {
			biased;
			() = finish.stopped() => break 'capture,
			result = wait_capture(demands(producers, thumbnail.as_ref()), on_demand, source.open(capture)) => result?,
		};
		let Some(mut camera) = opened else {
			continue;
		};
		// The broadcast clock's lead over this stream's timeline, in microseconds, sampled per frame.
		let mut offset: Option<i128> = None;
		// How far this stream is shifted past the previous one's last timestamp, set by its first frame.
		let mut lead: Option<i128> = None;
		// Prefer an explicit --fps, otherwise the camera's reported rate, falling
		// back only if the backend doesn't expose one.
		let framerate = capture
			.framerate
			.or_else(|| camera.framerate())
			.unwrap_or(DEFAULT_FRAMERATE);
		let size = Size::new(camera.width(), camera.height());
		let configs = options.encoders(size, framerate, camera.color())?;
		if let Some(still) = &mut thumbnail {
			still.follow(catalog, Preview::options(catalog, size, camera.rotation()))?;
		}
		// Smallest first, so each rung's ceiling moves before the one above reads it. No encoder
		// opens until a frame is written: a fresh one opens with a keyframe on every backend, so
		// the viewer whose subscription reopened the camera can decode from its first frame, and a
		// backend that cannot cut still captures.
		for (producer, config) in producers.iter_mut().zip(configs) {
			producer.configure(config)?;
		}
		tracing::info!(device = camera.label(), "capturing");
		publish_status(state, Status::Live);

		let mut lanes: Vec<Lane> = producers.iter().map(Lane::new).collect();
		// The camera's skips before its first read are startup, not frames a rendition missed.
		let mut startup = None;
		// Frames read, and the newest of them with its place in the camera's sequence.
		let mut reads: u64 = 0;
		let mut latest: Option<(u64, std::sync::Arc<crate::Frame>)> = None;
		let mut stopping = None;

		{
			// A rendition's producer while it waits for a frame; its step holds it meanwhile.
			let mut idle: Vec<Option<&mut Producer>> = producers.iter_mut().map(Some).collect();
			let mut steps: Vec<Option<std::pin::Pin<Box<_>>>> = idle.iter().map(|_| None).collect();
			loop {
				// Hand the newest frame to every rendition that is free and hasn't taken it.
				if let Some((seq, frame)) = &latest
					&& !matches!(stopping, Some(Stopping::Released))
				{
					for (index, (slot, lane)) in idle.iter_mut().zip(&mut lanes).enumerate() {
						if lane.seen >= Some(*seq) {
							continue;
						}
						let Some(producer) = slot.take() else { continue };
						let watched = retained == Some(index) || producer.demand().wanted();
						let work = lane.take(producer, *seq, frame, watched);
						steps[index] = Some(Box::pin(step(producer, work)));
					}
				}
				if stopping.is_some() && steps.iter().all(Option::is_none) {
					break;
				}

				// Race the next frame against demand, so an on-demand capture releases the
				// camera promptly when the last viewer leaves. `biased` checks demand first so an
				// unwatched on-demand capture stops before reading another frame, then frees a
				// rendition whose step finished so it can take that frame.
				let watching = lanes
					.iter()
					.zip(&steps)
					.map(|(lane, step)| Watched {
						demand: lane.demand.clone(),
						moving: step.is_some(),
					})
					.chain(thumbnail.as_ref().map(|still| Watched {
						demand: still.producer.demand(),
						moving: false,
					}))
					.collect();
				tokio::select! {
					biased;
					() = finish.stopped(), if stopping.is_none() => stopping = Some(Stopping::Ended),
					released = until_capturing(watching, on_demand, false), if stopping.is_none() => match released {
						Ok(()) => {
							// A write released mid-encode leaves its encoder refusing the next call,
							// so the release below drops it. A rendition stopping finishes.
							for (lane, step) in lanes.iter_mut().zip(&mut steps) {
								if lane.encoding && step.take().is_some() {
									lane.cancelled = true;
								}
							}
							stopping = Some(Stopping::Released);
						}
						Err(err) => {
							log_track_ended(err);
							break 'capture;
						}
					},
					(index, (producer, result)) = next_step(&mut steps) => {
						result?;
						let lane = &mut lanes[index];
						if lane.encoding && lane.cuts.is_none() {
							// A reopen can land on another backend than the probe did, so ask this one.
							lane.cuts = producer.applied().map(|applied| applied.cut);
							if let Some(encoder) = producer.name() {
								tracing::info!(track = %producer.demand().name(), encoder, "encoding");
							}
						}
						// A write can move the rendition to a new track.
						let demand = producer.demand();
						if index == original && demand.name() != lane.demand.name()
							&& let Ok(mut published) = state.write()
						{
							published.reservation = Arc::downgrade(producer.reservation());
						}
						lane.demand = demand;
						idle[index] = Some(producer);
					},
					result = async {
						match thumbnail.as_mut() {
							Some(still) => still.producer.refresh().await,
							None => std::future::pending().await,
						}
					}, if stopping.is_none() => if let Err(err) = result {
						tracing::warn!(%err, "thumbnail unavailable");
						thumbnail = None;
					},
					// A read error is terminal for this selection (the source is gone or was
					// refused); `None` just ends the stream, so reopen below.
					frame = camera.read(), if stopping.is_none() => match frame? {
						None => stopping = Some(Stopping::Ended),
						Some(mut frame) => {
							let skipped = camera.skipped();
							let startup = *startup.get_or_insert(skipped);
							let seq = reads + (skipped - startup);
							reads += 1;
							// Capture timestamps use a private monotonic timeline. The offset to the
							// broadcast clock is sampled per frame, so each queued frame maps by
							// acquisition, not dequeue, time, and the stream follows the clock's slew
							// toward the wall clock and its jump across a suspend. Reads straddling a
							// stall would skew it, so those keep the last offset. The first after an
							// open has none to keep and fixes the reopen lead, so it reads again instead.
							let mut sample = clock_offset(clock, &camera)?;
							for _ in 0..RESAMPLES {
								if sample.is_some() || offset.is_some() {
									break;
								}
								sample = clock_offset(clock, &camera)?;
							}
							if let Some(sample) = sample {
								offset = Some(sample);
							} else if offset.is_none() {
								offset = Some(clock_offset_unchecked(clock, &camera)?);
							}
							let mut micros = frame.timestamp.as_micros()? as i128 + offset.unwrap_or_default();
							// A camera never rewinds its own stream, but a reopened one maps from the
							// shared clock, which the previous stream can lead: a device re-anchor
							// floors just past its last timestamp, ahead of arrival. Shift the new
							// stream past it, keeping its spacing.
							let last_micros = last.map(|last| last.as_micros()).transpose()?.map(|last| last as i128);
							let lead = *lead.get_or_insert_with(|| match last_micros {
								Some(last) if micros <= last => last - micros + 1,
								_ => 0,
							});
							micros += lead;
							// Nor does a frame land at or below the last, which only that frame is held to.
							if let Some(last) = last_micros {
								micros = micros.max(last + 1);
							}
							let mapped = map_capture_timestamp(micros)?;
							last = Some(mapped);
							frame.timestamp = mapped;
							let frame = std::sync::Arc::new(frame);
							// A phone that turned shows its pictures upright once the catalog says
							// so, written before the frame that first shows the turn is encoded.
							if let Some(degrees) = camera.rotation() {
								turn.set(degrees);
							}
							if let Some(still) = &mut thumbnail {
								still.follow(catalog, Preview::options(catalog, size, camera.rotation()))?;
							}
							if let Some(still) = &mut thumbnail {
								still.producer.update(frame.clone());
							}
							latest = Some((seq, frame));
						}
					},
				}
			}
		}

		// Frames the camera replaced or a rendition missed after the last it took: no frame
		// follows to report them.
		if let Some(startup) = startup {
			let next = reads + (camera.skipped() - startup);
			for (producer, lane) in producers.iter().zip(&lanes) {
				if lane.encoding
					&& let Some(seen) = lane.seen
				{
					producer.report_skipped(next - seen - 1);
				}
			}
		}
		// Drop the camera (LED off) and encoders before opening another. The shared clock keeps
		// advancing while capture is stopped, so mark the break before waiting for demand again,
		// so the next timestamp does not stretch the previous frame across the gap. A backend
		// that pipelines (Media Foundation, MediaCodec) still holds the last frames, so drain them
		// into the track first, unless a cancelled encode left the encoder refusing calls. The
		// drained frames can move a rendition to a new track, as any written frame can, which the
		// next `until_capturing` reads.
		drop(camera);
		if let Some(still) = thumbnail.as_mut() {
			still.producer.clear();
		}
		let stops = producers.iter_mut().zip(&lanes).map(|(producer, lane)| async move {
			match (lane.cancelled, lane.encoding) {
				(true, _) => producer.release(),
				(false, true) => producer.stop().await,
				(false, false) => Ok(()),
			}
		});
		join_all(stops).await?;
		if finish.is_stopped() {
			break 'capture;
		}
		tracing::info!("capture stopped; released source");
	}
	if let Some(still) = thumbnail {
		let _ = still.producer.finish();
	}
	Ok(())
}

/// A capture's clockwise turn in the catalog, as the video's shared
/// [`rotation`](hang::catalog::Video::rotation), left out when upright. Only a
/// source that reports a turn writes one. Once the capture ends, the catalog
/// gets back the rotation it had before, unless something else changed it
/// since, so a later source on the same catalog does not inherit the turn.
///
/// Best effort: the catalog may be gone while the track runs on, as it is once
/// the broadcast closes, and the pictures still encode.
struct Turn<E: CatalogExt> {
	catalog: moq_mux::catalog::Producer<E>,
	/// The rotation before the first write, and the last one written.
	written: Option<(Option<f64>, Option<f64>)>,
}

impl<E: CatalogExt> Turn<E> {
	fn new(catalog: moq_mux::catalog::Producer<E>) -> Self {
		Self { catalog, written: None }
	}

	/// Write `degrees`, if it is not already the turn written.
	fn set(&mut self, degrees: u16) {
		let rotation = (degrees != 0).then_some(f64::from(degrees));
		if self.written.is_some_and(|(_, last)| last == rotation) {
			return;
		}
		let before = self.catalog.snapshot().video.rotation;
		match self.write(rotation) {
			Ok(()) => {
				tracing::debug!(degrees, "capture rotation");
				self.written = Some((self.written.map_or(before, |(before, _)| before), rotation));
			}
			Err(err) => tracing::warn!(error = %err, degrees, "capture rotation not written to the catalog"),
		}
	}

	fn write(&mut self, rotation: Option<f64>) -> Result<(), moq_mux::Error> {
		let mut guard = self.catalog.modify(None)?;
		guard.video.rotation = rotation;
		guard.commit()
	}
}

impl<E: CatalogExt> Drop for Turn<E> {
	fn drop(&mut self) {
		if let Some((before, last)) = self.written
			&& self.catalog.snapshot().video.rotation == last
			&& let Err(err) = self.write(before)
		{
			tracing::debug!(error = %err, "capture rotation not restored");
		}
	}
}

/// The most two camera readings may straddle for the broadcast clock read between them to place it.
const STALL: i128 = 1_000;

/// How many more times a stream's first offset is read while every read straddles a stall.
const RESAMPLES: usize = 8;

/// The broadcast clock's lead over `camera`'s timeline in microseconds, read between two camera
/// readings, or `None` when they straddle a stall.
fn clock_offset(clock: &moq_mux::Clock, camera: &capture::Stream) -> Result<Option<i128>, Error> {
	let before = camera.now().as_micros()? as i128;
	let media = clock.now().as_micros()? as i128;
	let after = camera.now().as_micros()? as i128;
	Ok((after - before <= STALL).then_some(media - (before + after) / 2))
}

/// [`clock_offset`] however long its reads straddle, for a host that never reads cleanly.
fn clock_offset_unchecked(clock: &moq_mux::Clock, camera: &capture::Stream) -> Result<i128, Error> {
	Ok(clock.now().as_micros()? as i128 - camera.now().as_micros()? as i128)
}

/// A broadcast clock reading in microseconds, zero before PTS zero.
fn map_capture_timestamp(micros: i128) -> Result<Timestamp, Error> {
	Ok(Timestamp::from_micros(
		u64::try_from(micros.max(0)).unwrap_or(u64::MAX),
	)?)
}

#[cfg(test)]
mod tests;
