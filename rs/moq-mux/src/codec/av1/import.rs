//! AV1 importer.
//!
//! Publishes raw AV1 (OBU-framed, inline sequence headers) on a single moq
//! track and resolves the catalog rendition. The codec config comes from the
//! sequence header the splitter packages into the first keyframe (scanned out of
//! the frame here), or from the one in an av1C record's `configOBUs` handed to
//! [`initialize`](Import::initialize). A keyframe that can't be configured is an
//! error; non-keyframes before the first config are written through to the
//! producer, which reports [`MissingKeyframe`](crate::container::MissingKeyframe)
//! for a mid-stream join. OBU byte parsing lives in [`Split`](super::Split); this type is a
//! pure frame publisher that whoever owns the split drives via [`decode`](Import::decode).

use bytes::Bytes;
use scuffle_av1::seq::SequenceHeaderObu;
use scuffle_av1::{ObuHeader, ObuType};

use super::Error;
use super::split::ObuIterator;
use crate::Result;
use crate::catalog::hang::CatalogExt;
use crate::container::Frame;

/// A pure-publisher importer for AV1 with inline sequence headers.
///
/// Build it with [`new`](Self::new), passing the track producer and the
/// [`catalog::Reserved`](crate::catalog::Reserved) it reserves its rendition from, and feed it
/// frames a [`Split`](super::Split) produced via [`decode`](Self::decode). The
/// catalog rendition fills in lazily once the config is known.
pub struct Import {
	track: crate::container::Producer<crate::catalog::hang::Wire, hang::catalog::VideoConfig>,
	catalog: crate::codec::video::Catalog,
	last_seq: Option<Bytes>,
	/// A sequence header only a [`dropped`](Self::dropped) keyframe carried, which the next
	/// keyframe written takes if it carries none, so a subscriber can still decode it.
	owed_seq: bool,
}

impl Import {
	/// Publish on an existing track producer, seeding the rendition from `hint` (pass
	/// [`VideoHint::default`](crate::catalog::VideoHint) for none).
	///
	/// A hint carrying a codec publishes the catalog rendition up front (the sequence header still
	/// refines it in band on the first keyframe).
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
			track,
			catalog,
			last_seq: None,
			owed_seq: false,
		};
		if let Some(config) = import.catalog.initial_config() {
			import.apply_config(config)?;
		}
		Ok(import)
	}

	/// Resolve the codec config from a sequence header / av1C and other metadata.
	///
	/// - **av1C** (leading `0x81` marker): the buffer is parsed as an
	///   AV1CodecConfigurationRecord, whose `configOBUs` sequence header resolves the config.
	/// - **raw OBUs**: any sequence header resolves the config.
	///
	/// Optional, since the importer also self-initializes from the first keyframe.
	/// The buffer is *not* consumed: the dispatcher-owned [`Split`](super::Split)
	/// consumes it (seeding the sequence header so it prefixes the first keyframe).
	pub fn initialize(&mut self, buf: &[u8]) -> Result<()> {
		let data = buf;

		// Only the fixed 4-byte header is read here, so don't gate on a larger size or a short
		// out-of-band record falls through to raw-OBU scanning and leaves the config unset.
		if super::is_av1c(data) {
			self.init_from_av1c(data)?;
			return Ok(());
		}

		// Raw OBUs: resolve the config from any sequence header. A new one starts a coded sequence,
		// so the last one's HDR metadata is dropped before the config publishes.
		if let Some(seq) = find_sequence_header(data) {
			if self.last_seq.as_ref() != Some(&seq) {
				self.catalog.hdr(&mut self.track, Default::default(), true)?;
			}
			self.configure_from_seq(&seq)?;
		}
		Ok(())
	}

	/// Resolve the config from the sequence header in an av1C's `configOBUs`.
	///
	/// The record's own header fields omit the colour the codec string carries, so a config built
	/// from them alone would differ from the stream's first sequence header and force a new track.
	/// A record without one publishes nothing: the first keyframe must carry it to be decodable.
	fn init_from_av1c(&mut self, data: &[u8]) -> crate::Result<()> {
		// configOBUs follow the four header bytes; samples need not repeat what they carry. A new
		// record starts a new coded sequence, whose HDR metadata is what its configOBUs carry.
		let obus = &data[4..];
		let hdr = find_hdr(&Bytes::copy_from_slice(obus));
		self.catalog.hdr(&mut self.track, hdr, true)?;
		if let Some(seq) = find_sequence_header(obus) {
			self.configure_from_seq(&seq)?;
		}
		Ok(())
	}

	/// Minimal config when sequence-header parsing fails, so the stream can still
	/// flow (the catalog just won't carry full codec info).
	fn init_minimal(&mut self) -> crate::Result<()> {
		let config = hang::catalog::VideoConfig::new(hang::catalog::AV1 {
			profile: 0,
			level: 0,
			tier: hang::catalog::Tier::Main,
			bit_depth: 8,
			mono_chrome: false,
			chroma_subsampling_x: true, // 4:2:0
			chroma_subsampling_y: true,
			chroma_sample_position: 0,
			color_primaries: 2,          // Unspecified
			transfer_characteristics: 2, // Unspecified
			matrix_coefficients: 2,      // Unspecified
			full_range: false,
		});
		self.apply_config(config)?;
		Ok(())
	}

	/// Apply a resolved config, minting a track when the decoder identity changes.
	fn apply_config(&mut self, config: hang::catalog::VideoConfig) -> crate::Result<()> {
		self.catalog.publish(&mut self.track, config)
	}

	/// Resolve the config from a sequence-header OBU, falling back to a minimal
	/// config if it fails to parse.
	fn configure_from_seq(&mut self, seq_obu: &Bytes) -> Result<()> {
		if self.last_seq.as_ref() == Some(seq_obu) {
			return Ok(());
		}
		// Own just the sequence header: the temporal unit it was found in is far larger.
		self.last_seq = Some(Bytes::copy_from_slice(seq_obu));

		match parse_sequence_header(seq_obu)? {
			Some(seq_header) => self.apply_config(config_from_sequence(&seq_header))?,
			None if !self.catalog.configured() => {
				tracing::debug!("sequence header parse failed, using minimal config");
				self.init_minimal()?;
			}
			None => {}
		}
		Ok(())
	}

	/// A watch-only handle to this track's subscriber demand.
	pub fn demand(&self) -> moq_net::track::Demand {
		self.track.track().demand()
	}

	pub(crate) fn name(&self) -> &str {
		self.track.name()
	}

	/// The track this importer publishes on, which a decoder identity change replaces with a
	/// newly named one.
	pub fn track(&self) -> &moq_net::track::Producer {
		self.track.track()
	}

	/// Finish the track, flushing the current group, and return the [`Finished`](crate::container::Finished)
	/// track, which keeps it and its catalog rendition published.
	///
	/// A finish that fails drops the track instead, so it can't be retried.
	pub fn finish(
		self,
	) -> crate::Result<crate::container::Finished<crate::catalog::hang::Wire, hang::catalog::VideoConfig>> {
		self.track.finish()
	}

	/// Cut the current group at `end` without finishing the track.
	pub fn cut(&mut self, end: Option<moq_net::Timestamp>) -> Result<()> {
		self.track.cut(end)?;
		Ok(())
	}

	/// Mark a timeline break and restart measurement without lowering advertised values.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.track.discontinuity()
	}

	/// Advertise whether this rendition is being produced, as the catalog's
	/// [`enabled`](hang::catalog::VideoConfig::enabled): a publisher that stops encoding it
	/// disables it, so viewers select another rendition rather than wait for frames.
	pub fn set_enabled(&mut self, enabled: bool) -> Result<()> {
		self.catalog.set_enabled(&mut self.track, enabled)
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

	/// Write split frames to the track, resolving the config from the first
	/// keyframe's inline sequence header.
	fn write_frames(&mut self, frames: impl IntoIterator<Item = Frame>) -> Result<()> {
		for mut frame in frames {
			self.configure(&frame)?;

			// A keyframe we couldn't configure (no sequence header) is undecodable.
			if frame.keyframe && !self.catalog.configured() {
				return Err(Error::MissingSequenceHeader.into());
			}

			if frame.keyframe
				&& std::mem::take(&mut self.owed_seq)
				&& let Some(seq) = &self.last_seq
				&& find_sequence_header(&frame.payload).is_none()
			{
				frame.payload = with_sequence_header(&frame.payload, seq)?;
			}

			// A pre-keyframe delta has no group to anchor it: the producer returns
			// MissingKeyframe, which a caller joining mid-stream skips.
			self.track.write(frame)?;
		}
		Ok(())
	}

	/// Account for a frame its caller drops rather than writes: a keyframe still configures the
	/// rendition, and its sequence header goes out with the next keyframe written.
	pub(crate) fn dropped(&mut self, frame: &Frame) -> Result<()> {
		self.configure(frame)?;
		if frame.keyframe && find_sequence_header(&frame.payload).is_some() {
			self.owed_seq = true;
		}
		Ok(())
	}

	/// Resolve the config and HDR metadata a keyframe carries inline, without publishing it.
	fn configure(&mut self, frame: &Frame) -> Result<()> {
		if !frame.keyframe {
			return Ok(());
		}
		self.track.starting(frame.timestamp);
		let seq = find_sequence_header(&frame.payload);
		// A new sequence header starts a coded sequence whose HDR metadata replaces the last
		// one's. It goes first, so a keyframe that also configures publishes once.
		// The first header after an av1C is the record's own sequence, which sync samples repeat.
		let sequence = seq
			.as_ref()
			.is_some_and(|seq| self.last_seq.as_ref().is_some_and(|last| last != seq));
		self.catalog.hdr(&mut self.track, find_hdr(&frame.payload), sequence)?;
		if let Some(seq) = seq {
			self.configure_from_seq(&seq)?;
		}
		Ok(())
	}

	/// Publish split frames, resolving the config from the first keyframe's inline
	/// sequence header.
	pub fn decode(&mut self, frames: impl IntoIterator<Item = Frame>) -> Result<()> {
		self.write_frames(frames)
	}
}

/// The catalog config a stream's codec bytes describe, resolved without publishing anything: an
/// AV1CodecConfigurationRecord (av1C) or OBUs carrying an inline sequence header.
///
/// The AV1 counterpart of [`h264::config`](crate::codec::h264::config).
pub fn config(buf: &[u8]) -> Result<hang::catalog::VideoConfig> {
	if super::is_av1c(buf) {
		return Ok(super::config_from_av1c(buf)?);
	}
	let obu = find_sequence_header(buf).ok_or(Error::NotInitialized)?;
	let seq_header = parse_sequence_header(&obu)?.ok_or(Error::NotInitialized)?;
	Ok(config_from_sequence(&seq_header))
}

/// The catalog config a parsed sequence header describes, carried inline.
fn config_from_sequence(seq_header: &SequenceHeaderObu) -> hang::catalog::VideoConfig {
	let point = seq_header.operating_points.first();
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::AV1 {
		profile: seq_header.seq_profile,
		level: point.map(|op| op.seq_level_idx).unwrap_or(0),
		tier: match point.is_some_and(|op| op.seq_tier) {
			true => hang::catalog::Tier::High,
			false => hang::catalog::Tier::Main,
		},
		bit_depth: seq_header.color_config.bit_depth as u8,
		mono_chrome: seq_header.color_config.mono_chrome,
		chroma_subsampling_x: seq_header.color_config.subsampling_x,
		chroma_subsampling_y: seq_header.color_config.subsampling_y,
		chroma_sample_position: seq_header.color_config.chroma_sample_position,
		color_primaries: seq_header.color_config.color_primaries,
		transfer_characteristics: seq_header.color_config.transfer_characteristics,
		matrix_coefficients: seq_header.color_config.matrix_coefficients,
		full_range: seq_header.color_config.full_color_range,
	});
	config.coded_width = Some(seq_header.max_frame_width as u32);
	config.coded_height = Some(seq_header.max_frame_height as u32);
	config.color = sequence_color(seq_header);
	config
}

/// `payload` with the sequence header `seq` after its leading temporal delimiter, where a temporal
/// unit carries it.
fn with_sequence_header(payload: &Bytes, seq: &Bytes) -> Result<Bytes> {
	let mut buf = payload.clone();
	let first = ObuIterator::new(&mut buf).next().transpose()?;
	let delimiter = first.filter(|obu| {
		let mut reader = &obu[..];
		ObuHeader::parse(&mut reader).is_ok_and(|header| header.obu_type == ObuType::TemporalDelimiter)
	});
	let at = delimiter.map_or(0, |obu| obu.len());
	let mut out = bytes::BytesMut::with_capacity(payload.len() + seq.len());
	out.extend_from_slice(&payload[..at]);
	out.extend_from_slice(seq);
	out.extend_from_slice(&payload[at..]);
	Ok(out.freeze())
}

fn is_sequence_header(obu: &[u8]) -> bool {
	let mut reader = obu;
	ObuHeader::parse(&mut reader)
		.map(|h| h.obu_type == ObuType::SequenceHeader)
		.unwrap_or(false)
}

fn parse_sequence_header(obu: &[u8]) -> Result<Option<SequenceHeaderObu>> {
	let mut reader = obu;
	let header = ObuHeader::parse(&mut reader)?;
	Ok(validate_timing(reader)
		.and_then(|()| SequenceHeaderObu::parse(header, &mut reader))
		.ok())
}

/// Reject an out-of-range picture interval before scuffle-av1 counts its UVLC zeros in a u8.
fn validate_timing(payload: &[u8]) -> std::io::Result<()> {
	use bitstream_io::BitRead;

	let mut bits = bitstream_io::BitReader::endian(payload, bitstream_io::BigEndian);
	bits.skip(4)?; // seq_profile, still_picture
	if bits.read_bit()? || !bits.read_bit()? {
		return Ok(()); // reduced_still_picture_header or no timing_info
	}
	bits.skip(64)?; // num_units_in_display_tick, time_scale
	if !bits.read_bit()? {
		return Ok(()); // no equal_picture_interval
	}
	// AV1 timing-info semantics: num_ticks_per_picture_minus_1 is at most 2^32 - 2, whose UVLC
	// has 31 leading zeros. Longer prefixes are invalid regardless of the suffix.
	for _ in 0..32 {
		if bits.read_bit()? {
			return Ok(());
		}
	}
	Err(std::io::Error::new(
		std::io::ErrorKind::InvalidData,
		"AV1 picture interval exceeds 2^32 - 2",
	))
}

/// The colour a sequence header's `color_config` signals; its range is always explicit.
fn sequence_color(seq_header: &SequenceHeaderObu) -> Option<hang::catalog::Color> {
	let color = &seq_header.color_config;
	crate::codec::color::cicp(
		color.color_primaries,
		color.transfer_characteristics,
		color.matrix_coefficients,
		Some(color.full_color_range),
	)
}

/// The colour a run of OBUs signals, such as av1C's `configOBUs`: the last sequence header's, if
/// it parses, plus the static HDR metadata OBUs that the AV1 ISOBMFF binding places after it.
pub(crate) fn color(obus: &[u8]) -> Option<hang::catalog::Color> {
	let mut color = find_sequence_header(obus)
		.and_then(|seq| parse_sequence_header(&seq).ok().flatten())
		.and_then(|seq| sequence_color(&seq));
	find_hdr(&Bytes::copy_from_slice(obus)).apply(&mut color);
	color
}

/// Whether `obus`, an av1C's `configOBUs`, hold only what [`color`] reads: at most a sequence
/// header, first, then at most one of each HDR metadata type.
pub(crate) fn config_obus_supported(obus: &[u8]) -> bool {
	let kind = |obu: &[u8]| {
		let mut reader = obu;
		match ObuHeader::parse(&mut reader).ok()?.obu_type {
			ObuType::SequenceHeader => Some(0),
			ObuType::Metadata => crate::codec::color::av1_hdr_type(reader),
			_ => None,
		}
	};
	let mut buf = Bytes::copy_from_slice(obus);
	let mut iter = ObuIterator::new(&mut buf);
	let mut seen = Vec::new();
	for obu in iter.by_ref() {
		match obu.ok().and_then(|obu| kind(&obu)) {
			Some(kind) if !seen.contains(&kind) && (kind != 0 || seen.is_empty()) => seen.push(kind),
			_ => return false,
		}
	}
	// A truncated OBU is left behind.
	matches!(iter.flush(), Ok(None))
}

/// Read encoded dimensions from the last sequence header in a frame.
pub(crate) fn dimensions(payload: &[u8]) -> Result<Option<(u32, u32)>> {
	let Some(sequence) = find_sequence_header(payload) else {
		return Ok(None);
	};
	let Some(sequence) = parse_sequence_header(&sequence)? else {
		return Ok(None);
	};
	Ok(Some((
		sequence.max_frame_width as u32,
		sequence.max_frame_height as u32,
	)))
}

/// The picture size a temporal unit's first frame header declares: its own size when it overrides
/// the sequence maximum, as a resize below unchanged maxima does, else that maximum.
///
/// The sequence header is the unit's last, else the last in `config_obus` (an av1C's). `None` when
/// neither has one, or for a shown existing frame or an inter frame, whose size comes from a
/// reference frame.
pub(crate) fn frame_size(payload: &[u8], config_obus: &[u8]) -> Result<Option<(u32, u32)>> {
	let Some(obu) = find_sequence_header(payload).or_else(|| find_sequence_header(config_obus)) else {
		return Ok(None);
	};
	let (Some(sequence), Some(bits)) = (parse_sequence_header(&obu)?, frame_size_bits(&obu)) else {
		return Ok(None);
	};
	let mut buf = Bytes::copy_from_slice(payload);
	let mut obus = ObuIterator::new(&mut buf);
	let mut frames = obus.by_ref().map_while(|obu| obu.ok()).collect::<Vec<_>>();
	frames.extend(obus.flush().ok().flatten());
	for obu in frames {
		let mut reader = &obu[..];
		let header = ObuHeader::parse(&mut reader)?;
		if matches!(header.obu_type, ObuType::Frame | ObuType::FrameHeader) {
			return Ok(frame_header_size(&sequence, bits, header, reader));
		}
	}
	Ok(None)
}

/// The bit widths of a sequence header's `max_frame_width_minus_1` and `max_frame_height_minus_1`,
/// which a frame header's own size uses and [`SequenceHeaderObu`] drops.
fn frame_size_bits(obu: &[u8]) -> Option<(u32, u32)> {
	use bitstream_io::BitRead;

	let mut reader = obu;
	ObuHeader::parse(&mut reader).ok()?;
	let mut r = bitstream_io::BitReader::endian(reader, bitstream_io::BigEndian);
	r.skip(4).ok()?; // seq_profile, still_picture
	if r.read_bit().ok()? {
		// reduced_still_picture_header: seq_level_idx[0] alone.
		r.skip(5).ok()?;
	} else {
		// buffer_delay_length_minus_1 + 1, when the decoder model is present.
		let mut delay = None;
		if r.read_bit().ok()? {
			r.skip(64).ok()?; // num_units_in_display_tick, time_scale
			if r.read_bit().ok()? {
				// equal_picture_interval: num_ticks_per_picture_minus_1, a uvlc.
				let zeros = r.read_unary::<1>().ok()?;
				if zeros < 32 {
					r.skip(zeros).ok()?;
				}
			}
			if r.read_bit().ok()? {
				delay = Some(r.read_var::<u32>(5).ok()? + 1);
				r.skip(32 + 5 + 5).ok()?;
			}
		}
		let initial_display_delay = r.read_bit().ok()?;
		for _ in 0..=r.read_var::<u32>(5).ok()? {
			r.skip(12).ok()?; // operating_point_idc
			if r.read_var::<u32>(5).ok()? > 7 {
				r.skip(1).ok()?; // seq_tier
			}
			if let Some(delay) = delay
				&& r.read_bit().ok()?
			{
				// decoder_buffer_delay, encoder_buffer_delay, low_delay_mode_flag.
				r.skip(2 * delay + 1).ok()?;
			}
			if initial_display_delay && r.read_bit().ok()? {
				r.skip(4).ok()?;
			}
		}
	}
	Some((r.read_var::<u32>(4).ok()? + 1, r.read_var::<u32>(4).ok()? + 1))
}

/// The picture size an intra frame header declares (AV1 5.9.2 up to `frame_size()`), read against
/// its sequence header. The superres-upscaled width is the one it declares, so that is the size it
/// decodes to.
fn frame_header_size(
	sequence: &SequenceHeaderObu,
	(width_bits, height_bits): (u32, u32),
	header: ObuHeader,
	payload: &[u8],
) -> Option<(u32, u32)> {
	use bitstream_io::BitRead;

	const KEY_FRAME: u32 = 0;
	const INTRA_ONLY_FRAME: u32 = 2;
	const SELECT: u8 = 2;

	let mut r = bitstream_io::BitReader::endian(payload, bitstream_io::BigEndian);
	let mut read = |bits: u32| match bits {
		0 => Some(0),
		bits => r.read_var::<u32>(bits).ok(),
	};
	let reduced = sequence.reduced_still_picture_header;
	let (frame_type, show_frame, error_resilient) = if reduced {
		(KEY_FRAME, true, true)
	} else {
		if read(1)? == 1 {
			// show_existing_frame
			return None;
		}
		let frame_type = read(2)?;
		let show_frame = read(1)? == 1;
		// Present only with timing info, which carries equal_picture_interval.
		let equal_interval = sequence
			.timing_info
			.is_some_and(|timing| timing.num_ticks_per_picture.is_some());
		if show_frame
			&& let Some(model) = sequence.decoder_model_info
			&& !equal_interval
		{
			read(model.frame_presentation_time_length.into())?;
		}
		if !show_frame {
			read(1)?; // showable_frame
		}
		if frame_type != KEY_FRAME && frame_type != INTRA_ONLY_FRAME {
			return None;
		}
		let error_resilient = (frame_type == KEY_FRAME && show_frame) || read(1)? == 1;
		(frame_type, show_frame, error_resilient)
	};
	read(1)?; // disable_cdf_update
	let screen_content = match sequence.seq_force_screen_content_tools {
		SELECT => read(1)? == 1,
		forced => forced == 1,
	};
	if screen_content && sequence.seq_force_integer_mv == SELECT {
		read(1)?; // force_integer_mv
	}
	if let Some(ids) = sequence.frame_ids {
		read(u32::from(ids.delta_frame_id_length + ids.additional_frame_id_length))?; // current_frame_id
	}
	let size_override = !reduced && read(1)? == 1;
	read(sequence.order_hint_bits.into())?; // order_hint; an intra frame has no primary_ref_frame
	if let Some(model) = sequence.decoder_model_info
		&& read(1)? == 1
	{
		// buffer_removal_time_present_flag
		let (temporal, spatial) = header
			.extension_header
			.map_or((0, 0), |ext| (ext.temporal_id, ext.spatial_id));
		for op in sequence
			.operating_points
			.iter()
			.filter(|op| op.operating_parameters_info.is_some())
		{
			let idc = u32::from(op.idc);
			if idc == 0 || ((idc >> temporal) & 1 == 1 && (idc >> (spatial + 8)) & 1 == 1) {
				read(model.buffer_removal_time_length.into())?;
			}
		}
	}
	// A shown key frame refreshes every slot; any other intra frame names its own.
	if !(frame_type == KEY_FRAME && show_frame) && read(8)? != 0xff && error_resilient && sequence.enable_order_hint {
		for _ in 0..8 {
			read(sequence.order_hint_bits.into())?; // ref_order_hint[i]
		}
	}
	if size_override {
		Some((read(width_bits)? + 1, read(height_bits)? + 1))
	} else {
		Some((
			u32::try_from(sequence.max_frame_width).ok()?,
			u32::try_from(sequence.max_frame_height).ok()?,
		))
	}
}

/// The HDR metadata a temporal unit's metadata OBUs carry.
fn find_hdr(payload: &Bytes) -> crate::codec::color::Hdr {
	let mut hdr = crate::codec::color::Hdr::default();
	let mut scan = |obu: &[u8]| {
		let mut reader = obu;
		if let Ok(header) = ObuHeader::parse(&mut reader)
			&& header.obu_type == ObuType::Metadata
		{
			hdr.update(crate::codec::color::av1_metadata(reader));
		}
	};
	let mut buf = payload.clone();
	let mut obus = ObuIterator::new(&mut buf);
	while let Some(Ok(obu)) = obus.next() {
		scan(&obu);
	}
	if let Ok(Some(obu)) = obus.flush() {
		scan(&obu);
	}
	hdr
}

/// Where a temporal unit's leading OBUs leave its sequence header, read from its first bytes, so a
/// streamed sample can be sized before the rest arrives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Lead {
	/// The leading OBUs run past the bytes read: at least this many are needed.
	Short(usize),
	/// A sequence header precedes the first picture OBU; the range is the last one's.
	Carries(std::ops::Range<usize>),
	/// No sequence header precedes the first picture OBU, so one belongs at this offset: after a
	/// leading temporal delimiter, as [`with_sequence_header`] places it.
	Lacks(usize),
	/// An OBU header is invalid or runs past the unit, or more than [`MAX_LEADING_OBUS`] precede
	/// the first picture OBU.
	Unreadable,
}

/// The most OBUs [`lead`] reads before a picture OBU. An encoder sends a few (a temporal delimiter,
/// a sequence header, metadata), and the bound keeps a rescan cheap as a unit arrives.
pub(crate) const MAX_LEADING_OBUS: usize = 32;

/// Read the OBUs leading a temporal unit of `len` bytes from its first bytes, `prefix`, up to its
/// first picture OBU (a frame, frame header, or tile group), skipping each payload unread.
pub(crate) fn lead(prefix: &[u8], len: usize) -> Lead {
	let mut pos = 0;
	let mut at = 0;
	let mut seq = None;
	let mut read = 0;
	while pos < len {
		let Some(&header) = prefix.get(pos) else {
			return Lead::Short(pos + 1);
		};
		if header & 0x80 != 0 {
			return Lead::Unreadable;
		}
		let kind = (header >> 3) & 0x0f;
		// OBU_FRAME_HEADER, OBU_TILE_GROUP, OBU_FRAME, OBU_REDUNDANT_FRAME_HEADER, OBU_TILE_LIST.
		if matches!(kind, 3 | 4 | 6 | 7 | 8) {
			break;
		}
		read += 1;
		if read > MAX_LEADING_OBUS {
			return Lead::Unreadable;
		}
		let mut cursor = pos + 1 + usize::from(header & 0x04 != 0);
		let end = match header & 0x02 != 0 {
			// The LEB128 size: at most eight bytes, holding at most `u32::MAX` (AV1 spec 4.10.5).
			true => {
				let mut size = 0u64;
				for shift in (0..56).step_by(7) {
					if cursor >= len {
						return Lead::Unreadable;
					}
					let Some(&byte) = prefix.get(cursor) else {
						return Lead::Short(cursor + 1);
					};
					cursor += 1;
					size |= u64::from(byte & 0x7f) << shift;
					if byte & 0x80 == 0 {
						break;
					}
					if shift == 49 {
						return Lead::Unreadable;
					}
				}
				match u32::try_from(size)
					.ok()
					.and_then(|size| cursor.checked_add(size as usize))
				{
					Some(end) => end,
					None => return Lead::Unreadable,
				}
			}
			// An OBU without a size runs to the end of the unit.
			false => len,
		};
		if cursor > len || end > len {
			return Lead::Unreadable;
		}
		match kind {
			1 => seq = Some(pos..end),
			2 if pos == 0 => at = end,
			_ => {}
		}
		pos = end;
	}
	// What the answer points at has to have arrived.
	let need = seq.as_ref().map_or(at, |seq| seq.end);
	if prefix.len() < need {
		return Lead::Short(need);
	}
	match seq {
		Some(seq) => Lead::Carries(seq),
		None => Lead::Lacks(at),
	}
}

/// Find the last sequence-header OBU in a payload, if any: the one a decoder applies.
///
/// A splitter that retained its init's header across a reset puts it ahead of the keyframe's own,
/// so the first one can be stale.
pub(crate) fn find_sequence_header(payload: &[u8]) -> Option<Bytes> {
	let mut buf = Bytes::copy_from_slice(payload);
	let mut obus = ObuIterator::new(&mut buf);
	let mut last = None;
	while let Some(Ok(obu)) = obus.next() {
		if is_sequence_header(&obu) {
			last = Some(obu);
		}
	}
	obus.flush()
		.ok()
		.flatten()
		.filter(|obu| is_sequence_header(obu))
		.or(last)
}

/// Key frames from real encodes, for tests.
#[cfg(test)]
pub(crate) mod fixtures {
	/// SVT-AV1 in fixed resize mode: a temporal unit whose key frame overrides its 640x480 sequence
	/// maximum with 320x240. Each fixture's frame OBU is cut to the bytes past its frame size.
	pub(crate) const RESIZED_KEY: &[u8] = &[
		0x12, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x24, 0xc4, 0xff, 0xdf, 0x12, 0xbe, 0x40, 0x10, 0x32, 0x0c, 0x12,
		0x01, 0x3f, 0x77, 0xc0, 0x4f, 0xc0, 0x3b, 0xd0, 0xb4, 0x00, 0x82,
	];

	/// libaom at 320x240 with `timing-info=model`: a decoder model, so the key frame header carries a
	/// frame presentation time and buffer removal times ahead of its size.
	pub(crate) const MODELLED_KEY: &[u8] = &[
		0x12, 0x00, 0x0a, 0x20, 0x24, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x29, 0x78, 0x00, 0x00, 0x00, 0x0a,
		0x53, 0x00, 0x00, 0x03, 0x5f, 0x91, 0x5f, 0x90, 0xbc, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x20, 0x21, 0xa0, 0x04,
		0x32, 0x10, 0x10, 0x01, 0x00, 0x40, 0x01, 0x18, 0x41, 0x83, 0x8e, 0x39, 0x82, 0x4b, 0x82, 0x80, 0xb4, 0x5c,
	];
}

#[cfg(test)]
mod tests {
	use super::fixtures::*;
	use super::*;

	#[test]
	fn picture_interval_has_a_bounded_uvlc_prefix() {
		use bitstream_io::BitWrite;

		for zeros in [0, 31, 32, 255, 256, 1024] {
			let mut payload = Vec::new();
			let mut bits = bitstream_io::BitWriter::endian(&mut payload, bitstream_io::BigEndian);
			bits.write::<6, u8>(0b000001).unwrap(); // profile, still, reduced, timing present
			bits.write::<32, u32>(1).unwrap(); // num_units_in_display_tick
			bits.write::<32, u32>(1).unwrap(); // time_scale
			bits.write_bit(true).unwrap(); // equal_picture_interval
			for _ in 0..zeros {
				bits.write_bit(false).unwrap();
			}
			bits.write_bit(true).unwrap();
			bits.byte_align().unwrap();
			assert_eq!(validate_timing(&payload).is_ok(), zeros < 32, "{zeros} zeros");
		}
		assert!(validate_timing(&[]).is_err());
		assert!(validate_timing(&[0x04]).is_err(), "truncated timing info");
		for payload in [&[][..], &[0x04]] {
			let obu = [&[0x08], payload].concat();
			assert!(parse_sequence_header(&obu).unwrap().is_none(), "unparseable config");
		}
	}

	/// A key frame declares its own size below the sequence maximum, which is all
	/// [`dimensions`] reads.
	#[test]
	fn a_key_frame_declares_its_own_size() {
		assert_eq!(dimensions(RESIZED_KEY).unwrap(), Some((640, 480)));
		assert_eq!(frame_size(RESIZED_KEY, &[]).unwrap(), Some((320, 240)));

		let sequence = parse_sequence_header(&find_sequence_header(MODELLED_KEY).unwrap())
			.unwrap()
			.unwrap();
		assert!(sequence.decoder_model_info.is_some());
		assert!(sequence.operating_points[0].operating_parameters_info.is_some());
		assert_eq!(frame_size(MODELLED_KEY, &[]).unwrap(), Some((320, 240)));

		// A unit without a sequence header reads the av1C's, and with neither declares nothing.
		let (sequence, frame) = RESIZED_KEY[2..].split_at(13);
		let unit = [&RESIZED_KEY[..2], frame].concat();
		assert_eq!(frame_size(&unit, sequence).unwrap(), Some((320, 240)));
		assert_eq!(frame_size(&unit, &[]).unwrap(), None);
	}

	/// [`config`] reads the inline sequence header, and refuses bytes without a parseable one.
	#[test]
	fn config_reads_the_inline_sequence_header() {
		let config = config(MODELLED_KEY).unwrap();
		assert_eq!((config.coded_width, config.coded_height), (Some(320), Some(240)));
		assert!(config.codec.to_string().starts_with("av01.1."), "{}", config.codec);
		assert!(config.description.is_none(), "the sequence header is in band");

		assert!(super::config(&[]).is_err());
		assert!(super::config(&[0x12, 0x00]).is_err(), "a lone temporal delimiter");
		assert!(
			super::config(&[0x0a, 0x01, 0x04]).is_err(),
			"a truncated sequence header"
		);
	}

	/// A metadata OBU (type 5, with a size field) carrying `payload`.
	fn metadata_obu(payload: &[u8]) -> Vec<u8> {
		let mut obu = vec![(5 << 3) | 0x02, payload.len() as u8];
		obu.extend_from_slice(payload);
		obu
	}

	/// HDR10 metadata OBUs: a 1000-nit BT.2020 mastering display, then MaxCLL 1000 and MaxFALL 400.
	fn hdr10_obus() -> Vec<u8> {
		let mut mdcv = vec![2];
		for v in [46_399u16, 19_136, 11_141, 52_232, 8_585, 3_014, 20_493, 21_561] {
			mdcv.extend_from_slice(&v.to_be_bytes());
		}
		mdcv.extend_from_slice(&(1000u32 << 8).to_be_bytes());
		mdcv.extend_from_slice(&82u32.to_be_bytes());
		let mut obus = metadata_obu(&mdcv);
		obus.extend(metadata_obu(&[1, 0x03, 0xE8, 0x01, 0x90]));
		obus
	}

	/// An av1C's configOBUs may carry the static HDR metadata alone; it is not dropped.
	#[test]
	fn config_obus_carry_hdr_metadata() {
		let color = color(&hdr10_obus()).expect("HDR metadata");
		assert_eq!(color.mastering.map(|m| m.max_luminance), Some(1000.0));
		assert_eq!(color.content_light, crate::codec::color::test::hdr10().content_light);
		assert_eq!(color.primaries, None);
	}

	#[test]
	fn config_obus_hold_a_sequence_header_then_hdr_metadata() {
		let sequence = av1_config_obus();
		let hdr = hdr10_obus();
		for (obus, supported) in [
			(Vec::new(), true),
			([sequence.as_slice(), &hdr].concat(), true),
			(hdr.clone(), true),
			// ITU-T T.35 metadata, which nothing reads.
			(
				[sequence.as_slice(), &metadata_obu(&[4, 0xb5, 0, 0x3c])].concat(),
				false,
			),
			([hdr.as_slice(), &sequence].concat(), false),
			([sequence.as_slice(), &sequence].concat(), false),
			([hdr.as_slice(), &hdr].concat(), false),
			// A temporal delimiter.
			(vec![0x12, 0x00], false),
			(sequence[..sequence.len() - 1].to_vec(), false),
		] {
			assert_eq!(config_obus_supported(&obus), supported, "{obus:02x?}");
		}
	}

	/// A track initialized from an av1C publishes the colour its configOBUs carry, since the
	/// samples need not repeat it, and the first sync sample repeating its sequence header keeps
	/// the track.
	#[tokio::test(start_paused = true)]
	async fn av1c_initialize_publishes_config_obu_color() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();

		let mut av1c = vec![0x81, 0x09, 0x4c, 0x00];
		av1c.extend(av1_config_obus());
		av1c.extend(hdr10_obus());
		import.initialize(&av1c).unwrap();

		let color = catalog.snapshot().video.renditions["video"]
			.color
			.clone()
			.expect("colour");
		assert_eq!(color.content_light, crate::codec::color::test::hdr10().content_light);
		assert!(color.mastering.is_some());

		// The first sync sample repeats a sequence header but not the metadata OBUs.
		let sequence = av1_sequence_header();
		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let mut split = super::super::Split::new();
		let mut frames = split.decode(&sequence, pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		import.decode(frames).unwrap();
		assert_eq!(
			import.track.name(),
			"video",
			"the repeated sequence header keeps the track"
		);
		let color = catalog.snapshot().video.renditions["video"]
			.color
			.clone()
			.expect("colour");
		assert!(
			color.mastering.is_some(),
			"the av1C's HDR metadata survives the first sync sample"
		);
	}

	/// An av1C without a sequence header publishes nothing: its header fields omit the colour the
	/// codec string carries, so the stream's first sequence header configures the track instead.
	#[tokio::test(start_paused = true)]
	async fn av1c_without_a_sequence_header_waits_for_the_stream() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		import.initialize(&[0x81, 0x09, 0x4c, 0x00]).unwrap();
		assert!(catalog.snapshot().video.renditions.is_empty());

		let pts = moq_net::Timestamp::from_micros(0).unwrap();
		let mut split = super::super::Split::new();
		let mut frames = split.decode(&av1_sequence_header(), pts).unwrap();
		frames.extend(split.flush(pts).unwrap());
		import.decode(frames).unwrap();
		assert_eq!(import.track.name(), "video");
		assert_eq!(catalog.snapshot().video.renditions["video"].coded_width, Some(1920));
	}

	/// Seeding with raw OBUs whose sequence header is new starts a new coded sequence, dropping the
	/// HDR metadata an earlier av1C carried.
	#[tokio::test(start_paused = true)]
	async fn a_new_raw_sequence_drops_stale_hdr_metadata() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
		let mut av1c = vec![0x81, 0x08, 0x0c, 0x00];
		av1c.extend(hdr10_obus());
		import.initialize(&av1c).unwrap();

		import.initialize(&av1_sequence_header()).unwrap();
		let color = catalog.snapshot().video.renditions["video"].color.clone().unwrap();
		assert_eq!((color.mastering, color.content_light), (None, None));
	}

	/// The configOBUs of `av1.mp4`'s av1C: its sequence header.
	fn av1_config_obus() -> Vec<u8> {
		let init = include_bytes!("../../container/fmp4/test_data/av1.mp4");
		let mut cursor = std::io::Cursor::new(&init[..]);
		let moov = loop {
			match <mp4_atom::Any as mp4_atom::Decode>::decode(&mut cursor).unwrap() {
				mp4_atom::Any::Moov(moov) => break moov,
				_ => continue,
			}
		};
		let mp4_atom::Codec::Av01(av01) = &moov.trak[0].mdia.minf.stbl.stsd.codecs[0] else {
			panic!("expected av01");
		};
		av01.av1c.config_obus.clone()
	}

	/// A temporal unit of a temporal delimiter, the sequence header from `av1.mp4`'s av1C, and a frame.
	fn av1_sequence_header() -> Vec<u8> {
		let mut tu = vec![0x12, 0x00];
		tu.extend(av1_config_obus());
		tu.extend_from_slice(&[0x32, 0x01, 0x10]);
		tu
	}
}
