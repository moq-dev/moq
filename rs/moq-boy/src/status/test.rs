use super::*;
use serde_json::json;

#[test]
fn inputs_serialize_as_an_object_even_after_release() {
	let mut status = Status {
		buttons: vec![Button::Up, Button::A],
		inputs: BTreeMap::from([("one".into(), vec![Button::Up, Button::A])]),
		latency: BTreeMap::from([("one".into(), vec![])]),
		stats: StatsReport {
			video_secs: 0,
			audio_secs: 0,
			emulation_secs: 0,
			wall_secs: 0,
		},
		location: None,
	};
	let held = serde_json::to_value(&status).unwrap();
	assert_eq!(held["inputs"], json!({"one": ["up", "a"]}));
	assert_eq!(held["buttons"], json!(["up", "a"]));

	status.buttons.clear();
	status.inputs.clear();
	let released = serde_json::to_value(&status).unwrap();
	assert_eq!(released["inputs"], json!({}));
	assert_eq!(released["latency"], json!({"one": []}));
}
