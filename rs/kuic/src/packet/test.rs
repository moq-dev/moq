use super::*;
use hex_literal::hex;
use std::io;

fn check_pn(typed: PacketNumber, encoded: &[u8]) {
	let mut buf = Vec::new();
	typed.encode(&mut buf);
	assert_eq!(&buf[..], encoded);
	let decoded = PacketNumber::decode(typed.len(), &mut io::Cursor::new(&buf)).unwrap();
	assert_eq!(typed, decoded);
}

#[test]
fn roundtrip_packet_numbers() {
	check_pn(PacketNumber::U8(0x7f), &hex!("7f"));
	check_pn(PacketNumber::U16(0x80), &hex!("0080"));
	check_pn(PacketNumber::U16(0x3fff), &hex!("3fff"));
	check_pn(PacketNumber::U32(0x0000_4000), &hex!("0000 4000"));
	check_pn(PacketNumber::U32(0xffff_ffff), &hex!("ffff ffff"));
}

#[test]
fn pn_encode() {
	check_pn(PacketNumber::new(0x10, 0).unwrap(), &hex!("10"));
	check_pn(PacketNumber::new(0x100, 0).unwrap(), &hex!("0100"));
	check_pn(PacketNumber::new(0x10000, 0).unwrap(), &hex!("010000"));
	check_pn(PacketNumber::new((1 << 31) - 1, 0).unwrap(), &hex!("7fffffff"));
	check_pn(PacketNumber::new((1 << 31) + 5, 6).unwrap(), &hex!("80000005"));
}

/// A number 2^31 or more past the largest acknowledged one has no encoding the peer can expand
#[test]
fn pn_encode_out_of_range() {
	assert_eq!(PacketNumber::new(1 << 31, 0), None);
	assert_eq!(PacketNumber::new(u64::MAX, 0), None);
	assert_eq!(PacketNumber::new(5, 6), None);
}

/// A 0-RTT packet with a two-byte payload, version 1, and empty connection IDs
const ZERO_RTT: [u8; 10] = hex!("d0 00000001 00 00 02 aabb");
const HANDSHAKE: [u8; 10] = hex!("e0 00000001 00 00 02 ccdd");
const SHORT: [u8; 3] = hex!("40 0102");

fn decode(bytes: &[u8]) -> Result<(PartialDecode, Option<BytesMut>), PacketDecodeError> {
	PartialDecode::new(bytes.into(), &FixedLengthConnectionIdParser::new(0), false)
}

#[test]
fn zero_rtt_alone_is_dropped() {
	assert_eq!(decode(&ZERO_RTT).unwrap_err(), PacketDecodeError::ZeroRtt);
	assert_eq!(
		decode(&[ZERO_RTT, ZERO_RTT].concat()).unwrap_err(),
		PacketDecodeError::ZeroRtt
	);
	// A 0-RTT packet longer than the datagram is malformed, not skipped.
	assert!(matches!(
		decode(&ZERO_RTT[..9]).unwrap_err(),
		PacketDecodeError::InvalidHeader(_)
	));
}

#[test]
fn zero_rtt_coalesced_is_skipped() {
	let datagram = [&ZERO_RTT[..], &HANDSHAKE, &ZERO_RTT, &ZERO_RTT, &SHORT].concat();
	let (handshake, rest) = decode(&datagram).unwrap();
	assert_eq!(handshake.data(), HANDSHAKE);
	assert_eq!(handshake.space(), Some(SpaceId::Handshake));
	let rest = rest.unwrap();
	assert_eq!(rest[..], [&ZERO_RTT[..], &ZERO_RTT, &SHORT].concat()[..]);
	let (short, rest) = decode(&rest).unwrap();
	assert_eq!(short.data(), SHORT);
	assert!(rest.is_none());

	// A trailing 0-RTT packet is left in the remainder, which then decodes to nothing.
	let (handshake, rest) = decode(&[HANDSHAKE, ZERO_RTT].concat()).unwrap();
	assert_eq!(handshake.data(), HANDSHAKE);
	assert_eq!(decode(&rest.unwrap()).unwrap_err(), PacketDecodeError::ZeroRtt);
}

/// Lengths of 2^32 run past the datagram, rather than truncating to 0 on 32-bit targets
#[test]
fn oversized_lengths_are_rejected() {
	let initial = hex!("c0 00000001 00 00 c000000100000000 01 aa");
	assert_eq!(
		decode(&initial).unwrap_err(),
		PacketDecodeError::InvalidHeader("token out of bounds")
	);
	let handshake = hex!("e0 00000001 00 00 c000000100000000 ccdd");
	assert_eq!(
		decode(&handshake).unwrap_err(),
		PacketDecodeError::InvalidHeader("packet too short to contain payload length")
	);
}

#[test]
fn pn_expand_roundtrip() {
	for expected in 0..1024 {
		for actual in expected..1024 {
			assert_eq!(actual, PacketNumber::new(actual, expected).unwrap().expand(expected));
		}
	}
}

#[test]
fn header_encoding() {
	use crate::Side;
	use crate::crypto::rustls::{initial_keys, initial_suite};
	use rustls::quic::Version;

	let dcid = ConnectionId::new(&hex!("06b858ec6f80452b"));
	let suite = initial_suite(&moq_crypto::provider::provider()).unwrap();
	let client = initial_keys(Version::V1, dcid, Side::Client, &suite);
	let mut buf = Vec::new();
	let header = Header::Initial(InitialHeader {
		number: PacketNumber::U8(0),
		src_cid: ConnectionId::new(&[]),
		dst_cid: dcid,
		token: Bytes::new(),
		version: crate::Version::V1.wire(),
	});
	let encode = header.encode(&mut buf, crate::INITIAL_MTU.into());
	let header_len = buf.len();
	buf.resize(header_len + 16 + client.packet.local.tag_len(), 0);
	encode.finish(
		&mut buf,
		&*client.header.local,
		Some((path::Id::ZERO, 0, &*client.packet.local)),
	);

	for byte in &buf {
		print!("{byte:02x}");
	}
	println!();
	assert_eq!(
		buf[..],
		hex!(
			"c8000000010806b858ec6f80452b00004021be
                 3ef50807b84191a196f760a6dad1e9d1c430c48952cba0148250c21c0a6a70e1"
		)[..]
	);

	let server = initial_keys(Version::V1, dcid, Side::Server, &suite);
	let decode = PartialDecode::new(buf.as_slice().into(), &FixedLengthConnectionIdParser::new(0), false)
		.unwrap()
		.0;
	let mut packet = decode.finish(Some(&*server.header.remote)).unwrap();
	assert_eq!(
		packet.header_data[..],
		hex!("c0000000010806b858ec6f80452b0000402100")[..]
	);
	server
		.packet
		.remote
		.decrypt(path::Id::ZERO, 0, &packet.header_data, &mut packet.payload)
		.unwrap();
	assert_eq!(packet.payload[..], [0; 16]);
	match packet.header {
		Header::Initial(InitialHeader {
			number: PacketNumber::U8(0),
			..
		}) => {}
		_ => {
			panic!("unexpected header {:?}", packet.header);
		}
	}
}
