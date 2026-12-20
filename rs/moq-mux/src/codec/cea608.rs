//! CEA-608 captions carried in H.264 and H.265 SEI (ATSC A/53 `GA94` `cc_data`).
//!
//! [`access_unit`] and [`Scanner`] read the `cc_data` triples out of an access unit without
//! touching it, and [`Demux`] routes the 608 pairs among them to their channel (`CC1` to `CC4`),
//! dropping padding, XDS, and Text-mode data. The container importers publish one text track per
//! channel from them.
//!
//! Caption data is optional to a broadcast, so nothing here fails: a malformed `cc_data` message
//! is skipped and the video carries on.

/// The ITU-T T.35 registered user data SEI payload type (H.264 D.1.6, H.265 D.2.6).
const SEI_USER_DATA_REGISTERED: u32 = 4;

/// The T.35 prefix of ATSC A/53 caption data: country code (USA), provider code (ATSC), user
/// identifier, and `user_data_type_code` 3 (`cc_data`).
const GA94: [u8; 8] = [0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03];

/// The largest SEI NAL unit [`Scanner`] holds; a bigger one carries no captions it reads.
const MAX_SEI: usize = 64 * 1024;

/// The most triples kept from one access unit: as many as one `cc_data` message can carry. A/53
/// carries one per picture, so a source repeating it in every SEI NAL unit can't grow what an
/// access unit holds.
pub(crate) const MAX_TRIPLES: usize = 31;

/// One 608 `cc_data` construct: which field it belongs to and its two bytes, parity bits included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Triple {
	/// `cc_type`: 0 and 1 are 608 fields 1 and 2. CEA-708 DTVCC data (2 and 3) is never kept.
	pub kind: u8,
	pub pair: [u8; 2],
}

/// Whether an H.264 NAL unit header byte names an SEI.
pub(crate) fn h264_sei(header: u8) -> bool {
	header & 0x1f == 6
}

/// Whether an H.265 NAL unit header byte names a prefix or suffix SEI.
pub(crate) fn h265_sei(header: u8) -> bool {
	matches!((header >> 1) & 0x3f, 39 | 40)
}

/// The NAL shape of a captioned codec: its header length, which first bytes are SEI and SPS, and
/// the reorder depth an SPS or a decoder configuration record bounds.
#[derive(Clone, Copy)]
pub(crate) struct Codec {
	pub header: usize,
	pub sei: fn(u8) -> bool,
	pub sps: fn(u8) -> bool,
	idr: fn(u8) -> bool,
	/// The reorder depth an SPS NAL unit bounds; see [`depth`].
	pub reorder: fn(&[u8]) -> Option<u8>,
	/// The reorder depth an avcC or hvcC record bounds; see [`depth`].
	pub record: fn(&[u8]) -> Option<u8>,
}

impl Codec {
	pub const H264: Self = Self {
		header: 1,
		sei: h264_sei,
		sps: |header| header & 0x1f == 7,
		idr: |header| header & 0x1f == 5,
		reorder: |nal| depth(&crate::codec::h264::config_from_sps(nal).ok()?),
		record: |record| Self::H264.record_depth(&crate::codec::h264::Avcc::parse(record).ok()?.sps),
	};
	pub const H265: Self = Self {
		header: 2,
		sei: h265_sei,
		sps: |header| (header >> 1) & 0x3f == 33,
		idr: |header| matches!((header >> 1) & 0x3f, 19 | 20),
		reorder: |nal| {
			let sps = crate::codec::h265::Sps::parse_or_head(nal).ok()?;
			if sps.sps.vui_parameters.field_seq_flag {
				return None;
			}
			depth(&crate::codec::h265::config_from_parsed_sps(&sps, true))
		},
		record: |record| Self::H265.record_depth(&crate::codec::h265::Hvcc::parse(record).ok()?.sps),
	};

	/// Every SPS must bound reordering for the record to bound it.
	pub fn record_depth(self, sets: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Option<u8> {
		let mut depths = sets.into_iter().map(|sps| (self.reorder)(sps.as_ref()));
		let first = depths.next()??;
		depths.try_fold(first, |max, depth| Some(max.max(depth?)))
	}
}

/// The most pictures a frame-coded stream reorders across: what its SPS declares, else what its
/// level's decoded picture buffer holds, as a decoder infers it (H.264 E.2.1). A field-coded
/// stream counts its access units in fields, which the declared frames don't bound.
fn depth(config: &hang::catalog::VideoConfig) -> Option<u8> {
	if config.interlaced {
		return None;
	}
	let inferred = crate::codec::video::max_reorder(config).min(u8::MAX.into()) as u8;
	Some(config.reorder.unwrap_or(inferred))
}

/// Within an access unit the least restrictive SPS wins, including field coding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Bound {
	Frames(u8),
	#[default]
	Unbounded,
}

impl From<Option<u8>> for Bound {
	fn from(depth: Option<u8>) -> Self {
		depth.map_or(Self::Unbounded, Self::Frames)
	}
}

/// What an access unit's SEI and SPS NAL units carry.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Access {
	/// Its valid 608 `cc_data` triples, up to [`MAX_TRIPLES`].
	pub triples: Vec<Triple>,
	/// Absent only when the access unit carries no SPS.
	pub reorder: Option<Bound>,
	/// An IDR starts a new sequence even when the SPS arrived earlier.
	pub idr: bool,
}

/// The NAL length prefix size an avcC record declares (validated by the caller).
pub(crate) fn avcc_length_size(record: &[u8]) -> usize {
	record.get(4).map_or(4, |byte| (byte & 0x03) as usize + 1)
}

/// The NAL length prefix size an hvcC record declares (validated by the caller).
pub(crate) fn hvcc_length_size(record: &[u8]) -> usize {
	record.get(21).map_or(4, |byte| (byte & 0x03) as usize + 1)
}

/// Add what one NAL unit carries to `out`: an SEI's valid (non-padding) 608 `cc_data` triples, up
/// to [`MAX_TRIPLES`], or the reorder depth an SPS declares.
pub(crate) fn nal(nal: &[u8], codec: Codec, out: &mut Access) {
	if nal.len() <= codec.header {
		return;
	}
	out.idr |= (codec.idr)(nal[0]);
	if (codec.sps)(nal[0]) {
		out.reorder = out.reorder.max(Some((codec.reorder)(nal).into()));
		return;
	}
	if !(codec.sei)(nal[0]) {
		return;
	}
	let Some(rbsp) = crate::codec::annexb::rbsp_bytes(nal, codec.header) else {
		return;
	};
	for (kind, payload) in crate::codec::annexb::sei_messages(&rbsp) {
		if kind == SEI_USER_DATA_REGISTERED {
			cc_data(payload, &mut out.triples);
		}
	}
}

/// Append the valid 608 triples of a T.35 payload to `out`, when it is A/53 `cc_data`. A message
/// declaring more triples than it holds is skipped whole.
fn cc_data(payload: &[u8], out: &mut Vec<Triple>) {
	let Some(rest) = payload.strip_prefix(&GA94) else {
		return;
	};
	// process_em_data_flag, process_cc_data_flag, additional_data_flag, cc_count; then em_data.
	let [flags, _em_data, triples @ ..] = rest else {
		tracing::debug!("skipping a truncated A/53 cc_data message");
		return;
	};
	if flags & 0x40 == 0 {
		return;
	}
	let count = (flags & 0x1f) as usize;
	let Some(triples) = triples.get(..count * 3) else {
		tracing::debug!(count, "skipping a truncated A/53 cc_data message");
		return;
	};
	for triple in triples.as_chunks::<3>().0 {
		// marker_bits (5), cc_valid, cc_type.
		if triple[0] & 0x04 == 0 || triple[0] & 0x02 != 0 {
			continue;
		}
		if out.len() == MAX_TRIPLES {
			return;
		}
		out.push(Triple {
			kind: triple[0] & 0x03,
			pair: [triple[1], triple[2]],
		});
	}
}

/// Add what an access unit's SEI and SPS NAL units carry to `out`. Its NAL units are Annex-B, or
/// length-prefixed when `length_size` is set.
pub(crate) fn access_unit(payload: &bytes::Bytes, length_size: Option<usize>, codec: Codec, out: &mut Access) {
	match length_size {
		Some(size) => {
			let Ok(nals) = crate::codec::annexb::length_prefixed_nals(payload, size) else {
				return;
			};
			for nal in nals.map_while(Result::ok) {
				self::nal(nal, codec, out);
			}
		}
		None => {
			let mut buf = payload.clone();
			let mut nals = crate::codec::annexb::NalIterator::new(&mut buf);
			while let Some(Ok(nal)) = nals.next() {
				self::nal(&nal, codec, out);
			}
			if let Ok(Some(nal)) = nals.flush() {
				self::nal(&nal, codec, out);
			}
		}
	}
}

/// Reads the captions and declared reordering of length-prefixed access units that arrive in
/// pieces, holding only SEI and SPS NAL units, so a sample streams through without being staged.
pub(crate) struct Scanner {
	length_size: usize,
	codec: Codec,
	state: Scan,
	length: usize,
	read: usize,
	sei: Vec<u8>,
	access: Access,
}

enum Scan {
	/// Reading a NAL unit's length prefix.
	Length,
	/// Reading the first byte of a NAL unit of this many bytes.
	Header(usize),
	/// Holding an SEI NAL unit, this many bytes still to come.
	Keep(usize),
	/// Skipping this many bytes of a NAL unit.
	Skip(usize),
}

impl Scanner {
	pub fn new(length_size: usize, codec: Codec) -> Self {
		Self {
			length_size,
			codec,
			state: Scan::Length,
			length: 0,
			read: 0,
			sei: Vec::new(),
			access: Access::default(),
		}
	}

	/// Read the next bytes of the current sample.
	pub fn push(&mut self, mut data: &[u8]) {
		while !data.is_empty() {
			match self.state {
				Scan::Length => {
					self.length = self.length << 8 | data[0] as usize;
					self.read += 1;
					data = &data[1..];
					if self.read == self.length_size {
						self.state = match self.length {
							0 => Scan::Length,
							len => Scan::Header(len),
						};
						self.length = 0;
						self.read = 0;
					}
				}
				Scan::Header(len) => {
					self.access.idr |= len > self.codec.header && (self.codec.idr)(data[0]);
					let keep = ((self.codec.sei)(data[0]) || (self.codec.sps)(data[0])) && len <= MAX_SEI;
					self.state = if keep {
						self.sei.clear();
						Scan::Keep(len)
					} else {
						Scan::Skip(len)
					};
				}
				Scan::Keep(remaining) => {
					let take = remaining.min(data.len());
					self.sei.extend_from_slice(&data[..take]);
					data = &data[take..];
					self.state = match remaining - take {
						0 => {
							nal(&self.sei, self.codec, &mut self.access);
							Scan::Length
						}
						left => Scan::Keep(left),
					};
				}
				Scan::Skip(remaining) => {
					let take = remaining.min(data.len());
					data = &data[take..];
					self.state = match remaining - take {
						0 => Scan::Length,
						left => Scan::Skip(left),
					};
				}
			}
		}
	}

	/// End the current sample and return what it carried, ready for the next sample.
	pub fn finish(&mut self) -> Access {
		self.state = Scan::Length;
		self.length = 0;
		self.read = 0;
		self.sei.clear();
		std::mem::take(&mut self.access)
	}
}

/// What one data channel of a 608 field is currently carrying.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
	/// No mode command has been seen on the channel yet.
	#[default]
	Unknown,
	/// Caption data (`CC1` to `CC4`).
	Caption,
	/// Text-mode data (`T1` to `T4`), which is not captions.
	Text,
}

/// One field's routing state.
#[derive(Clone, Copy, Default)]
struct Field {
	/// The sticky data channel (0 or 1) the last control code selected, once one has.
	channel: Option<u8>,
	/// Each data channel's mode.
	modes: [Mode; 2],
	/// Inside an XDS packet (field 2 only), until its end code.
	xds: bool,
}

/// Routes 608 pairs, in presentation order, to their channel: 0 to 3 for `CC1` to `CC4`.
#[derive(Default)]
pub(crate) struct Demux {
	fields: [Field; 2],
}

impl Demux {
	/// Forget each field's channel and mode, as after a discontinuity.
	pub fn reset(&mut self) {
		*self = Self::default();
	}

	/// The channel `triple` belongs to, or `None` when it carries no caption data.
	pub fn route(&mut self, triple: Triple) -> Option<u8> {
		let index = match triple.kind {
			0 => 0,
			1 => 1,
			_ => return None,
		};
		let field = &mut self.fields[index];
		let [a, b] = triple.pair.map(|byte| byte & 0x7f);
		if a == 0 && b == 0 {
			return None;
		}
		match a {
			// XDS start, continue, and end codes exist only on field 2.
			0x01..=0x0e if index == 1 => {
				field.xds = true;
				return None;
			}
			0x0f if index == 1 => {
				field.xds = false;
				return None;
			}
			0x01..=0x0f => return None,
			0x10..=0x1f => {
				// A control code interrupts XDS, which resumes with a continue code, and every control
				// code selects the data channel.
				field.xds = false;
				let channel = (a & 0x08) >> 3;
				field.channel = Some(channel);
				if matches!(a & 0x77, 0x14 | 0x15) {
					match b {
						// TR, RTD
						0x2a | 0x2b => field.modes[channel as usize] = Mode::Text,
						// RCL, RU2 to RU4, RDC. EDM, ENM, EOC, and PACs leave the mode alone.
						0x20 | 0x25..=0x27 | 0x29 => field.modes[channel as usize] = Mode::Caption,
						_ => {}
					}
				}
			}
			_ if field.xds => return None,
			_ => {}
		}
		let channel = field.channel?;
		match field.modes[channel as usize] {
			Mode::Caption => Some(index as u8 * 2 + channel),
			Mode::Unknown | Mode::Text => None,
		}
	}
}

#[cfg(test)]
/// An H.264 SEI NAL unit, for tests, carrying `pairs` as field 1 (`cc_type` 0) A/53 `cc_data`.
pub(crate) fn sei(pairs: &[(u8, [u8; 2])]) -> Vec<u8> {
	let mut payload = GA94.to_vec();
	payload.push(0x40 | pairs.len() as u8);
	payload.push(0xff);
	for &(kind, [a, b]) in pairs {
		payload.extend_from_slice(&[0xfc | kind, a, b]);
	}
	payload.push(0xff);
	let mut nal = vec![0x06, SEI_USER_DATA_REGISTERED as u8, payload.len() as u8];
	nal.extend_from_slice(&payload);
	nal.push(0x80);
	nal
}

#[cfg(test)]
/// Make the first A/53 `cc_data` in `bytes` claim three more triples than it holds, for tests.
pub(crate) fn truncate(bytes: &mut [u8]) {
	let at = bytes
		.windows(GA94.len())
		.position(|window| window == GA94)
		.expect("an A/53 message")
		+ GA94.len();
	bytes[at] += 3;
}

#[cfg(test)]
mod tests {
	use super::*;

	fn prefixed(nals: &[&[u8]]) -> Vec<u8> {
		let mut out = Vec::new();
		for nal in nals {
			out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			out.extend_from_slice(nal);
		}
		out
	}

	#[test]
	fn scans_split_samples() {
		let sei = sei(&[(0, [0x94, 0x20]), (1, [0x80, 0x80])]);
		let idr = [0x65, 0x88, 0x84, 0x00];
		let want = vec![
			Triple {
				kind: 0,
				pair: [0x94, 0x20],
			},
			Triple {
				kind: 1,
				pair: [0x80, 0x80],
			},
		];
		let mut annexb = Vec::new();
		for nal in [&sei[..], &idr[..]] {
			annexb.extend_from_slice(&[0, 0, 0, 1]);
			annexb.extend_from_slice(nal);
		}
		let mut out = Access::default();
		access_unit(&annexb.into(), None, Codec::H264, &mut out);
		assert_eq!(out.triples, want);

		let sample = prefixed(&[&idr, &sei]);
		let mut out = Access::default();
		access_unit(&sample.clone().into(), Some(4), Codec::H264, &mut out);
		assert_eq!(out.triples, want);

		// Whole, or split at every byte, the scanner finds the same triples.
		let mut scanner = Scanner::new(4, Codec::H264);
		scanner.push(&sample);
		assert_eq!(scanner.finish().triples, want);
		for byte in sample.chunks(1) {
			scanner.push(byte);
		}
		assert_eq!(scanner.finish().triples, want);
		assert_eq!(scanner.finish(), Access::default());
	}

	#[test]
	fn reads_h265_sei() {
		// A prefix SEI NAL unit header (type 39) in front of the same message.
		let mut nal = vec![39 << 1, 0x01];
		nal.extend_from_slice(&sei(&[(0, [0x94, 0x20])])[1..]);
		let mut out = Access::default();
		self::nal(&nal, Codec::H265, &mut out);
		assert_eq!(out.triples.len(), 1);
	}

	#[test]
	fn skips_invalid_and_other_t35() {
		let mut nal = sei(&[(0, [0x94, 0x20])]);
		// cc_valid cleared.
		nal[13] = 0xf8;
		let mut out = Access::default();
		self::nal(&nal, Codec::H264, &mut out);
		assert!(out.triples.is_empty());

		// AFD (`DTG1`) is T.35 too.
		let mut afd = sei(&[(0, [0x94, 0x20])]);
		afd[6..10].copy_from_slice(b"DTG1");
		self::nal(&afd, Codec::H264, &mut out);
		assert!(out.triples.is_empty());
	}

	#[test]
	fn truncated_cc_data_is_skipped() {
		let mut nal = sei(&[(0, [0x94, 0x20])]);
		// Claim three triples where one is present.
		nal[11] = 0x43;
		let mut out = Access::default();
		self::nal(&nal, Codec::H264, &mut out);
		assert!(out.triples.is_empty());
		// One without even its em_data byte.
		let short = [0x06, 4, 9, 0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0x43, 0x80];
		self::nal(&short, Codec::H264, &mut out);
		assert!(out.triples.is_empty());
	}

	#[test]
	fn keeps_at_most_one_message_of_triples_per_access_unit() {
		let sei = sei(&[(0, [0x94, 0x20]); 20]);
		let mut sample = Vec::new();
		for _ in 0..100 {
			sample.extend_from_slice(&(sei.len() as u32).to_be_bytes());
			sample.extend_from_slice(&sei);
		}
		let mut out = Access::default();
		access_unit(&sample.clone().into(), Some(4), Codec::H264, &mut out);
		assert_eq!(out.triples.len(), MAX_TRIPLES);
		let mut scanner = Scanner::new(4, Codec::H264);
		scanner.push(&sample);
		assert_eq!(scanner.finish().triples.len(), MAX_TRIPLES);
	}

	/// An SPS in the access unit declares its reorder depth, whether the unit is read whole or
	/// streamed through the scanner.
	#[test]
	fn reads_the_declared_reorder_depth() {
		let sps = crate::codec::h264::fixtures::SPS_PYRAMID;
		let sample = prefixed(&[sps, &sei(&[(0, [0x94, 0x20])])]);
		let mut out = Access::default();
		access_unit(&sample.clone().into(), Some(4), Codec::H264, &mut out);
		assert_eq!(out.reorder, Some(Bound::Frames(2)));
		assert_eq!(out.triples.len(), 1);
		let mut scanner = Scanner::new(4, Codec::H264);
		for byte in sample.chunks(1) {
			scanner.push(byte);
		}
		assert_eq!(scanner.finish(), out);
	}

	#[test]
	fn mixed_sps_have_no_frame_bound() {
		use crate::codec::h264::fixtures::{SPS_FIELD, SPS_PYRAMID};
		for sets in [[SPS_FIELD, SPS_PYRAMID], [SPS_PYRAMID, SPS_FIELD]] {
			let mut out = Access::default();
			access_unit(&prefixed(&sets).into(), Some(4), Codec::H264, &mut out);
			assert_eq!(out.reorder, Some(Bound::Unbounded));
		}
	}

	#[test]
	fn mixed_records_have_no_frame_bound() {
		use crate::codec::{h264, h265};
		use bytes::Bytes;
		let avcc = h264::build_avcc(
			&[
				Bytes::from_static(h264::fixtures::SPS_PYRAMID),
				Bytes::from_static(h264::fixtures::SPS_FIELD),
			],
			&[Bytes::from_static(h264::fixtures::PPS)],
		)
		.unwrap();
		assert_eq!((Codec::H264.record)(&avcc), None);

		let mut field = h265::fixtures::SPS.to_vec();
		// VUI field_seq_flag at RBSP bit 227, after three emulation prevention bytes.
		field[31] |= 0x10;
		assert!(h265::Sps::parse(&field).unwrap().sps.vui_parameters.field_seq_flag);
		let hvcc = h265::build_hvcc(
			&[Bytes::from_static(h265::fixtures::VPS)],
			&[Bytes::from_static(h265::fixtures::SPS), field.into()],
			&[Bytes::from_static(h265::fixtures::PPS)],
		)
		.unwrap();
		assert_eq!((Codec::H265.record)(&hvcc), None);
	}

	/// A frame-coded stream is bounded by its declared depth, else by its level's decoded picture
	/// buffer; a field-coded one by neither.
	#[test]
	fn the_depth_is_declared_or_inferred() {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level: 40,
			in_band: false,
		});
		config.coded_width = Some(1920);
		config.coded_height = Some(1088);
		// Level 4.0 holds 32768 macroblocks, four 1080p frames.
		assert_eq!(depth(&config), Some(4));
		config.reorder = Some(2);
		assert_eq!(depth(&config), Some(2));
		config.interlaced = true;
		assert_eq!(depth(&config), None);
		assert_eq!((Codec::H264.reorder)(crate::codec::h264::fixtures::SPS_FIELD), None);
		assert_eq!(
			(Codec::H264.reorder)(crate::codec::h264::fixtures::SPS_PYRAMID),
			Some(2)
		);
	}

	#[test]
	fn drops_708_triples() {
		let nal = sei(&[(2, [0x01, 0x02]), (3, [0x03, 0x04]), (0, [0x94, 0x20])]);
		let mut out = Access::default();
		self::nal(&nal, Codec::H264, &mut out);
		assert_eq!(
			out.triples,
			[Triple {
				kind: 0,
				pair: [0x94, 0x20]
			}]
		);
	}

	fn route(demux: &mut Demux, kind: u8, pair: [u8; 2]) -> Option<u8> {
		demux.route(Triple { kind, pair })
	}

	#[test]
	fn routes_channels() {
		let mut demux = Demux::default();
		// Text before any caption-mode command is dropped.
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None);
		// RCL on CC1, then text.
		assert_eq!(route(&mut demux, 0, [0x94, 0x20]), Some(0));
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), Some(0));
		// RCL on CC2 (channel bit set) moves the field to CC2.
		assert_eq!(route(&mut demux, 0, [0x1c, 0x20]), Some(1));
		assert_eq!(route(&mut demux, 0, [0xc1, 0x80]), Some(1));
		// Padding never routes.
		assert_eq!(route(&mut demux, 0, [0x80, 0x80]), None);
		// RU2 on CC3, field 2.
		assert_eq!(route(&mut demux, 1, [0x15, 0x25]), Some(2));
		assert_eq!(route(&mut demux, 1, [0xc1, 0x80]), Some(2));
		// CEA-708 DTVCC data is not 608.
		assert_eq!(route(&mut demux, 2, [0x94, 0x20]), None);
	}

	#[test]
	fn drops_text_mode_and_xds() {
		let mut demux = Demux::default();
		assert_eq!(route(&mut demux, 0, [0x94, 0x20]), Some(0));
		// RTD enters Text mode on T1.
		assert_eq!(route(&mut demux, 0, [0x94, 0x2b]), None);
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None);
		// RCL returns to captions.
		assert_eq!(route(&mut demux, 0, [0x94, 0x20]), Some(0));

		assert_eq!(route(&mut demux, 1, [0x15, 0x20]), Some(2));
		// An XDS packet: start (Current class), type, data, end with checksum.
		assert_eq!(route(&mut demux, 1, [0x01, 0x03]), None);
		assert_eq!(route(&mut demux, 1, [0x41, 0x42]), None);
		// A caption control code interrupts it, and caption data follows.
		assert_eq!(route(&mut demux, 1, [0x15, 0x2c]), Some(2));
		assert_eq!(route(&mut demux, 1, [0xc1, 0x80]), Some(2));
		// The continue code resumes XDS until its end code.
		assert_eq!(route(&mut demux, 1, [0x02, 0x03]), None);
		assert_eq!(route(&mut demux, 1, [0x43, 0x44]), None);
		assert_eq!(route(&mut demux, 1, [0x0f, 0x1d]), None);
		assert_eq!(route(&mut demux, 1, [0xc1, 0x80]), Some(2));

		demux.reset();
		assert_eq!(route(&mut demux, 1, [0xc1, 0x80]), None);
	}

	#[test]
	fn only_rcl_ru_rdc_leave_text_mode() {
		// EDM, ENM, EOC, and a PAC are valid in Text mode and keep its data out of the caption track.
		for keep in [[0x94, 0x2c], [0x94, 0x2e], [0x94, 0x2f], [0x94, 0x52]] {
			let mut demux = Demux::default();
			assert_eq!(route(&mut demux, 0, [0x94, 0x2a]), None);
			assert_eq!(route(&mut demux, 0, keep), None, "{keep:02x?} left Text mode");
			assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None, "{keep:02x?} left Text mode");
		}
		// They do not open captions before a caption-mode command either.
		for keep in [[0x94, 0x2c], [0x94, 0x2e], [0x94, 0x2f], [0x94, 0x52]] {
			let mut demux = Demux::default();
			assert_eq!(route(&mut demux, 0, keep), None);
			assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None);
		}
		// RCL, RU2, RU3, RU4, and RDC each do.
		for enter in [0x20, 0x25, 0x26, 0x27, 0x29] {
			let mut demux = Demux::default();
			assert_eq!(route(&mut demux, 0, [0x94, 0x2b]), None);
			assert_eq!(
				route(&mut demux, 0, [0x94, enter]),
				Some(0),
				"{enter:02x} did not leave Text mode"
			);
			assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), Some(0));
		}
	}

	#[test]
	fn every_control_code_selects_the_channel() {
		let mut demux = Demux::default();
		assert_eq!(route(&mut demux, 0, [0x94, 0x20]), Some(0));
		assert_eq!(route(&mut demux, 0, [0x1c, 0x20]), Some(1));
		// A PAC, a mid-row code, a special character, an extended character, a tab offset, and a
		// miscellaneous command each move the sticky channel bit.
		for [ch1, ch2] in [
			[[0x91, 0x52], [0x19, 0x52]],
			[[0x91, 0x20], [0x19, 0x20]],
			[[0x91, 0x31], [0x19, 0x31]],
			[[0x92, 0x20], [0x1a, 0x20]],
			[[0x97, 0x21], [0x1f, 0x21]],
			[[0x94, 0x2c], [0x1c, 0x2c]],
		] {
			assert_eq!(route(&mut demux, 0, ch1), Some(0), "{ch1:02x?}");
			assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), Some(0));
			assert_eq!(route(&mut demux, 0, ch2), Some(1), "{ch2:02x?}");
			assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), Some(1));
		}
	}

	#[test]
	fn mode_is_per_data_channel() {
		let mut demux = Demux::default();
		// CC1 captions beside T2 text on the same field.
		assert_eq!(route(&mut demux, 0, [0x94, 0x20]), Some(0));
		assert_eq!(route(&mut demux, 0, [0x1c, 0x2b]), None);
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None);
		// Back on CC1 with a PAC: still in caption mode there.
		assert_eq!(route(&mut demux, 0, [0x91, 0x52]), Some(0));
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), Some(0));
		// And T2 is still Text mode.
		assert_eq!(route(&mut demux, 0, [0x19, 0x52]), None);
		assert_eq!(route(&mut demux, 0, [0xc1, 0xc2]), None);
	}
}
