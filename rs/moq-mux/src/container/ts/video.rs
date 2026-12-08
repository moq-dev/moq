//! PES-independent access-unit ownership for the TS importer.
//!
//! This assembler owns PES stamps at the byte where an AU begins. The public
//! elementary splitters keep their caller-supplied complete-frame timestamp mode.

use std::collections::VecDeque;

use bytes::{Buf, Bytes, BytesMut};
use moq_net::Timestamp;

use super::{Pending, Retained, on_clock, reorder_delay};
use crate::codec::annexb::{START_CODE, after_start_code, find_start_code};
use crate::container::ts::error::{Result, ensure, ensure_supported, malformed};

#[derive(Clone, Copy)]
pub(super) enum Codec {
	Avc,
	Hevc,
}

impl Codec {
	/// Whether this NAL is an EOS or EOB, which ends its AU, and whether it ends the coded video
	/// sequence the picture clock times. In HEVC only the base layer's does: an enhancement
	/// layer's EOS (F.7.4.2.4.4) ends that layer alone.
	fn end(self, nal: &[u8]) -> (bool, bool) {
		match self {
			Self::Avc => {
				let end = matches!(nal[0] & 31, 10 | 11);
				(end, end)
			}
			Self::Hevc => {
				let end = matches!((nal[0] >> 1) & 63, 36 | 37);
				(end, end && crate::codec::h265::is_base_layer(nal))
			}
		}
	}

	/// The H.264 data partition this NAL is, if any.
	fn partition(self, nal: &[u8]) -> Option<Partition> {
		match self {
			Self::Avc => match nal[0] & 31 {
				2 => Some(Partition::A),
				3 | 4 => Some(Partition::Rest),
				_ => None,
			},
			Self::Hevc => None,
		}
	}

	/// Whether this NAL begins a picture or its leading non-VCL data
	/// (H.264 7.4.1.2.3, H.265 7.4.2.4.4 and F.7.4.2.4.4), and whether it is a slice.
	fn boundary(self, nal: &[u8]) -> Result<(bool, bool)> {
		match self {
			Self::Avc => {
				let header = *nal
					.first()
					.ok_or(crate::codec::h264::Error::NalTooShort)
					.map_err(crate::Error::from)?;
				if header & 0x80 != 0 {
					return Err(crate::Error::from(crate::codec::h264::Error::ForbiddenZeroBit).into());
				}
				let kind = header & 31;
				// Data partitions B and C open with slice_id, not first_mb_in_slice, and always
				// follow the partition A that carries their slice header (7.4.1.2.4).
				if matches!(kind, 3 | 4) {
					return Ok((false, false));
				}
				let slice = matches!(kind, 1 | 2 | 5);
				let first = if slice {
					*nal.get(1)
						.ok_or(crate::codec::h264::Error::NalTooShort)
						.map_err(crate::Error::from)?
						& 0x80 != 0
				} else {
					matches!(kind, 6..=9 | 14..=18)
				};
				Ok((first, slice))
			}
			Self::Hevc => {
				let header = *nal
					.first()
					.ok_or(crate::codec::h265::Error::NalTooShort)
					.map_err(crate::Error::from)?;
				if header & 0x80 != 0 {
					return Err(crate::Error::from(crate::codec::h265::Error::ForbiddenZeroBit).into());
				}
				let kind = (header >> 1) & 63;
				let layer = crate::codec::h265::layer_id(nal)
					.ok_or(crate::codec::h265::Error::NalTooShort)
					.map_err(crate::Error::from)?;
				// The slice types `h265::Split` frames: reserved VCL types open no picture.
				let slice = matches!(kind, 0..=9 | 16..=23);
				let first = if slice {
					*nal.get(2)
						.ok_or(crate::codec::h265::Error::NalTooShort)
						.map_err(crate::Error::from)?
						& 0x80 != 0
				} else {
					matches!(kind, 32..=35 | 39 | 41..=44 | 48..=55)
				};
				// A layered stream (MV-HEVC, SHVC) carries each enhancement picture, and the
				// non-VCL units before it, inside its base picture's access unit.
				Ok((first && layer == 0, slice))
			}
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Partition {
	/// Partition A, which carries the slice header.
	A,
	/// Partition B or C, which must follow its partition A (7.4.1.2.4).
	Rest,
}

struct Span {
	len: usize,
	pts: Option<Timestamp>,
	reorder: Option<Timestamp>,
}

pub(super) struct Unit {
	pub data: Bytes,
	pub pts: Option<Timestamp>,
	pub reorder: Option<Timestamp>,
	end_sequence: bool,
	// Charges remain live while the caller parses and publishes this AU.
	_retained: Retained,
}

#[path = "video_timing.rs"]
mod timing;

pub(super) struct Assembly {
	pub clock: timing::Clock,
	codec: Codec,
	tail: BytesMut,
	searched: usize,
	spans: VecDeque<Span>,
	current: BytesMut,
	stamp: Option<(Option<Timestamp>, Option<Timestamp>)>,
	has_slice: bool,
	/// The open AU holds an H.264 data partition A, which a partition B or C must follow.
	has_partition_a: bool,
	ending: bool,
	retained: Option<Retained>,
	/// No start code has been seen since a join or a break. ISO 13818-1 doesn't align PES to
	/// NALs, so the first PES after either can open mid-NAL; its bytes before the first start
	/// code belong to a NAL that began in a PES this stream never got.
	acquiring: bool,
}

impl Assembly {
	pub fn new(codec: Codec) -> Self {
		Self {
			clock: timing::Clock::default(),
			codec,
			tail: BytesMut::new(),
			searched: 0,
			spans: VecDeque::new(),
			current: BytesMut::new(),
			stamp: None,
			has_slice: false,
			has_partition_a: false,
			ending: false,
			retained: None,
			acquiring: true,
		}
	}

	pub fn push(&mut self, mut pending: Pending) -> Result<()> {
		let pts = on_clock(pending.pts, pending.offset)?;
		let reorder = reorder_delay(pending.pts, pending.dts);
		if pending.data.is_empty() {
			return Ok(());
		}
		if let Some(retained) = &mut self.retained {
			debug_assert!(std::sync::Arc::ptr_eq(&retained.staging, &pending.retained.staging));
			retained.bytes += pending.retained.bytes;
			retained.units += pending.retained.units;
			pending.retained.bytes = 0;
			pending.retained.units = 0;
		} else {
			self.retained = Some(pending.retained);
		}
		if pending.continuation
			&& let Some(span) = self.spans.back_mut()
		{
			// Read boundaries within one PES add no timestamp owner or retained unit.
			span.len += pending.data.len();
		} else {
			self.spans.push_back(Span {
				len: pending.data.len(),
				pts,
				reorder,
			});
		}
		self.tail.extend_from_slice(&pending.data);
		self.account()
	}

	fn account(&mut self) -> Result<()> {
		if let Some(retained) = &mut self.retained {
			retained.resize(
				self.tail.len() + self.current.len(),
				self.spans.len() + usize::from(self.stamp.is_some()),
			)?;
		}
		Ok(())
	}

	/// Return one AU at a time so later parameter sets cannot precede its validation.
	pub fn next(&mut self, eof: bool) -> Result<Option<Unit>> {
		loop {
			if self.tail.is_empty() {
				return if eof { self.emit() } else { Ok(None) };
			}
			if self.acquiring {
				match find_start_code(&self.tail) {
					Some((at, _)) => {
						self.discard(at)?;
						self.acquiring = false;
					}
					None => {
						// Keep only what could begin a start code the next PES completes.
						let keep = if eof { 0 } else { 3 };
						self.discard(self.tail.len().saturating_sub(keep))?;
						return Ok(None);
					}
				}
			}
			let start = after_start_code(&self.tail).map_err(crate::Error::from)?;
			let Some(start) = start else {
				if eof {
					return Err(crate::Error::from(crate::codec::annexb::Error::MissingStartCode).into());
				}
				return Ok(None);
			};
			// A new picture's header closes the preceding AU even while its final
			// NAL is still arriving. Never treat a PES boundary as this evidence.
			if self.has_slice {
				let header = match self.codec {
					Codec::Avc => 2,
					Codec::Hevc => 3,
				};
				if self.tail.len() < start + header {
					// Until the boundary is decided, this prefix may own the next AU's
					// stamp, so it must not be scanned into the spent spans below.
					if !eof {
						return Ok(None);
					}
				} else if self.codec.boundary(&self.tail[start..])?.0 {
					return self.emit();
				}
			}
			if self.stamp.is_none() {
				// The optional zero_byte may be a trailing zero from the preceding
				// PES. Ownership follows the required three-byte start_code_prefix.
				let mut skip = start - 3;
				let span = self
					.spans
					.iter_mut()
					.find(|span| {
						if skip < span.len {
							true
						} else {
							skip -= span.len;
							false
						}
					})
					.expect("every input byte has an owner");
				self.stamp = Some((span.pts.take(), span.reorder.take()));
			}
			self.account()?;
			let from = self.searched.max(start);
			let end = match find_start_code(&self.tail[from..]) {
				Some((offset, _)) => from + offset,
				None if eof => self.tail.len(),
				None => {
					// A hostile stream can split one large NAL across tiny PES.
					// Scan each byte once, retaining just the possible split prefix.
					self.searched = self.tail.len().saturating_sub(3).max(start);
					// Only the possible split prefix can start another AU. Earlier
					// PES stamps are spent; retain byte coverage without one entry
					// per fragment of an arbitrarily large NAL.
					let mut scanned = 0;
					while self
						.spans
						.front()
						.is_some_and(|span| scanned + span.len <= self.searched)
					{
						scanned += self.spans.pop_front().unwrap().len;
					}
					if scanned > 0 {
						self.spans.push_front(Span {
							len: scanned,
							pts: None,
							reorder: None,
						});
					}
					self.account()?;
					return Ok(None);
				}
			};
			self.tail.advance(start);
			let nal = self.tail.copy_to_bytes(end - start);
			let consumed = end;
			self.searched = 0;
			// Validates the NAL header, which the classifiers below read.
			let (_, slice) = self.codec.boundary(&nal)?;
			match self.codec.partition(&nal) {
				Some(Partition::A) => self.has_partition_a = true,
				// One whose partition A was lost belongs to no picture this AU holds.
				Some(Partition::Rest) if !self.has_partition_a => {
					self.spend(consumed);
					if self.current.is_empty() {
						// Its stamp opened no AU.
						self.stamp = None;
					}
					self.account()?;
					continue;
				}
				_ => {}
			}
			self.has_slice |= slice;
			let (end, sequence) = self.codec.end(&nal);
			self.ending = sequence;
			self.current.extend_from_slice(&START_CODE);
			self.current.extend_from_slice(&nal);
			self.spend(consumed);
			self.account()?;
			if end {
				if self.has_slice {
					return self.emit();
				}
				// An end with no picture, such as a higher layer's EOS trailing the AU its base
				// EOS already closed, joins no later AU.
				self.current.clear();
				self.stamp = None;
				if std::mem::take(&mut self.ending) {
					self.clock.reset();
				}
				self.account()?;
			}
		}
	}

	/// Release the ownership of `len` bytes taken from the front of the tail.
	fn spend(&mut self, mut len: usize) {
		while len > 0 {
			let span = self.spans.front_mut().expect("consumed bytes have an owner");
			let take = len.min(span.len);
			span.len -= take;
			len -= take;
			if span.len == 0 {
				self.spans.pop_front();
			}
		}
	}

	/// Drop `len` bytes from the front of the tail, with their timestamps and charges.
	fn discard(&mut self, len: usize) -> Result<()> {
		self.tail.advance(len);
		self.spend(len);
		self.account()
	}

	fn emit(&mut self) -> Result<Option<Unit>> {
		if !self.has_slice {
			return Ok(None);
		}
		let (pts, reorder) = self.stamp.take().expect("a picture has a first byte");
		let data = std::mem::take(&mut self.current).freeze();
		self.has_slice = false;
		self.has_partition_a = false;
		let retained = self
			.retained
			.as_mut()
			.expect("buffered bytes are charged")
			.take(data.len(), 1);
		Ok(Some(Unit {
			data,
			pts,
			reorder,
			end_sequence: std::mem::take(&mut self.ending),
			_retained: retained,
		}))
	}

	/// Release everything buffered at end of input.
	pub fn finish(&mut self) {
		*self = Self::new(self.codec);
	}

	pub fn reset(&mut self) {
		self.clock.reset();
		self.tail = BytesMut::new();
		self.searched = 0;
		self.spans.clear();
		self.current = BytesMut::new();
		self.stamp = None;
		self.has_slice = false;
		self.has_partition_a = false;
		self.ending = false;
		self.retained = None;
		self.acquiring = true;
	}
}

/// One proportional AVC clock must be declared explicitly by the TS descriptor;
/// an SPS fixed frame rate alone says nothing about numeric POC distance.
pub(super) fn temporal_poc(descriptors: &[super::catalog::Descriptor]) -> Result<bool> {
	let mut proportional = false;
	for descriptor in descriptors.iter().filter(|d| d.tag == 0x2a) {
		let data = &descriptor.data;
		let first = *data
			.first()
			.ok_or_else(|| malformed!("truncated AVC timing descriptor"))?;
		let len = if first & 1 == 0 {
			2
		} else {
			let clock = *data
				.get(1)
				.ok_or_else(|| malformed!("truncated AVC timing descriptor"))?;
			if clock & 0x80 != 0 { 7 } else { 15 }
		};
		ensure!(data.len() == len, "invalid AVC timing descriptor length");
		proportional |= data[len - 1] & 0xc0 == 0xc0;
	}
	Ok(proportional)
}

// Both codecs publish one AU before inspecting the next. HEVC commits parameter
// sets only after that AU is accepted, and AVC updates its parser in place.
// EOF and PMT retirement use the same path.
macro_rules! publish {
	($name:ident, $codec:ident) => {
		pub(super) fn $name(
			split: &mut crate::codec::$codec::Split,
			import: &mut crate::codec::$codec::Import,
			captions: &mut crate::container::captions::Captions,
			assembly: &mut Assembly,
			eof: bool,
		) -> Result<u64> {
			let mut published = 0;
			while let Some(unit) = assembly.next(eof)? {
				// A clock that lost its parser context takes the retained sets, whether or not this
				// AU carries sets of its own, or it stays untimed until one does.
				let params = assembly.clock.bootstrap(split.revision()).then(|| split.params());
				// No provisional timestamp reaches the producer: the AU's own replaces it below.
				let provisional = unit.pts.unwrap_or(Timestamp::ZERO);
				let mut frames = split
					.decode(&unit.data, provisional)
					.map_err(crate::Error::from)?;
				frames.extend(split.flush(provisional).map_err(crate::Error::from)?);
				ensure_supported!(frames.len() == 1, "unsupported TS video access-unit framing");
				for frame in &frames {
					if frame.keyframe {
						crate::codec::$codec::config(&frame.payload).map_err(crate::Error::from)?;
					}
				}
				let pts = assembly.clock.$name(
					&unit,
					params.as_ref().into_iter().flat_map(|params| params.nals()),
				)?;
				let decode = (unit.reorder)
					.map(|reorder| crate::container::decode_time(pts, reorder))
					.transpose()?;
				for mut frame in frames {
					frame.timestamp = pts;
					frame.decode = decode;
					let (payload, keyframe) = (frame.payload.clone(), frame.keyframe);
					// Captions follow the pictures the video publishes.
					if super::skip_missing_keyframe(import.decode([frame]))? {
						published += 1;
						captions.access_unit(&payload, None, pts, decode, keyframe);
					}
				}
				assembly.clock.commit();
				if let Some(reorder) = unit.reorder {
					import.observe_reorder(reorder.try_into()?)?;
				}
				if unit.end_sequence {
					assembly.clock.reset();
				}
			}
			Ok(published)
		}
	};
}
publish!(avc, h264);
publish!(hevc, h265);

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{Arc, atomic::Ordering};

	fn pending(staging: &Arc<super::super::Staging>, data: &[u8], pts: Option<u64>) -> Pending {
		let mut retained = Retained::new(staging.clone());
		retained.grow(data.len(), 0).unwrap();
		Pending {
			retained,
			data: data.to_vec(),
			pts,
			..Pending::empty()
		}
	}

	fn drain(assembly: &mut Assembly, eof: bool, units: &mut Vec<Unit>) {
		while let Some(unit) = assembly.next(eof).unwrap() {
			units.push(unit);
		}
	}

	#[test]
	fn prefix_ownership_and_staging_follow_the_bytes() {
		// Every cut of the required prefix and slice, for both 3/4-byte prefixes,
		// with and without a preceding AU awaiting its boundary. A continuation's
		// unrelated PTS never restamps this AU.
		for lead in [false, true] {
			for prefix in [&[0, 0, 1][..], &[0, 0, 0, 1][..]] {
				let data = [prefix, &[0x65, 0x80, 0xab, 0xcd]].concat();
				for cut in 1..data.len() {
					let staging = Arc::default();
					let mut assembly = Assembly::new(Codec::Avc);
					let mut units = Vec::new();
					if lead {
						assembly
							.push(pending(&staging, &[0, 0, 1, 0x65, 0x80, 0x11], None))
							.unwrap();
					}
					assembly.push(pending(&staging, &data[..cut], Some(90_000))).unwrap();
					drain(&mut assembly, false, &mut units);
					if !lead {
						assert_eq!(staging.bytes.load(Ordering::Relaxed), cut);
					}
					assembly.push(pending(&staging, &data[cut..], Some(180_000))).unwrap();
					drain(&mut assembly, false, &mut units);
					drain(&mut assembly, true, &mut units);
					assert_eq!(units.len(), 1 + usize::from(lead));
					let unit = units.last().unwrap();
					let owner = if prefix.len() == 4 && cut == 1 { 2 } else { 1 };
					assert_eq!(unit.pts.unwrap().as_secs().unwrap(), owner, "lead {lead} cut {cut}");
					assert_eq!(
						unit.data.as_ref(),
						[START_CODE.as_ref(), &[0x65, 0x80, 0xab, 0xcd]].concat()
					);
					if !lead {
						assert_eq!(staging.bytes.load(Ordering::Relaxed), unit.data.len());
					}
					drop(units);
					assembly.reset();
					assert_eq!(staging.bytes.load(Ordering::Relaxed), 0);
					assert_eq!(staging.units.load(Ordering::Relaxed), 0);
				}
			}
		}
	}

	#[test]
	fn every_standard_opener_starts_the_next_au() {
		let avc = [6, 7, 8, 9, 14, 15, 16, 17, 18].map(|kind| vec![kind]);
		let hevc = [32, 33, 34, 35, 39, 41, 44, 48, 55].map(|kind| vec![kind << 1, 0x01]);
		let cases = [
			(Codec::Avc, vec![0x65, 0x80], vec![0x61, 0x80], avc),
			(Codec::Hevc, vec![0x26, 0x01, 0x80], vec![0x02, 0x01, 0x80], hevc),
		];
		for (codec, first, next, openers) in cases {
			for opener in openers {
				let staging = Arc::default();
				let mut assembly = Assembly::new(codec);
				let data = [&[0, 0, 1][..], &first, &[0, 0, 1], &opener, &[0, 0, 1], &next].concat();
				assembly.push(pending(&staging, &data, Some(90_000))).unwrap();
				let mut units = Vec::new();
				drain(&mut assembly, true, &mut units);
				assert_eq!(units.len(), 2, "opener {opener:?}");
				assert_eq!(
					&units[1].data[..START_CODE.len() + opener.len()],
					[START_CODE.as_ref(), &opener].concat()
				);
			}
		}
	}

	/// An enhancement layer's picture and the non-VCL units before it ride in their base
	/// picture's AU, as `h265::Split` frames them, and only the base layer's EOS ends it.
	#[test]
	fn hevc_enhancement_layers_stay_in_the_base_access_unit() {
		// nuh_layer_id 1 sets 0x08 of the second header byte.
		let base = [0x26, 0x01, 0x80, 0xaa];
		let layered = [
			vec![0x40, 0x09, 0x01],       // VPS
			vec![0x42, 0x09, 0x01],       // SPS
			vec![0x44, 0x09, 0x01],       // PPS
			vec![0x46, 0x09, 0x50],       // AUD
			vec![0x4e, 0x09, 0x01],       // prefix SEI
			vec![0x48, 0x09, 0x01],       // EOS
			vec![0x26, 0x09, 0x80, 0xbb], // IDR, first slice segment
		];
		let next = [0x02, 0x01, 0x80, 0xcc];
		for nal in layered {
			let staging = Arc::default();
			let mut assembly = Assembly::new(Codec::Hevc);
			let data = [&[0, 0, 1][..], &base, &[0, 0, 1], &nal, &[0, 0, 1], &next].concat();
			assembly.push(pending(&staging, &data, Some(90_000))).unwrap();
			let mut units = Vec::new();
			drain(&mut assembly, true, &mut units);
			assert_eq!(units.len(), 2, "layer 1 {nal:02x?}");
			assert_eq!(
				units[0].data.as_ref(),
				[START_CODE.as_ref(), &base, &START_CODE, &nal].concat()
			);
			assert!(!units[0].end_sequence);
			assert_eq!(units[1].data.as_ref(), [START_CODE.as_ref(), &next].concat());
		}

		// A layer-1 EOS trailing the base EOS that closed the AU joins neither AU.
		let (eos, layered_eos) = ([0x48, 0x01], [0x48, 0x09]);
		let staging = Arc::default();
		let mut assembly = Assembly::new(Codec::Hevc);
		let data = [
			&[0, 0, 1][..],
			&base,
			&[0, 0, 1],
			&eos,
			&[0, 0, 1],
			&layered_eos,
			&[0, 0, 1],
			&next,
		]
		.concat();
		assembly.push(pending(&staging, &data, Some(90_000))).unwrap();
		let mut units = Vec::new();
		drain(&mut assembly, true, &mut units);
		assert_eq!(units.len(), 2);
		assert_eq!(
			units[0].data.as_ref(),
			[START_CODE.as_ref(), &base, &START_CODE, &eos].concat()
		);
		assert!(units[0].end_sequence);
		assert_eq!(units[1].data.as_ref(), [START_CODE.as_ref(), &next].concat());
	}

	/// A reserved VCL type opens no picture, as `h265::Split` frames it, even with the bit a
	/// first slice segment sets.
	#[test]
	fn hevc_reserved_vcl_types_open_no_access_unit() {
		let base = [0x26, 0x01, 0x80, 0xaa];
		let next = [0x02, 0x01, 0x80, 0xcc];
		for kind in [10u8, 15, 24, 31] {
			let reserved = [kind << 1, 0x01, 0x80];
			let staging = Arc::default();
			let mut assembly = Assembly::new(Codec::Hevc);
			let data = [&[0, 0, 1][..], &base, &[0, 0, 1], &reserved, &[0, 0, 1], &next].concat();
			assembly.push(pending(&staging, &data, Some(90_000))).unwrap();
			let mut units = Vec::new();
			drain(&mut assembly, true, &mut units);
			assert_eq!(units.len(), 2, "type {kind}");
			assert_eq!(
				units[0].data.as_ref(),
				[START_CODE.as_ref(), &base, &START_CODE, &reserved].concat()
			);
		}
	}

	/// A partition B or C whose partition A was lost joins no AU, and its PES stamp stays with
	/// the next AU that opens.
	#[test]
	fn avc_orphaned_data_partitions_are_dropped() {
		let (p, a, b, c, aud) = (
			[0x41, 0x80, 0x01],
			[0x62, 0x80, 0x11],
			[0x63, 0x80, 0x22],
			[0x64, 0x80, 0x33],
			[0x09, 0xf0, 0x00],
		);
		let annexb = |nals: &[&[u8]]| -> Vec<u8> {
			nals.iter()
				.flat_map(|nal| [START_CODE.as_ref(), nal].concat())
				.collect()
		};
		let staging = Arc::default();
		let mut assembly = Assembly::new(Codec::Avc);
		for (pts, nals) in [
			// Leading the stream, then behind an unpartitioned picture, then once an AUD has
			// opened the next AU.
			(9_000, &[&b[..], &c][..]),
			(90_000, &[&p]),
			(180_000, &[&b, &c]),
			(270_000, &[&a, &b, &c]),
			(360_000, &[&aud, &b, &c]),
			(450_000, &[&a, &b, &c]),
		] {
			assembly.push(pending(&staging, &annexb(nals), Some(pts))).unwrap();
		}
		let mut units = Vec::new();
		drain(&mut assembly, true, &mut units);
		let got: Vec<_> = units
			.iter()
			.map(|unit| (unit.pts.unwrap().as_micros().unwrap(), unit.data.to_vec()))
			.collect();
		assert_eq!(
			got,
			[
				(1_000_000, annexb(&[&p])),
				(3_000_000, annexb(&[&a, &b, &c])),
				(4_000_000, annexb(&[&aud, &a, &b, &c])),
			]
		);
	}

	/// Back-to-back start codes frame an empty NAL, which is refused rather than classified.
	#[test]
	fn an_empty_nal_is_refused() {
		for codec in [Codec::Avc, Codec::Hevc] {
			let staging = Arc::default();
			let mut assembly = Assembly::new(codec);
			assembly
				.push(pending(&staging, &[0, 0, 1, 0, 0, 1, 0x41, 0x80], Some(90_000)))
				.unwrap();
			assert!(assembly.next(true).is_err());
		}
	}

	/// Data partitions B and C open with slice_id, whose 0 sets the bit first_mb_in_slice 0
	/// would, yet belong to the picture their partition A began.
	#[test]
	fn avc_data_partitions_b_and_c_stay_with_their_picture() {
		let picture = [
			&[0, 0, 1, 0x62, 0x80, 0x11][..],
			&[0, 0, 1, 0x63, 0x80, 0x22],
			&[0, 0, 1, 0x64, 0x80, 0x33],
		]
		.concat();
		let staging = Arc::default();
		let mut assembly = Assembly::new(Codec::Avc);
		assembly
			.push(pending(&staging, &[&picture[..], &picture].concat(), Some(90_000)))
			.unwrap();
		let mut units = Vec::new();
		drain(&mut assembly, true, &mut units);
		assert_eq!(units.len(), 2);
		let expected = [
			START_CODE.as_ref(),
			&[0x62, 0x80, 0x11],
			&START_CODE,
			&[0x63, 0x80, 0x22],
			&START_CODE,
			&[0x64, 0x80, 0x33],
		]
		.concat();
		for unit in &units {
			assert_eq!(unit.data.as_ref(), expected);
		}
	}

	#[test]
	fn tiny_pes_fragments_release_spent_stamp_metadata() {
		let staging = Arc::default();
		let mut assembly = Assembly::new(Codec::Avc);
		let data = [&[0, 0, 1, 0x65, 0x80][..], &vec![0xff; 4096]].concat();
		for (i, byte) in data.iter().enumerate() {
			assembly
				.push(pending(&staging, &[*byte], Some(if i == 0 { 90_000 } else { 180_000 })))
				.unwrap();
			assert!(assembly.next(false).unwrap().is_none());
			// At most three possible prefix bytes, one scanned byte range,
			// and the current AU's stamp remain independently owned.
			assert!(staging.units.load(Ordering::Relaxed) <= 5);
		}
		assembly
			.push(pending(&staging, &[0, 0, 1, 0x65, 0x80], Some(270_000)))
			.unwrap();
		let first = assembly.next(false).unwrap().unwrap();
		assert_eq!(first.pts.unwrap().as_secs().unwrap(), 1);
		assert_eq!(&first.data[4..], &data[3..]);
		let second = assembly.next(true).unwrap().unwrap();
		assert_eq!(second.pts.unwrap().as_secs().unwrap(), 3);
		drop((first, second));
		assembly.reset();
		assert_eq!(staging.bytes.load(Ordering::Relaxed), 0);
		assert_eq!(staging.units.load(Ordering::Relaxed), 0);
	}

	#[test]
	fn a_pes_opening_mid_nal_is_acquired_at_its_first_start_code() {
		// The orphan bytes end in a partial start code the next PES completes, at a join and
		// after a break alike.
		for reset in [false, true] {
			let staging = Arc::default();
			let mut assembly = Assembly::new(Codec::Avc);
			if reset {
				assembly
					.push(pending(&staging, &[0, 0, 1, 0x65, 0x80, 0x11], Some(90_000)))
					.unwrap();
				assert!(assembly.next(false).unwrap().is_none());
				assembly.reset();
			}
			assembly
				.push(pending(&staging, &[0x9a, 0xbc, 0xde, 0xf0, 0, 0, 0], Some(180_000)))
				.unwrap();
			assert!(assembly.next(false).unwrap().is_none());
			assert_eq!(
				staging.bytes.load(Ordering::Relaxed),
				3,
				"only a possible start code is kept"
			);
			assembly.push(pending(&staging, &[1, 0x65, 0x80, 0x22], None)).unwrap();
			let unit = assembly
				.next(true)
				.unwrap()
				.expect("the picture after the orphan bytes");
			assert_eq!(unit.data.as_ref(), [START_CODE.as_ref(), &[0x65, 0x80, 0x22]].concat());
			assert_eq!(unit.pts.unwrap().as_secs().unwrap(), 2, "its PES's timestamp");
			drop(unit);
			assembly.reset();
			assert_eq!(staging.bytes.load(Ordering::Relaxed), 0);
			assert_eq!(staging.units.load(Ordering::Relaxed), 0);
		}
	}

	#[test]
	fn lost_tail_releases_bytes_stamps_and_clock() {
		let staging = Arc::default();
		let mut assembly = Assembly::new(Codec::Avc);
		assembly
			.push(pending(&staging, &[0, 0, 1, 0x65, 0x80], Some(90_000)))
			.unwrap();
		assert!(assembly.next(false).unwrap().is_none());
		assembly.reset();
		assert_eq!(staging.bytes.load(Ordering::Relaxed), 0);
		assert_eq!(staging.units.load(Ordering::Relaxed), 0);
		assembly.push(pending(&staging, &[0, 0, 1, 0x65, 0x80], None)).unwrap();
		let unit = assembly.next(true).unwrap().unwrap();
		assert!(unit.pts.is_none());
	}
}
