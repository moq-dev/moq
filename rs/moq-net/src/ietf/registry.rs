use super::*;
use crate::{DecodeError, Error, StreamError, registry::IETF};
use serde_json::json;

#[test]
fn messages() {
	assert_eq!(
		IETF["messages"],
		json!({
			"SETUP": crate::setup::SETUP,
			"REQUEST_UPDATE": SubscribeUpdate::ID,
			"SUBSCRIBE": Subscribe::ID,
			"SUBSCRIBE_OK": SubscribeOk::ID,
			"REQUEST_ERROR": RequestError::ID,
			"PUBLISH_NAMESPACE": PublishNamespace::ID,
			"REQUEST_OK": RequestOk::ID,
			"NAMESPACE": Namespace::ID,
			"PUBLISH_DONE": PublishDone::ID,
			"TRACK_STATUS": TrackStatus::ID,
			"NAMESPACE_DONE": NamespaceDone::ID,
			"PUBLISH_SKIPPED": PublishSkipped::ID,
			"GOAWAY": GoAway::ID,
			"FETCH": Fetch::ID,
			"FETCH_OK": FetchOk::ID,
			"PUBLISH": Publish::ID,
			"PUBLISH_OK": PublishOk::ID,
			"SUBSCRIBE_NAMESPACE": SubscribeNamespace::ID,
			"SUBSCRIBE_TRACKS": SubscribeTracks::ID,
		})
	);
	assert_eq!(TrackStatusOk::ID, RequestOk::ID);
	assert_eq!(PublishNamespaceUpdate::ID, SubscribeUpdate::ID);
	assert_eq!(
		IETF["limits"]["MAX_CONTROL_MESSAGE_SIZE"],
		message::MAX_CONTROL_MESSAGE_SIZE
	);
}

#[test]
fn streams() {
	let streams = &IETF["streams"];
	assert_eq!(streams["FETCH"], FetchHeader::TYPE);
	assert_eq!(streams["SUBGROUP"], GroupFlags::START);
	assert_eq!(streams["SUBGROUP_END"], GroupFlags::END);
	assert_eq!(streams["SUBGROUP_NO_PRIORITY"], GroupFlags::START_NO_PRIORITY);
	assert_eq!(streams["SUBGROUP_NO_PRIORITY_END"], GroupFlags::END_NO_PRIORITY);
	assert_eq!(streams["FIRST_OBJECT_BIT"], GroupFlags::FIRST_OBJECT_BIT);
}

#[test]
fn request_errors() {
	use StreamError::*;
	use error::request::*;
	let code = |error| to_code(&error, Kind::Fetch, Version::Draft22);
	assert_eq!(
		IETF["requestErrors"],
		json!({
			"INTERNAL_ERROR": code(Error::Stream(Internal)),
			"UNAUTHORIZED": code(Error::Stream(Unauthorized)),
			"TIMEOUT": code(Error::Timeout),
			"NOT_SUPPORTED": code(Error::Stream(NotSupported)),
			"MALFORMED_AUTH_TOKEN": code(Error::Decode(DecodeError::MalformedAuthToken)),
			"EXPIRED_AUTH_TOKEN": code(Error::Expired),
			"GOING_AWAY": code(Error::GoingAway),
			"EXCESSIVE_LOAD": EXCESSIVE_LOAD,
			"DOES_NOT_EXIST": code(Error::Stream(NotFound)),
			"INVALID_RANGE": code(Error::InvalidRange),
			"MALFORMED_TRACK": code(Error::MalformedTrack),
			"DUPLICATE_SUBSCRIPTION": DUPLICATE_SUBSCRIPTION,
			"UNINTERESTED": to_code(&Error::Stream(Unroutable),Kind::Publish,Version::Draft22),
			"INVALID_JOINING_REQUEST_ID": INVALID_JOINING_REQUEST_ID,
			"UNSUPPORTED_EXTENSION": to_refused_code(properties::Refused::Extension,Kind::Subscribe,Version::Draft23),
			"INVALID_FILTER": INVALID_FILTER,
		})
	);
}

#[test]
fn publish_done() {
	use PublishDoneStatus::*;
	let status = &IETF["publishDone"];
	assert_eq!(status["INTERNAL_ERROR"], InternalError.code());
	assert_eq!(status["UNAUTHORIZED"], Unauthorized.code());
	assert_eq!(status["TRACK_ENDED"], TrackEnded.code());
	assert_eq!(status["UPDATE_FAILED"], UpdateFailed.code());
	assert_eq!(status["EXPIRED_AUTH_TOKEN"], ExpiredAuthToken.code());
	assert_eq!(status["MALFORMED_TRACK"], MalformedTrack.code());
	let ended = PublishDone {
		status_code: status["SUBSCRIPTION_ENDED"].as_u64().unwrap(),
		stream_count: 0,
		reason_phrase: Default::default(),
	};
	ended.end(Version::Draft18).unwrap();
	assert!(ended.end(Version::Draft22).is_err());
}
