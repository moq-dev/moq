use super::*;

fn encode_message<'m, M: Message<'m>>(msg: &M, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf.to_vec()
}

fn decode_message<'m, M: Message<'m>>(bytes: &'m [u8], version: Version) -> Result<M, DecodeError> {
	let mut buf = bytes;
	crate::coding::decode_from(&mut buf, version, |r, v| M::decode_msg(r, v))
}

/// A REQUEST_UPDATE_OK may refresh EXPIRES, and a REQUEST_UPDATE_OK or TRACK_STATUS_OK
/// carries LARGEST_OBJECT; neither is rejected.
#[test]
fn test_request_ok_ignores_largest_object() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for bytes in [&[0x01, 0x08, 0x05][..], &[0x01, 0x09, 0x05, 0x03]] {
			let mut buf = Decoder::new(bytes, version.into());
			RequestOk::decode_msg(&mut buf, version).unwrap_or_else(|e| panic!("{version}: {e}"));
			assert!(buf.is_empty(), "{version}: trailing bytes");
		}
	}
}

#[test]
fn test_request_ok_active_round_trips() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for count in [None, Some(0), Some(7)] {
			let msg = RequestOk {
				largest: None,
				active: count,
			};
			let wire = encode_message(&msg, version);

			let decoded: RequestOk = decode_message(&wire, version).unwrap();
			assert_eq!(decoded.active, count, "{version:?}");
		}
	}
}

/// Draft-23 (section 9.4.2) appends Error Details to REQUEST_ERROR. None is acted on
/// and unknown ones must be ignored, so they are read past rather than left as trailing
/// bytes, which would close the session.
#[test]
fn draft23_request_error_reads_past_error_details() {
	#[rustfmt::skip]
		let body = [
			0x10, // Error Code
			0x00, // Retry Interval
			0x02, b'n', b'o', // Reason Phrase
			0x01, 0x03, 0x00, 0x00, 0x00, // REDIRECT (0x01), three bytes
			0x01, 0x07, // UNSUPPORTED_PROPERTY (0x02) = 7
			0x00, 0x09, // and a second one, which the type allows
		];
	let version = Version::Draft23;
	let mut buf = Decoder::new(&body, version.into());
	let msg = RequestError::decode_msg(&mut buf, version).unwrap();
	assert!(buf.is_empty());
	assert_eq!(msg.error_code, 0x10);
	assert_eq!(msg.reason_phrase, "no");

	// A detail cut short is malformed, not skipped.
	let mut buf = Decoder::new(&body[..7], version.into());
	assert!(RequestError::decode_msg(&mut buf, version).is_err());

	// Any number of details is valid: the framed message bounds them.
	let many: Vec<u8> = body.iter().copied().chain([0x00, 0x00].repeat(65)).collect();
	let mut buf = Decoder::new(&many, version.into());
	RequestError::decode_msg(&mut buf, version).unwrap();
	assert!(buf.is_empty());

	// Before draft-23 nothing follows the Reason Phrase, so the same bytes are left over
	// for the message framing to refuse.
	let version = Version::Draft22;
	let mut buf = Decoder::new(&body, version.into());
	RequestError::decode_msg(&mut buf, version).unwrap();
	assert!(!buf.is_empty());

	// We send no Error Details, so our own REQUEST_ERROR is the same on both drafts.
	let msg = RequestError {
		error_code: 0x10,
		reason_phrase: "no".into(),
		retry_interval: 0,
	};
	assert_eq!(encode_message(&msg, Version::Draft23), body[..5]);
	assert_eq!(encode_message(&msg, Version::Draft22), body[..5]);
}

#[test]
fn test_request_error_round_trip() {
	let msg = RequestError {
		error_code: 500,
		reason_phrase: "Internal error".into(),
		retry_interval: 3000,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: RequestError = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.error_code, 500);
	assert_eq!(decoded.reason_phrase, "Internal error");
	assert_eq!(decoded.retry_interval, 3000);
}
