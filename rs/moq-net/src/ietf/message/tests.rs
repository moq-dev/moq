use super::*;
use crate::stats::Message as Class;

fn frame(version: Version, body: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	let prefix = prefix_length(&mut w, version);
	w.slice(body);
	fill_length(&mut w, prefix).unwrap();
	buf
}

/// Draft-23 (section 9) carries the Message Length as a varint; earlier drafts keep 16 bits.
#[test]
fn length_is_a_varint_from_draft23() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		assert_eq!(frame(version, &[0xAA; 3]), [0x00, 0x03, 0xAA, 0xAA, 0xAA], "{version}");
	}
	assert_eq!(frame(Version::Draft23, &[0xAA; 3]), [0x03, 0xAA, 0xAA, 0xAA]);

	// A length past one varint byte moves the body up and still reads back whole.
	let body = vec![0x55; 300];
	for version in [Version::Draft22, Version::Draft23] {
		let wire = frame(version, &body);
		let mut r = Decoder::new(&wire, version.into());
		assert_eq!(Body::decode(&mut r, version).unwrap().0, body, "{version}");
		assert!(r.is_empty(), "{version}");
	}
}

/// We advertise no MAX_CONTROL_MESSAGE_SIZE, so the default 65535 bounds both directions
/// (draft-23 section 9.1.8): a longer body is not sent, and a longer length is refused
/// before its body is buffered.
#[test]
fn draft23_length_is_bounded() {
	let version = Version::Draft23;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	let prefix = prefix_length(&mut w, version);
	w.slice(&vec![0; MAX_CONTROL_MESSAGE_SIZE + 1]);
	assert!(matches!(fill_length(&mut w, prefix), Err(EncodeError::TooLarge)));

	let mut wire = Vec::new();
	Encoder::new(&mut wire, version.into())
		.varint(MAX_CONTROL_MESSAGE_SIZE as u64 + 1)
		.unwrap();
	let mut r = Decoder::new(&wire, version.into());
	assert!(matches!(
		decode_length(&mut r, version),
		Err(DecodeError::MessageTooLarge { .. })
	));
}

#[test]
fn shared_replies_identify_no_request_class() {
	assert_eq!(control(super::super::NamespaceDone::ID), Class::Announce);
	for id in [super::super::RequestOk::ID, super::super::SubscribeUpdate::ID] {
		assert_eq!(control(id), Class::Other);
	}
}
