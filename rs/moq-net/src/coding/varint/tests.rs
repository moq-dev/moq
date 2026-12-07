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
