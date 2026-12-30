use std::collections::BTreeMap;

use crate::catalog::{
	AudioCodec::Opus, AudioConfig, BinaryConfig, Container, H264, JsonConfig, Mode, ThumbnailConfig, VideoConfig,
};

use super::*;

#[derive(Deserialize)]
struct ParityCase {
	name: String,
	catalog: serde_json::Value,
	#[serde(default)]
	refused: bool,
	#[serde(default)]
	video: Vec<String>,
	#[serde(default)]
	audio: Vec<String>,
	#[serde(default)]
	text: Vec<String>,
	#[serde(default)]
	thumbnail: Vec<String>,
	#[serde(default)]
	json: Vec<String>,
	#[serde(default)]
	binary: Vec<String>,
	#[serde(default)]
	include: Vec<String>,
	#[serde(default)]
	skipped: BTreeMap<String, BTreeMap<String, u64>>,
}

/// The corpus `js/hang` also loads: both languages accept the same catalogs and keep the same
/// rendition, data track, and include IDs, and skip the same newer entries, so a divergence
/// fails CI on whichever side drifts.
#[test]
fn shared_parity_fixtures() {
	let cases: Vec<ParityCase> = serde_json::from_str(include_str!("../../../fixtures/catalog-parity.json")).unwrap();
	let mut failures = Vec::new();
	for case in cases {
		let parsed = Catalog::<()>::from_str(&case.catalog.to_string());
		match (parsed, case.refused) {
			(Err(_), true) => {}
			(Ok(catalog), true) => failures.push(format!("{}: accepted {catalog:?}", case.name)),
			(Err(err), false) => failures.push(format!("{}: refused: {err}", case.name)),
			(Ok(catalog), false) => {
				let video: Vec<_> = catalog.video.renditions.keys().cloned().collect();
				let audio: Vec<_> = catalog.audio.renditions.keys().cloned().collect();
				let text: Vec<_> = catalog.text.renditions.keys().cloned().collect();
				let thumbnail: Vec<_> = catalog.thumbnail.renditions.keys().cloned().collect();
				let json: Vec<_> = catalog.json.tracks.keys().cloned().collect();
				let binary: Vec<_> = catalog.binary.tracks.keys().cloned().collect();
				let include: Vec<_> = catalog.include.keys().cloned().collect();
				if (&video, &audio, &text, &thumbnail, &json, &binary, &include)
					!= (
						&case.video,
						&case.audio,
						&case.text,
						&case.thumbnail,
						&case.json,
						&case.binary,
						&case.include,
					) {
					failures.push(format!(
						"{}: kept video {video:?} audio {audio:?} text {text:?} thumbnail {thumbnail:?} json {json:?} binary {binary:?} include {include:?}",
						case.name
					));
				}
				let skipped = &catalog.skipped;
				let skipped: BTreeMap<String, BTreeMap<String, u64>> = [
					("video", &skipped.video),
					("audio", &skipped.audio),
					("text", &skipped.text),
					("thumbnail", &skipped.thumbnail),
					("json", &skipped.json),
					("binary", &skipped.binary),
					("include", &skipped.include),
				]
				.into_iter()
				.filter(|(_, ids)| !ids.is_empty())
				.map(|(section, ids)| (section.to_string(), ids.clone()))
				.collect();
				if skipped != case.skipped {
					failures.push(format!("{}: skipped {skipped:?}", case.name));
				}
			}
		}
	}
	assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn h264() -> VideoConfig {
	let mut config = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0x00,
		level: 0x1f,
		in_band: false,
	});
	config.container = Container::Legacy;
	config
}

/// A catalog of one video rendition, `video`.
fn video(config: VideoConfig) -> Catalog {
	let mut catalog = Catalog::default();
	catalog.video.insert("video", config).unwrap();
	catalog
}

/// Each catalog and exactly the JSON it reads and writes. Durations are whole milliseconds,
/// not serde's `{secs, nanos}`, a field left unset stays off the wire, and so does a section
/// with nothing to list.
#[test]
fn every_section_has_an_exact_wire_form() {
	use crate::catalog::{Clock, Display, TextConfig, TextFormat, TextRole};
	use std::time::Duration;

	let mut media = h264();
	media.coded_width = Some(1280);
	media.coded_height = Some(720);
	media.bitrate = Some(6_000_000);
	media.framerate = Some(30.0);
	let mut media = video(media);
	let mut audio = AudioConfig::new(Opus, 48_000, 2);
	audio.bitrate = Some(128_000);
	audio.container = Container::Legacy;
	media.audio.insert("audio", audio.clone()).unwrap();

	let mut timed = h264();
	timed.jitter = Some(Duration::from_millis(100));
	timed.delay = Some(Duration::from_millis(200));
	let mut timed = video(timed);
	audio.bitrate = None;
	audio.lang = Some("es-419".into());
	audio.jitter = Some(Duration::from_millis(40));
	timed.audio.insert("audio", audio).unwrap();

	let mut text = Catalog::default();
	let mut captions = TextConfig::new(TextFormat::Vtt);
	captions.role = TextRole::Caption;
	captions.lang = Some("en".to_string());
	text.text.insert("captions.en", captions).unwrap();

	let mut sync = Catalog::default();
	let wall = moq_net::Timestamp::from_micros(1_751_846_400_000_000).unwrap();
	sync.sync.clock = Some(Clock::new(wall).unwrap());
	sync.sync.interval = Some(Duration::from_secs(2));

	let mut data = Catalog::default();
	let mut thumbnail = ThumbnailConfig::new("image/jpeg", 320, 180);
	thumbnail.track = Some("preview.jpg".into());
	data.thumbnail.insert("small", thumbnail).unwrap();
	let mut chat = JsonConfig::new(Mode::Stream);
	chat.schema = Some("https://example.com/chat.schema.json".to_string());
	chat.bitrate = Some(8_000);
	chat.jitter = Some(Duration::from_millis(100));
	chat.delay = Some(Duration::from_millis(250));
	data.json.insert("chat", chat).unwrap();
	let mut status = JsonConfig::new(Mode::Snapshot);
	status.broadcast = Some(moq_net::path::Relative::new("source").unwrap());
	data.json.insert("status", status).unwrap();
	let mut frames = BinaryConfig::new(Mode::Snapshot);
	frames.bitrate = Some(64_000);
	frames.jitter = Some(Duration::from_millis(34));
	data.binary.insert("frames", frames).unwrap();

	for (catalog, json) in [
		(Catalog::default(), "{}"),
		(
			media,
			r#"{"video":{"renditions":{"video":{"codec":"avc1.64001f","codedWidth":1280,"codedHeight":720,"bitrate":6000000,"framerate":30.0,"container":{"kind":"legacy"}}}},"audio":{"renditions":{"audio":{"codec":"opus","sampleRate":48000,"numberOfChannels":2,"bitrate":128000,"container":{"kind":"legacy"}}}}}"#,
		),
		(
			timed,
			r#"{"video":{"renditions":{"video":{"codec":"avc1.64001f","container":{"kind":"legacy"},"jitter":100,"delay":200}}},"audio":{"renditions":{"audio":{"lang":"es-419","codec":"opus","sampleRate":48000,"numberOfChannels":2,"container":{"kind":"legacy"},"jitter":40}}}}"#,
		),
		(
			text,
			r#"{"text":{"renditions":{"captions.en":{"format":"vtt","role":"caption","lang":"en","container":{"kind":"legacy"}}}}}"#,
		),
		(
			sync,
			r#"{"sync":{"clock":{"wall":1751846400000000,"timescale":1000000},"interval":2000}}"#,
		),
		(
			data,
			r#"{"thumbnail":{"renditions":{"small":{"version":4,"track":"preview.jpg","mime":"image/jpeg","width":320,"height":180}}},"json":{"tracks":{"chat":{"mode":"stream","schema":"https://example.com/chat.schema.json","bitrate":8000,"jitter":100,"delay":250},"status":{"broadcast":"source","mode":"snapshot"}}},"binary":{"tracks":{"frames":{"mode":"snapshot","bitrate":64000,"jitter":34}}}}"#,
		),
	] {
		assert_eq!(catalog.to_json().unwrap(), json);
		assert_eq!(Catalog::<()>::from_str(json).unwrap(), catalog, "{json}");
	}

	// A partial millisecond rounds up, and a display with no rendition is no video section.
	let mut lossy = Catalog::<()>::default();
	lossy.video.display = Some(Display { width: 16, height: 9 });
	let mut gps = JsonConfig::new(Mode::Stream);
	gps.jitter = Some(Duration::from_micros(33_334));
	gps.delay = Some(Duration::from_micros(249_001));
	lossy.json.insert("gps", gps).unwrap();
	assert_eq!(
		lossy.to_json().unwrap(),
		r#"{"json":{"tracks":{"gps":{"mode":"stream","jitter":34,"delay":250}}}}"#
	);
}

/// A republish keeps what this reader cannot interpret, so a relay does not corrupt it for one
/// that can, and drops what this draft does not define.
#[test]
fn a_republish_keeps_the_unknown_and_drops_the_undefined() {
	const HD: &str = r#"{"video":{"renditions":{"hd":{"codec":"avc1.64001f","container":{"kind":"legacy"}}}}}"#;
	for (json, republished) in [
		// A future container, caption role, or data mode with the fields describing it.
		(
			r#"{"video":{"renditions":{"future":{"codec":"avc1.64001f","container":{"kind":"future","magic":7}},"hd":{"codec":"avc1.64001f","container":{"kind":"legacy"}}}}}"#,
			None,
		),
		(
			r#"{"text":{"renditions":{"subs":{"format":"vtt","role":"commentary","container":{"kind":"legacy"}}}}}"#,
			None,
		),
		(
			r#"{"json":{"tracks":{"future":{"mode":"windowed","window":10},"known":{"mode":"stream"}}}}"#,
			None,
		),
		// An old publisher's empty sections.
		(r#"{"video":{"renditions":{}},"audio":{"renditions":{}}}"#, Some("{}")),
		// The root `clock` and `media` that held the clock before `sync`, and a rendition's `hls`.
		(
			r#"{"video":{"renditions":{"hd":{"codec":"avc1.64001f","container":{"kind":"legacy"},"hls":{"track":"video.hls","duration":2000}}}},"clock":{"wall":1000,"timescale":1000000},"media":{"clock":{"wall":1000},"join":{"interval":2000}}}"#,
			Some(HD),
		),
		(
			r#"{"video":{"renditions":{"hd":{"codec":"avc1.64001f","container":{"kind":"legacy"}}}},"archive":{"timelines":{"video":{"track":"video.timeline.z","duration":2000}},"replay":"./recordings/clip","store":"https://objects.example/rec/","version":3}}"#,
			Some(HD),
		),
		// moq-hang-04 defines `warmup` for audio only.
		(
			r#"{"video":{"renditions":{"hd":{"codec":"avc1.64001f","container":{"kind":"legacy"},"warmup":500}}}}"#,
			Some(HD),
		),
		// Versions are computed, never carried.
		(
			r#"{"version":4,"json":{"tracks":{"chat":{"version":4,"mode":"stream"}}}}"#,
			Some(r#"{"json":{"tracks":{"chat":{"mode":"stream"}}}}"#),
		),
	] {
		let catalog = Catalog::<()>::from_str(json).unwrap_or_else(|err| panic!("{json}: {err}"));
		let output = catalog.to_json().unwrap();
		assert_eq!(output, republished.unwrap_or(json));
		assert_eq!(Catalog::<()>::from_str(&output).unwrap(), catalog, "{json}");
	}
}

/// A `broadcast` reference normalizes, keeping the parent `.` distinct from empty, and stays off
/// the wire when unset. One spelled like a path, with an empty segment or a lone backslash, makes
/// the rendition malformed, which refuses the catalog. Mirrors the JS
/// `rendition broadcast reference is parsed and normalized`.
#[test]
fn broadcast_references_are_parsed_and_normalized() {
	use crate::catalog::Reference;

	let parse = |broadcast: Option<&str>| {
		let mut rendition = serde_json::json!({"codec": "avc1.64001f", "container": {"kind": "legacy"}});
		if let Some(broadcast) = broadcast {
			rendition["broadcast"] = broadcast.into();
		}
		Catalog::<()>::from_str(&serde_json::json!({"video": {"renditions": {"hd": rendition}}}).to_string())
	};
	for (broadcast, expected) in [
		(None, None),
		(Some("./source"), Some("source")),
		(Some(""), Some("")),
		(Some("."), Some(".")),
	] {
		let catalog = parse(broadcast).unwrap();
		let config = &catalog.video.renditions["hd"];
		assert_eq!(config.broadcast.as_ref().map(|path| path.as_str()), expected);
		assert_eq!(config.track("hd"), "hd", "the track defaults to the ID");
		let json = catalog.to_json().unwrap();
		assert_eq!(json.contains("broadcast"), broadcast.is_some(), "{json}");
		assert!(!json.contains("track"), "{json}");
		assert_eq!(Catalog::<()>::from_str(&json).unwrap(), catalog);
	}
	for broadcast in ["./source/", "/source", "a//b", r"a\b"] {
		parse(Some(broadcast)).expect_err(broadcast);
	}
}

#[test]
fn one_track_name_in_two_broadcasts() {
	use crate::catalog::Reference;

	let encoded = r#"{
		"video": {"renditions": {
			"left": {"broadcast": "./left", "track": "video", "codec": "avc1.64001f", "container": {"kind": "legacy"}},
			"right": {"broadcast": "./right", "track": "video", "codec": "avc1.64001f", "container": {"kind": "legacy"}}
		}}
	}"#;
	let catalog = Catalog::<()>::from_str(encoded).unwrap();
	assert!(catalog.check_renditions().is_ok());
	for id in ["left", "right"] {
		let config = &catalog.video.renditions[id];
		assert_eq!(config.track(id), "video");
		assert_eq!(config.broadcast().map(|b| b.as_str()), Some(id));
	}
	assert_eq!(Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap(), catalog);
}

/// An include round-trips, stays off the wire when none is listed, and a malformed entry
/// refuses the catalog rather than being dropped.
#[test]
fn includes_roundtrip_and_refuse_malformed_entries() {
	let json = r#"{"include":{"alice":{"broadcast":"./alice.hang"}},"video":{"renditions":{"alice":{"codec":"avc1.64001f","container":{"kind":"legacy"}}}}}"#;
	let catalog = Catalog::<()>::from_str(json).unwrap();
	assert_eq!(
		catalog.include["alice"],
		crate::catalog::Include::new(moq_net::path::Relative::new("./alice.hang").unwrap())
	);
	// Include IDs are their own namespace, so one may share a rendition's ID.
	assert!(catalog.check_renditions().is_ok());
	assert!(catalog.video.renditions.contains_key("alice"));
	assert_eq!(Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap(), catalog);
	assert!(!Catalog::<()>::default().to_json().unwrap().contains("include"));

	for bad in [
		r#"{"include":[]}"#,
		r#"{"include":{"alice":null}}"#,
		r#"{"include":{"alice":{}}}"#,
		r#"{"include":{"alice":{"broadcast":42}}}"#,
	] {
		assert!(Catalog::<()>::from_str(bad).is_err(), "{bad} must be refused");
	}
}

/// Decoding refuses an ID naming both a video and an audio rendition, through `FromStr` and
/// `Deserialize` alike.
#[test]
fn cross_kind_duplicate_id_is_refused() {
	let json = r#"{
		"video": {"renditions": {"main": {"codec": "avc1.64001f", "container": {"kind": "legacy"}}}},
		"audio": {"renditions": {"main": {"codec": "opus", "sampleRate": 48000, "numberOfChannels": 2, "container": {"kind": "legacy"}}}}
	}"#;
	assert!(matches!(
		Catalog::<()>::from_str(json),
		Err(crate::Error::DuplicateRendition(id)) if id == "main"
	));
	let err = serde_json::from_str::<Catalog<()>>(json).unwrap_err();
	assert!(err.to_string().contains("main"), "{err}");
}

#[test]
fn packaged_clock_fixture_decodes() {
	// The canonical shape: the clock and join interval under `sync`. A reader maps media
	// timestamps through the clock after timescale conversion.
	let json = include_str!("../../../fixtures/catalog-clock.json");
	let catalog = Catalog::<()>::from_str(json).expect("the packaged fixture must decode");

	let clock = catalog.sync.clock.expect("the fixture carries a clock");
	assert_eq!(clock.wall().scale().map(moq_net::Timescale::as_u64), Some(1_000_000));
	assert_eq!(catalog.sync.interval, Some(std::time::Duration::from_secs(2)));

	// PTS 2000 ms lands 2s after the wall epoch, whatever the track timescale.
	let expected = moq_net::clock::EPOCH + std::time::Duration::from_millis(1_751_846_402_000);
	assert_eq!(
		clock
			.wall_clock(moq_net::Timestamp::from_millis(2000).unwrap())
			.unwrap(),
		expected
	);
}

/// An application lists a data track in its own section with a nested data config, keeping config
/// fields separate from the application's own fields.
#[test]
fn a_data_config_nests_in_an_application_entry() {
	#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
	struct Mavlink {
		config: BinaryConfig,
		sysid: u8,
	}

	#[derive(Serialize, Deserialize, PartialEq, Debug, Default, Clone)]
	struct Ext {
		#[serde(rename = "com.example.mavlink", default)]
		mavlink: BTreeMap<String, Mavlink>,
	}

	let encoded =
		r#"{"com.example.mavlink":{"telemetry":{"config":{"mode":"stream","mime":"application/mavlink"},"sysid":1}}}"#;

	let catalog = Catalog::<Ext>::from_str(encoded).unwrap();
	let entry = &catalog.ext.mavlink["telemetry"];
	assert_eq!(entry.sysid, 1);
	assert_eq!(entry.config.mode, Mode::Stream);
	assert_eq!(entry.config.mime.as_deref(), Some("application/mavlink"));
	assert_eq!(catalog.to_json().unwrap(), encoded);
}

#[test]
fn duplicate_data_track_names_are_rejected() {
	let mut catalog = Catalog::<()>::default();
	catalog.json.insert("chat", JsonConfig::new(Mode::Stream)).unwrap();
	assert!(matches!(
		catalog.json.insert("chat", JsonConfig::new(Mode::Snapshot)),
		Err(crate::Error::Duplicate(_))
	));

	// The two sections are separate namespaces on the wire, so the same name in each is fine.
	catalog.binary.insert("chat", BinaryConfig::new(Mode::Stream)).unwrap();

	// Removing a rendition hands it back and frees its name.
	let video = VideoConfig::new(crate::catalog::VideoCodec::VP8);
	catalog.video.insert("cam", video.clone()).unwrap();
	assert_eq!(catalog.video.remove("cam"), Some(video.clone()));
	assert_eq!(catalog.video.remove("cam"), None);
	catalog.video.insert("cam", video).unwrap();
}

#[test]
fn extension_roundtrip() {
	// An application extends the catalog with its own root section by flattening Catalog.
	#[derive(Serialize, Deserialize, PartialEq, Debug)]
	struct AppCatalog {
		#[serde(flatten)]
		base: Catalog,
		#[serde(skip_serializing_if = "Option::is_none")]
		scte35: Option<Scte35>,
	}

	#[derive(Serialize, Deserialize, PartialEq, Debug)]
	struct Scte35 {
		splice_id: u32,
	}

	let app = AppCatalog {
		base: Catalog::<()>::default(),
		scte35: Some(Scte35 { splice_id: 42 }),
	};

	let json = serde_json::to_string(&app).expect("failed to encode");

	// A base consumer ignores the unknown section.
	let base = Catalog::<()>::from_str(&json).expect("failed to decode base");
	assert_eq!(base, Catalog::<()>::default());

	// The extended consumer round-trips its own section.
	let decoded: AppCatalog = serde_json::from_str(&json).expect("failed to decode app");
	assert_eq!(decoded, app);
}

/// A publisher building the catalog by hand is caught before it writes a value every reader refuses.
#[test]
fn fields_out_of_range_are_refused() {
	use crate::Error;
	use crate::catalog::{AudioLayout, Projection};
	type Expected = fn(&Error) -> bool;

	let audio = |channels, rate| {
		let mut config = AudioConfig::new(Opus, rate, channels);
		config.layout = Some(AudioLayout::Ambisonic);
		let mut catalog = Catalog::default();
		catalog.audio.insert("amb", config).unwrap();
		catalog
	};
	let edited = |edit: fn(&mut VideoConfig)| {
		let mut config = h264();
		edit(&mut config);
		video(config)
	};
	audio(4, 48_000).check_renditions().unwrap();
	edited(|_| ()).check_renditions().unwrap();
	let infinite: Expected = |err| matches!(err, Error::NotFinite("framerate"));
	let text = |start, end, timescale| {
		let mut config = crate::catalog::TextConfig::new(crate::catalog::TextFormat::Utf8);
		(config.start, config.end, config.timescale) = (start, end, timescale);
		let mut catalog: Catalog = Catalog::default();
		catalog.text.renditions.insert("text".to_string(), config);
		catalog
	};
	text(Some(1), Some(2), 1_000).check_renditions().unwrap();
	assert!(text(Some(2), Some(1), 1_000).check_renditions().is_err());
	assert!(text(None, None, 0).check_renditions().is_err());
	let cases: [(Catalog, Expected); 6] = [
		(audio(6, 48_000), |err| {
			matches!(err, Error::InvalidAmbisonicChannels(6))
		}),
		(audio(4, 0), |err| matches!(err, Error::Zero("sampleRate"))),
		(edited(|config| config.coded_width = Some(0)), |err| {
			matches!(err, Error::Zero("codedWidth"))
		}),
		(
			edited(|config| config.projection = Some(Projection::Equirectangular { fov: Some(400.0) })),
			|err| matches!(err, Error::InvalidFieldOfView(_)),
		),
		(edited(|config| config.framerate = Some(f64::NAN)), infinite),
		(edited(|config| config.framerate = Some(f64::INFINITY)), infinite),
	];
	for (catalog, expected) in cases {
		let err = catalog.check_renditions().unwrap_err();
		assert!(expected(&err), "{err}");
		// JSON would write it as null.
		if matches!(err, Error::NotFinite(_)) {
			assert!(serde_json::to_string(&catalog).is_err());
		}
	}
}

/// The version, at the root or on an entry, is read up to this draft's, and refused with the
/// catalog when malformed.
#[test]
fn a_supported_version_is_read() {
	let shapes: [fn(&str) -> String; 2] = [
		|version| format!(r#"{{"version":{version}}}"#),
		|version| format!(r#"{{"json":{{"tracks":{{"chat":{{"version":{version},"mode":"stream"}}}}}}}}"#),
	];
	for shape in shapes {
		for version in ["0", "3", "4"] {
			let catalog = Catalog::<()>::from_str(&shape(version)).unwrap();
			assert!(catalog.skipped.is_empty(), "{version}");
		}
		for version in [r#""4""#, r#""5""#, "-1", "4.5", "null", "[]"] {
			let json = shape(version);
			let refused = Catalog::<()>::from_str(&json);
			assert!(matches!(refused, Err(crate::Error::Json(_))), "{json}: {refused:?}");
			assert!(serde_json::from_str::<Catalog>(&json).is_err(), "{json}");
		}
	}
	// There is no safe default mode: reading a stream as a snapshot silently drops records.
	let modeless = r#"{"json":{"tracks":{"chat":{"schema":"chat"}}}}"#;
	assert!(Catalog::<()>::from_str(modeless).is_err());
}

/// A newer draft may reshape a section, so the version is refused before any section is read,
/// wherever it sits in the object.
#[test]
fn a_newer_version_is_refused() {
	for json in [
		r#"{"version":5}"#,
		r#"{"video":{"renditions":{"hd":{"codec":42}}},"version":5}"#,
	] {
		assert!(
			matches!(Catalog::<()>::from_str(json), Err(crate::Error::UnsupportedVersion(5))),
			"{json}"
		);
	}

	// Plain serde refuses too, without the typed error.
	let err = serde_json::from_str::<Catalog>(r#"{"version":5}"#).unwrap_err();
	assert!(err.to_string().contains("unsupported catalog version 5"), "{err}");
}

/// A repeated `version` is refused rather than resolved to either copy, so a newer catalog can't
/// slip past the check by also claiming an old version.
#[test]
fn a_duplicate_version_is_refused() {
	for json in [r#"{"version":5,"version":3}"#, r#"{"version":3,"version":3}"#] {
		let err = Catalog::<()>::from_str(json).unwrap_err();
		assert!(err.to_string().contains("duplicate field `version`"), "{json}: {err}");
		assert!(Catalog::<()>::from_reader(json.as_bytes()).is_err(), "{json}");
		// So does plain serde, at the root and in an entry.
		assert!(serde_json::from_str::<Catalog>(json).is_err(), "{json}");
	}
	for versions in [r#""version":5,"version":3"#, r#""version":3,"version":3"#] {
		let entry = format!(r#"{{"video":{{"renditions":{{"hd":{{{versions},"codec":"avc1.64001f"}}}}}}}}"#);
		let err = Catalog::<()>::from_str(&entry).unwrap_err();
		assert!(err.to_string().contains("duplicate field `version`"), "{entry}: {err}");
		assert!(Catalog::<()>::from_reader(entry.as_bytes()).is_err(), "{entry}");
		assert!(serde_json::from_str::<Catalog>(&entry).is_err(), "{entry}");
	}

	// Any repeated member, not only `version`.
	let repeated = r#"{"video":{"renditions":{"hd":{"codec":"avc1.64001f","codec":"vp8"}}}}"#;
	assert!(Catalog::<()>::from_str(repeated).is_err(), "{repeated}");
	assert!(serde_json::from_str::<Catalog>(repeated).is_err(), "{repeated}");

	// Trailing tokens after the root object are refused by both entry points.
	let trailing = r#"{} {}"#;
	assert!(Catalog::<()>::from_str(trailing).is_err(), "{trailing}");
	assert!(serde_json::from_str::<Catalog>(trailing).is_err(), "{trailing}");
}

/// The version is the root's, so an extension never sees it, even one that passes every
/// unknown member through.
#[test]
fn the_version_is_not_an_extension_member() {
	type Passthrough = serde_json::Map<String, serde_json::Value>;
	let catalog = Catalog::<Passthrough>::from_str(r#"{"version":4,"scte35":{}}"#).unwrap();
	assert!(catalog.ext.contains_key("scte35"));
	assert!(!catalog.ext.contains_key("version"));
}

/// An extension member the specification reserves would sit beside the base member as a
/// duplicate key: an extension `version` could override what the catalog actually needs.
#[test]
fn an_extension_reserved_member_is_refused() {
	#[derive(Serialize, Default)]
	struct Ext {
		version: u64,
	}

	let catalog = Catalog {
		ext: Ext { version: 3 },
		..Default::default()
	};
	let err = catalog.to_json().unwrap_err();
	assert!(err.to_string().contains("reserved member `version`"), "{err}");

	// Every section name too, which would otherwise sit beside the section as a duplicate key.
	for key in RESERVED {
		let mut passthrough = Catalog::<serde_json::Map<String, serde_json::Value>>::default();
		passthrough.ext.insert(key.into(), serde_json::json!({}));
		let err = passthrough.to_json().unwrap_err();
		assert!(err.to_string().contains(&format!("`{key}`")), "{key}: {err}");
	}

	// So would a data track's own `version`, beside the computed one.
	let mut catalog = Catalog::<()>::default();
	let mut chat = JsonConfig::new(Mode::Stream);
	chat.extra.insert("version".into(), 3.into());
	catalog.json.insert("chat", chat).unwrap();
	let err = catalog.to_json().unwrap_err();
	assert!(err.to_string().contains("must not carry a member `version`"), "{err}");

	// Any other member still flattens beside the base sections.
	let ok = Catalog {
		ext: serde_json::json!({ "scte35": {} }),
		..Default::default()
	};
	assert_eq!(ok.to_json().unwrap(), r#"{"scte35":{}}"#);
}

/// Only a field an older reader would misread raises an entry's version; one it would merely
/// ignore leaves the entry readable by moq-hang-03. No moq-hang-04 field raises the root's.
#[test]
fn the_version_is_written_only_when_needed() {
	let versions = |catalog: &Catalog| {
		let value = serde_json::to_value(catalog).unwrap();
		assert_eq!(value.get("version"), None, "the root version is never written");
		let mut versions = BTreeMap::new();
		for (section, map) in [
			("video", "/video/renditions"),
			("audio", "/audio/renditions"),
			("json", "/json/tracks"),
			("binary", "/binary/tracks"),
			("include", "/include"),
		] {
			for (id, entry) in value.pointer(map).and_then(|v| v.as_object()).into_iter().flatten() {
				if let Some(version) = entry.get("version") {
					versions.insert(format!("{section}.{id}"), version.as_u64().unwrap());
				}
			}
		}
		versions
	};

	let mut catalog = Catalog::<()>::default();
	catalog.video.renditions.insert("hd".into(), h264());
	let mut audio = AudioConfig::new(Opus, 48_000, 2);
	audio.warmup = Some(std::time::Duration::from_millis(80));
	catalog.audio.renditions.insert("en".into(), audio);
	catalog.include.insert(
		"extra".into(),
		crate::catalog::Include::new(moq_net::path::Relative::new("../extra").unwrap()),
	);
	assert_eq!(
		versions(&catalog),
		BTreeMap::new(),
		"an older reader still plays audio warmup"
	);

	// A `track` naming the ID is what an older reader subscribes to anyway.
	catalog.video.renditions.get_mut("hd").unwrap().track = Some("hd".into());
	assert_eq!(versions(&catalog), BTreeMap::new());

	catalog.video.renditions.get_mut("hd").unwrap().track = Some("video".into());
	assert_eq!(versions(&catalog), BTreeMap::from([("video.hd".into(), 4)]));
	let json = catalog.to_json().unwrap();
	assert!(json.contains(r#""hd":{"version":4,"#), "{json}");
	assert_eq!(Catalog::<()>::from_str(&json).unwrap(), catalog);

	let mut chat = JsonConfig::new(Mode::Stream);
	chat.track = Some("chat.json".into());
	catalog.json.insert("chat", chat).unwrap();
	assert_eq!(
		versions(&catalog),
		BTreeMap::from([("video.hd".into(), 4), ("json.chat".into(), 4)])
	);

	// A window takes the version that defines it, for a data track as for a rendition.
	catalog.json.tracks.get_mut("chat").unwrap().end = Some(2_000);
	let mut blob = crate::catalog::BinaryConfig::new(Mode::Stream);
	blob.start = Some(1_000);
	catalog.binary.insert("blob", blob).unwrap();
	assert_eq!(
		versions(&catalog),
		BTreeMap::from([
			("video.hd".into(), 4),
			("json.chat".into(), 5),
			("binary.blob".into(), 5)
		])
	);
	let json = catalog.to_json().unwrap();
	assert!(!json.contains("timescale"), "{json}");
	assert_eq!(Catalog::<()>::from_str(&json).unwrap(), catalog);
}

#[test]
fn rendition_windows_validate_round_trip_and_rank_at_a_playhead() {
	let mut catalog = Catalog::<()>::default();
	let mut old = h264();
	old.end = Some(1_000);
	let mut next = h264();
	next.start = Some(48_000);
	next.timescale = 48_000;
	catalog.video.renditions.insert("old".into(), old.clone());
	catalog.video.renditions.insert("next".into(), next.clone());

	let json = catalog.to_json().unwrap();
	assert!(json.contains(r#""old":{"version":5,"#), "{json}");
	assert!(json.contains(r#""next":{"version":5,"#), "{json}");
	assert!(!json.contains(r#""timescale":1000"#));
	assert!(json.contains(r#""timescale":48000"#));
	assert_eq!(Catalog::<()>::from_str(&json).unwrap(), catalog);

	let at_end = moq_net::Timestamp::from_scale(1_000, 1_000).unwrap();
	assert_eq!(
		catalog
			.video
			.ranked_at(at_end)
			.map(|(name, _)| name.as_str())
			.collect::<Vec<_>>(),
		vec!["next"]
	);
	let before_end = moq_net::Timestamp::from_scale(999, 1_000).unwrap();
	assert_eq!(
		catalog
			.video
			.ranked_at(before_end)
			.map(|(name, _)| name.as_str())
			.collect::<Vec<_>>(),
		vec!["old"]
	);

	for json in [
		r#"{"video":{"renditions":{"bad":{"codec":"avc1.64001f","timescale":0}}}}"#,
		r#"{"video":{"renditions":{"bad":{"codec":"avc1.64001f","timescale":null}}}}"#,
		r#"{"video":{"renditions":{"bad":{"codec":"avc1.64001f","start":2,"end":1}}}}"#,
	] {
		assert!(Catalog::<()>::from_str(json).is_err(), "{json}");
	}
}

/// An entry a newer draft defines is skipped and reported, even one this reader would call
/// malformed, while the rest of the catalog plays.
#[test]
fn a_newer_entry_is_skipped() {
	let json = r#"{
		"video": {"renditions": {
			"compat": {"codec": "avc1.64001f"},
			"next": {"version": 6, "codec": 42}
		}},
		"audio": {"renditions": {"next": {"version": 6}}},
		"text": {"renditions": {"next": {"version": 6}}},
		"thumbnail": {"renditions": {"old": {"version": 5, "mime": "image/jpeg", "width": 1, "height": 1}, "next": {"version": 6}}},
		"json": {"tracks": {"next": {"version": 6}}},
		"binary": {"tracks": {"next": {"version": 6, "mode": []}}},
		"include": {"next": {"version": 6, "broadcast": 7}}
	}"#;

	let check = |catalog: Catalog| {
		assert_eq!(catalog.video.renditions.keys().collect::<Vec<_>>(), ["compat"]);
		assert!(catalog.audio.is_empty() && catalog.text.is_empty() && catalog.include.is_empty());
		assert!(catalog.json.is_empty() && catalog.binary.is_empty());

		let next = |version| BTreeMap::from([("next".to_string(), version)]);
		assert_eq!(catalog.skipped.video, next(6));
		assert_eq!(catalog.skipped.audio, next(6));
		assert_eq!(catalog.skipped.text, next(6));
		assert_eq!(
			catalog.skipped.thumbnail,
			BTreeMap::from([("old".to_string(), 5), ("next".to_string(), 6)])
		);
		assert_eq!(catalog.skipped.json, next(6));
		assert_eq!(catalog.skipped.binary, next(6));
		assert_eq!(catalog.skipped.include, next(6));
		assert_eq!(catalog.skipped.version(), Some(6));

		// Never written, so a republish lists only what this reader read.
		let republished = Catalog::<()>::from_str(&catalog.to_json().unwrap()).unwrap();
		assert!(republished.skipped.is_empty());
		assert_eq!(republished.skipped.version(), None);
	};
	check(Catalog::from_str(json).unwrap());
	check(serde_json::from_str(json).unwrap());

	// The root version still refuses the whole catalog.
	let root = json.replacen('{', r#"{"version":5,"#, 1);
	assert!(matches!(
		Catalog::<()>::from_str(&root),
		Err(crate::Error::UnsupportedVersion(5))
	));

	// Even when the newer draft reshaped an entry's own `version`, wherever the root's sits.
	for entry in [r#"{"version":"new-shape"}"#, r#"{"version":5,"version":3}"#] {
		for json in [
			format!(r#"{{"version":5,"video":{{"renditions":{{"hd":{entry}}}}}}}"#),
			format!(r#"{{"video":{{"renditions":{{"hd":{entry}}}}},"version":5}}"#),
		] {
			assert!(
				matches!(Catalog::<()>::from_str(&json), Err(crate::Error::UnsupportedVersion(5))),
				"{json}"
			);
		}
	}
}

/// `without_ext` clears only the extension: every other field, including those a decoder fills,
/// survives the copy.
#[test]
#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
fn without_ext_keeps_every_other_field() {
	let mut catalog = Catalog::<serde_json::Map<String, serde_json::Value>> {
		echo: Some(crate::catalog::Echo::new(moq_net::path::Relative::new("echo").unwrap())),
		stats: Some(crate::catalog::Stats::new("stats")),
		..Default::default()
	};
	catalog.ext.insert("app".into(), 1.into());
	catalog.video.renditions.insert(
		"video".into(),
		VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x28,
			in_band: false,
		}),
	);
	catalog
		.audio
		.renditions
		.insert("audio".into(), AudioConfig::new(Opus, 48_000, 2));
	catalog.sync.interval = Some(std::time::Duration::from_secs(2));
	catalog
		.thumbnail
		.insert("still", ThumbnailConfig::new("image/png", 32, 32))
		.unwrap();
	catalog.json.insert("chat", JsonConfig::new(Mode::Stream)).unwrap();
	catalog
		.binary
		.insert("blob", BinaryConfig::new(Mode::Snapshot))
		.unwrap();
	catalog.include.insert(
		"other".into(),
		crate::catalog::Include::new(moq_net::path::Relative::new("other").unwrap()),
	);
	catalog.skipped.video.insert("future".into(), 9);

	let stripped = catalog.without_ext();
	let expected = Catalog::<()> {
		video: catalog.video.clone(),
		audio: catalog.audio.clone(),
		sync: catalog.sync,
		text: catalog.text.clone(),
		thumbnail: catalog.thumbnail.clone(),
		json: catalog.json.clone(),
		binary: catalog.binary.clone(),
		stats: catalog.stats.clone(),
		echo: catalog.echo.clone(),
		include: catalog.include.clone(),
		ext: (),
		skipped: catalog.skipped.clone(),
	};
	assert_eq!(stripped, expected);
	assert!(!stripped.json.tracks.is_empty() && !stripped.skipped.video.is_empty());
	assert!(stripped.stats.is_some() && stripped.echo.is_some() && !stripped.include.is_empty());
}
