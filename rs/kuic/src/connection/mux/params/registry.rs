use super::*;
use serde_json::json;

#[test]
fn transport_parameters() {
	let registry: serde_json::Value =
		serde_json::from_str(include_str!("../../../../../../vectors/protocol/qmux.json")).unwrap();
	assert_eq!(registry["limits"]["DEFAULT_MAX_RECORD_SIZE"], DEFAULT_MAX_RECORD_SIZE);
	// JSON numbers above 2^53 would lose precision in the JS reader.
	assert_eq!(
		registry["parameters"],
		json!({
			"MAX_IDLE_TIMEOUT": MAX_IDLE_TIMEOUT,
			"INITIAL_MAX_DATA": INITIAL_MAX_DATA,
			"INITIAL_MAX_STREAM_DATA_BIDI_LOCAL": INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
			"INITIAL_MAX_STREAM_DATA_BIDI_REMOTE": INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
			"INITIAL_MAX_STREAM_DATA_UNI": INITIAL_MAX_STREAM_DATA_UNI,
			"INITIAL_MAX_STREAMS_BIDI": INITIAL_MAX_STREAMS_BIDI,
			"INITIAL_MAX_STREAMS_UNI": INITIAL_MAX_STREAMS_UNI,
			"RESET_STREAM_AT": RESET_STREAM_AT,
			"MAX_DATAGRAM_FRAME_SIZE": MAX_DATAGRAM_FRAME_SIZE,
			"MAX_RECORD_SIZE": format!("{MAX_RECORD_SIZE:#018x}"),
			"APPLICATION_PROTOCOLS": format!("{APPLICATION_PROTOCOLS:#018x}"),
		})
	);
}
