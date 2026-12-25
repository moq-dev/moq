// Both the string parser and serde's Value path enforce the resolved byte limit.
fn assert_bound_error_both(value: serde_json::Value, expected: &str) {
	let json = serde_json::to_string(&value).unwrap();
	let error = Catalog::<()>::from_str(&json).expect_err("string parser must reject catalog");
	assert_eq!(error.classify(), serde_json::error::Category::Data);
	assert!(error.to_string().contains(expected), "unexpected string error: {error}");
	let error = serde_json::from_value::<Catalog<()>>(value).expect_err("Value parser must reject catalog");
	assert_eq!(error.classify(), serde_json::error::Category::Data);
	assert!(error.to_string().contains(expected), "unexpected Value error: {error}");
}

#[test]
fn a_repeated_member_is_refused() {
	for json in [
		r#"{"version":"draft-01","version":"draft-01","tracks":[]}"#,
		r#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc","name":"w"}]}"#,
		r#"{"version":"draft-01","tracks":[],"x":{"a":[{"b":1,"b":2}]}}"#,
	] {
		let error = Catalog::<()>::from_str(json).expect_err(json);
		assert_eq!(error.classify(), serde_json::error::Category::Data, "{json}");
		assert!(error.to_string().contains("duplicate member"), "{json}: {error}");
	}
	Catalog::<()>::from_str(r#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc"}],"x":{"a":1}}"#).unwrap();
}

#[test]
fn more_than_64_tracks_and_init_entries_are_accepted_within_the_byte_limits() {
	const ENTRIES: usize = 65;
	let tracks: Vec<_> = (0..ENTRIES)
		.map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": format!("i{i}")}))
		.collect();
	let entries: Vec<_> = (0..ENTRIES)
		.map(|i| serde_json::json!({"id": format!("i{i}"), "type": "inline", "data": "AQID"}))
		.collect();
	let value = serde_json::json!({"version": "draft-01", "tracks": tracks, "initDataList": entries});
	let json = serde_json::to_string(&value).unwrap();
	let from_string = Catalog::<()>::from_str(&json).unwrap();
	let from_value = serde_json::from_value::<Catalog<()>>(value).unwrap();
	assert_eq!(from_string, from_value);
	assert_eq!(from_string.tracks.len(), ENTRIES);
	assert!(
		from_string
			.tracks
			.iter()
			.all(|track| track.init_data.as_deref() == Some("AQID"))
	);
}

#[test]
fn aggregate_reference_limit_precedes_resolution_errors() {
	// If reference resolution starts before the complete size preflight, the
	// first missing reference wins instead of the size error. This also makes
	// a late/post-expansion guard fail without requiring a huge allocation.
	let mut tracks = vec![serde_json::json!({"name": "missing", "packaging": "loc", "initRef": "absent"})];
	tracks
		.extend((0..65).map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"})));
	assert_bound_error_both(
		serde_json::json!({
			"version": "draft-01",
			"tracks": tracks,
			"initDataList": [{"id": "shared", "type": "inline", "data": "A".repeat(512 * 1024)}],
		}),
		"MSF catalog exceeds 33554432 resolved initData bytes",
	);
}

#[test]
fn aggregate_limit_counts_inline_and_referenced_data() {
	let mut tracks = vec![serde_json::json!({
		"name": "inline", "packaging": "loc", "initData": "B".repeat(1024),
	})];
	tracks
		.extend((0..64).map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"})));
	assert_bound_error_both(
		serde_json::json!({
			"version": "draft-01",
			"tracks": tracks,
			"initDataList": [{"id": "shared", "type": "inline", "data": "A".repeat(512 * 1024)}],
		}),
		"MSF catalog exceeds 33554432 resolved initData bytes",
	);
}

#[test]
fn shared_references_accept_exact_resolved_byte_limit() {
	const TRACKS: usize = 128;
	let payload = "A".repeat(MAX_INIT_BYTES / TRACKS);
	let mut tracks: Vec<_> = (0..TRACKS)
		.map(|i| serde_json::json!({"name": format!("v{i}"), "packaging": "loc", "initRef": "shared"}))
		.collect();
	// Matching inline + reference counts once, preserving upstream semantics.
	tracks[0]["initData"] = serde_json::json!(payload);
	let value = serde_json::json!({
		"version": "draft-01",
		"tracks": tracks,
		"initDataList": [{"id": "shared", "type": "inline", "data": payload}],
	});
	let json = serde_json::to_string(&value).unwrap();
	for catalog in [
		Catalog::<()>::from_str(&json).unwrap(),
		serde_json::from_value::<Catalog<()>>(value).unwrap(),
	] {
		assert_eq!(catalog.tracks.len(), TRACKS);
		assert_eq!(
			catalog
				.tracks
				.iter()
				.map(|track| track.init_data.as_ref().unwrap().len())
				.sum::<usize>(),
			MAX_INIT_BYTES,
		);
		assert!(
			catalog
				.tracks
				.iter()
				.all(|track| track.init_data.as_deref() == Some(payload.as_str()))
		);
		assert!(catalog.tracks.iter().all(|track| track.init_ref.is_none()));
	}
}

#[test]
fn writing_refuses_what_the_reader_refuses_for_resolved_init_data() {
	const TRACKS: usize = 128;
	// Deduplicated on the wire, so only the resolved limit can refuse it.
	let payload: Arc<str> = "A".repeat(MAX_INIT_BYTES / TRACKS).into();
	let track = |name: String, data: Arc<str>| {
		let mut track = Track::new(name, Packaging::Loc);
		track.init_data = Some(data);
		track
	};
	let mut catalog = Catalog::new((0..TRACKS).map(|i| track(format!("v{i}"), payload.clone())).collect());
	let json = catalog.to_json().unwrap();
	assert_eq!(Catalog::<()>::from_str(&json).unwrap(), catalog);

	catalog.tracks.push(track("extra".to_string(), "A".into()));
	let expected = "MSF catalog exceeds 33554432 resolved initData bytes";
	assert_eq!(catalog.to_json().unwrap_err().to_string(), expected);
	assert_eq!(serde_json::to_value(&catalog).unwrap_err().to_string(), expected);
}

#[test]
fn serialized_catalog_byte_limit_is_exact_and_precedes_parsing() {
	let mut json = r#"{"version":"draft-01","tracks":[]}"#.to_string();
	json.extend(std::iter::repeat_n(' ', MAX_BYTES - json.len()));
	assert!(Catalog::<()>::from_str(&json).unwrap().tracks.is_empty());
	// Invalid trailing JSON proves that the byte guard runs before parsing.
	json.push('!');
	let error = Catalog::<()>::from_str(&json).unwrap_err();
	assert_eq!(error.classify(), serde_json::error::Category::Data);
	assert!(
		error
			.to_string()
			.contains("MSF catalog exceeds 1048576 serialized bytes")
	);
}

/// The limits every hang and MSF catalog implementation shares.
#[test]
fn the_limits_match_the_shared_fixture() {
	let limits: serde_json::Value =
		serde_json::from_str(include_str!("../../hang/fixtures/catalog-limits.json")).unwrap();
	assert_eq!(limits["bytes"], MAX_BYTES);
	assert_eq!(limits["renditions"], MAX_RENDITIONS);
}

#[test]
fn to_json_refuses_a_catalog_over_the_byte_limit() {
	let mut catalog = Catalog::new(vec![video_track()]);
	let base = catalog.to_json().unwrap().len();
	catalog.tracks[0].name.push_str(&"x".repeat(MAX_BYTES - base));
	let json = catalog.to_json().unwrap();
	assert_eq!(json.len(), MAX_BYTES);
	assert_eq!(Catalog::from_str(&json).unwrap(), catalog);

	catalog.tracks[0].name.push('x');
	let error = catalog.to_json().unwrap_err().to_string();
	assert_eq!(error, "MSF catalog exceeds 1048576 serialized bytes");
}

#[test]
fn a_catalog_holds_256_renditions() {
	let rendition = |i: usize| Track {
		name: format!("v{i}"),
		..video_track()
	};
	let mut catalog = Catalog::new((0..MAX_RENDITIONS).map(rendition).collect());
	// Neither a timeline nor the multiplex the renditions came from is another rendition.
	catalog.tracks.push(Track {
		role: None,
		packaging: Packaging::MediaTimeline,
		..rendition(MAX_RENDITIONS)
	});
	catalog.tracks.push(Track {
		packaging: Packaging::Mpeg2ts,
		..rendition(MAX_RENDITIONS + 1)
	});
	let json = catalog.to_json().unwrap();
	assert_eq!(Catalog::from_str(&json).unwrap(), catalog);

	catalog.tracks.push(rendition(MAX_RENDITIONS + 2));
	let error = catalog.to_json().unwrap_err().to_string();
	assert_eq!(error, "MSF catalog lists more than 256 renditions");

	let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
	let first = value["tracks"][0].clone();
	value["tracks"].as_array_mut().unwrap().push(first);
	assert_bound_error_both(value, &error);
}

#[test]
fn track_namespace_round_trips() {
	for version in ["1", "\"draft-01\""] {
		let wire = format!(
			r#"{{"version": {version}, "tracks": [{{"name": "video", "namespace": "room/left", "packaging": "loc"}}]}}"#
		);
		let catalog = Catalog::<()>::from_str(&wire).unwrap();
		let encoded: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
		assert_eq!(encoded["tracks"][0]["namespace"], "room/left");
	}
}

use super::*;

fn video_track() -> Track {
	Track {
		name: "video0".to_string(),
		namespace: None,
		packaging: Packaging::Legacy,
		mpeg2ts_mode: None,
		mpeg2ts_packet_size: None,
		mpeg2ts_program_number: None,
		mpeg2ts_pcr_pid: None,
		mpeg2ts_random_access: None,
		mpeg2ts_mux_rate: None,
		is_live: true,
		role: Some(Role::Video),
		label: None,
		lang: None,
		codec: Some("avc3.64001f".to_string()),
		width: Some(1280),
		height: Some(720),
		framerate: Some(30.0),
		samplerate: None,
		channel_config: None,
		bitrate: Some(6_000_000),
		init_data: None,
		init_ref: None,
		render_group: Some(1),
		alt_group: None,
		max_grp_sap_starting_type: None,
		max_obj_sap_starting_type: None,
		jitter: None,
		delay: None,
		max_group_duration: None,
	}
}

fn audio_track() -> Track {
	Track {
		name: "audio0".to_string(),
		namespace: None,
		packaging: Packaging::Legacy,
		mpeg2ts_mode: None,
		mpeg2ts_packet_size: None,
		mpeg2ts_program_number: None,
		mpeg2ts_pcr_pid: None,
		mpeg2ts_random_access: None,
		mpeg2ts_mux_rate: None,
		is_live: true,
		role: Some(Role::Audio),
		label: None,
		lang: None,
		codec: Some("opus".to_string()),
		width: None,
		height: None,
		framerate: None,
		samplerate: Some(48_000),
		channel_config: Some("2".to_string()),
		bitrate: Some(128_000),
		init_data: None,
		init_ref: None,
		render_group: Some(1),
		alt_group: None,
		max_grp_sap_starting_type: None,
		max_obj_sap_starting_type: None,
		jitter: None,
		delay: None,
		max_group_duration: None,
	}
}

fn track_with_sap_and_jitter() -> Track {
	Track {
		name: "video0".to_string(),
		namespace: None,
		packaging: Packaging::Cmaf,
		mpeg2ts_mode: None,
		mpeg2ts_packet_size: None,
		mpeg2ts_program_number: None,
		mpeg2ts_pcr_pid: None,
		mpeg2ts_random_access: None,
		mpeg2ts_mux_rate: None,
		is_live: true,
		role: Some(Role::Video),
		label: None,
		lang: None,
		codec: Some("avc1.640028".to_string()),
		width: Some(1920),
		height: Some(1080),
		framerate: Some(30.0),
		samplerate: None,
		channel_config: None,
		bitrate: Some(5_000_000),
		init_data: None,
		init_ref: None,
		render_group: Some(1),
		alt_group: None,
		max_grp_sap_starting_type: Some(1),
		max_obj_sap_starting_type: Some(2),
		jitter: Some(Duration::from_millis(15)),
		delay: None,
		max_group_duration: None,
	}
}

#[test]
fn serialize_video_track() {
	let catalog = Catalog::new(vec![video_track()]);

	let json = catalog.to_json().unwrap();
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(catalog, parsed);

	// Verify audio fields are not present in JSON.
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	let track = &value["tracks"][0];
	assert!(track.get("samplerate").is_none());
	assert!(track.get("channelConfig").is_none());

	// Verify skip_serializing_none omits the new optional fields when None.
	assert!(track.get("maxGrpSapStartingType").is_none());
	assert!(track.get("maxObjSapStartingType").is_none());
	assert!(track.get("jitter").is_none());
	assert!(track.get("delay").is_none());
}

#[test]
fn serialize_audio_track() {
	let catalog = Catalog::new(vec![audio_track()]);

	let json = catalog.to_json().unwrap();
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(catalog, parsed);

	// Verify video fields are not present in JSON.
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	let track = &value["tracks"][0];
	assert!(track.get("width").is_none());
	assert!(track.get("height").is_none());
	assert!(track.get("framerate").is_none());
}

#[test]
fn packaging_roundtrip() {
	for (s, expected) in [
		("loc", Packaging::Loc),
		("cmaf", Packaging::Cmaf),
		("legacy", Packaging::Legacy),
		("mediatimeline", Packaging::MediaTimeline),
		("eventtimeline", Packaging::EventTimeline),
		("raw", Packaging::Raw),
		("cts", Packaging::Cts),
		("mpeg2ts", Packaging::Mpeg2ts),
		("custom", Packaging::Unknown("custom".to_string())),
	] {
		let packaging: Packaging = s.parse().unwrap();
		assert_eq!(packaging, expected);
		assert_eq!(packaging.to_string(), s);
	}
}

#[test]
fn role_roundtrip() {
	for (s, expected) in [
		("video", Role::Video),
		("audio", Role::Audio),
		("audiodescription", Role::AudioDescription),
		("caption", Role::Caption),
		("subtitle", Role::Subtitle),
		("signlanguage", Role::SignLanguage),
		("custom", Role::Unknown("custom".to_string())),
	] {
		let role: Role = s.parse().unwrap();
		assert_eq!(role, expected);
		assert_eq!(role.to_string(), s);
	}
}

#[test]
fn roundtrip_empty() {
	let catalog = Catalog::new(vec![]);
	let json = catalog.to_json().unwrap();
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(catalog, parsed);
}

#[test]
fn cmaf_packaging() {
	let mut track = track_with_sap_and_jitter();
	track.name = "hd".to_string();
	track.alt_group = Some(1);
	track.max_grp_sap_starting_type = None;
	track.max_obj_sap_starting_type = None;
	track.jitter = None;
	track.init_data = Some("AQID".into());

	let catalog = Catalog::new(vec![track]);

	let json = catalog.to_json().unwrap();
	assert!(json.contains("\"packaging\":\"cmaf\""));
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(catalog, parsed);
	assert_eq!(parsed.tracks[0].init_data.as_deref(), Some("AQID"));
}

#[test]
fn serialize_sap_fields() {
	let catalog = Catalog::new(vec![track_with_sap_and_jitter()]);

	let json = catalog.to_json().unwrap();

	// Verify wire-format field names use the explicit camelCase renames and the
	// auto-renamed jitter field.
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	let track = &value["tracks"][0];
	assert_eq!(track.get("maxGrpSapStartingType"), Some(&serde_json::json!(1)));
	assert_eq!(track.get("maxObjSapStartingType"), Some(&serde_json::json!(2)));
	assert_eq!(track.get("jitter").and_then(serde_json::Value::as_f64), Some(15.0));

	// Snake-case names must NOT appear on the wire.
	assert!(track.get("max_grp_sap_starting_type").is_none());
	assert!(track.get("max_obj_sap_starting_type").is_none());
}

#[test]
fn deserialize_without_sap_fields() {
	// Backward compatibility: catalogs produced before SAP/jitter were added
	// must still deserialize, with the new fields defaulting to None.
	let json = r#"{
		"version": 1,
		"tracks": [{
			"name": "video0",
			"packaging": "cmaf",
			"isLive": true,
			"role": "video",
			"codec": "avc1.640028",
			"width": 1920,
			"height": 1080,
			"framerate": 30.0,
			"bitrate": 5000000,
			"renderGroup": 1
		}]
	}"#;

	let catalog = Catalog::<()>::from_str(json).unwrap();
	let track = &catalog.tracks[0];
	assert_eq!(track.max_grp_sap_starting_type, None);
	assert_eq!(track.max_obj_sap_starting_type, None);
	assert_eq!(track.jitter, None);
	assert_eq!(track.delay, None);
}

#[test]
fn sap_and_jitter_roundtrip() {
	let original = Catalog::new(vec![track_with_sap_and_jitter()]);

	let json = original.to_json().unwrap();
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(original, parsed);
	assert_eq!(parsed.tracks[0].max_grp_sap_starting_type, Some(1));
	assert_eq!(parsed.tracks[0].max_obj_sap_starting_type, Some(2));
	assert_eq!(parsed.tracks[0].jitter, Some(Duration::from_millis(15)));
}

#[test]
fn fractional_jitter_roundtrips() {
	let json = r#"{
		"version": "draft-01",
		"tracks": [{
			"name": "video0",
			"packaging": "cmaf",
			"isLive": true,
			"role": "video",
			"codec": "avc1.640028",
			"jitter": 15.0
		}]
	}"#;

	let catalog = Catalog::<()>::from_str(json).expect("fractional jitter must decode");
	assert_eq!(catalog.tracks[0].jitter, Some(Duration::from_millis(15)));

	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(value["tracks"][0]["jitter"].as_f64(), Some(15.0));
}

#[test]
fn delay_roundtrips() {
	let mut track = track_with_sap_and_jitter();
	track.delay = Some(Duration::from_millis(200));
	let original = Catalog::new(vec![track]);

	let json = original.to_json().unwrap();
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(parsed.tracks[0].delay, Some(Duration::from_millis(200)));

	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	assert_eq!(value["tracks"][0]["delay"].as_f64(), Some(200.0));
}

/// Parse a one-track catalog whose track carries `maxGroupDuration` as `value`.
fn parse_max_group_duration(value: &str) -> Result<Catalog, serde_json::Error> {
	Catalog::from_str(&format!(
		r#"{{"version":"draft-01","tracks":[{{"name":"v","packaging":"loc","codec":"avc1.640028","maxGroupDuration":{value}}}]}}"#
	))
}

#[test]
fn max_group_duration_roundtrips() {
	let mut track = track_with_sap_and_jitter();
	track.max_group_duration = Some(Duration::from_millis(2000));
	let json = Catalog::new(vec![track]).to_json().unwrap();
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2000));
	let parsed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(parsed.tracks[0].max_group_duration, Some(Duration::from_millis(2000)));

	// Absent stays absent.
	let json = Catalog::new(vec![track_with_sap_and_jitter()]).to_json().unwrap();
	assert!(!json.contains("maxGroupDuration"));
}

#[test]
fn max_group_duration_rounds_up() {
	let mut track = track_with_sap_and_jitter();
	track.max_group_duration = Some(Duration::from_micros(2_000_001));
	let value: serde_json::Value = serde_json::to_value(Catalog::new(vec![track])).unwrap();
	assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2001));

	// A fraction reads to the nanosecond above it, and writes back as the millisecond above it.
	let catalog = parse_max_group_duration("2000.0000001").unwrap();
	assert_eq!(
		catalog.tracks[0].max_group_duration,
		Some(Duration::from_millis(2000) + Duration::from_nanos(1))
	);
	let value: serde_json::Value = serde_json::to_value(&catalog).unwrap();
	assert_eq!(value["tracks"][0]["maxGroupDuration"].as_u64(), Some(2001));
}

#[test]
fn max_group_duration_bounds() {
	for (value, expected) in [
		("0", Duration::ZERO),
		("0.0", Duration::ZERO),
		("1500", Duration::from_millis(1500)),
		("9007199254740991", Duration::from_millis(MAX_SAFE_INTEGER)),
	] {
		let catalog = parse_max_group_duration(value).expect(value);
		assert_eq!(catalog.tracks[0].max_group_duration, Some(expected), "{value}");
	}

	for value in ["-1", "-0.5", "9007199254740992", "1e300", r#""2000""#, "[2000]", "null"] {
		parse_max_group_duration(value).expect_err(value);
	}

	// Writing refuses what a reader would refuse.
	let mut track = track_with_sap_and_jitter();
	track.max_group_duration = Some(Duration::from_millis(MAX_SAFE_INTEGER + 1));
	Catalog::new(vec![track]).to_json().expect_err("past 2^53 - 1 ms");
}

/// An optional member MSF defines is absent or holds a value; only an extension's may be `null`.
#[test]
fn a_null_member_is_refused() {
	let parse = |root: &str, track: &str| {
		Catalog::<serde_json::Map<String, serde_json::Value>>::from_str(&format!(
			r#"{{"version":"draft-01"{root},"tracks":[{{"name":"v","packaging":"loc"{track}}}]}}"#
		))
	};
	for name in ["generatedAt", "isComplete", "initDataList"] {
		parse(&format!(r#","{name}":null"#), "").expect_err(name);
	}
	// Every member `Track` writes, so a new one cannot miss the rule.
	let mut full = track_with_sap_and_jitter();
	full.namespace = Some("room".into());
	full.mpeg2ts_mode = Some("unmodified-program".into());
	full.mpeg2ts_packet_size = Some(188);
	full.mpeg2ts_program_number = Some(1);
	full.mpeg2ts_pcr_pid = Some(256);
	full.mpeg2ts_random_access = Some(true);
	full.mpeg2ts_mux_rate = Some(6_000_000);
	full.role = Some(Role::Video);
	full.label = Some("label".into());
	full.lang = Some("en".into());
	full.codec = Some("vp8".into());
	(full.width, full.height, full.framerate) = (Some(1), Some(1), Some(1.0));
	(full.samplerate, full.channel_config, full.bitrate) = (Some(48_000), Some("2".into()), Some(1));
	full.init_data = Some("AQID".into());
	full.init_ref = Some("init0".into());
	(full.render_group, full.alt_group) = (Some(1), Some(1));
	full.delay = Some(Duration::from_millis(1));
	full.max_group_duration = Some(Duration::from_millis(1));
	let serde_json::Value::Object(members) = serde_json::to_value(&full).unwrap() else {
		panic!("a track is an object");
	};
	assert_eq!(members.len(), 29);
	for name in members
		.keys()
		.filter(|name| !["name", "packaging"].contains(&name.as_str()))
	{
		parse("", &format!(r#","{name}":null"#)).expect_err(name);
	}

	let catalog = parse(r#","section":null"#, r#","future":null"#).unwrap();
	assert_eq!(catalog.ext["section"], serde_json::Value::Null);
}

/// Integers wider than 32 bits and durations stop at 2^53 - 1, and a PCR PID at 8190, whichever way
/// the catalog goes.
#[test]
fn wide_numbers_are_bounded() {
	let parse = |member: &str, value: &str| {
		let track = format!(r#"{{"name":"v","packaging":"loc","{member}":{value}}}"#);
		Catalog::<()>::from_str(&match member {
			"generatedAt" => format!(r#"{{"version":"draft-01","generatedAt":{value},"tracks":[]}}"#),
			_ => format!(r#"{{"version":"draft-01","tracks":[{track}]}}"#),
		})
	};
	for member in ["generatedAt", "bitrate", "mpeg2tsMuxRate", "jitter", "delay"] {
		let catalog = parse(member, "9007199254740991").expect(member);
		assert_eq!(
			catalog,
			Catalog::from_str(&catalog.to_json().unwrap()).unwrap(),
			"{member}"
		);
		parse(member, "9007199254740992").expect_err(member);
		parse(member, "-1").expect_err(member);
	}
	for (pid, valid) in [("0", false), ("1", true), ("8190", true), ("8191", false)] {
		assert_eq!(parse("mpeg2tsPcrPid", pid).is_ok(), valid, "{pid}");
	}

	// Writing refuses what a reader would refuse.
	let catalog = Catalog::<()> {
		generated_at: Some(MAX_SAFE_INTEGER + 1),
		..Default::default()
	};
	catalog.to_json().expect_err("generatedAt");
	let edits: [fn(&mut Track); 5] = [
		|track| track.bitrate = Some(MAX_SAFE_INTEGER + 1),
		|track| track.mpeg2ts_mux_rate = Some(u64::MAX),
		|track| track.mpeg2ts_pcr_pid = Some(0x1fff),
		|track| track.jitter = Some(Duration::from_millis(MAX_SAFE_INTEGER + 1)),
		|track| track.delay = Some(Duration::MAX),
	];
	for (index, edit) in edits.into_iter().enumerate() {
		let mut track = Track::new("v", Packaging::Loc);
		edit(&mut track);
		Catalog::new(vec![track]).to_json().expect_err(&index.to_string());
	}
}

/// A fractional duration keeps its value and its text across a rewrite.
#[test]
fn fractional_durations_are_stable() {
	for value in ["33.333333", "0.000001", "15.5", "20.999999", "1099511627776.25"] {
		let json = format!(r#"{{"version":"draft-01","tracks":[{{"name":"v","packaging":"loc","jitter":{value}}}]}}"#);
		let written = Catalog::<()>::from_str(&json).unwrap().to_json().unwrap();
		assert!(
			written.contains(&format!(r#""jitter":{value}"#)) || value == "0.000001",
			"{written}"
		);
		assert_eq!(Catalog::<()>::from_str(&written).unwrap().to_json().unwrap(), written);
	}
}

#[test]
fn serialize_emits_draft01_version() {
	// Callers never set a version; we always emit the newest draft string.
	let json = Catalog::<()>::default().to_json().unwrap();
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	assert_eq!(value["version"], serde_json::json!("draft-01"));
}

#[test]
fn draft00_numeric_version_decodes_and_normalizes() {
	// draft-00 put the JSON number 1 in `version`. It must decode, and on
	// re-serialize we normalize to the current draft string.
	let catalog = Catalog::<()>::from_str(r#"{"version":1,"tracks":[]}"#).unwrap();
	assert!(catalog.tracks.is_empty());

	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(value["version"], serde_json::json!("draft-01"));
}

#[test]
fn unknown_version_string_is_accepted() {
	// A future draft we don't specifically recognize still decodes; we don't
	// expose the version, so callers are unaffected.
	assert!(Catalog::<()>::from_str(r#"{"version":"draft-99","tracks":[]}"#).is_ok());
}

#[test]
fn unsupported_numeric_version_errors() {
	// Numbers other than 1 never had a defined meaning, so reject them.
	assert!(Catalog::<()>::from_str(r#"{"version":2,"tracks":[]}"#).is_err());
}

#[test]
fn float_numeric_version_is_accepted() {
	// `1.0` is a valid JSON spelling of the draft-00 version; accept it so we
	// don't reject a catalog the JS decoder would happily parse.
	assert!(Catalog::<()>::from_str(r#"{"version":1.0,"tracks":[]}"#).is_ok());
	assert!(Catalog::<()>::from_str(r#"{"version":2.0,"tracks":[]}"#).is_err());
}

#[test]
fn dangling_init_ref_errors() {
	// A dangling initRef would otherwise look like a track with no init_data.
	// Reject it so publishers do not silently lose decoder setup bytes.
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v0", "type": "inline", "data": "AQID" }
		],
		"tracks": [
			{ "name": "a", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initRef": "missing" }
		]
	}"#;

	let err = Catalog::<()>::from_str(json).expect_err("dangling initRef must fail");
	assert!(err.to_string().contains("missing initData"), "unexpected error: {err}");
}

#[test]
fn unsupported_init_ref_type_errors() {
	// Only inline init data can be resolved into Track::init_data. Other
	// reference types must not become indistinguishable from absent init data.
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v0", "type": "url", "data": "https://example.com/init" }
		],
		"tracks": [
			{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initRef": "v0" }
		]
	}"#;

	let err = Catalog::<()>::from_str(json).expect_err("unsupported initRef type must fail");
	assert!(err.to_string().contains("unsupported type"), "unexpected error: {err}");
}

#[test]
fn duplicate_init_data_id_errors() {
	// Keeping either entry would let two readers hand different init bytes to
	// different parties for the same broadcast.
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v", "type": "inline", "data": "AQID" },
			{ "id": "v", "type": "inline", "data": "BAUG" }
		],
		"tracks": [
			{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initRef": "v" }
		]
	}"#;

	let err = Catalog::<()>::from_str(json).expect_err("duplicate initData id must fail");
	assert!(
		err.to_string().contains("duplicate initData"),
		"unexpected error: {err}"
	);
}

#[test]
fn inline_init_data_and_init_ref_must_agree() {
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v0", "type": "inline", "data": "AQID" }
		],
		"tracks": [
			{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initData": "BAUG", "initRef": "v0" }
		]
	}"#;

	let err = Catalog::<()>::from_str(json).expect_err("conflicting initData/initRef must fail");
	assert!(err.to_string().contains("conflicting"), "unexpected error: {err}");
}

#[test]
fn matching_inline_init_data_and_init_ref_decodes() {
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v0", "type": "inline", "data": "AQID" }
		],
		"tracks": [
			{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initData": "AQID", "initRef": "v0" },
			{ "name": "video1", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initData": "AQID", "initRef": "v0" }
		]
	}"#;

	let catalog = Catalog::<()>::from_str(json).unwrap();
	let first = catalog.tracks[0].init_data.as_ref().unwrap();
	let second = catalog.tracks[1].init_data.as_ref().unwrap();
	assert_eq!(first.as_ref(), "AQID");
	// The matching inline copies are dropped in favor of the shared initRef payload.
	assert!(Arc::ptr_eq(first, second));
}

#[test]
fn draft01_init_ref_resolves_to_inline() {
	// draft-01 carries init data in a root initDataList; tracks reference it by
	// id via initRef. Parsing must resolve that into inline init_data.
	let json = r#"{
		"version": "draft-01",
		"initDataList": [
			{ "id": "v0", "type": "inline", "data": "AQID" }
		],
		"tracks": [
			{ "name": "video0", "packaging": "cmaf", "isLive": true, "role": "video",
			  "codec": "avc1.640028", "initRef": "v0" }
		]
	}"#;

	let catalog = Catalog::<()>::from_str(json).unwrap();
	assert_eq!(catalog.tracks[0].init_data.as_deref(), Some("AQID"));
}

#[test]
fn draft01_shared_init_ref_keeps_one_payload() {
	let data = "A".repeat(64 * 1024);
	let tracks = (0..32)
		.map(|n| {
			serde_json::json!({
				"name": format!("video{n}"), "packaging": "cmaf",
				"isLive": true, "role": "video", "initRef": "shared"
			})
		})
		.collect::<Vec<_>>();
	let json = serde_json::json!({
		"version": "draft-01",
		"initDataList": [{ "id": "shared", "type": "inline", "data": data }],
		"tracks": tracks
	})
	.to_string();

	let catalog = Catalog::<()>::from_str(&json).unwrap();
	let first = catalog.tracks[0].init_data.as_ref().unwrap();
	assert!(
		catalog
			.tracks
			.iter()
			.all(|track| Arc::ptr_eq(first, track.init_data.as_ref().unwrap()))
	);
	let encoded: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(encoded["initDataList"].as_array().unwrap().len(), 1);
}

#[test]
fn serialize_hoists_and_dedups_init_data() {
	// Two tracks sharing the same init payload must collapse to a single
	// initDataList entry, with both tracks referencing it via initRef and no
	// inline initData left on the tracks.
	let mut a = video_track();
	a.name = "a".to_string();
	a.init_data = Some("AQID".into());
	let mut b = video_track();
	b.name = "b".to_string();
	b.init_data = Some("AQID".into());

	let catalog = Catalog::new(vec![a, b]);
	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();

	let list = value["initDataList"].as_array().expect("initDataList present");
	assert_eq!(list.len(), 1, "identical payloads should dedup to one entry");
	assert_eq!(list[0]["data"], serde_json::json!("AQID"));
	assert_eq!(list[0]["type"], serde_json::json!("inline"));

	let id = list[0]["id"].as_str().unwrap();
	for t in value["tracks"].as_array().unwrap() {
		assert_eq!(t["initRef"], serde_json::json!(id));
		assert!(t.get("initData").is_none(), "no inline initData on the wire");
	}

	// And it round-trips back to inline init_data for both tracks.
	let parsed = Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(parsed.tracks[0].init_data.as_deref(), Some("AQID"));
	assert_eq!(parsed.tracks[1].init_data.as_deref(), Some("AQID"));
}

#[test]
fn draft00_example_av_decodes() {
	// Example 1 from draft-ietf-moq-msf-00: time-aligned audio/video. Exercises the
	// numeric version, integer framerate into an f64 field, preserved generatedAt,
	// and unmodeled fields (targetLatency) which must be ignored.
	let json = r#"{
		"version": 1,
		"generatedAt": 1746104606044,
		"tracks": [
			{
				"name": "1080p-video",
				"namespace": "conference.example.com/conference123/alice",
				"packaging": "loc",
				"isLive": true,
				"targetLatency": 2000,
				"role": "video",
				"renderGroup": 1,
				"codec": "av01.0.08M.10.0.110.09",
				"width": 1920,
				"height": 1080,
				"framerate": 30,
				"bitrate": 1500000
			},
			{
				"name": "audio",
				"namespace": "conference.example.com/conference123/alice",
				"packaging": "loc",
				"isLive": true,
				"targetLatency": 2000,
				"role": "audio",
				"codec": "opus",
				"samplerate": 48000,
				"channelConfig": "2",
				"bitrate": 32000
			}
		]
	}"#;

	let catalog = Catalog::<()>::from_str(json).expect("draft-00 AV catalog must decode");
	assert_eq!(catalog.generated_at, Some(1746104606044));
	assert_eq!(catalog.tracks.len(), 2);
	assert_eq!(catalog.tracks[0].framerate, Some(30.0));
	assert_eq!(catalog.tracks[1].channel_config.as_deref(), Some("2"));
}

#[test]
fn draft00_example_timeline_tracks_decode() {
	// Example 8 from draft-ietf-moq-msf-00: mediatimeline/eventtimeline tracks omit
	// isLive/role/codec entirely. The whole catalog must still decode.
	let json = r#"{
		"version": 1,
		"generatedAt": 1746104606044,
		"tracks": [
			{
				"name": "history",
				"namespace": "conference.example.com/conference123/alice",
				"packaging": "mediatimeline",
				"mimetype": "application/json",
				"depends": ["1080p-video", "audio"]
			},
			{
				"name": "1080p-video",
				"namespace": "conference.example.com/conference123/alice",
				"packaging": "loc",
				"isLive": true,
				"role": "video",
				"codec": "av01.0.08M.10.0.110.09",
				"width": 1920,
				"height": 1080,
				"framerate": 30,
				"bitrate": 1500000
			}
		]
	}"#;

	let catalog = Catalog::<()>::from_str(json).expect("draft-00 timeline catalog must decode");
	assert_eq!(catalog.tracks.len(), 2);
	// The timeline track had no isLive; it must default rather than fail the parse.
	assert!(!catalog.tracks[0].is_live);
	assert_eq!(catalog.tracks[0].packaging, Packaging::MediaTimeline);
}

#[test]
fn draft00_example_complete_decodes() {
	// Example 9: terminating a live broadcast (isComplete, empty tracks).
	let json = r#"{
		"version": 1,
		"generatedAt": 1746104606044,
		"isComplete": true,
		"tracks": []
	}"#;
	let catalog = Catalog::<()>::from_str(json).expect("draft-00 completion catalog must decode");
	assert_eq!(catalog.generated_at, Some(1746104606044));
	assert!(catalog.is_complete);
	assert!(catalog.tracks.is_empty());

	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(value["generatedAt"], serde_json::json!(1746104606044u64));
	assert_eq!(value["isComplete"], serde_json::json!(true));
}

#[test]
fn default_catalog_omits_completion_fields() {
	let value: serde_json::Value = serde_json::from_str(&Catalog::<()>::default().to_json().unwrap()).unwrap();
	assert!(value.get("generatedAt").is_none());
	assert!(value.get("isComplete").is_none());
}

/// A typed extension rides the catalog root without the caller touching serde_json.
#[test]
fn typed_extension_roundtrip() {
	#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
	#[serde(rename_all = "camelCase")]
	struct Program {
		program_number: u16,
		pmt_pid: u16,
	}

	#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
	struct MpegtsExt {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		mpegts: Option<Program>,
	}

	let ext = MpegtsExt {
		mpegts: Some(Program {
			program_number: 1,
			pmt_pid: 100,
		}),
	};
	let catalog = Catalog::with_ext(vec![video_track()], ext.clone());

	let json = catalog.to_json().unwrap();
	let value: serde_json::Value = serde_json::from_str(&json).unwrap();
	assert_eq!(
		value["mpegts"]["pmtPid"],
		serde_json::json!(100),
		"written flat: {json}"
	);

	let parsed = Catalog::<MpegtsExt>::from_str(&json).expect("typed extension must decode");
	assert_eq!(parsed.ext, ext);
	assert_eq!(parsed.tracks.len(), 1);
}

/// A typed or runtime extension whose member name collides with one MSF defines fails to
/// serialize in every build: serde would otherwise write the duplicate key happily.
#[test]
fn colliding_extension_fails_to_serialize() {
	#[derive(Serialize, Deserialize, Clone, Default)]
	struct BadExt {
		tracks: Vec<String>,
	}

	let err = Catalog::with_ext(Vec::new(), BadExt::default()).to_json().unwrap_err();
	assert!(
		err.to_string().contains("collides with a reserved root member"),
		"{err}"
	);

	let mut map = serde_json::Map::new();
	map.insert("generatedAt".into(), serde_json::json!(1));
	let err = Catalog::with_ext(Vec::new(), map).to_json().unwrap_err();
	assert!(err.to_string().contains("\"generatedAt\""), "{err}");
}

/// Root members the extension does not model are dropped, exactly as the hang catalog
/// drops sections its extension does not declare.
#[test]
fn unmodeled_root_members_are_dropped() {
	let json = r#"{ "version": "draft-01", "tracks": [], "somethingElse": [1, 2, 3] }"#;
	let catalog = Catalog::<()>::from_str(json).expect("an unknown member must not fail the parse");
	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert!(value.get("somethingElse").is_none());
}

/// The untyped extension: a serde_json map keeps every unmodeled member verbatim, for a
/// caller that does not know the sections at compile time.
#[test]
fn untyped_extension_is_passthrough() {
	type Extra = serde_json::Map<String, serde_json::Value>;

	let json = r#"{
		"version": "draft-01",
		"tracks": [],
		"mpegts": { "program": { "pmtPid": 100 } },
		"somethingElse": [1, 2, 3]
	}"#;
	let catalog = Catalog::<Extra>::from_str(json).expect("passthrough must decode");
	assert_eq!(catalog.ext.len(), 2);

	let value: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(value["mpegts"]["program"]["pmtPid"], serde_json::json!(100));
	assert_eq!(value["somethingElse"], serde_json::json!([1, 2, 3]));
}

#[test]
fn shared_extension_names_roundtrip() {
	type Extra = serde_json::Map<String, serde_json::Value>;
	let raw = include_str!("../fixtures/catalog-names.json");
	let mut expected: Extra = serde_json::from_str(raw).unwrap();
	expected.retain(|k, _| k != "version" && k != "tracks");
	let catalog = Catalog::<Extra>::from_str(raw).unwrap();
	assert_eq!(catalog.ext, expected);
	let wire: serde_json::Value = serde_json::from_str(&catalog.to_json().unwrap()).unwrap();
	assert_eq!(wire, serde_json::from_str::<serde_json::Value>(raw).unwrap());
}
