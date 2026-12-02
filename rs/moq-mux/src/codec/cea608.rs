//! CEA-608 captions carried in H.264 and H.265 SEI (ATSC A/53 `GA94` `cc_data`).
//!
//! [`access_unit`] and [`Scanner`] read the `cc_data` triples out of an access unit without
//! touching it, and [`Demux`] routes the 608 pairs among them to their channel (`CC1` to `CC4`),
//! dropping padding, XDS, and Text-mode data. The container importers publish one text track per
//! channel from them.

use crate::container::InvalidCaptions;

/// The ITU-T T.35 registered user data SEI payload type (H.264 D.1.6, H.265 D.2.6).
const SEI_USER_DATA_REGISTERED: u32 = 4;

/// The T.35 prefix of ATSC A/53 caption data: country code (USA), provider code (ATSC), user
/// identifier, and `user_data_type_code` 3 (`cc_data`).
const GA94: [u8; 8] = [0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03];

/// The largest SEI NAL unit [`Scanner`] holds; a bigger one carries no captions it reads.
const MAX_SEI: usize = 64 * 1024;

/// One `cc_data` construct: which field (or DTVCC packet) it belongs to and its two bytes, parity
/// bits included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Triple {
	/// `cc_type`: 0 and 1 are 608 fields 1 and 2, 2 and 3 are CEA-708 DTVCC data.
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

/// The NAL shape of a captioned codec: its header length and which first bytes are SEI.
#[derive(Clone, Copy)]
pub(crate) struct Codec {
	pub header: usize,
	pub sei: fn(u8) -> bool,
}

impl Codec {
	pub const H264: Self = Self {
		header: 1,
		sei: h264_sei,
	};
	pub const H265: Self = Self {
		header: 2,
		sei: h265_sei,
	};
}

/// The NAL length prefix size an avcC record declares (validated by the caller).
pub(crate) fn avcc_length_size(record: &[u8]) -> usize {
	record.get(4).map_or(4, |byte| (byte & 0x03) as usize + 1)
}

/// The NAL length prefix size an hvcC record declares (validated by the caller).
pub(crate) fn hvcc_length_size(record: &[u8]) -> usize {
	record.get(21).map_or(4, |byte| (byte & 0x03) as usize + 1)
}

/// Append the valid (non-padding) `cc_data` triples of one SEI NAL unit to `out`.
pub(crate) fn nal(nal: &[u8], codec: Codec, out: &mut Vec<Triple>) -> Result<(), InvalidCaptions> {
	if nal.len() <= codec.header || !(codec.sei)(nal[0]) {
		return Ok(());
	}
	let Some(rbsp) = crate::codec::annexb::rbsp_bytes(nal, codec.header) else {
		return Ok(());
	};
	for (kind, payload) in crate::codec::annexb::sei_messages(&rbsp) {
		if kind == SEI_USER_DATA_REGISTERED {
			cc_data(payload, out)?;
		}
	}
	Ok(())
}

/// Append the valid triples of a T.35 payload to `out`, when it is A/53 `cc_data`.
fn cc_data(payload: &[u8], out: &mut Vec<Triple>) -> Result<(), InvalidCaptions> {
	let Some(rest) = payload.strip_prefix(&GA94) else {
		return Ok(());
	};
	// process_em_data_flag, process_cc_data_flag, additional_data_flag, cc_count; then em_data.
	let [flags, _em_data, triples @ ..] = rest else {
		return Err(InvalidCaptions);
	};
	if flags & 0x40 == 0 {
		return Ok(());
	}
	let count = (flags & 0x1f) as usize;
	let triples = triples.get(..count * 3).ok_or(InvalidCaptions)?;
	for triple in triples.as_chunks::<3>().0 {
		// marker_bits (5), cc_valid, cc_type.
		if triple[0] & 0x04 == 0 {
			continue;
		}
		out.push(Triple {
			kind: triple[0] & 0x03,
			pair: [triple[1], triple[2]],
		});
	}
	Ok(())
}

/// Append the valid triples of an access unit's SEI NAL units, which are Annex-B, or
/// length-prefixed when `length_size` is set.
pub(crate) fn access_unit(
	payload: &bytes::Bytes,
	length_size: Option<usize>,
	codec: Codec,
	out: &mut Vec<Triple>,
) -> Result<(), InvalidCaptions> {
	match length_size {
		Some(size) => {
			let Ok(nals) = crate::codec::annexb::length_prefixed_nals(payload, size) else {
				return Ok(());
			};
			for nal in nals.map_while(Result::ok) {
				self::nal(nal, codec, out)?;
			}
		}
		None => {
			let mut buf = payload.clone();
			let mut nals = crate::codec::annexb::NalIterator::new(&mut buf);
			while let Some(Ok(nal)) = nals.next() {
				self::nal(&nal, codec, out)?;
			}
			if let Ok(Some(nal)) = nals.flush() {
				self::nal(&nal, codec, out)?;
			}
		}
	}
	Ok(())
}

/// Reads the captions of length-prefixed access units that arrive in pieces, holding only SEI NAL
/// units, so a sample streams through without being staged.
pub(crate) struct Scanner {
	length_size: usize,
	codec: Codec,
	state: Scan,
	length: usize,
	read: usize,
	sei: Vec<u8>,
	triples: Vec<Triple>,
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
			triples: Vec::new(),
		}
	}

	/// Read the next bytes of the current sample.
	pub fn push(&mut self, mut data: &[u8]) -> Result<(), InvalidCaptions> {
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
					let keep = (self.codec.sei)(data[0]) && len <= MAX_SEI;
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
							nal(&self.sei, self.codec, &mut self.triples)?;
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
		Ok(())
	}

	/// End the current sample and return its triples, ready for the next sample.
	pub fn finish(&mut self) -> Vec<Triple> {
		self.state = Scan::Length;
		self.length = 0;
		self.read = 0;
		self.sei.clear();
		std::mem::take(&mut self.triples)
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
		let mut out = Vec::new();
		access_unit(&annexb.into(), None, Codec::H264, &mut out).unwrap();
		assert_eq!(out, want);

		let sample = prefixed(&[&idr, &sei]);
		let mut out = Vec::new();
		access_unit(&sample.clone().into(), Some(4), Codec::H264, &mut out).unwrap();
		assert_eq!(out, want);

		// Whole, or split at every byte, the scanner finds the same triples.
		let mut scanner = Scanner::new(4, Codec::H264);
		scanner.push(&sample).unwrap();
		assert_eq!(scanner.finish(), want);
		for byte in sample.chunks(1) {
			scanner.push(byte).unwrap();
		}
		assert_eq!(scanner.finish(), want);
		assert!(scanner.finish().is_empty());
	}

	#[test]
	fn reads_h265_sei() {
		// A prefix SEI NAL unit header (type 39) in front of the same message.
		let mut nal = vec![39 << 1, 0x01];
		nal.extend_from_slice(&sei(&[(0, [0x94, 0x20])])[1..]);
		let mut out = Vec::new();
		self::nal(&nal, Codec::H265, &mut out).unwrap();
		assert_eq!(out.len(), 1);
	}

	#[test]
	fn skips_invalid_and_other_t35() {
		let mut nal = sei(&[(0, [0x94, 0x20])]);
		// cc_valid cleared.
		nal[13] = 0xf8;
		let mut out = Vec::new();
		self::nal(&nal, Codec::H264, &mut out).unwrap();
		assert!(out.is_empty());

		// AFD (`DTG1`) is T.35 too.
		let mut afd = sei(&[(0, [0x94, 0x20])]);
		afd[6..10].copy_from_slice(b"DTG1");
		self::nal(&afd, Codec::H264, &mut out).unwrap();
		assert!(out.is_empty());
	}

	#[test]
	fn truncated_cc_data_fails() {
		let mut nal = sei(&[(0, [0x94, 0x20])]);
		// Claim three triples where one is present.
		nal[11] = 0x43;
		assert!(self::nal(&nal, Codec::H264, &mut Vec::new()).is_err());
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
