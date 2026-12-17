//! Derivative catalog construction: pick the source rendition, size the ladder
//! against it, and fill the output catalog with rung + passthrough entries.

use hang::catalog::{AV1, Container, Video, VideoCodec, VideoConfig};
use moq_net::path::Relative;
use moq_video::decode::Codec;

use crate::{Deinterlace, Error, Ladder};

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
	/// The source's frame rate, as declared or measured, which the catalog entry advertises.
	pub framerate: Option<moq_video::FrameRate>,
}

impl Resolved {
	/// Whether `other` encodes exactly this picture, whatever it is named.
	///
	/// Compares the rate the encoder runs at rather than the advertised one: learning that a source
	/// runs at the rate an unknown one was already encoded at changes the catalog entry, not the
	/// track, so the rung keeps its name, encoder, and meter.
	pub fn same_shape(&self, other: &Self) -> bool {
		self.short_side == other.short_side
			&& self.size == other.size
			&& self.bitrate == other.bitrate
			&& self.encode_rate() == other.encode_rate()
	}

	/// The frame rate the rung's encoder runs at: the source's, or 30 fps when it is unknown.
	/// Shared by the probe, the serving encoder, and [`Self::same_shape`].
	pub fn encode_rate(&self) -> moq_video::FrameRate {
		self.framerate.unwrap_or(moq_video::FrameRate::new(30, 1).unwrap())
	}

	/// Advertise this rung's frame rate on `entry`, which may have been probed or carried from an
	/// incarnation that did not know it yet.
	pub fn advertise(&self, entry: &mut VideoConfig) {
		entry.framerate = self.framerate.map(moq_video::FrameRate::as_f64);
	}
}

/// The track names a ladder has handed out, so it never hands one out twice.
///
/// A name always means the same content, so a rung re-resolved under a new
/// picture is published under a name the ladder has never used, rather than
/// reusing the one it just retired: a relay may still cache that name's groups.
#[derive(Default)]
pub(crate) struct Names {
	/// The revision last issued per configured short side. The first is the bare
	/// `video/360p`, so a suffix only ever appears on a rung that was resolved
	/// again.
	revisions: std::collections::HashMap<u32, u32>,
}

impl Names {
	/// A name for a fresh incarnation of the short-side `size`.
	pub fn mint(&mut self, size: u32) -> String {
		let revision = self.revisions.entry(size).and_modify(|r| *r += 1).or_insert(1);
		match *revision {
			1 => format!("video/{size}p"),
			revision => format!("video/{size}p.{revision}"),
		}
	}
}

/// A resolved rung together with the catalog entry advertising it.
///
/// The two are built and replaced as a unit, so an entry can never describe a
/// geometry the rung no longer encodes.
#[derive(Clone, Debug)]
pub(crate) struct Published {
	pub rung: Resolved,
	pub entry: VideoConfig,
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
	// Best first. A rendition without dimensions ranks after every one with them:
	// it can't be chosen yet, but it can still keep the transcoder waiting.
	// A disabled rendition ranks last, so it is the source only when nothing enabled is,
	// and the rungs inherit `enabled: false` rather than the ladder vanishing.
	let mut refused = None;
	for (name, config, codec) in candidates(video) {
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
	match (kept, choose_source(video, decoders).await) {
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
fn codec(config: &VideoConfig) -> Option<Codec> {
	match &config.codec {
		VideoCodec::H264(_) => Some(Codec::H264),
		VideoCodec::H265(_) => Some(Codec::H265),
		VideoCodec::AV1(av1) if is_supported_av1(av1) => Some(Codec::Av1),
		_ => None,
	}
}

fn is_supported_av1(av1: &AV1) -> bool {
	av1.bit_depth == 8 && !av1.mono_chrome && av1.chroma_subsampling_x && av1.chroma_subsampling_y
}

/// Resolve the configured rungs against the source: derive geometry from the
/// source aspect ratio and drop any rung larger than the source, at or above its
/// known bitrate, or at its resolution with its bitrate unknown. A progressive
/// replacement at source resolution is useful regardless of bitrate.
///
/// The names are placeholders: [`Names`] decides whether a rung keeps the name
/// its predecessor was serving or takes a fresh one.
pub(crate) fn resolve_rungs(
	ladder: &Ladder,
	deinterlace: Deinterlace,
	source_name: &str,
	source: &VideoConfig,
) -> Result<Vec<Resolved>, Error> {
	let Some((source_width, source_height)) = dimensions(source) else {
		return Err(Error::SourceDimensions(source_name.to_string()));
	};
	let framerate = source.framerate.map(moq_video::FrameRate::from_f64).transpose()?;

	let mut resolved: Vec<Resolved> = Vec::new();
	for rung in ladder.rungs() {
		let side = u64::from(rung.short_side);
		let source_side = source_width.min(source_height);
		if side > source_side {
			continue;
		}
		let progressive = side == source_side
			&& (deinterlace == Deinterlace::Always || (source.interlaced && deinterlace == Deinterlace::Auto));
		if !progressive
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
		resolved.push(Resolved {
			name: format!("video/{}p", rung.short_side),
			short_side: rung.short_side,
			size: moq_video::Size::new(width as u32, height as u32),
			bitrate: rung.bitrate,
			framerate,
		});
	}
	Ok(resolved)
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
	let mut config = transcode.encoder(rung.size, rung.encode_rate());
	config.bitrate = Some(rung.bitrate);

	// The probe opens a session like any rung encoder, on the one the budget keeps for probes.
	let session = transcode.sessions.probe().await;
	let (entry, _session) = crate::config::opening(session, async move { config.probe().await }).await;
	let mut entry = entry?;
	rung.advertise(&mut entry);
	// A property of the source rather than the ladder: every rung shows the same picture.
	entry.optimize_for_latency = source.optimize_for_latency;
	Ok(entry)
}

/// Rungs are enabled exactly when the rendition the pipeline decodes is: a disabled source sends
/// no frames, so neither can its rungs. They share its preference too, so a viewer that prefers
/// the source can still step down the ladder within the same tier.
pub(crate) fn inherit(rungs: &mut [Published], source: &VideoConfig) {
	for published in rungs {
		published.entry.enabled = source.enabled;
		published.entry.preference = source.preference;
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
	producer: moq_mux::catalog::Producer,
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
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
				let next = last
					.value()
					.checked_add(1)
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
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

	for published in rungs {
		out.video.insert(&published.rung.name, published.entry.clone())?;
	}

	// Every rung mirrors the source's groups one for one, so it promises the source's join
	// interval, and nothing else measures one for tracks written group by group. An HLS export
	// numbers segments on it, so the rungs share the source's segment numbers. Fixed once set.
	if out.sync.interval.is_none() {
		out.sync.interval = source.sync.interval;
	}

	let Some(rel) = source_rel else {
		return Ok(());
	};

	for (name, config) in &source.video.renditions {
		if config.broadcast.is_some() {
			// Already a reference into another broadcast; composing relative
			// paths is a follow-up.
			continue;
		}
		let mut config = config.clone();
		config.broadcast = Some(rel.clone());
		if out.video.insert(name, config).is_err() {
			tracing::warn!(rendition = %name, "source video rendition collides with a rung name; skipping");
		}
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

	Ok(())
}

#[cfg(test)]
mod tests {
	use hang::catalog::H264;

	use super::*;
	use crate::Rung;

	fn source(width: u32, height: u32, bitrate: Option<u64>) -> VideoConfig {
		let mut config = VideoConfig::new(H264 {
			in_band: true,
			profile: 0x64,
			constraints: 0,
			level: 40,
		});
		config.coded_width = Some(width);
		config.coded_height = Some(height);
		config.bitrate = bitrate;
		config.framerate = Some(30.0);
		config
	}

	#[test]
	fn rungs_inherit_a_disabled_source() {
		let mut source_catalog = moq_mux::catalog::hang::Catalog::default();
		let mut src = source(1280, 720, Some(2_500_000));
		src.enabled = false;
		source_catalog.video.insert("video", src).unwrap();

		let mut published = [Published {
			rung: Resolved {
				name: "video/360p".into(),
				short_side: 360,
				size: moq_video::Size::new(640, 360),
				bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
				framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
			},
			entry: source(640, 360, Some(600_000)),
		}];

		inherit(&mut published, &source_catalog.video.renditions["video"]);
		let mut out = moq_mux::catalog::hang::Catalog::default();
		populate(&mut out, &source_catalog, &published, None).unwrap();
		assert!(!out.video.renditions["video/360p"].enabled);

		// Following an enabled input re-enables the rungs.
		let healthy = source(1920, 1080, Some(5_000_000));
		source_catalog.video.insert("healthy", healthy.clone()).unwrap();
		inherit(&mut published, &healthy);
		populate(&mut out, &source_catalog, &published, None).unwrap();
		assert!(out.video.renditions["video/360p"].enabled);
	}

	#[test]
	fn rungs_inherit_the_source_preference() {
		let mut source_catalog = moq_mux::catalog::hang::Catalog::default();
		let mut src = source(1280, 720, Some(2_500_000));
		src.preference = 1;
		source_catalog.video.insert("video", src).unwrap();

		let mut published = [Published {
			rung: Resolved {
				name: "video/360p".into(),
				short_side: 360,
				size: moq_video::Size::new(640, 360),
				bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
				framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
			},
			entry: source(640, 360, Some(600_000)),
		}];

		inherit(&mut published, &source_catalog.video.renditions["video"]);
		let mut out = moq_mux::catalog::hang::Catalog::default();
		populate(&mut out, &source_catalog, &published, None).unwrap();
		assert_eq!(out.video.renditions["video/360p"].preference, 1);

		// A source catalog edit that only re-ranks the source carries over to the rungs.
		source_catalog.video.renditions.get_mut("video").unwrap().preference = -1;
		inherit(&mut published, &source_catalog.video.renditions["video"]);
		populate(&mut out, &source_catalog, &published, None).unwrap();
		assert_eq!(out.video.renditions["video/360p"].preference, -1);
	}

	#[test]
	fn rungs_never_upscale() {
		let rungs = crate::Config::default().ladder;
		let resolved = resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, Some(3_000_000))).unwrap();
		let names: Vec<_> = resolved.iter().map(|r| r.name.as_str()).collect();
		// A 480p source keeps only the strictly-lower rungs: the 480p rung is
		// admitted only because its bitrate (2.3M) undercuts the source (3M).
		assert_eq!(names, ["video/240p", "video/360p", "video/480p"]);
	}

	#[test]
	fn fractional_and_unknown_source_rates_stay_explicit() {
		let ladder = crate::Config::default().ladder;
		let mut fractional = source(1280, 720, Some(2_500_000));
		fractional.framerate = Some(30_000.0 / 1_001.0);
		let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &fractional).unwrap();
		assert_eq!(
			resolved[0].framerate,
			Some(moq_video::FrameRate::new(30_000, 1_001).unwrap())
		);

		fractional.framerate = None;
		let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &fractional).unwrap();
		assert_eq!(resolved[0].framerate, None);
	}

	#[test]
	fn filtering_preserves_order_across_source_changes() {
		let ladder = Ladder::new([
			Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
			Rung::new(241, moq_net::bandwidth::Rate::from_bps(350_000)),
			Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000)),
			Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
		])
		.unwrap();
		for (picture, expected) in [
			(source(1920, 1080, None), vec![240, 360, 480, 720]),
			(source(1280, 720, Some(1_000_000)), vec![240, 360]),
			(source(320, 180, None), vec![]),
			(source(1920, 1080, Some(6_000_000)), vec![240, 360, 480, 720]),
		] {
			let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &picture).unwrap();
			assert_eq!(
				resolved.iter().map(|rung| rung.short_side).collect::<Vec<_>>(),
				expected
			);
			assert!(resolved.windows(2).all(|pair| pair[0].bitrate < pair[1].bitrate));
		}
	}

	#[test]
	fn same_short_side_needs_lower_bitrate() {
		let rungs = Ladder::new([Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000))]).unwrap();
		// Unknown source bitrate: a same-short-side rung can't prove it's below.
		assert!(
			resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, None))
				.unwrap()
				.is_empty()
		);
		// Source bitrate below the rung: dropped too.
		assert!(
			resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, Some(1_000_000)))
				.unwrap()
				.is_empty()
		);
	}

	#[test]
	fn rung_geometry_follows_source_aspect() {
		let resolved = resolve_rungs(
			&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
			Deinterlace::Auto,
			"video",
			&source(1920, 1080, Some(6_000_000)),
		)
		.unwrap();
		assert_eq!(resolved.len(), 1);
		assert_eq!(resolved[0].size, moq_video::Size::new(640, 360));

		// Vertical video keeps the same pixel count and bitrate as a rotated landscape frame.
		let resolved = resolve_rungs(
			&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
			Deinterlace::Auto,
			"video",
			&source(1080, 1920, Some(6_000_000)),
		)
		.unwrap();
		assert_eq!(resolved[0].size, moq_video::Size::new(360, 640));
	}

	#[test]
	fn portrait_ladders_use_the_coded_short_side_and_keep_rotation() {
		let ladder = Ladder::new([
			Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
			Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		])
		.unwrap();
		for (width, height, rotation, expected) in [
			(1080, 1920, None, [(360, 640), (720, 1280)]),
			(1920, 1080, Some(90.0), [(640, 360), (1280, 720)]),
		] {
			let input = source(width, height, Some(6_000_000));
			let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
			let sizes: Vec<_> = resolved
				.iter()
				.map(|rung| (rung.size.width, rung.size.height))
				.collect();
			assert_eq!(sizes, expected);
			let mut catalog = moq_mux::catalog::hang::Catalog::default();
			catalog.video.rotation = rotation;
			let published: Vec<_> = resolved
				.into_iter()
				.map(|rung| Published {
					entry: source(rung.size.width, rung.size.height, Some(rung.bitrate.as_bps())),
					rung,
				})
				.collect();
			let mut output = moq_mux::catalog::hang::Catalog::default();
			populate(&mut output, &catalog, &published, None).unwrap();
			assert_eq!(output.video.rotation, rotation);
			assert_eq!(output.video.renditions.len(), 2);
		}
		// A narrow portrait cannot admit a rung wider than its coded short side.
		assert!(
			resolve_rungs(&ladder, Deinterlace::Auto, "video", &source(320, 1080, None))
				.unwrap()
				.is_empty()
		);
	}

	/// A publisher that advertises its codec before opening its camera has no dimensions yet, and
	/// `run` keeps waiting for a snapshot it can use. Choosing that rendition instead would fail on
	/// geometry and terminate the transcode before any rung could create the demand that opens the
	/// camera in the first place.
	/// Every codec the tests build a rendition in.
	fn decodes_all() -> Decoders {
		Decoders::assume(&[Codec::H264, Codec::H265, Codec::Av1])
	}

	/// An H.265 rendition at `width`x`height`.
	fn hevc(width: u32, height: u32) -> VideoConfig {
		let mut config = VideoConfig::new(hang::catalog::H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 120,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		config.coded_width = Some(width);
		config.coded_height = Some(height);
		config
	}

	#[tokio::test]
	async fn dimensionless_rendition_is_not_a_source_yet() {
		let mut provisional = source(0, 0, None);
		provisional.coded_width = None;
		provisional.coded_height = None;

		let mut video = Video::default();
		video.renditions.insert("video".to_string(), provisional.clone());
		assert!(matches!(
			choose_source(&video, &mut decodes_all()).await,
			Err(Error::NoSource)
		));

		// The keyframe fills the geometry in, and the same rendition becomes usable.
		video.renditions.insert("video".to_string(), source(1920, 1080, None));
		let (name, chosen) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "video");
		assert_eq!(chosen.coded_width, Some(1920));
	}

	#[test]
	fn source_needs_dimensions() {
		let mut config = source(0, 0, Some(1_000_000));
		config.coded_width = None;
		config.coded_height = None;
		assert!(matches!(
			resolve_rungs(
				&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
				Deinterlace::Auto,
				"video",
				&config
			),
			Err(Error::SourceDimensions(_))
		));
	}

	/// An out-of-band parameter-set change changes what the decoder injects ahead
	/// of every keyframe, even when the codec string and container stay the same.
	#[test]
	fn a_new_description_is_a_new_decode_stream() {
		let mut before = source(1920, 1080, Some(6_000_000));
		let VideoCodec::H264(h264) = &mut before.codec else {
			unreachable!()
		};
		h264.in_band = false;
		before.description = Some(bytes::Bytes::from_static(b"old avcC"));

		let mut after = before.clone();
		after.description = Some(bytes::Bytes::from_static(b"new avcC"));

		assert!(!same_stream(&before, &after));
	}

	/// A rung's entry describes the rung, not the source: the codec string's level and every
	/// dimension come from what this rung will encode, since a player picks between rungs on
	/// exactly those fields before a single frame exists.
	/// A transcode on openh264, so a probe is deterministic and never touches a hardware backend.
	fn software() -> crate::Config {
		crate::Config {
			encoder: crate::Encoder {
				backend: moq_video::encode::Backend::Software,
				..Default::default()
			},
			..Default::default()
		}
	}

	#[tokio::test]
	async fn rung_entry_describes_the_rung() {
		let rung = Resolved {
			name: "video/360p".to_string(),
			short_side: 360,
			size: moq_video::Size::new(640, 360),
			bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
			framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
		};
		let mut source = source(1920, 1080, Some(6_000_000));
		source.optimize_for_latency = Some(true);

		let entry = rung_entry(&rung, &source, &software()).await.unwrap();

		// Read out of the encoder that will serve this rung, so the entry describes the rung rather
		// than the source: a player picks between rungs on exactly these fields, before a single
		// frame of any of them exists.
		let hang::catalog::VideoCodec::H264(h264) = &entry.codec else {
			panic!("expected H.264, got {}", entry.codec)
		};
		assert!(h264.in_band, "an avc3 rung carries its parameter sets in band");
		assert_eq!(entry.coded_width, Some(640));
		assert_eq!(entry.coded_height, Some(360));
		assert_eq!(entry.bitrate, Some(600_000));
		assert_eq!(entry.framerate, Some(30.0));
		// Inherited from the source: latency is a property of the stream, not the ladder.
		assert_eq!(entry.optimize_for_latency, Some(true));
	}

	#[tokio::test]
	async fn an_unknown_rate_stays_unknown_after_probe() {
		let rung = Resolved {
			name: "video/360p".to_string(),
			short_side: 360,
			size: moq_video::Size::new(640, 360),
			bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
			framerate: None,
		};
		let entry = rung_entry(&rung, &source(1920, 1080, Some(6_000_000)), &software())
			.await
			.unwrap();
		assert_eq!(entry.framerate, None);
	}

	/// A name is handed out once and never again: a retired rung's replacement
	/// carries different content, so it needs a name no cache already holds groups
	/// of.
	#[test]
	fn names_are_never_reused() {
		let mut names = Names::default();
		assert_eq!(names.mint(360), "video/360p");
		assert_eq!(names.mint(120), "video/120p");
		assert_eq!(names.mint(360), "video/360p.2");
		assert_eq!(names.mint(360), "video/360p.3");
		assert_eq!(names.mint(120), "video/120p.2");
	}

	/// [`Ladder::yields`] names exactly the rungs a transcode resolves on a host that
	/// decodes everything: the choice of source and every filter on it.
	#[tokio::test]
	async fn yields_what_a_transcode_resolves() {
		let ladder = crate::Config::default().ladder;
		let mut dimensionless = source(1920, 1080, None);
		dimensionless.coded_width = None;
		let mut remote = source(1920, 1080, None);
		remote.broadcast = Some(Relative::new("../other.hang").unwrap());
		let mut vp9 = source(1920, 1080, None);
		vp9.codec = VideoCodec::Unknown("vp09.00.10.08".to_string());
		let mut disabled = source(1920, 1080, None);
		disabled.enabled = false;
		let mut unrated = source(1920, 1080, None);
		unrated.framerate = Some(f64::NAN);
		let capped = ladder.rungs()[2].bitrate.as_bps();

		/// A case's name, its renditions, and the short sides it yields.
		type Case = (&'static str, Vec<(&'static str, VideoConfig)>, Vec<u32>);
		let cases: Vec<Case> = vec![
			(
				"landscape",
				vec![("video", source(1920, 1080, None))],
				vec![240, 360, 480, 720],
			),
			(
				"portrait",
				vec![("video", source(1080, 1920, None))],
				vec![240, 360, 480, 720],
			),
			("narrow portrait", vec![("video", source(320, 1080, None))], vec![240]),
			(
				"equal, unknown rate",
				vec![("video", source(1280, 720, None))],
				vec![240, 360, 480],
			),
			(
				"equal, lower rate",
				vec![("video", source(1280, 720, Some(9_000_000)))],
				vec![240, 360, 480, 720],
			),
			// At the 480p rung's own maximum, which it must undercut.
			(
				"bitrate-capped",
				vec![("video", source(1920, 1080, Some(capped)))],
				vec![240, 360],
			),
			("too small", vec![("video", source(320, 180, None))], vec![]),
			(
				"best first",
				vec![("low", source(640, 360, None)), ("high", source(1920, 1080, None))],
				vec![240, 360, 480, 720],
			),
			("unsized waits", vec![("video", dimensionless.clone())], vec![]),
			(
				"unsized ranks last",
				vec![("low", source(640, 360, None)), ("unsized", dimensionless)],
				vec![240],
			),
			(
				"remote skipped",
				vec![("low", source(640, 360, None)), ("remote", remote)],
				vec![240],
			),
			(
				"unsupported skipped",
				vec![("low", source(640, 360, None)), ("vp9", vp9)],
				vec![240],
			),
			(
				"enabled first",
				vec![("low", source(640, 360, None)), ("off", disabled)],
				vec![240],
			),
			("unusable rate", vec![("video", unrated)], vec![]),
			("empty", vec![], vec![]),
		];
		for (case, renditions, expected) in cases {
			let mut video = Video::default();
			for (name, config) in renditions {
				video.renditions.insert(name.to_string(), config);
			}
			let yielded = ladder.yields(&video);
			let resolved = match choose_source(&video, &mut decodes_all()).await {
				Ok((name, config)) => resolve_rungs(&ladder, Deinterlace::Auto, &name, &config)
					.map(|rungs| rungs.iter().map(|rung| (rung.short_side, rung.bitrate)).collect())
					.unwrap_or_default(),
				Err(_) => Vec::new(),
			};
			let pairs: Vec<_> = yielded.iter().map(|rung| (rung.short_side, rung.bitrate)).collect();
			assert_eq!(pairs, resolved, "{case}");
			let sides: Vec<_> = yielded.iter().map(|rung| rung.short_side).collect();
			assert_eq!(sides, expected, "{case}");
		}
	}

	#[tokio::test]
	async fn chooses_highest_local_rendition() {
		let mut video = Video::default();
		video.insert("low", source(640, 360, None)).unwrap();
		video.insert("high", source(1920, 1080, None)).unwrap();
		let mut remote = source(3840, 2160, None);
		remote.broadcast = Some(Relative::new("./other").unwrap());
		video.insert("remote", remote).unwrap();

		let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "high");
		assert_eq!(config.coded_height, Some(1080));
	}

	#[tokio::test]
	async fn chooses_av1_source() {
		let mut video = Video::default();
		let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
		av1.coded_width = Some(1920);
		av1.coded_height = Some(1080);
		video.insert("av1", av1).unwrap();

		let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "av1");
		assert!(matches!(config.codec, VideoCodec::AV1(_)));
	}

	#[tokio::test]
	async fn skips_unsupported_av1_source() {
		let mut video = Video::default();
		let mut av1 = VideoConfig::new(hang::catalog::AV1 {
			bit_depth: 10,
			..hang::catalog::AV1::default()
		});
		av1.coded_width = Some(3840);
		av1.coded_height = Some(2160);
		video.insert("av1", av1).unwrap();
		video.insert("h264", source(1920, 1080, None)).unwrap();

		let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "h264");
		assert!(matches!(config.codec, VideoCodec::H264(_)));
	}

	/// A software-only host decodes H.264 and nothing else, so a taller H.265
	/// rendition loses to it rather than failing once a rung opens its decoder.
	#[tokio::test]
	async fn skips_a_rendition_this_host_cannot_decode() {
		let mut video = Video::default();
		video.insert("hevc", hevc(1920, 1080)).unwrap();
		video.insert("avc", source(640, 360, None)).unwrap();
		let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
		av1.coded_width = Some(3840);
		av1.coded_height = Some(2160);
		video.insert("av1", av1).unwrap();

		let mut decoders = Decoders::assume(&[Codec::H264]);
		let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
		assert_eq!(name, "avc");

		// Hardware that decodes H.265 keeps the usual pick of the largest it can.
		let (name, _) = choose_source(&video, &mut Decoders::assume(&[Codec::H264, Codec::H265]))
			.await
			.unwrap();
		assert_eq!(name, "hevc");
	}

	/// Nothing on offer decodes here: a refusal carrying why the largest
	/// rendition's decoder refused, rather than waiting on a complete catalog.
	#[tokio::test]
	async fn refuses_when_no_rendition_decodes() {
		let mut video = Video::default();
		video.insert("small", hevc(640, 360)).unwrap();
		video.insert("large", hevc(1920, 1080)).unwrap();

		let mut config = moq_video::decode::Config::new();
		config.backend = moq_video::decode::Backend::Named("missing".to_string());
		match choose_source(&video, &mut Decoders::new(config)).await {
			Err(Error::Video(moq_video::Error::UnknownDecoder { name, codec, .. })) => {
				assert_eq!(name, "missing");
				assert_eq!(codec, Codec::H265);
			}
			other => panic!("expected the decoder's refusal, got {other:?}"),
		}
	}

	/// A probe can fail once and succeed when the refusal path opens the decoder
	/// again. That rendition is the source. Returning `NoSource` would leave
	/// `run` waiting on a catalog a static source never updates, with the stale
	/// refusal still cached.
	#[tokio::test]
	async fn a_reopen_that_succeeds_is_the_source() {
		let mut video = Video::default();
		video.insert("avc", source(640, 360, None)).unwrap();

		// Cached as refused without opening, the shape of a probe that failed once.
		let mut decoders = Decoders::assume(&[]);
		decoders.config.backend = moq_video::decode::Backend::Software;
		let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
		assert_eq!(name, "avc");
		assert!(decoders.probe(Codec::H264, &source(640, 360, None)).await);
	}

	/// A decodable rendition still waiting on its first keyframe will be usable,
	/// so an undecodable one that already knows its picture is no reason to refuse.
	/// A simulcast publisher fills in each rendition's geometry separately.
	#[tokio::test]
	async fn a_pending_decodable_rendition_defers_the_refusal() {
		let mut pending = source(0, 0, None);
		pending.coded_width = None;
		pending.coded_height = None;

		let mut video = Video::default();
		video.insert("hevc", hevc(1920, 1080)).unwrap();
		video.insert("avc", pending).unwrap();

		let mut decoders = Decoders::assume(&[Codec::H264]);
		assert!(matches!(
			choose_source(&video, &mut decoders).await,
			Err(Error::NoSource)
		));

		video.renditions.insert("avc".to_string(), source(640, 360, None));
		let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
		assert_eq!(name, "avc");
	}

	/// The current source stays while it is still decodable, even when a taller
	/// rendition appears, and is replaced once its codec changes to one this host
	/// can't decode.
	#[tokio::test]
	async fn follow_keeps_a_valid_source() {
		let mut video = Video::default();
		video.insert("avc", source(640, 360, None)).unwrap();
		let mut decoders = Decoders::assume(&[Codec::H264]);

		video.insert("tall", source(1920, 1080, None)).unwrap();
		video.insert("hevc", hevc(3840, 2160)).unwrap();
		let (name, _) = follow_source(&video, "avc", &mut decoders).await.unwrap();
		assert_eq!(name, "avc");

		video.renditions.insert("avc".to_string(), hevc(640, 360));
		let (name, _) = follow_source(&video, "avc", &mut decoders).await.unwrap();
		assert_eq!(name, "tall");
	}

	/// A disabled rendition sends no frames, so an enabled one wins even when it ranks lower,
	/// and a disabled one is chosen only when nothing enabled is on offer.
	#[tokio::test]
	async fn chooses_an_enabled_source_first() {
		let mut video = Video::default();
		let mut high = source(1920, 1080, None);
		high.enabled = false;
		video.insert("high", high).unwrap();
		video.insert("low", source(640, 360, None)).unwrap();

		let (name, _) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "low");

		video.renditions.get_mut("low").unwrap().enabled = false;
		let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
		assert_eq!(name, "high");
		assert!(!config.enabled);
	}

	/// A source that is disabled gives way to an enabled rendition, but stays put when every
	/// rendition is disabled, so its rungs inherit `enabled: false` instead of switching.
	#[tokio::test]
	async fn follow_leaves_a_disabled_source_only_for_an_enabled_one() {
		let mut video = Video::default();
		let mut low = source(640, 360, None);
		low.enabled = false;
		video.insert("low", low).unwrap();
		let mut high = source(1920, 1080, None);
		high.enabled = false;
		video.insert("high", high).unwrap();
		let mut decoders = decodes_all();

		let (name, config) = follow_source(&video, "low", &mut decoders).await.unwrap();
		assert_eq!(name, "low");
		assert!(!config.enabled);

		video.renditions.get_mut("high").unwrap().enabled = true;
		let (name, _) = follow_source(&video, "low", &mut decoders).await.unwrap();
		assert_eq!(name, "high");
	}

	/// Probing opens a real decoder, so each codec is opened once per transcoder
	/// rather than once per catalog edit.
	#[tokio::test]
	async fn each_codec_is_probed_once() {
		let mut config = moq_video::decode::Config::new();
		config.backend = moq_video::decode::Backend::Named("missing".to_string());
		let mut decoders = Decoders::new(config);

		// Every catalog edit reshapes the rendition; the H.265 verdict stands.
		for height in [360, 720, 1080] {
			assert!(!decoders.probe(Codec::H265, &hevc(height * 16 / 9, height)).await);
		}
		assert_eq!(decoders.probed, [((Codec::H265, false), false)]);
	}

	/// The ladder transcodes video alone: audio is referenced in the source, with every field kept,
	/// so a player decodes exactly what the source published.
	#[test]
	fn populate_passes_audio_through_untouched() {
		let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.description = Some(
			moq_mux::codec::opus::Config::new(48_000, 2)
				.with_pre_skip(312)
				.encode()
				.unwrap(),
		);
		audio.bitrate = Some(128_000);
		audio.track = Some("1.m4s".to_string());
		audio.jitter = Some(std::time::Duration::from_millis(20));
		child.audio.insert("audio", audio.clone()).unwrap();

		let rel = Relative::new(".").unwrap();
		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		populate(&mut out, &child, &[], Some(&rel)).unwrap();

		let mut expected = audio;
		expected.broadcast = Some(rel);
		assert_eq!(out.audio.renditions.get("audio"), Some(&expected));
		assert_eq!(out.audio.renditions.len(), 1);
	}

	#[test]
	fn populate_preserves_the_child_clock() {
		let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
		child
			.video
			.insert("video", source(1920, 1080, Some(6_000_000)))
			.unwrap();
		let clock = hang::catalog::Clock::new(moq_net::Timestamp::from_micros(1_751_846_400_000_000).unwrap()).unwrap();
		child.sync.clock = Some(clock);

		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		populate(&mut out, &child, &[], None).unwrap();
		assert_eq!(out.sync.clock, Some(clock), "a derivative keeps the child's clock");
	}

	#[test]
	fn populate_mirrors_a_clockless_child() {
		let child = moq_mux::catalog::hang::Catalog::<()>::default();
		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		out.sync.clock = Some(hang::catalog::Clock::new(moq_net::Timestamp::from_micros(1).unwrap()).unwrap());
		populate(&mut out, &child, &[], None).unwrap();
		assert_eq!(out.sync.clock, None, "no clock is invented for a child without one");
	}

	/// A change keeps the source's stamp while it passes the last publish, compared in the catalog
	/// track's milliseconds; one that doesn't lands a unit past it, as does a scale-less key.
	#[test]
	fn derived_stamps_follow_the_source_without_rewinding() {
		let _clock =
			kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
		let mut output = moq_net::broadcast::Info::new().produce();
		let mut derived = Derived::new(&mut output, None).unwrap();
		let mut publish = |at| {
			let mut snapshot = moq_json::Timed::new(moq_mux::catalog::hang::Catalog::<()>::default(), at);
			derived.publish(&mut snapshot, &[]).unwrap();
			derived.last.unwrap()
		};
		let ms = |ms| moq_net::Timestamp::from_millis(ms).unwrap();

		assert_eq!(publish(ms(5)), ms(5));
		assert_eq!(publish(ms(5)), ms(6), "a republished stamp moves past the last");
		assert_eq!(publish(ms(3)), ms(7), "an earlier stamp moves past the last");
		let within = moq_net::Timestamp::from_micros(7_500).unwrap();
		assert_eq!(
			publish(within),
			ms(8),
			"a stamp inside the last millisecond moves past it"
		);
		assert_eq!(publish(ms(20)), ms(20));
		assert_eq!(publish(moq_net::Timestamp::unscaled(30)), ms(21), "a key is no time");
		assert_eq!(publish(ms(30)), ms(30));
	}

	/// The first snapshot's clock, or lack of one, is the one every later snapshot carries.
	#[test]
	fn anchor_holds_the_first_clock() {
		let clock = |micros| Some(hang::catalog::Clock::new(moq_net::Timestamp::from_micros(micros).unwrap()).unwrap());
		let pinned = |anchor: &mut Anchor, to| {
			let mut snapshot = moq_mux::catalog::hang::Catalog::<()>::default();
			snapshot.sync.clock = to;
			anchor.pin(&mut snapshot);
			snapshot.sync.clock
		};

		let mut anchor = Anchor::default();
		assert_eq!(pinned(&mut anchor, clock(1)), clock(1));
		assert_eq!(pinned(&mut anchor, clock(1)), clock(1));
		assert_eq!(pinned(&mut anchor, clock(2)), clock(1));
		assert_eq!(pinned(&mut anchor, None), clock(1));

		// The same mapping in other units is left as the source wrote it.
		let mut anchor = Anchor::default();
		let millis = Some(hang::catalog::Clock::new(moq_net::Timestamp::from_millis(5).unwrap()).unwrap());
		assert_eq!(pinned(&mut anchor, clock(5_000)), clock(5_000));
		assert_eq!(pinned(&mut anchor, millis), millis);
		assert_eq!(pinned(&mut anchor, clock(5_001)), clock(5_000));
		// 5,000.5 microseconds floors to the anchor's microsecond but is a different mapping.
		let nanos = Some(
			hang::catalog::Clock::new(
				moq_net::Timestamp::new(5_000_500, moq_net::Timescale::new(1_000_000_000).unwrap()).unwrap(),
			)
			.unwrap(),
		);
		assert_eq!(pinned(&mut anchor, nanos), clock(5_000));

		let mut anchor = Anchor::default();
		assert_eq!(pinned(&mut anchor, None), None);
		assert_eq!(pinned(&mut anchor, clock(2)), None, "a clockless start stays clockless");
	}

	/// A derivative joins on the source's interval, whether it lists only its rungs or the source's
	/// renditions too, and keeps the first one declared.
	#[test]
	fn populate_carries_the_source_interval() {
		let interval = |secs| Some(std::time::Duration::from_secs(secs));
		let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
		let rel = Relative::new(".").unwrap();

		// The source declares its interval only once it has measured one.
		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		populate(&mut out, &child, &[], None).unwrap();
		assert_eq!(out.sync.interval, None, "nothing to promise yet");

		child.sync.interval = interval(4);
		populate(&mut out, &child, &[], None).unwrap();
		assert_eq!(
			out.sync.interval,
			interval(4),
			"only rungs: they cut where the source does"
		);

		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		populate(&mut out, &child, &[], Some(&rel)).unwrap();
		assert_eq!(out.sync.interval, interval(4));

		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		out.sync.interval = interval(2);
		populate(&mut out, &child, &[], Some(&rel)).unwrap();
		assert_eq!(out.sync.interval, interval(2), "fixed once declared");
	}

	/// A derivative runs on its source's mapping: `populate` writes the source's `sync.clock` through
	/// `modify()`, so the derivative's clock carries that mapping and its data is stamped on it.
	#[tokio::test(start_paused = true)]
	async fn a_derivative_stamps_on_its_source_clock() {
		use std::time::Duration;

		// A minute in, the source's mapping is far from the one a fresh clock would advertise.
		let ago = Duration::from_secs(60);
		let _ = moq_net::clock::Instant::now();
		tokio::time::advance(ago).await;
		let clock = moq_mux::Clock::at(
			moq_net::clock::Instant::now().saturating_sub(ago),
			kio::clock::wall() - ago,
		)
		.unwrap();
		let mut input = moq_net::broadcast::Info::default().produce();
		let source = moq_mux::catalog::Producer::new(
			&mut input,
			moq_mux::catalog::Config::default().with_clock(clock.clone()),
		)
		.unwrap();

		let mut output = moq_net::broadcast::Info::default().produce();
		let mut derived = moq_mux::catalog::Producer::new(&mut output, moq_mux::catalog::Config::default()).unwrap();
		let mut guard = derived.modify(None).unwrap();
		populate(&mut guard, &source.snapshot(), &[], None).unwrap();
		guard.commit().unwrap();
		let adopted = derived.clock();
		assert_eq!(adopted.wall(), clock.wall());

		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let mut status = derived
			.json_snapshot::<u32>(
				output.create_track("status", info).unwrap(),
				moq_mux::json::Config::default(),
			)
			.unwrap();
		let mut subscriber = status.consume();
		tokio::time::advance(Duration::from_secs(3)).await;
		status.update(&1, adopted.now()).unwrap();

		let waiter = kio::Waiter::noop();
		let std::task::Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("the update is published");
		};
		let std::task::Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("the update is published");
		};
		assert_eq!(frame.timestamp.as_millis().unwrap(), adopted.now().as_millis().unwrap());
	}
}

#[cfg(test)]
mod test;
