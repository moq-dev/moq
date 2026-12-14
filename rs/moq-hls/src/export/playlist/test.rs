use super::*;

#[test]
fn query_cannot_inject_playlist_lines_or_map_attributes() {
	let snapshot = Snapshot {
		target_duration: 1,
		media_sequence: 0,
		discontinuity_sequence: 0,
		segments: vec![Segment {
			segment: 0,
			tag: "abcd".into(),
			map: None,
			duration: Duration::from_secs(1),
			gap: false,
			discontinuity: false,
			program_date_time: None,
		}],
		finished: false,
		generation: None,
	};

	let out = render_media(
		&snapshot,
		"init",
		Some("jwt=a%2Fb&x=\"\r\n#EXT-X-ENDLIST\0\u{7f}\u{85}"),
	);
	let suffix = "?jwt=a%2Fb&x=%22%0D%0A#EXT-X-ENDLIST%00%7F%C2%85";
	assert!(out.contains(&format!("#EXT-X-MAP:URI=\"init.init.mp4{suffix}\"\n")));
	assert!(out.ends_with(&format!("seg/abcd.0.m4s{suffix}\n")));
}
