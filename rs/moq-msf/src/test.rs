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

use super::*;

fn video_track() -> Track {
	let mut track = Track::new("video0", Packaging::Legacy);
	track.is_live = true;
	track.role = Some(Role::Video);
	track.codec = Some("avc3.64001f".to_string());
	track.width = Some(1280);
	track.height = Some(720);
	track.framerate = Some(30.0);
	track.bitrate = Some(6_000_000);
	track.render_group = Some(1);
	track
}

fn wire(catalog: &Catalog) -> serde_json::Value {
	serde_json::from_str(&catalog.to_json().unwrap()).unwrap()
}

/// Each track and exactly the members it writes: unset fields are absent, names are camelCase,
/// and durations are milliseconds.
#[test]
fn every_track_has_an_exact_wire_form() {
	let video = serde_json::json!({
		"name": "video0", "packaging": "legacy", "isLive": true, "role": "video",
		"codec": "avc3.64001f", "width": 1280, "height": 720, "framerate": 30.0,
		"bitrate": 6_000_000, "renderGroup": 1,
	});
	let mut audio = Track::new("audio0", Packaging::Loc);
	audio.is_live = true;
	audio.role = Some(Role::Audio);
	audio.codec = Some("opus".to_string());
	audio.samplerate = Some(48_000);
	audio.channel_config = Some("2".to_string());
	let mut full = video_track();
	full.packaging = Packaging::Cmaf;
	full.namespace = Some("room/left".into());
	full.alt_group = Some(1);
	full.max_grp_sap_starting_type = Some(1);
	full.max_obj_sap_starting_type = Some(2);
	full.jitter = Some(Duration::from_millis(15));
	full.delay = Some(Duration::from_millis(200));
	full.max_group_duration = Some(Duration::from_millis(2000));
	let mut full_wire = video.clone();
	for (key, value) in [
		("packaging", serde_json::json!("cmaf")),
		("namespace", "room/left".into()),
		("altGroup", 1.into()),
		("maxGrpSapStartingType", 1.into()),
		("maxObjSapStartingType", 2.into()),
		("jitter", 15.0.into()),
		("delay", 200.0.into()),
		("maxGroupDuration", 2000.into()),
	] {
		full_wire[key] = value;
	}

	for (track, expected) in [
		(video_track(), video),
		(
			audio,
			serde_json::json!({
				"name": "audio0", "packaging": "loc", "isLive": true, "role": "audio",
				"codec": "opus", "samplerate": 48_000, "channelConfig": "2",
			}),
		),
		(full, full_wire),
	] {
		let catalog = Catalog::new(vec![track]);
		assert_eq!(
			wire(&catalog),
			serde_json::json!({"version": "draft-01", "tracks": [expected]})
		);
		assert_eq!(Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap(), catalog);
	}
}

#[test]
fn packagings_and_roles_keep_their_names() {
	for (name, expected) in [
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
		let packaging: Packaging = name.parse().unwrap();
		assert_eq!((packaging.to_string().as_str(), packaging), (name, expected));
	}
	for (name, expected) in [
		("video", Role::Video),
		("audio", Role::Audio),
		("audiodescription", Role::AudioDescription),
		("caption", Role::Caption),
		("subtitle", Role::Subtitle),
		("signlanguage", Role::SignLanguage),
		("custom", Role::Unknown("custom".to_string())),
	] {
		let role: Role = name.parse().unwrap();
		assert_eq!((role.to_string().as_str(), role), (name, expected));
	}
}

/// Any draft's version string decodes, as does draft-00's number 1, however JSON spells it. No
/// other number ever had a meaning. The newest draft is always what is written.
#[test]
fn versions_decode_to_the_newest_draft() {
	for version in ["1", "1.0", r#""draft-01""#, r#""draft-99""#] {
		let json = format!(r#"{{"version":{version},"tracks":[]}}"#);
		let catalog = Catalog::<()>::from_str(&json).expect(version);
		assert_eq!(catalog, Catalog::default());
		assert_eq!(catalog.to_json().unwrap(), r#"{"version":"draft-01","tracks":[]}"#);
	}
	for version in ["2", "2.0"] {
		let json = format!(r#"{{"version":{version},"tracks":[]}}"#);
		Catalog::<()>::from_str(&json).expect_err(version);
	}
}

/// A reference that cannot be resolved to one payload fails the catalog, rather than looking
/// like a track with no decoder setup or handing two readers different bytes.
#[test]
fn unresolvable_init_refs_are_refused() {
	let inline = |id: &str, data: &str| serde_json::json!({"id": id, "type": "inline", "data": data});
	for (list, track, expected) in [
		(vec![inline("v1", "AQID")], serde_json::json!({}), "missing initData"),
		(
			vec![serde_json::json!({"id": "v0", "type": "url", "data": "https://example.com/init"})],
			serde_json::json!({}),
			"unsupported type",
		),
		(
			vec![inline("v0", "AQID"), inline("v0", "BAUG")],
			serde_json::json!({}),
			"duplicate initData",
		),
		(
			vec![inline("v0", "AQID")],
			serde_json::json!({"initData": "BAUG"}),
			"conflicting",
		),
	] {
		let mut track = track;
		track["name"] = "video0".into();
		track["packaging"] = "cmaf".into();
		track["initRef"] = "v0".into();
		let json = serde_json::json!({"version": "draft-01", "initDataList": list, "tracks": [track]});
		let err = Catalog::<()>::from_str(&json.to_string()).expect_err(expected);
		assert!(err.to_string().contains(expected), "unexpected error: {err}");
	}
}

/// Tracks sharing a payload hold one copy of it, read or written, even when one also repeats it
/// inline.
#[test]
fn shared_init_data_is_one_payload() {
	let track = |name: &str, inline: bool| {
		let mut track = serde_json::json!({"name": name, "packaging": "cmaf", "isLive": true, "initRef": "shared"});
		if inline {
			track["initData"] = "AQID".into();
		}
		track
	};
	let json = serde_json::json!({
		"version": "draft-01",
		"tracks": [track("a", false), track("b", true), track("c", false)],
		"initDataList": [{"id": "shared", "type": "inline", "data": "AQID"}],
	});
	let catalog = Catalog::<()>::from_str(&json.to_string()).unwrap();
	let first = catalog.tracks[0].init_data.as_ref().unwrap();
	assert_eq!(first.as_ref(), "AQID");
	for track in &catalog.tracks {
		assert!(Arc::ptr_eq(first, track.init_data.as_ref().unwrap()));
	}

	// Separate copies of the same bytes are written once too, with nothing left inline.
	let mut copies = catalog.clone();
	for track in &mut copies.tracks {
		track.init_data = Some("AQID".into());
	}
	for catalog in [&catalog, &copies] {
		let wire = wire(catalog);
		let [entry] = &wire["initDataList"].as_array().unwrap()[..] else {
			panic!("one payload is one entry: {wire}");
		};
		assert_eq!((&entry["type"], &entry["data"]), (&"inline".into(), &"AQID".into()));
		for track in wire["tracks"].as_array().unwrap() {
			assert_eq!(track["initRef"], entry["id"]);
			assert!(track.get("initData").is_none());
		}
		assert_eq!(Catalog::<()>::from_str(&wire.to_string()).unwrap(), copies);
	}
}

/// Parse a one-track catalog whose track carries `maxGroupDuration` as `value`.
fn parse_max_group_duration(value: &str) -> Result<Catalog, serde_json::Error> {
	Catalog::from_str(&format!(
		r#"{{"version":"draft-01","tracks":[{{"name":"v","packaging":"loc","codec":"avc1.640028","maxGroupDuration":{value}}}]}}"#
	))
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

	// A fraction reads to the nanosecond above it, and writes back as the millisecond above it.
	let catalog = parse_max_group_duration("2000.0000001").unwrap();
	assert_eq!(
		catalog.tracks[0].max_group_duration,
		Some(Duration::from_millis(2000) + Duration::from_nanos(1))
	);
	assert_eq!(wire(&catalog)["tracks"][0]["maxGroupDuration"], 2001);

	// Writing refuses what a reader would refuse.
	let mut track = video_track();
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
	let mut full = video_track();
	full.max_grp_sap_starting_type = Some(1);
	full.max_obj_sap_starting_type = Some(2);
	full.jitter = Some(Duration::from_millis(15));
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

#[test]
fn framerates_are_positive_and_finite() {
	for value in ["0", "-1", "null", "1e400"] {
		let json =
			format!(r#"{{"version":"draft-01","tracks":[{{"name":"v","packaging":"loc","framerate":{value}}}]}}"#);
		Catalog::<()>::from_str(&json).expect_err(value);
	}
	let json = r#"{"version":"draft-01","tracks":[{"name":"v","packaging":"loc","framerate":30}]}"#;
	assert_eq!(Catalog::<()>::from_str(json).unwrap().tracks[0].framerate, Some(30.0));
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

/// Root members the extension does not model are dropped, exactly as the hang catalog drops
/// sections its extension does not declare, while a map keeps every one verbatim. A finished
/// broadcast (draft-00's example 9) keeps when it was generated and that it is complete.
#[test]
fn root_members_survive_only_where_modeled() {
	type Extra = serde_json::Map<String, serde_json::Value>;
	let members = |ext: &str| {
		format!(r#"{{"version":"draft-01","generatedAt":1746104606044,"isComplete":true,"tracks":[]{ext}}}"#)
	};
	let json = members(r#","mpegts":{"program":{"pmtPid":100}},"somethingElse":[1,2,3]"#);
	let typed = Catalog::<()>::from_str(&json).unwrap();
	assert_eq!(typed.generated_at, Some(1746104606044));
	assert!(typed.is_complete);
	assert_eq!(
		wire(&typed),
		serde_json::from_str::<serde_json::Value>(&members("")).unwrap()
	);
	let untyped = Catalog::<Extra>::from_str(&json).unwrap();
	assert_eq!(untyped.ext.len(), 2);
	assert_eq!(
		serde_json::to_value(&untyped).unwrap(),
		serde_json::from_str::<serde_json::Value>(&json).unwrap()
	);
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
