use super::*;

#[test]
fn properties() {
	let registry: serde_json::Value =
		serde_json::from_str(include_str!("../../../../../../vectors/protocol/loc.json")).unwrap();
	assert_eq!(
		registry["properties"],
		serde_json::json!({
			"TIMESCALE": PROP_TIMESCALE,
			"TIMESTAMP": PROP_TIMESTAMP,
			"TIMESTAMP_DRAFT03": PROP_TIMESTAMP_DRAFT03,
		})
	);
}
