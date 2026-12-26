use std::sync::LazyLock;

use serde_json::Value;

use crate::{SessionError, StreamError, Version, ietf, lite};

pub(crate) static LITE: LazyLock<Value> =
	LazyLock::new(|| serde_json::from_str(include_str!("../../../vectors/protocol/lite.json")).unwrap());
pub(crate) static IETF: LazyLock<Value> =
	LazyLock::new(|| serde_json::from_str(include_str!("../../../vectors/protocol/ietf.json")).unwrap());

#[test]
fn versions() {
	for (registry, lite) in [(&*LITE, true), (&*IETF, false)] {
		let versions = Version::ALL.iter().filter(|v| v.is_lite() == lite);
		let count = versions.clone().count();
		for key in ["versions", "alpns"] {
			assert_eq!(registry[key].as_object().unwrap().len(), count);
		}
		for version in versions {
			let draft = format!("DRAFT_{}", version.as_str().rsplit('-').next().unwrap());
			assert_eq!(registry["versions"][&draft], version.code());
			assert_eq!(registry["alpns"][&draft], version.alpn());
		}
	}
}

#[test]
fn session_errors() {
	use SessionError::*;
	use ietf::error::session::*;
	let shared = [
		("NO_ERROR", Cancel),
		("INTERNAL_ERROR", Internal),
		("UNAUTHORIZED", Unauthorized),
		("PROTOCOL_VIOLATION", ProtocolViolation),
		("TOO_MANY_REQUESTS", TooManyRequests),
		("GOAWAY_TIMEOUT", GoawayTimeout),
		("CONTROL_MESSAGE_TIMEOUT", Timeout),
		("VERSION_NEGOTIATION_FAILED", SessionError::Version),
		("MALFORMED_AUTH_TOKEN", MalformedAuthToken),
		("EXPIRED_AUTH_TOKEN", Expired),
	];
	let extra = [
		("INVALID_REQUEST_ID", INVALID_REQUEST_ID),
		("KEY_VALUE_FORMATTING", KEY_VALUE_FORMATTING),
		("INVALID_PATH", INVALID_PATH),
		("AUTH_TOKEN_CACHE_OVERFLOW", AUTH_TOKEN_CACHE_OVERFLOW),
		("UNKNOWN_AUTH_TOKEN_ALIAS", UNKNOWN_AUTH_TOKEN_ALIAS),
		("INVALID_AUTHORITY", INVALID_AUTHORITY),
	];
	let lite = &LITE["sessionErrors"];
	let ietf = &IETF["sessionErrors"];
	assert_eq!(lite.as_object().unwrap().len(), shared.len() + 1);
	assert_eq!(ietf.as_object().unwrap().len(), shared.len() + extra.len());
	for (name, error) in shared.iter().chain(&[("NOT_SUPPORTED", Unsupported)]) {
		let code = lite::error::to_session_code(error);
		assert_eq!(lite[*name], code, "{name}");
		assert_eq!(&SessionError::from_code(code), error);
	}
	for (name, error) in shared.into_iter().chain(extra) {
		let code = ietf::error::to_session_code(&error);
		assert_eq!(ietf[name], code, "{name}");
		assert_eq!(ietf::error::from_session_code(code), error);
	}
}

#[test]
fn stream_errors() {
	use StreamError::*;
	let shared = [
		("INTERNAL_ERROR", Internal),
		("CANCELLED", Cancel),
		("DELIVERY_TIMEOUT", DeliveryTimeout),
		("SESSION_CLOSED", Session(SessionError::Internal)),
		("GOING_AWAY", GoingAway),
		("TOO_FAR_BEHIND", TooFarBehind),
		("MALFORMED_TRACK", MalformedTrack),
	];
	let extra = [
		("NOT_SUPPORTED", NotSupported),
		("CONTROL_TIMEOUT", ControlTimeout),
		("GROUP_TOO_LARGE", GroupTooLarge),
		("NOT_FOUND", NotFound),
		("OLD", Old),
		("EVICTED", Evicted),
		("UNROUTABLE", Unroutable),
		("WRONG_SIZE", WrongSize),
		("FRAME_TOO_LARGE", FrameTooLarge),
		("TIMESTAMP_MISMATCH", TimestampMismatch),
		("SKIP", Skip),
		("UNAUTHORIZED", Unauthorized),
	];
	let lite = &LITE["streamErrors"];
	let ietf = &IETF["streamErrors"];
	assert_eq!(lite.as_object().unwrap().len(), shared.len() + extra.len());
	assert_eq!(ietf.as_object().unwrap().len(), shared.len() + 1);
	assert_eq!(ietf["EXPIRED_AUTH_TOKEN"], ietf::error::EXPIRED_AUTH_TOKEN);
	for (name, error) in &shared {
		let code = ietf::error::to_stream_code(error);
		assert_eq!(ietf[*name], code, "{name}");
		assert_eq!(&ietf::error::from_stream_code(code), error);
	}
	for (name, error) in shared.into_iter().chain(extra) {
		let code = error.to_code();
		assert_eq!(lite[name], code, "{name}");
		assert_eq!(StreamError::from_code(code), error);
	}
}

#[test]
fn goaway_uri_limit() {
	use crate::coding::{Decoder, Encoder};
	use crate::{ietf::Message as _, lite::Message as _};
	let max = usize::try_from(LITE["limits"]["MAX_URI"].as_u64().unwrap()).unwrap();
	let lite = lite::Version::Lite07;
	let ietf = ietf::Version::Draft22;
	for len in [max, max + 1] {
		let uri = "a".repeat(len);
		let mut buf = Vec::new();
		Encoder::new(&mut buf, lite.into()).string(&uri).unwrap();
		assert_eq!(
			lite::Goaway::decode_msg(&mut Decoder::new(&buf, lite.into()), lite).is_ok(),
			len == max
		);
		buf.clear();
		Encoder::new(&mut buf, ietf.into()).string(&uri).unwrap();
		buf.push(0); // Timeout
		assert_eq!(
			ietf::GoAway::decode_msg(&mut Decoder::new(&buf, ietf.into()), ietf).is_ok(),
			len == max
		);
	}
}
