//! What a rendition serves and how it is advertised: its normalized catalog config, segment tag,
//! part target, and constructors.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use hang::catalog::{AudioConfig, Clock, Reference, TextConfig, VideoConfig};
use moq_mux::container::fmp4::Muxer;

use super::super::playlist::Part;
use super::super::{grid, master, renditions, segments};
use super::init::Building;
use super::media::Media;
use super::{Kind, MAX_SEGMENT_GROUPS, Rendition};

/// Fallback advertised bitrates when the catalog doesn't carry one.
const DEFAULT_VIDEO_BITRATE: u64 = 2_000_000;
pub(super) const DEFAULT_AUDIO_BITRATE: u64 = 128_000;

/// The fallback advertised bitrate for a rendition of this kind.
fn default_bandwidth(kind: Kind) -> u64 {
	match kind {
		Kind::Video => DEFAULT_VIDEO_BITRATE,
		Kind::Audio => DEFAULT_AUDIO_BITRATE,
		Kind::Text => 1,
	}
}

/// The fewest groups one segment request may fetch: see [`Rendition::max_groups`].
pub(super) const MIN_SEGMENT_GROUPS: u64 = 1024;

/// The rendition's normalized catalog config: what its [tag](segments::tag) hashes and every
/// [`Muxer`] it builds reads, so a segment URL names the same bytes on every edge, whenever the
/// edge built the rendition. Fields a publisher edits in place never reach the bytes.
#[derive(Clone)]
pub(super) enum Config {
	Video(VideoConfig),
	Audio(AudioConfig),
	Text(TextConfig),
}

impl Config {
	pub(super) fn container(&self) -> &hang::catalog::Container {
		match self {
			Self::Video(config) => &config.container,
			Self::Audio(config) => &config.container,
			Self::Text(config) => &config.container,
		}
	}

	/// Whether one frame holds a fragment of several samples, each at a time of its own.
	pub(super) fn fragments(&self) -> bool {
		matches!(self.container(), hang::catalog::Container::Cmaf { .. })
	}
}

/// Clear the video fields that don't change how the rendition decodes or is muxed, so a config
/// the publisher only re-measured or re-labelled compares equal to the one already being served.
///
/// A denylist rather than an allowlist on purpose: a field the catalog gains later counts as
/// decode-relevant until someone decides otherwise, so the failure mode is a needless rebuild
/// rather than serving an init segment that no longer describes the media.
fn normalize_video(config: &VideoConfig) -> VideoConfig {
	let mut config = config.clone();
	config.bitrate = None;
	config.jitter = None;
	config.delay = None;
	config.label = None;
	config.enabled = true;
	config.preference = 0;
	// A publisher may edit it in place. Nothing muxed reads it.
	config.framerate = None;
	// A finish declares the window of the same media.
	(config.start, config.end) = (None, None);
	config.timescale = 1_000;
	config
}

/// The audio counterpart of [`normalize_video`].
fn normalize_text(config: &TextConfig) -> TextConfig {
	let mut config = config.clone();
	config.jitter = None;
	config.delay = None;
	config.label = None;
	config.lang = None;
	config.role = Default::default();
	config.channel = None;
	// A finish declares the window of the same media.
	(config.start, config.end) = (None, None);
	config.timescale = 1_000;
	config
}

fn text_lag(config: &TextConfig) -> Duration {
	config
		.delay
		.unwrap_or_default()
		.saturating_add(config.jitter.unwrap_or_default())
}

fn normalize_audio(config: &AudioConfig) -> AudioConfig {
	let mut config = config.clone();
	config.bitrate = None;
	config.jitter = None;
	config.delay = None;
	config.label = None;
	config.lang = None;
	config.enabled = true;
	config.autoselect = true;
	config.preference = 0;
	// A finish declares the window of the same media.
	(config.start, config.end) = (None, None);
	config.timescale = 1_000;
	config
}

/// `EXT-X-TARGETDURATION` for segments `length` long: twice that, in whole seconds rounded up, and
/// at least one. That is twice the interval when a segment is one interval (maintainer,
/// 2026-11-03), and 2 s for 1 s segments of 20 ms audio groups.
///
/// A segment starts at the group containing its line, which can start up to one interval, at most
/// one length, before it, and ends where the next segment starts, at or before the next line, so a
/// segment of groups within the interval stays under twice the length, whatever shifts the GOP
/// phase: a join, a cut, a resize, or a live interval change. A gap runs from its line to the next
/// segment's start, which a resuming group past its own line puts under two lengths later. Only an
/// overrun, a group longer than the interval, can exceed it; one whose rounded `EXTINF` does is
/// listed anyway (see [`Rendition::overrun`]).
pub(super) fn target_duration(length: Duration) -> u64 {
	let twice = length.saturating_mul(2);
	(twice.as_secs() + u64::from(twice.subsec_nanos() > 0)).max(1)
}

/// Refuse a container whose groups have no defined place on the segment grid.
///
/// A CTS group could land by its successor's decode time or by a decoded frame's presentation
/// time, so where it went would depend on which arrived first.
fn gridded(container: &hang::catalog::Container) -> moq_mux::Result<()> {
	match container {
		hang::catalog::Container::Cts => Err(moq_mux::Error::UnsupportedContainer("cts".to_string())),
		_ => Ok(()),
	}
}

/// The segment [tag](segments::tag) of `track` numbered on a grid of `interval` by the grid's
/// [rules](grid::RULES) and muxed under the normalized `config`, hashing its catalog JSON, which
/// every edge encodes alike.
pub(super) fn tag<T: serde::Serialize>(track: &str, interval: Duration, config: &T) -> Arc<str> {
	// It was parsed from catalog JSON, so it encodes back.
	let config = serde_json::to_vec(config).expect("a catalog config encodes as JSON");
	let track = format!("{track}@{}#{}", interval.as_nanos(), grid::RULES);
	Arc::from(segments::tag(&track, &config))
}

/// What a rendition is advertised at, from its catalog config.
#[derive(Clone, Copy)]
enum Price {
	/// The catalog's bitrate: its encoder's ceiling, which nothing measured raises.
	Declared(u64),
	/// No bitrate declared: video at what its coded size typically costs, if known, else the kind's
	/// default, and never below the peak segment rate served (see [`Rendition::bandwidth`]).
	Estimated(Option<u64>),
}

/// Catalog hints that can change without replacing the media or its window.
pub(in crate::export) struct Metadata {
	price: Price,
	enabled: bool,
	lang: Option<String>,
	label: Option<String>,
	autoselect: bool,
	caption: bool,
}

impl Metadata {
	/// Leave the rendition out of the master unless it is `current`: a finished one a live rendition
	/// replaced still serves its playlist, but a new viewer would run out of it.
	pub(in crate::export) fn current(mut self, current: bool) -> Self {
		self.enabled &= current;
		self
	}
}

impl From<&AudioConfig> for Metadata {
	fn from(config: &AudioConfig) -> Self {
		Self {
			price: config.bitrate.map_or(Price::Estimated(None), Price::Declared),
			enabled: config.enabled,
			lang: config.lang.clone().filter(|lang| !lang.trim().is_empty()),
			label: config.label.clone().filter(|label| !label.trim().is_empty()),
			autoselect: config.autoselect,
			caption: false,
		}
	}
}

impl From<&VideoConfig> for Metadata {
	fn from(config: &VideoConfig) -> Self {
		Self {
			// A sized rendition that declares no bitrate, such as a transcoder's copy of its
			// source, is advertised at what a typical encoder caps its size at, so it still ranks
			// above smaller rungs that declare theirs.
			price: match config.bitrate {
				Some(bitrate) => Price::Declared(bitrate),
				None => Price::Estimated(config.expected_bitrate()),
			},
			enabled: config.enabled,
			lang: None,
			label: config.label.clone().filter(|label| !label.trim().is_empty()),
			autoselect: true,
			caption: false,
		}
	}
}

impl From<&TextConfig> for Metadata {
	fn from(config: &TextConfig) -> Self {
		Self {
			price: Price::Estimated(None),
			enabled: true,
			lang: config.lang.clone().filter(|lang| !lang.trim().is_empty()),
			label: config.label.clone().filter(|label| !label.trim().is_empty()),
			autoselect: true,
			caption: config.role == hang::catalog::TextRole::Caption,
		}
	}
}

impl Rendition {
	/// Whether `config` describes the same media this rendition is already serving, i.e. whether
	/// it decodes and muxes identically from the same track. Fields the publisher revises
	/// without touching the media (its bitrate, jitter, framerate, a label) are
	/// ignored here. [`refresh`](Self::refresh) picks up the new bitrate and label.
	pub(crate) fn matches_video(&self, config: &VideoConfig) -> bool {
		let Config::Video(current) = &self.config else {
			return false;
		};
		normalize_video(current) == normalize_video(config)
	}

	/// Whether `config` describes the same text track and format.
	pub(crate) fn matches_text(&self, config: &TextConfig) -> bool {
		let Config::Text(current) = &self.config else {
			return false;
		};
		normalize_text(current) == normalize_text(config)
	}

	/// The audio counterpart of [`matches_video`](Self::matches_video).
	pub(crate) fn matches_audio(&self, config: &AudioConfig) -> bool {
		let Config::Audio(current) = &self.config else {
			return false;
		};
		normalize_audio(current) == normalize_audio(config)
	}

	/// Whether this rendition follows `previous` onto the same media track: the same track name in
	/// the same broadcast, whose group sequences continue across the two.
	pub(super) fn continues(&self, previous: &Rendition) -> bool {
		self.reads(&previous.config)
	}

	/// Whether `config`, given to this rendition's name, names the media track this one reads.
	pub(super) fn reads(&self, config: &Config) -> bool {
		let media = |config: &Config| match config {
			Config::Video(config) => (config.track(&self.name).to_string(), config.broadcast().cloned()),
			Config::Audio(config) => (config.track(&self.name).to_string(), config.broadcast().cloned()),
			Config::Text(config) => (config.track(&self.name).to_string(), config.broadcast().cloned()),
		};
		media(&self.config) == media(config)
	}

	/// Whether a keyframe may change the picture size without a catalog update. Only avc1 and hvc1
	/// fix it out of band; for other codecs every keyframe says which init its segment decodes under.
	pub(super) fn resizes(&self) -> bool {
		use hang::catalog::VideoCodec;
		let Config::Video(config) = &self.config else {
			return false;
		};
		let fixed = match &config.codec {
			VideoCodec::H264(h) => !h.in_band,
			VideoCodec::H265(h) => !h.in_band,
			_ => false,
		};
		!fixed
			|| config
				.description
				.as_ref()
				.is_none_or(|description| description.is_empty())
			|| self.built_init(&self.run()).is_none()
	}

	/// The media track this rendition lists and serves.
	pub fn track(&self) -> &str {
		&self.media.track
	}

	/// The catalog's `sync.interval`, which fixes the [segment length](Self::segment_length).
	pub(in crate::export) fn interval(&self) -> Duration {
		self.interval
	}

	/// How long a segment is: the smallest whole multiple of the interval that is at least a
	/// second, the grid every rendition numbers its segments on.
	#[cfg(test)]
	pub(in crate::export) fn segment_length(&self) -> Duration {
		self.segment
	}

	/// The most groups one segment request fetches: one per millisecond of the segment length,
	/// between [`MIN_SEGMENT_GROUPS`] and [`MAX_SEGMENT_GROUPS`]. This bounds a request's work by
	/// the media it serves, while neither a publisher grouping far finer than its interval nor one
	/// declaring a huge interval can turn one request into an endless fetch loop.
	pub(crate) fn max_groups(&self) -> u64 {
		u64::try_from(self.segment.as_millis())
			.unwrap_or(u64::MAX)
			.clamp(MIN_SEGMENT_GROUPS, MAX_SEGMENT_GROUPS)
	}

	/// The deterministic segment tag for this rendition, hashing a pinned sibling's non-minted
	/// identity regardless of `Config::named`. Edges bound to different named siblings never
	/// collide, and edges over transports that mint per-session identities derive the same URL.
	pub(super) fn segment_tag(&self, identity: Option<&moq_net::Identity>) -> Arc<str> {
		if !self.media.sibling {
			return self.tag.clone();
		}
		match identity.filter(|identity| !identity.is_minted()) {
			Some(identity) => Arc::from(segments::tag(
				&format!("{}@{}", self.tag, super::super::token(identity)),
				b"",
			)),
			None => self.tag.clone(),
		}
	}

	/// The deterministic LL-HLS part step shared by audio, video, and other renditions.
	pub(super) fn part_step(&self) -> Duration {
		grid::part_step(self.segment)
	}

	/// The `EXT-X-PART-INF:PART-TARGET` its playlist states: a part spans one step, and its segment's
	/// last up to a sixteenth more. It derives from the join interval, so a playlist URI keeps it.
	pub(crate) fn part_target(&self) -> Duration {
		self.part_step() * 17 / 16
	}

	/// The parts `times` list in a segment starting at `start` (see [`grid::Times::parts`]).
	pub(super) fn parts_of(
		&self,
		times: &grid::Times,
		start: moq_net::Timestamp,
		duration: Option<Duration>,
	) -> Vec<Part> {
		let mut parts = times.parts(start, self.part_step(), duration);
		// Every audio frame starts playback.
		if self.kind == Kind::Audio {
			parts.iter_mut().for_each(|part| part.independent = true);
		}
		parts
	}

	/// The master playlist's `BANDWIDTH` in bits per second. Use the catalog's bitrate when
	/// declared, otherwise estimate it for video from what its coded size typically
	/// costs ([`VideoConfig::expected_bitrate`]), else a per-kind default. An undeclared one never
	/// advertises less than the peak segment rate this edge served, as HLS defines `BANDWIDTH`, so a
	/// source sending more than its size's typical cost isn't offered to a player that can't carry it.
	pub fn bandwidth(&self) -> u64 {
		let price = self.metadata().price;
		match price {
			Price::Declared(bitrate) => bitrate,
			Price::Estimated(estimate) => {
				let served = self.served.load(Ordering::Relaxed);
				estimate.unwrap_or(default_bandwidth(self.kind)).max(served)
			}
		}
	}

	/// Count a whole segment this edge served: `bytes` of media presenting for `duration`. It is
	/// measured over at least the segment length, so a segment a break cut short can't spike the
	/// peak, which only ever rises.
	pub(super) fn serve(&self, bytes: usize, duration: Duration) {
		let nanos = duration.max(self.segment).as_nanos().max(1);
		let rate = u64::try_from(bytes as u128 * 8 * 1_000_000_000 / nanos).unwrap_or(u64::MAX);
		self.served.fetch_max(rate, Ordering::Relaxed);
	}

	/// Update mutable catalog metadata without resetting the rendition.
	///
	/// A publisher may edit a rendition's bitrate, framerate, or label in place: rebuilding the
	/// rendition for it would reset the playlist window, the cached init segment, and
	/// `EXT-X-MEDIA-SEQUENCE`. A disable keeps all three too, so a rendition that re-enables resumes
	/// where it was.
	pub(in crate::export) fn refresh(&self, metadata: Metadata) {
		*self.metadata.write().expect("metadata lock poisoned") = metadata;
	}

	pub(super) fn text_config(&self) -> Option<&TextConfig> {
		match &self.config {
			Config::Text(config) => Some(config),
			_ => None,
		}
	}

	/// The bound source track key used to share one decoded text index across aliases.
	pub(crate) fn text_index_key(&self) -> renditions::TextKey {
		let config = self.text_config().expect("a text rendition");
		(
			self.media.source_path().as_str().to_string(),
			config
				.broadcast
				.as_ref()
				.map_or_else(String::new, |broadcast| broadcast.as_str().to_string()),
			self.track().to_string(),
		)
	}

	pub(super) fn text_lag(&self) -> Duration {
		*self.text_lag.read().expect("text lag lock poisoned")
	}

	pub(crate) fn refresh_text(&self, config: &TextConfig) {
		*self.text_lag.write().expect("text lag lock poisoned") = text_lag(config);
	}

	pub(super) fn set_text_frame_limits(&self, tag: Arc<str>, segment: u64, limits: Vec<usize>) {
		if let Ok(mut frames) = self.text_frames.lock() {
			frames.insert((tag, segment), limits);
			frames.retain(|(tag, at), _| self.live.serves(tag, segments::At::Sequence(*at)));
		}
	}

	/// Drop a text window after its index jumps to a distant horizon. The next poll rebuilds the
	/// shared track index from the bounded live subscription and starts the new window cleanly.
	pub(super) fn reset_text_horizon(&self) {
		self.live.clear_window();
		if let Ok(mut frames) = self.text_frames.lock() {
			frames.clear();
		}
	}

	pub(super) fn text_frame_limits(&self, tag: &str, segment: u64) -> Option<Vec<usize>> {
		self.text_frames
			.lock()
			.ok()
			.and_then(|frames| frames.get(&(Arc::from(tag), segment)).cloned())
	}

	pub(super) fn metadata(&self) -> std::sync::RwLockReadGuard<'_, Metadata> {
		self.metadata.read().expect("metadata lock poisoned")
	}

	/// The audio rendition's BCP-47 language, when known.
	pub fn lang(&self) -> Option<String> {
		self.metadata().lang.clone()
	}

	/// The latest display label, when supplied by the catalog.
	pub fn label(&self) -> Option<String> {
		self.metadata().label.clone()
	}

	/// Whether the catalog names it for display, instead of its rendition name.
	pub(in crate::export) fn is_labelled(&self) -> bool {
		self.metadata().label.is_some()
	}

	/// Whether automatic selection may choose this rendition. Explicit selection may still use it.
	pub fn autoselect(&self) -> bool {
		self.metadata().autoselect
	}

	/// Whether a text rendition transcribes all sound, including non-speech audio.
	pub fn caption(&self) -> bool {
		self.metadata().caption
	}

	/// Take the language and label from the same catalog update.
	pub(in crate::export) fn audio_variant(&self, uri: String, include: Option<&str>) -> master::AudioVariant {
		let bandwidth = self.bandwidth();
		let metadata = self.metadata();
		let name = metadata.label.clone().unwrap_or_else(|| match include {
			Some(id) => format!("{id}/{}", self.name),
			None => self.name.clone(),
		});
		master::AudioVariant::new(name, uri, bandwidth, &self.codec)
			.with_autoselect(metadata.autoselect)
			.with_lang(metadata.lang.clone())
	}

	/// Whether the catalog enables this rendition for the master. The media playlist serves either way.
	pub(crate) fn is_enabled(&self) -> bool {
		self.metadata().enabled
	}

	/// Build a video rendition numbering its media track's groups on a grid of `interval`, timed
	/// by the catalog's `sync.clock`.
	///
	/// Fails when the config's `broadcast` reference escapes above the origin root, so it names no
	/// broadcast, or its container is unknown, malformed, or has no grid placement (CTS), so its
	/// media can't be served.
	pub(crate) fn video(
		name: String,
		config: &VideoConfig,
		source: &moq_mux::Source,
		interval: Duration,
		clock: Option<Clock>,
		fanout: Arc<renditions::Fanout>,
	) -> moq_mux::Result<Self> {
		let track = config.track(&name);
		gridded(&config.container)?;
		let container = Arc::new(moq_mux::catalog::hang::Wire::try_from(config)?);
		let media = Media::bind(source, config, track, fanout.lazy, fanout.named)?;
		let normalized = normalize_video(config);
		let codec = Muxer::video(&normalized)?.codec()?;
		Ok(Self {
			tag: tag(track, interval, &normalized),
			container,
			text_lag: RwLock::new(Duration::ZERO),
			name,
			kind: Kind::Video,
			metadata: RwLock::new(config.into()),
			width: config.coded_width,
			height: config.coded_height,
			codec,
			config: Config::Video(normalized),
			source: source.clone(),
			target_duration: target_duration(grid::segment_length(interval)),
			overruns: AtomicU64::new(0),
			served: AtomicU64::new(0),
			probes: AtomicU64::new(0),
			sizes: Default::default(),
			interval,
			segment: grid::segment_length(interval),
			clock,
			live: Arc::new(segments::Producer::new(0)),
			max_age: Mutex::default(),
			fanout,
			watcher: Mutex::default(),
			claim: kio::Producer::default(),
			lineage: Mutex::default(),
			media: Arc::new(media),
			run: RwLock::default(),
			building: Building::default(),
			cuts: Mutex::default(),
			text_frames: Mutex::default(),
		})
	}

	/// Build an audio rendition numbering its groups on a grid of `interval`, failing like
	/// [`video`](Self::video).
	pub(crate) fn audio(
		name: String,
		config: &AudioConfig,
		source: &moq_mux::Source,
		interval: Duration,
		clock: Option<Clock>,
		fanout: Arc<renditions::Fanout>,
	) -> moq_mux::Result<Self> {
		let track = config.track(&name);
		gridded(&config.container)?;
		let container = Arc::new(moq_mux::catalog::hang::Wire::try_from(config)?);
		let media = Media::bind(source, config, track, fanout.lazy, fanout.named)?;
		let normalized = normalize_audio(config);
		Ok(Self {
			tag: tag(track, interval, &normalized),
			container,
			text_lag: RwLock::new(Duration::ZERO),
			name,
			kind: Kind::Audio,
			metadata: RwLock::new(config.into()),
			width: None,
			height: None,
			codec: config.codec.to_string(),
			config: Config::Audio(normalized),
			source: source.clone(),
			target_duration: target_duration(grid::segment_length(interval)),
			overruns: AtomicU64::new(0),
			served: AtomicU64::new(0),
			probes: AtomicU64::new(0),
			sizes: Default::default(),
			interval,
			segment: grid::segment_length(interval),
			clock,
			live: Arc::new(segments::Producer::new(0)),
			max_age: Mutex::default(),
			fanout,
			watcher: Mutex::default(),
			claim: kio::Producer::default(),
			lineage: Mutex::default(),
			media: Arc::new(media),
			run: RwLock::default(),
			building: Building::default(),
			cuts: Mutex::default(),
			text_frames: Mutex::default(),
		})
	}

	/// Build a text rendition serving WebVTT cues on the grid.
	pub(crate) fn text(
		name: String,
		config: &TextConfig,
		source: &moq_mux::Source,
		interval: Duration,
		clock: Option<Clock>,
		fanout: Arc<renditions::Fanout>,
	) -> moq_mux::Result<Self> {
		let track = config.track(&name);
		moq_mux::container::text::Decoder::new(&config.format)?;
		gridded(&config.container)?;
		let container = Arc::new(moq_mux::catalog::hang::Wire::new(
			&config.container,
			moq_mux::container::Kind::Data,
		)?);
		let media = Media::bind(source, config, track, fanout.lazy, fanout.named)?;
		let normalized = normalize_text(config);
		Ok(Self {
			tag: tag(track, interval, &normalized),
			container,
			text_lag: RwLock::new(text_lag(config)),
			name,
			kind: Kind::Text,
			metadata: RwLock::new(config.into()),
			width: None,
			height: None,
			codec: "wvtt".to_string(),
			config: Config::Text(normalized),
			source: source.clone(),
			target_duration: target_duration(grid::segment_length(interval)),
			overruns: AtomicU64::new(0),
			served: AtomicU64::new(0),
			probes: AtomicU64::new(0),
			sizes: Default::default(),
			interval,
			segment: grid::segment_length(interval),
			clock,
			live: Arc::new(segments::Producer::new(0)),
			max_age: Mutex::default(),
			fanout,
			watcher: Mutex::default(),
			claim: kio::Producer::default(),
			lineage: Mutex::default(),
			media: Arc::new(media),
			run: RwLock::default(),
			building: Building::default(),
			cuts: Mutex::default(),
			text_frames: Mutex::default(),
		})
	}

	/// Advertise `target_duration` seconds as `EXT-X-TARGETDURATION`: the one this rendition's
	/// playlist URI keeps while it stays in the catalog.
	pub(crate) fn pin(mut self, target_duration: u64) -> Self {
		self.target_duration = target_duration;
		self
	}

	/// The `EXT-X-TARGETDURATION` of this rendition's media playlist, in whole seconds.
	pub fn target_duration(&self) -> u64 {
		self.target_duration
	}

	/// How many segments were listed past the target duration.
	#[cfg(test)]
	pub(crate) fn overruns(&self) -> u64 {
		self.overruns.load(Ordering::Relaxed)
	}

	/// Warn that segment `segment`, `duration` long, is listed past the target duration. Only on
	/// the 1st, 2nd, 4th, 8th... overrun, so a publisher whose every GOP overruns can't flood the
	/// log.
	pub(super) fn overrun(&self, segment: u64, duration: Duration) {
		let overruns = self.overruns.fetch_add(1, Ordering::Relaxed) + 1;
		if overruns.is_power_of_two() {
			tracing::warn!(
				rendition = %self.name,
				segment,
				?duration,
				target_duration = self.target_duration,
				overruns,
				"a group overruns the declared join interval; listing its segment past EXT-X-TARGETDURATION"
			);
		}
	}

	/// This rendition's identity in its broadcast.
	pub(in crate::export) fn key(&self) -> renditions::Key {
		(self.kind, self.name.clone())
	}

	/// This identity's own window.
	#[cfg(test)]
	pub(crate) fn live(&self) -> &segments::Producer {
		&self.live
	}

	/// The hash of its init, once built.
	#[cfg(test)]
	pub(crate) fn built_hash(&self) -> String {
		self.built_init(&self.run()).expect("built").hash.clone()
	}

	/// The [tag](segments::tag) every segment URL carries.
	#[cfg(test)]
	pub(crate) fn tag(&self) -> &str {
		&self.tag
	}

	/// The resolved segment tag, incorporating any pinned non-minted sibling identity.
	#[cfg(test)]
	pub(crate) fn resolved_tag(&self) -> Arc<str> {
		self.segment_tag(self.media.source().and_then(|source| source.identity).as_ref())
	}
}
