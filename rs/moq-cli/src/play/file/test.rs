use super::*;

/// Each line is tagged by its kind, and the manifest leaves out what it doesn't know.
#[test]
fn records_are_tagged() {
	let frame = serde_json::to_value(Record::Frame {
		index: 2,
		pts: 66_666,
		wall: 1,
	})
	.unwrap();
	assert_eq!(
		frame,
		serde_json::json!({"type": "frame", "index": 2, "pts": 66_666, "wall": 1})
	);

	let manifest = Manifest {
		moq: "1.0.0",
		implementation: "moq-rs",
		video: Some(VideoManifest {
			rendition: Some("video/hd".into()),
			frames: 3,
			..Default::default()
		}),
		..Default::default()
	};
	let manifest = serde_json::to_value(Record::Manifest(Box::new(manifest))).unwrap();
	assert_eq!(
		manifest,
		serde_json::json!({
			"type": "manifest",
			"moq": "1.0.0",
			"implementation": "moq-rs",
			"video": {"rendition": "video/hd", "frames": 3},
		})
	);
}
