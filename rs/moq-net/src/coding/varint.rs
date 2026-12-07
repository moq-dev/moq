//! Variable-length integers: QUIC's two-bit length tag, and moq-transport's leading ones.
//!
//! A varint is a wire encoding of a plain `u64`, not a type. The codec works on the two
//! `u32` halves so it never needs 64-bit bitwise math, which a JavaScript `number`
//! cannot do.

use thiserror::Error;

use super::{DecodeError, EncodeError};
use crate::{Draft, Version, ietf, lite};

/// The number does not fit the target: a varint wire form or a narrower integer.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Error)]
#[error("value out of range")]
pub struct BoundsExceeded;

/// The largest value the QUIC form can carry: `2^62 - 1`.
pub(crate) const MAX_QUIC: u64 = (1 << 62) - 1;

/// The longest varint either form decodes, minimal or not: the leading-ones form's 9 bytes,
/// past QUIC's 8.
pub(crate) const MAX_LEN: usize = 9;

/// How a protocol version lays out a varint on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
	/// QUIC's two-bit length tag, up to [`MAX_QUIC`].
	Quic,
	/// Leading one bits count the length, up to `u64::MAX`.
	LeadingOnes,
}

impl From<lite::Version> for Form {
	fn from(version: lite::Version) -> Self {
		match version {
			lite::Version::Lite01
			| lite::Version::Lite02
			| lite::Version::Lite03
			| lite::Version::Lite04
			| lite::Version::Lite05
			| lite::Version::Lite06 => Self::Quic,
			// Lite-07 is reached through its ALPN or a SETUP hand-off, so the form is known
			// before the first byte of any lite-07 stream.
			_ => Self::LeadingOnes,
		}
	}
}

impl From<ietf::Version> for Form {
	fn from(_: ietf::Version) -> Self {
		Self::LeadingOnes
	}
}

impl From<Version> for Form {
	fn from(version: Version) -> Self {
		match version {
			Version(Draft::Lite(v)) => v.into(),
			Version(Draft::Ietf(v)) => v.into(),
		}
	}
}

/// The high and low 32 bits: the only place the codec splits a `u64`.
const fn to_halves(value: u64) -> (u32, u32) {
	((value >> 32) as u32, value as u32)
}

/// The inverse of [`to_halves`].
const fn from_halves(hi: u32, lo: u32) -> u64 {
	((hi as u64) << 32) | lo as u64
}

/// The bytes `value` takes on the wire in `form`, or [`BoundsExceeded`] if it does not fit.
pub(crate) fn size(value: u64, form: Form) -> Result<usize, BoundsExceeded> {
	let (hi, lo) = to_halves(value);
	Ok(match form {
		Form::Quic if hi == 0 && lo < 1 << 6 => 1,
		Form::Quic if hi == 0 && lo < 1 << 14 => 2,
		Form::Quic if hi == 0 && lo < 1 << 30 => 4,
		Form::Quic if hi < 1 << 30 => 8,
		Form::Quic => return Err(BoundsExceeded),
		Form::LeadingOnes if hi == 0 && lo < 1 << 7 => 1,
		Form::LeadingOnes if hi == 0 && lo < 1 << 14 => 2,
		Form::LeadingOnes if hi == 0 && lo < 1 << 21 => 3,
		Form::LeadingOnes if hi == 0 && lo < 1 << 28 => 4,
		Form::LeadingOnes if hi < 1 << 3 => 5,
		Form::LeadingOnes if hi < 1 << 10 => 6,
		// The 7-byte form is skipped: one byte longer, but legal on every draft.
		Form::LeadingOnes if hi < 1 << 24 => 8,
		Form::LeadingOnes => 9,
	})
}

/// Append the minimal encoding of `value` in `form`.
///
/// Fails past [`MAX_QUIC`] in the QUIC form, writing nothing.
#[inline(always)]
pub(super) fn write(value: u64, form: Form, out: &mut Vec<u8>) -> Result<(), BoundsExceeded> {
	match form {
		Form::Quic => write_quic(value, out),
		Form::LeadingOnes => {
			write_leading_ones(value, out);
			Ok(())
		}
	}
}

// Each arm below is a fixed-size write or read, which is what keeps the codec as fast as
// a hand-rolled `put_u16`/`get_u32`. The varint path is `inline(always)` from
// `Encoder::varint`/`Decoder::varint` down: left to LLVM's heuristics it stays a call
// whose `Result<u64, DecodeError>` goes through memory, which doubles the cost of a varint
// in a tight loop. The QUIC read is an if-chain rather than a `match` on the tag: the jump
// table measured ~35% slower on a mixed-length stream. The reads name every byte rather
// than bind a `lo @ ..` subslice, which Kani rejects (a codegen crash in 0.68.0, since
// "Sub-array binding is not currently supported": https://github.com/model-checking/kani/issues/707).

#[inline(always)]
fn write_quic(value: u64, out: &mut Vec<u8>) -> Result<(), BoundsExceeded> {
	let (hi, lo) = to_halves(value);
	if hi == 0 && lo < 1 << 6 {
		out.push(lo as u8);
	} else if hi == 0 && lo < 1 << 14 {
		out.extend_from_slice(&(0x4000 | lo as u16).to_be_bytes());
	} else if hi == 0 && lo < 1 << 30 {
		out.extend_from_slice(&(0x8000_0000 | lo).to_be_bytes());
	} else if hi < 1 << 30 {
		let [a, b, c, d] = (0xc000_0000 | hi).to_be_bytes();
		let [e, f, g, h] = lo.to_be_bytes();
		out.extend_from_slice(&[a, b, c, d, e, f, g, h]);
	} else {
		return Err(BoundsExceeded);
	}
	Ok(())
}

#[inline(always)]
fn write_leading_ones(value: u64, out: &mut Vec<u8>) {
	let (hi, lo) = to_halves(value);
	let [a, b, c, d] = lo.to_be_bytes();
	if hi == 0 && lo < 1 << 7 {
		out.push(d);
	} else if hi == 0 && lo < 1 << 14 {
		out.extend_from_slice(&[0x80 | c, d]);
	} else if hi == 0 && lo < 1 << 21 {
		out.extend_from_slice(&[0xc0 | b, c, d]);
	} else if hi == 0 && lo < 1 << 28 {
		out.extend_from_slice(&[0xe0 | a, b, c, d]);
	} else if hi < 1 << 3 {
		out.extend_from_slice(&[0xf0 | hi as u8, a, b, c, d]);
	} else if hi < 1 << 10 {
		out.extend_from_slice(&[0xf8 | (hi >> 8) as u8, hi as u8, a, b, c, d]);
	} else if hi < 1 << 24 {
		// The 7-byte form is skipped: one byte longer, but legal on every draft.
		let [_, f, g, h] = hi.to_be_bytes();
		out.extend_from_slice(&[0xfe, f, g, h, a, b, c, d]);
	} else {
		let [e, f, g, h] = hi.to_be_bytes();
		out.extend_from_slice(&[0xff, e, f, g, h, a, b, c, d]);
	}
}

/// Decode a varint in `form` from the front of `buf`, returning it and the rest of `buf`.
#[inline(always)]
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(super) fn read(buf: &[u8], form: Form) -> Result<(u64, &[u8]), DecodeError> {
	match form {
		Form::Quic => read_quic(buf),
		Form::LeadingOnes => read_leading_ones(buf),
	}
}

#[inline(always)]
fn read_quic(buf: &[u8]) -> Result<(u64, &[u8]), DecodeError> {
	let Some((&first, rest)) = buf.split_first() else {
		return Err(DecodeError::Short);
	};

	let be = u32::from_be_bytes;
	if first < 0x40 {
		Ok((first as u64, rest))
	} else if first < 0x80 {
		let ([a, b], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
		Ok((be([0, 0, a & 0x3f, *b]) as u64, rest))
	} else if first < 0xc0 {
		let ([a, b, c, d], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
		Ok((be([a & 0x3f, *b, *c, *d]) as u64, rest))
	} else {
		let ([a, b, c, d, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
		Ok((from_halves(be([a & 0x3f, *b, *c, *d]), be([*e, *f, *g, *h])), rest))
	}
}

#[inline(always)]
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
fn read_leading_ones(buf: &[u8]) -> Result<(u64, &[u8]), DecodeError> {
	let Some((&first, rest)) = buf.split_first() else {
		return Err(DecodeError::Short);
	};

	let be = u32::from_be_bytes;
	Ok(match first.leading_ones() {
		0 => (first as u64, rest),
		1 => {
			let ([a, b], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(be([0, 0, a & 0x3f, *b]) as u64, rest)
		}
		2 => {
			let ([a, b, c], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(be([0, a & 0x1f, *b, *c]) as u64, rest)
		}
		3 => {
			let ([a, b, c, d], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(be([a & 0x0f, *b, *c, *d]) as u64, rest)
		}
		4 => {
			let ([a, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(from_halves((a & 0x07) as u32, be([*e, *f, *g, *h])), rest)
		}
		5 => {
			let ([a, b, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(from_halves(be([0, 0, a & 0x03, *b]), be([*e, *f, *g, *h])), rest)
		}
		6 => {
			let ([a, b, c, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(from_halves(be([0, a & 0x01, *b, *c]), be([*e, *f, *g, *h])), rest)
		}
		7 => {
			let ([_, b, c, d, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(from_halves(be([0, *b, *c, *d]), be([*e, *f, *g, *h])), rest)
		}
		_ => {
			let ([_, a, b, c, d, e, f, g, h], rest) = buf.split_first_chunk().ok_or(DecodeError::Short)?;
			(from_halves(be([*a, *b, *c, *d]), be([*e, *f, *g, *h])), rest)
		}
	})
}

/// Decode a QUIC varint (two-bit length tag) from the front of `r`.
pub fn decode_quic<R: bytes::Buf>(r: &mut R) -> Result<u64, DecodeError> {
	let Some(&first) = r.chunk().first() else {
		return Err(DecodeError::Short);
	};

	// Copy out so a varint split across chunks still decodes.
	let len = 1usize << (first >> 6);
	if r.remaining() < len {
		return Err(DecodeError::Short);
	}
	let mut buf = [0u8; 8];
	r.copy_to_slice(&mut buf[..len]);

	Ok(read_quic(&buf[..len])?.0)
}

/// Encode `value` as a QUIC varint (two-bit length tag).
///
/// Fails with [`EncodeError::BoundsExceeded`] past `2^62 - 1`, writing nothing.
pub fn encode_quic<W: bytes::BufMut>(value: u64, w: &mut W) -> Result<(), EncodeError> {
	let len = size(value, Form::Quic)?;
	if w.remaining_mut() < len {
		return Err(EncodeError::Short);
	}

	let (hi, lo) = to_halves(value);
	match len {
		1 => w.put_u8(lo as u8),
		2 => w.put_u16(0x4000 | lo as u16),
		4 => w.put_u32(0x8000_0000 | lo),
		_ => {
			w.put_u32(0xc000_0000 | hi);
			w.put_u32(lo);
		}
	}
	Ok(())
}

/// Map a signed value onto the unsigned range: `(n << 1) ^ (n >> 63)`.
///
/// Small magnitudes stay small (-1 -> 1, 1 -> 2, -2 -> 3, ...), and all of `i64` fits.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) const fn zigzag(signed: i64) -> u64 {
	((signed << 1) ^ (signed >> 63)) as u64
}

/// The inverse of [`zigzag`].
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) const fn unzigzag(value: u64) -> i64 {
	((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// Kani proofs over every input (`just rs kani`): each harness states its unwind bound.
#[cfg(kani)]
mod proofs {
	use super::*;

	fn any_form() -> Form {
		if kani::any() { Form::Quic } else { Form::LeadingOnes }
	}

	/// Every value the form carries encodes at [`size`] and decodes back to itself, consuming
	/// exactly its encoding; every other value fails without writing.
	#[kani::proof]
	#[kani::unwind(10)]
	fn every_value_round_trips() {
		let value: u64 = kani::any();
		let form = any_form();
		let mut out = Vec::with_capacity(MAX_LEN);
		match write(value, form, &mut out) {
			Ok(()) => {
				assert_eq!(size(value, form), Ok(out.len()));
				assert!(out.len() <= MAX_LEN);
				let (decoded, rest) = read(&out, form).unwrap();
				assert_eq!(decoded, value);
				assert!(rest.is_empty());
			}
			Err(BoundsExceeded) => {
				assert!(form == Form::Quic && value > MAX_QUIC);
				assert_eq!(size(value, form), Err(BoundsExceeded));
				assert!(out.is_empty());
			}
		}
	}

	/// Every byte string up to the longest encoding either needs more input, and says so
	/// only when the length its first byte names is past the end, or decodes that prefix to its
	/// big-endian payload, a value that re-encodes no longer than it was read. Non-minimal encodings are legal, so
	/// the re-encoding is not always the same bytes.
	#[kani::proof]
	#[kani::unwind(10)]
	fn every_input_decodes_or_is_short() {
		let bytes: [u8; MAX_LEN] = kani::any();
		let len: usize = kani::any_where(|&len| len <= MAX_LEN);
		let buf = &bytes[..len];
		let form = any_form();

		let named = match (buf.first(), form) {
			(None, _) => None,
			(Some(&first), Form::Quic) => Some(1usize << (first >> 6)),
			(Some(&first), Form::LeadingOnes) => Some(first.leading_ones() as usize + 1),
		};
		match read(buf, form) {
			Ok((value, rest)) => {
				let named = named.unwrap();
				assert_eq!(rest.len(), len - named);
				// The value is the big-endian payload of the consumed bytes past the length tag, which
				// the encoder cannot check for the 7-byte form it never writes.
				let first = buf[0];
				let head = match form {
					Form::Quic => first & 0x3f,
					Form::LeadingOnes => first & (0xffu16 >> named) as u8,
				};
				let payload = buf[1..named]
					.iter()
					.fold(head as u64, |acc, &byte| (acc << 8) | byte as u64);
				assert_eq!(value, payload);
				// The encoder skips the 7-byte form, so only that one re-encodes longer.
				let wire = size(value, form).unwrap();
				assert!(wire <= named || (named, wire) == (7, 8));
			}
			Err(DecodeError::Short) => assert!(named.is_none_or(|named| named > len)),
			Err(_) => panic!("a varint fails only short"),
		}
	}

	/// The `Buf` helpers other crates use agree with the codec, and never read past the end.
	#[kani::proof]
	#[kani::unwind(10)]
	fn quic_helpers_match() {
		let value: u64 = kani::any_where(|&value| value <= MAX_QUIC);
		let mut out = Vec::with_capacity(8);
		encode_quic(value, &mut out).unwrap();
		let mut ours = Vec::with_capacity(8);
		write(value, Form::Quic, &mut ours).unwrap();
		assert_eq!(out, ours);

		let bytes: [u8; 8] = kani::any();
		let len: usize = kani::any_where(|&len| len <= 8);
		let mut buf = &bytes[..len];
		match decode_quic(&mut buf) {
			Ok(value) => assert_eq!(read(&bytes[..len], Form::Quic).unwrap(), (value, buf)),
			Err(_) => assert_eq!(buf.len(), len),
		}
	}

	/// Zigzag is a bijection between `i64` and `u64`.
	#[kani::proof]
	fn zigzag_is_a_bijection() {
		let signed: i64 = kani::any();
		assert_eq!(unzigzag(zigzag(signed)), signed);
		let value: u64 = kani::any();
		assert_eq!(zigzag(unzigzag(value)), value);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const LEADING_ONES: Form = Form::LeadingOnes;

	fn encode(value: u64, form: Form) -> Result<Vec<u8>, BoundsExceeded> {
		let mut buf = Vec::new();
		write(value, form, &mut buf)?;
		assert_eq!(buf.len(), size(value, form)?, "size disagrees with the encoding");
		Ok(buf)
	}

	/// Test vectors from the spec (Table 2: Example Integer Encodings),
	/// excluding the known-buggy example 4 (0xdd7f3e7d).
	#[test]
	fn leading_ones_spec_examples() {
		let cases: &[(&[u8], u64)] = &[
			(&[0x25], 37),
			(&[0x80, 0x25], 37),
			(&[0xbb, 0xbd], 15_293),
			// Example 4 (0xdd7f3e7d = 494,878,333) is omitted. The spec has a bug.
			// See https://github.com/moq-wg/moq-transport/pull/1521
			(&[0xfa, 0xa1, 0xa0, 0xe4, 0x03, 0xd8], 2_893_212_287_960),
			(
				&[0xfe, 0xfa, 0x31, 0x8f, 0xa8, 0xe3, 0xca, 0x11],
				70_423_237_261_249_041,
			),
			(
				&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
				18_446_744_073_709_551_615,
			),
		];

		for (bytes, expected) in cases {
			let (decoded, rest) = read(bytes, LEADING_ONES).expect("decode should succeed");
			assert_eq!(decoded, *expected, "decode mismatch for bytes {bytes:02x?}");
			assert!(rest.is_empty(), "all bytes should be consumed for {bytes:02x?}");

			// Skip the non-minimal encoding (0x8025 for 37); we only emit the minimal one.
			if bytes.len() == 1 || *expected != 37 {
				let encoded = encode(*expected, LEADING_ONES).unwrap();
				assert_eq!(&encoded, bytes, "encode mismatch for value {expected}");
			}
		}
	}

	#[test]
	fn leading_ones_boundaries_round_trip() {
		let cases = [
			((1u64 << 7) - 1, 1usize),
			(1u64 << 7, 2usize),
			((1u64 << 14) - 1, 2usize),
			(1u64 << 14, 3usize),
			((1u64 << 56) - 1, 8usize),
			(1u64 << 56, 9usize),
		];

		for (value, expected_len) in cases {
			let encoded = encode(value, LEADING_ONES).unwrap();
			assert_eq!(
				encoded.len(),
				expected_len,
				"unexpected encoded length for value {value}"
			);

			let (decoded, _) = read(&encoded, LEADING_ONES).expect("leading-ones decode should succeed");
			assert_eq!(decoded, value, "round-trip mismatch for value {value}");
		}
	}

	/// Every length class of both forms survives a round trip, including the boundaries
	/// of each class.
	#[test]
	fn every_length_round_trips() {
		for bits in 0..64 {
			for value in [1u64 << bits, (1u64 << bits) - 1, (1u64 << bits) + 1] {
				for form in [Form::Quic, LEADING_ONES] {
					let Ok(encoded) = encode(value, form) else {
						assert_eq!(form, Form::Quic);
						assert!(value > MAX_QUIC);
						continue;
					};
					let (decoded, rest) = read(&encoded, form).unwrap();
					assert_eq!((decoded, rest), (value, &[][..]), "{form:?} {value}");
				}
			}
		}
	}

	/// The QUIC form stops at 2^62 - 1 and refuses anything past it rather than
	/// truncating, while the leading-ones form carries the whole u64.
	#[test]
	fn quic_refuses_past_62_bits() {
		assert_eq!(encode(MAX_QUIC, Form::Quic).unwrap(), [0xff; 8]);

		for value in [1u64 << 62, u64::MAX] {
			assert_eq!(encode(value, Form::Quic), Err(BoundsExceeded));
			assert!(matches!(
				encode_quic(value, &mut Vec::new()),
				Err(EncodeError::BoundsExceeded)
			));
		}

		for value in [MAX_QUIC, 1u64 << 62, u64::MAX] {
			let encoded = encode(value, LEADING_ONES).unwrap();
			assert_eq!(encoded.len(), 9);
			assert_eq!(read(&encoded, LEADING_ONES).unwrap().0, value);
		}
	}

	#[test]
	fn zigzag_roundtrip_small() {
		for n in [-3i64, -2, -1, 0, 1, 2, 3, 100, -100] {
			assert_eq!(unzigzag(zigzag(n)), n, "roundtrip failed for {}", n);
		}
	}

	#[test]
	fn zigzag_small_values_compact() {
		// First few values should fit in 1 byte (varint range 0..=63 = top-2-bits tag 00).
		assert_eq!([0, -1, 1, -2, 2].map(zigzag), [0, 1, 2, 3, 4]);
	}

	/// Zigzag covers the whole i64 range; only the QUIC form bounds what goes on the wire.
	#[test]
	fn zigzag_roundtrip_boundary() {
		let mid = (1i64 << 30) + 17;

		for n in [i64::MAX, i64::MIN, (1i64 << 61) - 1, -(1i64 << 61), mid, -mid] {
			assert_eq!(unzigzag(zigzag(n)), n);
		}

		assert_eq!(zigzag(i64::MIN), u64::MAX);
		assert!(zigzag(1i64 << 61) > MAX_QUIC);
		assert_eq!(zigzag(-(1i64 << 61)), MAX_QUIC);
	}

	#[test]
	fn zigzag_quic_varint_roundtrip() {
		// Encode a zigzag value through the QUIC varint wire format.
		for n in [-5000i64, 0, 100, -1, 1_000_000, -1_000_000] {
			let bytes = encode(zigzag(n), Form::Quic).unwrap();
			let (decoded, _) = read(&bytes, Form::Quic).unwrap();
			assert_eq!(unzigzag(decoded), n);
		}
	}

	#[test]
	fn accepts_7_byte_varint() {
		// Value 0x1234_5678_9ABC encoded as 7-byte leading-ones (1111110x | hi, +6 bytes).
		let value: u64 = 0x1234_5678_9ABC;
		let mut bytes = Vec::new();
		// Prefix byte: 1111110_0 + (value >> 48) bit. Top 1 bit of 49 = bit 48.
		// value fits in 49 bits, so the 0x01 LSB of prefix encodes bit 48 of value.
		let hi_bit = ((value >> 48) & 0x01) as u8;
		bytes.push(0xFC | hi_bit);
		for shift in (0..48).step_by(8).rev() {
			bytes.push(((value >> shift) & 0xFF) as u8);
		}
		let (decoded, _) = read(&bytes, LEADING_ONES).unwrap();
		assert_eq!(decoded, value);
	}

	fn lite(value: u64, version: lite::Version) -> Vec<u8> {
		encode(value, version.into()).unwrap()
	}

	/// Lite-01 through lite-06 keep the QUIC form byte for byte.
	#[test]
	fn lite06_keeps_quic_varints() {
		for version in [lite::Version::Lite01, lite::Version::Lite05, lite::Version::Lite06] {
			assert_eq!(lite(63, version), [0x3F]);
			assert_eq!(lite(64, version), [0x40, 0x40]);
			assert_eq!(lite(16_384, version), [0x80, 0x00, 0x40, 0x00]);
		}
	}

	/// Lite-07 switches to leading-ones, including at every length boundary and past 62 bits.
	#[test]
	fn lite07_uses_leading_ones() {
		let version = lite::Version::Lite07;
		let cases: &[(u64, &[u8])] = &[
			(0, &[0x00]),
			(127, &[0x7F]),
			(128, &[0x80, 0x80]),
			((1 << 14) - 1, &[0xBF, 0xFF]),
			(1 << 14, &[0xC0, 0x40, 0x00]),
			((1 << 21) - 1, &[0xDF, 0xFF, 0xFF]),
			(1 << 21, &[0xE0, 0x20, 0x00, 0x00]),
			((1 << 56) - 1, &[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
			(1 << 56, &[0xFF, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
			(MAX_QUIC, &[0xFF, 0x3F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
			(u64::MAX, &[0xFF; 9]),
		];
		for (value, wire) in cases {
			assert_eq!(lite(*value, version), *wire, "encode {value}");
			assert_eq!(read(wire, version.into()).unwrap(), (*value, &[][..]));
		}
	}

	/// The 7-byte `1111110x` form is valid on lite-07, as on draft-18+.
	#[test]
	fn lite07_accepts_7_byte_varint() {
		let wire = [0xFD, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD];
		assert_eq!(read(&wire, lite::Version::Lite07.into()).unwrap().0, 0x1_2345_6789_ABCD);
	}

	/// The Buf-based helpers other crates use read and write the same bytes, even when
	/// the varint straddles two chunks.
	#[test]
	fn quic_helpers_match_the_codec() {
		use bytes::Buf;

		let value = 0x1234_5678u64;
		let mut out = Vec::new();
		encode_quic(value, &mut out).unwrap();
		assert_eq!(out, encode(value, Form::Quic).unwrap());

		let mut split = (&out[..2]).chain(&out[2..]);
		assert_eq!(decode_quic(&mut split).unwrap(), value);
		assert!(!split.has_remaining());
	}
}
