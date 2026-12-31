use std::collections::HashMap;
use std::marker::PhantomData;
use std::str::FromStr;
use std::task::{Poll, ready};

use base64::Engine;
use hang::catalog::{AudioCodec, AudioConfig, Container, TextConfig, TextFormat, TextRole, VideoCodec, VideoConfig};

use crate::Result;
use crate::catalog::hang::{Catalog, CatalogExt};
use crate::catalog::msf::Error;
use crate::catalog::producer::MAX_RENDITIONS;

/// A consumer for the MSF catalog track.
///
/// Mirrors [`crate::catalog::hang::Consumer`] but for the MSF (MOQT Streaming Format) catalog
/// track. Each update is parsed as [`moq_msf::Catalog`] and converted to a
/// [`Catalog<E>`](crate::catalog::hang::Catalog) so the rest of the pipeline only deals with
/// hang types: MSF tracks become renditions, and the catalog's root sections become the
/// extension `E`.
pub struct Consumer<E: CatalogExt = ()> {
	track: moq_net::track::Ordered,
	group: Option<moq_net::group::Consumer>,
	/// Whether the reader holds each update until its timestamp, so it reads every one in order.
	holds: bool,
	/// Whether malformed or aborted snapshots are skipped with a warning rather than failing the reader.
	skip_invalid: bool,
	/// The newest group handed out or given up on.
	passed: Option<u64>,
	/// The newest group the track reported, cached since each report comes once.
	largest: Option<u64>,
	/// The track reports no newer group: it ended.
	ended: bool,
	_ext: PhantomData<E>,
	mpeg2ts: Vec<moq_msf::Track>,
}

impl<E: CatalogExt> Consumer<E> {
	/// Create a new MSF catalog consumer from a MoQ track consumer.
	///
	/// The track is expected to carry MSF catalog payloads (track name [`moq_msf::DEFAULT_NAME`]).
	pub fn new(track: moq_net::track::Subscriber) -> Self {
		Self::read(track, false, false)
	}

	/// Read every update `track` holds, oldest first, then each new one. Subscribe it with
	/// [`history_subscription`]. A scale-less catalog track has no media timeline, so its updates
	/// apply on arrival and only the newest is read.
	pub(crate) fn history(mut track: moq_net::track::Subscriber) -> Self {
		if track.info().timescale.is_none() {
			let _ = track.update(latest_subscription());
			return Self::read(track, false, true);
		}
		Self::read(track, true, true)
	}

	fn read(track: moq_net::track::Subscriber, holds: bool, skip_invalid: bool) -> Self {
		Self {
			track: track.ordered(),
			group: None,
			holds,
			skip_invalid,
			passed: None,
			largest: None,
			ended: false,
			_ext: PhantomData,
			mpeg2ts: Vec::new(),
		}
	}

	pub(crate) fn mpeg2ts(&self) -> &[moq_msf::Track] {
		&self.mpeg2ts
	}

	/// The next group, noting it and every gap below it as passed.
	fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>>> {
		loop {
			match ready!(self.track.poll_next_item(waiter)?) {
				Some(moq_net::track::Item::Group(group)) => {
					self.passed = self.passed.max(Some(group.start));
					return Poll::Ready(Ok(Some(group)));
				}
				Some(moq_net::track::Item::Gap { range, .. }) => {
					self.passed = self.passed.max(range.end.checked_sub(1));
				}
				// An item this version does not know is not a group to read.
				Some(_) => {}
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// Get the next catalog update, converted to a [`Catalog<E>`](crate::catalog::hang::Catalog),
	/// and the timestamp of the frame carrying it, or `None` once the track ends with no further
	/// updates.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Catalog<E>>>>> {
		if self.skip_invalid {
			return self.poll_next_history(waiter);
		}
		// Drain pending groups, keeping only the newest. Remember whether the track is done
		// so we can distinguish "more groups may arrive" from "no more groups, ever".
		let mut track_error = None;
		let track_finished = loop {
			match self.poll_next_group(waiter) {
				Poll::Ready(Ok(Some(group))) => self.group = Some(group),
				Poll::Ready(Ok(None)) => break true,
				Poll::Ready(Err(err)) => {
					if self.group.is_none() {
						return Poll::Ready(Err(err));
					}
					track_error = Some(err);
					break false;
				}
				Poll::Pending => break false,
			}
		};

		if let Some(group) = &mut self.group {
			match ready!(group.poll_read_frame(waiter)?) {
				Some(frame) => {
					self.group = None;
					let msf = parse(&frame.payload)?;
					return Poll::Ready(Ok(Some(self.convert(msf, frame.timestamp)?)));
				}
				None => self.group = None,
			}
		}

		if let Some(err) = track_error {
			return Poll::Ready(Err(err));
		}
		if track_finished {
			Poll::Ready(Ok(None))
		} else {
			Poll::Pending
		}
	}

	/// The next group's update, or the newest one's when `!self.holds`. One that fails or isn't an
	/// MSF catalog is passed over with a warning, leaving the update before it in force.
	fn poll_next_history(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_json::Timed<Catalog<E>>>>> {
		loop {
			if !self.holds {
				loop {
					match self.poll_next_group(waiter) {
						Poll::Ready(Ok(Some(group))) => self.group = Some(group),
						Poll::Ready(Ok(None)) | Poll::Pending => break,
						Poll::Ready(Err(err)) => {
							if self.group.is_none() {
								return Poll::Ready(Err(err));
							}
							break;
						}
					}
				}
			}
			let Some(group) = &mut self.group else {
				let Some(group) = ready!(self.poll_next_group(waiter)?) else {
					return Poll::Ready(Ok(None));
				};
				self.group = Some(group);
				continue;
			};
			let start = group.start;
			let read = ready!(group.poll_read_frame(waiter));
			self.group = None;
			let refused = match read {
				Ok(Some(frame)) => match parse(&frame.payload) {
					Ok(msf) => return Poll::Ready(Ok(Some(self.convert(msf, frame.timestamp)?))),
					Err(err) => err,
				},
				Ok(None) => continue,
				Err(err) => err.into(),
			};
			tracing::warn!(group = start, error = %refused, "catalog refused; waiting for a newer one");
		}
	}

	fn convert(&mut self, msf: moq_msf::Catalog<E>, at: moq_net::Timestamp) -> Result<moq_json::Timed<Catalog<E>>> {
		let (catalog, mpeg2ts) = convert(msf, &self.track.broadcast().path)?;
		self.mpeg2ts = mpeg2ts;
		Ok(moq_json::Timed::new(catalog, at))
	}

	/// Wait until every update the track is known to hold was read, or the track ended.
	pub(crate) fn poll_caught_up(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		while !self.ended {
			match self.track.poll_largest(waiter) {
				Poll::Ready(Some(largest)) => self.largest = Some(largest.group),
				Poll::Ready(None) => self.ended = true,
				Poll::Pending => break,
			}
		}
		let passed = match self.largest {
			Some(largest) => {
				// Groups the publisher declared skipped are read past without a word.
				let next = self.passed.map_or(0, |passed| passed.saturating_add(1));
				next > largest || self.track.is_skipped(next..largest.saturating_add(1))
			}
			None => self.ended,
		};
		// A group handed out but not read yet wakes the read parked on it.
		match passed && self.group.is_none() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

/// A subscription reading every update of a catalog track in order, for [`Consumer::history`].
pub(crate) fn history_subscription() -> moq_net::track::Subscription {
	let range = moq_net::track::Range::ALL
		.with_order(moq_net::track::Order::Ascending)
		.with_priority(hang::catalog::PRIORITY.catalog);
	moq_net::track::Subscription::default().with_ranges([range])
}

/// Subscribes to the newest catalog snapshot, applying each on arrival.
fn latest_subscription() -> moq_net::track::Subscription {
	let range =
		moq_net::track::Range::from(moq_net::track::Start::LATEST).with_priority(hang::catalog::PRIORITY.catalog);
	moq_net::track::Subscription::default().with_ranges([range])
}

impl<E: CatalogExt> From<moq_net::track::Subscriber> for Consumer<E> {
	fn from(inner: moq_net::track::Subscriber) -> Self {
		Self::new(inner)
	}
}

/// Decode one MSF catalog served by the broadcast at `base`, beside the MPEG-TS tracks a hang
/// catalog can't carry.
pub(crate) fn decode<E: CatalogExt>(json: &[u8], base: &moq_net::Path) -> Result<(Catalog<E>, Vec<moq_msf::Track>)> {
	convert(parse(json)?, base)
}

fn parse<E: CatalogExt>(json: &[u8]) -> Result<moq_msf::Catalog<E>> {
	let json = std::str::from_utf8(json).map_err(|_| Error::InvalidUtf8)?;
	moq_msf::Catalog::from_str(json).map_err(|err| {
		tracing::warn!(error = %err, "failed to parse MSF catalog frame");
		Error::ParseFrame.into()
	})
}

/// Convert a parsed MSF catalog, splitting off its MPEG-TS tracks.
fn convert<E: CatalogExt>(
	mut msf: moq_msf::Catalog<E>,
	base: &moq_net::Path,
) -> Result<(Catalog<E>, Vec<moq_msf::Track>)> {
	let (mpeg2ts, tracks): (Vec<_>, _) = msf
		.tracks
		.into_iter()
		.partition(|track| track.packaging == moq_msf::Packaging::Mpeg2ts);
	// Neither count of renditions sees these.
	if mpeg2ts.len() > MAX_RENDITIONS {
		return Err(hang::Error::TooManyRenditions(MAX_RENDITIONS).into());
	}
	msf.tracks = tracks;
	let catalog = from_msf(&msf, base)?;
	catalog.check_renditions()?;
	Ok((catalog, mpeg2ts))
}

/// Convert an MSF catalog to a hang catalog.
///
/// Each MSF track is mapped onto a `hang::Catalog` rendition based on its [`moq_msf::Role`]:
/// video tracks become [`VideoConfig`] entries, audio tracks become [`AudioConfig`] entries.
/// Caption and subtitle tracks become text renditions; custom roles do too when their codec
/// identifies text. Text packaging hang cannot carry, such as `eventtimeline`, becomes an
/// [unknown container](Container::unknown) so a gateway lists it rather than silently losing it.
/// Tracks with no role, sign language, audio description, other custom roles, and audio/video
/// with packaging other than [`moq_msf::Packaging::Loc`], [`moq_msf::Packaging::Cmaf`],
/// [`moq_msf::Packaging::Legacy`], [`moq_msf::Packaging::Raw`], or [`moq_msf::Packaging::Cts`]
/// are skipped with a warning.
///
/// [`moq_msf::Packaging::Loc`], [`moq_msf::Packaging::Legacy`], [`moq_msf::Packaging::Raw`], and
/// [`moq_msf::Packaging::Cts`] map to their own containers: they carry the same codec payload but
/// frame it differently.
/// [`moq_msf::Packaging::Cmaf`] requires `init_data` to be present (base64-encoded ftyp+moov);
/// a missing or malformed init segment is an error.
///
/// The catalog's root members beyond the ones MSF defines are the extension `E`, the same
/// sections the hang catalog carries flat alongside `video`/`audio`. A member `E` does not
/// declare is dropped, as it is on the hang track.
///
/// The root `sync.interval` is the longest audio or video `maxGroupDuration`, once every audio and
/// video track declares a positive one (see [`join_interval`]).
///
/// Fields with no representation in `hang::Catalog` (`generated_at`, `is_complete`, `is_live`,
/// `render_group`, `alt_group`, `max_grp_sap_starting_type`, `max_obj_sap_starting_type`) are
/// dropped.
pub(crate) fn from_msf<E: CatalogExt>(msf: &moq_msf::Catalog<E>, base: &moq_net::Path) -> Result<Catalog<E>> {
	let mut catalog = Catalog::default();
	catalog.ext = msf.ext.clone();
	let mut init_cache = InitDataCache::new();
	// Each listed audio and video rendition's `maxGroupDuration`, for the join interval.
	let mut groups = HashMap::new();

	for track in &msf.tracks {
		// The track name is the rendition ID, so a later track with the name replaces the earlier
		// one, whatever namespace or role either has.
		catalog.video.renditions.remove(&track.name);
		catalog.audio.renditions.remove(&track.name);
		catalog.text.renditions.remove(&track.name);
		groups.remove(track.name.as_str());
		let broadcast = track
			.namespace
			.as_ref()
			.map(|namespace| {
				let unresolvable = || Error::UnresolvableNamespace {
					name: track.name.clone(),
					namespace: namespace.clone(),
				};
				let target = moq_net::Path::new(namespace).map_err(|_| unresolvable())?;
				if super::names_catalog(&target, base) {
					return Ok(None);
				}
				target.relative(base).map(Some).ok_or_else(unresolvable)
			})
			.transpose()?
			.flatten();
		let Some(role) = track.role.as_ref() else {
			tracing::warn!(track = %track.name, "skipping MSF track with no role");
			continue;
		};

		match role {
			moq_msf::Role::Video => match video_config_from_msf(track, &mut init_cache)? {
				Some(mut config) => {
					config.broadcast = broadcast;
					catalog.video.renditions.insert(track.name.clone(), config);
					groups.insert(track.name.as_str(), track.max_group_duration);
				}
				None => {
					tracing::warn!(
						track = %track.name,
						packaging = %track.packaging,
						"skipping MSF video track with unsupported packaging",
					);
				}
			},
			moq_msf::Role::Audio => match audio_config_from_msf(track, &mut init_cache)? {
				Some(mut config) => {
					config.broadcast = broadcast;
					catalog.audio.renditions.insert(track.name.clone(), config);
					groups.insert(track.name.as_str(), track.max_group_duration);
				}
				None => {
					tracing::warn!(
						track = %track.name,
						packaging = %track.packaging,
						"skipping MSF audio track with unsupported packaging",
					);
				}
			},
			moq_msf::Role::Caption | moq_msf::Role::Subtitle => {
				let mut config = text_config_from_msf(track, &mut init_cache)?;
				config.broadcast = broadcast;
				catalog.text.renditions.insert(track.name.clone(), config);
			}
			moq_msf::Role::Unknown(_)
				if matches!(
					track.codec.as_deref(),
					Some("vtt" | "ttml" | "utf8" | "transcript" | "cea608")
				) =>
			{
				let mut config = text_config_from_msf(track, &mut init_cache)?;
				config.broadcast = broadcast;
				catalog.text.renditions.insert(track.name.clone(), config);
			}
			other => {
				tracing::warn!(track = %track.name, role = %other, "skipping MSF track with unsupported role");
			}
		}
	}

	catalog.sync.interval = join_interval(groups.into_values());
	Ok(catalog)
}

/// The join interval promised by the audio and video renditions' `maxGroupDuration`s: the longest,
/// once every one declares a positive duration, else none.
///
/// Rounded up to whole milliseconds, as the hang catalog writes `sync.interval`, so an export reading
/// this catalog and one reading its hang copy draw the same segment grid.
///
/// Like the hang catalog's `sync.interval`, the result is expected to stay fixed for the broadcast
/// identity: an HLS or DASH export numbers its segments on it, so a publisher that raises a track's
/// maximum mints a new identity rather than republishing under the old one.
fn join_interval(groups: impl IntoIterator<Item = Option<std::time::Duration>>) -> Option<std::time::Duration> {
	let longest = groups.into_iter().try_fold(None, |longest, group| {
		let group = group.filter(|group| !group.is_zero())?;
		Some(longest.max(Some(group)))
	})??;
	// At most 2^53 - 1 ms, as `moq_msf` reads it, so this fits.
	Some(std::time::Duration::from_millis(
		longest.as_nanos().div_ceil(1_000_000) as u64
	))
}

/// Decode the [`Container`] for a track based on its packaging and `init_data`.
///
/// Returns `Ok(None)` when the packaging is unsupported (e.g. `MediaTimeline`,
/// `EventTimeline`, or an unknown variant). Text conversion keeps it as an unknown container to
/// prevent silent loss; audio/video callers retain their existing skip policy.
///
/// Returns `Err` when a CMAF track is missing or has malformed `init_data`. This is an
/// intentional hard error: a CMAF rendition is unusable without its `ftyp+moov` init
/// segment, and silently skipping it would mask a publisher bug.
fn container_from_msf(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<Option<Container>> {
	match &track.packaging {
		// Neither is ISO-BMFF boxed, but they frame differently: a LOC property block against a varint
		// timestamp prefix. Reading one as the other misparses the head of every frame.
		moq_msf::Packaging::Loc => Ok(Some(Container::Loc)),
		moq_msf::Packaging::Legacy => Ok(Some(Container::Legacy)),
		moq_msf::Packaging::Raw => Ok(Some(Container::Raw)),
		moq_msf::Packaging::Cts => Ok(Some(Container::Cts)),
		moq_msf::Packaging::Cmaf => {
			let init =
				decode_init_data(track, init_cache)?.ok_or_else(|| Error::MissingCmafInit(track.name.clone()))?;
			Ok(Some(Container::Cmaf { init }))
		}
		_ => Ok(None),
	}
}

/// Decoded init data keyed by the shared `Arc<str>` allocation's address and length.
type InitDataCache = HashMap<(usize, usize), bytes::Bytes>;

/// Base64-decode `track.init_data` into a `Bytes` buffer, propagating a
/// descriptive error on malformed input. Returns `Ok(None)` when no
/// `init_data` is present.
///
/// For CMAF tracks the decoded bytes are the full `ftyp+moov` init segment.
/// For Legacy/LOC tracks the bytes are the codec-specific decoder
/// description (e.g. an AVCC/HVCC config record or AAC AudioSpecificConfig)
/// that downstream decoders need to configure their bitstream parsers.
fn decode_init_data(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<Option<bytes::Bytes>> {
	let Some(b64) = &track.init_data else {
		return Ok(None);
	};
	// initRef gives every referencing track the same Arc. Decode that payload once
	// and clone Bytes handles for renditions that retain it.
	let pointer = (b64.as_ptr() as usize, b64.len());
	if let Some(decoded) = init_cache.get(&pointer) {
		return Ok(Some(decoded.clone()));
	}
	let decoded = base64::engine::general_purpose::STANDARD
		.decode(b64.as_bytes())
		.map(bytes::Bytes::from)
		.map_err(|_| Error::MalformedInitData(track.name.clone()))?;
	init_cache.insert(pointer, decoded.clone());
	Ok(Some(decoded))
}

/// Pull the decoder description out of a Legacy/LOC MSF track's `init_data`.
///
/// CMAF tracks carry their config inside `Container::Cmaf::init`, so this
/// returns `Ok(None)` for them to avoid duplicating the bytes.
fn legacy_description(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<Option<bytes::Bytes>> {
	match track.packaging {
		moq_msf::Packaging::Loc | moq_msf::Packaging::Legacy | moq_msf::Packaging::Raw | moq_msf::Packaging::Cts => {
			decode_init_data(track, init_cache)
		}
		_ => Ok(None),
	}
}

fn text_config_from_msf(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<TextConfig> {
	// A gateway must not silently delete text its output is expected to preserve, so packaging hang
	// cannot carry (such as `eventtimeline`) stays listed as an unknown container consumers ignore.
	let (container, format) = match container_from_msf(track, init_cache)? {
		Some(container) => {
			let codec = track
				.codec
				.as_deref()
				.ok_or_else(|| Error::MissingTextCodec(track.name.clone()))?;
			// Keep unfamiliar codecs unfamiliar: a guessed WebVTT format could make a player render
			// garbage.
			let Ok(format) = TextFormat::from_str(codec);
			(container, format)
		}
		None => {
			let packaging = track.packaging.to_string();
			// `eventtimeline` names its payload with `eventType`, not `codec`.
			let format = match track.codec.as_deref() {
				Some(codec) => {
					let Ok(format) = TextFormat::from_str(codec);
					format
				}
				None => TextFormat::Unknown(packaging.clone()),
			};
			(Container::unknown(packaging), format)
		}
	};
	let mut config = TextConfig::new(format);
	let Ok(role) = TextRole::from_str(&track.role.as_ref().unwrap().to_string());
	config.role = role;
	config.lang = track.lang.clone();
	config.label = track.label.clone();
	config.container = container;
	config.jitter = track.jitter;
	config.delay = track.delay.filter(|delay| !delay.is_zero());
	Ok(config)
}

fn video_config_from_msf(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<Option<VideoConfig>> {
	// Unsupported packaging (e.g. MediaTimeline) bubbles up as Ok(None) so the caller can
	// skip the track with a warning rather than fail the whole catalog.
	let Some(container) = container_from_msf(track, init_cache)? else {
		return Ok(None);
	};
	#[cfg(not(feature = "mp4"))]
	if matches!(container, Container::Cmaf { .. }) {
		// Its codec config sits in an init segment this build can't parse.
		return Ok(None);
	}

	let codec_str = track
		.codec
		.as_deref()
		.ok_or_else(|| Error::MissingVideoCodec(track.name.clone()))?;
	// VideoCodec::from_str returns Ok(VideoCodec::Unknown(s)) for codecs it doesn't know,
	// so this only fails for malformed structured codec strings (avc1.xxx, hvc1.xxx, etc.).
	let codec = VideoCodec::from_str(codec_str).map_err(|_| Error::InvalidVideoCodec {
		name: track.name.clone(),
		codec: codec_str.to_string(),
	})?;

	if track.width == Some(0)
		|| track.height == Some(0)
		|| track.framerate.is_some_and(|fps| !fps.is_finite() || fps < 0.0)
	{
		tracing::warn!(track = %track.name, "invalid MSF video dimensions or frame rate");
		return Err(Error::ParseFrame.into());
	}

	let mut config = VideoConfig::new(codec);
	config.description = match &container {
		#[cfg(feature = "mp4")]
		Container::Cmaf { init } => cmaf_video_description(track, init, &config.codec)?,
		_ => legacy_description(track, init_cache)?,
	};
	config.coded_width = track.width;
	config.coded_height = track.height;
	config.bitrate = track.bitrate;
	config.framerate = track.framerate.filter(|fps| *fps != 0.0);
	config.container = container;
	config.jitter = track.jitter;
	config.delay = track.delay.filter(|delay| !delay.is_zero());
	Ok(Some(config))
}

fn audio_config_from_msf(track: &moq_msf::Track, init_cache: &mut InitDataCache) -> Result<Option<AudioConfig>> {
	let Some(container) = container_from_msf(track, init_cache)? else {
		return Ok(None);
	};
	#[cfg(not(feature = "mp4"))]
	if matches!(container, Container::Cmaf { .. }) {
		// Its codec config sits in an init segment this build can't parse.
		return Ok(None);
	}

	let codec_str = track
		.codec
		.as_deref()
		.ok_or_else(|| Error::MissingAudioCodec(track.name.clone()))?;
	let codec = AudioCodec::from_str(codec_str).map_err(|_| Error::InvalidAudioCodec {
		name: track.name.clone(),
		codec: codec_str.to_string(),
	})?;

	// MSF leaves samplerate and channelConfig optional, but hang requires both. Trust the
	// explicit fields when present; otherwise parse the codec init data (AAC
	// AudioSpecificConfig, OpusHead, or the CMAF moov's audio sample entry) to derive what's
	// missing. Defaults are dangerous here: a wrong sample rate produces audible distortion
	// or no audio at all.
	let channel_count_from_field = track.channel_config.as_deref().and_then(|s| s.parse::<u32>().ok());
	let (sample_rate, channel_count) = match (track.samplerate, channel_count_from_field) {
		(Some(sr), Some(cc)) => (sr, cc),
		(sr_opt, cc_opt) => {
			let derived = derive_audio_params(track, &codec, init_cache)?;
			(
				sr_opt.unwrap_or(derived.sample_rate),
				cc_opt.unwrap_or(derived.channel_count),
			)
		}
	};

	if sample_rate == 0 || channel_count == 0 {
		tracing::warn!(track = %track.name, "invalid MSF audio sample rate or channel count");
		return Err(Error::ParseFrame.into());
	}

	let mut config = AudioConfig::new(codec, sample_rate, channel_count);
	config.lang = track.lang.clone();
	// MSF cannot advertise decoder warmup, so derive Opus's seek pre-roll.
	if matches!(config.codec, AudioCodec::Opus) {
		config.warmup = Some(crate::codec::opus::WARMUP);
	}
	config.bitrate = track.bitrate;
	config.description = legacy_description(track, init_cache)?;
	config.container = container;
	config.jitter = track.jitter;
	config.delay = track.delay.filter(|delay| !delay.is_zero());
	Ok(Some(config))
}

/// Audio parameters derived from a track's `init_data`.
struct DerivedAudio {
	sample_rate: u32,
	channel_count: u32,
}

/// Derive sample rate and channel count from an MSF audio track's `init_data`.
///
/// - **Legacy / LOC / raw / cts**: the bytes are the codec config directly. For AAC we parse the
///   `AudioSpecificConfig` and for Opus we parse the `OpusHead`.
/// - **CMAF**: the bytes are an `ftyp+moov` init segment. We walk the moov to find the
///   audio `trak` and read its codec config the same way: the `esds` AudioSpecificConfig or
///   the `dOps` channel count.
///
/// Returns an error if `init_data` is absent, malformed, or doesn't carry usable audio
/// parameters. The caller is expected to surface this as a hard failure rather than
/// substitute defaults: a wrong sample rate produces silent or distorted playback.
fn derive_audio_params(
	track: &moq_msf::Track,
	codec: &AudioCodec,
	init_cache: &mut InitDataCache,
) -> Result<DerivedAudio> {
	let init = decode_init_data(track, init_cache)?.ok_or_else(|| Error::MissingAudioParams(track.name.clone()))?;

	match track.packaging {
		moq_msf::Packaging::Loc | moq_msf::Packaging::Legacy | moq_msf::Packaging::Raw | moq_msf::Packaging::Cts => {
			derive_from_codec_config(track, codec, init)
		}
		#[cfg(feature = "mp4")]
		moq_msf::Packaging::Cmaf => derive_from_cmaf_moov(track, init),
		_ => Err(Error::UnsupportedDerivationPackaging {
			name: track.name.clone(),
			packaging: format!("{:?}", track.packaging),
		}
		.into()),
	}
}

fn derive_from_codec_config(track: &moq_msf::Track, codec: &AudioCodec, init: bytes::Bytes) -> Result<DerivedAudio> {
	use bytes::Buf;
	let mut buf = init;
	match codec {
		AudioCodec::AAC(_) => {
			// AudioSpecificConfig carries valid variable-length extensions (SBR/PS) after
			// the core fields, so `parse` consumes the whole buffer; bytes past the core
			// fields are legitimate config, not trailing junk.
			let cfg =
				crate::codec::aac::Config::parse(&mut buf).map_err(|_| Error::MalformedAac(track.name.clone()))?;
			Ok(DerivedAudio {
				sample_rate: cfg.sample_rate,
				channel_count: cfg.channel_count,
			})
		}
		AudioCodec::Opus => {
			let cfg =
				crate::codec::opus::Config::parse(&mut buf).map_err(|_| Error::MalformedOpus(track.name.clone()))?;
			if buf.has_remaining() {
				return Err(Error::OpusTrailingBytes(track.name.clone()).into());
			}
			// Opus decodes at 48 kHz; the OpusHead rate is informational.
			Ok(DerivedAudio {
				sample_rate: 48_000,
				channel_count: cfg.channel_count,
			})
		}
		AudioCodec::Flac => {
			// The init data is the FLAC header (`fLaC` marker + STREAMINFO). `parse` stops
			// after STREAMINFO; trailing metadata blocks (Vorbis comments, etc.) are valid
			// and left unread, so unlike Opus there is no trailing-bytes check.
			let cfg =
				crate::codec::flac::Config::parse(&mut buf).map_err(|_| Error::MalformedFlac(track.name.clone()))?;
			Ok(DerivedAudio {
				sample_rate: cfg.sample_rate,
				channel_count: cfg.channel_count,
			})
		}
		_ => Err(Error::UnsupportedDerivationCodec(track.name.clone()).into()),
	}
}

#[cfg(feature = "mp4")]
fn cmaf_moov(track: &moq_msf::Track, init: &[u8]) -> Result<mp4_atom::Moov> {
	crate::container::fmp4::metadata::check(init).map_err(|_| Error::MalformedInitSegment(track.name.clone()))?;
	use mp4_atom::{Any, DecodeMaybe};

	let mut cursor = std::io::Cursor::new(init);
	let mut moov: Option<mp4_atom::Moov> = None;
	while let Some(atom) =
		mp4_atom::Any::decode_maybe(&mut cursor).map_err(|_| Error::MalformedInitSegment(track.name.clone()))?
	{
		if let Any::Moov(m) = atom {
			moov = Some(m);
			break;
		}
	}
	Ok(moov.ok_or_else(|| Error::MissingInitMoov(track.name.clone()))?)
}

#[cfg(feature = "mp4")]
fn cmaf_video_description(track: &moq_msf::Track, init: &[u8], codec: &VideoCodec) -> Result<Option<bytes::Bytes>> {
	use mp4_atom::{Atom, Codec};
	let moov = cmaf_moov(track, init)?;
	for sample in moov.trak.iter().flat_map(|trak| &trak.mdia.minf.stbl.stsd.codecs) {
		let mut description = bytes::BytesMut::new();
		match (codec, sample) {
			(
				VideoCodec::H264(codec),
				Codec::Avc1(mp4_atom::Avc1 { avcc, .. }) | Codec::Avc3(mp4_atom::Avc3 { avcc, .. }),
			) if codec.in_band == matches!(sample, Codec::Avc3(_)) => {
				avcc.encode_body(&mut description).map_err(crate::Error::mp4)?
			}
			(
				VideoCodec::H265(codec),
				Codec::Hvc1(mp4_atom::Hvc1 { hvcc, .. }) | Codec::Hev1(mp4_atom::Hev1 { hvcc, .. }),
			) if codec.in_band == matches!(sample, Codec::Hev1(_)) => {
				hvcc.encode_body(&mut description).map_err(crate::Error::mp4)?
			}
			(VideoCodec::AV1(_), Codec::Av01(av01)) => {
				av01.av1c.encode_body(&mut description).map_err(crate::Error::mp4)?
			}
			(VideoCodec::VP9(_), Codec::Vp09(vp09)) => {
				vp09.vpcc.encode_body(&mut description).map_err(crate::Error::mp4)?
			}
			(VideoCodec::VP8, Codec::Vp08(_)) => return Ok(None),
			_ => continue,
		}
		return Ok(Some(description.freeze()));
	}
	Err(crate::container::fmp4::Error::MissingCodec.into())
}

#[cfg(feature = "mp4")]
fn derive_from_cmaf_moov(track: &moq_msf::Track, init: bytes::Bytes) -> Result<DerivedAudio> {
	let moov = cmaf_moov(track, &init)?;

	// Walk every trak looking for an audio sample entry. A single-track audio init is
	// the only thing we expect here, but rather than enforce that we just take the first
	// audio trak we find. The rest of the catalog identifies tracks by name, not by
	// position in the moov.
	for trak in &moov.trak {
		let stbl = &trak.mdia.minf.stbl;
		for sample in &stbl.stsd.codecs {
			match sample {
				// The sample entry's 16-bit fields can't hold 96 kHz and describe an SBR or PS
				// stream's core, so the codec's own config gives the rate and channels.
				mp4_atom::Codec::Mp4a(mp4a) => {
					let malformed = || Error::MalformedAac(track.name.clone());
					let asc = mp4a
						.esds
						.es_desc
						.dec_config
						.dec_specific
						.as_ref()
						.ok_or_else(malformed)?;
					let cfg = crate::codec::aac::Config::parse(&mut asc.raw.as_slice()).map_err(|_| malformed())?;
					return Ok(DerivedAudio {
						sample_rate: cfg.sample_rate,
						channel_count: cfg.channel_count,
					});
				}
				// Opus decodes at 48 kHz; the dOps input rate is informational.
				mp4_atom::Codec::Opus(opus) => {
					let channel_count = u32::from(opus.dops.output_channel_count);
					if channel_count == 0 {
						return Err(Error::MalformedOpus(track.name.clone()).into());
					}
					return Ok(DerivedAudio {
						sample_rate: 48_000,
						channel_count,
					});
				}
				_ => {}
			}
		}
	}
	Err(Error::MissingAudioSampleEntry(track.name.clone()).into())
}

#[cfg(test)]
mod test {
	mod parity;
	mod rendition;

	#[test]
	fn received_metadata_is_bounded() {
		let track = moq_msf::Track::new("video", moq_msf::Packaging::Cmaf);
		let mut bounded = true;
		for (name, data) in crate::container::fmp4::metadata::tests::attacks(b"moov") {
			bounded &=
				crate::container::fmp4::metadata::tests::measure(name, || super::cmaf_moov(&track, &data).is_err());
		}
		assert!(bounded);
	}

	/// MPEG-TS tracks list no rendition, so they have a limit of their own.
	#[test]
	fn mpeg_ts_tracks_are_limited() {
		let decode = |count: usize| {
			let track = |at| moq_msf::Track::new(format!("{at}"), moq_msf::Packaging::Mpeg2ts);
			let msf = moq_msf::Catalog::<()>::new((0..count).map(track).collect());
			super::decode::<()>(msf.to_json().unwrap().as_bytes(), &moq_net::Path::empty())
		};
		assert_eq!(decode(256).unwrap().1.len(), 256);
		let Err(crate::Error::Hang(refused)) = decode(257) else {
			panic!("one too many")
		};
		assert!(matches!(refused, hang::Error::TooManyRenditions(256)), "{refused}");
	}

	/// A later track with a name replaces the earlier one, even under another role, so the
	/// name never lands as both a video and an audio rendition.
	#[test]
	fn a_repeated_track_name_keeps_the_last() {
		let track = |role, codec: &str| {
			let mut track = moq_msf::Track::new("main", moq_msf::Packaging::Loc);
			track.role = Some(role);
			track.codec = Some(codec.into());
			track.samplerate = Some(48_000);
			track.channel_config = Some("2".into());
			track
		};
		let msf = moq_msf::Catalog::<()>::new(vec![
			track(moq_msf::Role::Video, "vp8"),
			track(moq_msf::Role::Video, "vp09.00.10.08"),
			track(moq_msf::Role::Audio, "opus"),
		]);
		let catalog = from_msf(&msf, &moq_net::Path::empty()).unwrap();
		catalog.check_renditions().unwrap();
		assert!(catalog.video.renditions.is_empty());
		assert_eq!(catalog.audio.renditions["main"].codec.to_string(), "opus");

		let msf = moq_msf::Catalog::<()>::new(vec![
			track(moq_msf::Role::Video, "vp8"),
			track(moq_msf::Role::Video, "vp09.00.10.08"),
		]);
		let catalog = from_msf(&msf, &moq_net::Path::empty()).unwrap();
		assert_eq!(catalog.video.renditions["main"].codec.to_string(), "vp09.00.10.08");
	}

	#[test]
	fn namespace_must_be_expressible_as_a_relative_broadcast() {
		for (path, namespace, expected) in [
			("room/catalog", "room/catalog", None),
			("room/catalog", "x/room/catalog", None),
			("room/catalog", "catalog", Some("../catalog")),
			("room/catalog", "", Some("..")),
			("composition/composition", "composition", Some(".")),
			("anon/anon", "anon", Some(".")),
		] {
			let base = moq_net::Path::from_static(path);
			let mut track = moq_msf::Track::new("video", moq_msf::Packaging::Loc);
			track.namespace = Some(namespace.into());
			track.role = Some(moq_msf::Role::Video);
			track.codec = Some("vp8".into());
			let catalog = from_msf(&moq_msf::Catalog::<()>::new(vec![track]), &base).unwrap();
			assert_eq!(
				catalog.video.renditions["video"]
					.broadcast
					.as_ref()
					.map(|rel| rel.as_str()),
				expected
			);
		}
		let base = moq_net::Path::from_static("room/catalog");
		for namespace in ["room/..", "room//left", "/room/left", "room/left/"] {
			let mut track = moq_msf::Track::new("video", moq_msf::Packaging::Loc);
			track.namespace = Some(namespace.into());
			assert!(matches!(
				from_msf(&moq_msf::Catalog::<()>::new(vec![track]), &base),
				Err(crate::Error::Msf(Error::UnresolvableNamespace { .. }))
			));
		}
	}

	/// Example 1 from draft-ietf-moq-msf-00 repeats the publisher's full namespace on every
	/// track. A subscriber with an extra mount prefix resolves that namespace from its own
	/// connection root. The example's truncated AV1 codec string
	/// omits fields the AV1 codecs parameter requires all or none of, so it is shortened here.
	#[test]
	fn draft_namespace_is_absolute_under_a_subscriber_mount() {
		let msf = moq_msf::Catalog::<()>::from_str(
			r#"{
			"version": 1,
			"generatedAt": 1746104606044,
			"tracks": [
				{"name": "1080p-video", "namespace": "conference.example.com/conference123/alice", "packaging": "loc",
				 "isLive": true, "targetLatency": 2000, "role": "video", "renderGroup": 1,
				 "codec": "av01.0.08M.10", "width": 1920, "height": 1080, "framerate": 30, "bitrate": 1500000},
				{"name": "audio", "namespace": "conference.example.com/conference123/alice", "packaging": "loc",
				 "isLive": true, "targetLatency": 2000, "role": "audio",
				 "codec": "opus", "samplerate": 48000, "channelConfig": "2", "bitrate": 32000}
			]
		}"#,
		)
		.unwrap();
		for base in [
			"conference.example.com/conference123/alice",
			"conference123/alice",
			"alice",
		] {
			let catalog = from_msf(&msf, &moq_net::Path::new(base).unwrap()).unwrap();
			assert!(catalog.video.renditions["1080p-video"].broadcast.is_none(), "{base}");
			assert!(catalog.audio.renditions["audio"].broadcast.is_none(), "{base}");
		}
		let base = moq_net::Path::from_static("anon/conference.example.com/conference123/alice");
		let catalog = from_msf(&msf, &base).unwrap();
		for reference in [
			&catalog.video.renditions["1080p-video"].broadcast,
			&catalog.audio.renditions["audio"].broadcast,
		] {
			let target = base.try_resolve(reference.as_ref().unwrap()).unwrap();
			assert_eq!(target.as_str(), "conference.example.com/conference123/alice");
		}
	}

	use super::*;

	fn video_track(name: &str, packaging: moq_msf::Packaging, init_data: Option<&str>) -> moq_msf::Track {
		let mut track = moq_msf::Track::new(name, packaging);
		track.is_live = true;
		track.role = Some(moq_msf::Role::Video);
		track.codec = Some("avc1.640028".to_string());
		track.width = Some(1920);
		track.height = Some(1080);
		track.framerate = Some(30.0);
		track.bitrate = Some(5_000_000);
		track.init_data = init_data.map(Into::into);
		track.render_group = Some(1);
		track
	}

	#[test]
	fn shared_init_ref_decodes_once_for_renditions() {
		let data = base64::engine::general_purpose::STANDARD.encode(vec![0xAB; 64 * 1024]);
		let tracks = (0..16)
			.map(|n| {
				serde_json::json!({
					"name": format!("video{n}"), "packaging": "legacy",
					"isLive": true, "role": "video", "codec": "avc1.640028",
					"initRef": "shared"
				})
			})
			.collect::<Vec<_>>();
		let json = serde_json::json!({
			"version": "draft-01",
			"initDataList": [{ "id": "shared", "type": "inline", "data": data }],
			"tracks": tracks
		})
		.to_string();
		let msf = moq_msf::Catalog::<()>::from_str(&json).unwrap();
		let catalog = from_msf(&msf, &moq_net::Path::empty()).unwrap();
		let first = catalog.video.renditions["video0"].description.as_ref().unwrap();
		for n in 1..16 {
			let description = catalog.video.renditions[&format!("video{n}")]
				.description
				.as_ref()
				.unwrap();
			assert_eq!(first.as_ptr(), description.as_ptr());
			assert_eq!(description.len(), 64 * 1024);
		}
	}

	fn audio_track(name: &str, packaging: moq_msf::Packaging) -> moq_msf::Track {
		let mut track = moq_msf::Track::new(name, packaging);
		track.is_live = true;
		track.role = Some(moq_msf::Role::Audio);
		track.codec = Some("opus".to_string());
		track.samplerate = Some(48_000);
		track.channel_config = Some("2".to_string());
		track.bitrate = Some(128_000);
		track.render_group = Some(1);
		track
	}

	#[test]
	fn unsupported_text_packaging_is_kept_as_an_unknown_container() {
		for packaging in [
			moq_msf::Packaging::MediaTimeline,
			moq_msf::Packaging::EventTimeline,
			moq_msf::Packaging::Unknown("future".into()),
		] {
			for role in [
				moq_msf::Role::Caption,
				moq_msf::Role::Subtitle,
				moq_msf::Role::Unknown("commentary".into()),
			] {
				let mut track = moq_msf::Track::new("text", packaging.clone());
				track.role = Some(role);
				track.codec = Some("vtt".into());
				let catalog = from_msf(&moq_msf::Catalog::<()>::new(vec![track]), &moq_net::Path::empty()).unwrap();
				let text = &catalog.text.renditions["text"];
				assert_eq!(text.container, Container::unknown(packaging.to_string()));
				assert_eq!(text.format, TextFormat::Vtt);
			}
		}
	}

	/// An `eventtimeline` caption names its payload with `eventType`, not `codec`, and still lists.
	#[test]
	fn a_codecless_eventtimeline_caption_is_listed() {
		let mut track = moq_msf::Track::new("events", moq_msf::Packaging::EventTimeline);
		track.role = Some(moq_msf::Role::Caption);
		track.lang = Some("en".into());
		let catalog = from_msf(&moq_msf::Catalog::<()>::new(vec![track]), &moq_net::Path::empty()).unwrap();
		catalog.check_renditions().unwrap();
		let text = &catalog.text.renditions["events"];
		assert_eq!(text.container, Container::unknown("eventtimeline"));
		assert_eq!(text.format, TextFormat::Unknown("eventtimeline".into()));
		assert_eq!(text.role, TextRole::Caption);
		assert_eq!(text.lang.as_deref(), Some("en"));
	}

	/// Build a catalog of video and audio tracks declaring these `maxGroupDuration`s, in milliseconds.
	fn with_max_groups(video: &[Option<u64>], audio: &[Option<u64>]) -> Catalog {
		let video = video.iter().enumerate().map(|(n, millis)| {
			let mut track = video_track(&format!("video{n}"), moq_msf::Packaging::Loc, None);
			track.max_group_duration = millis.map(std::time::Duration::from_millis);
			track
		});
		let audio = audio.iter().enumerate().map(|(n, millis)| {
			let mut track = audio_track(&format!("audio{n}"), moq_msf::Packaging::Loc);
			track.max_group_duration = millis.map(std::time::Duration::from_millis);
			track
		});
		let msf = moq_msf::Catalog::new(video.chain(audio).collect());
		from_msf(&msf, &moq_net::Path::empty()).unwrap()
	}

	#[test]
	fn sync_interval_is_the_longest_max_group_duration() {
		let ms = |millis| Some(std::time::Duration::from_millis(millis));
		assert_eq!(with_max_groups(&[Some(2000)], &[]).sync.interval, ms(2000));
		assert_eq!(
			with_max_groups(&[Some(2000), Some(1000)], &[Some(2500)]).sync.interval,
			ms(2500)
		);
		assert_eq!(with_max_groups(&[], &[Some(20)]).sync.interval, ms(20));

		// Every audio and video track must promise a positive maximum.
		assert_eq!(with_max_groups(&[Some(2000), None], &[]).sync.interval, None);
		assert_eq!(with_max_groups(&[Some(2000)], &[None]).sync.interval, None);
		assert_eq!(with_max_groups(&[Some(2000)], &[Some(0)]).sync.interval, None);
		assert_eq!(with_max_groups(&[], &[]).sync.interval, None);
	}

	/// A fractional maximum rounds up to the millisecond the hang catalog would carry, so both
	/// catalogs draw one segment grid.
	#[test]
	fn sync_interval_rounds_up_to_whole_milliseconds() {
		let mut track = video_track("video", moq_msf::Packaging::Loc, None);
		track.max_group_duration = Some(std::time::Duration::from_micros(499_500));
		let catalog = from_msf(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()).unwrap();
		assert_eq!(catalog.sync.interval, Some(std::time::Duration::from_millis(500)));
		let hang: Catalog = serde_json::from_str(&serde_json::to_string(&catalog).unwrap()).unwrap();
		assert_eq!(hang.sync.interval, catalog.sync.interval);
	}

	/// Republished as MSF, an unknown-container caption keeps its packaging and names its format as
	/// its codec, whether the source omitted one or gave one.
	#[test]
	fn an_unknown_container_caption_republishes_its_packaging() {
		let codecless = {
			let mut track = moq_msf::Track::new("events", moq_msf::Packaging::EventTimeline);
			track.role = Some(moq_msf::Role::Caption);
			track
		};
		let mut explicit = codecless.clone();
		explicit.codec = Some("eventtimeline".into());
		for source in [codecless, explicit] {
			let catalog = from_msf(&moq_msf::Catalog::new(vec![source]), &moq_net::Path::empty()).unwrap();
			let msf = crate::catalog::to_msf(&catalog, &moq_net::Path::empty(), &|_, _| true);
			let [track] = msf.tracks.as_slice() else {
				panic!("one track: {msf:?}");
			};
			assert_eq!(track.packaging.to_string(), "eventtimeline");
			assert_eq!(track.codec.as_deref(), Some("eventtimeline"));
			assert_eq!(track.role, Some(moq_msf::Role::Caption));
			// And it reads back as the same rendition.
			let again = from_msf(&msf, &moq_net::Path::empty()).unwrap();
			assert_eq!(again.text.renditions["events"], catalog.text.renditions["events"]);
		}
	}

	#[test]
	fn sync_interval_ignores_tracks_that_are_not_listed() {
		let mut video = video_track("video", moq_msf::Packaging::Loc, None);
		video.max_group_duration = Some(std::time::Duration::from_millis(2000));
		// Skipped for its packaging, so it promises nothing about the listed renditions.
		let timeline = video_track("timeline", moq_msf::Packaging::MediaTimeline, None);
		// A caption's groups are not a join point.
		let mut caption = moq_msf::Track::new("caption", moq_msf::Packaging::Loc);
		caption.role = Some(moq_msf::Role::Caption);
		caption.codec = Some("vtt".into());
		// Replaced by the later track of the same name, which declares a maximum.
		let mut replaced = audio_track("audio", moq_msf::Packaging::Loc);
		replaced.max_group_duration = None;
		let mut audio = audio_track("audio", moq_msf::Packaging::Loc);
		audio.max_group_duration = Some(std::time::Duration::from_millis(1000));

		let msf = moq_msf::Catalog::new(vec![video, timeline, caption, replaced, audio]);
		let catalog = from_msf(&msf, &moq_net::Path::empty()).unwrap();
		assert_eq!(catalog.sync.interval, Some(std::time::Duration::from_millis(2000)));
	}

	/// A track with a custom role is text when its codec names a text format, `cea608` included.
	#[test]
	fn a_custom_role_with_a_text_codec_is_text() {
		for (codec, format) in [("utf8", TextFormat::Utf8), ("cea608", TextFormat::Cea608)] {
			let mut track = moq_msf::Track::new("text", moq_msf::Packaging::Legacy);
			track.role = Some(moq_msf::Role::Unknown("commentary".into()));
			track.codec = Some(codec.into());
			let catalog = from_msf(&moq_msf::Catalog::<()>::new(vec![track]), &moq_net::Path::empty()).unwrap();
			assert_eq!(catalog.text.renditions["text"].format, format);
		}
	}

	#[test]
	fn a_text_codec_is_required_and_unknown_formats_are_preserved() {
		let mut track = moq_msf::Track::new("text", moq_msf::Packaging::Loc);
		track.role = Some(moq_msf::Role::Caption);
		assert!(
			from_msf(&moq_msf::Catalog::new(vec![track.clone()]), &moq_net::Path::empty())
				.unwrap_err()
				.to_string()
				.contains("missing codec")
		);
		track.codec = Some("future-text".into());
		let catalog = from_msf(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()).unwrap();
		assert_eq!(
			catalog.text.renditions["text"].format,
			TextFormat::Unknown("future-text".into())
		);
	}

	#[test]
	fn cmaf_video_yields_cmaf_container() {
		// The complete init segment survives the MSF base64 conversion.
		let init_b64 = video_init("avc1.42001f", &[1, 0x42, 0, 0x1f, 0xff, 0xe0, 0]);
		let expected_init = base64::engine::general_purpose::STANDARD.decode(&init_b64).unwrap();

		let msf = moq_msf::Catalog::new(vec![video_track("video0", moq_msf::Packaging::Cmaf, Some(&init_b64))]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("CMAF video should convert");
		let video = catalog.video.renditions.get("video0").expect("video0 rendition");

		match &video.container {
			Container::Cmaf { init, .. } => assert_eq!(init.as_ref(), expected_init.as_slice()),
			other => panic!("expected Cmaf container, got {other:?}"),
		}
		assert_eq!(video.coded_width, Some(1920));
		assert_eq!(video.coded_height, Some(1080));
		assert_eq!(video.framerate, Some(30.0));
		assert_eq!(video.bitrate, Some(5_000_000));
	}

	#[test]
	fn delay_round_trips_onto_hang() {
		let mut video = video_track("video0", moq_msf::Packaging::Legacy, None);
		video.jitter = Some(std::time::Duration::from_millis(40));
		video.delay = Some(std::time::Duration::from_millis(200));

		let mut audio = audio_track("audio0", moq_msf::Packaging::Loc);
		audio.delay = Some(std::time::Duration::from_millis(80));

		let catalog = from_msf::<()>(&moq_msf::Catalog::new(vec![video, audio]), &moq_net::Path::empty())
			.expect("delay should convert");
		assert_eq!(
			catalog.video.renditions["video0"].delay,
			Some(std::time::Duration::from_millis(200))
		);
		assert_eq!(
			catalog.video.renditions["video0"].jitter,
			Some(std::time::Duration::from_millis(40))
		);
		assert_eq!(
			catalog.audio.renditions["audio0"].delay,
			Some(std::time::Duration::from_millis(80))
		);
	}

	#[test]
	fn opus_msf_warmup_is_derived_without_changing_other_codecs() {
		for packaging in [moq_msf::Packaging::Legacy, moq_msf::Packaging::Loc] {
			for (codec, warmup) in [("opus", Some(80)), ("mp4a.40.2", None)] {
				let mut track = audio_track("audio0", packaging.clone());
				track.codec = Some(codec.into());
				let catalog = from_msf::<()>(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()).unwrap();
				assert_eq!(
					catalog.audio.renditions["audio0"].warmup,
					warmup.map(std::time::Duration::from_millis),
					"{codec} {packaging:?}"
				);
			}
		}
	}

	#[test]
	fn loc_audio_yields_loc_container() {
		let msf = moq_msf::Catalog::new(vec![audio_track("audio0", moq_msf::Packaging::Loc)]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("LOC audio should convert");
		let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");

		assert_eq!(audio.container, Container::Loc);
		assert_eq!(audio.codec, AudioCodec::Opus);
		assert_eq!(audio.sample_rate, 48_000);
		assert_eq!(audio.channel_count, 2);
		assert_eq!(audio.bitrate, Some(128_000));
	}

	#[test]
	fn legacy_init_data_round_trips_into_description() {
		// Legacy tracks carry the decoder description in `init_data` (base64).
		// Roundtripping the bytes through Container::Legacy must preserve them
		// in the `description` field for downstream decoders.
		let description_bytes: &[u8] = &[0x01, 0x42, 0xc0, 0x1e, 0xff, 0xe1];
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(description_bytes);

		let mut video = video_track("video0", moq_msf::Packaging::Legacy, Some(&init_b64));
		video.codec = Some("avc1.42c01e".to_string());

		let mut audio = audio_track("audio0", moq_msf::Packaging::Loc);
		audio.init_data = Some(init_b64.into());

		let msf = moq_msf::Catalog::new(vec![video, audio]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("legacy tracks should convert");
		let v = catalog.video.renditions.get("video0").expect("video0 rendition");
		let a = catalog.audio.renditions.get("audio0").expect("audio0 rendition");

		assert_eq!(v.description.as_deref(), Some(description_bytes));
		assert_eq!(a.description.as_deref(), Some(description_bytes));
	}

	fn video_init(codec: &str, description: &[u8]) -> String {
		use mp4_atom::Encode;
		let mut config = VideoConfig::new(VideoCodec::from_str(codec).unwrap());
		config.coded_width = Some(1920);
		config.coded_height = Some(1080);
		let trak = crate::container::fmp4::synthesize_video_trak(1, 90_000, &config, Some(description)).unwrap();
		let moov = mp4_atom::Moov {
			trak: vec![trak],
			..Default::default()
		};
		let mut init = Vec::new();
		mp4_atom::Ftyp {
			major_brand: b"iso6".into(),
			minor_version: 0,
			compatible_brands: vec![],
		}
		.encode(&mut init)
		.unwrap();
		moov.encode(&mut init).unwrap();
		base64::engine::general_purpose::STANDARD.encode(init)
	}

	#[test]
	fn cmaf_video_description_comes_from_sample_entry() {
		use mp4_atom::Atom;
		let mut hvcc = mp4_atom::Hvcc::new();
		hvcc.length_size_minus_one = 3;
		let mut hevc_description = Vec::new();
		hvcc.encode_body(&mut hevc_description).unwrap();
		for (codec, opposite, description) in [
			("avc1.42001f", "avc3.42001f", &[1, 0x42, 0, 0x1f, 0xff, 0xe0, 0][..]),
			("avc3.42001f", "avc1.42001f", &[1, 0x42, 0, 0x1f, 0xff, 0xe0, 0][..]),
			("hvc1.1.0.L93.00", "hev1.1.0.L93.00", hevc_description.as_slice()),
			("hev1.1.0.L93.00", "hvc1.1.0.L93.00", hevc_description.as_slice()),
		] {
			let init = video_init(codec, description);
			let mut track = video_track("video0", moq_msf::Packaging::Cmaf, Some(&init));
			track.codec = Some(codec.to_string());
			let catalog = from_msf::<()>(&moq_msf::Catalog::new(vec![track.clone()]), &moq_net::Path::empty()).unwrap();
			assert_eq!(
				catalog.video.renditions["video0"].description.as_deref(),
				Some(description)
			);
			track.codec = Some(opposite.to_string());
			assert!(
				matches!(
					from_msf::<()>(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()),
					Err(crate::Error::Cmaf(crate::container::fmp4::Error::MissingCodec))
				),
				"{codec} init must not match {opposite}"
			);
		}
	}

	#[test]
	fn cmaf_video_refuses_missing_or_wrong_sample_entry() {
		let init = video_init("avc3.42001f", &[1, 0x42, 0, 0x1f, 0xff, 0xe0, 0]);
		let mut track = video_track("video", moq_msf::Packaging::Cmaf, Some(&init));
		track.codec = Some("hev1.1.0.L93.00".to_string());
		let err = from_msf::<()>(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()).unwrap_err();
		assert!(matches!(
			err,
			crate::Error::Cmaf(crate::container::fmp4::Error::MissingCodec)
		));

		let stub = base64::engine::general_purpose::STANDARD.encode(b"not an init segment");
		let track = video_track("video", moq_msf::Packaging::Cmaf, Some(&stub));
		assert!(matches!(
			from_msf::<()>(&moq_msf::Catalog::new(vec![track]), &moq_net::Path::empty()),
			Err(crate::Error::Msf(
				Error::MalformedInitSegment(_) | Error::MissingInitMoov(_)
			))
		));
	}

	#[test]
	fn flac_params_derived_from_streaminfo() {
		// MSF omits samplerate/channelConfig, so they must be derived from the FLAC
		// header (`fLaC` marker + STREAMINFO) carried in init_data.
		let description = crate::codec::flac::Config {
			min_block_size: 4096,
			max_block_size: 4096,
			min_frame_size: 0,
			max_frame_size: 0,
			sample_rate: 96_000,
			channel_count: 2,
			bits_per_sample: 24,
			total_samples: 0,
			md5: [0; 16],
		}
		.description();
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(&description);

		let mut audio = audio_track("audio0", moq_msf::Packaging::Loc);
		audio.codec = Some("flac".to_string());
		audio.samplerate = None;
		audio.channel_config = None;
		audio.init_data = Some(init_b64.into());

		let msf = moq_msf::Catalog::new(vec![audio]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("flac track should convert");
		let a = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
		assert_eq!(a.codec, AudioCodec::Flac);
		assert_eq!(a.sample_rate, 96_000);
		assert_eq!(a.channel_count, 2);
	}

	#[test]
	fn raw_and_cts_aac_params_derived_from_audio_specific_config() {
		// AAC-LC, 44.1 kHz, stereo. raw and cts carry the bare codec config like LOC and Legacy.
		let init_b64 = base64::engine::general_purpose::STANDARD.encode([0x12, 0x10]);
		for (packaging, container) in [
			(moq_msf::Packaging::Raw, Container::Raw),
			(moq_msf::Packaging::Cts, Container::Cts),
		] {
			let kind = packaging.to_string();
			let mut audio = audio_track("audio0", packaging);
			audio.codec = Some("mp4a.40.2".to_string());
			audio.samplerate = None;
			audio.channel_config = None;
			audio.init_data = Some(init_b64.clone().into());

			let catalog = from_msf::<()>(&moq_msf::Catalog::new(vec![audio]), &moq_net::Path::empty())
				.unwrap_or_else(|err| panic!("{kind} AAC should convert: {err}"));
			let a = &catalog.audio.renditions["audio0"];
			assert_eq!(a.container, container);
			assert_eq!((a.sample_rate, a.channel_count), (44_100, 2), "{kind}");
		}
	}

	#[test]
	fn legacy_malformed_init_data_is_error() {
		let mut track = video_track("video0", moq_msf::Packaging::Legacy, Some("!!!not-base64!!!"));
		track.codec = Some("avc1.42c01e".to_string());
		let msf = moq_msf::Catalog::new(vec![track]);
		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("malformed base64 should error");
		assert!(
			err.to_string().contains("malformed init_data"),
			"unexpected error: {}",
			err
		);
	}

	#[test]
	fn unknown_codec_yields_unknown_variant() {
		let mut track = video_track("video0", moq_msf::Packaging::Legacy, None);
		track.codec = Some("weirdcodec".to_string());
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("unknown codec is not an error");
		let video = catalog.video.renditions.get("video0").expect("video0 rendition");
		assert_eq!(video.codec, VideoCodec::Unknown("weirdcodec".to_string()));
	}

	#[test]
	fn cmaf_without_init_data_is_error() {
		let msf = moq_msf::Catalog::new(vec![video_track("video0", moq_msf::Packaging::Cmaf, None)]);

		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("CMAF without init_data must error");
		let msg = format!("{err:#}");
		assert!(msg.contains("init_data"), "expected init_data in error, got: {msg}");
	}

	#[test]
	fn empty_catalog_is_empty_hang_catalog() {
		let msf = moq_msf::Catalog::new(vec![]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("empty catalog should convert");
		assert!(catalog.video.renditions.is_empty());
		assert!(catalog.audio.renditions.is_empty());
	}

	#[test]
	fn track_without_role_is_skipped() {
		let mut track = video_track("video0", moq_msf::Packaging::Legacy, None);
		track.role = None;
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect("no-role track should be skipped, not error");
		assert!(catalog.video.renditions.is_empty());
		assert!(catalog.audio.renditions.is_empty());
	}

	#[test]
	fn unsupported_role_is_skipped() {
		let mut track = audio_track("caption0", moq_msf::Packaging::Legacy);
		track.role = Some(moq_msf::Role::AudioDescription);
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect("unsupported role should be skipped, not error");
		assert!(catalog.audio.renditions.is_empty());
		assert!(catalog.video.renditions.is_empty());
	}

	#[test]
	fn audio_missing_samplerate_and_channels_without_init_data_errors() {
		// No explicit fields and no init_data to fall back on → hard failure
		// (defaults would produce silent or distorted playback).
		let mut track = audio_track("audio0", moq_msf::Packaging::Legacy);
		track.samplerate = None;
		track.channel_config = None;
		track.init_data = None;
		let msf = moq_msf::Catalog::new(vec![track]);

		let err =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("missing fields with no init_data should error");
		assert!(err.to_string().contains("no init_data"), "unexpected error: {}", err);
	}

	#[test]
	fn audio_missing_samplerate_and_channels_derived_from_opus_head() {
		// Legacy/LOC + Opus → parse OpusHead for samplerate and channels.
		// OpusHead layout: "OpusHead" magic, ver, channels, pre_skip(2), sample_rate(4 LE), ...
		let mut head = Vec::with_capacity(19);
		head.extend_from_slice(b"OpusHead");
		head.push(1); // version
		head.push(6); // channel_count (5.1)
		head.extend_from_slice(&0u16.to_le_bytes()); // pre_skip
		head.extend_from_slice(&24_000u32.to_le_bytes()); // sample_rate
		head.extend_from_slice(&[0, 0, 1]); // output gain (i16) + channel mapping family 1
		head.extend_from_slice(&[4, 2, 0, 4, 1, 2, 3, 5]); // streams, coupled, Vorbis 5.1 mapping
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(&head);

		let mut track = audio_track("audio0", moq_msf::Packaging::Loc);
		track.codec = Some("opus".to_string());
		track.samplerate = None;
		track.channel_config = None;
		track.init_data = Some(init_b64.into());
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("Opus OpusHead should parse");
		let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
		assert_eq!(audio.sample_rate, 48_000, "OpusHead rate is informational");
		assert_eq!(audio.channel_count, 6);
	}

	#[test]
	fn opus_head_with_trailing_bytes_is_error() {
		let mut head = crate::codec::opus::Config::new(48_000, 2).encode().unwrap().to_vec();
		head.push(0);
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(&head);

		let mut track = audio_track("audio0", moq_msf::Packaging::Loc);
		track.codec = Some("opus".to_string());
		track.samplerate = None;
		track.channel_config = None;
		track.init_data = Some(init_b64.into());
		let msf = moq_msf::Catalog::new(vec![track]);

		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("trailing bytes should error");
		assert!(err.to_string().contains("trailing bytes"), "unexpected error: {err}");
	}

	#[test]
	fn audio_missing_samplerate_and_channels_derived_from_aac_config() {
		// Legacy + AAC → parse AudioSpecificConfig for samplerate and channels.
		// 2-byte ASC: object_type=2 (AAC LC), freq_index=3 (48000), channel_config=2 (stereo).
		// Layout: object_type(5 bits) | freq_index_hi(3 bits) ; freq_index_lo(1) | chan(4) | ext(3)
		// 2 = 0b00010, freq_index 3 = 0b0011, channel_config 2 = 0b0010
		// byte0 = 0b00010_000 (obj=2, freq_hi=000) | 0b001 (freq_hi from index 3 = 0b001) → 0b00010001 = 0x11
		// byte1 = 0b1_0010_000 (freq_lo=1, chan=0010, ext=000) = 0x90
		let asc = [0x11u8, 0x90];
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(asc);

		let mut track = audio_track("audio0", moq_msf::Packaging::Legacy);
		track.codec = Some("mp4a.40.2".to_string());
		track.samplerate = None;
		track.channel_config = None;
		track.init_data = Some(init_b64.into());
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("AAC AudioSpecificConfig should parse");
		let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
		assert_eq!(audio.sample_rate, 48_000);
		assert_eq!(audio.channel_count, 2);
	}

	#[test]
	fn aac_derivation_names_the_he_aac_v2_output() {
		// fdkaacenc HE-AACv2 at 48 kHz stereo: PS over a 24 kHz mono LC core.
		let asc = [0xEBu8, 0x09, 0x88, 0x00];
		let mut track = audio_track("audio0", moq_msf::Packaging::Legacy);
		track.codec = Some("mp4a.40.29".to_string());
		track.samplerate = None;
		track.channel_config = None;
		track.init_data = Some(base64::engine::general_purpose::STANDARD.encode(asc).into());
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("AAC AudioSpecificConfig should parse");
		let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
		assert_eq!(audio.sample_rate, 48_000);
		assert_eq!(audio.channel_count, 2);
	}

	/// A CMAF init's rate and channels come from its codec config, not the sample entry, which
	/// can't hold 96 kHz and describes an HE-AACv2 stream's mono core.
	#[test]
	fn cmaf_audio_derivation_reads_the_codec_config() {
		let aac = |profile, rate, channels| {
			let mut config =
				hang::catalog::AudioConfig::new(AudioCodec::AAC(hang::catalog::AAC { profile }), rate, channels);
			config.description = Some(
				crate::codec::aac::Config::new(profile, rate, channels)
					.encode()
					.unwrap(),
			);
			(format!("mp4a.40.{profile}"), config)
		};
		let opus = (
			"opus".to_string(),
			hang::catalog::AudioConfig::new(AudioCodec::Opus, 48_000, 2),
		);
		for (codec, config) in [aac(2, 96_000, 2), aac(29, 48_000, 2), opus] {
			let mut trak = crate::container::fmp4::synthesize_audio_trak(1, 48_000, &config).unwrap();
			match &mut trak.mdia.minf.stbl.stsd.codecs[0] {
				mp4_atom::Codec::Mp4a(mp4a) => mp4a.audio.channel_count = 1,
				mp4_atom::Codec::Opus(opus) => opus.audio.sample_rate = mp4_atom::FixedPoint::from(44_100u16),
				other => panic!("unexpected {other:?}"),
			}
			let trex = mp4_atom::Trex {
				track_id: 1,
				default_sample_description_index: 1,
				..Default::default()
			};
			let init = crate::container::fmp4::encode_init(None, vec![trak], vec![trex]).unwrap();

			let mut track = audio_track("audio0", moq_msf::Packaging::Cmaf);
			track.codec = Some(codec.clone());
			track.samplerate = None;
			track.channel_config = None;
			track.init_data = Some(base64::engine::general_purpose::STANDARD.encode(&init).into());
			let msf = moq_msf::Catalog::new(vec![track]);

			let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("CMAF audio should convert");
			let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
			assert_eq!(
				(audio.sample_rate, audio.channel_count),
				(config.sample_rate, 2),
				"{codec}"
			);
		}
	}

	#[test]
	fn audio_only_channels_missing_uses_explicit_samplerate() {
		// Half the fields missing: trust the explicit one, derive the missing one.
		let mut head = Vec::with_capacity(19);
		head.extend_from_slice(b"OpusHead");
		head.push(1);
		head.push(2); // channel_count derived = 2
		head.extend_from_slice(&0u16.to_le_bytes());
		head.extend_from_slice(&48_000u32.to_le_bytes()); // ignored: explicit samplerate wins
		head.extend_from_slice(&[0, 0, 0]);
		let init_b64 = base64::engine::general_purpose::STANDARD.encode(&head);

		let mut track = audio_track("audio0", moq_msf::Packaging::Loc);
		track.codec = Some("opus".to_string());
		track.samplerate = Some(24_000); // explicit, must be preserved
		track.channel_config = None; // missing, derive from init_data
		track.init_data = Some(init_b64.into());
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog = from_msf::<()>(&msf, &moq_net::Path::empty()).expect("partial derivation should succeed");
		let audio = catalog.audio.renditions.get("audio0").expect("audio0 rendition");
		assert_eq!(audio.sample_rate, 24_000);
		assert_eq!(audio.channel_count, 2);
	}

	#[test]
	fn unsupported_packaging_video_is_skipped() {
		// MediaTimeline isn't a media payload, so the track must be skipped (not error).
		let bad = video_track("timeline0", moq_msf::Packaging::MediaTimeline, None);
		let good = video_track("video0", moq_msf::Packaging::Legacy, None);
		let msf = moq_msf::Catalog::new(vec![bad, good]);

		let catalog =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect("unsupported packaging should be skipped, not error");
		assert!(
			!catalog.video.renditions.contains_key("timeline0"),
			"timeline track must be skipped"
		);
		assert!(
			catalog.video.renditions.contains_key("video0"),
			"sibling track must still be parsed"
		);
	}

	#[test]
	fn unsupported_packaging_audio_is_skipped() {
		let mut bad = audio_track("event0", moq_msf::Packaging::EventTimeline);
		// Drop the codec so we'd see a hard error if the skip path didn't short-circuit.
		bad.codec = None;
		let good = audio_track("audio0", moq_msf::Packaging::Loc);
		let msf = moq_msf::Catalog::new(vec![bad, good]);

		let catalog =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect("unsupported packaging should be skipped, not error");
		assert!(!catalog.audio.renditions.contains_key("event0"));
		assert!(catalog.audio.renditions.contains_key("audio0"));
	}

	#[test]
	fn unknown_packaging_variant_is_skipped() {
		let track = video_track("video0", moq_msf::Packaging::Unknown("custom".to_string()), None);
		let msf = moq_msf::Catalog::new(vec![track]);

		let catalog =
			from_msf::<()>(&msf, &moq_net::Path::empty()).expect("unknown packaging should be skipped, not error");
		assert!(catalog.video.renditions.is_empty());
	}

	#[test]
	fn missing_video_codec_is_error() {
		let mut track = video_track("video0", moq_msf::Packaging::Legacy, None);
		track.codec = None;
		let msf = moq_msf::Catalog::new(vec![track]);

		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("missing video codec must error");
		let msg = format!("{err:#}");
		assert!(
			msg.contains("missing codec"),
			"expected 'missing codec' in error, got: {msg}"
		);
	}

	#[test]
	fn missing_audio_codec_is_error() {
		let mut track = audio_track("audio0", moq_msf::Packaging::Legacy);
		track.codec = None;
		let msf = moq_msf::Catalog::new(vec![track]);

		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("missing audio codec must error");
		let msg = format!("{err:#}");
		assert!(
			msg.contains("missing codec"),
			"expected 'missing codec' in error, got: {msg}"
		);
	}

	#[test]
	fn invalid_video_codec_includes_codec_in_error() {
		// avc1 with a too-short profile string is a malformed structured codec.
		let mut track = video_track("video0", moq_msf::Packaging::Legacy, None);
		track.codec = Some("avc1.0".to_string());
		let msf = moq_msf::Catalog::new(vec![track]);

		let err = from_msf::<()>(&msf, &moq_net::Path::empty()).expect_err("malformed avc1 codec must error");
		let msg = format!("{err:#}");
		assert!(msg.contains("avc1.0"), "expected codec string in error, got: {msg}");
	}
}
