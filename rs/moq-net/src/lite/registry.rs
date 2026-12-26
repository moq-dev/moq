use super::*;
use crate::registry::LITE;
use serde_json::json;

#[test]
fn streams() {
	use ControlType::*;
	assert_eq!(
		LITE["bidi"],
		json!({
			"Subscribe": Subscribe as u64, "Probe": Probe as u64, "Goaway": Goaway as u64,
			"Track": Track as u64, "Auth": Auth as u64, "Tracks": Tracks as u64, "Datagrams": Datagrams as u64,
		})
	);
	let legacy = &LITE["legacyBidi"];
	assert_eq!(legacy["Session"], Session as u64);
	assert_eq!(legacy["Announce"], Announce as u64);
	assert_eq!(legacy["Fetch"], Fetch as u64);
	assert_eq!(
		LITE["uni"],
		json!({
			"Group": DataType::Group as u64, "Setup": DataType::Setup as u64, "Announce": DataType::Announce as u64,
		})
	);
}

#[test]
fn message_limits() {
	let limits = &LITE["limits"];
	assert_eq!(limits["MAX_MESSAGE_SIZE"], message::MAX_MESSAGE_SIZE);
	assert_eq!(limits["MAX_MESSAGE_SIZE"], Setup::MAX_SIZE);
	assert_eq!(limits["MAX_GROUP_SIZE"], Group::MAX_SIZE);
	assert_eq!(limits["MAX_DATAGRAM_SIZE"], Datagram::MAX_SIZE);
}

#[cfg(feature = "async")]
#[test]
fn session_limits() {
	let limits = crate::session::Limits::default();
	assert_eq!(LITE["limits"]["announces"], limits.announces);
	assert_eq!(LITE["limits"]["announce_bytes"], limits.announce_bytes);
	assert_eq!(LITE["limits"]["tracks"], limits.tracks);
}
