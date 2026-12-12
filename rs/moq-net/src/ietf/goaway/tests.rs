use super::*;

fn encode_message<'m, M: Message<'m>>(msg: &M) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Draft22.into()), Version::Draft22)
		.unwrap();
	buf.to_vec()
}

fn decode_message<'m, M: Message<'m>>(bytes: &'m [u8]) -> Result<M, DecodeError> {
	let mut buf = bytes;
	crate::coding::decode_from(&mut buf, Version::Draft22, |r, v| M::decode_msg(r, v))
}

#[test]
fn test_goaway_with_url() {
	let msg = GoAway {
		new_session_uri: "https://example.com/new".into(),
		timeout: 0,
		request_id: None,
	};

	let encoded = encode_message(&msg);
	let decoded: GoAway = decode_message(&encoded).unwrap();

	assert_eq!(decoded.new_session_uri, "https://example.com/new");
}

#[test]
fn test_goaway_empty() {
	let msg = GoAway {
		new_session_uri: "".into(),
		timeout: 0,
		request_id: None,
	};

	let encoded = encode_message(&msg);
	let decoded: GoAway = decode_message(&encoded).unwrap();

	assert_eq!(decoded.new_session_uri, "");
}

#[test]
fn test_goaway_v18_timeout() {
	let msg = GoAway {
		new_session_uri: "moqt://relay.example/".into(),
		timeout: 5000,
		request_id: Some(RequestId(1)),
	};

	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();

	// Draft-18 requires a trailing Request ID on the control stream, so the
	// v18 body must be exactly one varint longer than the v19 body.
	let mut buf19 = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf19, Version::Draft22.into()), Version::Draft22)
		.unwrap();
	assert_eq!(buf.len(), buf19.len() + 1, "v18 must append the Request ID varint");

	let decoded: GoAway = crate::coding::decode_from(&mut &buf[..], Version::Draft18, GoAway::decode_msg).unwrap();

	assert_eq!(decoded.new_session_uri, "moqt://relay.example/");
	assert_eq!(decoded.timeout, 5000);
	assert_eq!(decoded.request_id, Some(RequestId(1)));
}

/// Draft-22 (#1623) removed the Request ID again: the body is just URI + timeout,
/// same bytes we already emit. Round-trip to lock that in.
#[test]
fn test_goaway_v19_timeout() {
	let msg = GoAway {
		new_session_uri: "moqt://relay.example/".into(),
		timeout: 5000,
		request_id: None,
	};

	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();

	let decoded: GoAway = crate::coding::decode_from(&mut &buf[..], Version::Draft18, GoAway::decode_msg).unwrap();

	assert_eq!(decoded.new_session_uri, "moqt://relay.example/");
	assert_eq!(decoded.timeout, 5000);
}

/// Draft-18 added an optional trailing Request ID (#1559). A peer that emits
/// one must not break our decoder.
#[test]
fn test_goaway_v18_drains_optional_request_id() {
	// Hand-construct a draft-18 GOAWAY body that includes the optional Request ID.
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Draft18.into())
		.string("moqt://relay.example/")
		.unwrap();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(5000u64).unwrap();
	// Optional trailing Request ID:
	Encoder::new(&mut buf, Version::Draft18.into()).varint(42u64).unwrap();

	let mut rest = &buf[..];
	let decoded: GoAway = crate::coding::decode_from(&mut rest, Version::Draft18, GoAway::decode_msg).unwrap();

	assert_eq!(decoded.new_session_uri, "moqt://relay.example/");
	assert_eq!(decoded.timeout, 5000);
	assert_eq!(decoded.request_id, Some(RequestId(42)));
	assert!(rest.is_empty(), "trailing Request ID should be consumed");
}
