//! PAT, PMT, and PES header parsing for the importer's demux.
//!
//! Sections arrive whole from the importer's reassembler, so a table spanning packets or
//! sitting behind a nonzero pointer_field parses like any other. A PAT or PMT section is
//! used only when its CRC-32/MPEG-2 matches: a corrupt one is dropped whole, and the last
//! good table stays in force until a repetition replaces it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use mpeg2ts::ts::Pid;

use super::catalog::Descriptor;
use super::error::{Context, Result, ensure, ensure_supported, unsupported};

/// The checksum closing every long-form section.
pub(super) const CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_MPEG_2);

/// Whether a section's trailing CRC-32/MPEG-2 matches the bytes before it.
pub(super) fn crc_ok(section: &[u8]) -> bool {
	let Some(split) = section.len().checked_sub(4) else {
		return false;
	};
	let (body, crc) = section.split_at(split);
	CRC.checksum(body) == u32::from_be_bytes(crc.try_into().expect("four bytes"))
}

/// Encode the exporter's single-program PAT independently of TS packet boundaries.
pub(super) fn encode_pat(pat: &mpeg2ts::ts::payload::Pat) -> Result<bytes::Bytes> {
	let mut section = vec![PAT_TABLE_ID, 0xb0, 0];
	section.extend_from_slice(&pat.transport_stream_id.to_be_bytes());
	section.extend_from_slice(&[0xc1 | (pat.version_number.as_u8() << 1), 0, 0]);
	for entry in &pat.table {
		section.extend_from_slice(&entry.program_num.to_be_bytes());
		section.extend_from_slice(&(0xe000 | entry.program_map_pid.as_u16()).to_be_bytes());
	}
	finish_section(section)
}

/// Encode a PMT at `version`, rejecting descriptor or table lengths that MPEG-TS cannot represent.
pub(super) fn encode_pmt(pmt: &Pmt, version: mpeg2ts::ts::VersionNumber) -> Result<bytes::Bytes> {
	let mut section = vec![PMT_TABLE_ID, 0xb0, 0];
	section.extend_from_slice(&pmt.program_number.to_be_bytes());
	section.extend_from_slice(&[0xc1 | (version.as_u8() << 1), 0, 0]);
	section.extend_from_slice(&(0xe000 | pmt.pcr_pid.map_or(0x1fff, |pid| pid.as_u16())).to_be_bytes());
	encode_descriptors(&mut section, &pmt.program_info)?;
	for stream in &pmt.streams {
		section.push(stream.stream_type);
		section.extend_from_slice(&(0xe000 | stream.pid.as_u16()).to_be_bytes());
		encode_descriptors(&mut section, &stream.descriptors)?;
	}
	finish_section(section)
}

fn encode_descriptors(out: &mut Vec<u8>, descriptors: &[Descriptor]) -> Result<()> {
	let length = descriptors
		.iter()
		.map(|descriptor| 2 + descriptor.data.len())
		.sum::<usize>();
	ensure_supported!(length <= 0x0fff, "PSI descriptor loop exceeds 4095 bytes");
	out.extend_from_slice(&(0xf000 | length as u16).to_be_bytes());
	for descriptor in descriptors {
		let length =
			u8::try_from(descriptor.data.len()).map_err(|_| unsupported!("PSI descriptor exceeds 255 bytes"))?;
		out.extend_from_slice(&[descriptor.tag, length]);
		out.extend_from_slice(&descriptor.data);
	}
	Ok(())
}

fn finish_section(mut section: Vec<u8>) -> Result<bytes::Bytes> {
	let length = section.len() - 3 + 4;
	ensure_supported!(
		length <= SECTION_LENGTH_MAX,
		"PAT/PMT section exceeds {SECTION_LENGTH_MAX} bytes"
	);
	section[1] |= (length >> 8) as u8;
	section[2] = length as u8;
	let crc = CRC.checksum(&section);
	section.extend_from_slice(&crc.to_be_bytes());
	Ok(section.into())
}

/// The bytes before those section_length counts.
const SECTION_HEADER: usize = 3;
/// The longest section_length of a PAT or PMT section (ISO/IEC 13818-1 2.4.4.4 and 2.4.4.9).
const SECTION_LENGTH_MAX: usize = 1021;

/// The table_id of a PAT section.
pub(super) const PAT_TABLE_ID: u8 = 0x00;
/// The table_id of a PMT section.
pub(super) const PMT_TABLE_ID: u8 = 0x02;

/// The long-form section header a PAT or PMT carries (ISO/IEC 13818-1 2.4.4.4).
struct Header<'a> {
	/// transport_stream_id on a PAT, program_number on a PMT.
	extension: u16,
	version: u8,
	/// Clear on a table announced ahead of use, which is not in force yet.
	current: bool,
	number: u8,
	last: u8,
	/// Everything between the header and the CRC.
	body: &'a [u8],
}

impl<'a> Header<'a> {
	/// A whole section as the reassembler delivers it: exactly `3 + section_length` bytes.
	fn parse(section: &'a [u8]) -> Option<Self> {
		// section_syntax_indicator: PAT and PMT always use the long form.
		if section.len() < 12 || section[1] & 0x80 == 0 {
			return None;
		}
		Some(Self {
			extension: u16::from_be_bytes([section[3], section[4]]),
			version: (section[5] >> 1) & 0x1f,
			current: section[5] & 0x01 != 0,
			number: section[6],
			last: section[7],
			body: &section[8..section.len() - 4],
		})
	}
}

/// A 13-bit PID behind three reserved bits.
fn pid(bytes: [u8; 2]) -> Pid {
	Pid::new(u16::from_be_bytes(bytes) & 0x1fff).expect("13-bit PID")
}

/// A 12-bit length behind four reserved or unused bits.
fn length(bytes: [u8; 2]) -> usize {
	usize::from(u16::from_be_bytes(bytes) & 0x0fff)
}

/// One program the PAT lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Association {
	/// 0 names the network PID rather than a program.
	pub program_number: u16,
	pub pmt_pid: Pid,
}

/// A whole program association table, every section of its version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pat {
	pub transport_stream_id: u16,
	pub programs: Vec<Association>,
}

/// What the PAT sections one packet completed say of the table they belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PatUpdate {
	/// Every section is in, and at least one arrived since the last update.
	Changed(Pat),
	/// Sections of the table already reported came round again, unchanged.
	Repeated,
}

/// The sections of one PAT version collected so far.
#[derive(Clone)]
struct Sections {
	version: u8,
	transport_stream_id: u16,
	last: u8,
	/// By section_number, each shared with every clone.
	entries: BTreeMap<u8, Arc<[Association]>>,
}

impl Sections {
	fn complete(&self) -> bool {
		self.entries.len() > usize::from(self.last)
	}

	fn table(&self) -> Pat {
		Pat {
			transport_stream_id: self.transport_stream_id,
			programs: self
				.entries
				.values()
				.flat_map(|entries| entries.iter().copied())
				.collect(),
		}
	}
}

/// Collects PAT sections until every section of one version has arrived.
///
/// A PAT that needs more than one section is complete only once all of them are in, so a
/// program is never missed for having been listed in a section still on its way.
///
/// Clones share the sections collected, so one is cheap however large the table is.
#[derive(Clone, Default)]
pub(super) struct PatAssembler {
	sections: Option<Arc<Sections>>,
}

impl PatAssembler {
	/// Fold in the CRC-checked PAT sections one packet completed, reporting the last whole
	/// table among them. `None` while sections are missing.
	///
	/// The table is built at most once, and only when it changed. A revision arrives under
	/// another version, so a section that differs from the one held under its number starts the
	/// table over: each table built has had every section sent for it.
	pub fn push<'a>(&mut self, sections: impl IntoIterator<Item = &'a [u8]>) -> Option<PatUpdate> {
		let mut whole = None;
		let mut changed = false;
		for section in sections {
			let Some(new) = self.section(section) else {
				continue;
			};
			if let Some(sections) = self.sections.as_ref().filter(|sections| sections.complete()) {
				changed |= new;
				whole = Some(sections.clone());
			}
		}
		let whole = whole?;
		Some(match changed {
			true => PatUpdate::Changed(whole.table()),
			false => PatUpdate::Repeated,
		})
	}

	/// Collect one section, returning whether it was new, or `None` for one the table in force
	/// has no use for.
	fn section(&mut self, section: &[u8]) -> Option<bool> {
		if section.len() > SECTION_HEADER + SECTION_LENGTH_MAX {
			return None;
		}
		let header = Header::parse(section)?;
		if section[0] != PAT_TABLE_ID || !header.current || header.number > header.last {
			return None;
		}
		let (entries, []) = header.body.as_chunks::<4>() else {
			return None;
		};
		let entries = entries.iter().map(|entry| Association {
			program_number: u16::from_be_bytes([entry[0], entry[1]]),
			pmt_pid: pid([entry[2], entry[3]]),
		});

		if let Some(sections) = self.sections.as_mut().filter(|sections| {
			(sections.version, sections.transport_stream_id, sections.last)
				== (header.version, header.extension, header.last)
		}) {
			match sections.entries.get(&header.number) {
				Some(held) if held.iter().copied().eq(entries.clone()) => return Some(false),
				Some(_) => {}
				None => {
					// Another clone still holding these sections costs a copy of at most 256 pointers.
					Arc::make_mut(sections).entries.insert(header.number, entries.collect());
					return Some(true);
				}
			}
		}
		self.sections = Some(Arc::new(Sections {
			version: header.version,
			transport_stream_id: header.extension,
			last: header.last,
			entries: BTreeMap::from([(header.number, entries.collect())]),
		}));
		Some(true)
	}
}

/// One elementary stream a PMT lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Es {
	/// The raw stream_type, kept whole so a type this crate has no name for still routes.
	pub stream_type: u8,
	pub pid: Pid,
	pub descriptors: Vec<Descriptor>,
}

/// A program map table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pmt {
	pub program_number: u16,
	/// `None` when the PMT names PID 0x1FFF: the program carries no clock of its own.
	pub pcr_pid: Option<Pid>,
	pub program_info: Vec<Descriptor>,
	pub streams: Vec<Es>,
}

impl Pmt {
	/// An explicit program filters tables sharing a PID. A single-program import follows the PAT's PID.
	pub fn matches(&self, program: Option<u16>) -> bool {
		program.is_none_or(|number| number == self.program_number)
	}

	/// Parse one CRC-checked PMT section. `None` for a table not yet in force, one that
	/// claims more than one section (a PMT never does), or one whose lengths overrun it.
	pub fn parse(section: &[u8]) -> Option<Self> {
		let header = Header::parse(section)?;
		if section[0] != PMT_TABLE_ID || !header.current || header.number != 0 || header.last != 0 {
			return None;
		}
		let body = header.body;
		if body.len() < 4 {
			return None;
		}
		let pcr_pid = Some(pid([body[0], body[1]])).filter(|pid| pid.as_u16() != 0x1fff);
		let info_len = length([body[2], body[3]]);
		let program_info = descriptors(body.get(4..4 + info_len)?)?;

		let mut rest = &body[4 + info_len..];
		let mut streams = Vec::new();
		// A PID the loop lists again takes the later entry, in the earlier one's place.
		let mut index = HashMap::new();
		while !rest.is_empty() {
			if rest.len() < 5 {
				return None;
			}
			let len = length([rest[3], rest[4]]);
			let es = Es {
				stream_type: rest[0],
				pid: pid([rest[1], rest[2]]),
				descriptors: descriptors(rest.get(5..5 + len)?)?,
			};
			match index.entry(es.pid) {
				Entry::Occupied(entry) => streams[*entry.get()] = es,
				Entry::Vacant(entry) => {
					entry.insert(streams.len());
					streams.push(es);
				}
			}
			rest = &rest[5 + len..];
		}
		Some(Self {
			program_number: header.extension,
			pcr_pid,
			program_info,
			streams,
		})
	}
}

/// A descriptor loop, or `None` if a descriptor runs past it.
fn descriptors(mut data: &[u8]) -> Option<Vec<Descriptor>> {
	let mut out = Vec::new();
	while !data.is_empty() {
		let [tag, len, ..] = *data else {
			return None;
		};
		let body = data.get(2..2 + usize::from(len))?;
		out.push(Descriptor {
			tag,
			data: bytes::Bytes::copy_from_slice(body),
		});
		data = &data[2 + usize::from(len)..];
	}
	Some(out)
}

/// A complete PES header and the payload bytes that follow it.
pub(super) struct PesStart<'a> {
	/// The packet's header, from its start code through the optional fields and stuffing.
	pub header: &'a [u8],
	pub stream_id: u8,
	/// Raw 90 kHz.
	pub pts: Option<u64>,
	/// Raw 90 kHz.
	pub dts: Option<u64>,
	/// The payload length a bounded PES declares, or `None` for an unbounded one (the
	/// usual case for video).
	pub data_len: Option<usize>,
	pub data: &'a [u8],
}

impl<'a> PesStart<'a> {
	/// The next header boundary needed before parsing, capped by the 8-bit optional length.
	pub fn header_len(payload: &[u8]) -> Result<usize> {
		let prefix = payload.len().min(3);
		ensure!(
			payload[..prefix] == [0, 0, 1][..prefix],
			"missing PES start code prefix"
		);
		if payload.len() < 6 {
			return Ok(6);
		}
		if !has_optional_header(payload[3]) {
			return Ok(6);
		}
		if payload.len() < 9 {
			return Ok(9);
		}
		ensure!(payload[6] & 0xc0 == 0x80, "unexpected PES header marker bits");
		ensure!(payload[7] & 0xc0 != 0x40, "PES DTS without a PTS");
		let len = usize::from(payload[8]);
		let packet_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
		ensure!(
			packet_len == 0 || packet_len >= 3 + len,
			"PES packet length shorter than its header"
		);
		Ok(9 + len)
	}

	/// Parse a complete clear PES header and its following payload.
	///
	/// Optional fields this demux has no use for (ESCR, ES rate, trick mode, copy info, the
	/// PES CRC, extensions, stuffing) are skipped by `PES_header_data_length`. Incomplete headers
	/// must be assembled before parsing; malformed headers are refused. A scrambled one parses,
	/// for its stream to refuse: [`Self::scrambled`].
	pub fn parse(payload: &'a [u8]) -> Result<Self> {
		let header_len = Self::header_len(payload)?;
		ensure!(payload.len() >= header_len, "PES header truncated");
		let stream_id = payload[3];
		let packet_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));

		// Streams that carry no optional header (ISO/IEC 13818-1 table 2-21).
		if header_len == 6 {
			return Ok(Self {
				header: &payload[..6],
				stream_id,
				pts: None,
				dts: None,
				data_len: Some(packet_len),
				data: &payload[6..],
			});
		}

		let (pts_flag, dts_flag) = (payload[7] & 0x80 != 0, payload[7] & 0x40 != 0);
		let header_len = usize::from(payload[8]);
		let optional = payload.get(9..9 + header_len).context("PES header truncated")?;
		let data_len = match packet_len {
			0 => None,
			len => Some(
				len.checked_sub(3 + header_len)
					.context("PES packet length shorter than its header")?,
			),
		};

		let (pts, dts) = match (pts_flag, dts_flag) {
			(false, _) => (None, None),
			(true, false) => (Some(timestamp(optional.get(..5), 0b0010)?), None),
			(true, true) => (
				Some(timestamp(optional.get(..5), 0b0011)?),
				Some(timestamp(optional.get(5..10), 0b0001)?),
			),
		};
		Ok(Self {
			header: &payload[..9 + header_len],
			stream_id,
			pts,
			dts,
			data_len,
			data: &payload[9 + header_len..],
		})
	}
}

impl PesStart<'_> {
	/// Whether `PES_scrambling_control` says the payload is scrambled.
	pub fn scrambled(&self) -> bool {
		self.header.get(6).is_some_and(|flags| flags & 0x30 != 0)
	}

	/// Check the header as a whole-PES track carries it, on a stream of `stream_type`, and return
	/// the clock field it carries that only the PTS and DTS of are moved onto the catalog clock:
	/// ESCR, a `pack_header_field`, or a TREF (ISO 13818-1 2.4.3.7). Refuses an unbounded PES
	/// that is not video, and a flagged optional field that runs past `PES_header_data_length`.
	pub fn whole(&self, stream_type: u8) -> Result<Option<&'static str>> {
		let stream_id = self.stream_id;
		let video = matches!(stream_id, 0xe0..=0xef) || (stream_id == 0xfd && is_video_stream_type(stream_type));
		ensure!(
			self.header[4..6] != [0, 0] || video,
			"PES_packet_length 0 on stream_id {stream_id:#04x}, which only a video stream may leave unbounded"
		);
		let Some(fields) = self.header.get(9..) else {
			return Ok(None);
		};
		let flags = self.header[7];
		// Each flagged field in order (Table 2-21): PTS, DTS, ESCR, ES_rate, DSM trick mode,
		// additional_copy_info, previous_PES_CRC; stuffing fills the rest.
		let mut at = [
			(0x80, 5),
			(0x40, 5),
			(0x20, 6),
			(0x10, 3),
			(0x08, 1),
			(0x04, 1),
			(0x02, 2),
		]
		.iter()
		.filter(|&&(flag, _)| flags & flag != 0)
		.map(|&(_, len)| len)
		.sum::<usize>();
		let mut clock = (flags & 0x20 != 0).then_some("ESCR");
		if flags & 0x01 != 0 {
			let read = |at: usize| fields.get(at).copied().context("PES extension runs past its header");
			let extension = read(at)?;
			at += 1;
			// PES_private_data, then pack_header_field behind its own length byte.
			if extension & 0x80 != 0 {
				at += 16;
			}
			if extension & 0x40 != 0 {
				clock = clock.or(Some("pack_header_field"));
				at += 1 + usize::from(read(at)?);
			}
			// program_packet_sequence_counter and P-STD_buffer.
			at += 2 * usize::from(extension & 0x20 != 0) + 2 * usize::from(extension & 0x10 != 0);
			if extension & 0x01 != 0 {
				let len = usize::from(read(at)? & 0x7f);
				// A set stream_id_extension_flag with a clear tref_extension_flag says a TREF
				// follows.
				if len > 0 && read(at + 1)? & 0x81 == 0x80 {
					clock = clock.or(Some("TREF"));
				}
				at += 1 + len;
			}
		}
		ensure!(
			at <= fields.len(),
			"PES optional fields need {at} bytes where PES_header_data_length gives {}",
			fields.len()
		);
		Ok(clock)
	}
}

/// Whether a PES of `stream_id` carries the optional header: all but program_stream_map,
/// padding, private_stream_2, the ECM and EMM streams, DSMCC, H.222.1 type E and the program
/// stream directory (ISO 13818-1 table 2-21).
pub(super) fn has_optional_header(stream_id: u8) -> bool {
	!matches!(stream_id, 0xbc | 0xbe | 0xbf | 0xf0 | 0xf1 | 0xf2 | 0xf8 | 0xff)
}

/// Whether a PMT `stream_type` carries video (ISO 13818-1 Table 2-34, AVS's 0x42, Dirac's 0xD1,
/// and VC-1's 0xEA), whose PES alone may leave `PES_packet_length` unbounded. A video stream
/// carried under a private stream type (0x06 with a registration descriptor) is not recognized.
pub(super) fn is_video_stream_type(stream_type: u8) -> bool {
	matches!(
		stream_type,
		0x01 | 0x02 | 0x10 | 0x1b | 0x1e..=0x26 | 0x28..=0x2b | 0x31..=0x35 | 0x42 | 0xd1 | 0xea
	)
}

/// A 33-bit PTS or DTS behind its 4-bit prefix and three marker bits.
fn timestamp(bytes: Option<&[u8]>, prefix: u8) -> Result<u64> {
	let bytes = bytes.context("PES header truncated")?;
	ensure!(bytes[0] >> 4 == prefix, "unexpected PES timestamp prefix");
	ensure!(
		bytes[0] & 1 == 1 && bytes[2] & 1 == 1 && bytes[4] & 1 == 1,
		"unexpected PES timestamp marker bit"
	);
	Ok((u64::from(bytes[0] >> 1 & 0x07) << 30)
		| (u64::from(bytes[1]) << 22)
		| (u64::from(bytes[2] >> 1) << 15)
		| (u64::from(bytes[3]) << 7)
		| u64::from(bytes[4] >> 1))
}

/// A long-form section with a valid CRC around `body`.
#[cfg(test)]
pub(super) fn section(table_id: u8, extension: u16, version: u8, number: u8, last: u8, body: &[u8]) -> Vec<u8> {
	let len = 5 + body.len() + 4;
	let mut out = vec![table_id, 0xb0 | (len >> 8) as u8, len as u8];
	out.extend_from_slice(&extension.to_be_bytes());
	out.extend_from_slice(&[0xc1 | (version << 1), number, last]);
	out.extend_from_slice(body);
	let crc = CRC.checksum(&out);
	out.extend_from_slice(&crc.to_be_bytes());
	out
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn pmt_encoding_rejects_unrepresentable_lengths() {
		let descriptor = |tag, len| Descriptor {
			tag,
			data: bytes::Bytes::from(vec![0; len]),
		};
		let mut pmt = Pmt {
			program_number: 1,
			pcr_pid: None,
			program_info: vec![descriptor(0x80, 256)],
			streams: Vec::new(),
		};
		let version = mpeg2ts::ts::VersionNumber::default();
		assert!(encode_pmt(&pmt, version).unwrap_err().to_string().contains("255 bytes"));
		pmt.program_info = vec![descriptor(0x80, 250); 4];
		let section = encode_pmt(&pmt, version).unwrap();
		assert!(crc_ok(&section));
		assert_eq!(section.len(), 1024);
		pmt.program_info.push(descriptor(0x81, 0));
		assert!(
			encode_pmt(&pmt, version)
				.unwrap_err()
				.to_string()
				.contains("1021 bytes")
		);
	}

	/// The encoder writes the raw stream_type, so a byte no codec claims survives a round trip.
	#[test]
	fn pmt_encoding_round_trips_unnamed_stream_types() {
		let pmt = Pmt {
			program_number: 9,
			pcr_pid: Some(Pid::new(0x100).unwrap()),
			program_info: Vec::new(),
			streams: vec![Es {
				stream_type: 0x99,
				pid: Pid::new(0x104).unwrap(),
				descriptors: vec![Descriptor {
					tag: 0x05,
					data: bytes::Bytes::from_static(b"TEST"),
				}],
			}],
		};
		let section = encode_pmt(&pmt, mpeg2ts::ts::VersionNumber::default()).unwrap();
		assert_eq!(Pmt::parse(&section), Some(pmt));
	}

	#[test]
	fn crc_matches_mpeg2() {
		// The single-program PAT ffmpeg writes: TSID 1, program 1 on PID 0x1000.
		let pat = [
			0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0, 0x00, 0x2a, 0xb1, 0x04, 0xb2,
		];
		assert!(crc_ok(&pat));
		let mut flipped = pat;
		flipped[9] ^= 0x01;
		assert!(!crc_ok(&flipped));
		assert!(!crc_ok(&pat[..3]));
	}

	/// Fold in one section, as a packet holding it alone does.
	fn push(pat: &mut PatAssembler, section: &[u8]) -> Option<PatUpdate> {
		pat.push([section])
	}

	#[test]
	fn pat_waits_for_every_section() {
		let mut pat = PatAssembler::default();
		let first = section(0, 7, 3, 0, 1, &[0x00, 0x01, 0xe1, 0x00]);
		let second = section(0, 7, 3, 1, 1, &[0x00, 0x02, 0xe2, 0x00]);
		assert_eq!(push(&mut pat, &first), None);
		let Some(PatUpdate::Changed(whole)) = push(&mut pat, &second) else {
			panic!("both sections are in");
		};
		assert_eq!(whole.transport_stream_id, 7);
		let numbers: Vec<_> = whole.programs.iter().map(|entry| entry.program_number).collect();
		assert_eq!(numbers, [1, 2]);
		// A repetition of either section repeats the whole table.
		assert_eq!(push(&mut pat, &first), Some(PatUpdate::Repeated));

		// A new version starts over rather than mixing with the old one's sections.
		let next = section(0, 7, 4, 0, 1, &[0x00, 0x03, 0xe3, 0x00]);
		assert_eq!(push(&mut pat, &next), None);
	}

	#[test]
	fn pat_skips_a_table_not_yet_in_force() {
		let mut next = section(0, 1, 0, 0, 0, &[0x00, 0x01, 0xe1, 0x00]);
		next[5] &= !0x01;
		let crc = CRC.checksum(&next[..12]);
		next[12..].copy_from_slice(&crc.to_be_bytes());
		assert_eq!(push(&mut PatAssembler::default(), &next), None);
	}

	/// ISO/IEC 13818-1 2.4.4.4 caps a PAT's section_length at 1021, which 253 entries fill exactly.
	#[test]
	fn pat_refuses_a_section_past_the_length_limit() {
		let entries = |count| section(0, 1, 0, 0, 0, &[0x00, 0x01, 0xe1, 0x00].repeat(count));
		let longest = entries(253);
		assert_eq!(longest.len(), 1024);
		assert!(matches!(
			push(&mut PatAssembler::default(), &longest),
			Some(PatUpdate::Changed(_))
		));
		assert_eq!(push(&mut PatAssembler::default(), &entries(254)), None);
	}

	/// Sections that differ under one version are never joined: the table starts over at the new one.
	#[test]
	fn pat_starts_over_at_a_section_that_differs() {
		let mut pat = PatAssembler::default();
		let part = |number, program| section(0, 1, 0, number, 1, &[0x00, program, 0xe1, 0x00]);
		push(&mut pat, &part(0, 1));
		assert!(matches!(push(&mut pat, &part(1, 2)), Some(PatUpdate::Changed(_))));
		assert_eq!(push(&mut pat, &part(1, 3)), None);
		let Some(PatUpdate::Changed(whole)) = push(&mut pat, &part(0, 1)) else {
			panic!("both sections are in");
		};
		let numbers: Vec<_> = whole.programs.iter().map(|entry| entry.program_number).collect();
		assert_eq!(numbers, [1, 3]);
	}

	/// The assembler before clones shared their sections: it returned the whole table again for every
	/// section of a complete one.
	#[derive(Default)]
	struct Rebuilding {
		table: Option<(u8, u16, u8)>,
		sections: BTreeMap<u8, Vec<Association>>,
	}

	impl Rebuilding {
		fn section(&mut self, section: &[u8]) -> Option<Pat> {
			let header = Header::parse(section)?;
			if !header.current || header.number > header.last {
				return None;
			}
			let programs = header
				.body
				.as_chunks::<4>()
				.0
				.iter()
				.map(|entry| Association {
					program_number: u16::from_be_bytes([entry[0], entry[1]]),
					pmt_pid: pid([entry[2], entry[3]]),
				})
				.collect();
			let table = (header.version, header.extension, header.last);
			if self.table != Some(table) {
				self.table = Some(table);
				self.sections.clear();
			}
			self.sections.insert(header.number, programs);
			(self.sections.len() > usize::from(header.last)).then(|| Pat {
				transport_stream_id: header.extension,
				programs: self.sections.values().flatten().copied().collect(),
			})
		}
	}

	/// A deterministic generator (SplitMix64), so a failing seed replays.
	struct Random(u64);

	impl Random {
		fn below(&mut self, limit: usize) -> usize {
			self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
			let mut z = self.0;
			z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
			z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
			((z ^ (z >> 31)) % limit as u64) as usize
		}
	}

	/// Tables of one to four sections, revised under a new version or transport_stream_id, their
	/// sections lost, repeated and reordered, and packed several to a packet: each packet reports the
	/// table [`Rebuilding`] does, and calls it repeated only when it is the last one reported.
	#[test]
	fn pat_reports_what_rebuilding_every_repetition_did() {
		let (mut changes, mut repeats) = (0, 0);
		for seed in 0..500 {
			let mut random = Random(seed);
			let (mut pat, mut old) = (PatAssembler::default(), Rebuilding::default());
			let mut reported = None;
			let (mut version, mut stream) = (0, 1);
			for _ in 0..12 {
				match random.below(4) {
					0 => stream += 1,
					_ => version = (version + 1) % 32,
				}
				let last = random.below(4) as u8;
				let table: Vec<_> = (0..=last)
					.map(|number| {
						let body: Vec<u8> = (0..random.below(4))
							.flat_map(|_| [0, random.below(6) as u8, 0xe0, 0x20 + random.below(4) as u8])
							.collect();
						section(PAT_TABLE_ID, stream, version, number, last, &body)
					})
					.collect();
				let mut sent = Vec::new();
				for _ in 0..random.below(5) {
					let mut cycle = table.clone();
					for at in (1..cycle.len()).rev() {
						cycle.swap(at, random.below(at + 1));
					}
					for section in cycle {
						// Lost, sent once, or sent twice.
						sent.extend(std::iter::repeat_n(section, [0, 1, 1, 1, 2][random.below(5)]));
					}
				}
				while !sent.is_empty() {
					let packet: Vec<_> = sent.drain(..(1 + random.below(3)).min(sent.len())).collect();
					let expected = packet
						.iter()
						.fold(None, |whole, section| old.section(section).or(whole));
					let peeked = pat.clone().push(packet.iter().map(Vec::as_slice));
					let update = pat.push(packet.iter().map(Vec::as_slice));
					assert_eq!(peeked, update, "seed {seed}");
					let table = match update {
						Some(PatUpdate::Changed(table)) => {
							changes += 1;
							reported = Some(table.clone());
							Some(table)
						}
						Some(PatUpdate::Repeated) => {
							repeats += 1;
							reported.clone()
						}
						None => None,
					};
					assert_eq!(table, expected, "seed {seed}");
				}
			}
		}
		assert!(
			changes > 1_000 && repeats > 1_000,
			"{changes} changes, {repeats} repeats"
		);
	}

	#[test]
	fn pmt_keeps_unnamed_stream_types_and_descriptors() {
		let body = [
			0xe1, 0x00, // PCR PID 0x100
			0xf0, 0x06, 0x05, 0x04, b'C', b'U', b'E', b'I', // program_info: CUEI registration
			0x2d, 0xe1, 0x01, 0xf0, 0x00, // MPEG-H 3D audio, no descriptors
			0x1b, 0xe1, 0x00, 0xf0, 0x03, 0x0a, 0x01, 0x00, // H.264 with a language descriptor
		];
		let pmt = Pmt::parse(&section(0x02, 9, 0, 0, 0, &body)).unwrap();
		assert_eq!(pmt.program_number, 9);
		assert_eq!(pmt.pcr_pid, Some(Pid::new(0x100).unwrap()));
		assert_eq!(pmt.program_info[0].tag, 0x05);
		assert_eq!(&pmt.program_info[0].data[..], b"CUEI");
		assert_eq!(pmt.streams.len(), 2);
		assert_eq!(pmt.streams[0].stream_type, 0x2d);
		assert_eq!(pmt.streams[1].pid, Pid::new(0x100).unwrap());
		assert_eq!(pmt.streams[1].descriptors[0].tag, 0x0a);
	}

	/// A PID listed again takes the later entry, in the place of the first.
	#[test]
	fn pmt_repeated_pid_keeps_the_last_entry() {
		let body = [
			0xe1, 0x00, 0xf0, 0x00, // PCR PID 0x100, no program_info
			0x1b, 0xe1, 0x00, 0xf0, 0x00, // H.264 on 0x100
			0x0f, 0xe1, 0x01, 0xf0, 0x00, // AAC on 0x101
			0x06, 0xe1, 0x00, 0xf0, 0x03, 0x0a, 0x01, 0x00, // private data on 0x100, with a descriptor
		];
		let pmt = Pmt::parse(&section(0x02, 1, 0, 0, 0, &body)).unwrap();
		let streams: Vec<_> = pmt.streams.iter().map(|es| (es.stream_type, es.pid.as_u16())).collect();
		assert_eq!(streams, [(0x06, 0x100), (0x0f, 0x101)]);
		assert_eq!(pmt.streams[0].descriptors[0].tag, 0x0a);
	}

	#[test]
	fn pmt_refuses_an_overrun() {
		let body = [0xff, 0xff, 0xf0, 0x00, 0x1b, 0xe1, 0x00, 0xf0, 0x09, 0x0a];
		assert_eq!(Pmt::parse(&section(0x02, 1, 0, 0, 0, &body)), None);
		// PCR PID 0x1FFF: no clock.
		let body = [0xff, 0xff, 0xf0, 0x00];
		assert_eq!(Pmt::parse(&section(0x02, 1, 0, 0, 0, &body)).unwrap().pcr_pid, None);
	}

	#[test]
	fn pes_header_reads_timestamps_and_skips_optional_fields() {
		// PTS 0x1_2345_6789 and DTS 90000, then an ES rate field and three stuffing bytes.
		let mut payload = vec![0, 0, 1, 0xe0, 0x00, 0x00, 0x80, 0xd0, 16];
		payload.extend_from_slice(&[0x39, 0x8d, 0x15, 0xcf, 0x13]);
		payload.extend_from_slice(&[0x11, 0x00, 0x05, 0xbf, 0x21]);
		payload.extend_from_slice(&[0x80, 0x00, 0x01, 0xff, 0xff, 0xff]);
		payload.extend_from_slice(b"data");
		let pes = PesStart::parse(&payload).unwrap();
		assert_eq!(pes.stream_id, 0xe0);
		assert_eq!(pes.pts, Some(0x1_2345_6789));
		assert_eq!(pes.dts, Some(90_000));
		assert_eq!(pes.data_len, None);
		assert_eq!(pes.data, b"data");
	}

	#[test]
	fn bounded_pes_length_counts_header_stuffing() {
		// PTS only, one stuffing byte, four payload bytes: 3 + 6 + 4 = 13.
		let mut payload = vec![0, 0, 1, 0xc0, 0x00, 13, 0x80, 0x80, 6];
		payload.extend_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01, 0xff]);
		payload.extend_from_slice(b"mp2!");
		let pes = PesStart::parse(&payload).unwrap();
		assert_eq!(pes.pts, Some(0));
		assert_eq!(pes.data_len, Some(4));
		assert_eq!(pes.data, b"mp2!");
	}

	#[test]
	fn bounded_pes_length_refuses_a_header_overrun() {
		// The length includes the three fixed bytes and all optional header bytes.
		for packet_len in 1..8 {
			let payload = [0, 0, 1, 0xc0, 0, packet_len, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
			assert!(PesStart::parse(&payload).is_err(), "accepted PES length {packet_len}");
		}
	}

	#[test]
	fn bounded_pes_can_have_an_empty_payload() {
		let payload = [0, 0, 1, 0xc0, 0, 8, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
		let pes = PesStart::parse(&payload).unwrap();
		assert_eq!(pes.data_len, Some(0));
		assert!(pes.data.is_empty());
	}

	#[test]
	fn pes_without_optional_header() {
		let payload = [0, 0, 1, 0xbf, 0x00, 0x02, 0xaa, 0xbb];
		let pes = PesStart::parse(&payload).unwrap();
		assert_eq!((pes.pts, pes.data_len, pes.data), (None, Some(2), &[0xaa, 0xbb][..]));
	}

	#[test]
	fn not_a_pes_header() {
		assert!(PesStart::parse(&[0xfc, 0x30, 0x11, 0x00, 0x00, 0x00, 0x00]).is_err());
		assert!(PesStart::parse(&[0, 0, 1, 0xe0, 0, 0, 0x80, 0x40, 0]).is_err());
	}
}
