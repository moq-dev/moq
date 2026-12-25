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
			parts: Vec::new(),
		}],
		finished: false,
		vod: false,
		generation: None,
		part_target: None,
		hold_back: None,
		open: None,
		skip: false,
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

/// A publisher's clock may put a segment's wall time at the end of [`Wall`]'s range: the
/// playlist still renders, with the next segment restating its own.
#[test]
fn program_date_time_at_the_end_of_wall_renders() {
	let pdt = Wall::from_unix_secs(u64::MAX / 1_000_000_000);
	let segment = |segment| Segment {
		segment,
		tag: "abcd".into(),
		map: None,
		duration: Duration::from_secs(1),
		gap: false,
		discontinuity: false,
		program_date_time: Some(pdt),
		parts: Vec::new(),
	};
	let snapshot = Snapshot {
		target_duration: 1,
		media_sequence: 0,
		discontinuity_sequence: 0,
		segments: vec![segment(0), segment(1)],
		finished: false,
		vod: false,
		generation: None,
		part_target: None,
		hold_back: None,
		open: None,
		skip: false,
	};

	let out = render_media(&snapshot, "init", None);
	assert_eq!(out.matches("#EXT-X-PROGRAM-DATE-TIME:").count(), 2);
}

/// A GOP overrunning the whole skip boundary is new to every player when its segment completes, so
/// a delta update still lists it.
#[test]
fn a_delta_lists_the_newest_segment_however_long() {
	let segment = |segment, secs| Segment {
		segment,
		tag: "abcd".into(),
		map: None,
		duration: Duration::from_secs(secs),
		gap: false,
		discontinuity: false,
		program_date_time: None,
		parts: Vec::new(),
	};
	let snapshot = Snapshot {
		target_duration: 4,
		media_sequence: 0,
		discontinuity_sequence: 0,
		segments: vec![segment(0, 2), segment(1, 30)],
		finished: false,
		vod: false,
		generation: None,
		part_target: Some(Duration::from_millis(500)),
		hold_back: None,
		open: None,
		skip: true,
	};

	let out = render_media(&snapshot, "init", None);
	assert!(out.contains("#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n"), "{out}");
	assert!(out.ends_with("seg/abcd.1.m4s\n"), "{out}");
}
