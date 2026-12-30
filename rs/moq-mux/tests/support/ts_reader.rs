//! An MPEG-TS reader for checking what an export wrote, independent of the engine that wrote it.
//!
//! It reads trusted output only, so anything malformed panics. Benches include it by path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

pub(crate) use kodecs_mpegts::packet::{Pid, StreamType};

pub(crate) struct TsPacket {
	pub header: Header,
	pub adaptation_field: Option<AdaptationField>,
	/// `None` for a packet that carries only its adaptation field.
	pub payload: Option<TsPayload>,
}

pub(crate) struct Header {
	pub pid: Pid,
}

pub(crate) struct AdaptationField {
	pub discontinuity_indicator: bool,
	pub random_access_indicator: bool,
	pub pcr: Option<Ticks>,
}

/// A 90 kHz PTS or DTS, or a 27 MHz PCR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticks(u64);

impl Ticks {
	pub fn as_u64(self) -> u64 {
		self.0
	}
}

pub(crate) enum TsPayload {
	Pat(Pat),
	Pmt(Pmt),
	PesStart(PesStart),
	/// More of the PES last begun on the PID.
	PesContinuation(Vec<u8>),
	/// Another table, part of one, or a null packet.
	Other,
}

pub(crate) struct Pat {
	pub transport_stream_id: u16,
	pub version_number: u8,
	pub table: Vec<ProgramAssociation>,
}

pub(crate) struct ProgramAssociation {
	pub program_num: u16,
	pub program_map_pid: Pid,
}

pub(crate) struct Pmt {
	pub version_number: u8,
	pub pcr_pid: Option<Pid>,
	pub program_info: Vec<Descriptor>,
	pub es_info: Vec<EsInfo>,
}

pub(crate) struct EsInfo {
	pub stream_type: StreamType,
	pub elementary_pid: Pid,
	pub descriptors: Vec<Descriptor>,
}

pub(crate) struct Descriptor {
	pub tag: u8,
	pub data: Vec<u8>,
}

pub(crate) struct PesStart {
	pub header: PesHeader,
	/// Zero for a PES that ends where the next begins.
	pub pes_packet_len: u16,
	/// What of that length the optional header takes.
	optional: usize,
	pub data: Vec<u8>,
}

pub(crate) struct PesHeader {
	pub stream_id: StreamId,
	pub pts: Option<Ticks>,
	pub dts: Option<Ticks>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StreamId(u8);

impl StreamId {
	pub const PRIVATE_STREAM_1: Self = Self(0xbd);

	pub fn is_audio(self) -> bool {
		(0xc0..=0xdf).contains(&self.0)
	}

	pub fn is_video(self) -> bool {
		(0xe0..=0xef).contains(&self.0)
	}
}

/// Reads packets, following the PAT to its PMTs.
pub(crate) struct TsPacketReader<R> {
	input: R,
	pmts: HashSet<Pid>,
	/// The table section still incomplete on each PID.
	sections: HashMap<Pid, Vec<u8>>,
	/// The PIDs a PES began on.
	streams: HashSet<Pid>,
}

impl<R: Read> TsPacketReader<R> {
	pub fn new(input: R) -> Self {
		Self {
			input,
			pmts: HashSet::new(),
			sections: HashMap::new(),
			streams: HashSet::new(),
		}
	}

	pub fn read_ts_packet(&mut self) -> std::io::Result<Option<TsPacket>> {
		let mut packet = [0; 188];
		match self.input.read(&mut packet)? {
			0 => return Ok(None),
			read => self.input.read_exact(&mut packet[read..])?,
		}
		assert_eq!(packet[0], 0x47, "a packet out of sync");
		let pid = Pid::of(&packet);
		let start = packet[1] & 0x40 != 0;
		let mut body = &packet[4..];
		let adaptation_field = (packet[3] & 0x20 != 0).then(|| {
			let (field, rest) = body[1..].split_at(body[0].into());
			body = rest;
			AdaptationField::parse(field)
		});
		let payload = match packet[3] & 0x10 != 0 {
			true => Some(self.payload(pid, start, body)),
			false => None,
		};
		Ok(Some(TsPacket {
			header: Header { pid },
			adaptation_field,
			payload,
		}))
	}

	fn payload(&mut self, pid: Pid, start: bool, body: &[u8]) -> TsPayload {
		if pid == Pid::PAT || self.pmts.contains(&pid) {
			return self.table(pid, start, body);
		}
		if start && body.starts_with(&[0, 0, 1]) {
			self.streams.insert(pid);
			return TsPayload::PesStart(PesStart::parse(body));
		}
		match self.streams.contains(&pid) && !start {
			true => TsPayload::PesContinuation(body.to_vec()),
			false => TsPayload::Other,
		}
	}

	/// The table a packet completes, one section to a table, as an export writes them.
	fn table(&mut self, pid: Pid, start: bool, body: &[u8]) -> TsPayload {
		let section = self.sections.entry(pid).or_default();
		if start {
			section.clear();
			section.extend_from_slice(&body[1 + usize::from(body[0])..]);
		} else if section.is_empty() {
			return TsPayload::Other;
		} else {
			section.extend_from_slice(body);
		}
		let len = 3 + usize::from(field(section, 1) & 0xfff);
		if section.len() < len {
			return TsPayload::Other;
		}
		// Past the header every long section has, and short of its CRC.
		let section = self.sections.remove(&pid).unwrap();
		assert_eq!(crc32(&section[..len]), 0, "a table with a bad CRC");
		let (extension, version_number) = (field(&section, 3), section[5] >> 1 & 0x1f);
		let body = &section[8..len - 4];
		if pid != Pid::PAT {
			assert_eq!(section[0], 2, "another table on a PMT's PID");
			return TsPayload::Pmt(Pmt::parse(version_number, body));
		}
		let table: Vec<_> = (body.as_chunks::<4>().0.iter())
			.map(|entry| ProgramAssociation {
				program_num: field(entry, 0),
				program_map_pid: pid_at(entry, 2),
			})
			.collect();
		// Program 0 names the network's PID.
		let programs = table.iter().filter(|entry| entry.program_num != 0);
		self.pmts.extend(programs.map(|entry| entry.program_map_pid));
		TsPayload::Pat(Pat {
			transport_stream_id: extension,
			version_number,
			table,
		})
	}
}

impl AdaptationField {
	fn parse(field: &[u8]) -> Self {
		let flags = field.first().copied().unwrap_or_default();
		Self {
			discontinuity_indicator: flags & 0x80 != 0,
			random_access_indicator: flags & 0x40 != 0,
			pcr: (flags & 0x10 != 0).then(|| {
				let raw = field[1..7].iter().fold(0, |raw, &byte| raw << 8 | u64::from(byte));
				Ticks((raw >> 15) * 300 + (raw & 0x1ff))
			}),
		}
	}
}

impl Pmt {
	fn parse(version_number: u8, body: &[u8]) -> Self {
		let (program_info, mut rest) = body[4..].split_at(usize::from(field(body, 2) & 0xfff));
		let mut es_info = Vec::new();
		while !rest.is_empty() {
			let len = usize::from(field(rest, 3) & 0xfff);
			let (info, after) = rest[5..].split_at(len);
			es_info.push(EsInfo {
				stream_type: StreamType::from_u8(rest[0]).expect("a known stream_type"),
				elementary_pid: pid_at(rest, 1),
				descriptors: descriptors(info),
			});
			rest = after;
		}
		Self {
			version_number,
			pcr_pid: Some(pid_at(body, 0)).filter(|&pid| pid != Pid::NULL),
			program_info: descriptors(program_info),
			es_info,
		}
	}
}

fn descriptors(mut info: &[u8]) -> Vec<Descriptor> {
	let mut out = Vec::new();
	while let [tag, len, rest @ ..] = info {
		let (data, rest) = rest.split_at((*len).into());
		out.push(Descriptor {
			tag: *tag,
			data: data.to_vec(),
		});
		info = rest;
	}
	out
}

impl PesStart {
	fn parse(body: &[u8]) -> Self {
		let pes_packet_len = field(body, 4);
		let stamp = |at: usize, prefix: u8| {
			let bytes = &body[at..at + 5];
			assert_eq!(bytes[0] >> 4, prefix, "a timestamp's prefix");
			assert!(
				[0, 2, 4].iter().all(|&at| bytes[at] & 1 == 1),
				"a timestamp's marker bits"
			);
			let high = u64::from(bytes[0] >> 1 & 7) << 30;
			Ticks(high | u64::from(field(bytes, 1) >> 1) << 15 | u64::from(field(bytes, 3) >> 1))
		};
		Self {
			header: PesHeader {
				stream_id: StreamId(body[3]),
				pts: (body[7] & 0x80 != 0).then(|| stamp(9, body[7] >> 6)),
				dts: (body[7] & 0x40 != 0).then(|| stamp(14, 1)),
			},
			pes_packet_len,
			optional: 3 + usize::from(body[8]),
			data: body[9 + usize::from(body[8])..].to_vec(),
		}
	}
}

/// CRC-32/MPEG-2, which over a section and its own CRC is zero.
fn crc32(section: &[u8]) -> u32 {
	section.iter().fold(u32::MAX, |crc, &byte| {
		(0..8).fold(crc ^ u32::from(byte) << 24, |crc, _| {
			crc << 1 ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 }
		})
	})
}

/// The big-endian field at `at`.
fn field(bytes: &[u8], at: usize) -> u16 {
	u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn pid_at(bytes: &[u8], at: usize) -> Pid {
	Pid::new(field(bytes, at) & 0x1fff).unwrap()
}

/// One whole PES.
pub(crate) struct PesPacket {
	pub header: PesHeader,
	pub data: Vec<u8>,
}

/// Reads whole PESs, each as soon as its length says it is complete or the next on its PID begins,
/// and any left at the end by PID.
pub(crate) struct PesPacketReader<R> {
	packets: TsPacketReader<R>,
	/// Each PID's PES so far, with the bytes its length still lacks, if it has one.
	partial: BTreeMap<u16, (PesPacket, Option<usize>)>,
}

impl<R: Read> PesPacketReader<R> {
	pub fn new(packets: TsPacketReader<R>) -> Self {
		Self {
			packets,
			partial: BTreeMap::new(),
		}
	}

	pub fn read_pes_packet(&mut self) -> std::io::Result<Option<PesPacket>> {
		while let Some(packet) = self.packets.read_ts_packet()? {
			let pid = packet.header.pid.as_u16();
			let before = match packet.payload {
				Some(TsPayload::PesStart(pes)) => {
					// The length counts from past itself.
					let len = usize::from(pes.pes_packet_len);
					let left = (len > 0).then(|| {
						let left = len.checked_sub(pes.optional + pes.data.len());
						left.expect("no more of a PES than its length")
					});
					let (header, data) = (pes.header, pes.data);
					self.partial.insert(pid, (PesPacket { header, data }, left))
				}
				Some(TsPayload::PesContinuation(data)) => {
					let (pes, left) = self.partial.get_mut(&pid).expect("a PES begun");
					if let Some(left) = left {
						*left = (left.checked_sub(data.len())).expect("no more of a PES than its length");
					}
					pes.data.extend(data);
					None
				}
				_ => continue,
			};
			if let Some(before) = before {
				return Ok(Some(ended(before)));
			}
			if self.partial.get(&pid).is_some_and(|(_, left)| *left == Some(0)) {
				return Ok(self.partial.remove(&pid).map(|(pes, _)| pes));
			}
		}
		Ok(self.partial.pop_first().map(|(_, partial)| ended(partial)))
	}
}

/// A PES that ended where the next began or the input did, which none short of its length may.
fn ended((pes, left): (PesPacket, Option<usize>)) -> PesPacket {
	assert!(left.is_none_or(|left| left == 0), "a PES short of its length");
	pes
}
