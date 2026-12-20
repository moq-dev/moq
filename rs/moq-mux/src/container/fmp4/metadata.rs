//! Inspect framing and expanding counts without building mp4-atom's metadata tree.
//!
//! The traversal follows the pinned dependency's Any dispatch, including boxes it discards.
//! Changes to that dispatch need matching preflight coverage when the dependency is upgraded.

use mp4_atom::{Decode, FourCC, Header};

use super::{Error, FRAGMENT_SAMPLE_BASE, MAX_FRAGMENT_SAMPLES, MAX_METADATA_BYTES, MAX_TRACKS, Result};

/// Check every box, including ones a caller or mp4-atom will discard.
pub(crate) fn check(data: &[u8]) -> Result<()> {
	let mut scan = Scan::default();
	scan.boxes(data, Namespace::Any)?;
	scan.finish(data.len())
}

/// Check a regular MP4's trailing `moov`, whose sample tables grow with the recording and which
/// holds a track more than the import limit when a recording at it gains a chapter track, so
/// no box is refused for its size or its tracks: only for nesting and expanding counts.
pub(crate) fn check_unbounded(data: &[u8]) -> Result<()> {
	let mut scan = Scan {
		unbounded: true,
		..Scan::default()
	};
	scan.boxes(data, Namespace::Any)?;
	scan.finish(data.len())
}

/// Check a body already framed by the streaming importer.
pub(super) fn body(kind: FourCC, data: &[u8]) -> Result<()> {
	let mut scan = Scan::default();
	scan.body(kind, data)?;
	scan.finish(data.len())
}

#[derive(Clone, Copy)]
enum Namespace {
	Any,
	/// The children of a visual sample entry, which may also hold spatial boxes.
	Visual,
	Udta,
	Mebx,
	Keys,
}

#[derive(Default)]
struct Scan {
	samples: u64,
	groups: u64,
	tracks: usize,
	any_bytes: u64,
	/// Whether a box is never refused for its size alone.
	unbounded: bool,
	// Valid MP4 nesting never repeats a container along one path. Refuse cycles before
	// mp4-atom's recursive decoder can turn an input-sized tree into call-stack exhaustion.
	parents: Vec<FourCC>,
}

impl Scan {
	/// Check the counts gathered from `len` bytes of metadata.
	fn finish(self, len: usize) -> Result<()> {
		if self.samples > MAX_FRAGMENT_SAMPLES.min(FRAGMENT_SAMPLE_BASE + len as u64) {
			return Err(Error::TooManySamples(self.samples));
		}
		if self.groups > MAX_FRAGMENT_SAMPLES {
			return Err(Error::mp4(mp4_atom::Error::TooLarge(b"sgpd".into())));
		}
		if !self.unbounded && self.tracks > MAX_TRACKS {
			return Err(Error::TooManyTracks(self.tracks));
		}
		Ok(())
	}

	fn boxes(&mut self, mut data: &[u8], namespace: Namespace) -> Result<()> {
		while !data.is_empty() {
			// mp4-atom drains any remainder shorter than a box header as trailing padding.
			if data.len() < 8 {
				break;
			}
			let (header, body) = next(&mut data, self.unbounded)?;
			// These containers retain full Any values even for tiny leaves. Account for their
			// in-memory entries, since a byte bound alone permits far more than a tenfold parse.
			if self
				.parents
				.last()
				.is_some_and(|kind| matches!(kind.as_ref(), b"meta" | b"ipco"))
			{
				self.retain(header.kind, 1, std::mem::size_of::<mp4_atom::Any>())?;
			}
			match namespace {
				Namespace::Udta if header.kind.as_ref() != b"meta" => {}
				Namespace::Mebx if header.kind.as_ref() == b"keys" => self.boxes(body, Namespace::Keys)?,
				Namespace::Keys => self.boxes(body, Namespace::Any)?,
				// Not in Any: the entry keeps them in its boxed Spatial, or a repeat verbatim as an Any.
				Namespace::Visual if matches!(header.kind.as_ref(), b"st3d" | b"sv3d" | b"vexu" | b"hfov") => {
					let size = std::mem::size_of::<mp4_atom::Spatial>() + std::mem::size_of::<mp4_atom::Any>();
					self.retain(header.kind, 1, size)?;
					self.spatial(header.kind, body)?;
				}
				_ => self.body(header.kind, body)?,
			}
		}
		Ok(())
	}

	fn retain(&mut self, kind: FourCC, count: u64, size: usize) -> Result<()> {
		self.any_bytes += count * size as u64;
		if self.any_bytes > MAX_METADATA_BYTES as u64 {
			return Err(Error::mp4(mp4_atom::Error::TooLarge(kind)));
		}
		Ok(())
	}

	fn body(&mut self, kind: FourCC, mut data: &[u8]) -> Result<()> {
		if kind.as_ref() == b"trak" {
			self.tracks += 1;
		}
		let namespace = match kind.as_ref() {
			b"trun" => {
				u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?; // version and flags
				self.samples += u64::from(u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?);
				return Ok(());
			}
			b"sgpd" => {
				self.groups += sgpd(data)?;
				return Ok(());
			}
			b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf" | b"edts" | b"mvex" | b"moof" | b"traf"
			| b"mfra" | b"iprp" | b"ipco" => Namespace::Any,
			b"udta" => Namespace::Udta,
			b"meta" => {
				// QuickTime omits the full-box prefix, with hdlr immediately after the header.
				if data.get(4..8) != Some(b"hdlr") {
					take(&mut data, 4)?;
				}
				Namespace::Any
			}
			b"stsd" => {
				u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?; // full-box prefix
				let count = u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?;
				self.retain(kind, count.into(), std::mem::size_of::<mp4_atom::Codec>())?;
				Namespace::Any
			}
			b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"vp08" | b"vp09" | b"av01" | b"jpeg" | b"uncv" => {
				take(&mut data, 78)?; // VisualSampleEntry
				Namespace::Visual
			}
			b"mp4a" | b".mp3" | b"Opus" | b"fLaC" | b"ac-3" | b"ec-3" | b"sowt" | b"twos" | b"lpcm" | b"ipcm"
			| b"fpcm" | b"in24" | b"in32" | b"fl32" | b"fl64" | b"s16l" => {
				// Includes the variable-sized QuickTime v1/v2 fields; this decoder allocates nothing.
				mp4_atom::Audio::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?;
				Namespace::Any
			}
			b"samr" => {
				take(&mut data, 28)?; // AMRSampleEntry
				Namespace::Any
			}
			b"wvtt" | b"evte" => {
				take(&mut data, 8)?; // SampleEntry
				Namespace::Any
			}
			b"mebx" => {
				take(&mut data, 8)?;
				Namespace::Mebx
			}
			b"tx3g" => {
				take(&mut data, 38)?; // SampleEntry and text defaults
				Namespace::Any
			}
			b"mett" | b"metx" => {
				take(&mut data, 8)?;
				for _ in 0..if kind.as_ref() == b"mett" { 2 } else { 3 } {
					// Its string decoder accepts EOF as well as a NUL terminator.
					let size = data.iter().position(|&b| b == 0).map_or(data.len(), |end| end + 1);
					take(&mut data, size)?;
				}
				Namespace::Any
			}
			b"urim" => {
				take(&mut data, 8)?;
				next(&mut data, self.unbounded)?; // the typed URIBox, not Any
				Namespace::Any
			}
			// Leaves and private namespaces do not dispatch their bytes through Any. In particular,
			// mdat, wave, ilst and codec descriptions may contain arbitrary box-looking bytes.
			_ => return Ok(()),
		};
		if self.parents.contains(&kind) {
			return Err(Error::mp4(mp4_atom::Error::InvalidCombination(
				"recursive metadata boxes",
			)));
		}
		self.parents.push(kind);
		self.boxes(data, namespace)?;
		self.parents.pop();
		Ok(())
	}

	/// Count the children of a spatial box, which mp4-atom frames by header instead of Any.
	///
	/// Each child fills a slot or is kept verbatim as an Any, so each is charged as one. A box whose
	/// children do not frame is kept whole rather than refused, so the count stops there too.
	fn spatial(&mut self, kind: FourCC, mut data: &[u8]) -> Result<()> {
		if !matches!(
			kind.as_ref(),
			b"sv3d" | b"vexu" | b"proj" | b"eyes" | b"pack" | b"cams" | b"cmfy"
		) {
			return Ok(());
		}
		while data.len() >= 8 {
			let Ok((header, body)) = next(&mut data, self.unbounded) else {
				break;
			};
			self.retain(header.kind, 1, std::mem::size_of::<mp4_atom::Any>())?;
			// Only these children decode their own; the fixed nesting also bounds the recursion.
			if matches!(
				(kind.as_ref(), header.kind.as_ref()),
				(b"sv3d", b"proj") | (b"vexu", b"eyes" | b"pack" | b"proj") | (b"eyes", b"cams" | b"cmfy")
			) {
				self.spatial(header.kind, body)?;
			}
		}
		Ok(())
	}
}

/// Split a complete box without copying its body or trusting a narrowed 64-bit size.
fn next<'a>(data: &mut &'a [u8], unbounded: bool) -> Result<(Header, &'a [u8])> {
	let size = u32::decode(data).map_err(crate::container::isobmff::Error::mp4)?;
	let kind = FourCC::decode(data).map_err(crate::container::isobmff::Error::mp4)?;
	let size = match size {
		0 => data.len(),
		1 => usize::try_from(
			u64::decode(data)
				.map_err(crate::container::isobmff::Error::mp4)?
				.checked_sub(16)
				.ok_or(mp4_atom::Error::InvalidSize)
				.map_err(crate::container::isobmff::Error::mp4)?,
		)
		.map_err(|_| mp4_atom::Error::InvalidSize)
		.map_err(crate::container::isobmff::Error::mp4)?,
		_ => size
			.checked_sub(8)
			.ok_or(mp4_atom::Error::InvalidSize)
			.map_err(crate::container::isobmff::Error::mp4)? as usize,
	};
	// Media has a transport-owned payload bound and is never expanded as metadata.
	if !unbounded && kind.as_ref() != b"mdat" && size > MAX_METADATA_BYTES {
		return Err(Error::MetadataTooLarge {
			kind: kind.to_string(),
			size,
		});
	}
	Ok((Header { kind, size: Some(size) }, take(data, size)?))
}

fn take<'a>(data: &mut &'a [u8], size: usize) -> Result<&'a [u8]> {
	let (body, rest) = data
		.split_at_checked(size)
		.ok_or(mp4_atom::Error::OutOfBounds)
		.map_err(crate::container::isobmff::Error::mp4)?;
	*data = rest;
	Ok(body)
}

// Count descriptions across boxes before allocating the metadata tree.
fn sgpd(mut data: &[u8]) -> Result<u64> {
	let version = u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)? >> 24;
	take(&mut data, 4)?; // grouping_type
	if version >= 1 {
		take(&mut data, 4)?; // default_length
	}
	if version >= 2 {
		take(&mut data, 4)?; // default_group_description_index
	}
	let count = u32::decode(&mut data).map_err(crate::container::isobmff::Error::mp4)?;
	Ok(count.into())
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;
	use bytes::Bytes;
	use mp4_atom::Encode;

	#[test]
	fn all_top_level_headers_are_checked() {
		for kind in [b"moov", b"moof", b"trun", b"free", b"zzzz"] {
			for extended in [false, true] {
				let size = MAX_METADATA_BYTES + 1;
				let mut data = if extended { 1u32 } else { (size + 8) as u32 }.to_be_bytes().to_vec();
				data.extend_from_slice(kind);
				if extended {
					data.extend_from_slice(&((size + 16) as u64).to_be_bytes());
				}
				assert!(matches!(check(&data), Err(Error::MetadataTooLarge { size: refused, .. }) if refused == size));
			}
			let mut data = boxed(kind, &vec![0; MAX_METADATA_BYTES + 1]);
			data[..4].fill(0); // the body extends to the end of the input
			assert!(matches!(check(&data), Err(Error::MetadataTooLarge { .. })));
		}
		// Media stays under the transport's payload bound rather than the metadata bound.
		check(&boxed(b"mdat", &vec![0; MAX_METADATA_BYTES + 1])).unwrap();
	}

	/// A finished file's `moov` grows with the recording, past the size a received one may
	/// have, and is still checked for its nesting.
	#[test]
	fn a_trailing_moov_is_not_refused_for_its_size() {
		let big = boxed(b"moov", &vec![0; MAX_METADATA_BYTES + 1]);
		assert!(matches!(check(&big), Err(Error::MetadataTooLarge { .. })));
		check_unbounded(&big).unwrap();

		// A table of any length inside nested boxes, as a long recording's `stsz` is.
		let stbl = boxed(b"stbl", &boxed(b"stsz", &vec![0; 4 * MAX_METADATA_BYTES]));
		check_unbounded(&boxed(
			b"moov",
			&boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &stbl))),
		))
		.unwrap();

		// Nesting a container inside itself is still refused.
		let nested = boxed(b"moov", &boxed(b"moov", &boxed(b"moov", &[])));
		assert!(check_unbounded(&nested).is_err());

		// A recording at the import's track limit gains a chapter track.
		let traks = boxed(b"moov", &boxed(b"trak", &[]).repeat(MAX_TRACKS + 1));
		assert!(matches!(check(&traks), Err(Error::TooManyTracks(_))));
		check_unbounded(&traks).unwrap();
	}

	fn inherited(count: u32) -> Vec<u8> {
		let mut body = vec![0; 4];
		body.extend_from_slice(&count.to_be_bytes());
		boxed(b"trun", &body)
	}

	#[test]
	fn counts_are_checked_across_runs_and_tracks_before_parsing() {
		// A field-less run stores only a count, so a short moof gets one sample per byte past the base.
		let short = |count| check(&boxed(b"moof", &boxed(b"traf", &inherited(count))));
		let fit = (FRAGMENT_SAMPLE_BASE as usize + boxed(b"moof", &boxed(b"traf", &inherited(0))).len()) as u32;
		short(fit).unwrap();
		assert!(matches!(short(fit + 1), Err(Error::TooManySamples(count)) if count == u64::from(fit) + 1));

		// Bytes the moof carries, here a padding box, pay for samples up to the cap, which sums
		// across runs and tracks.
		let half = (MAX_FRAGMENT_SAMPLES / 2) as u32;
		let mut data = boxed(b"free", &vec![0; MAX_FRAGMENT_SAMPLES as usize]);
		data.extend(boxed(b"traf", &inherited(half)));
		data.extend(boxed(b"traf", &inherited(half)));
		check(&boxed(b"moof", &data)).unwrap();
		data.extend(boxed(b"traf", &inherited(1)));
		assert!(
			matches!(check(&boxed(b"moof", &data)), Err(Error::TooManySamples(count)) if count == MAX_FRAGMENT_SAMPLES + 1)
		);
		// A known box is expanded even when it appears outside its normal parent.
		assert!(matches!(check(&inherited(u32::MAX)), Err(Error::TooManySamples(_))));
	}

	#[test]
	fn nested_counts_respect_box_namespaces_and_sample_entry_prefixes() {
		let run = inherited(u32::MAX);
		let mut avc = vec![0; 78];
		avc.extend_from_slice(&run);
		let avc = boxed(b"avc1", &avc);
		let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
		stsd.extend(avc);
		let stsd = boxed(b"stsd", &stsd);
		assert!(matches!(check(&stsd), Err(Error::TooManySamples(_))));
		for kind in [b"mdat", b"zzzz", b"ilst", b"wave", b"udta"] {
			// These bytes are private data, not Any children.
			check(&boxed(kind, &run)).unwrap();
		}
		for full in [false, true] {
			let mut meta = if full { vec![0; 4] } else { Vec::new() };
			mp4_atom::Hdlr::default().encode(&mut meta).unwrap();
			meta.extend(&run);
			assert!(matches!(check(&boxed(b"meta", &meta)), Err(Error::TooManySamples(_))));
		}
	}

	#[test]
	fn trailing_padding_matches_the_dependency() {
		for size in 1..8 {
			let mut body = Vec::new();
			mp4_atom::Mfhd { sequence_number: 1 }.encode(&mut body).unwrap();
			body.resize(body.len() + size, 0x5a);
			let data = boxed(b"moof", &body);
			mp4_atom::Any::decode(&mut data.as_slice()).unwrap();
			check(&data).unwrap();
		}
	}

	#[test]
	fn metadata_strings_match_the_dependency_at_end_of_box() {
		for kind in [b"mett", b"metx"] {
			for strings in [b"".as_slice(), b"text/plain", b"\0text/plain", b"\0text/plain\0"] {
				let mut body = vec![0; 8];
				body.extend_from_slice(strings);
				let data = boxed(kind, &body);
				mp4_atom::Any::decode(&mut data.as_slice()).unwrap();
				check(&data).unwrap();
			}
		}
	}

	#[test]
	fn zero_byte_entries_cannot_amplify() {
		for version in 0..=3 {
			let mut data = vec![version, 0, 0, 0];
			data.extend_from_slice(b"roll");
			if version >= 1 {
				data.extend_from_slice(&0u32.to_be_bytes());
			}
			if version >= 2 {
				data.extend_from_slice(&0u32.to_be_bytes());
			}
			data.extend_from_slice(&1u32.to_be_bytes());
			assert!(mp4_atom::Any::decode(&mut boxed(b"sgpd", &data).as_slice()).is_err());
		}
		for version in 0..=2 {
			for count in [1u16, 2] {
				let mut data = vec![version, 0, 0, 0, 0, 0];
				if version < 2 {
					data.extend_from_slice(&1u16.to_be_bytes());
				} else {
					data.extend_from_slice(&1u32.to_be_bytes());
				}
				data.extend_from_slice(&vec![
					0;
					if version == 0 {
						4
					} else if version == 1 {
						6
					} else {
						8
					}
				]);
				data.extend_from_slice(&count.to_be_bytes());
				assert_eq!(
					mp4_atom::Any::decode(&mut boxed(b"iloc", &data).as_slice()).is_ok(),
					count == 1
				);
			}
		}
	}

	#[test]
	fn recursive_metadata_is_refused_before_the_recursive_decoder() {
		let data = boxed(
			b"moov",
			&boxed(b"meta", &{
				let mut data = vec![0; 4];
				mp4_atom::Hdlr::default().encode(&mut data).unwrap();
				data.extend(boxed(b"moov", &[]));
				data
			}),
		);
		assert!(check(&data).is_err());
	}

	#[test]
	fn spatial_children_are_counted_where_the_dependency_keeps_them() {
		let mut avc1 = Vec::new();
		mp4_atom::Avc1 {
			avcc: mp4_atom::Avcc {
				configuration_version: 1,
				avc_profile_indication: 66,
				length_size: 4,
				..Default::default()
			},
			..Default::default()
		}
		.encode(&mut avc1)
		.unwrap();
		let entry = |spatial: &[u8]| {
			let mut body = avc1[8..].to_vec();
			body.extend_from_slice(spatial);
			let data = boxed(b"avc1", &body);
			let decoded = mp4_atom::Any::decode(&mut data.as_slice()).is_ok();
			(decoded, check(&data))
		};
		let children = |count: usize| (0..count).flat_map(|_| boxed(b"free", &[])).collect::<Vec<_>>();
		let budget = MAX_METADATA_BYTES / std::mem::size_of::<mp4_atom::Any>();
		// Every container in the fixed nesting keeps its unmodelled children, as do repeats.
		for nested in [
			boxed(b"sv3d", &boxed(b"proj", &children(budget))),
			boxed(b"vexu", &boxed(b"pack", &children(budget))),
			boxed(b"vexu", &boxed(b"eyes", &boxed(b"cams", &children(budget)))),
			boxed(b"vexu", &boxed(b"eyes", &boxed(b"cmfy", &children(budget)))),
			boxed(b"st3d", &[]).repeat(budget),
		] {
			let (decoded, checked) = entry(&nested);
			assert!(decoded);
			assert!(
				matches!(checked, Err(Error::Mp4(err)) if matches!(err.downcast_ref(), Some(mp4_atom::Error::TooLarge(_))))
			);
		}
		// A few are accepted, as are children that do not frame: the dependency keeps those whole.
		let mut truncated = 100u32.to_be_bytes().to_vec();
		truncated.extend_from_slice(b"free");
		for spatial in [
			boxed(b"vexu", &boxed(b"eyes", &boxed(b"cams", &children(16)))),
			boxed(b"vexu", &truncated),
			boxed(b"sv3d", &boxed(b"proj", &truncated)),
		] {
			assert!(matches!(entry(&spatial), (true, Ok(()))));
		}
		// Kinds nested where the dependency does not decode them are kept whole, not descended into.
		let deep = (0..4096).fold(Vec::new(), |inner, _| boxed(b"eyes", &inner));
		assert!(matches!(entry(&boxed(b"vexu", &boxed(b"eyes", &deep))), (true, Ok(()))));
	}

	/// Typed lists the preflight leaves unbounded expand by about tenfold, within the held bound.
	#[test]
	fn accepted_lists_stay_within_the_held_bound() {
		let fill = |prefix: Vec<u8>, entry: &[u8]| {
			let mut data = prefix;
			let count = (MAX_METADATA_BYTES - 256 - data.len()) / entry.len();
			for _ in 0..count {
				data.extend_from_slice(entry);
			}
			(data, count as u32)
		};
		// Minimal item entries in an iinf, each a 21-byte infe.
		let (mut iinf, count) = fill(
			vec![1, 0, 0, 0, 0, 0, 0, 0],
			&boxed(b"infe", b"\x02\0\0\0\0\x01\0\0zzzz\0"),
		);
		iinf[4..8].copy_from_slice(&count.to_be_bytes());
		let mut meta = vec![0; 4];
		mp4_atom::Hdlr::default().encode(&mut meta).unwrap();
		meta.extend(boxed(b"iinf", &iinf));
		// Empty parameter sets in hvcC arrays, at most 65,535 to an array.
		let mut hvcc = vec![1];
		hvcc.extend_from_slice(&[0; 21]);
		let arrays = (MAX_METADATA_BYTES - 256) / (3 + 2 * 65_535);
		hvcc.push(arrays as u8);
		for _ in 0..arrays {
			hvcc.push(32);
			hvcc.extend_from_slice(&65_535u16.to_be_bytes());
			hvcc.resize(hvcc.len() + 2 * 65_535, 0);
		}
		let mut hvc1 = vec![0; 78];
		hvc1.extend(boxed(b"hvcC", &hvcc));
		// Empty FLAC Vorbis comments.
		let (mut comments, count) = fill(vec![0; 8], &[0; 4]);
		comments[4..8].copy_from_slice(&count.to_le_bytes());
		let mut dfla = vec![0; 4];
		dfla.extend_from_slice(&(0x8400_0000 | comments.len() as u32).to_be_bytes());
		dfla.extend(comments);
		let mut flac = vec![0; 28];
		flac.extend(boxed(b"dfLa", &dfla));
		for data in [boxed(b"meta", &meta), boxed(b"hvc1", &hvc1), boxed(b"fLaC", &flac)] {
			let data = boxed(b"moov", &data);
			check(&data).unwrap();
			let (_, usage) = crate::allocation::measure(|| mp4_atom::Any::decode(&mut data.as_slice()));
			assert!(usage.peak <= super::super::MAX_HELD_BYTES, "held {} bytes", usage.peak);
		}
	}

	pub(crate) fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
		let mut data = Vec::new();
		mp4_atom::Header {
			kind: kind.into(),
			size: Some(body.len()),
		}
		.encode(&mut data)
		.unwrap();
		data.extend_from_slice(body);
		data
	}

	pub(crate) fn attacks(kind: &[u8; 4]) -> Vec<(&'static str, Bytes)> {
		// A four-byte entry becomes a forty-byte TrunEntry, even when its caller discards it.
		let count = super::super::MAX_METADATA_BYTES / 2;
		let mut run = vec![0, 0, 2, 0];
		run.extend_from_slice(&(count as u32).to_be_bytes());
		run.resize(8 + count * 4, 0);
		let run = boxed(b"trun", &run);
		// Unknown v0 descriptions consume no input after the first entry.
		let mut group = b"\0\0\0\0roll".to_vec();
		group.extend_from_slice(&(count as u32).to_be_bytes());
		let group = boxed(b"sgpd", &group);
		// A vector of Any values also amplifies tiny, otherwise harmless boxes.
		let mut meta = vec![0; 4];
		mp4_atom::Hdlr::default().encode(&mut meta).unwrap();
		for _ in 0..65_536 {
			meta.extend(boxed(b"free", &[]));
		}
		let meta = boxed(b"meta", &meta);
		let mut codecs = vec![0; 4];
		codecs.extend_from_slice(&65_536u32.to_be_bytes());
		for _ in 0..65_536 {
			codecs.extend(boxed(b"free", &[]));
		}
		let codecs = boxed(b"stsd", &codecs);
		// Spatial boxes keep each unmodelled child as an Any, outside Any's own dispatch.
		let mut spatial = Vec::new();
		for _ in 0..65_536 {
			spatial.extend(boxed(b"free", &[]));
		}
		let mut entry = vec![0; 78];
		entry.extend(boxed(b"vexu", &boxed(b"eyes", &spatial)));
		let entry = boxed(b"avc1", &entry);
		vec![
			("large body", boxed(kind, &run).into()),
			("small body, large count", boxed(kind, &group).into()),
			("many tiny boxes", boxed(kind, &meta).into()),
			("many tiny codec entries", boxed(kind, &codecs).into()),
			("many tiny spatial children", boxed(kind, &entry).into()),
		]
	}

	pub(crate) fn measure(name: &str, decode: impl FnOnce() -> bool) -> bool {
		let (refused, usage) = crate::allocation::measure(decode);
		eprintln!("{name}: peak {} bytes", usage.peak);
		refused && usage.peak <= super::super::MAX_HELD_BYTES
	}
}
