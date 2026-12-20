use super::*;

#[test]
fn roundtrip_with_uri() {
	let msg = Goaway {
		uri: Cow::Borrowed("https://relay.example/new"),
	};
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();

	let decoded = crate::coding::decode_from(&mut &buf[..], Version::Lite04, Goaway::decode_msg).unwrap();
	assert_eq!(decoded.uri, "https://relay.example/new");
}

#[test]
fn roundtrip_empty() {
	let msg = Goaway { uri: Cow::Borrowed("") };
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();

	let decoded = crate::coding::decode_from(&mut &buf[..], Version::Lite04, Goaway::decode_msg).unwrap();
	assert_eq!(decoded.uri, "");
}

#[test]
fn rejected_before_lite04() {
	let msg = Goaway {
		uri: Cow::Borrowed("https://relay.example/new"),
	};
	let mut buf = Vec::new();

	// Encoding should fail on Lite03.
	assert!(
		msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite03.into()), Version::Lite03)
			.is_err()
	);

	// Even if we have valid bytes, decoding on Lite03 should fail.
	let mut encode_buf = Vec::new();
	msg.encode_msg(
		&mut Encoder::new(&mut encode_buf, Version::Lite04.into()),
		Version::Lite04,
	)
	.unwrap();
	assert!(crate::coding::decode_from(&mut &encode_buf[..], Version::Lite03, Goaway::decode_msg).is_err());
}

/// The URI is capped at 8,192 bytes (matching the IETF wire), rejected from
/// the length prefix alone so a hostile length can't force unbounded buffering.
#[test]
fn rejects_oversized_uri() {
	// Exactly at the cap: accepted.
	let at_cap = "a".repeat(8192);
	let msg = Goaway {
		uri: Cow::Borrowed(&at_cap),
	};
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();
	let decoded = crate::coding::decode_from(&mut &buf[..], Version::Lite04, Goaway::decode_msg).unwrap();
	assert_eq!(decoded.uri.len(), 8192);

	// One byte over: rejected as InvalidValue, without needing the payload
	// bytes to be present (the length prefix alone is enough to reject).
	let over_cap = "a".repeat(8193);
	let msg = Goaway {
		uri: Cow::Borrowed(&over_cap),
	};
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();
	// Keep only the length prefix plus a little payload.
	let mut short = &buf[..16];
	assert!(matches!(
		crate::coding::decode_from(&mut short, Version::Lite04, Goaway::decode_msg),
		Err(DecodeError::InvalidValue)
	));
}
