use super::*;

// The stream codes that also name what this side finds (a cancelled read, a missing
// track), read every way a caller or the wire reads them: retry, whether the session
// ends, both registries, the moq-transport request code, and the message.
#[test]
fn stream_conditions_read_the_same_everywhere() {
	use crate::ietf::{
		Version,
		error::request::{Kind, to_code},
	};

	let cases = [
		(StreamError::Cancel, Retry::Same, SessionError::Cancel, 0x0, "cancelled"),
		(
			StreamError::NotFound,
			Retry::Never,
			SessionError::Internal,
			0x10,
			"not found",
		),
		(
			StreamError::Unauthorized,
			Retry::Never,
			SessionError::Unauthorized,
			0x1,
			"unauthorized",
		),
		(StreamError::Old, Retry::Never, SessionError::Internal, 0x0, "old"),
		(
			StreamError::Evicted,
			Retry::Never,
			SessionError::Internal,
			0x0,
			"evicted",
		),
	];
	for (stream, retry, session, request, message) in cases {
		let err = Error::Stream(stream.clone());
		assert_eq!(err.retry(), retry, "{err:?}");
		assert!(!err.closing(), "{err:?}");
		assert_eq!(SessionError::from(&err), session, "{err:?}");
		assert_eq!(StreamError::from(&err), stream, "{err:?}");
		assert_eq!(to_code(&err, Kind::Subscribe, Version::Draft22), request, "{err:?}");
		assert_eq!(err.to_string(), message);
	}
}

// Both registries are wire contracts now (draft-lcurley-moq-lite, Error Codes), so
// every code we send must decode back to what we meant.
#[test]
fn session_codes_round_trip() {
	// Only the registered codes are a wire contract, so only they round trip, each on
	// the value the drafts assign (moq-transport's, where we reuse its code).
	assert_eq!(
		SessionError::from(&Error::Stream(StreamError::NotSupported)),
		SessionError::Unsupported
	);
	for (err, spec) in [
		(SessionError::Unsupported, 0x30),
		(SessionError::Cancel, 0x0),
		(SessionError::Internal, 0x1),
		(SessionError::Unauthorized, 0x2),
		(SessionError::ProtocolViolation, 0x3),
		(SessionError::TooManyRequests, 0x7),
		(SessionError::GoawayTimeout, 0x10),
		(SessionError::Timeout, 0x11),
		(SessionError::Version, 0x15),
		(SessionError::MalformedAuthToken, 0x16),
		(SessionError::Expired, 0x18),
		(SessionError::App(0), 0x40),
		(SessionError::App(404), 0x40 + 404),
	] {
		assert_eq!(err.to_code(), spec, "{err:?} moved off its assigned code");
		assert_eq!(SessionError::from_code(spec), err, "{err:?} did not round trip");
	}

	// The reserved 32-47 range, and anything else unregistered, keeps its value instead
	// of being given a meaning. A peer on the old placeholders (0x20-0x22) lands here, as
	// does every code only moq-transport defines.
	for code in [0x1f, 0x20, 0x21, 0x22, 0x2f, 0x31] {
		assert_eq!(SessionError::from_code(code), SessionError::Unknown(code));
	}
	for code in [0x4, 0x6, 0x8, 0x13, 0x17, 0x19, 0x1b] {
		let err = SessionError::from_code(code);
		assert_eq!(err, SessionError::Unknown(code));
		assert_eq!(err.to_code(), code);
	}

	// A disallowed stream fails the session as a protocol violation, and resets just
	// the stream as an internal error rather than claiming the session closed.
	assert_eq!(
		SessionError::from(&Error::UnexpectedStream),
		SessionError::ProtocolViolation
	);
	assert_eq!(StreamError::from(&Error::UnexpectedStream), StreamError::Internal);

	// An expired request (REQUEST_ERROR 0x5) relayed onto a stream ends only that
	// request; SESSION_CLOSED would falsely tell the peer its session is going away.
	assert_eq!(StreamError::from(&Error::Expired), StreamError::Unauthorized);
}

#[test]
fn stream_codes_round_trip() {
	// Only the registered codes are a wire contract, so only they round trip, each on
	// the value the draft assigns.
	for (err, spec) in [
		(StreamError::Internal, 0x0),
		(StreamError::Cancel, 0x1),
		(StreamError::DeliveryTimeout, 0x2),
		(StreamError::GoingAway, 0x4),
		(StreamError::TooFarBehind, 0x5),
		(StreamError::MalformedTrack, 0x12),
		(StreamError::NotSupported, 0x30),
		(StreamError::ControlTimeout, 0x31),
		(StreamError::GroupTooLarge, 0x32),
		(StreamError::NotFound, 0x33),
		(StreamError::Old, 0x34),
		(StreamError::Evicted, 0x35),
		(StreamError::Unroutable, 0x36),
		(StreamError::WrongSize, 0x37),
		(StreamError::FrameTooLarge, 0x38),
		(StreamError::TimestampMismatch, 0x39),
		(StreamError::Skip, 0x3a),
		(StreamError::Unauthorized, 0x3b),
		(StreamError::App(7), 0x40 + 7),
	] {
		assert_eq!(err.to_code(), spec, "{err:?} moved off its assigned code");
		assert_eq!(StreamError::from_code(spec), err, "{err:?} did not round trip");
	}

	// The reserved 32-47 range carries no meaning, so a peer emitting it is not given one.
	for code in 0x20..0x30 {
		assert_eq!(StreamError::from_code(code), StreamError::Unknown(code));
	}

	// The spaces are disjoint: 0 is a cancellation for a session but an internal
	// error for a stream, and a cancellation is 1 here.
	assert_eq!(StreamError::Cancel.to_code(), 0x1);
	assert_eq!(StreamError::from_code(0x0), StreamError::Internal);
	assert_eq!(SessionError::from_code(0x0), SessionError::Cancel);

	// A session close flattens to SESSION_CLOSED: the specific reason travels on the
	// session close, not on the stream.
	assert_eq!(StreamError::Session(SessionError::Unauthorized).to_code(), 0x3);
	assert_eq!(
		StreamError::from_code(0x3),
		StreamError::Session(SessionError::Internal)
	);
}

// A relay decodes a peer's code into `Error` and re-encodes it when it tears down the
// corresponding downstream stream. That hop must not change what the code means.
#[test]
fn relaying_a_code_does_not_change_registries() {
	// SESSION_CLOSED used to decode into a session-space value, which came back out as
	// 0x1: downstream read a routine CANCELLED for an upstream session teardown.
	let relayed = StreamError::from(&Error::from(StreamError::from_code(0x3)));
	assert_eq!(relayed.to_code(), 0x3);

	// Registered stream codes survive the hop unchanged.
	for code in [
		0x0, 0x1, 0x2, 0x4, 0x5, 0x12, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3b,
	] {
		let relayed = StreamError::from(&Error::from(StreamError::from_code(code)));
		assert_eq!(relayed.to_code(), code, "stream {code:#x} changed across a relay");
	}

	// So do app codes, in both spaces.
	assert_eq!(
		StreamError::from(&Error::from(StreamError::from_code(64 + 7))).to_code(),
		64 + 7
	);
	assert_eq!(
		SessionError::from(&Error::from(SessionError::from_code(64 + 7))).to_code(),
		64 + 7
	);

	// An upstream session's close must not be re-sent as a number that means something
	// here: session 0x4 and 0x5 are GOING_AWAY and TOO_FAR_BEHIND on a stream. The
	// downstream session is healthy; only the path lost its route.
	for code in [0x0, 0x4, 0x5, 0x1f] {
		let crossed = StreamError::from(&Error::from(SessionError::from_code(code)));
		assert_eq!(
			crossed,
			StreamError::Unroutable,
			"session {code:#x} leaked into the stream space"
		);
	}
	assert_eq!(
		StreamError::from(&Error::Transport("reset".into())),
		StreamError::Unroutable
	);
	assert_eq!(StreamError::from(&Error::IdleTimeout), StreamError::Unroutable);

	// A local drop has no dedicated wire code.
	assert_eq!(StreamError::from(&Error::Dropped), StreamError::Internal);
	assert_eq!(SessionError::from(&Error::Dropped), SessionError::Internal);
}

/// A failed delivery asks again, a lost route asks elsewhere, and a verdict on the
/// request or its content ends it, whether raised here or received from a peer.
#[test]
fn retry_separates_delivery_from_verdicts() {
	for err in [
		Error::Transport("reset".into()),
		Error::IdleTimeout,
		Error::Stream(StreamError::Cancel),
		Error::Closed,
		Error::GoingAway,
		Error::Stream(StreamError::GoingAway),
		Error::Session(SessionError::Unauthorized),
		Error::Session(SessionError::Unknown(0x4)),
		// A session the peer closed for a violation: the next one may pass.
		Error::Session(SessionError::ProtocolViolation),
		Error::Stream(StreamError::Session(SessionError::Cancel)),
		Error::Stream(StreamError::ControlTimeout),
	] {
		assert_eq!(err.retry(), Retry::Same, "{err:?}");
	}
	// What a request asks of a busy peer's session is no different from any other close.
	let busy = Error::Session(SessionError::TooManyRequests);
	assert_eq!(busy.retry(), Retry::Same);
	assert!(busy.busy());
	for err in [
		SessionError::Unauthorized.into(),
		SessionError::MalformedAuthToken.into(),
		SessionError::Expired.into(),
		// This side's own cap, not the peer's.
		Error::TooManyRequests,
		// The stream registry reads 0x7 as something else.
		Error::Stream(StreamError::Unknown(0x7)),
	] {
		assert!(!err.busy(), "{err:?}");
	}
	assert_eq!(Error::Stream(StreamError::Unroutable).retry(), Retry::Reroute);
	for err in [
		Error::Lagged,
		Error::Expired,
		// A violation this side found is a verdict on the peer, not a closed session.
		Error::ProtocolViolation,
		Error::WrongSize,
		Error::Stream(StreamError::WrongSize),
		Error::MalformedTrack,
		Error::Remote(0x7),
		Error::Stream(StreamError::NotFound),
		Error::Stream(StreamError::Unauthorized),
		Error::Stream(StreamError::MalformedTrack),
		Error::Stream(StreamError::Unknown(0x22)),
	] {
		assert_eq!(err.retry(), Retry::Never, "{err:?}");
	}
}

// The registry a code is read with depends on what failed, and picking the wrong one
// silently mistranslates rather than erroring.
#[test]
fn from_transport_selects_the_matching_registry() {
	#[derive(Debug, thiserror::Error)]
	#[error("failed")]
	struct Failed {
		session: Option<u32>,
		stream: Option<u32>,
	}

	impl crate::transport::Error for Failed {
		fn session_error(&self) -> Option<(u32, String)> {
			self.session.map(|code| (code, "closed".to_string()))
		}
		fn stream_error(&self) -> Option<u32> {
			self.stream
		}
	}

	let session = |code| {
		Error::from_transport(Failed {
			session: Some(code),
			stream: None,
		})
	};
	let stream = |code| {
		Error::from_transport(Failed {
			session: None,
			stream: Some(code),
		})
	};

	// A MoQ-layer auth rejection is now classifiable, because the code is specified.
	assert!(matches!(session(0x2), Error::Session(SessionError::Unauthorized)));
	assert_eq!(session(0x2).session(), Some(&SessionError::Unauthorized));
	assert!(matches!(session(0x0), Error::Session(SessionError::Cancel)));

	// Same integer, different space: 0 ends a session cleanly but fails a stream.
	assert!(matches!(stream(0x1), Error::Stream(StreamError::Cancel)));
	assert_eq!(stream(0x1).stream(), Some(&StreamError::Cancel));
	assert!(matches!(stream(0x0), Error::Stream(StreamError::Internal)));
	assert!(matches!(stream(0x5), Error::Stream(StreamError::TooFarBehind)));
	assert!(matches!(stream(0x32), Error::Stream(StreamError::GroupTooLarge)));

	// Assigned lite codes round-trip to the named error. The reserved 32-47 range
	// stays opaque: the draft forbids reading a meaning out of it.
	assert!(matches!(stream(0x34), Error::Stream(StreamError::Old)));
	assert!(matches!(stream(0x38), Error::Stream(StreamError::FrameTooLarge)));
	assert!(matches!(stream(0x31), Error::Stream(StreamError::ControlTimeout)));
	assert!(matches!(stream(0x22), Error::Stream(StreamError::Unknown(0x22))));
	assert!(matches!(session(0x22), Error::Session(SessionError::Unknown(0x22))));

	// Neither: the transport itself failed.
	assert!(matches!(
		Error::from_transport(Failed {
			session: None,
			stream: None
		}),
		Error::Transport(_)
	));
}

/// A local timestamp mistake is told apart from a peer's, and both reach the wire as one code.
#[test]
fn a_local_timestamp_mistake_has_the_wire_code_of_a_peers() {
	let local = Error::from(TimestampError::Untimed);
	let peer = Error::Stream(StreamError::TimestampMismatch);
	assert_eq!(local.stream(), None);
	assert_eq!(peer.stream(), Some(&StreamError::TimestampMismatch));
	for err in [&local, &peer] {
		assert_eq!(StreamError::from(err), StreamError::TimestampMismatch);
		assert_eq!(SessionError::from(err), SessionError::Internal);
		assert_eq!(err.retry(), Retry::Never);
	}
	assert!(matches!(
		local.wire_timestamp(),
		Error::Stream(StreamError::TimestampMismatch)
	));
}
