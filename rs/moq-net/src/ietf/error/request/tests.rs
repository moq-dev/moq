use super::*;

const ALL: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

const KINDS: [Kind; 6] = [
	Kind::Subscribe,
	Kind::Fetch,
	Kind::Publish,
	Kind::PublishNamespace,
	Kind::SubscribeNamespace,
	Kind::TrackStatus,
];

/// Every error a rejection distinguishes, plus one it does not, so the checks below cover
/// the whole registry rather than the variants someone remembered. A new arm in
/// [`to_code`] belongs here.
const EVERY_ERROR: [Error; 14] = [
	Error::Duplicate,
	Error::Stream(StreamError::Unauthorized),
	Error::Expired,
	Error::Timeout,
	Error::Stream(StreamError::NotSupported),
	Error::Session(SessionError::Unsupported),
	Error::Stream(StreamError::NotFound),
	Error::InvalidRange,
	Error::Stream(StreamError::Unroutable),
	Error::MalformedTrack,
	Error::Stream(StreamError::MalformedTrack),
	Error::GoingAway,
	Error::Stream(StreamError::GoingAway),
	Error::Remote(0x30),
];

/// Only a refusal that asking again may pass invites a retry. An unroutable offer reads
/// UNINTERESTED, which tells the peer to stop offering, and a session failing with a
/// verdict (`Session(Unsupported)`) keeps it, so neither does.
#[test]
fn only_a_refusal_that_may_pass_invites_a_retry() {
	let retry = crate::auth::RETRY_INITIAL.as_millis() as u64;
	for version in ALL {
		for kind in KINDS {
			for err in EVERY_ERROR {
				let code = to_code(&err, kind, version);
				let expected = match err {
					Error::GoingAway | Error::Stream(StreamError::GoingAway) => retry,
					Error::Stream(StreamError::Unroutable)
						if matches!(kind, Kind::Subscribe | Kind::Fetch | Kind::TrackStatus) =>
					{
						retry
					}
					_ => 0,
				};
				assert_eq!(retry_interval(&err, code), expected, "{version:?} {kind:?} {err:?}");
			}
		}
	}
}

/// A relay bridging a moq-lite revocation onto a moq-transport request refuses it as
/// UNAUTHORIZED, the same as a local refusal.
#[test]
fn a_bridged_revocation_is_unauthorized() {
	for version in ALL {
		for kind in KINDS {
			assert_eq!(
				to_code(&Error::Stream(StreamError::Unauthorized), kind, version),
				UNAUTHORIZED
			);
		}
	}
}

/// A missing broadcast is DOES_NOT_EXIST, never 0x4, which is MALFORMED_AUTH_TOKEN:
/// getting this backwards tells a peer its token is broken when the broadcast simply
/// is not here, so it re-authenticates instead of waiting for the announcement.
#[test]
fn a_missing_broadcast_is_not_here() {
	for kind in [Kind::Subscribe, Kind::Fetch] {
		for version in ALL {
			assert_eq!(to_code(&Error::Stream(StreamError::NotFound), kind, version), 0x10);
			assert!(matches!(
				from_code(0x10, kind, version),
				Error::Stream(StreamError::NotFound)
			));
			assert!(matches!(from_code(0x4, kind, version), Error::Remote(0x4)));
		}
	}

	// A broadcast with no route is, to the peer that asked for it, not here either.
	assert_eq!(
		to_code(
			&Error::Stream(StreamError::Unroutable),
			Kind::Subscribe,
			Version::Draft22
		),
		0x10
	);
}

/// A refused route says UNINTERESTED to the requests that offer content.
#[test]
fn an_unroutable_offer_is_uninterested() {
	for kind in [Kind::Publish, Kind::PublishNamespace, Kind::SubscribeNamespace] {
		assert_eq!(
			to_code(&Error::Stream(StreamError::Unroutable), kind, Version::Draft22),
			0x20
		);
		assert!(matches!(
			from_code(0x20, kind, Version::Draft22),
			Error::Stream(StreamError::Unroutable)
		));
	}
}

/// A token refused for a full session may pass once another is withdrawn.
#[test]
fn a_full_session_invites_a_retry() {
	let err = Error::Session(SessionError::TooManyRequests);
	for version in ALL {
		for kind in KINDS {
			let code = to_code(&err, kind, version);
			assert_eq!(code, EXCESSIVE_LOAD);
			assert_ne!(retry_interval(&err, code), 0);
		}
	}
}

#[test]
fn token_refusals_use_their_codes() {
	let err = Error::Decode(DecodeError::MalformedAuthToken);
	for version in ALL {
		for kind in KINDS {
			assert_eq!(to_code(&err, kind, version), 0x4);
			assert_eq!(to_code(&Error::Expired, kind, version), 0x5);
			assert!(matches!(from_code(0x5, kind, version), Error::Expired));
		}
	}
}

#[test]
fn going_away_and_unsupported_extension_round_trip() {
	use crate::ietf::properties::Refused;
	for version in ALL {
		for kind in KINDS {
			assert_eq!(to_code(&Error::GoingAway, kind, version), GOING_AWAY);
			assert!(matches!(from_code(GOING_AWAY, kind, version), Error::GoingAway));
			// UNSUPPORTED_EXTENSION has no public error: it is sent only for a refused
			// Mandatory Track Property, and reads back as the track being unsupported.
			assert_eq!(to_refused_code(Refused::Extension, kind, version), 0x33);
			assert_eq!(to_refused_code(Refused::Unsupported, kind, version), NOT_SUPPORTED);
			assert!(matches!(
				from_code(0x33, kind, version),
				Error::Stream(StreamError::NotSupported)
			));
		}
	}
}

#[test]
fn fetch_refusals_follow_each_drafts_registry() {
	for version in ALL {
		assert_eq!(to_code(&Error::InvalidRange, Kind::Fetch, version), 0x11);
		assert!(matches!(from_code(0x11, Kind::Fetch, version), Error::InvalidRange));
		// Draft 18's INVALID_JOINING_REQUEST_ID is what later drafts call DOES_NOT_EXIST.
		match version {
			Version::Draft18 => assert!(matches!(
				from_code(INVALID_JOINING_REQUEST_ID, Kind::Fetch, version),
				Error::Stream(StreamError::NotFound)
			)),
			_ => assert!(matches!(from_code(0x32, Kind::Fetch, version), Error::Remote(0x32))),
		}
	}
}

/// Every code we send must decode back to what we meant on the same draft and
/// request, or two moq-net peers disagree about what a rejection said.
#[test]
fn every_emitted_code_round_trips() {
	for version in ALL {
		for kind in KINDS {
			for err in &EVERY_ERROR {
				let code = to_code(err, kind, version);
				let decoded = from_code(code, kind, version);
				assert_eq!(
					to_code(&decoded, kind, version),
					code,
					"{err:?} on {version:?}/{kind:?} did not survive a round trip"
				);
			}
		}
	}
}

/// Every code we put in a rejection has to be one the negotiated draft registers for
/// that request. The table is transcribed from the drafts (draft-18 section 15.11.2
/// on), not derived from the mapping, so a mistake in the mapping cannot talk the
/// assertion into agreeing with it. Draft-23's is its own (section 16.12.2): it adds
/// UNAVAILABLE (0xA) and no longer has PREFIX_OVERLAP (0x30), nor the 0x19 and 0x32
/// that earlier drafts retired.
#[test]
fn only_registered_codes_reach_the_wire() {
	fn registered(version: Version) -> &'static [u64] {
		match version {
			Version::Draft18 | Version::Draft20 | Version::Draft22 => &[
				0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x9, 0x10, 0x11, 0x12, 0x19, 0x20, 0x30, 0x31, 0x32, 0x33, 0x34,
				0x35, 0x36,
			],
			_ => &[
				0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x9, 0xA, 0x10, 0x11, 0x12, 0x20, 0x31, 0x33, 0x34, 0x35, 0x36,
			],
		}
	}

	// Sent but never read back as itself: a peer's MALFORMED_AUTH_TOKEN stays remote.
	let malformed = Error::Decode(DecodeError::MalformedAuthToken);
	for version in ALL {
		for kind in KINDS {
			for err in EVERY_ERROR.iter().chain([&malformed]) {
				let code = to_code(err, kind, version);
				assert!(
					registered(version).contains(&code),
					"{err:?} sends {code:#x}, which {version} does not register for {kind:?}"
				);
			}
		}
	}
}

/// UNAVAILABLE (0xA) is new in draft-23 (section 12.3): a responder that cannot fulfill
/// the request now, such as a relay without stream credit to forward it. We never send
/// it, and no local error means it, so a peer's stays the remote code it was; the Retry
/// Interval rides beside it in REQUEST_ERROR.
#[test]
fn unavailable_stays_the_peers_code() {
	const UNAVAILABLE: u64 = 0xA;
	for version in ALL {
		for kind in KINDS {
			assert!(
				matches!(from_code(UNAVAILABLE, kind, version), Error::Remote(0xA)),
				"{version:?} {kind:?}"
			);
			for err in &EVERY_ERROR {
				assert_ne!(to_code(err, kind, version), UNAVAILABLE, "{version:?} {kind:?} {err:?}");
			}
		}
	}
}

/// A failure with no registered meaning says INTERNAL_ERROR rather than borrowing a
/// number that means something else, and comes back as the opaque remote code it was.
#[test]
fn an_unregistered_error_is_internal() {
	for err in [
		Error::Duplicate,
		Error::Stream(StreamError::Cancel),
		Error::ProtocolViolation,
		Error::Closed,
	] {
		for kind in KINDS {
			assert_eq!(
				to_code(&err, kind, Version::Draft22),
				INTERNAL_ERROR,
				"{err} is not internal on {kind:?}"
			);
		}
	}

	assert!(matches!(
		from_code(INTERNAL_ERROR, Kind::Subscribe, Version::Draft22),
		Error::Remote(0)
	));
}
