use super::*;

#[derive(Debug)]
struct Empty;

impl Message<'_> for Empty {
	fn encode_msg(&self, _: &mut Encoder<'_>, _: Version) -> Result<(), EncodeError> {
		Ok(())
	}

	fn decode_msg(_: &mut Decoder<'_>, _: Version) -> Result<Self, DecodeError> {
		Ok(Self)
	}
}

/// A lite size prefix announcing `size` bytes, with no body behind it.
fn prefix(size: usize) -> Vec<u8> {
	let mut wire = Vec::new();
	Encoder::new(&mut wire, Version::Lite06.into())
		.varint(size as u64)
		.unwrap();
	wire
}

#[test]
fn rejects_oversized_message_before_reading_the_body() {
	let wire = prefix(MAX_MESSAGE_SIZE + 1);

	let err = Empty::decode_slice(&wire, Version::Lite06).unwrap_err();
	assert!(matches!(
		err,
		DecodeError::MessageTooLarge {
			size,
			max: MAX_MESSAGE_SIZE,
		} if size == MAX_MESSAGE_SIZE + 1
	));
}

#[test]
fn accepts_message_at_the_limit() {
	let wire = prefix(MAX_MESSAGE_SIZE);

	let err = Empty::decode_slice(&wire, Version::Lite06).unwrap_err();
	assert!(matches!(err, DecodeError::Short));
}

/// A peer can no longer make a control stream buffer megabytes: every message past
/// the SETUP ceiling is refused at its length prefix, announcements included.
#[test]
fn control_messages_are_refused_at_the_prefix() {
	let oversized = |prefix: &[u8]| {
		let mut wire = prefix.to_vec();
		Encoder::new(&mut wire, Version::Lite06.into()).varint(65_536).unwrap();
		wire
	};

	let wire = oversized(&[]);
	let err = super::super::Subscribe::decode_slice(&wire, Version::Lite06).unwrap_err();
	assert!(matches!(err, DecodeError::MessageTooLarge { .. }), "{err:?}");

	// ANNOUNCE_START: the type, then the length.
	let wire = oversized(&[0]);
	let err = super::super::AnnounceBroadcast::decode_slice(&wire, Version::Lite06).unwrap_err();
	assert!(matches!(err, DecodeError::MessageTooLarge { .. }), "{err:?}");
}

/// ANNOUNCE_INIT carries the whole initial set in one message, so it keeps the room of a
/// storage segment, and no more.
#[test]
fn announce_init_waits_for_a_large_body() {
	let max = <super::super::AnnounceInit as Message>::MAX_SIZE;
	let decode = |size: usize| {
		let mut wire = Vec::new();
		Encoder::new(&mut wire, Version::Lite02.into())
			.varint(size as u64)
			.unwrap();
		super::super::AnnounceInit::decode_slice(&wire, Version::Lite02).unwrap_err()
	};
	assert!(
		matches!(decode(max), DecodeError::Short),
		"within the cap waits for the body"
	);
	assert!(
		matches!(decode(max + 1), DecodeError::MessageTooLarge { .. }),
		"past the cap is refused"
	);
}
