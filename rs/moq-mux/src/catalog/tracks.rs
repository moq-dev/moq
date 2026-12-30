use std::marker::PhantomData;
use std::time::Duration;

use super::Producer;
use super::hang::{Catalog, CatalogExt};
use super::{Change, Estimate, Span, Window};
use hang::catalog::Reference;

/// A catalog config that can be published as a named rendition.
///
/// Implement it on your own config type to get the full catalog lifecycle: reservation gating and
/// removal on drop, unless the track [finished](Self::window). [`VideoConfig`](hang::catalog::VideoConfig)
/// and [`AudioConfig`](hang::catalog::AudioConfig) implement it for every extension; a custom
/// config implements it for the one [`CatalogExt`] that holds it. Publish a media track under it
/// with [`Reserved::track`], or a data track with [`Producer::json_stream`] and the like when it
/// embeds a data config (see [`IntoRendition`](super::IntoRendition)):
///
/// ```
/// # use std::collections::BTreeMap;
/// # use hang::catalog::{JsonConfig, Mode};
/// # use moq_mux::catalog::{Estimate, Published, RenditionConfig, Window};
/// # use moq_mux::catalog::hang::Catalog;
/// # use serde::{Deserialize, Serialize};
/// #[derive(Serialize, Deserialize, Clone, Default)]
/// struct Ext {
///     #[serde(rename = "com.example.mavlink", default)]
///     mavlink: BTreeMap<String, Mavlink>,
/// }
///
/// #[derive(Serialize, Deserialize, Clone)]
/// struct Mavlink {
///     config: JsonConfig,
///     sysid: u8,
/// }
///
/// impl AsMut<JsonConfig> for Mavlink {
///     fn as_mut(&mut self) -> &mut JsonConfig {
///         &mut self.config
///     }
/// }
///
/// impl Published for Mavlink {}
///
/// impl RenditionConfig<Ext> for Mavlink {
///     fn insert(self, catalog: &mut Catalog<Ext>, name: &str) {
///         catalog.ext.mavlink.insert(name.to_string(), self);
///     }
///     fn get_mut<'a>(catalog: &'a mut Catalog<Ext>, name: &str) -> Option<&'a mut Self> {
///         catalog.ext.mavlink.get_mut(name)
///     }
///     fn remove(catalog: &mut Catalog<Ext>, name: &str) {
///         catalog.ext.mavlink.remove(name);
///     }
///
///     // Keeps an explicit jitter or delay from being lowered.
///     fn estimate(&self) -> Estimate {
///         Estimate::default()
///             .with_bitrate(self.config.bitrate)
///             .with_jitter(self.config.jitter)
///             .with_delay(self.config.delay)
///     }
///     fn set_estimate(&mut self, estimate: Estimate) {
///         self.config.bitrate = estimate.bitrate;
///         self.config.jitter = estimate.jitter;
///         self.config.delay = estimate.delay;
///     }
///
///     // Keeps the entry listed once the track finishes.
///     fn window(&self) -> Option<Window> {
///         Some(
///             Window::default()
///                 .with_start(self.config.start)
///                 .with_end(self.config.end)
///                 .with_timescale(self.config.timescale),
///         )
///     }
///     fn set_window(&mut self, window: Window) {
///         self.config.start = window.start;
///         self.config.end = window.end;
///         self.config.timescale = window.timescale;
///     }
/// }
///
/// # fn example(
/// #     broadcast: &mut moq_net::broadcast::Producer,
/// #     catalog: &moq_mux::catalog::Producer<Ext>,
/// # ) -> moq_mux::Result<()> {
/// let info = moq_net::track::Info::default()
///     .with_timescale(moq_net::Timescale::MILLI)
///     .with_compression(moq_net::track::Compression::Deflate);
/// let track = broadcast.create_track("telemetry", info).ok_or(moq_net::Error::Duplicate)?;
/// // The producer fixes the mode, so the one passed here is only a placeholder.
/// let entry = Mavlink { config: JsonConfig::new(Mode::Stream), sysid: 1 };
/// let mut telemetry = catalog.json_stream::<serde_json::Value>(track, entry)?;
/// telemetry.append(&serde_json::json!({ "heartbeat": 1 }), catalog.clock().now())?;
/// # Ok(())
/// # }
/// ```
///
/// Note that `insert` takes the whole [`Catalog`], not just the extension, so the built-in media
/// configs use the same trait. Writing to `catalog.video` / `catalog.audio` / `catalog.text` from a
/// custom config fights the media pipeline for those sections; stay in your own.
///
/// [`Reserved::track`] and [`Producer::track`](super::Producer::track) enroll the track in the
/// broadcast timeline. Its estimate fields are static: what the config declares is published as is.
pub trait RenditionConfig<E: CatalogExt>: Published {
	/// Return the explicitly declared physical track name, if any.
	fn declared_track(&self) -> Option<&str> {
		None
	}
	/// Preserve the physical track name while updating this rendition's config.
	fn set_track(&mut self, _track: String) {}
	/// Formerly whether writes updated this config's estimate fields. Writes no longer do, so this is
	/// never read, and an override returning `true` changes nothing.
	///
	/// To migrate, delete the override and declare the estimates (`bitrate`, `jitter`, `delay`) on
	/// the config, through [`container::Producer::set`](crate::container::Producer::set) or
	/// [`modify`](crate::container::Producer::modify); the catalog publishes them as declared.
	/// [`container::Producer::estimate`](crate::container::Producer::estimate) still reports what
	/// the writes measure.
	#[deprecated(note = "never read: declare `bitrate`/`jitter`/`delay` on the config instead")]
	fn detects() -> bool {
		false
	}

	/// Insert or replace this config under `name`.
	fn insert(self, catalog: &mut Catalog<E>, name: &str);

	/// Borrow the config stored under `name`, if it's present.
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self>;

	/// Remove the config stored under `name`.
	fn remove(catalog: &mut Catalog<E>, name: &str);

	/// The config's current [`Estimate`] fields, whose `jitter` and `delay` an edit may not lower.
	/// Defaults to none.
	fn estimate(&self) -> Estimate {
		Estimate::default()
	}

	/// Replace the config's [`Estimate`] fields. Defaults to discarding them.
	fn set_estimate(&mut self, _estimate: Estimate) {}

	/// The presentation [`Window`] the config declares, or `None` for a config that carries none.
	/// Defaults to `None`.
	///
	/// With one, the entry of a track that finishes cleanly stays listed under the catalog's
	/// [history cutoff](super::Config::with_max_age) once its end is known, with the bounds the config
	/// left open filled in. Without one, the entry leaves with the track.
	fn window(&self) -> Option<Window> {
		None
	}

	/// Replace the config's [`Window`]. Defaults to discarding it.
	fn set_window(&mut self, _window: Window) {}
}

/// A config type a catalog rendition publishes: the half of [`RenditionConfig`] that doesn't name
/// the catalog extension.
///
/// It gates the [`container::Producer`](crate::container::Producer) methods that edit a published
/// rendition, so a producer built without one (`Producer<C, ()>`) has none of them. Implement it
/// (no methods) beside [`RenditionConfig`].
pub trait Published: Clone + Send + 'static {}

impl Published for hang::catalog::JsonConfig {}
impl Published for hang::catalog::BinaryConfig {}
impl Published for hang::catalog::VideoConfig {}
impl Published for hang::catalog::AudioConfig {}
impl Published for hang::catalog::TextConfig {}
impl Published for hang::catalog::ThumbnailConfig {}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::ThumbnailConfig {
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.thumbnail.renditions.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.thumbnail.renditions.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.thumbnail.remove(name);
	}
}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::JsonConfig {
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.json.tracks.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.json.tracks.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.json.tracks.remove(name);
	}

	fn estimate(&self) -> Estimate {
		Estimate::default()
			.with_jitter(self.jitter)
			.with_bitrate(self.bitrate)
			.with_delay(self.delay)
	}
	fn set_estimate(&mut self, estimate: Estimate) {
		self.jitter = estimate.jitter;
		self.bitrate = estimate.bitrate;
		self.delay = estimate.delay;
	}

	fn window(&self) -> Option<super::Window> {
		Some(
			super::Window::default()
				.with_start(self.start)
				.with_end(self.end)
				.with_timescale(self.timescale),
		)
	}
	fn set_window(&mut self, window: super::Window) {
		(self.start, self.end, self.timescale) = (window.start, window.end, window.timescale);
	}
}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::BinaryConfig {
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.binary.tracks.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.binary.tracks.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.binary.tracks.remove(name);
	}

	fn estimate(&self) -> Estimate {
		Estimate::default()
			.with_jitter(self.jitter)
			.with_bitrate(self.bitrate)
			.with_delay(self.delay)
	}
	fn set_estimate(&mut self, estimate: Estimate) {
		self.jitter = estimate.jitter;
		self.bitrate = estimate.bitrate;
		self.delay = estimate.delay;
	}

	fn window(&self) -> Option<super::Window> {
		Some(
			super::Window::default()
				.with_start(self.start)
				.with_end(self.end)
				.with_timescale(self.timescale),
		)
	}
	fn set_window(&mut self, window: super::Window) {
		(self.start, self.end, self.timescale) = (window.start, window.end, window.timescale);
	}
}

/// Caller-provided catalog fields for a video track: a starting point for what the importer detects.
///
/// Every field is optional and fills only a gap the stream leaves; a value the stream reveals (the
/// dimensions from an SPS, ...) always wins, so a detected change just updates the catalog. Two differ:
/// the [`bitrate`](Self::bitrate) outranks the stream's, and the [`jitter`](Self::jitter) raises it.
/// A [`codec`](Self::codec) alone is enough to publish the catalog before the first keyframe (the
/// decoder config then arrives in band). Use it for fields the stream may not reveal (bitrate) or to
/// skip that wait. Unless the catalog [waits for estimates](super::Config::with_estimate_wait), a
/// track carries only the `bitrate`, `framerate`, `jitter`, and `delay` that the stream, its
/// container, or this hint declares.
///
/// Video importers take one because they build the [`VideoConfig`](hang::catalog::VideoConfig)
/// themselves, out of the bitstream, so the caller never holds the config to set these on. An audio
/// importer publishes a complete config from its init bytes, so the field those bytes can't carry
/// (bitrate) rides on [`AudioInit`](crate::import::AudioInit) instead.
#[derive(Clone, Default, Debug, PartialEq)]
#[non_exhaustive]
pub struct VideoHint {
	/// Human-readable rendition name, plumbed through from [`Init::label`](crate::import::Init::label).
	///
	/// Not a hint: every other field here seeds something the stream may also reveal, while a label
	/// can only ever come from the caller. It rides along so one `apply` writes the whole config.
	pub(crate) label: Option<String>,
	/// The video codec.
	pub codec: Option<hang::catalog::VideoCodec>,
	/// The encoded width in pixels.
	pub coded_width: Option<u32>,
	/// The encoded height in pixels.
	pub coded_height: Option<u32>,
	/// The width of the aspect ratio the whole picture is displayed at, not the sample aspect.
	pub display_aspect_width: Option<u32>,
	/// The height of the aspect ratio the whole picture is displayed at.
	pub display_aspect_height: Option<u32>,
	/// The colour the pixels carry. Each field the stream signals outranks the hint's.
	pub color: Option<hang::catalog::Color>,
	/// The maximum bitrate in bits per second. It outranks the one the stream declares, which bounds
	/// the encoder's rate control and may sit far above what it was asked for.
	pub bitrate: Option<u64>,
	/// The frame rate in frames per second.
	pub framerate: Option<f64>,
	/// The rendition's [`reorder`](hang::catalog::VideoConfig::reorder) depth.
	pub reorder: Option<u8>,
	/// If true, the decoder optimizes for latency.
	pub optimize_for_latency: Option<bool>,
	/// The maximum jitter before the next frame is emitted. The larger of this and the reordering the
	/// stream declares is published, since each is a floor for the consumer's buffer.
	pub jitter: Option<Duration>,
	/// How far this rendition trails the broadcast's earliest rendition.
	pub delay: Option<Duration>,
	/// The container wrapping each frame on the wire.
	///
	/// Unlike the other fields this is a choice, not a hint: the bitstream never reveals a
	/// container, so it is applied to every config the importer publishes rather than filling a gap.
	pub container: hang::catalog::Container,
	/// The rendition's [`preference`](hang::catalog::VideoConfig::preference).
	///
	/// A choice like the container: the bitstream never reveals it, so every config gets it.
	pub preference: i32,
}

/// Fill `slot` from `value` only when the slot is still empty, so a value the stream detected always
/// wins over the caller's hint.
fn fill<T>(slot: &mut Option<T>, value: Option<T>) {
	if slot.is_none() {
		*slot = value;
	}
}

impl From<hang::catalog::VideoConfig> for VideoHint {
	/// Carry a whole rendition across as hints, for a caller that already knows what its encoder
	/// emits (moq-video probes its encoder for exactly this).
	///
	/// Total by construction: every field the hint can hold is taken from the config, so there is no
	/// per-field copy for a caller to forget. Fields with no hint slot (`broadcast`, `description`,
	/// `enabled`) are set through the catalog directly.
	fn from(config: hang::catalog::VideoConfig) -> Self {
		Self {
			label: config.label,
			codec: Some(config.codec),
			coded_width: config.coded_width,
			coded_height: config.coded_height,
			display_aspect_width: config.display_aspect_width,
			display_aspect_height: config.display_aspect_height,
			color: config.color,
			bitrate: config.bitrate,
			framerate: config.framerate,
			reorder: config.reorder,
			optimize_for_latency: config.optimize_for_latency,
			jitter: config.jitter,
			delay: config.delay,
			container: config.container,
			preference: config.preference,
		}
	}
}

impl VideoHint {
	/// Fill a detected video config's absent optional fields from these hints.
	///
	/// Only the gaps: a value the stream detects (e.g. the dimensions from an SPS) is left untouched,
	/// so a resolution change updates the catalog instead of conflicting with the hint. An importer
	/// calls this on every config it publishes, before handing it to
	/// [`container::Producer::set`](crate::container::Producer::set), so a hinted field counts as
	/// supplied and is never overwritten by detection.
	pub fn apply(&self, config: &mut hang::catalog::VideoConfig) {
		fill(&mut config.label, self.label.clone());
		fill(&mut config.coded_width, self.coded_width);
		fill(&mut config.coded_height, self.coded_height);
		fill(&mut config.display_aspect_width, self.display_aspect_width);
		fill(&mut config.display_aspect_height, self.display_aspect_height);
		crate::codec::color::fill(&mut config.color, self.color.as_ref(), "hint");
		config.bitrate = self.bitrate.or(config.bitrate);
		fill(&mut config.framerate, self.framerate);
		fill(&mut config.reorder, self.reorder);
		fill(&mut config.optimize_for_latency, self.optimize_for_latency);
		config.jitter = config.jitter.max(self.jitter);
		fill(&mut config.delay, self.delay);
		config.container = self.container.clone();
		config.preference = self.preference;
	}

	/// Build a config from these fields alone, or `None` if the codec is missing. Used to publish
	/// the catalog before the stream is parsed.
	pub(crate) fn to_config(&self) -> Option<hang::catalog::VideoConfig> {
		let codec = self.codec.clone()?;
		let mut config = hang::catalog::VideoConfig::new(codec);
		self.apply(&mut config);
		Some(config)
	}
}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::VideoConfig {
	fn declared_track(&self) -> Option<&str> {
		self.track.as_deref()
	}
	fn set_track(&mut self, track: String) {
		self.track = Some(track);
	}
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.video.renditions.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.video.renditions.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.video.renditions.remove(name);
	}

	fn estimate(&self) -> Estimate {
		Estimate::default()
			.with_jitter(self.jitter)
			.with_bitrate(self.bitrate)
			.with_delay(self.delay)
			.with_framerate(self.framerate.filter(|fps| *fps != 0.0))
	}
	fn set_estimate(&mut self, estimate: Estimate) {
		self.jitter = estimate.jitter;
		self.bitrate = estimate.bitrate;
		self.delay = estimate.delay;
		self.framerate = estimate.framerate;
	}

	fn window(&self) -> Option<super::Window> {
		Some(
			super::Window::default()
				.with_start(self.start)
				.with_end(self.end)
				.with_timescale(self.timescale),
		)
	}
	fn set_window(&mut self, window: super::Window) {
		(self.start, self.end, self.timescale) = (window.start, window.end, window.timescale);
	}
}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::AudioConfig {
	fn declared_track(&self) -> Option<&str> {
		self.track.as_deref()
	}
	fn set_track(&mut self, track: String) {
		self.track = Some(track);
	}
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.audio.renditions.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.audio.renditions.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.audio.renditions.remove(name);
	}

	fn estimate(&self) -> Estimate {
		Estimate::default()
			.with_jitter(self.jitter)
			.with_bitrate(self.bitrate)
			.with_delay(self.delay)
	}
	fn set_estimate(&mut self, estimate: Estimate) {
		self.jitter = estimate.jitter;
		// Gaps change measured throughput, but PCM bitrate is fixed by the sample format.
		if self.codec != hang::catalog::AudioCodec::Pcm {
			self.bitrate = estimate.bitrate;
		}
		self.delay = estimate.delay;
	}

	fn window(&self) -> Option<super::Window> {
		Some(
			super::Window::default()
				.with_start(self.start)
				.with_end(self.end)
				.with_timescale(self.timescale),
		)
	}
	fn set_window(&mut self, window: super::Window) {
		(self.start, self.end, self.timescale) = (window.start, window.end, window.timescale);
	}
}

impl<E: CatalogExt> RenditionConfig<E> for hang::catalog::TextConfig {
	fn declared_track(&self) -> Option<&str> {
		self.track.as_deref()
	}
	fn set_track(&mut self, track: String) {
		self.track = Some(track);
	}
	fn insert(self, catalog: &mut Catalog<E>, name: &str) {
		catalog.text.renditions.insert(name.to_string(), self);
	}
	fn get_mut<'a>(catalog: &'a mut Catalog<E>, name: &str) -> Option<&'a mut Self> {
		catalog.text.renditions.get_mut(name)
	}
	fn remove(catalog: &mut Catalog<E>, name: &str) {
		catalog.text.renditions.remove(name);
	}
	fn estimate(&self) -> Estimate {
		Estimate::default().with_jitter(self.jitter).with_delay(self.delay)
	}
	fn set_estimate(&mut self, estimate: Estimate) {
		self.jitter = estimate.jitter;
		self.delay = estimate.delay;
	}

	fn window(&self) -> Option<super::Window> {
		Some(
			super::Window::default()
				.with_start(self.start)
				.with_end(self.end)
				.with_timescale(self.timescale),
		)
	}
	fn set_window(&mut self, window: super::Window) {
		(self.start, self.end, self.timescale) = (window.start, window.end, window.timescale);
	}
}

/// `declared` with the fields it leaves unset taken from `measured`. Jitter is a floor, so the larger
/// of the two stands.
fn fill_measured(mut declared: Estimate, measured: &Estimate) -> Estimate {
	declared.jitter = declared.jitter.max(measured.jitter);
	fill(&mut declared.bitrate, measured.bitrate);
	fill(&mut declared.delay, measured.delay);
	fill(&mut declared.framerate, measured.framerate);
	declared
}

/// Refuse an in-place change to the fields that determine the track identity of `name`.
pub(super) fn check_identity<E: CatalogExt>(previous: &Catalog<E>, next: &Catalog<E>, name: &str) -> crate::Result<()> {
	if let (Some(previous), Some(next)) = (previous.video.renditions.get(name), next.video.renditions.get(name))
		&& previous.broadcast() == next.broadcast()
		&& hang::catalog::Reference::track(previous, name) == hang::catalog::Reference::track(next, name)
		&& !previous.same_identity(next)
	{
		return Err(crate::Error::IdentityChanged(name.to_string()));
	}
	if let (Some(previous), Some(next)) = (previous.audio.renditions.get(name), next.audio.renditions.get(name))
		&& previous.broadcast() == next.broadcast()
		&& hang::catalog::Reference::track(previous, name) == hang::catalog::Reference::track(next, name)
		&& !previous.same_identity(next)
	{
		return Err(crate::Error::IdentityChanged(name.to_string()));
	}
	if let (Some(previous), Some(next)) = (previous.text.renditions.get(name), next.text.renditions.get(name))
		&& previous.broadcast() == next.broadcast()
		&& hang::catalog::Reference::track(previous, name) == hang::catalog::Reference::track(next, name)
		&& !previous.same_identity(next)
	{
		return Err(crate::Error::IdentityChanged(name.to_string()));
	}
	if let (Some(previous), Some(next)) = (
		previous.thumbnail.renditions.get(name),
		next.thumbnail.renditions.get(name),
	) && previous.broadcast() == next.broadcast()
		&& hang::catalog::Reference::track(previous, name) == hang::catalog::Reference::track(next, name)
		&& (previous.mime != next.mime || previous.width != next.width || previous.height != next.height)
	{
		return Err(crate::Error::IdentityChanged(name.to_string()));
	}
	Ok(())
}

/// A clonable reservation context handed to importers so they declare their tracks up front.
///
/// Made via [`Producer::reserve`]. While any `Reserved` clone is alive the track set may still
/// grow, so the catalog is withheld from the broadcast. Each track constructor reserves a
/// rendition by name and counts as outstanding until its returned producer publishes a config or
/// is dropped. Once every clone is dropped *and* every reservation resolves, the first catalog
/// snapshot is published atomically with the complete track list, so a one-shot muxer (fMP4,
/// MPEG-TS) never sees a half-converged catalog.
///
/// It only gates the catalog: the timestamps written through it land verbatim on the catalog's
/// clock. A source on a timeline of its own shifts them through a [`Timebase`](super::Timebase).
pub struct Reserved<E: CatalogExt = ()> {
	catalog: Producer<E>,
	interval: Option<std::time::Duration>,
	/// The first frame of the tracks reserved here, when known.
	starts: Option<moq_net::Timestamp>,
	role: Role,
}

/// Who holds a [`Reserved`].
enum Role {
	/// The publisher, which reserved `minted` tracks through it, created when `joins` media tracks
	/// had joined the catalog. One that reserves exactly one track may be adding its tracks one at
	/// a time; one that reserves none or several, and outlived a media track joining, bounds a
	/// batch, whose tracks the gate opens on together. One no track joined under bounds nothing,
	/// however its clones were released.
	Publisher {
		minted: std::sync::atomic::AtomicUsize,
		joins: u64,
	},
	/// A rendition, until its config is published.
	Rendition,
}

impl<E: CatalogExt> Reserved<E> {
	pub(super) fn new(catalog: Producer<E>) -> Self {
		catalog.add_reserver();
		Self {
			role: Role::Publisher {
				minted: Default::default(),
				joins: catalog.joins(),
			},
			catalog,
			interval: None,
			starts: None,
		}
	}

	/// Publish the tracks reserved here as starting at `at`, their first frame, rather than now.
	pub(crate) fn starting(mut self, at: moq_net::Timestamp) -> Self {
		self.starts = Some(at);
		self
	}

	/// The rendition's own hold on the gate, released once its config is published.
	fn rendition(&self) -> Self {
		let mut rendition = self.clone();
		rendition.role = Role::Rendition;
		rendition
	}

	/// Declare the track's longest group (its GOP), which the catalog's `sync.interval`
	/// promises. Without one, a video or audio track measures it over its first second or group,
	/// whichever is longer, before the interval is declared.
	pub fn with_interval(mut self, interval: impl Into<Option<std::time::Duration>>) -> Self {
		self.interval = interval.into();
		self
	}

	/// Track properties for a media track under this catalog, carrying any max age it declares.
	/// See [`Producer::track_info`](super::Producer::track_info).
	pub fn track_info(&self, priority: i8) -> moq_net::track::Info {
		self.catalog.track_info(priority)
	}

	/// Reserve a rendition of config type `C` under `name`, returning its internal owner.
	///
	/// The owner holds its own `Reserved` clone, so the catalog stays withheld until its config is
	/// published (or it is dropped). Prefer [`video`](Self::video) / [`audio`](Self::audio) for the
	/// built-in media configs.
	///
	/// Errors if the name is already taken in this section, whether by a live rendition or by an
	/// entry in the catalog. Sections are independent, so the same name in `video` and `audio` is
	/// two unrelated renditions.
	pub(crate) fn init<C: RenditionConfig<E>>(&self, name: impl Into<String>) -> crate::Result<Rendition<E, C>> {
		Rendition::new(self.rendition(), name.into())
	}

	/// Publish a reserved video track and own its catalog rendition.
	pub fn video<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::VideoConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::VideoConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish a reserved audio track and own its catalog rendition.
	pub fn audio<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::AudioConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::AudioConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish a reserved text track and own its catalog rendition.
	pub fn text<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::TextConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::TextConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish a reserved track using a custom catalog config.
	pub fn track<C, R>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<R>>,
	) -> crate::Result<crate::container::Producer<C, R>>
	where
		C: crate::container::Container,
		R: RenditionConfig<E>,
		crate::Error: From<C::Error>,
	{
		let rendition = self.init(track.name())?;
		if let Role::Publisher { minted, .. } = &self.role {
			minted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		}
		self.catalog
			.media(track, container, rendition, config.into(), self.interval)
	}

	/// Resolve a timestamp on the broadcast's shared clock (see [`Producer::timestamp`]).
	pub fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		self.catalog.timestamp(hint)
	}

	/// The underlying catalog [`Producer`], for edits that outlive this reservation.
	///
	/// A container importer holds one to edit the catalog directly (e.g. its per-frame reconcile, or
	/// track removals after its initial set is declared) while the reservation itself is dropped to
	/// open the gate. The returned handle does not gate: only live `Reserved`s do.
	pub(crate) fn producer(&self) -> Producer<E> {
		self.catalog.clone()
	}
}

impl<E: CatalogExt> Clone for Reserved<E> {
	fn clone(&self) -> Self {
		let mut reserved = Self::new(self.catalog.clone()).with_interval(self.interval);
		reserved.starts = self.starts;
		reserved
	}
}

impl<E: CatalogExt> Drop for Reserved<E> {
	fn drop(&mut self) {
		let batch = match &self.role {
			Role::Publisher { minted, joins } => {
				minted.load(std::sync::atomic::Ordering::Relaxed) != 1 && self.catalog.joins() > *joins
			}
			Role::Rendition => false,
		};
		self.catalog.release_reserver(batch);
	}
}

/// A reserved rendition of config type `C`, retired from the catalog on drop unless it
/// [finished](Self::finish).
///
/// Made via [`Reserved::init`] (or [`video`](Reserved::video) / [`audio`](Reserved::audio)). Fill
/// it in with [`set`](Self::set) and refine it in place with [`update`](Self::update). Until it's
/// set (or dropped) it holds a [`Reserved`] clone, so an unresolved rendition keeps the initial
/// catalog publish gated. On drop the rendition is removed from the shared catalog.
///
/// It owns its name for its whole lifetime, from reservation rather than from `set`, so nothing
/// else can reserve that name in the same section meanwhile. That's what a lazily-configured
/// importer needs: an H.264 track publishes no config until its first SPS, and the name has to be
/// unavailable through that window or an entry written into it is overwritten by `set` and then
/// deleted by this `Drop`. Author a rendition by holding one of these, not by writing to
/// `catalog.video` / `catalog.audio` through a [`Guard`](super::Guard), which is raw access to the
/// catalog document and enforces nothing.
pub(crate) struct Rendition<E: CatalogExt, C: RenditionConfig<E>> {
	catalog: Producer<E>,
	name: String,
	/// The reservation this rendition holds until its config is set (or it's dropped unfulfilled).
	/// `Some` gates the initial publish; cleared by [`set`](Self::set).
	gate: Option<Reserved<E>>,
	/// Whether a config has been published, so a lazily-configured importer (e.g. H.264 before its
	/// SPS) holds the handle without a catalog entry, and drops without a spurious removal.
	present: bool,
	/// The rendition this one takes the catalog entry of when its config is first set.
	replaces: Option<String>,
	/// Whether the initial publish waits for this rendition's measurement.
	wait: Wait,
	/// What that measurement supplied, kept across reconfiguration.
	measured: Estimate,
	/// Where the track's media is, which its next catalog change takes effect at: `None` until the
	/// first frame is known.
	change: Option<Change>,
	/// The physical track name, once a config declares one or a reconfigure moves it.
	track: Option<String>,
	/// The catalog took over the entry and its name when the track finished.
	retained: bool,
	_config: PhantomData<fn() -> C>,
}

/// A rendition's part in the initial publish's [wait](super::Config::with_estimate_wait).
#[derive(Clone, Copy, PartialEq)]
enum Wait {
	/// It holds nothing back, and never will.
	Off,
	/// The publish waits for its measurement.
	Measuring,
	/// It was measured, or declared its rates, but another rendition wasn't, so its media still counts
	/// toward the timeout, past what it had written `from` when that started.
	Counting { from: Duration },
}

/// What an edit of a rendition's catalog entry does.
#[derive(Clone, Copy)]
enum Edit {
	/// Only its [`Estimate`] fields move.
	Estimated,
	/// The rendition is disabled.
	Disabled,
	/// The rendition is enabled again.
	Resumed,
	/// It is listed, or its media is described differently from here on.
	Changed,
}

impl Edit {
	/// Edit `catalog` when this takes effect, the track's own media being at `change`.
	fn open<E: CatalogExt>(
		self,
		catalog: &mut Producer<E>,
		change: Option<Change>,
	) -> crate::Result<super::Guard<'_, E>> {
		match self {
			// What the track wrote ends where it paused; a resuming keyframe names where it picks
			// back up, otherwise it resumes now.
			Self::Resumed => match change {
				Some(Change::From(at)) => catalog.edit_at(Some(Change::From(at))),
				_ => catalog.edit(),
			},
			Self::Changed | Self::Disabled => catalog.edit_at(change),
			Self::Estimated => catalog.edit_by(change),
		}
	}
}

/// What a track measured so far.
pub(crate) struct Measurement {
	pub estimate: Estimate,
	/// Whether it closed a whole window, or the track ended.
	pub settled: bool,
	/// How much media the track wrote.
	pub media: Duration,
}

/// A single video track's catalog rendition. See [`Rendition`].
pub(crate) type VideoTrack<E = ()> = Rendition<E, hang::catalog::VideoConfig>;
/// A single audio track's catalog rendition. See [`Rendition`].
pub(crate) type AudioTrack<E = ()> = Rendition<E, hang::catalog::AudioConfig>;
/// A single text (caption/subtitle) track's catalog rendition. See [`Rendition`].
impl<E: CatalogExt, C: RenditionConfig<E>> Rendition<E, C> {
	/// Mint the successor track name for a decoder identity change.
	pub(crate) fn fresh_track(&self, info: moq_net::track::Info) -> moq_net::track::Producer {
		self.catalog.fresh_track(&self.name, info)
	}

	/// Publish a decoder identity change on a fresh track while retaining this rendition ID.
	pub(crate) fn move_track(&mut self, config: C) -> crate::Result<()> {
		let track = config.declared_track().map(str::to_owned);
		let measurable = Self::measurable(&config.estimate());
		let mut guard = self.catalog.edit_at(self.change)?;
		// Replacing its own entry returns the outgoing config, for a failed publish to put back.
		let previous = guard.write(&self.name, config, Some(&self.name))?;
		if Self::timed() {
			// The outgoing track's measurement says nothing about the successor's.
			if self.wait == Wait::Measuring {
				guard.measured();
			}
			self.wait = Self::arm(&mut guard, measurable);
		}
		guard.commit_or_restore(Some(self.name.as_str()).zip(previous))?;
		self.measured = Estimate::default();
		self.replaces = None;
		self.gate = None;
		self.track = track;
		Ok(())
	}

	/// Join the replacement track to the catalog's shared group interval.
	pub(crate) fn join(&self, interval: Option<std::time::Duration>) -> super::interval::Member {
		self.catalog.join(interval)
	}

	fn new(reserved: Reserved<E>, name: String) -> crate::Result<Self> {
		let change = reserved.starts.map(Change::From);
		let mut rendition = Self::owned(reserved.producer(), Some(reserved), name, None)?;
		rendition.change = change;
		Ok(rendition)
	}

	/// Note where the track's media is: its next catalog change takes effect there.
	pub(crate) fn mark(&mut self, change: Change) {
		self.change = Some(match (self.change, change) {
			// Listed only once its frames say how, it still starts at the first of them.
			(None, Change::Past(at)) if !self.present => Change::From(at),
			// Where the track said it starts, over a guess such as where its program is.
			(_, Change::From(_)) if !self.present => change,
			(Some(first), Change::Past(_)) if !self.present => first,
			(last, change) => last.map_or(change, |last| last.later(change)),
		});
	}

	pub(super) fn live(catalog: Producer<E>, name: String) -> crate::Result<Self> {
		Self::owned(catalog, None, name, None)
	}

	fn owned(
		catalog: Producer<E>,
		gate: Option<Reserved<E>>,
		name: String,
		replaces: Option<String>,
	) -> crate::Result<Self> {
		// Take the name now, not at `set`: a lazily-configured importer (H.264 before its first SPS)
		// has no catalog entry until much later, and the name has to be ours for that whole window.
		catalog.acquire::<C>(&name, replaces.is_some())?;

		Ok(Self {
			catalog,
			gate,
			name,
			present: false,
			replaces,
			wait: Wait::Off,
			measured: Estimate::default(),
			change: None,
			track: None,
			retained: false,
			_config: PhantomData,
		})
	}

	/// The track name this rendition is keyed by.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// A fresh estimator measuring `delay` against the catalog's other renditions.
	pub(crate) fn estimator(&self) -> super::Estimator {
		self.catalog.estimator()
	}

	/// Resolve a timestamp on the broadcast's shared clock (see [`Producer::timestamp`]).
	pub fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		self.catalog.timestamp(hint)
	}

	/// Validate and publish the rendition, fulfilling its reservation only after the edit succeeds.
	///
	/// The config's [`Estimate`] fields are published as given: nothing measured replaces them. A
	/// caller declares them on the config, or (for a config an importer builds out of the bitstream)
	/// hands the importer a hint like [`VideoHint`]. Unset jitter and delay keep the published floor
	/// across reconfiguration.
	pub(crate) fn set(&mut self, mut config: C) -> crate::Result<()> {
		let track = self
			.track
			.clone()
			.or_else(|| config.declared_track().map(str::to_owned));
		if let Some(track) = &track {
			config.set_track(track.clone());
		}
		let mut estimate = config.estimate();
		let listing = !self.present;
		let measurable = Self::measurable(&estimate);
		if self.present {
			let published = self.config()?.estimate();
			estimate.jitter = estimate.jitter.or(published.jitter);
			estimate.delay = estimate.delay.or(published.delay);
			// What was measured above the caller's own numbers is no decrease of theirs.
			estimate = fill_measured(estimate, &self.measured);
			Self::check_decrease(&published, &estimate)?;
		}
		config.set_estimate(estimate);
		let edit = match listing {
			true => Edit::Changed,
			false => self.edit(&config)?,
		};
		{
			let mut guard = edit.open(&mut self.catalog, self.change)?;
			let replaced = guard.write(&self.name, config, self.replaces.as_deref())?;
			self.present = true;
			guard.list::<C>(&self.name);
			if listing && Self::timed() {
				self.wait = Self::arm(&mut guard, measurable);
			}
			guard.commit_or_restore(self.replaces.as_deref().zip(replaced))?;
		}
		self.replaces = None;
		self.gate = None;
		self.track = track;
		if matches!(edit, Edit::Disabled | Edit::Resumed)
			&& let Some(Change::From(at)) = self.change
		{
			self.change = Some(Change::Past(at));
		}
		Ok(())
	}

	/// Hand the entry of the finished `track` to the catalog, which keeps it listed with the window
	/// `span` fills in, and its name reserved, until its [history cutoff](super::Config::with_max_age).
	///
	/// Without a known or declared end there is no window to list, so the entry leaves with this
	/// handle, as it does for a config that has none.
	pub(crate) fn finish(&mut self, span: Span, track: &moq_net::track::Producer) -> crate::Result<()> {
		if !self.present || self.retained {
			return Ok(());
		}
		// A closed catalog lists nothing further, and a direct edit may have removed the entry.
		let Ok(mut guard) = self.catalog.edit_at(self.change) else {
			return Ok(());
		};
		let Some(mut config) = guard.config::<C>(&self.name) else {
			return Ok(());
		};
		let Some(window) = config.window().and_then(|window| window.close(span)) else {
			return Ok(());
		};
		config.set_window(window);
		guard.write(&self.name, config, None)?;
		guard.retain::<C>(&self.name, track.clone(), window, span);
		self.retained = true;
		if self.wait == Wait::Measuring {
			guard.measured();
			self.wait = Wait::Off;
		}
		Ok(())
	}

	/// Drop the finished renditions the catalog no longer keeps now that media reached `edge`.
	pub(crate) fn expire(&self, edge: Option<moq_net::Timestamp>) {
		self.catalog.expire(edge);
	}

	/// Hold the initial publish for a newly listed track's measurement, if it has a rate left to
	/// measure.
	fn arm(guard: &mut super::Guard<'_, E>, measurable: bool) -> Wait {
		if measurable {
			guard.wait();
		}
		match guard.waiting() {
			None => Wait::Off,
			Some(_) if measurable => Wait::Measuring,
			Some(_) => Wait::Counting { from: Duration::ZERO },
		}
	}

	fn is<T: 'static>() -> bool {
		std::any::TypeId::of::<C>() == std::any::TypeId::of::<T>()
	}

	/// Whether the track's media counts toward the wait: text and data tracks have no rate worth
	/// waiting for.
	fn timed() -> bool {
		Self::is::<hang::catalog::VideoConfig>() || Self::is::<hang::catalog::AudioConfig>()
	}

	/// Whether a config declaring only `estimate` leaves a rate for the track's media to measure.
	fn measurable(estimate: &Estimate) -> bool {
		Self::timed() && estimate.bitrate.is_none()
			|| Self::is::<hang::catalog::VideoConfig>() && estimate.framerate.is_none()
	}

	/// Whether the initial publish still reads this rendition's [`measure`](Self::measure).
	pub(crate) fn measuring(&self) -> bool {
		self.wait != Wait::Off
	}

	/// Take what the track measured so far toward the initial publish, which goes out if it was
	/// waiting only for this. Does nothing without a [wait](super::Config::with_estimate_wait).
	pub(crate) fn measure(&mut self, measurement: Measurement) {
		if !self.measuring() {
			return;
		}
		// A closed catalog has no initial publish left to wait.
		let Ok(mut guard) = self.catalog.edit() else {
			self.wait = Wait::Off;
			return;
		};
		let Some(wait) = guard.waiting() else {
			self.wait = Wait::Off;
			return;
		};
		let from = match &mut self.wait {
			Wait::Counting { from } => {
				// A break in the timeline starts its media over.
				*from = match wait.armed() {
					true => (*from).min(measurement.media),
					false => measurement.media,
				};
				*from
			}
			Wait::Off | Wait::Measuring => Duration::ZERO,
		};
		if measurement.settled && self.wait == Wait::Measuring {
			self.wait = Wait::Counting { from: Duration::ZERO };
			// A direct edit may have removed the entry, leaving nothing to fill.
			if let Some(config) = C::get_mut(&mut guard, &self.name) {
				config.set_estimate(fill_measured(config.estimate(), &measurement.estimate));
			}
			self.measured = measurement.estimate;
			guard.measured();
		}
		guard.outlast(measurement.media - from);
	}

	/// Advertise at least `jitter`, leaving every other field as published.
	pub(crate) fn raise_jitter(&mut self, jitter: Duration) -> crate::Result<()> {
		if !self.present {
			return Err(self.unpublished());
		}
		// A direct catalog edit can remove a rendition while the importer is still writing.
		// Keep the read and update under one lock so an estimate never restores a removed entry.
		let mut guard = self.catalog.edit_by(self.change)?;
		let Some(mut config) = guard.config::<C>(&self.name) else {
			return Ok(());
		};
		let mut estimate = config.estimate();
		if estimate.jitter >= Some(jitter) {
			return Ok(());
		}
		estimate.jitter = Some(jitter);
		config.set_estimate(estimate);
		guard.write(&self.name, config, None)?;
		guard.commit()
	}

	/// Refuse a config that lowers the jitter or delay already advertised to subscribers.
	fn check_decrease(previous: &Estimate, next: &Estimate) -> crate::Result<()> {
		if next.jitter < previous.jitter {
			return Err(crate::Error::JitterDecreased);
		}
		if next.delay < previous.delay {
			return Err(crate::Error::DelayDecreased);
		}
		Ok(())
	}

	/// Why an unpublished rendition can't be edited: the catalog's terminal error once it is closed,
	/// since a handle made after a failed finish must report that failure, else `NotPublished`.
	fn unpublished(&self) -> crate::Error {
		self.catalog.closed().unwrap_or(crate::Error::NotPublished)
	}

	/// Refine the rendition, refusing an unserializable edit before retaining it.
	pub(crate) fn config(&self) -> crate::Result<C> {
		self.current()?.ok_or(crate::Error::NotPublished)
	}

	/// The current config, if published. A closed catalog still reports its terminal error
	/// when a caller tries to publish the first config.
	pub(crate) fn current(&self) -> crate::Result<Option<C>> {
		if self.present {
			return Ok(self.catalog.config::<C>(&self.name));
		}
		self.catalog.closed().map_or(Ok(None), Err)
	}

	pub(crate) fn replace(&mut self, config: C) -> crate::Result<()> {
		self.stage(config)?.commit()
	}

	/// Advertise `bitrate`, leaving every other field as published.
	pub(crate) fn supply_bitrate(&mut self, bitrate: u64) -> crate::Result<()> {
		let mut config = self.config()?;
		let mut estimate = config.estimate();
		estimate.bitrate = Some(bitrate);
		config.set_estimate(estimate);
		self.replace(config)
	}

	/// Write `config` into the catalog and publish it as a dropped catalog [`Guard`](super::Guard)
	/// does: a failed publish drops the catalog tracks rather than returning. Errors only when
	/// `config` is refused before it reaches the catalog.
	pub(crate) fn replace_on_drop(&mut self, config: C) -> crate::Result<()> {
		drop(self.stage(config)?);
		Ok(())
	}

	/// Write `config` into the catalog, leaving the caller to choose how the guard publishes it.
	fn stage(&mut self, mut config: C) -> crate::Result<super::Guard<'_, E>> {
		if !self.present {
			return Err(self.unpublished());
		}
		if let Some(track) = &self.track {
			config.set_track(track.clone());
		}
		Self::check_decrease(&self.config()?.estimate(), &config.estimate())?;
		let edit = self.edit(&config)?;
		let mut guard = edit.open(&mut self.catalog, self.change)?;
		guard.write(&self.name, config, None)?;
		if matches!(edit, Edit::Disabled | Edit::Resumed)
			&& let Some(Change::From(at)) = self.change
		{
			self.change = Some(Change::Past(at));
		}
		Ok(guard)
	}

	/// What replacing the published config with `next` does.
	fn edit(&self, next: &C) -> crate::Result<Edit> {
		let published = self.config()?;
		let edit = Self::compare::<hang::catalog::VideoConfig>(&published, next, |config| config.enabled)
			.or_else(|| Self::compare::<hang::catalog::AudioConfig>(&published, next, |config| config.enabled));
		// No export writes the other kinds, whose change has no media to line up with.
		Ok(edit.unwrap_or(Edit::Estimated))
	}

	/// How `next` differs from `published`, or `None` when they aren't of type `T`.
	fn compare<T>(published: &C, next: &C, enabled: impl Fn(&T) -> bool) -> Option<Edit>
	where
		T: RenditionConfig<E> + PartialEq,
	{
		let bare = |config: &C| {
			let mut config = (config as &dyn std::any::Any).downcast_ref::<T>()?.clone();
			config.set_estimate(Estimate::default());
			Some(config)
		};
		let (published, next) = (bare(published)?, bare(next)?);
		Some(match published == next {
			true => Edit::Estimated,
			false if enabled(&next) && !enabled(&published) => Edit::Resumed,
			false if !enabled(&next) && enabled(&published) => Edit::Disabled,
			false => Edit::Changed,
		})
	}
}

// Manual so a config that isn't `Debug` doesn't cost the handle its own, and because the interesting
// state is the name and whether it has published yet.
impl<E: CatalogExt, C: RenditionConfig<E>> std::fmt::Debug for Rendition<E, C> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Rendition")
			.field("name", &self.name)
			.field("published", &self.present)
			.finish_non_exhaustive()
	}
}

impl<E: CatalogExt, C: RenditionConfig<E>> Drop for Rendition<E, C> {
	fn drop(&mut self) {
		if self.retained {
			return;
		}
		// The entry and the name it holds are released together under one lock. Removing mutates the
		// catalog, so the guard publishes it (immediately if live, else it accumulates until the gate
		// opens). A closed catalog has nothing left to release from.
		if let Ok(mut catalog) = self.catalog.edit_at(self.change) {
			catalog.release::<C>(&self.name, self.present);
			if self.wait == Wait::Measuring {
				catalog.measured();
			}
		}
		// Our reservation (`gate`) drops here. If still held (never set), its release flushes any
		// staged change; if already released by `set`, this is a no-op.
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::catalog::Stream as _;

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	fn video_track() -> (moq_net::broadcast::Producer, super::super::Producer, VideoTrack) {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = super::super::Producer::new(&mut broadcast, super::super::Config::default()).unwrap();
		let reserved = catalog.reserve();
		let rendition = reserved.init::<hang::catalog::VideoConfig>("v").unwrap();
		// Drop the standalone reservation so only the rendition's own gate remains, which `set`
		// clears; the broadcast handle is returned so the produced tracks outlive the catalog.
		drop(reserved);
		(broadcast, catalog, rendition)
	}

	fn config(bitrate: Option<u64>, jitter: Option<Duration>) -> hang::catalog::VideoConfig {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.bitrate = bitrate;
		config.jitter = jitter;
		config
	}

	#[test]
	fn video_identity_edits_are_refused_without_changing_the_catalog() {
		let original = config(Some(1_000_000), None);
		let mut changed = Vec::new();
		let mut codec = original.clone();
		codec.codec = "avc1.42c01e".parse().unwrap();
		changed.push(codec);
		let mut description = original.clone();
		description.description = Some(bytes::Bytes::from_static(&[1, 2, 3]));
		changed.push(description);
		let mut container = original.clone();
		container.container = hang::catalog::Container::Loc;
		changed.push(container);
		let mut width = original.clone();
		width.display_aspect_width = Some(4);
		changed.push(width);
		let mut height = original.clone();
		height.display_aspect_height = Some(3);
		changed.push(height);
		for next in changed {
			for operation in ["set", "replace", "stage"] {
				let (_broadcast, catalog, mut rendition) = video_track();
				rendition.set(original.clone()).unwrap();
				let refused = match operation {
					"set" => rendition.set(next.clone()).is_err(),
					"replace" => rendition.replace(next.clone()).is_err(),
					"stage" => rendition.stage(next.clone()).is_err(),
					_ => unreachable!(),
				};
				assert!(refused, "{operation} retained identity change {next:?}");
				assert_eq!(catalog.snapshot().video.renditions["v"], original);
			}
		}
	}

	#[test]
	fn video_size_and_estimates_can_change_in_place() {
		let (_broadcast, catalog, mut rendition) = video_track();
		let mut original = config(Some(1_000_000), None);
		original.coded_width = Some(1280);
		original.coded_height = Some(720);
		original.framerate = Some(60.0);
		rendition.set(original.clone()).unwrap();
		let mut next = original;
		next.coded_width = Some(1920);
		next.coded_height = Some(1080);
		next.bitrate = Some(500_000);
		next.framerate = Some(30.0);
		rendition.set(next.clone()).unwrap();
		assert_eq!(catalog.snapshot().video.renditions["v"], next);
	}

	#[test]
	fn audio_identity_edits_are_refused_without_changing_the_catalog() {
		let _clock = crate::clock::mock();
		let original = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let mut changed = Vec::new();
		let mut codec = original.clone();
		codec.codec = hang::catalog::AudioCodec::Flac;
		changed.push(codec);
		let mut description = original.clone();
		description.description = Some(bytes::Bytes::from_static(&[1, 2, 3]));
		changed.push(description);
		let mut container = original.clone();
		container.container = hang::catalog::Container::Loc;
		changed.push(container);
		let mut sample_rate = original.clone();
		sample_rate.sample_rate = 44_100;
		changed.push(sample_rate);
		let mut channels = original.clone();
		channels.channel_count = 1;
		changed.push(channels);
		for next in changed {
			for operation in ["set", "replace", "stage"] {
				let mut broadcast = moq_net::broadcast::Info::new().produce();
				let catalog = super::super::Producer::new(&mut broadcast, super::super::Config::default()).unwrap();
				let reserved = catalog.reserve();
				let mut rendition = reserved.init::<hang::catalog::AudioConfig>("a").unwrap();
				drop(reserved);
				rendition.set(original.clone()).unwrap();
				let refused = match operation {
					"set" => rendition.set(next.clone()).is_err(),
					"replace" => rendition.replace(next.clone()).is_err(),
					"stage" => rendition.stage(next.clone()).is_err(),
					_ => unreachable!(),
				};
				assert!(refused, "{operation} retained identity change {next:?}");
				assert_eq!(catalog.snapshot().audio.renditions["a"], original);
			}
		}
	}

	#[test]
	fn rejected_jitter_is_not_retained() {
		let (_broadcast, catalog, mut rendition) = video_track();
		assert!(rendition.set(config(None, Some(Duration::MAX))).is_err());
		assert!(catalog.snapshot().video.renditions.is_empty());
		rendition.set(config(None, Some(Duration::from_millis(100)))).unwrap();
		let mut invalid = rendition.config().unwrap();
		invalid.jitter = Some(Duration::MAX);
		assert!(rendition.replace(invalid).is_err());
		assert_eq!(
			catalog.snapshot().video.renditions.values().next().unwrap().jitter,
			Some(Duration::from_millis(100))
		);
	}

	#[test]
	fn published_jitter_never_decreases() {
		let (_broadcast, catalog, mut rendition) = video_track();
		rendition.set(config(None, Some(Duration::from_millis(100)))).unwrap();
		let smaller = config(None, Some(Duration::from_millis(50)));
		assert!(matches!(
			rendition.set(smaller.clone()),
			Err(crate::Error::JitterDecreased)
		));
		assert!(matches!(rendition.replace(smaller), Err(crate::Error::JitterDecreased)));
		assert_eq!(
			catalog.snapshot().video.renditions["v"].jitter,
			Some(Duration::from_millis(100))
		);
	}

	#[test]
	fn reconfigure_floors_only_unsupplied_fields() {
		let ms = Duration::from_millis;
		for supplied_jitter in [false, true] {
			for supplied_delay in [false, true] {
				let (_broadcast, catalog, mut rendition) = video_track();
				let mut first = config(None, Some(ms(100)));
				first.delay = Some(ms(200));
				rendition.set(first).unwrap();
				let mut next = config(Some(500_000), supplied_jitter.then_some(ms(150)));
				next.delay = supplied_delay.then_some(ms(250));
				next.coded_width = Some(1920);
				next.coded_height = Some(1080);
				next.framerate = Some(30.0);
				rendition.set(next.clone()).unwrap();
				let expected_jitter = Some(ms(if supplied_jitter { 150 } else { 100 }));
				let expected_delay = Some(ms(if supplied_delay { 250 } else { 200 }));
				next.jitter = expected_jitter;
				next.delay = expected_delay;
				assert_eq!(catalog.snapshot().video.renditions["v"], next);
			}
		}
	}

	/// A supplied zero delay is kept, and the catalog omits it on the wire, hang and MSF alike.
	#[test]
	fn a_supplied_zero_delay_is_omitted_on_the_wire() {
		let (_broadcast, catalog, mut rendition) = video_track();
		let mut supplied = config(None, None);
		supplied.delay = Some(Duration::ZERO);
		rendition.set(supplied).unwrap();
		assert_eq!(catalog.snapshot().video.renditions["v"].delay, Some(Duration::ZERO));

		let json = catalog.snapshot().to_json().unwrap();
		assert!(!json.contains("delay"), "{json}");
		let rendered = super::super::producer::to_msf(&catalog.snapshot(), &moq_net::Path::default(), &|_, _| true);
		assert!(rendered.tracks.iter().all(|track| track.delay.is_none()));
	}

	#[test]
	fn published_delay_never_decreases() {
		let (_broadcast, catalog, mut rendition) = video_track();
		let delayed = |delay| {
			let mut config = config(None, None);
			config.delay = delay;
			config
		};
		rendition.set(delayed(Some(Duration::from_millis(200)))).unwrap();
		assert!(matches!(
			rendition.set(delayed(Some(Duration::from_millis(100)))),
			Err(crate::Error::DelayDecreased)
		));
		for smaller in [Some(Duration::from_millis(100)), None] {
			assert!(matches!(
				rendition.replace(delayed(smaller)),
				Err(crate::Error::DelayDecreased)
			));
		}
		rendition.set(delayed(None)).unwrap();
		assert_eq!(
			catalog.snapshot().video.renditions["v"].delay,
			Some(Duration::from_millis(200))
		);
	}

	#[test]
	fn published_text_jitter_never_decreases() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = super::super::Producer::new(&mut broadcast, super::super::Config::default()).unwrap();
		let reserved = catalog.reserve();
		let mut rendition = reserved.init::<hang::catalog::TextConfig>("t").unwrap();
		drop(reserved);

		let text = |jitter| {
			let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
			config.jitter = jitter;
			config
		};
		rendition.set(text(Some(Duration::from_millis(100)))).unwrap();
		assert!(matches!(
			rendition.set(text(Some(Duration::from_millis(50)))),
			Err(crate::Error::JitterDecreased)
		));
		rendition.set(text(None)).unwrap();
		assert_eq!(
			catalog.snapshot().text.renditions["t"].jitter,
			Some(Duration::from_millis(100))
		);
	}

	fn ts(micros: u64) -> moq_net::Timestamp {
		moq_net::Timestamp::from_micros(micros).unwrap()
	}

	#[test]
	fn importer_returns_rejected_jitter() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = super::super::Producer::new(&mut broadcast, super::super::Config::default()).unwrap();
		let reserved = catalog.reserve();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut config: hang::catalog::AudioConfig = crate::codec::aac::Config {
			profile: 2,
			sample_rate: 48_000,
			channel_count: 2,
		}
		.try_into()
		.unwrap();
		config.jitter = Some(Duration::MAX);
		assert!(crate::codec::aac::Import::new(track, reserved, config).is_err());
		assert!(catalog.snapshot().audio.renditions.is_empty());
	}

	/// A caller hands moq-video a whole `VideoConfig`, so the conversion into hints must be total.
	/// Hand-copying it field by field is what dropped the label on that path.
	#[test]
	fn a_config_converts_into_hints_without_losing_the_label() {
		let (_broadcast, catalog, mut rendition) = video_track();

		let mut source = config(Some(456), None);
		source.label = Some("Main camera".to_string());
		source.coded_width = Some(1920);
		source.coded_height = Some(1080);
		let hint = VideoHint::from(source);

		// The importer applies the hint to each config it publishes, so check the label survives
		// both the up-front publish and a later one the stream resolved.
		let mut first = config(None, None);
		hint.apply(&mut first);
		rendition.set(first).unwrap();
		assert_eq!(
			catalog.snapshot().video.renditions.get("v").unwrap().label.as_deref(),
			Some("Main camera"),
			"the label must survive the config the importer publishes up front"
		);

		let mut resolved = config(None, None);
		resolved.coded_width = Some(1280);
		resolved.coded_height = Some(720);
		hint.apply(&mut resolved);
		rendition.set(resolved).unwrap();

		let snapshot = catalog.snapshot();
		let published = snapshot.video.renditions.get("v").unwrap();
		assert_eq!(
			published.label.as_deref(),
			Some("Main camera"),
			"the label must survive a config the stream resolved later"
		);
		assert_eq!(published.bitrate, Some(456), "the rest of the config converts too");
	}

	/// A rendition owns its name from the moment it's reserved, not from `set`. H.264 publishes
	/// frames before its first SPS resolves the config, and the name has to be unavailable through
	/// that window: an entry written into the gap used to be overwritten by `set` and then deleted
	/// by the importer's `Drop`, taking the caller's rendition with it.
	#[test]
	fn an_unresolved_rendition_still_owns_its_name() {
		let (_broadcast, catalog, mut rendition) = video_track();
		assert!(
			catalog.snapshot().video.renditions.is_empty(),
			"nothing is published until the config resolves"
		);

		let err = catalog
			.reserve()
			.init::<hang::catalog::VideoConfig>("v")
			.expect_err("an unresolved rendition still owns its name");
		assert!(matches!(err, crate::Error::Hang(hang::Error::Duplicate(name)) if name == "v"));

		// The refusal left nothing behind, so the importer's own config is what lands.
		rendition.set(config(Some(123), None)).unwrap();
		assert_eq!(
			catalog.snapshot().video.renditions.get("v").unwrap().bitrate,
			Some(123),
			"the importer's config owns the rendition"
		);
	}

	/// A resolved rendition still owns its name, now backed by a catalog entry.
	#[test]
	fn a_resolved_rendition_still_owns_its_name() {
		let (_broadcast, catalog, mut rendition) = video_track();
		rendition.set(config(Some(789), None)).unwrap();

		assert!(
			catalog.reserve().init::<hang::catalog::VideoConfig>("v").is_err(),
			"owned by the live rendition"
		);
		assert_eq!(
			catalog.snapshot().video.renditions.get("v").unwrap().bitrate,
			Some(789),
			"the refused reservation left the rendition intact"
		);
	}

	/// Ownership lasts exactly as long as the rendition, so the name is free again once it drops
	/// and the entry it published goes with it.
	#[test]
	fn dropping_a_rendition_frees_its_name() {
		let (_broadcast, catalog, mut rendition) = video_track();
		rendition.set(config(None, None)).unwrap();
		drop(rendition);
		assert!(
			catalog.snapshot().video.renditions.is_empty(),
			"the entry is retired with its owner"
		);

		let mut replacement = catalog
			.reserve()
			.init::<hang::catalog::VideoConfig>("v")
			.expect("the name is free once the rendition drops");
		replacement.set(config(Some(456), None)).unwrap();
		assert_eq!(catalog.snapshot().video.renditions.get("v").unwrap().bitrate, Some(456));
	}

	/// Sections are independent maps, so a video rendition says nothing about the same name in
	/// audio.
	#[test]
	fn a_name_is_owned_per_section() {
		let (_broadcast, catalog, _video) = video_track();
		catalog
			.reserve()
			.init::<hang::catalog::AudioConfig>("v")
			.expect("an audio rendition is a different section from a video one");
	}

	/// An entry already in the catalog is taken too, even with no rendition behind it: a caller
	/// that hand-wrote one through the guard still gets to keep it.
	#[test]
	fn an_existing_entry_owns_its_name() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = super::super::Producer::new(&mut broadcast, super::super::Config::default()).unwrap();
		catalog.edit().unwrap().video.insert("v", config(None, None)).unwrap();

		assert!(
			catalog.reserve().init::<hang::catalog::VideoConfig>("v").is_err(),
			"the catalog already carries it"
		);
	}

	mod custom {
		use std::collections::BTreeMap;

		use serde::{Deserialize, Serialize};

		use super::*;

		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct TelemetryExt {
			#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
			telemetry: BTreeMap<String, Telemetry>,
			#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
			exploding: BTreeMap<String, Exploding>,
			#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
			stubborn: BTreeMap<String, Stubborn>,
			#[serde(default, skip_serializing_if = "BTreeMap::is_empty", serialize_with = "at_most_one")]
			solo: BTreeMap<String, Solo>,
		}

		/// Serialize a section that refuses to hold more than one entry, so whether it serializes
		/// depends on every entry, not just the one being written.
		fn at_most_one<S: serde::Serializer>(solo: &BTreeMap<String, Solo>, serializer: S) -> Result<S::Ok, S::Error> {
			if solo.len() > 1 {
				return Err(serde::ser::Error::custom("only one solo entry"));
			}
			solo.serialize(serializer)
		}

		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct Telemetry {
			schema: String,
			#[serde(default, skip_serializing_if = "Option::is_none")]
			bitrate: Option<u64>,
		}

		impl super::Published for Telemetry {}
		impl RenditionConfig<TelemetryExt> for Telemetry {
			// A legacy override still compiles and changes nothing: writes keep the declared
			// estimates ([`writes_keep_a_custom_tracks_declared_estimates`]).
			fn detects() -> bool {
				true
			}
			fn insert(self, catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.telemetry.insert(name.to_string(), self);
			}
			fn get_mut<'a>(catalog: &'a mut Catalog<TelemetryExt>, name: &str) -> Option<&'a mut Self> {
				catalog.ext.telemetry.get_mut(name)
			}
			fn remove(catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.telemetry.remove(name);
			}

			fn estimate(&self) -> Estimate {
				Estimate::default().with_bitrate(self.bitrate)
			}
			fn set_estimate(&mut self, estimate: Estimate) {
				self.bitrate = estimate.bitrate;
			}
		}

		fn telemetry(bitrate: Option<u64>) -> Telemetry {
			Telemetry {
				schema: "gps/v1".to_string(),
				bitrate,
			}
		}

		fn produce() -> (moq_net::broadcast::Producer, crate::catalog::Producer<TelemetryExt>) {
			let _clock = crate::clock::mock();
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let config = crate::catalog::Config::default().with_catalog(Catalog::<TelemetryExt>::default());
			let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
			(broadcast, catalog)
		}

		/// A config whose `insert` panics, to poison the catalog lock the way any third-party
		/// [`RenditionConfig`] can: `set` runs it while holding that lock.
		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct Exploding {
			/// Write the entry before panicking, leaving a partially applied config behind.
			wrote: bool,
		}

		impl super::Published for Exploding {}
		impl RenditionConfig<TelemetryExt> for Exploding {
			fn insert(self, catalog: &mut Catalog<TelemetryExt>, name: &str) {
				if self.wrote {
					catalog.ext.exploding.insert(name.to_string(), self);
				}
				panic!("insert exploded");
			}
			fn get_mut<'a>(catalog: &'a mut Catalog<TelemetryExt>, name: &str) -> Option<&'a mut Self> {
				catalog.ext.exploding.get_mut(name)
			}
			fn remove(catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.exploding.remove(name);
			}
		}

		/// A panicking `insert` poisons the catalog lock while `set` holds it. The producer has to
		/// survive that: an unwinding `Rendition::drop` takes the same lock to release its name, and
		/// a panic there would be a panic during a panic, which aborts the process rather than
		/// failing a test.
		#[test]
		fn a_poisoned_lock_does_not_take_the_producer_down() {
			let (_broadcast, catalog) = produce();
			let reserved = catalog.reserve();

			let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				let mut boom = reserved.init::<Exploding>("gps").unwrap();
				boom.set(Exploding { wrote: false }).unwrap();
			}))
			.expect_err("the config's insert panics");
			assert!(
				err.downcast_ref::<&str>().is_some_and(|msg| *msg == "insert exploded"),
				"the panic is the one the config raised, not a lock failure"
			);

			// The rendition unwound, so it released its name and the catalog is still usable.
			assert!(catalog.snapshot().ext.telemetry.is_empty());
			reserved
				.init::<Exploding>("gps")
				.expect("the unwound rendition released its name");
		}

		/// A config whose cleanup hook panics after mutating, the other half of untrusted caller code:
		/// `Drop` runs `remove` while holding the catalog lock.
		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct Stubborn;

		impl super::Published for Stubborn {}
		impl RenditionConfig<TelemetryExt> for Stubborn {
			fn insert(self, catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.stubborn.insert(name.to_string(), self);
			}
			fn get_mut<'a>(catalog: &'a mut Catalog<TelemetryExt>, name: &str) -> Option<&'a mut Self> {
				catalog.ext.stubborn.get_mut(name)
			}
			fn remove(catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.stubborn.remove(name);
				panic!("remove exploded");
			}
		}

		/// A panicking `remove` must not cost the rendition its name. The name is released before any
		/// caller code runs, so the slot is reservable again even though the hook blew up on the way
		/// out.
		#[test]
		fn a_panicking_remove_still_frees_the_name() {
			let (_broadcast, catalog) = produce();
			let reserved = catalog.reserve();

			let mut rendition = reserved.init::<Stubborn>("gps").unwrap();
			rendition.set(Stubborn).unwrap();

			std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(rendition)))
				.expect_err("the config's remove panics");

			reserved
				.init::<Stubborn>("gps")
				.expect("a name held by a blown-up cleanup hook would be lost forever");
		}

		/// An insert that writes and then panics must leave no entry behind or strand its name.
		#[test]
		fn an_unwinding_rendition_retires_a_partially_written_entry() {
			let (_broadcast, catalog) = produce();
			let reserved = catalog.reserve();

			std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				let mut boom = reserved.init::<Exploding>("gps").unwrap();
				boom.set(Exploding { wrote: true }).unwrap();
			}))
			.expect_err("the config's insert panics after writing");

			assert!(
				catalog.snapshot().ext.exploding.is_empty(),
				"the entry the panicking insert wrote is retired with its owner"
			);
			reserved
				.init::<Exploding>("gps")
				.expect("a stranded entry would refuse this forever");
		}

		/// A config whose section serializes only while it holds a single entry.
		#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
		struct Solo;

		impl super::Published for Solo {}
		impl RenditionConfig<TelemetryExt> for Solo {
			fn insert(self, catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.solo.insert(name.to_string(), self);
			}
			fn get_mut<'a>(catalog: &'a mut Catalog<TelemetryExt>, name: &str) -> Option<&'a mut Self> {
				catalog.ext.solo.get_mut(name)
			}
			fn remove(catalog: &mut Catalog<TelemetryExt>, name: &str) {
				catalog.ext.solo.remove(name);
			}
		}

		/// An entry that serializes alone but not beside the extension's other entries is refused
		/// before the catalog retains it.
		#[test]
		fn an_entry_that_breaks_the_extension_is_refused() {
			let (_broadcast, catalog) = produce();
			let reserved = catalog.reserve();
			let mut first = reserved.init::<Solo>("a").unwrap();
			let mut second = reserved.init::<Solo>("b").unwrap();

			first.set(Solo).unwrap();
			assert!(
				matches!(second.set(Solo), Err(crate::Error::Json(_))),
				"the second entry makes the extension unserializable"
			);

			let snapshot = catalog.snapshot();
			assert_eq!(snapshot.ext.solo.keys().collect::<Vec<_>>(), ["a"]);
			serde_json::to_string(&snapshot).expect("the refused edit left the catalog serializable");
		}

		/// A custom kind gets the same detection and drop-removal as video/audio.
		#[test]
		fn advertises_and_removes() {
			let (_broadcast, catalog) = produce();
			let reserved = catalog.reserve();
			let mut rendition = reserved.init::<Telemetry>("gps").unwrap();
			drop(reserved);

			rendition.set(telemetry(None)).unwrap();
			assert!(catalog.snapshot().ext.telemetry.contains_key("gps"));

			drop(rendition);
			assert!(
				!catalog.snapshot().ext.telemetry.contains_key("gps"),
				"the rendition should be removed on drop"
			);
		}

		/// A custom track written through a [`container::Producer`](crate::container::Producer)
		/// keeps the estimates it declared, or none: writes never republish the catalog.
		#[test]
		fn writes_keep_a_custom_tracks_declared_estimates() {
			let (broadcast, catalog) = produce();
			let reserved = catalog.reserve();
			let net = broadcast.create_track("gps", timed()).unwrap();
			let mut track = reserved
				.track(
					net,
					crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
					None,
				)
				.unwrap();
			drop(reserved);
			assert!(matches!(track.modify(), Err(crate::Error::NotPublished)));
			track.set(telemetry(Some(4_200))).unwrap();
			let published = catalog.snapshot();

			// 40ms records of 5 kB: 1 Mbps, over more than the bitrate window.
			for i in 0..60u64 {
				track
					.write(crate::container::Frame {
						timestamp: ts(i * 40_000),
						decode: None,
						duration: None,
						payload: bytes::Bytes::from(vec![0u8; 5_000]),
						keyframe: true,
					})
					.unwrap();
			}

			assert_eq!(catalog.snapshot(), published, "writes changed the catalog");
			assert_eq!(published.ext.telemetry["gps"].bitrate, Some(4_200));
		}

		/// Custom and media renditions share one reservation gate, so the first snapshot carries both.
		#[test]
		fn gates_with_media_tracks() {
			let (_broadcast, catalog) = produce();
			let mut consumer = catalog.consume().unwrap();

			let reserved = catalog.reserve();
			let mut video = reserved.init::<hang::catalog::VideoConfig>("v").unwrap();
			let mut gps = reserved.init::<Telemetry>("gps").unwrap();
			drop(reserved);

			let waiter = kio::Waiter::noop();
			video.set(config(None, None)).unwrap();
			assert!(
				matches!(consumer.poll_next(&waiter), std::task::Poll::Pending),
				"the catalog stays withheld while the telemetry rendition is unresolved"
			);

			gps.set(telemetry(None)).unwrap();

			let mut latest = None;
			while let std::task::Poll::Ready(Ok(Some(catalog))) = consumer.poll_next(&waiter) {
				latest = Some(catalog.value);
			}
			let published = latest.expect("catalog published");
			assert!(published.video.renditions.contains_key("v"));
			assert!(published.ext.telemetry.contains_key("gps"));
		}
	}
}
