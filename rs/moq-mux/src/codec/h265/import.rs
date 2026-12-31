//! H.265 importer.
//!
//! Publishes H.265 frames on a single moq track and resolves the catalog
//! rendition, in either framing: Annex-B with inline VPS/SPS/PPS (always hev1), or
//! length-prefixed NALU with an out-of-band hvcC (hev1 when its first keyframe
//! carries a parameter set in band, hvc1 otherwise). A layered stream
//! (MV-HEVC, SHVC) imports as its base layer: only a base-layer SPS configures the
//! rendition, while every layer's NAL units pass through (VPS is cached but not parsed).
//!
//! The codec config comes from exactly one of two places: an hvcC handed to
//! [`initialize`](Import::initialize), or the SPS the splitter packages into the
//! first Annex-B keyframe. A keyframe
//! that can't be configured is an error; non-keyframes before the first config
//! are written through to the producer, which reports
//! [`MissingKeyframe`](crate::container::MissingKeyframe) for a mid-stream join.
//! Annex-B byte parsing lives in [`Split`](super::Split); this type is a pure frame publisher
//! that whoever owns the split drives via [`decode`](Import::decode).

use bytes::Bytes;

use super::{Error, NalType};
use crate::Result;
use crate::catalog::hang::CatalogExt;
use crate::codec::annexb::NalIterator;
use crate::container::Frame;

/// A pure-publisher importer for H.265, configured from the base layer of a layered stream.
///
/// Build it with [`new`](Self::new), passing the track producer and the
/// [`catalog::Reserved`](crate::catalog::Reserved) it reserves its rendition from, and feed it
/// frames a [`Split`](super::Split) produced via [`decode`](Self::decode). The
/// catalog rendition fills in lazily once the codec config is known (at the first
/// keyframe after an hvcC via [`initialize`](Self::initialize), or the first
/// Annex-B base-layer SPS).
pub struct Import {
	/// The NALU length size for the hvc1 shape, whose codec config is out-of-band (hvcC), so
	/// frame payloads are length-prefixed rather than Annex-B. `None` for Annex-B.
	length_size: Option<usize>,
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>,
	catalog: crate::codec::video::Catalog,
	last_sps: Option<Bytes>,
	/// The hvcC's config, held until the first keyframe says whether the stream also repeats its
	/// parameter sets in band (hev1) or keeps them in the record only (hvc1).
	pending: Option<hang::catalog::VideoConfig>,
}

impl Import {
	/// Publish on an existing track producer, seeding the rendition from `hint` (pass
	/// [`VideoHint::default`](crate::catalog::VideoHint) for none).
	///
	/// A hint carrying a codec publishes the catalog rendition up front (the VPS/SPS/PPS still refine
	/// it in band on the first keyframe).
	pub fn new<E: CatalogExt>(
		track: moq_net::track::Producer,
		reserved: crate::catalog::Reserved<E>,
		hint: crate::catalog::VideoHint,
	) -> crate::Result<Self> {
		// The hint names the container; the writer is built from that same value so the wire
		// cannot disagree with what the rendition advertises.
		let wire = crate::catalog::hang::Wire::try_from(&hint)?;
		let catalog = crate::codec::video::Catalog::new(hint);
		let track = reserved.video(track, wire, None)?;
		let mut import = Self {
			length_size: None,
			track,
			catalog,
			last_sps: None,
			pending: None,
		};
		if let Some(config) = import.catalog.initial_config() {
			import.apply_config(config)?;
		}
		Ok(import)
	}

	/// See [`Catalog::hint_rates`](crate::codec::video::Catalog::hint_rates).
	pub(crate) fn hint_rates(&mut self, framerate: Option<f64>, bitrate: Option<u64>) {
		self.catalog.hint_rates(framerate, bitrate);
	}

	/// Resolve the codec config from the codec's leading bytes.
	///
	/// - **hvcC** (no leading start code): parsed as an `HEVCDecoderConfigurationRecord`,
	///   which resolves the config and is stored as the catalog `description`. Required
	///   for length-prefixed frames. The rendition publishes at the first keyframe, as hev1
	///   when that keyframe carries a parameter set in band and hvc1 otherwise.
	/// - **Annex-B** (leading start code): the first base-layer SPS resolves the config, as hev1.
	///   Optional, since Annex-B also self-initializes from the first keyframe.
	///
	/// Takes a read-only slice: the dispatcher-owned [`Split`](super::Split) is what
	/// consumes the stream (and reads the same hvcC for the NALU length size). The
	/// shape is detected from the leading bytes.
	pub fn initialize(&mut self, buf: &[u8]) -> Result<()> {
		if crate::codec::annexb::is_config_record(buf) {
			self.initialize_hvc1(buf)
		} else {
			self.initialize_hev1(buf)
		}
	}

	fn initialize_hvc1(&mut self, hvcc_bytes: &[u8]) -> Result<()> {
		// Only switch to hvc1 mode once the hvcC actually parses, so a parse failure leaves the
		// importer in hev1 mode where inline-SPS keyframes still self-initialize.
		let config = super::config_from_hvcc(hvcc_bytes)?;
		self.length_size = Some(super::Hvcc::parse(hvcc_bytes)?.length_size);
		// A new record waits for its keyframe; the record already published holds nothing back.
		self.pending = (self.catalog.description() != Some(hvcc_bytes)).then_some(config);
		Ok(())
	}

	/// Resolve the config from the first base-layer SPS in the buffer, if it holds any SPS.
	fn initialize_hev1(&mut self, buf: &[u8]) -> Result<()> {
		let nals = crate::codec::annexb::complete_nals(buf)?;
		if let Some(sps) = super::base_sps(nals.iter().filter(|nal| is_sps(nal)))? {
			self.seed_sps(sps)?;
		}
		Ok(())
	}

	/// Configure from an SPS in a seed buffer. A new one starts a coded sequence, so the last one's
	/// HDR metadata is dropped before the config publishes; the seed's own SEI arrives with its
	/// keyframe through the splitter.
	fn seed_sps(&mut self, sps: &Bytes) -> Result<()> {
		if self.last_sps.as_ref() != Some(sps) {
			self.catalog.hdr(&mut self.track, Default::default(), true)?;
		}
		self.configure_from_sps(sps)?;
		Ok(())
	}

	/// The stable catalog rendition ID. Use [`Self::demand`] for the current MoQ track name.
	pub fn name(&self) -> &str {
		self.track.name()
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	/// The track this importer publishes on, which a decoder identity change replaces with a
	/// newly named one.
	pub fn track(&self) -> &moq_net::track::Producer {
		self.track.track()
	}

	/// Finish the track, flushing the current group.
	///
	/// Returns a [`Hold`](crate::Hold) for a track the catalog does not retain, such as one with no
	/// known end: dropping it releases the track. `None` means the catalog's history keeps the track
	/// until its cutoff, or no rendition was published.
	///
	/// A record no keyframe followed publishes as it stands. A finish that fails drops the track
	/// instead, so it can't be retried.
	pub fn finish(self) -> crate::Result<Option<crate::Hold>> {
		self.finish_at(None)
	}

	/// [`finish`](Self::finish), declaring where the media ends when the source knows.
	///
	/// See [`container::Producer::finish_at`](crate::container::Producer::finish_at) for which `end` is refused.
	pub fn finish_at(mut self, end: Option<moq_net::Timestamp>) -> crate::Result<Option<crate::Hold>> {
		self.publish_pending()?;
		self.track.finish_at(end).map(|finished| finished.hold)
	}

	/// [`finish`](Self::finish) the track in place, for an owner that keeps this importer.
	pub(crate) fn finish_in_place(&mut self) -> crate::Result<()> {
		match self.publish_pending() {
			Ok(()) => self.track.finish_in_place(),
			Err(err) => {
				self.track.fail();
				Err(err)
			}
		}
	}

	pub(crate) fn take_hold(&mut self) -> Option<crate::Hold> {
		self.track.take_hold()
	}

	/// What the track presented so far; see [`container::Producer`](crate::container::Producer).
	pub(crate) fn reach(&self) -> crate::catalog::Reach {
		self.track.reach()
	}

	/// Finish until the end of all that `source` presented, unless the track knows its own.
	pub(crate) fn until(&mut self, source: &crate::catalog::Reach) {
		self.track.until(source);
	}

	/// End the track unless it already ended, dropping a record no keyframe followed, for an owner
	/// replacing this importer with a successor.
	pub(crate) fn end(&mut self) -> crate::Result<()> {
		self.pending = None;
		self.track.end()
	}

	/// Publish a held record as it stands: no keyframe follows to say where the parameter sets live.
	/// It starts a coded sequence, so the last one's in-band HDR metadata goes first.
	fn publish_pending(&mut self) -> crate::Result<()> {
		let Some(config) = self.pending.take() else {
			return Ok(());
		};
		self.catalog.hdr(&mut self.track, Default::default(), true)?;
		self.apply_config(config)
	}

	/// Cut the current group at `end` without finishing the track.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> Result<()> {
		self.track.cut(end)?;
		Ok(())
	}

	/// Mark a break in the timeline by publishing a marker group. To bound the closing
	/// group's final frame first, [`cut(end)`](Self::cut) before this. See
	/// [`Producer::discontinuity`](crate::container::Producer::discontinuity).
	pub fn discontinuity(&mut self) -> Result<()> {
		self.track.discontinuity()?;
		Ok(())
	}

	/// Advertise whether this rendition is being produced, as the catalog's
	/// [`enabled`](hang::catalog::VideoConfig::enabled): a publisher that stops encoding it
	/// disables it, so viewers select another rendition rather than wait for frames.
	pub fn set_enabled(&mut self, enabled: bool) -> Result<()> {
		self.catalog.set_enabled(&mut self.track, enabled)?;
		Ok(())
	}

	/// Note the next frame's timestamp so a catalog edit before writing it takes effect there.
	pub(crate) fn starting(&mut self, at: moq_net::Timestamp) {
		self.track.starting(at);
	}

	/// Report frames the encoder feeding this track skipped. See
	/// [`Producer::report_skipped`](crate::container::Producer::report_skipped).
	pub fn report_skipped(&self, frames: u64) {
		self.track.report_skipped(frames);
	}

	/// Report the target bitrate of the encoder feeding this track. See
	/// [`Producer::report_bitrate`](crate::container::Producer::report_bitrate).
	pub fn report_bitrate(&self, bitrate: moq_net::bandwidth::Rate) {
		self.track.report_bitrate(bitrate);
	}

	/// Record a frame's reorder delay (`PTS - DTS`) so the track's
	/// [`estimate`](crate::container::Producer::estimate) `jitter` reflects the B-frame reorder
	/// depth (the decode buffer a transmuxer/player must hold). It reaches the catalog only when that
	/// [waits for estimates](crate::catalog::Config::with_estimate_wait), else the `jitter` its
	/// config declares stands. The container supplies this since the elementary stream alone carries
	/// no decode time.
	pub fn observe_reorder(&mut self, reorder: std::time::Duration) -> crate::Result<()> {
		self.track.reorder(reorder);
		Ok(())
	}

	/// Resolve the config from an inline SPS, updating the rendition in place on a
	/// change.
	fn configure_from_sps(&mut self, sps_nal: &Bytes) -> Result<()> {
		if self.last_sps.as_ref() == Some(sps_nal) {
			return Ok(());
		}
		let config = super::config_from_sps(sps_nal, true)?;
		// Own just the parameter set: the access unit it was found in is far larger.
		self.last_sps = Some(Bytes::copy_from_slice(sps_nal));
		self.apply_config(config)?;
		Ok(())
	}

	/// Apply a resolved config, minting a track when the decoder identity changes.
	///
	fn apply_config(&mut self, config: hang::catalog::VideoConfig) -> crate::Result<()> {
		self.catalog.publish(&mut self.track, config)
	}

	/// Write split frames to the track, resolving the config from the first
	/// keyframe's inline SPS.
	fn write_frames(&mut self, frames: impl IntoIterator<Item = Frame>) -> Result<()> {
		for frame in frames {
			// A delta between a new record and its keyframe decodes against neither, so it never
			// reaches the open group, whose timestamps it is no part of.
			if self.pending.is_some() && !frame.keyframe {
				return Err(crate::container::MissingKeyframe.into());
			}
			self.configure(&frame)?;

			// A keyframe we still can't configure (no SPS) is undecodable.
			if frame.keyframe && !self.catalog.configured() {
				return Err(Error::MissingSps.into());
			}

			// A pre-keyframe delta has no group to anchor it: the producer returns
			// MissingKeyframe, which the caller (e.g. a TS mid-stream join) skips.
			self.track.write(frame)?;
		}
		Ok(())
	}

	/// Account for a frame its caller drops rather than writes: a keyframe still configures the
	/// rendition. The splitter re-injects the VPS, SPS, and PPS into the next keyframe itself.
	pub(crate) fn dropped(&mut self, frame: &Frame) -> Result<()> {
		self.configure(frame)
	}

	/// Resolve the config and HDR metadata a keyframe carries inline, without publishing it.
	fn configure(&mut self, frame: &Frame) -> Result<()> {
		if !frame.keyframe {
			return Ok(());
		}
		self.track.starting(frame.timestamp);
		let hdr = crate::codec::color::access_unit(&frame.payload, self.length_size, 2, |h| {
			NalType::of(h) == NalType::PREFIX_SEI
		});
		// hvc1 config arrives out-of-band via initialize(); hev1 carries the SPS inline.
		// Scanning an hvc1 payload as Annex-B would misread a length prefix as a start
		// code (a 322-byte NAL prefixes as `00 00 01 42`, an SPS NAL header).
		let sps = match self.length_size {
			Some(_) => None,
			None => find_sps(&frame.payload)?,
		};
		// A new SPS starts a coded sequence whose HDR metadata replaces the last one's. It goes
		// first, so a keyframe that also configures publishes once.
		// So does a new record, held for this keyframe.
		let pending = self.pending.take();
		let sequence = pending.is_some() || sps.as_ref().is_some_and(|sps| self.last_sps.as_ref() != Some(sps));
		self.catalog.hdr(&mut self.track, hdr, sequence)?;
		if let Some(mut config) = pending {
			crate::codec::video::detect_in_band(&mut config, &frame.payload)?;
			self.apply_config(config)?;
		}
		if let Some(sps) = sps {
			self.configure_from_sps(&sps)?;
		}
		Ok(())
	}

	/// Publish split frames, resolving the config from the first keyframe's inline
	/// SPS.
	pub fn decode(&mut self, frames: impl IntoIterator<Item = Frame>) -> Result<()> {
		self.write_frames(frames)
	}
}

/// The catalog config a stream's codec bytes describe, resolved without publishing anything: an
/// `HEVCDecoderConfigurationRecord` (the hvc1 shape) or Annex-B carrying an inline SPS (hev1).
///
/// The H.265 counterpart of [`h264::config`](crate::codec::h264::config).
pub fn config(buf: &[u8]) -> Result<hang::catalog::VideoConfig> {
	if crate::codec::annexb::is_config_record(buf) {
		return Ok(super::config_from_hvcc(buf)?);
	}
	let sps = find_sps(buf)?.ok_or(Error::NotInitialized)?;
	Ok(super::config_from_sps(&sps, true)?)
}

/// Whether a NAL unit header names a parameter set (VPS, SPS, or PPS).
pub(crate) fn is_parameter_set(header: u8) -> bool {
	matches!(NalType::of(header), NalType::VPS | NalType::SPS | NalType::PPS)
}

fn is_sps(nal: &[u8]) -> bool {
	nal.first().is_some_and(|h| NalType::of(*h) == NalType::SPS)
}

/// Find the first base-layer SPS NAL in an Annex-B payload, if it carries any SPS.
fn find_sps(payload: &[u8]) -> super::Result<Option<Bytes>> {
	let mut buf = Bytes::copy_from_slice(payload);
	let mut nals = NalIterator::new(&mut buf);
	let mut sps: Vec<Bytes> = nals
		.by_ref()
		.map_while(|nal| nal.ok())
		.filter(|nal| is_sps(nal))
		.collect();
	sps.extend(nals.flush().ok().flatten().filter(|nal| is_sps(nal)));
	Ok(super::base_sps(&sps)?.cloned())
}

#[cfg(test)]
mod tests {
	use bytes::BytesMut;

	use super::*;
	use crate::codec::h265::{Split, fixtures};

	/// Seeding an Annex-B importer with a new SPS starts a new coded sequence, dropping the last
	/// one's HDR metadata before the new config publishes.
	#[tokio::test(start_paused = true)]
	async fn a_new_seed_sps_drops_stale_hdr_metadata() {
		let annexb = |nals: &[&[u8]]| {
			let mut buf = BytesMut::new();
			for nal in nals {
				buf.extend_from_slice(&[0, 0, 0, 1]);
				buf.extend_from_slice(nal);
			}
			buf
		};
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		let mut split = Split::new();
		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let au = annexb(&[
			fixtures::VPS,
			fixtures::SPS_HDR10,
			fixtures::PPS,
			fixtures::SEI_CONTENT_LIGHT,
			fixtures::SEI_MASTERING,
			idr,
		]);
		let mut frames = split.decode(&au, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		import.decode(frames).unwrap();
		let color = |name: &str| catalog.snapshot().video.renditions[name].color.clone();
		assert!(color("video").unwrap().mastering.is_some());

		// An SPS that signals no colour: nothing is left once the stale metadata goes. It is also a
		// new profile and level, so it publishes a new track.
		import
			.initialize(&annexb(&[fixtures::VPS, fixtures::SPS, fixtures::PPS]))
			.unwrap();
		assert_eq!(import.name(), "video");
		assert_eq!(import.demand().name(), "video/1");
		assert_eq!(color("video"), None);
	}

	/// An HDR10 keyframe publishes its VUI colour and the static HDR metadata its SEI carries.
	#[tokio::test(start_paused = true)]
	async fn hev1_keyframe_publishes_hdr10_color() {
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let mut annexb = BytesMut::new();
		for nal in [
			fixtures::VPS,
			fixtures::SPS_HDR10,
			fixtures::PPS,
			fixtures::SEI_CONTENT_LIGHT,
			fixtures::SEI_MASTERING,
			idr,
		] {
			annexb.extend_from_slice(&[0, 0, 0, 1]);
			annexb.extend_from_slice(nal);
		}

		let mut split = Split::new();
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let mut frames = split.decode(&annexb, pts).expect("split keyframe");
		frames.extend(split.flush(pts).expect("flush keyframe"));
		import.decode(frames).expect("decode keyframe");

		let color = catalog.snapshot().video.renditions["video"]
			.color
			.clone()
			.expect("colour");
		assert_eq!(
			(color.primaries, color.transfer, color.matrix, color.range),
			(Some(9), Some(16), Some(9), Some(hang::catalog::ColorRange::Limited))
		);
		let hdr = crate::codec::color::test::hdr10();
		assert_eq!(
			(color.mastering, color.content_light),
			(hdr.mastering, hdr.content_light)
		);
	}

	fn setup(name: &str) -> (moq_net::track::Producer, crate::catalog::Producer) {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		(track, catalog)
	}

	/// Only an SPS whose HRD fixes the picture rate states it; the VUI tick alone is a ceiling,
	/// left for the catalog estimator to measure.
	#[test]
	fn config_takes_only_a_fixed_framerate() {
		let mut fixed = vec![0, 0, 0, 1];
		fixed.extend_from_slice(fixtures::SPS_PYRAMID);
		assert_eq!(config(&fixed).unwrap().framerate, Some(25.0));

		let mut ceiling = vec![0, 0, 0, 1];
		ceiling.extend_from_slice(fixtures::SPS);
		assert_eq!(config(&ceiling).unwrap().framerate, None);
	}

	/// The SPS's reorder depth at its highest sub-layer becomes the catalog's declaration.
	#[test]
	fn config_declares_the_sps_reorder_depth() {
		let mut pyramid = vec![0, 0, 0, 1];
		pyramid.extend_from_slice(fixtures::SPS_PYRAMID);
		assert_eq!(config(&pyramid).unwrap().reorder, Some(2));
		assert_eq!(
			config(&pyramid).unwrap().jitter,
			Some(std::time::Duration::from_millis(80))
		);
	}

	/// The SPS's HRD at its highest sub-layer caps the bitrate, in band and in an hvcC.
	#[test]
	fn config_declares_the_sps_hrd_bitrate() {
		let expected = super::super::sps_hrd(fixtures::SPS_PYRAMID).unwrap().bit_rate;
		let mut pyramid = vec![0, 0, 0, 1];
		pyramid.extend_from_slice(fixtures::SPS_PYRAMID);
		assert_eq!(config(&pyramid).unwrap().bitrate, Some(expected));

		let mut plain = vec![0, 0, 0, 1];
		plain.extend_from_slice(fixtures::SPS);
		assert_eq!(config(&plain).unwrap().bitrate, None);
	}

	/// Square samples carry no display aspect, so the picture is shown at its own size.
	#[test]
	fn square_samples_carry_no_display_aspect() {
		let mut nvenc = vec![0, 0, 0, 1];
		nvenc.extend_from_slice(fixtures::SPS_NVENC);
		let config = config(&nvenc).unwrap();
		assert_eq!((config.coded_width, config.coded_height), (Some(1280), Some(720)));
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(None, None)
		);
	}

	/// Non-square samples resolve to the whole picture's aspect: 1440x1080 at 4:3 is shown 16:9.
	#[test]
	fn anamorphic_samples_resolve_to_the_picture_aspect() {
		let mut anamorphic = vec![0, 0, 0, 1];
		anamorphic.extend_from_slice(fixtures::SPS_ANAMORPHIC);
		let config = config(&anamorphic).unwrap();
		assert_eq!((config.coded_width, config.coded_height), (Some(1440), Some(1080)));
		assert_eq!(
			(config.display_aspect_width, config.display_aspect_height),
			(Some(16), Some(9))
		);
	}

	#[test]
	fn hvcc_resolves_display_aspect() {
		for (sps, expected) in [
			(fixtures::SPS_NVENC, (None, None)),
			(fixtures::SPS_ANAMORPHIC, (Some(16), Some(9))),
		] {
			let hvcc = super::super::build_hvcc(
				&[Bytes::from_static(fixtures::VPS)],
				&[Bytes::from_static(sps)],
				&[Bytes::from_static(fixtures::PPS)],
			)
			.unwrap();
			let config = config(&hvcc).unwrap();
			assert_eq!((config.display_aspect_width, config.display_aspect_height), expected);
		}
	}

	/// An hvcC initializer resolves a config with the hvcC stored as `description`.
	/// The hvc1 analogue of the avcC test in [`crate::codec::h264`]'s importer.
	#[tokio::test(start_paused = true)]
	async fn initialize_hvcc_lands_in_catalog() {
		let hvcc = fixtures::hvcc();

		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		// initialize() must not consume the buffer (the dispatcher reads the same
		// hvcC for the NALU length size).
		let buf = BytesMut::from(hvcc.as_ref());
		import.initialize(&buf).expect("initialize hvcC");
		assert_eq!(buf.len(), hvcc.len(), "initialize must not consume the buffer");
		assert!(
			catalog.snapshot().video.renditions.is_empty(),
			"the first keyframe decides where the parameter sets live"
		);
		import.decode([idr_frame(&[])]).unwrap();

		let snapshot = catalog.snapshot();
		let cfg = snapshot.video.renditions.get("video").expect("rendition");
		let hang::catalog::VideoCodec::H265(h265) = &cfg.codec else {
			panic!("expected H.265 codec")
		};
		assert!(!h265.in_band, "parameter sets only in the hvcC land as hvc1");
		assert_eq!(cfg.coded_width, Some(1280));
		assert_eq!(cfg.coded_height, Some(720));
		assert_eq!(cfg.description.as_deref(), Some(hvcc.as_ref()));
	}

	/// A length-prefixed IDR access unit, behind `params` (VPS, SPS, PPS NAL units) if any.
	fn idr_frame(params: &[&[u8]]) -> Frame {
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let mut au = Vec::new();
		for nal in params.iter().chain([&idr]) {
			au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			au.extend_from_slice(nal);
		}
		crate::codec::h265::hvc1_frame(au, 4, moq_net::Timestamp::from_micros(0).unwrap()).unwrap()
	}

	/// An hvcC stream whose keyframes carry any parameter set in band lands as hev1, a VPS alone
	/// included, or a PPS the record omits; the record still frames it.
	#[tokio::test(start_paused = true)]
	async fn hvcc_with_in_band_parameter_sets_lands_as_hev1() {
		let full = fixtures::hvcc();
		let no_pps = super::super::build_hvcc(
			&[Bytes::from_static(fixtures::VPS)],
			&[Bytes::from_static(fixtures::SPS)],
			&[],
		)
		.unwrap();
		for (hvcc, in_band) in [
			(full.clone(), &[fixtures::VPS, fixtures::SPS, fixtures::PPS][..]),
			(full, &[fixtures::VPS][..]),
			(no_pps, &[fixtures::PPS][..]),
		] {
			let (track, catalog) = setup("video");
			let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
			import.initialize(&hvcc).unwrap();
			import.decode([idr_frame(in_band)]).unwrap();

			let snapshot = catalog.snapshot();
			let cfg = &snapshot.video.renditions["video"];
			assert_eq!(
				cfg.codec.to_string().get(..4),
				Some("hev1"),
				"{} in band",
				in_band.len()
			);
			assert_eq!(cfg.description.as_deref(), Some(hvcc.as_ref()));
		}
	}

	/// An hvc1 payload is never scanned for an inline SPS. A NAL of exactly 322 bytes
	/// carries the 4-byte length prefix `00 00 01 42`, which the Annex-B scanner reads
	/// as a 3-byte start code followed by an SPS NAL header (0x42 is type 33), so
	/// scanning would fail the parse and reject a perfectly valid keyframe.
	#[tokio::test(start_paused = true)]
	async fn hvc1_length_prefix_is_not_scanned_as_annexb() {
		let hvcc = fixtures::hvcc();
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		import.initialize(&hvcc).expect("initialize hvcC");

		let mut nal = vec![0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		nal.resize(322, 0x80);
		let mut au = Vec::new();
		au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
		au.extend_from_slice(&nal);
		assert_eq!(
			&au[..4],
			&[0, 0, 1, 0x42],
			"the length prefix must look like a start code"
		);

		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let frame = crate::codec::h265::hvc1_frame(&au, 4, pts).unwrap();
		assert!(frame.keyframe);
		import.decode([frame]).expect("hvc1 keyframe");

		// The out-of-band config survives: a scan would have overwritten it with in_band=true.
		let snapshot = catalog.snapshot();
		let cfg = snapshot.video.renditions.get("video").expect("rendition");
		let hang::catalog::VideoCodec::H265(h265) = &cfg.codec else {
			panic!("expected H.265 codec")
		};
		assert!(!h265.in_band);
		assert_eq!(cfg.description.as_deref(), Some(hvcc.as_ref()));
	}

	/// A hev1 stream self-initializes: the config is resolved from the SPS the
	/// splitter packages into the first keyframe.
	#[tokio::test(start_paused = true)]
	async fn hev1_self_initializes_from_first_keyframe() {
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let mut annexb = BytesMut::new();
		for nal in [fixtures::VPS, fixtures::SPS, fixtures::PPS, idr] {
			annexb.extend_from_slice(&[0, 0, 0, 1]);
			annexb.extend_from_slice(nal);
		}

		let mut split = Split::new();
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		assert!(
			catalog.snapshot().video.renditions.is_empty(),
			"no config before any frame"
		);

		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let mut frames = split.decode(&annexb, pts).expect("split keyframe");
		frames.extend(split.flush(pts).expect("flush keyframe"));
		import.decode(frames).expect("decode keyframe");

		let snapshot = catalog.snapshot();
		let cfg = snapshot.video.renditions.get("video").expect("rendition");
		let hang::catalog::VideoCodec::H265(h265) = &cfg.codec else {
			panic!("expected H.265 codec")
		};
		assert!(h265.in_band, "hev1 source should land as in_band=true");
		assert!(cfg.description.is_none(), "hev1 has no out-of-band description");
		assert_eq!(cfg.coded_width, Some(1280));
		assert_eq!(cfg.coded_height, Some(720));
	}

	/// A layered stream configures from its base layer's SPS wherever it lists the enhancement
	/// layer's first: an hvcC, an hev1 init, or a keyframe. One whose only SPS is an enhancement
	/// layer's is refused.
	#[tokio::test(start_paused = true)]
	async fn layered_stream_configures_from_the_base_layer() {
		let annexb = |nals: &[&[u8]]| {
			let mut buf = BytesMut::new();
			for nal in nals {
				buf.extend_from_slice(&[0, 0, 0, 1]);
				buf.extend_from_slice(nal);
			}
			buf
		};
		let idr: &[u8] = &[0x26, 0x01, 0x80, 0xaa]; // IdrWRadl (19)
		let size = |catalog: &crate::catalog::Producer| {
			let snapshot = catalog.snapshot();
			let config = &snapshot.video.renditions["video"];
			(config.coded_width, config.coded_height)
		};
		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let layered: &[&[u8]] = &[
			fixtures::VPS,
			fixtures::MV_SPS_LAYER1,
			fixtures::MV_SPS,
			fixtures::PPS,
			fixtures::MV_PPS_LAYER1,
		];

		let hvcc = super::super::build_hvcc(
			&[Bytes::from_static(fixtures::VPS)],
			&[
				Bytes::from_static(fixtures::MV_SPS_LAYER1),
				Bytes::from_static(fixtures::MV_SPS),
			],
			&[Bytes::from_static(fixtures::PPS)],
		)
		.unwrap();
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		import.initialize(&hvcc).unwrap();
		import.decode([idr_frame(&[])]).unwrap();
		assert_eq!(size(&catalog), (Some(128), Some(64)));

		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		import.initialize(&annexb(layered)).unwrap();
		assert_eq!(size(&catalog), (Some(128), Some(64)));
		assert_eq!(
			config(&annexb(layered)).unwrap().coded_width,
			Some(128),
			"config() reads the base layer too"
		);

		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		let mut split = Split::new();
		let mut frames = split.decode(&annexb(&[layered, &[idr]].concat()), pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		import.decode(frames).unwrap();
		assert_eq!(size(&catalog), (Some(128), Some(64)));

		// A later keyframe redefining only the enhancement layer keeps the base layer's config.
		let update = annexb(&[fixtures::MV_SPS_LAYER1, fixtures::MV_PPS_LAYER1, idr]);
		let mut frames = split.decode(&update, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		import.decode(frames).unwrap();
		assert_eq!(size(&catalog), (Some(128), Some(64)));

		let enhancement = annexb(&[fixtures::VPS, fixtures::MV_SPS_LAYER1, fixtures::MV_PPS_LAYER1, idr]);
		let (track, catalog) = setup("video");
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		let err = import.initialize(&enhancement).unwrap_err();
		assert!(matches!(err, crate::Error::H265(Error::NoBaseLayerSps)), "{err:?}");
		let mut split = Split::new();
		let mut frames = split.decode(&enhancement, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		let err = import.decode(frames).unwrap_err();
		assert!(matches!(err, crate::Error::H265(Error::NoBaseLayerSps)), "{err:?}");
	}
}
