use super::*;

#[test]
fn setup_parameters() {
	assert_eq!(
		crate::registry::LITE["setup"],
		serde_json::json!({
			"Probe": PARAM_PROBE, "Path": PARAM_PATH, "Role": PARAM_ROLE, "Cost": PARAM_COST,
			"Node ID": PARAM_HOP, "Implementation": PARAM_IMPLEMENTATION, "Token": PARAM_TOKEN,
			"Track Resync": PARAM_TRACK_RESYNC, "Handover": PARAM_HANDOVER,
		})
	);
}
