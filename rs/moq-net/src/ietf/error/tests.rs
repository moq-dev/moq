use super::*;
use crate::Error;

/// A routine unsubscribe must not read as a fault on our side. moq-lite's own error
/// enum encodes a cancellation as 0, which is this wire's INTERNAL_ERROR, so the codes
/// come from here instead.
#[test]
fn a_cancellation_is_not_an_internal_error() {
	assert_eq!(to_stream_code(&StreamError::Cancel), CANCELLED);
	assert_eq!(from_stream_code(CANCELLED), StreamError::Cancel);
	assert!(matches!(
		Error::from(from_stream_code(CANCELLED)),
		Error::Stream(StreamError::Cancel)
	));

	assert_ne!(
		CANCELLED,
		SessionError::Cancel.to_code(),
		"the two spaces disagree about 0"
	);
	assert_eq!(SessionError::Cancel.to_code(), INTERNAL_ERROR);
}

/// moq-lite's own session range never reaches this wire, while the shared registry and
/// its reserved range pass through as on moq-lite.
#[test]
fn the_lite_session_range_is_not_sent() {
	for code in 0x30..=0x3f {
		assert_eq!(to_session_code(&SessionError::Unknown(code)), 0x1);
		assert_eq!(from_session_code(code), SessionError::Unknown(code));
		assert_eq!(
			SessionError::Unknown(code).to_code(),
			code,
			"the shared encoder is unchanged"
		);
	}
	assert_eq!(to_session_code(&SessionError::Unsupported), 0x1);
	assert_eq!(to_session_code(&SessionError::Unknown(0x20)), 0x20);
	assert_eq!(
		to_session_code(&SessionError::Unauthorized),
		SessionError::Unauthorized.to_code()
	);
	assert_eq!(to_session_code(&SessionError::App(7)), 64 + 7);
}

/// The codes only moq-transport defines go out on their draft values and come back as the
/// same number, a session close like any other.
#[test]
fn moq_transport_session_codes_keep_their_number() {
	for (err, code) in [
		(session::INVALID_REQUEST_ID, 0x4),
		(session::KEY_VALUE_FORMATTING, 0x6),
		(session::INVALID_PATH, 0x8),
		(session::AUTH_TOKEN_CACHE_OVERFLOW, 0x13),
		(session::UNKNOWN_AUTH_TOKEN_ALIAS, 0x17),
		(session::INVALID_AUTHORITY, 0x19),
	] {
		assert_eq!(to_session_code(&err), code);
		assert_eq!(from_session_code(code), err);
		assert_eq!(SessionError::from_code(code), SessionError::Unknown(code));
		assert_eq!(Error::from(err).retry(), crate::Retry::Same, "{code:#x}");
	}
}

/// Every code we send must decode back to what we meant, or two moq-net peers disagree
/// about what a stream reset said.
#[test]
fn every_emitted_code_round_trips() {
	let errors = [
		StreamError::Internal,
		StreamError::Cancel,
		StreamError::DeliveryTimeout,
		StreamError::ControlTimeout,
		StreamError::GoingAway,
		StreamError::TooFarBehind,
		StreamError::MalformedTrack,
		StreamError::NotFound,
		StreamError::Old,
		StreamError::Evicted,
		StreamError::App(7),
	];

	for err in &errors {
		let code = to_stream_code(err);
		let decoded = from_stream_code(code);
		assert_eq!(to_stream_code(&decoded), code, "{err:?} did not survive a round trip");
	}

	// A session teardown flattens to SESSION_CLOSED and comes back as one, rather
	// than as the session's own reason, which the stream never carried.
	let code = to_stream_code(&StreamError::Session(SessionError::Unauthorized));
	assert_eq!(code, SESSION_CLOSED);
	assert_eq!(from_stream_code(code), StreamError::Session(SessionError::Internal));
}

/// Conditions this registry has no value for say INTERNAL_ERROR rather than borrowing
/// moq-lite's own 48-63 range or its application offset. A peer treats an unregistered
/// code as INTERNAL_ERROR anyway, so the borrowed value would
/// carry no more meaning while looking like a registration.
#[test]
fn unregistered_conditions_are_internal() {
	for err in [
		StreamError::NotFound,
		StreamError::Unroutable,
		StreamError::Old,
		StreamError::Evicted,
		StreamError::WrongSize,
		StreamError::FrameTooLarge,
		StreamError::GroupTooLarge,
		StreamError::TimestampMismatch,
		StreamError::Unauthorized,
		StreamError::Skip,
		StreamError::ControlTimeout,
		StreamError::App(7),
		StreamError::Unknown(0x1234),
	] {
		assert_eq!(
			to_stream_code(&err),
			INTERNAL_ERROR,
			"{err:?} has no value in this registry"
		);
	}

	// And nothing decodes back into them: an unregistered code keeps its number and
	// stays opaque instead of being read as a meaning the wire did not carry.
	for code in [
		0x6,
		0x7,
		0x9,
		0x20,
		0x22,
		0x33,
		0x34,
		0x35,
		0x36,
		0x37,
		0x38,
		0x39,
		0x3a,
		0x3b,
		64 + 7,
	] {
		assert_eq!(from_stream_code(code), StreamError::Unknown(code));
		assert!(matches!(
			Error::from(from_stream_code(code)),
			Error::Stream(StreamError::Unknown(remote)) if remote == code
		));
	}
}

/// Every stream error this crate can hold, so the conformance check below covers the
/// whole space rather than the variants someone remembered. A new variant belongs here.
const EVERY_ERROR: [StreamError; 21] = [
	StreamError::Session(SessionError::Cancel),
	StreamError::Internal,
	StreamError::Cancel,
	StreamError::DeliveryTimeout,
	StreamError::ControlTimeout,
	StreamError::GoingAway,
	StreamError::TooFarBehind,
	StreamError::MalformedTrack,
	StreamError::NotFound,
	StreamError::Unroutable,
	StreamError::Old,
	StreamError::Evicted,
	StreamError::WrongSize,
	StreamError::FrameTooLarge,
	StreamError::GroupTooLarge,
	StreamError::TimestampMismatch,
	StreamError::Unauthorized,
	StreamError::Skip,
	StreamError::NotSupported,
	StreamError::App(7),
	StreamError::Unknown(0x22),
];

/// Every code we can put on a moq-transport stream has to be one the negotiated draft
/// registers. moq-lite's own table is not: it assigns values in 48-63 and offsets
/// application codes past 64, neither of which this registry has a range for,
/// and it assigns 0x4 and 0x5 meanings the earlier drafts give to something else.
///
/// The table is transcribed from the drafts (draft-18 section 15.11.4 on), not derived
/// from the mapping, so a mistake in the mapping cannot talk the assertion into
/// agreeing with it.
#[test]
fn only_registered_codes_reach_the_wire() {
	const REGISTERED: &[u32] = &[0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x9, 0x12];
	for err in EVERY_ERROR {
		let code = to_stream_code(&err);
		assert!(
			REGISTERED.contains(&code),
			"{err:?} sends {code:#x}, which is not registered"
		);
	}
}

/// A relay decodes a peer's code and re-encodes it onto the stream it tears down in
/// response. That hop must not change what the code says.
#[test]
fn relaying_a_code_does_not_change_its_meaning() {
	for code in [INTERNAL_ERROR, CANCELLED, DELIVERY_TIMEOUT, SESSION_CLOSED] {
		let relayed = StreamError::from(&Error::from(from_stream_code(code)));
		assert_eq!(to_stream_code(&relayed), code, "{code:#x} changed across a relay");
	}
}
