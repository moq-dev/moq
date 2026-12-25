use super::*;
use crate::registry::IETF;

#[test]
fn track_properties() {
	assert_eq!(IETF["limits"]["MAX_PROPERTIES"], MAX_PROPERTIES);
	assert_eq!(IETF["limits"]["MAX_KVP_VALUE_LEN"], MAX_KVP_VALUE_LEN);
	assert_eq!(
		IETF["trackProperties"],
		serde_json::json!({
			"MAX_CACHE_DURATION": MAX_CACHE_DURATION,
			"IMMUTABLE": IMMUTABLE,
			"DEFAULT_PUBLISHER_PRIORITY": DEFAULT_PUBLISHER_PRIORITY,
			"DEFAULT_PUBLISHER_GROUP_ORDER": DEFAULT_PUBLISHER_GROUP_ORDER,
			"DYNAMIC_GROUPS": DYNAMIC_GROUPS,
			"COMPRESSION": crate::ietf::flate::COMPRESSION,
			"ID_TIMESCALE": TIMESCALE,
		})
	);
}

#[test]
fn mandatory_range() {
	let range = &IETF["mandatoryTrackProperty"];
	let first = range["first"].as_u64().unwrap();
	let last = range["last"].as_u64().unwrap();
	for (id, mandatory) in [(first - 1, false), (first, true), (last, true), (last + 1, false)] {
		let props = TrackProperties {
			version: Version::Draft22,
			values: vec![Property {
				id,
				value: Value::Int(0),
			}],
		};
		assert_eq!(props.mandatory(), mandatory, "{id:#x}");
	}
}
