//! Derivative catalog construction: pick the source rendition, size the ladder
//! against it, and fill the output catalog with rung + passthrough entries.

use std::collections::BTreeSet;

use hang::catalog::{AV1, Container, Video, VideoCodec, VideoConfig};
use moq_net::path::Relative;
use moq_video::decode::Codec;

use crate::{Deinterlace, Error, Ladder, Rung};

/// A rung resolved against the source: concrete geometry and encoder settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
	/// The rendition/track name serving this incarnation, e.g. `video/360p`.
	///
	/// Later incarnations of the same configured short side carry a revision suffix
	/// (`video/360p.2`); see [`Names`].
	pub name: String,
	/// The configured short side this rung serves, which the name is derived from.
	pub short_side: u32,
	/// The output resolution, derived from the source aspect ratio.
	pub size: moq_video::Size,
	pub bitrate: moq_net::bandwidth::Rate,
	/// The codec the rung encodes.
	pub codec: moq_video::encode::Codec,
	/// The output frame rate: the source's, divided by the [`cadence`](Self::cadence).
	pub framerate: Option<moq_video::FrameRate>,
	/// Which source pictures the rung encodes.
	pub cadence: Cadence,
	/// Whether the rung serves players that can't decode the source: see [`fallback`].
	pub fallback: bool,
	/// The space the source declares its pictures in, or a guess from its size. An encoder can
	/// refuse one, so the probe opens in it as serving does.
	pub color: Option<moq_video::Color>,
}

/// Which source pictures a rung encodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cadence {
	/// Every one.
	All,
	/// One in `divisor` of a `source` rate. Each group keeps its first picture, then every
	/// `divisor`-th picture from the grid line after it, on a grid of `divisor` source frames
	/// anchored at zero. The first picture is placed on it by its distance from one picture the
	/// rung pins (see [`crate::rung::Anchor`]). Off a line, the first picture stands in for the
	/// next line's, so the rate holds across groups of any length that span the divisor, and a
	/// fetched group keeps the pictures a live one does.
	Divided {
		source: moq_video::FrameRate,
		divisor: std::num::NonZeroU32,
	},
}

impl Resolved {
	/// Whether `other` resolves to exactly this picture, whatever it is named.
	pub fn same_shape(&self, other: &Self) -> bool {
		self.short_side == other.short_side
			&& self.size == other.size
			&& self.bitrate == other.bitrate
			&& self.codec == other.codec
			&& self.framerate == other.framerate
			&& self.cadence == other.cadence
			&& self.fallback == other.fallback
			&& self.color == other.color
	}
}

/// The track names a ladder has handed out, so it never hands one out twice.
///
/// A name always means the same content, so a rung re-resolved under a new
/// picture is published under a name the ladder has never used, rather than
/// reusing the one it just retired: a relay may still cache that name's groups.
#[derive(Default)]
pub(crate) struct Names {
	/// The revision last issued per codec and configured short side. The first is
	/// the bare `video/360p`, so a suffix only ever appears on a rung that was
	/// resolved again.
	revisions: std::collections::HashMap<(moq_video::encode::Codec, u32), u32>,
}

impl Names {
	/// A name for a fresh incarnation of `rung`'s codec and configured short side, past any in
	/// `reserved`: the IDs the derivative passes the source's renditions through under.
	pub fn mint(&mut self, rung: &Resolved, reserved: &BTreeSet<String>) -> String {
		let revision = self.revisions.entry((rung.codec, rung.short_side)).or_default();
		loop {
			*revision += 1;
			let name = name(rung.codec, rung.short_side, *revision);
			if !reserved.contains(&name) {
				return name;
			}
		}
	}
}

/// What a ladder needs from the source catalog beyond the rendition it decodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Context {
	/// The IDs a derivative passes the source's renditions through under, video and audio, which
	/// no rung may take: the source keeps its IDs, and a rung takes the next name instead.
	pub reserved: BTreeSet<String>,
	/// The source's longest group (`sync.interval`), which a capped rung's cadence must fit.
	pub interval: Option<std::time::Duration>,
}

impl Context {
	/// The context of `source`, reserving the IDs a derivative passes through under.
	pub(crate) fn new(source: &moq_mux::catalog::hang::Catalog) -> Self {
		let video = source
			.video
			.renditions
			.iter()
			.map(|(id, config)| (id, &config.broadcast));
		let audio = source
			.audio
			.renditions
			.iter()
			.map(|(id, config)| (id, &config.broadcast));
		let reserved = video
			.chain(audio)
			.filter(|(_, broadcast)| broadcast.is_none())
			.map(|(id, _)| id.clone())
			.collect();
		Self {
			reserved,
			interval: source.sync.interval,
		}
	}
}

/// Whether a capped rung's cadence can meet its cap with the source's longest group at
/// `interval`. Each group keeps at least its keyframe, so a source whose longest group spans
/// fewer frames than the divisor keeps more than one picture in `divisor`, faster than the cap,
/// and the rung is left out like one whose source rate is unknown. The interval is the longest
/// group on any track, so it can only disprove the cap: shorter video groups, such as ones
/// under an interval the audio sets, still run above it for as long as they last.
pub(crate) fn paces(rung: &Resolved, interval: Option<std::time::Duration>) -> bool {
	let (Cadence::Divided { source, divisor }, Some(interval)) = (rung.cadence, interval) else {
		return true;
	};
	// The longest group must span `divisor` frames, to within a microsecond of timestamp
	// precision: two 60 fps frames span 33,333.3 us.
	let span = (interval.as_nanos() + 1_000) * u128::from(source.numerator());
	span >= u128::from(divisor.get()) * u128::from(source.denominator()) * 1_000_000_000
}

/// Whether a serving `rung` still encodes what it advertises from `source`, the rendition it
/// decodes, under `context`: it is no larger than the source's known size, so it never upscales,
/// the source's groups still span a capped rung's divisor, and its cadence is still the one the
/// source's current rate gives. Checked on every snapshot before any resolve, which a failed probe
/// can abandon, so a rung never outlives the snapshot that broke it.
pub(crate) fn holds(ladder: &Ladder, rung: &Resolved, source: &VideoConfig, context: &Context) -> bool {
	let upscales = dimensions(source)
		.is_some_and(|(width, height)| u64::from(rung.size.width) > width || u64::from(rung.size.height) > height);
	if upscales || !paces(rung, context.interval) {
		return false;
	}
	let cap = ladder
		.rungs()
		.iter()
		.find(|configured| configured.short_side == rung.short_side && configured.output_codec() == rung.codec)
		.and_then(|configured| configured.max_framerate);
	let Some(cap) = cap else {
		return true;
	};
	let rate = source
		.framerate
		.filter(|fps| *fps != 0.0)
		.and_then(|fps| moq_video::FrameRate::from_f64(fps).ok());
	decimate(rate, Some(cap)) == Some((rung.framerate, rung.cadence))
}

/// The track name of `revision` of a rung, e.g. `video/360p`, `video/360p-h265`, or
/// `video/360p.2`. H.264 takes no suffix, so the names a ladder had before it could encode
/// anything else stay as they were.
pub(crate) fn name(codec: moq_video::encode::Codec, short_side: u32, revision: u32) -> String {
	let mut name = format!("video/{short_side}p");
	if codec != moq_video::encode::Codec::H264 {
		name = format!("{name}-{codec}");
	}
	if revision > 1 {
		name = format!("{name}.{revision}");
	}
	name
}

/// A resolved rung together with the catalog entry advertising it.
///
/// They are built and replaced as a unit, so an entry can never describe a
/// geometry the rung no longer encodes.
#[derive(Clone, Debug)]
pub(crate) struct Published {
	pub rung: Resolved,
	pub entry: VideoConfig,
	/// Where a capped rung pins its frame grid, for every session and fetch of this
	/// incarnation. A new stream or rate changes a capped rung's cadence, so it is a new
	/// incarnation with a grid of its own.
	pub anchor: crate::rung::Anchor,
}

/// Which codec and field-coding combinations the decoder opens on this host.
///
/// A rendition's codec string says what a decoder must handle, not whether this
/// host has one: a software-only build decodes H.264 and nothing else, and a
/// backend forced by name may not be here at all. Only opening a decoder tells,
/// so each pair is opened (and dropped) the first time a candidate needs it and
/// the answer kept for every later snapshot.
#[derive(Clone)]
pub(crate) struct Decoders {
	config: moq_video::decode::Config,
	/// Each (codec, interlaced) pair, and whether its decoder opened.
	probed: Vec<((Codec, bool), bool)>,
}

impl Decoders {
	pub fn new(config: moq_video::decode::Config) -> Self {
		Self {
			config,
			probed: Vec::new(),
		}
	}

	/// A host that decodes exactly `codecs`, for tests that must not depend on
	/// the machine they run on. Nothing is opened until a refusal asks why.
	#[cfg(test)]
	fn assume(codecs: &[Codec]) -> Self {
		let probed = [Codec::H264, Codec::H265, Codec::Av1]
			.into_iter()
			.flat_map(|codec| [false, true].map(|fields| ((codec, fields), codecs.contains(&codec))))
			.collect();
		Self {
			config: moq_video::decode::Config::new(),
			probed,
		}
	}

	/// Whether `rendition` (in `codec`) has a decoder on this host.
	async fn probe(&mut self, codec: Codec, rendition: &VideoConfig) -> bool {
		if let Some((_, decodes)) = self
			.probed
			.iter()
			.find(|(probed, _)| *probed == (codec, rendition.interlaced))
		{
			return *decodes;
		}

		let decodes = match self.open(rendition).await {
			Ok(()) => true,
			Err(err) => {
				tracing::warn!(?codec, interlaced = rendition.interlaced, %err, "no decoder for this stream format");
				false
			}
		};
		self.probed.push(((codec, rendition.interlaced), decodes));
		decodes
	}

	/// Why `rendition`'s decoder refused to open. Only the verdict is cached, so
	/// this opens it once more, on a path that has nothing left to serve.
	///
	/// `Ok(())` means that reopen succeeded. The first failure was transient, so
	/// the cached refusal is cleared and the caller selects this rendition
	/// instead of waiting on a catalog that will not change.
	async fn refusal(&mut self, rendition: &VideoConfig) -> Result<(), Error> {
		match self.open(rendition).await {
			Err(err) => Err(err.into()),
			Ok(()) => {
				if let Some(codec) = codec(rendition)
					&& let Some((_, decodes)) = self
						.probed
						.iter_mut()
						.find(|(probed, _)| *probed == (codec, rendition.interlaced))
				{
					*decodes = true;
				}
				Ok(())
			}
		}
	}

	/// Open and drop a decoder for `rendition`.
	async fn open(&self, rendition: &VideoConfig) -> Result<(), moq_video::Error> {
		// Annex-B with the parameter sets in band, so the probe asks about the backend
		// and not about this rendition's description or container: a malformed one
		// belongs to the stream and fails when the rendition is decoded, not as a
		// verdict on the whole codec.
		let mut config = rendition.clone();
		config.description = None;
		config.container = Container::Legacy;
		match &mut config.codec {
			VideoCodec::H264(h264) => h264.in_band = true,
			VideoCodec::H265(h265) => h265.in_band = true,
			_ => {}
		}
		moq_video::decode::Sink::open(&config, &self.config).await.map(drop)
	}
}

/// Pick the rendition to transcode from: the best [ranked](Video::ranked) rendition local
/// to the source broadcast that this host can decode, enabled ones first.
///
/// [`Error::NoSource`] means wait for a later snapshot. Any other error means
/// nothing on offer can be decoded here, and is why the best one refused.
pub(crate) async fn choose_source(video: &Video, decoders: &mut Decoders) -> Result<(String, VideoConfig), Error> {
	// A finished rendition has nothing left to read, so any live one comes first.
	let mut video = video.clone();
	video.retain_current();
	// Best first. A rendition without dimensions ranks after every one with them:
	// it can't be chosen yet, but it can still keep the transcoder waiting.
	// A disabled rendition ranks last, so it is the source only when nothing enabled is,
	// and the rungs inherit `enabled: false` rather than the ladder vanishing.
	let mut refused = None;
	for (name, config, codec) in candidates(&video) {
		match decoders.probe(codec, config).await {
			true if dimensions(config).is_some() => return Ok((name.clone(), config.clone())),
			// A publisher can advertise its codec before it knows its picture: a capture
			// whose camera hasn't been opened publishes a rendition with no dimensions,
			// and the first keyframe fills them in. There is no ladder to derive from
			// that yet, but it will be usable, so wait for it rather than refuse.
			true => return Err(Error::NoSource),
			false => {
				refused.get_or_insert((name, config));
			}
		}
	}

	let Some((name, config)) = refused else {
		return Err(Error::NoSource);
	};
	match decoders.refusal(config).await {
		Err(err) => {
			tracing::warn!(rendition = %name, "no source rendition can be decoded on this host");
			Err(err)
		}
		// The picture is known, so this is the source. A missing size still has
		// to wait, but the codec is cached as decodable for the next snapshot.
		Ok(()) if dimensions(config).is_some() => Ok((name.clone(), config.clone())),
		Ok(()) => Err(Error::NoSource),
	}
}

/// The renditions [`choose_source`] considers, best first, with the decoder each needs.
pub(crate) fn candidates(video: &Video) -> impl Iterator<Item = (&String, &VideoConfig, Codec)> {
	video
		.ranked()
		// A rendition that itself lives in another broadcast can't be subscribed
		// through this one; composing relative references is a follow-up.
		.filter(|(_, config)| config.broadcast.is_none())
		.filter_map(|(name, config)| Some((name, config, codec(config)?)))
}

/// Re-pick the source rendition for a new snapshot, preferring the one already
/// chosen while it is still on offer.
///
/// Running [`choose_source`] afresh on every snapshot would hand the ladder to a
/// taller rendition the moment a publisher advertises one, retiring every rung
/// that was serving. Sticking to the current name follows the picture it now
/// carries (the point of this path) without treating a momentary catalog edit as
/// a source switch.
pub(crate) async fn follow_source(
	video: &Video,
	current: &str,
	decoders: &mut Decoders,
) -> Result<(String, VideoConfig), Error> {
	let mut video = video.clone();
	video.retain_current();
	let mut kept = None;
	if let Some(config) = video.renditions.get(current)
		&& config.broadcast.is_none()
		&& dimensions(config).is_some()
		&& let Some(codec) = codec(config)
		// The name can stay while the codec changes under it.
		&& decoders.probe(codec, config).await
	{
		if config.enabled {
			return Ok((current.to_string(), config.clone()));
		}
		kept = Some(config);
	}

	// A disabled source gives way only to an enabled one. An enabled source is never
	// swapped for a better one, even its own predecessor re-enabled, to avoid churning the ladder.
	match (kept, choose_source(&video, decoders).await) {
		(Some(config), Ok((_, chosen))) if !chosen.enabled => Ok((current.to_string(), config.clone())),
		(Some(config), Err(_)) => Ok((current.to_string(), config.clone())),
		(_, chosen) => chosen,
	}
}

/// Whether a rung decoding `old` can keep decoding `new` untouched.
///
/// Decoders are opened from the codec, field coding, container, and out-of-band codec
/// description. They read geometry changes from the bitstream, so a source that
/// only resized is still the same stream: the shared decode and every rung that
/// still fits carry on, and only the ladder moves.
pub(crate) fn same_stream(old: &VideoConfig, new: &VideoConfig) -> bool {
	old.codec == new.codec
		&& old.container == new.container
		&& old.description == new.description
		&& old.interlaced == new.interlaced
}

/// The source geometry a ladder can be sized against, if it's known at all.
fn dimensions(config: &VideoConfig) -> Option<(u64, u64)> {
	match (config.coded_width, config.coded_height) {
		(Some(w), Some(h)) if w > 0 && h > 0 => Some((w as u64, h as u64)),
		_ => None,
	}
}

/// The decoder a rendition needs, if `moq-video` has one for its codec at all.
pub(crate) fn codec(config: &VideoConfig) -> Option<Codec> {
	match &config.codec {
		VideoCodec::H264(_) => Some(Codec::H264),
		VideoCodec::H265(_) => Some(Codec::H265),
		VideoCodec::AV1(av1) if is_supported_av1(av1) => Some(Codec::Av1),
		_ => None,
	}
}

/// The codec a rung would encode `config` in, if a rung can encode in it at all.
fn encoded_as(config: &VideoConfig) -> Option<moq_video::encode::Codec> {
	match &config.codec {
		VideoCodec::H264(_) => Some(moq_video::encode::Codec::H264),
		VideoCodec::H265(_) => Some(moq_video::encode::Codec::H265),
		VideoCodec::AV1(_) => Some(moq_video::encode::Codec::Av1),
		_ => None,
	}
}

fn is_supported_av1(av1: &AV1) -> bool {
	av1.bit_depth == 8 && !av1.mono_chrome && av1.chroma_subsampling_x && av1.chroma_subsampling_y
}

/// Resolve the configured rungs against the source: derive geometry from the
/// source aspect ratio and drop any rung larger than the source. A rung is also
/// dropped at or above the source's known bitrate, or at its resolution with its
/// bitrate unknown, unless it is a progressive replacement at source resolution
/// or a [`fallback`], which serves players that can't decode the source at all.
/// A rung with a frame rate cap is dropped while the source's rate is unknown.
///
/// The names are placeholders: [`Names`] decides whether a rung keeps the name
/// its predecessor was serving or takes a fresh one.
#[cfg(test)]
pub(crate) fn resolve_rungs(
	ladder: &Ladder,
	deinterlace: Deinterlace,
	source_name: &str,
	source: &VideoConfig,
) -> Result<Vec<Resolved>, Error> {
	resolve_rungs_with_fallback(ladder, deinterlace, false, source_name, source)
}

/// Resolve configured rungs with the fallback policy from [`crate::Config`].
#[cfg(test)]
pub(crate) fn resolve_rungs_with_fallback(
	ladder: &Ladder,
	deinterlace: Deinterlace,
	codec_fallback: bool,
	source_name: &str,
	source: &VideoConfig,
) -> Result<Vec<Resolved>, Error> {
	let resolved = resolve_configured(ladder, deinterlace, codec_fallback, source_name, source)?;
	Ok(resolved.into_iter().filter_map(|(_, rung)| rung.ok()).collect())
}

/// Whether rungs in `codec` are fallbacks for players that can't decode a source in
/// `source_codec`. Fallback eligibility is an explicit config policy, so setting a codec on one
/// rung never changes another rung's filtering.
fn fallback(
	codec_fallback: bool,
	source_codec: Option<moq_video::encode::Codec>,
	codec: moq_video::encode::Codec,
) -> bool {
	source_codec != Some(codec) && codec_fallback
}

/// Why a capped rung that fits the source is left out of the ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Withheld {
	/// The source declares no frame rate to divide.
	UnknownRate,
	/// The source's groups are too short for the cap (see [`paces`]).
	ShortGroups,
}

/// A configured rung beside what it resolves to.
pub(crate) type Configured<'a> = (&'a Rung, Result<Resolved, Withheld>);

/// Each configured rung that fits the source, resolved, or why its frame rate cap withholds it.
/// Rungs the source has no room for are absent. [`Withheld::ShortGroups`] is left to the caller,
/// which knows the source's groups.
pub(crate) fn resolve_configured<'a>(
	ladder: &'a Ladder,
	deinterlace: Deinterlace,
	codec_fallback: bool,
	source_name: &str,
	source: &VideoConfig,
) -> Result<Vec<Configured<'a>>, Error> {
	let Some((source_width, source_height)) = dimensions(source) else {
		return Err(Error::SourceDimensions(source_name.to_string()));
	};
	// Zero is hang's unknown rate, like an omitted one.
	let framerate = source
		.framerate
		.filter(|fps| *fps != 0.0)
		.map(moq_video::FrameRate::from_f64)
		.transpose()?;
	let source_codec = encoded_as(source);
	let color = moq_video::Color::from_catalog(source);

	let mut resolved = Vec::new();
	for rung in ladder.rungs() {
		let side = u64::from(rung.short_side);
		let source_side = source_width.min(source_height);
		if side > source_side {
			continue;
		}
		let codec = rung.output_codec();
		let fallback = fallback(codec_fallback, source_codec, codec);
		let progressive = side == source_side
			&& (deinterlace == Deinterlace::Always || (source.interlaced && deinterlace == Deinterlace::Auto));
		if !fallback
			&& !progressive
			&& source
				.bitrate
				.map_or(side == source_side, |rate| rung.bitrate.as_bps() >= rate)
		{
			continue;
		}
		let scale = |dimension| ((dimension * side + source_side / 2) / source_side) & !1;
		let width = scale(source_width);
		let height = scale(source_height);
		if width < 2 || height < 2 {
			continue;
		}
		let Some((framerate, cadence)) = decimate(framerate, rung.max_framerate) else {
			if framerate.is_none() {
				resolved.push((rung, Err(Withheld::UnknownRate)));
			}
			continue;
		};
		resolved.push((
			rung,
			Ok(Resolved {
				name: name(codec, rung.short_side, 1),
				short_side: rung.short_side,
				size: moq_video::Size::new(width as u32, height as u32),
				bitrate: rung.bitrate,
				codec,
				framerate,
				cadence,
				fallback,
				color,
			}),
		));
	}
	Ok(resolved)
}

/// The frame rate a rung capped at `max` encodes a `source` rate at, and the cadence that
/// divides the source down to it by the smallest whole number within the cap.
///
/// `None` when the cap can't be honored: the source's rate is unknown, or the divided
/// rate doesn't fit a [`moq_video::FrameRate`].
fn decimate(
	source: Option<moq_video::FrameRate>,
	max: Option<moq_video::FrameRate>,
) -> Option<(Option<moq_video::FrameRate>, Cadence)> {
	let Some(max) = max else {
		return Some((source, Cadence::All));
	};
	let source = source?;
	if source <= max {
		return Some((Some(source), Cadence::All));
	}
	// source / d <= max, so d >= (source.num * max.den) / (source.den * max.num), rounded up.
	let over = u128::from(source.numerator()) * u128::from(max.denominator());
	let under = u128::from(source.denominator()) * u128::from(max.numerator());
	let divisor = u32::try_from(over.div_ceil(under)).ok()?;
	let denominator = u64::from(source.denominator()) * u64::from(divisor);
	let common = gcd(u64::from(source.numerator()), denominator);
	let framerate = moq_video::FrameRate::new(
		u32::try_from(u64::from(source.numerator()) / common).ok()?,
		u32::try_from(denominator / common).ok()?,
	)
	.ok()?;
	let divisor = std::num::NonZeroU32::new(divisor)?;
	Some((Some(framerate), Cadence::Divided { source, divisor }))
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
	while b != 0 {
		(a, b) = (b, a % b);
	}
	a
}

/// The catalog entry for a resolved rung, probed from a throwaway encoder at the rung's geometry.
///
/// The ladder is published before any rung has been encoded (a rung is only encoded once someone
/// asks for it), and nothing ever refines these entries from a bitstream the way an importer would.
/// So the codec string has to be right the first time: it is read back out of the encoder that will
/// serve the rung rather than guessed from the ladder.
pub(crate) async fn rung_entry(
	rung: &Resolved,
	source: &VideoConfig,
	transcode: &crate::Config,
) -> Result<VideoConfig, Error> {
	let config = transcode.encoder(rung);

	// The probe opens a session like any rung encoder, on the one the budget keeps for probes.
	let session = match transcode.lifecycle.sessions() {
		Some(sessions) => Some(sessions.probe().await),
		None => None,
	};
	let (entry, _session) = crate::config::opening(session, async move { config.probe().await }).await;
	let mut entry = entry?;
	entry.framerate = rung.framerate.map(moq_video::FrameRate::as_f64);
	// A property of the source rather than the ladder: every rung shows the same picture.
	entry.optimize_for_latency = source.optimize_for_latency;
	Ok(entry)
}

/// Rungs are enabled exactly when the rendition the pipeline decodes is: a disabled source sends
/// no frames, so neither can its rungs. A rung shares the source's preference too, so a viewer
/// that prefers the source can still step down the ladder within the same tier.
///
/// A [`fallback`] rung serves players that can't decode the source, so it ranks one tier below
/// it. Every fallback rung shares that tier, so a player that decodes only the fallback codec
/// compares them all by picture and bitrate.
pub(crate) fn inherit(rungs: &mut [Published], source: &VideoConfig) {
	for published in rungs {
		published.entry.enabled = source.enabled;
		published.entry.preference = match published.rung.fallback {
			false => source.preference,
			true => source.preference.saturating_sub(1),
		};
	}
}

/// The derivative catalog: each source snapshot republished with the ladder, on the source's
/// timeline.
///
/// The rungs carry the source's media timestamps, so a catalog change is stamped where the source
/// stamped it: a player holding an update until its media reaches that time applies it with the
/// frames it describes. The producer's own clock reads nothing of the source's media, so it never
/// times a change. A scale-less source catalog track's keys are not times: its changes land as early
/// as they can, in effect for whatever media the reader holds.
pub(crate) struct Derived {
	pub(crate) audio: crate::audio::Ladder,
	pub(crate) producer: moq_mux::catalog::Producer,
	/// Where the source's renditions are referenced from, when they are passed through.
	source: Option<Relative>,
	anchor: Anchor,
	/// The last publish's stamp, in the catalog track's scale. Every later one passes it.
	last: Option<moq_net::Timestamp>,
}

impl Derived {
	/// Register the (empty) derivative catalog on `output`.
	pub(crate) fn new(output: &mut moq_net::broadcast::Producer, source: Option<Relative>) -> Result<Self, Error> {
		Ok(Self {
			audio: crate::audio::Ladder::default(),
			producer: moq_mux::catalog::Producer::new(output, moq_mux::catalog::Config::default())?,
			source,
			anchor: Anchor::default(),
			last: None,
		})
	}

	/// Publish `snapshot` of the source with `rungs`, stamped at the source's own timestamp.
	///
	/// A stamp that does not pass the last publish lands one unit past it, the earliest the change can
	/// still take effect: a source republishing an earlier time, or a ladder move republishing the
	/// snapshot that asked for it. The catalog never rewinds and the change is never dropped.
	pub(crate) fn publish(
		&mut self,
		snapshot: &mut moq_json::Timed<moq_mux::catalog::hang::Catalog>,
		rungs: &[Published],
	) -> Result<(), Error> {
		self.anchor.pin(&mut snapshot.value);
		let at = self.stamp(snapshot.at)?;
		let mut guard = self.producer.modify(at)?;
		populate(&mut guard, &snapshot.value, rungs, self.source.as_ref())?;
		self.audio.publish(&mut guard.audio)?;
		guard.commit()?;
		self.last = Some(at);
		Ok(())
	}

	/// A locally registered still can publish between source updates. Its group is also a
	/// lower bound for the next source stamp, even on a clockless source.
	pub(crate) fn observe(&mut self, output: &moq_net::broadcast::Producer) -> Result<(), Error> {
		let mut track = output.consume().track(hang::Catalog::DEFAULT_NAME)?;
		if let std::task::Poll::Ready(Some(position)) = track.poll_largest(&kio::Waiter::noop()) {
			let scale = hang::Catalog::default_track_info().timescale.expect("timed catalog");
			self.last = Some(moq_net::Timestamp::new(position.group, scale)?);
		}
		Ok(())
	}

	/// Where a change the source stamped `at` lands on the derivative catalog.
	fn stamp(&self, at: moq_net::Timestamp) -> Result<moq_net::Timestamp, Error> {
		let at = match at.scale() {
			Some(_) => at,
			None => moq_net::Timestamp::ZERO,
		};
		// The scale `moq_mux::catalog::Producer` creates the catalog tracks with, so two stamps one
		// unit apart publish as two groups.
		let at = hang::Catalog::default_track_info().rescale(at)?;
		match self.last {
			Some(last) if at.value() <= last.value() => {
				let scale = last
					.scale()
					.ok_or(moq_net::Error::from(moq_net::TimestampError::Untimed))?;
				let next = last
					.value()
					.checked_add(1)
					.ok_or(moq_net::Error::from(moq_net::TimestampError::Overflow))?;
				Ok(moq_net::Timestamp::new(next, scale)?)
			}
			_ => Ok(at),
		}
	}

	/// End the derivative catalog cleanly, once the source ends.
	pub(crate) fn finish(&mut self) -> Result<(), Error> {
		Ok(self.producer.finish()?)
	}
}

/// The source `sync.clock` the derivative first published under, which a later snapshot cannot move.
///
/// Once published, the derivative's catalog refuses a different mapping, and its rungs have already
/// stamped the source's timestamps under the old one. A source that changes its clock mid-stream
/// keeps the derivative on the first one: [`pin`](Self::pin) overwrites the snapshot's, so
/// `populate` never asks the catalog producer to change it.
#[derive(Default)]
struct Anchor {
	/// `Some` once a snapshot was seen; the inner `None` is a source with no clock.
	clock: Option<Option<hang::catalog::Clock>>,
	/// The last changed clock warned about, so a repeating snapshot warns once.
	warned: Option<Option<hang::catalog::Clock>>,
}

impl Anchor {
	/// Pin `snapshot` to the clock the first one carried, which the first call records.
	fn pin(&mut self, snapshot: &mut moq_mux::catalog::hang::Catalog) {
		let anchored = *self.clock.get_or_insert(snapshot.sync.clock);
		// The same mapping in other units is no change, which the catalog producer accepts too.
		// Compared exactly by cross-multiplying, since flooring both to microseconds would pass a
		// sub-microsecond change on to a producer that refuses it.
		let same = match (snapshot.sync.clock, anchored) {
			(None, None) => true,
			(Some(a), Some(b)) => match (a.wall().scale(), b.wall().scale()) {
				(Some(a_scale), Some(b_scale)) => {
					a.wall().value() as u128 * b_scale.as_u64() as u128
						== b.wall().value() as u128 * a_scale.as_u64() as u128
				}
				_ => a == b,
			},
			_ => false,
		};
		if !same {
			if self.warned != Some(snapshot.sync.clock) {
				tracing::warn!(
					?anchored,
					changed = ?snapshot.sync.clock,
					"source sync.clock changed; the derivative keeps the one it published under"
				);
				self.warned = Some(snapshot.sync.clock);
			}
			snapshot.sync.clock = anchored;
		}
	}
}

/// Fill the derivative catalog: rung entries plus, when `source_rel` is set,
/// every source rendition referenced through it (so players fetch those tracks
/// from the source broadcast directly). Called again on each source catalog
/// update, with whatever the ladder resolved to for that snapshot.
fn populate(
	out: &mut moq_mux::catalog::hang::Catalog,
	source: &moq_mux::catalog::hang::Catalog,
	rungs: &[Published],
	source_rel: Option<&Relative>,
) -> Result<(), Error> {
	out.video = Video::default();
	out.audio = hang::catalog::Audio::default();
	// The derivative republishes the child's timeline, so its timestamps only mean something under
	// the child's wall mapping, or none when the child has none. See [`Anchor`] for a change.
	out.sync.clock = source.sync.clock;

	// Display metadata applies to the rungs too (same picture, smaller).
	out.video.display = source.video.display.clone();
	out.video.rotation = source.video.rotation;
	out.video.flip = source.video.flip;

	// Every rung mirrors the source's groups one for one, so it promises the source's join
	// interval, and nothing else measures one for tracks written group by group. An HLS export
	// numbers segments on it, so the rungs share the source's segment numbers. Fixed once set.
	if out.sync.interval.is_none() {
		out.sync.interval = source.sync.interval;
	}

	if let Some(rel) = source_rel {
		for (name, config) in &source.video.renditions {
			if config.broadcast.is_some() {
				// Already a reference into another broadcast; composing relative
				// paths is a follow-up.
				continue;
			}
			let mut config = config.clone();
			config.broadcast = Some(rel.clone());
			out.video.insert(name, config)?;
		}

		for (name, config) in &source.audio.renditions {
			if config.broadcast.is_some() {
				continue;
			}
			let mut config = config.clone();
			config.broadcast = Some(rel.clone());
			if out.audio.insert(name, config).is_err() {
				tracing::warn!(rendition = %name, "duplicate source audio rendition; skipping");
			}
		}
	}

	for published in rungs {
		let name = &published.rung.name;
		// A source keeps its IDs. A ladder names its rungs past them, so only a snapshot that
		// renamed the source after the ladder last resolved lands here, until it resolves again.
		if out.video.renditions.contains_key(name) || out.audio.renditions.contains_key(name) {
			tracing::warn!(rendition = %name, "a source rendition holds a rung's name; leaving the rung out");
			continue;
		}
		out.video.insert(name, published.entry.clone())?;
	}

	Ok(())
}

#[cfg(test)]
mod test;
