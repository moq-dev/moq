//! What the catalog producer publishes on both catalog tracks, when, and on which clock.

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, Container, PRIORITY, TextConfig, TextFormat, VideoCodec, VideoConfig};
use moq_net::Timestamp;

use super::super::hang::{Consumer, Wire};
use super::*;
use crate::catalog::Stream as _;
use crate::container::{Frame, Kind};

mod framerate;

fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

fn secs(secs: u64) -> Option<Duration> {
	Some(Duration::from_secs(secs))
}

fn vp8() -> VideoConfig {
	VideoConfig::new(VideoCodec::VP8)
}

fn opus() -> AudioConfig {
	AudioConfig::new(AudioCodec::Opus, 48_000, 2)
}

/// A broadcast and the catalog on it, built as `config` says.
fn configured<E: CatalogExt>(config: Config<E>) -> (moq_net::broadcast::Producer, Producer<E>) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = Producer::new(&mut broadcast, config).unwrap();
	(broadcast, catalog)
}

fn producer() -> (moq_net::broadcast::Producer, Producer) {
	configured(Config::default())
}

/// One whose catalog takes any section.
fn extensible() -> (moq_net::broadcast::Producer, Producer<Extra>) {
	configured(Config::default().with_catalog(Catalog::<Extra>::default()))
}

/// Edit `catalog` at its next timestamp.
fn edit<E: CatalogExt>(catalog: &mut Producer<E>, edit: impl FnOnce(&mut Catalog<E>)) -> crate::Result<()> {
	catalog.mutate(edit, catalog.next_timestamp())
}

fn add_video<E: CatalogExt>(catalog: &mut Catalog<E>) {
	catalog.video.renditions.insert("video0".to_string(), vp8());
}

fn add_audio<E: CatalogExt>(catalog: &mut Catalog<E>) {
	catalog.audio.renditions.insert("audio0".to_string(), opus());
}

/// The IDs `catalog` lists, video first.
fn listed<E>(catalog: &Catalog<E>) -> Vec<&str> {
	let video = catalog.video.renditions.keys();
	video
		.chain(catalog.audio.renditions.keys())
		.map(String::as_str)
		.collect()
}

/// How many hang catalogs went out before the newest, or `None` before the first.
fn sent<E: CatalogExt>(catalog: &Producer<E>) -> Option<u64> {
	catalog.tracks().published[0].load(Ordering::Relaxed).checked_sub(1)
}

/// How many MSF catalogs went out before the newest, or `None` before the first.
fn msf_sent<E: CatalogExt>(catalog: &Producer<E>) -> Option<u64> {
	catalog.tracks().published[1].load(Ordering::Relaxed).checked_sub(1)
}

fn reader<E: CatalogExt>(catalog: &Producer<E>) -> Consumer<E> {
	Consumer::new(catalog.tracks().hang_track.consume())
}

/// The next catalog `consumer` has, if any.
fn next<E: CatalogExt>(consumer: &mut Consumer<E>) -> Option<Catalog<E>> {
	match consumer.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(catalog))) => Some(catalog.value),
		Poll::Pending => None,
		_ => panic!("the catalog ended"),
	}
}

/// The catalog a viewer joining now receives.
fn wire(catalog: &Producer) -> Catalog<()> {
	next(&mut reader(catalog)).expect("a published catalog")
}

/// The last MSF catalog on the wire.
fn msf_wire(catalog: &Producer) -> moq_msf::Catalog<()> {
	let state = take(&catalog.current);
	moq_msf::Catalog::from_str(state.msf.last.as_deref().expect("a published MSF catalog")).unwrap()
}

/// The newest group start on the hang and MSF catalog tracks, in their timescale.
fn starts(catalog: &Producer) -> [Option<u64>; 2] {
	let outputs = catalog.tracks();
	[&outputs.hang_track, &outputs.msf_track].map(|track| track.largest().map(|largest| largest.group))
}

/// Both tracks' newest start when a catalog went out stamped `ms`.
fn stamped(catalog: &Producer, at: u64) -> [Option<u64>; 2] {
	[Some(catalog.tracks().hang_track.info().rescale(ms(at)).unwrap().value()); 2]
}

fn frame(timestamp: Timestamp, size: usize, keyframe: bool) -> Frame {
	Frame {
		timestamp,
		decode: None,
		duration: None,
		payload: Bytes::from(vec![0; size]),
		keyframe,
	}
}

type Media<R> = crate::container::Producer<Wire, R>;

/// A media track reserved under `catalog` with `interval` as its hint: video0 or audio0.
fn hinted<R: super::super::RenditionConfig<()>>(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &Producer,
	interval: Option<Duration>,
	config: R,
) -> Media<R> {
	let video = std::any::TypeId::of::<R>() == std::any::TypeId::of::<VideoConfig>();
	let (name, priority, kind) = match video {
		true => ("video0", PRIORITY.video, Kind::Video),
		false => ("audio0", PRIORITY.audio, Kind::Audio),
	};
	let net = broadcast
		.clone()
		.create_track(name, catalog.track_info(priority))
		.unwrap();
	let reserved = catalog.reserve().with_interval(interval);
	reserved.track(net, Wire::legacy(kind), config).unwrap()
}

/// video0 on `catalog` with a keyframe group at each of `starts`, in ms.
fn video0(broadcast: &moq_net::broadcast::Producer, catalog: &Producer, starts: &[u64]) -> Media<VideoConfig> {
	let net = broadcast
		.clone()
		.create_track("video0", catalog.track_info(PRIORITY.video));
	let mut video = catalog.video(net.unwrap(), Wire::legacy(Kind::Video), vp8()).unwrap();
	for start in starts {
		video.write(frame(ms(*start), 8, true)).unwrap();
	}
	video
}

// ---- MSF ----

fn hang(json: serde_json::Value) -> hang::Catalog {
	hang::Catalog::from_str(&json.to_string()).unwrap()
}

/// The MSF catalog `catalog` publishes under `base`, as a reader parses it.
fn msf(catalog: &hang::Catalog, base: &str) -> moq_msf::Catalog<()> {
	let msf = to_msf_media::<()>(catalog, &moq_net::Path::new(base).unwrap());
	moq_msf::Catalog::from_str(&msf.to_json().unwrap()).unwrap()
}

fn restore(msf: &moq_msf::Catalog<()>, base: &str) -> hang::Catalog {
	crate::catalog::msf::from_msf(msf, &moq_net::Path::new(base).unwrap()).unwrap()
}

/// Each rendition's fields in MSF, where null is a field left out.
#[test]
fn msf_describes_each_rendition() {
	use serde_json::json;
	assert!(msf(&hang::Catalog::default(), "").tracks.is_empty());

	let legacy = json!({"kind": "legacy"});
	let audio =
		|container| json!({"codec": "opus", "sampleRate": 48000, "numberOfChannels": 2, "container": container});
	for (case, kind, rendition, expected) in [
		(
			"H.264, whose B-frames may lead a keyframe",
			"video",
			json!({"codec": "avc3.64001f", "codedWidth": 1280, "codedHeight": 720, "bitrate": 6_000_000,
				"framerate": 30.0, "container": legacy, "jitter": 100, "delay": 200}),
			json!({"role": "video", "packaging": "legacy", "codec": "avc3.64001f", "width": 1280, "height": 720,
				"framerate": 30.0, "bitrate": 6_000_000, "initData": null, "jitter": 100.0, "delay": 200.0,
				"maxGrpSapStartingType": 2, "maxObjSapStartingType": 2}),
		),
		(
			"Opus",
			"audio",
			json!({"codec": "opus", "sampleRate": 48000, "numberOfChannels": 2, "bitrate": 128_000,
				"container": legacy, "jitter": 40}),
			json!({"role": "audio", "packaging": "legacy", "codec": "opus", "samplerate": 48000,
				"channelConfig": "2", "bitrate": 128_000, "jitter": 40.0, "delay": null,
				"maxGrpSapStartingType": 1, "maxObjSapStartingType": 1}),
		),
		(
			"a decoder description",
			"video",
			json!({"codec": "avc1.64001f", "description": "010203", "container": legacy}),
			json!({"initData": "AQID", "jitter": null, "delay": null}),
		),
		(
			"CMAF, whose init segment is the data",
			"video",
			json!({"codec": "avc1.640028", "container": {"kind": "cmaf", "init": "AAAYZ2Z0eXA="}}),
			json!({"packaging": "cmaf", "initData": "AAAYZ2Z0eXA="}),
		),
		// MSF-01 has no legacy packaging, so falling into that arm would name a container the receiver does
		// not find on the wire.
		(
			"LOC video",
			"video",
			json!({"codec": "avc3.64001f", "container": {"kind": "loc"}}),
			json!({"packaging": "loc"}),
		),
		(
			"LOC audio",
			"audio",
			audio(json!({"kind": "loc"})),
			json!({"packaging": "loc"}),
		),
		// hang says such a rendition must be ignored, and no MSF consumer claims an unknown packaging.
		(
			"an unknown container",
			"audio",
			audio(json!({"kind": "future"})),
			json!({"packaging": "future"}),
		),
		// Their SAP behavior isn't validated end to end, so none is advertised.
		(
			"H.265",
			"video",
			json!({"codec": "hvc1.1.0.L93", "container": legacy}),
			json!({"maxGrpSapStartingType": null, "maxObjSapStartingType": null}),
		),
		(
			"an unknown codec",
			"video",
			json!({"codec": "future-codec.01", "container": legacy}),
			json!({"codec": "future-codec.01", "maxGrpSapStartingType": null, "maxObjSapStartingType": null}),
		),
	] {
		let msf = msf(&hang(json!({kind: {"renditions": {"main": rendition}}})), "");
		assert_eq!(msf.tracks.len(), 1, "{case}");
		let track = serde_json::to_value(&msf.tracks[0]).unwrap();
		assert_eq!(track["name"], "main");
		for (field, value) in expected.as_object().unwrap() {
			assert_eq!(&track[field], value, "{case}: {field}");
		}
	}
}

/// Renditions an MSF reader may switch between share a group: the video ladder, and audio of a language
/// whatever its case. MSF has no disabled flag, so a disabled one is not listed and is no alternate.
#[test]
fn msf_groups_the_alternates_it_lists() {
	let mut catalog = hang::Catalog::default();
	for (name, enabled) in [("video-hd", true), ("video-sd", false)] {
		let mut config = vp8();
		config.enabled = enabled;
		catalog.video.insert(name, config).unwrap();
	}
	for (name, lang) in [
		("disabled", Some("fr")),
		("english-hd", Some("en-US")),
		("english-sd", Some("EN-us")),
		("spanish", Some("es-419")),
		("untagged", None),
	] {
		let mut config = opus();
		config.lang = lang.map(str::to_owned);
		config.enabled = name != "disabled";
		catalog.audio.insert(name, config).unwrap();
	}
	let groups = |catalog: &hang::Catalog| -> Vec<_> {
		let tracks = msf(catalog, "").tracks.into_iter();
		tracks.map(|track| (track.name, track.alt_group)).collect()
	};
	let group = |name: &str, group| (name.to_string(), group);
	let mut expected = vec![
		group("video-hd", None),
		group("english-hd", Some(2)),
		group("english-sd", Some(2)),
		group("spanish", Some(3)),
		group("untagged", Some(4)),
	];
	assert_eq!(groups(&catalog), expected);
	catalog.video.renditions.get_mut("video-sd").unwrap().enabled = true;
	expected[0].1 = Some(1);
	expected.insert(1, group("video-sd", Some(1)));
	assert_eq!(groups(&catalog), expected);
}

/// MSF names a track by namespace and wire name, leaving out one it cannot name. A reader keys renditions
/// by name alone, so there the later of two wins.
#[test]
fn msf_names_each_track_by_namespace_and_wire_name() {
	type Named<'a> = &'a [(&'a str, &'a str)];
	let cases: [(&str, &str, Named, Named, Named); 8] = [
		(
			"a sibling's",
			"room/catalog",
			&[("a", "./left")],
			&[("room/left", "video")],
			&[("video", "room/left")],
		),
		(
			"a parent's sibling",
			"room/catalog",
			&[("a", "../captions")],
			&[("captions", "video")],
			&[("video", "captions")],
		),
		(
			"at the root",
			"",
			&[("hd", ""), ("left", "./left")],
			&[("", "video"), ("left", "video")],
			&[("video", "left")],
		),
		(
			"one name in two namespaces",
			"room/catalog",
			&[("a", "./left"), ("b", "./right")],
			&[("room/left", "video"), ("room/right", "video")],
			&[("video", "room/right")],
		),
		(
			"one identity twice",
			"",
			&[("a", ""), ("b", "")],
			&[("", "video")],
			&[("video", "")],
		),
		("escaping the root", "room/catalog", &[("a", "../../left")], &[], &[]),
		("further", "room/catalog", &[("a", "../../../left")], &[], &[]),
		("escaping an empty base", "", &[("a", "../../left")], &[], &[]),
	];
	for (case, base, renditions, named, restored) in cases {
		let mut catalog = hang::Catalog::default();
		for (width, (id, reference)) in renditions.iter().enumerate() {
			let mut config = vp8();
			config.container = Container::Loc;
			config.track = Some("video".to_string());
			config.coded_width = Some(width as u32 + 1);
			config.broadcast = (!reference.is_empty()).then(|| moq_net::path::Relative::new(reference).unwrap());
			catalog.video.renditions.insert(id.to_string(), config);
		}
		let msf = msf(&catalog, base);
		let tracks = msf.tracks.iter();
		let names: Vec<_> = tracks
			.map(|track| (track.namespace.as_deref().unwrap_or_default(), track.name.as_str()))
			.collect();
		assert_eq!(names, named, "{case}");
		let read = restore(&msf, base).video.renditions;
		assert_eq!(read.len(), restored.len(), "{case}");
		for (name, namespace) in restored {
			let base = moq_net::Path::new(base).unwrap();
			let broadcast = read[*name].broadcast.as_ref();
			let broadcast = broadcast.map(|rel| base.try_resolve(rel).unwrap().to_string());
			assert_eq!(broadcast.unwrap_or_default(), *namespace, "{case}");
			assert_eq!(
				read[*name].coded_width,
				Some(renditions.len() as u32),
				"{case}: the last wins"
			);
		}
	}
}

/// A parent's track is named by its namespace and the catalog's own by none, while a namespace a reader
/// would take for the catalog's own is refused.
#[test]
fn msf_names_a_parent_omits_self_and_refuses_longer_suffixes() {
	let base = "composition/composition";
	let mut catalog = hang::Catalog::default();
	for (id, reference) in [
		("self", "composition"),
		("parent", "."),
		("longer", "guest/composition/composition"),
	] {
		let mut config = vp8();
		config.container = Container::Loc;
		config.broadcast = Some(moq_net::path::Relative::new(reference).unwrap());
		catalog.video.renditions.insert(id.into(), config);
	}
	let msf = msf(&catalog, base);
	// `@moq/watch` reads the same fixture.
	let fixture = include_str!("../../../fixtures/msf-parent.json");
	let fixture: serde_json::Value = serde_json::from_str(fixture).unwrap();
	assert_eq!(serde_json::to_value(&msf).unwrap(), fixture);
	let restored = restore(&msf, base).video.renditions;
	assert_eq!(restored.keys().collect::<Vec<_>>(), ["parent", "self"]);
	assert_eq!(restored["self"].broadcast, None);
	let parent = moq_net::Path::from_static(base).try_resolve(restored["parent"].broadcast.as_ref().unwrap());
	assert_eq!(parent, Some(moq_net::Path::from_static("composition")));
}

#[test]
fn msf_omits_media_report_discovery() {
	let fixture = include_str!("../../../../hang/fixtures/catalog-stats-echo.json");
	let catalog = hang::Catalog::<()>::from_str(fixture).unwrap();
	let msf = serde_json::to_value(to_msf::<()>(&catalog, &moq_net::Path::empty(), &|_, _| true)).unwrap();
	assert_eq!((msf.get("stats"), msf.get("echo")), (None, None));
	assert!(!msf["tracks"].as_array().unwrap().is_empty());
}

/// Any catalog reads back from MSF with every enabled rendition and all MSF says of it, so publishing
/// what was read changes nothing.
#[test]
fn any_catalog_round_trips_through_msf() {
	use hang::catalog::TextRole;
	let rendition = (
		0..3u8,
		proptest::bool::weighted(0.8),
		0..3usize,
		0..4usize,
		0..50u64,
		0..50u64,
		0..5u64,
	);
	let renditions = proptest::collection::vec(rendition, 0..8);
	let mut runner = proptest::test_runner::TestRunner::deterministic();
	let checked = runner.run(&renditions, |renditions| {
		let mut catalog = hang::Catalog::default();
		let mut enabled = std::collections::BTreeSet::new();
		for (k, (kind, on, container, pick, jitter, delay, rate)) in renditions.into_iter().enumerate() {
			let name = format!("track{k}");
			// Audio and video read their CMAF init segment, which `msf::consumer` tests.
			let container = match (container, kind) {
				(0, _) => Container::Legacy,
				(2, 2) => Container::Cmaf {
					init: Bytes::from_static(b"init"),
				},
				_ => Container::Loc,
			};
			let (jitter, delay) = (Some(Duration::from_millis(jitter)), Some(Duration::from_millis(delay)));
			let (jitter, delay) = (jitter.filter(|at| !at.is_zero()), delay.filter(|at| !at.is_zero()));
			let bitrate = (rate > 0).then_some(rate * 100_000);
			let lang = [None, Some("en"), Some("es-419"), Some("EN")][pick].map(str::to_owned);
			match kind {
				0 => {
					let codecs = [
						VideoCodec::VP8,
						"avc1.64001f".parse().unwrap(),
						"hvc1.1.0.L93".parse().unwrap(),
					];
					let mut config = VideoConfig::new(codecs[pick % 3].clone());
					(config.enabled, config.container, config.bitrate) = (on, container, bitrate);
					(config.jitter, config.delay) = (jitter, delay);
					config.framerate = bitrate.map(|_| 29.97);
					config.coded_width = bitrate.map(|_| 1280);
					catalog.video.insert(&name, config).unwrap();
				}
				1 => {
					let mut config = opus();
					(config.enabled, config.container, config.bitrate) = (on, container, bitrate);
					(config.jitter, config.delay, config.lang) = (jitter, delay, lang);
					catalog.audio.insert(&name, config).unwrap();
				}
				_ => {
					let formats = [TextFormat::Vtt, TextFormat::Ttml, TextFormat::Utf8];
					let roles = [
						TextRole::Caption,
						TextRole::Subtitle,
						TextRole::Unknown("commentary".into()),
					];
					let mut config = TextConfig::new(formats[pick % 3].clone());
					(config.role, config.container) = (roles[pick % 3].clone(), container);
					(config.jitter, config.delay, config.lang) = (jitter, delay, lang);
					config.label = Some("Español".into());
					catalog.text.insert(&name, config).unwrap();
				}
			}
			if on || kind == 2 {
				enabled.insert(name);
			}
		}
		let published = msf(&catalog, "");
		let restored = restore(&published, "");
		let names = restored.video.renditions.keys().chain(restored.audio.renditions.keys());
		let names: std::collections::BTreeSet<_> = names.chain(restored.text.renditions.keys()).cloned().collect();
		proptest::prop_assert_eq!(names, enabled);
		proptest::prop_assert_eq!(&restored.text, &catalog.text);
		for (name, config) in &restored.audio.renditions {
			proptest::prop_assert_eq!(&config.lang, &catalog.audio.renditions[name].lang);
		}
		proptest::prop_assert_eq!(msf(&restored, "").tracks, published.tracks);
		Ok(())
	});
	checked.unwrap();
}

#[kio::test]
async fn msf_publishes_the_referenced_namespace() {
	for (path, expected) in [(Some("room/catalog"), "room/left"), (Some(""), "left"), (None, "left")] {
		let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
		let hidden = moq_net::origin::RouteOptions::hidden();
		let route = path.map(|path| origin.route(path, hidden).unwrap());
		let mut broadcast = match &route {
			Some(route) => route.broadcast().clone(),
			None => moq_net::broadcast::Info::new().produce(),
		};
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut config = vp8();
		config.broadcast = Some(moq_net::path::Relative::new("./left").unwrap());
		edit(&mut catalog, |c| {
			drop(c.video.renditions.insert("video".into(), config))
		})
		.unwrap();
		assert_eq!(msf_wire(&catalog).tracks[0].namespace.as_deref(), Some(expected));
	}
}

/// MSF republishes only what it carries, and keeps the estimates a track first declared when an explicit
/// edit changes one in hang.
#[kio::test]
async fn msf_publishes_only_a_change_it_carries() {
	let (_broadcast, mut catalog) = producer();
	let mut video = catalog.reserve().init::<VideoConfig>("v").unwrap();
	let mut config = vp8();
	(config.bitrate, config.framerate) = (Some(1_000_000), Some(30.0));
	video.set(config).unwrap();
	assert_eq!((sent(&catalog), msf_sent(&catalog)), (Some(0), Some(0)));

	let display = hang::catalog::Display {
		width: 1280,
		height: 720,
	};
	edit(&mut catalog, |c| c.video.display = Some(display)).unwrap();
	assert_eq!((sent(&catalog), msf_sent(&catalog)), (Some(1), Some(0)));

	let mut config = video.config().unwrap();
	config.bitrate = Some(2_000_000);
	video.replace(config).unwrap();
	assert_eq!(wire(&catalog).video.renditions["v"].bitrate, Some(2_000_000));
	assert_eq!(msf_sent(&catalog), Some(0));
	let track = &msf_wire(&catalog).tracks[0];
	assert_eq!(
		(track.bitrate, track.framerate, track.delay),
		(Some(1_000_000), Some(30.0), None)
	);
}

// ---- Tracks ----

/// Both catalog tracks rank above media: they're the index a player reads before any media is useful, and
/// small enough not to starve it. Regression: MSF was minted with no `Info`, so ranked at 0. Only
/// catalog.json is compressed.
#[kio::test]
async fn both_catalog_tracks_rank_above_media() {
	let (_broadcast, catalog) = producer();
	let tracks = catalog.tracks();
	for (track, compression) in [
		(&tracks.hang_track, moq_net::track::Compression::Deflate),
		(&tracks.msf_track, moq_net::track::Compression::None),
	] {
		assert_eq!(
			(track.info().priority, track.info().compression),
			(PRIORITY.catalog, compression)
		);
	}
}

/// `moq fetch` and the relay's `/fetch` read the newest catalog group to its end, however long the
/// catalog then stays unchanged.
#[kio::test]
async fn the_newest_catalog_group_reads_whole_while_live() {
	let (broadcast, mut catalog) = producer();
	edit(&mut catalog, add_video).unwrap();
	for name in [hang::Catalog::DEFAULT_NAME, moq_msf::DEFAULT_NAME] {
		let mut reader = broadcast.consume().track(name).unwrap().subscribe(None).await.unwrap();
		let mut group = reader.recv_group().await.unwrap().unwrap();
		assert!(group.read_frame().await.unwrap().is_some(), "{name}");
		let end = kio::clock::timeout(Duration::from_secs(30), group.read_frame()).await;
		assert!(end.expect(name).unwrap().is_none(), "{name}");
	}
}

/// Every media track a catalog mints takes its max age, whichever handle mints it, and its catalog tracks
/// too, for a reader holding each update until its timestamp.
#[kio::test]
async fn media_tracks_take_the_catalogs_max_age() {
	let max_age = |config| configured::<()>(config).1.track_info(PRIORITY.video).max_age;
	// Unset, one sized so a segmented egress can serve a full playlist window.
	assert_eq!(max_age(Config::default()), Some(hang::container::MAX_AGE));
	// `None` is an explicit unlimited, not a request for the default.
	assert_eq!(max_age(Config::default().with_max_age(None)), None);

	let (_broadcast, catalog) = configured::<()>(Config::default().with_max_age(Duration::from_secs(3)));
	for info in [
		catalog.track_info(PRIORITY.video),
		catalog.reserve().track_info(PRIORITY.video),
		catalog.clone().track_info(PRIORITY.video),
	] {
		// It does not disturb the timescale hang pins, or survive a retimescale any less.
		assert_eq!(
			(info.max_age, info.timescale),
			(secs(3), Some(hang::container::TIMESCALE))
		);
		let at = info.with_timescale(moq_net::Timescale::MILLI);
		assert_eq!((at.max_age, at.timescale), (secs(3), Some(moq_net::Timescale::MILLI)));
	}
	for track in [&catalog.tracks().hang_track, &catalog.tracks().msf_track] {
		assert_eq!(track.info().max_age, secs(3));
	}
}

/// `sent` reads one track's counters as `stats` reports them, and enrolls no unknown key.
#[kio::test]
async fn sent_reads_one_tracks_stats() {
	let (broadcast, catalog) = producer();
	let _video = video0(&broadcast, &catalog, &[0, 2_000]);
	let sent = catalog.sent("video0").unwrap();
	assert_eq!((sent.frames, sent.bytes), (2, 16));
	assert_eq!(Some(sent), catalog.stats().remove("video0"));
	assert_eq!(catalog.sent("audio0"), None);
	assert!(!catalog.stats().contains_key("audio0"));
}

// ---- Edits ----

/// Owners edit one catalog, each from what the last published. An edit that changes nothing publishes
/// nothing, and a commit's drop does not publish again.
#[kio::test]
async fn edits_compose_and_publish_once() {
	let (_broadcast, mut catalog) = producer();
	let mut plain = reader(&catalog);
	let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
	add_audio(&mut guard);
	guard.commit().unwrap();
	assert_eq!(next(&mut plain), Some(catalog.snapshot()));
	edit(&mut catalog.clone(), add_video).unwrap();
	edit(&mut catalog, |_| {}).unwrap();
	assert_eq!(sent(&catalog), Some(1));
	let last = next(&mut plain).unwrap();
	assert_eq!(last, catalog.snapshot());
	assert_eq!(listed(&last), ["video0", "audio0"]);
	assert_eq!(next(&mut plain), None);

	// A clone dropped after the finish leaves the track finished, and refuses edits.
	let mut copy = catalog.clone();
	let mut track = catalog.tracks().hang_track.subscribe(None);
	catalog.finish().unwrap();
	for handle in [&mut catalog, &mut copy] {
		let refused = handle.modify(handle.next_timestamp());
		assert!(matches!(refused, Err(crate::Error::Moq(moq_net::Error::Closed))));
	}
	drop(copy);
	while track.recv_group().await.unwrap().is_some() {}
	assert_eq!(sent(&catalog), Some(1));
}

/// A panic while the guard is held publishes nothing, and puts back what it had edited so the next edit
/// doesn't publish the torn half either. A guard a cleanup `Drop` opens while the panic unwinds holds a
/// whole edit, so it publishes.
#[test]
fn a_panicking_edit_is_discarded_but_not_its_cleanups() {
	struct Cleanup(Producer);
	impl Drop for Cleanup {
		fn drop(&mut self) {
			edit(&mut self.0, |c| c.video.renditions.clear()).unwrap();
		}
	}

	let _clock = crate::clock::mock();
	let (_broadcast, mut catalog) = producer();
	edit(&mut catalog, add_video).unwrap();
	let published = catalog.snapshot();
	let mut edited = catalog.clone();
	let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let mut guard = edited.modify(edited.next_timestamp()).unwrap();
		guard.video.renditions.clear();
		panic!("half way through an edit");
	}));
	assert!(panicked.is_err());
	assert_eq!((sent(&catalog), catalog.snapshot()), (Some(0), published));
	edit(&mut catalog, |_| {}).unwrap();
	assert_eq!(sent(&catalog), Some(0), "nothing left over to publish");

	let cleanup = Cleanup(catalog.clone());
	let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
		let _cleanup = cleanup;
		panic!("the task failed");
	}));
	assert!(panicked.is_err());
	assert_eq!(sent(&catalog), Some(1), "the cleanup published");
	assert!(listed(&catalog.snapshot()).is_empty());
}

/// Every consumer refuses an ID naming both a video and an audio rendition, so the producer refuses to
/// publish or stage one. The refusal keeps nothing, so the corrected edit may take the same timestamp.
#[kio::test]
async fn a_cross_kind_duplicate_id_is_refused() {
	for buffered in [false, true] {
		let (_broadcast, mut catalog) = producer();
		let _reservation = buffered.then(|| catalog.reserve());
		let before = catalog.snapshot();
		let duplicate = |catalog: &mut Catalog| {
			catalog.video.renditions.insert("main".to_string(), vp8());
			catalog.audio.renditions.insert("main".to_string(), opus());
		};
		let refused = catalog.mutate(duplicate, ms(60_000));
		assert!(matches!(
			refused,
			Err(crate::Error::Hang(hang::Error::DuplicateRendition(id))) if id == "main"
		));
		assert_eq!((starts(&catalog), catalog.snapshot()), ([None; 2], before));
		catalog.mutate(add_video, ms(60_000)).unwrap();
	}
}

/// A container this build only decodes is refused before its rendition is advertised, and the name stays
/// free for a container it can write.
#[kio::test]
async fn a_decode_only_container_publishes_no_rendition() {
	let (broadcast, catalog) = producer();
	let mut config = opus();
	let mut publish = |container| {
		config.container = container;
		let net = broadcast
			.clone()
			.create_track("audio0", catalog.track_info(PRIORITY.audio))
			.unwrap();
		catalog.audio(net, Wire::try_from(&config).unwrap(), config.clone())
	};
	assert!(matches!(
		publish(Container::Cts).err(),
		Some(crate::Error::Moq(moq_net::Error::Stream(
			moq_net::StreamError::NotSupported
		)))
	));
	assert!(listed(&catalog.snapshot()).is_empty());
	let _audio = publish(Container::Raw).unwrap();
	assert_eq!(listed(&catalog.snapshot()), ["audio0"]);
}

#[kio::test]
async fn text_identity_edits_are_refused_without_changing_the_catalog() {
	let (broadcast, catalog) = producer();
	let track = broadcast
		.create_track("captions", catalog.track_info(PRIORITY.text))
		.unwrap();
	let original = TextConfig::new(TextFormat::Vtt);
	let mut text = catalog.text(track, Wire::legacy(Kind::Data), original.clone()).unwrap();
	let mut container = original.clone();
	container.container = Container::Loc;
	for changed in [TextConfig::new(TextFormat::Utf8), container] {
		assert!(text.set(changed.clone()).is_err(), "accepted {changed:?}");
		assert_eq!(catalog.snapshot().text.renditions["captions"], original);
	}
	let mut metadata = original;
	metadata.label = Some("English".to_string());
	text.set(metadata.clone()).unwrap();
	assert_eq!(catalog.snapshot().text.renditions["captions"], metadata);
}

// ---- Failures ----

/// A section the hang track rejects, so the publish fails before the MSF track is reached.
fn oversize(catalog: &mut Catalog<Extra>) {
	let section = "x".repeat(MAX_BYTES + 1);
	catalog.ext.set("big", section.into()).unwrap();
}

fn too_large<T>(result: crate::Result<T>) -> bool {
	matches!(result, Err(crate::Error::Hang(hang::Error::TooLarge(MAX_BYTES))))
}

/// A publish nobody can return the error for drops both catalog tracks at once, while the importers'
/// clones still live, so readers end instead of waiting on a stale catalog, one opened afterwards too.
#[kio::test]
async fn a_dropped_failed_edit_drops_every_catalog_track() {
	let waiter = kio::Waiter::noop();
	let (_broadcast, mut catalog) = extensible();
	let mut copy = catalog.clone();
	let mut hang = catalog.tracks().hang.consume().ordered();
	let mut msf = catalog.tracks().msf_track.subscribe(None).ordered();
	oversize(&mut catalog.modify(catalog.next_timestamp()).unwrap());
	for reader in [&mut hang, &mut msf] {
		let next = reader.poll_next_group(&waiter);
		assert!(matches!(next, Poll::Ready(Err(moq_net::Error::Dropped))));
	}
	for handle in [&mut catalog, &mut copy] {
		assert!(too_large(handle.modify(handle.next_timestamp())));
		assert!(matches!(handle.consume(), Err(moq_net::Error::Dropped)));
	}
	assert!(too_large(copy.finish()));

	// Unread, the dropped track ended cleanly, yet a later reader still sees the failure.
	let (_broadcast, mut catalog) = extensible();
	oversize(&mut catalog.modify(catalog.next_timestamp()).unwrap());
	assert!(matches!(catalog.consume(), Err(moq_net::Error::Dropped)));
}

/// A failed commit returns its error, so the tracks stay usable once the catalog fits again. The retry
/// publishes MSF though its catalog is the one the failure had rendered.
#[kio::test]
async fn a_failed_commit_leaves_the_catalog_open() {
	let (_broadcast, mut catalog) = producer();
	let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
	add_video(&mut guard);
	// Metadata only hang carries.
	let mut binary = hang::catalog::BinaryConfig::new(hang::catalog::Mode::Snapshot);
	binary.mime = Some("x".repeat(MAX_BYTES + 1));
	guard.binary.insert("blob", binary).unwrap();
	assert!(too_large(guard.commit()));
	assert_eq!(msf_sent(&catalog), None);

	edit(&mut catalog, |c| drop(c.binary.tracks.remove("blob"))).unwrap();
	assert_eq!((sent(&catalog), msf_sent(&catalog)), (Some(0), Some(0)));
	assert_eq!(msf_wire(&catalog).tracks[0].name, "video0");
	catalog.finish().unwrap();
}

/// A waker that, like a reader polled inline, reaches the catalog through a clone when woken, recording
/// whether the catalog lock was free so a regression fails instead of deadlocking.
struct Reentrant {
	catalog: Producer<Extra>,
	woken: Mutex<Vec<bool>>,
}

impl std::task::Wake for Reentrant {
	fn wake(self: Arc<Self>) {
		let free = self.catalog.current.try_lock().is_ok();
		if free {
			self.catalog.snapshot();
			// Refused once failed; it must only not block.
			let _ = self.catalog.consume();
		}
		// Not `unwrap`: a panic in a wake running from a destructor would abort the test.
		self.woken.lock().unwrap_or_else(|p| p.into_inner()).push(free);
	}
}

/// The failure dropping the catalog tracks wakes their readers only after the guard unlocks, so a reader
/// woken inline can reach the catalog through a clone. So does a buffered initial publish that fails when
/// its last reservation resolves.
#[kio::test]
async fn a_failed_publish_wakes_readers_after_unlocking() {
	for buffered in [false, true] {
		let (_broadcast, mut catalog) = extensible();
		let wake = Arc::new(Reentrant {
			catalog: catalog.clone(),
			woken: Mutex::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(wake.clone()));
		let mut reader = catalog.consume().unwrap();
		assert!(reader.poll_next(&waiter).is_pending());

		let reserved = buffered.then(|| catalog.reserve());
		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		add_video(&mut guard);
		oversize(&mut guard);
		// Dropped, since a commit would refuse the edit.
		drop(guard);
		assert_eq!(wake.woken.lock().unwrap().is_empty(), buffered);
		drop(reserved);
		let woken = wake.woken.lock().unwrap();
		assert!(!woken.is_empty() && woken.iter().all(|free| *free), "{woken:?}");
		let next = reader.poll_next(&waiter);
		assert!(matches!(
			next,
			Poll::Ready(Err(crate::Error::Moq(moq_net::Error::Dropped)))
		));
	}
}

/// An open guard holds back only its own publish's wakes: one the caller's edit causes elsewhere lands at
/// once, so a caller waiting on its acknowledgement doesn't stall. A reader opened through a clone
/// meanwhile needs no lock, and sees the edit.
#[kio::test]
async fn an_open_guard_holds_back_only_its_own_publish() {
	struct Flag(AtomicBool);
	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let (_broadcast, mut catalog) = producer();
	let copy = catalog.clone();
	let other = kio::Shared::new(0u8);
	let flag = Arc::new(Flag(Default::default()));
	let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
	let ready = |value: &kio::Ref<'_, u8>| match **value {
		0 => Poll::Pending,
		_ => Poll::Ready(()),
	};
	assert!(other.poll(&waiter, ready).is_pending());
	let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
	add_audio(&mut guard);
	*other.lock() = 1;
	assert!(flag.0.load(Ordering::SeqCst), "held back by the guard");
	let mut reader = copy.consume().unwrap();
	guard.commit().unwrap();
	let Poll::Ready(Ok(Some(published))) = reader.poll_next(&kio::Waiter::noop()) else {
		panic!("the edit is published");
	};
	assert_eq!(listed(&published.value), ["audio0"]);
}

#[kio::test]
async fn a_batch_publishes_one_catalog_for_multiple_edits() {
	let (_broadcast, mut catalog) = producer();
	let batch = catalog.batch();
	edit(&mut catalog, add_audio).unwrap();
	edit(&mut catalog, add_video).unwrap();
	assert_eq!(sent(&catalog), None, "edits stay staged during the batch");
	drop(batch);
	assert_eq!(sent(&catalog), Some(0));
	assert_eq!(listed(&wire(&catalog)), ["video0", "audio0"]);
}

// ---- Timestamps ----

/// An edit's timestamp stamps both tracks and must advance: one that does not is refused before any edit,
/// leaving the tracks open. The next timestamp lands after the last, though the clock reads earlier, and
/// so does an untimed edit, which stamps under the lock.
#[kio::test]
async fn an_edits_timestamp_stamps_both_tracks_and_advances() {
	let add = |name: &str| {
		let name = name.to_string();
		move |catalog: &mut Catalog| drop(catalog.audio.renditions.insert(name, opus()))
	};
	let (_broadcast, mut catalog) = producer();
	// Ahead of the clock, as a frame a pipeline composes early.
	catalog.mutate(add("a"), ms(60_000)).unwrap();
	assert_eq!(starts(&catalog), stamped(&catalog, 60_000));
	for at in [60_000, 59_000] {
		let refused = catalog.mutate(add("refused"), ms(at));
		assert!(
			matches!(refused, Err(crate::Error::TimestampRewind(_))),
			"{at}: {refused:?}"
		);
		assert_eq!(starts(&catalog), stamped(&catalog, 60_000));
	}
	let after = |starts: [Option<u64>; 2], by| starts.map(|start| Some(start.unwrap() + by));
	edit(&mut catalog, add("b")).unwrap();
	assert_eq!(starts(&catalog), after(stamped(&catalog, 60_000), 1));
	catalog.mutate(add("c"), None).unwrap();
	assert_eq!(starts(&catalog), after(stamped(&catalog, 60_000), 2));
	catalog.mutate(add("d"), ms(90_000)).unwrap();
	assert_eq!(starts(&catalog), stamped(&catalog, 90_000));
	assert_eq!(listed(&catalog.snapshot()), ["a", "b", "c", "d"]);
}

/// A staged stamp is the floor for the next, and stamps whatever opens the gate: the last reservation
/// resolving, or an edit no caller times that lists the first track.
#[kio::test]
async fn a_staged_timestamp_stamps_the_initial_publish() {
	let (_broadcast, mut catalog) = producer();
	let reserved = catalog.reserve();
	catalog.mutate(add_audio, ms(60_000)).unwrap();
	assert_eq!(starts(&catalog), [None; 2], "published before the reservation resolved");
	let refused = catalog.mutate(add_video, ms(59_000));
	assert!(matches!(refused, Err(crate::Error::TimestampRewind(_))), "{refused:?}");
	edit(&mut catalog, add_video).unwrap();
	drop(reserved);
	assert_eq!(
		starts(&catalog),
		stamped(&catalog, 60_000).map(|start| Some(start.unwrap() + 1))
	);

	let (_broadcast, mut catalog) = producer();
	drop(catalog.reserve());
	let mut disabled = opus();
	disabled.enabled = false;
	let disable = |catalog: &mut Catalog| drop(catalog.audio.renditions.insert("a".into(), disabled));
	catalog.mutate(disable, ms(60_000)).unwrap();
	assert_eq!(
		starts(&catalog),
		[None; 2],
		"published before the catalog listed a track"
	);
	let mut guard = catalog.edit().unwrap();
	add_audio(&mut guard);
	guard.commit().unwrap();
	assert_eq!(starts(&catalog), stamped(&catalog, 60_000));
}

/// An importer's first frame re-bases the clock after a change was staged: the staged stamp moves with it,
/// to the same moment on the clock the media runs on, or PTS zero, the earliest that clock can name. The
/// anchor may come from a thread outside the runtime: the stamp moves by the clocks' own readings.
#[tokio::test(start_paused = true)]
async fn a_staged_timestamp_moves_with_the_clock_an_importer_anchors() {
	for (first, waited, elsewhere) in [(1_400, 0, false), (0, 2, false), (1_400, 0, true)] {
		// The runtime's time runs a minute ahead of the host's, more than the fresh clock reads.
		tokio::time::advance(Duration::from_secs(60)).await;
		let (_broadcast, mut catalog) = producer();
		let timebase = catalog.timebase();
		let reserved = catalog.reserve();
		edit(&mut catalog, add_audio).unwrap();
		tokio::time::advance(Duration::from_secs(waited)).await;
		let anchor = move || timebase.anchor(ms(first)).map(drop);
		match elsewhere {
			true => std::thread::spawn(anchor).join().unwrap().unwrap(),
			false => anchor().unwrap(),
		}
		drop(reserved);
		assert_eq!(
			starts(&catalog),
			stamped(&catalog, first),
			"{first} ms, elsewhere {elsewhere}"
		);
	}
}

/// A clock reading between the newest group's start and its latest frame, as one behind media written
/// ahead of it is, would land inside the open group, so it moves past that frame.
#[kio::test]
async fn a_clock_reading_passes_the_newest_groups_latest_frame() {
	let (broadcast, catalog) = producer();
	let mut video = video0(&broadcast, &catalog, &[]);
	let now = catalog.timestamp(None).unwrap().as_millis().unwrap() as u64;
	video.write(frame(ms(now), 1, true)).unwrap();
	video.write(frame(ms(now + 5_000), 1, false)).unwrap();
	let next = video.timestamp(None).unwrap();
	assert!(next > ms(now + 5_000), "{next:?} is inside the group from {now} ms");
	video.write(frame(next, 1, true)).unwrap();
}

// ---- The gate ----

/// The initial catalog waits for every reservation to resolve or drop, so the first a consumer sees is
/// complete (the moq-dev/moq#1979 convergence race). A live rendition gates nothing.
#[kio::test]
async fn the_initial_catalog_waits_for_every_reservation() {
	// Whether the video resolves, or its stream is cancelled before it had a config.
	for resolves in [true, false] {
		let (_broadcast, catalog) = producer();
		let mut consumer = reader(&catalog);
		let reserved = catalog.reserve();
		let mut audio = reserved.init::<AudioConfig>("audio0").unwrap();
		let mut video = reserved.init::<VideoConfig>("video0").unwrap();
		drop(reserved);
		audio.set(opus()).unwrap();
		assert_eq!(next(&mut consumer), None, "published while video is unresolved");
		let expected = match resolves {
			true => {
				video.set(vp8()).unwrap();
				&["video0", "audio0"][..]
			}
			false => {
				drop(video);
				&["audio0"]
			}
		};
		assert_eq!(listed(&next(&mut consumer).unwrap()), expected);
		assert_eq!(next(&mut consumer), None);
	}

	// A deferred importer holds a reservation until it can resolve, as a TS stream whose AAC config comes
	// late does, and an eager one's change waits for it.
	let (_broadcast, catalog) = producer();
	let mut consumer = reader(&catalog);
	let deferred = catalog.reserve();
	let mut eager = catalog.reserve().init::<AudioConfig>("audio0").unwrap();
	eager.set(opus()).unwrap();
	assert_eq!(next(&mut consumer), None);
	let mut late = deferred.init::<AudioConfig>("audio1").unwrap();
	drop(deferred);
	assert_eq!(next(&mut consumer), None);
	late.set(opus()).unwrap();
	assert_eq!(listed(&next(&mut consumer).unwrap()), ["audio0", "audio1"]);
	assert_eq!(next(&mut consumer), None);

	let (_broadcast, catalog) = producer();
	let mut consumer = reader(&catalog);
	let _unresolved = catalog.rendition::<VideoConfig>("video0").unwrap();
	assert!(catalog.rendition::<VideoConfig>("video0").is_err(), "it owns its name");
	let mut audio = catalog.rendition::<AudioConfig>("audio0").unwrap();
	audio.set(opus()).unwrap();
	assert_eq!(listed(&next(&mut consumer).unwrap()), ["audio0"]);
}

/// Nor does it go out before it lists a track: metadata, a clock placed ahead of the input, a rendition
/// holding its name with no config yet, and a disabled one that promises no frames all wait for one.
#[kio::test]
async fn the_initial_catalog_waits_for_a_track() {
	let (broadcast, mut catalog) = extensible();
	let mut consumer = reader(&catalog);
	let wall = kio::clock::Wall::now() - Duration::from_secs(2);
	catalog.timebase().place(Timestamp::ZERO, wall).unwrap();
	let net = broadcast
		.create_track("audio0", catalog.track_info(PRIORITY.audio))
		.unwrap();
	let mut audio = catalog.audio(net, Wire::legacy(Kind::Audio), None).unwrap();
	let reserved = catalog.reserve();
	let section = |rate: u64| serde_json::json!({"programs": [1], "muxRate": rate});
	catalog
		.modify(catalog.next_timestamp())
		.unwrap()
		.set_section("mpegts", section(1))
		.unwrap();
	drop(reserved);
	assert_eq!(next(&mut consumer), None);
	catalog
		.modify(catalog.next_timestamp())
		.unwrap()
		.set_section("mpegts", section(2))
		.unwrap();
	assert_eq!(next(&mut consumer), None);
	let mut config = opus();
	config.enabled = false;
	audio.set(config.clone()).unwrap();
	assert_eq!(next(&mut consumer), None);
	config.enabled = true;
	audio.set(config).unwrap();
	let published = next(&mut consumer).unwrap();
	assert_eq!(listed(&published), ["audio0"]);
	assert_eq!(published.ext.get("mpegts"), Some(&section(2)));
	assert_eq!(published.sync.clock, catalog.clock().wall());
	assert_eq!(catalog.clock().reading(wall).unwrap(), 0);

	// Removing a section republishes without it, and removing an absent one publishes nothing.
	for (removed, left) in [(Some(section(2)), Some(None)), (None, None)] {
		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		assert_eq!(guard.remove_section("mpegts"), removed);
		drop(guard);
		let published = next(&mut consumer);
		assert_eq!(published.map(|catalog| catalog.ext.get("mpegts").cloned()), left);
	}
}

// ---- The join interval ----

fn seeded(interval: u64) -> Config {
	let mut catalog = Catalog::<()>::default();
	catalog.sync.interval = secs(interval);
	Config::default().with_catalog(catalog)
}

/// Write `secs` of media to both tracks: audio a group every 20 ms, video a group every 2 s, with frame
/// sizes and spacing varying as a live encoder's do.
fn play(audio: &mut Media<AudioConfig>, video: &mut Media<VideoConfig>, secs: u64) {
	for tick in 0..secs * 50 {
		let (at, size) = (ms(tick * 20), tick as usize);
		audio.write(frame(at, 100 + (size % 7) * 40, true)).unwrap();
		// A stalled encoder now and then: a frame late and twice as large.
		if tick % 2 == 0 && tick % 37 != 1 {
			let frame = frame(at, 2_000 + (size % 11) * 900, tick % 100 == 0);
			video.write(frame).unwrap();
		}
	}
}

/// Audio hinting 100 ms and video hinting 2 s, or none, declare the longest once the set is known: in the
/// first catalog when an outer reservation bounds a hinted batch, else once a window has measured it, so a
/// short hint opening the gate alone never locks the interval.
#[kio::test]
async fn the_interval_is_the_longest_of_the_set() {
	enum Gate {
		/// An outer reservation held over both.
		Batch,
		/// None, so each opens the gate on its own.
		None,
		/// One released, with a clone of it, before anything was reserved under it.
		Empty,
	}
	for (case, gate, hint, first, republished) in [
		("a hinted batch", Gate::Batch, secs(2), secs(2), 0),
		("a batch with an unhinted track", Gate::Batch, None, None, 1),
		("one at a time", Gate::None, secs(2), None, 2),
		("after an empty reservation", Gate::Empty, secs(2), None, 2),
	] {
		let (broadcast, catalog) = producer();
		let outer = match gate {
			Gate::Batch => Some(catalog.reserve()),
			Gate::None => None,
			Gate::Empty => {
				let outer = catalog.reserve();
				drop(outer.clone());
				drop(outer);
				None
			}
		};
		let mut audio = hinted(&broadcast, &catalog, Some(Duration::from_millis(100)), opus());
		assert_eq!(sent(&catalog).is_none(), outer.is_some(), "{case}: the gate");
		let mut video = hinted(&broadcast, &catalog, hint, vp8());
		drop(outer);
		let opened = wire(&catalog);
		assert_eq!(opened.sync.interval, first, "{case}");
		play(&mut audio, &mut video, 5);
		let last = wire(&catalog);
		assert_eq!(last.sync.interval, secs(2), "{case}");
		assert_eq!(
			sent(&catalog),
			Some(republished),
			"{case}: writes republished the catalog"
		);
		if republished == 0 {
			// However rate and spacing vary, nothing measured is declared.
			assert_eq!((msf_sent(&catalog), last), (Some(0), opened));
		}
	}
}

/// A lone hinted track is the publisher's whole set behind an outer reservation, and may be the first of
/// several without one. A window written while the gate holds declares nothing before the batch does.
#[kio::test]
async fn an_outer_reservation_bounds_the_set() {
	let (broadcast, catalog) = producer();
	let gate = catalog.reserve();
	let _video = hinted(&broadcast, &catalog, secs(2), vp8());
	assert_eq!(sent(&catalog), None, "the gate holds the catalog");
	drop(gate);
	assert_eq!((sent(&catalog), wire(&catalog).sync.interval), (Some(0), secs(2)));

	let (broadcast, catalog) = producer();
	let _video = hinted(&broadcast, &catalog, secs(2), vp8());
	assert_eq!((sent(&catalog), wire(&catalog).sync.interval), (Some(0), None));

	let (broadcast, catalog) = producer();
	let gate = catalog.reserve();
	let mut audio = hinted(&broadcast, &catalog, Some(Duration::from_millis(100)), opus());
	for tick in 0..100 {
		audio.write(frame(ms(tick * 20), 4, true)).unwrap();
	}
	assert_eq!(catalog.declared_interval(), None, "the gate holds the declaration");
	let _video = hinted(&broadcast, &catalog, secs(2), vp8());
	drop(gate);
	assert_eq!((sent(&catalog), wire(&catalog).sync.interval), (Some(0), secs(2)));
}

#[kio::test]
async fn a_short_explicit_interval_is_raised_by_a_known_gop() {
	let (broadcast, catalog) = configured(seeded(2));
	let gate = catalog.reserve();
	let _audio = hinted(&broadcast, &catalog, secs(1), opus());
	let _video = hinted(&broadcast, &catalog, secs(3), vp8());
	drop(gate);
	assert_eq!(wire(&catalog).sync.interval, secs(3));
}

#[kio::test]
async fn a_lone_hinted_track_is_included_when_raising_an_explicit_interval() {
	let (broadcast, catalog) = configured(seeded(2));
	let _video = hinted(&broadcast, &catalog, secs(3), vp8());
	assert_eq!(wire(&catalog).sync.interval, secs(3));
}

#[kio::test]
async fn a_late_explicit_interval_is_raised_by_a_known_gop() {
	let (broadcast, mut catalog) = producer();
	let _video = hinted(&broadcast, &catalog, secs(3), vp8());
	assert_eq!(wire(&catalog).sync.interval, None);
	edit(&mut catalog, |catalog| catalog.sync.interval = secs(2)).unwrap();
	assert_eq!(wire(&catalog).sync.interval, secs(3));
}

#[kio::test]
async fn a_measured_group_before_the_first_publish_raises_an_explicit_interval() {
	let (broadcast, catalog) = configured(seeded(1));
	let gate = catalog.reserve();
	let mut video = hinted(&broadcast, &catalog, None, vp8());
	for start in [0, 2_000, 4_000] {
		video.write(frame(ms(start), 8, true)).unwrap();
	}
	drop(gate);
	assert_eq!(wire(&catalog).sync.interval, secs(2));
}

#[kio::test]
async fn a_measured_group_raises_a_short_hint_before_the_first_publish() {
	let (broadcast, catalog) = producer();
	let gate = catalog.reserve();
	let mut video = hinted(&broadcast, &catalog, secs(2), vp8());
	for start in [0, 3_000, 6_000] {
		video.write(frame(ms(start), 8, true)).unwrap();
	}
	drop(gate);
	assert_eq!(wire(&catalog).sync.interval, secs(3));
}

#[kio::test]
async fn a_longer_explicit_interval_stands_and_is_fixed_after_publish() {
	let (broadcast, catalog) = configured(seeded(4));
	let mut video = hinted(&broadcast, &catalog, secs(2), vp8());
	assert_eq!(wire(&catalog).sync.interval, secs(4));
	video.write(frame(ms(0), 8, true)).unwrap();
	video.write(frame(ms(5_000), 8, true)).unwrap();
	assert_eq!(wire(&catalog).sync.interval, secs(4));
}

/// An initial publish refused at the gate opening forgets the interval it declared, so the corrected
/// publish declares it again.
#[kio::test]
async fn a_refused_opening_declares_again() {
	let (_broadcast, mut catalog) = producer();
	let reservation = catalog.reserve();
	let _audio = catalog.join(Some(Duration::from_millis(100)));
	let _video = catalog.join(secs(2));
	drop(reservation);
	let refused = edit(&mut catalog, |catalog| {
		catalog.video.renditions.insert("main".to_string(), vp8());
		catalog.audio.renditions.insert("main".to_string(), opus());
	});
	assert!(refused.is_err(), "a cross-kind duplicate ID is refused");
	assert_eq!(
		(catalog.snapshot().sync.interval, catalog.declared_interval()),
		(None, None)
	);
	edit(&mut catalog, add_video).unwrap();
	assert_eq!((sent(&catalog), wire(&catalog).sync.interval), (Some(0), secs(2)));
	assert_eq!(catalog.declared_interval(), secs(2));
}

/// The interval is measured over a second or a group, whichever is longer, then declared and never
/// changed. A hint is declared in place of what was measured, and an interval the publisher seeded stands.
#[kio::test]
async fn a_window_declares_the_interval_once() {
	for (case, hint, seeded, groups, expected) in [
		("still measuring", None, None, &[0, 2_000][..], None),
		("measured", None, None, &[0, 2_000, 4_000], Some(2_000)),
		(
			"a later group overruns",
			None,
			None,
			&[0, 2_000, 4_000, 9_000, 10_000],
			Some(2_000),
		),
		("a hint, not yet", secs(4), None, &[0, 1_000], None),
		("hinted", secs(4), None, &[0, 1_000, 2_000], Some(4_000)),
		("seeded", None, secs(6), &[0, 2_000, 4_000], Some(6_000)),
	] {
		let mut seed = Catalog::<()>::default();
		seed.sync.interval = seeded;
		let (broadcast, catalog) = configured(Config::default().with_catalog(seed));
		// A text track groups only when it has something to say, so it never holds the interval back.
		let net = broadcast
			.create_track("text0", catalog.track_info(PRIORITY.text))
			.unwrap();
		let _text = catalog.text(net, Wire::legacy(Kind::Data), TextConfig::new(TextFormat::Vtt));
		let mut video = hinted(&broadcast, &catalog, hint, vp8());
		for start in groups {
			video.write(frame(ms(*start), 8, true)).unwrap();
		}
		assert_eq!(
			catalog.snapshot().sync.interval,
			expected.map(Duration::from_millis),
			"{case}"
		);
	}

	// One that finishes before its first window closes declares what it saw, so a short publication is
	// still HLS-renderable.
	let (broadcast, catalog) = producer();
	let video = video0(&broadcast, &catalog, &[0, 500]);
	assert_eq!(catalog.snapshot().sync.interval, None);
	let _finished = video.finish().unwrap();
	assert_eq!(catalog.snapshot().sync.interval, Some(Duration::from_millis(500)));
}

// ---- The clock ----

#[kio::test]
async fn sibling_broadcasts_share_a_clock_and_capture_time() {
	let captured = kio::clock::now();
	let wall = moq_net::clock::EPOCH + Duration::from_millis(60_000);
	let clock = crate::Clock::at(captured, wall).unwrap();
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let front = origin
		.route("robot/front.hang", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let rear = origin
		.route("robot/rear.hang", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let catalogs = [
		Producer::new(
			&mut front.broadcast().clone(),
			Config::default().with_clock(clock.clone()),
		)
		.unwrap(),
		Producer::new(
			&mut rear.broadcast().clone(),
			Config::default().with_clock(clock.clone()),
		)
		.unwrap(),
	];
	let mut broadcasts = [front, rear];
	for (catalog, broadcast) in catalogs.iter().zip(&mut broadcasts) {
		assert_eq!(catalog.snapshot().sync.clock, clock.wall());
		let timestamp = catalog.clock().capture(captured).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", catalog.track_info(PRIORITY.video))
			.unwrap();
		let mut video = catalog.video(track, Wire::legacy(Kind::Video), vp8()).unwrap();
		let mut consumer = video.consume();
		video.write(frame(timestamp, 8, true)).unwrap();
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(mut group))) = consumer.poll_recv_group(&waiter) else {
			panic!("captured group is published");
		};
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("captured frame is published");
		};
		let timestamp = frame.timestamp;
		assert_eq!(catalog.clock().wall_clock(timestamp).unwrap(), wall);
		assert_eq!(
			catalog.snapshot().sync.clock.unwrap().wall_clock(timestamp).unwrap(),
			wall
		);
	}
}

/// A broadcast built under one clock and written from others, a paused runtime a minute behind
/// it and a plain thread on the host's, stamps every track on the clock it was built under, so
/// none of them goes back: media and both catalogs.
#[test]
fn a_broadcast_written_from_two_clock_contexts_never_rewinds() {
	use hang::catalog::{JsonConfig, Mode};
	let paused = || {
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.start_paused(true)
			.build()
			.unwrap()
	};
	let (home, away) = (paused(), paused());
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let (mut catalog, mut video, readers) = home.block_on(async {
		tokio::time::advance(Duration::from_secs(60)).await;
		let catalog = Producer::new(
			&mut broadcast,
			Config::default().with_max_age(Duration::from_secs(3600)),
		)
		.unwrap();
		let video = video0(&broadcast, &catalog, &[]);
		let consumer = broadcast.consume();
		let mut readers = Vec::new();
		for name in [hang::Catalog::DEFAULT_NAME, moq_msf::DEFAULT_NAME, "video0"] {
			let all = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
			let track = consumer.track(name).unwrap().subscribe(all).await.unwrap();
			readers.push((name, track.ordered()));
		}
		(catalog, video, readers)
	});

	// One keyframe group, and one catalog change, so one hang catalog group.
	let write = |catalog: &mut Producer, video: &mut crate::container::Producer<_, VideoConfig>, n: u64| {
		let timestamp = catalog.timestamp(None).unwrap();
		video.write(frame(timestamp, 8, true)).unwrap();
		catalog
			.mutate(
				|catalog| {
					catalog
						.json
						.tracks
						.insert(format!("json{n}"), JsonConfig::new(Mode::Snapshot));
				},
				catalog.next_timestamp(),
			)
			.unwrap();
	};
	for n in 0..4 {
		// Only the clock the broadcast was built under moves it.
		home.block_on(tokio::time::advance(Duration::from_secs(4)));
		match n % 2 {
			0 => away.block_on(async { write(&mut catalog, &mut video, n) }),
			_ => std::thread::scope(|scope| {
				scope.spawn(|| write(&mut catalog, &mut video, n));
			}),
		}
	}
	away.block_on(async {
		let _finished = video.finish().unwrap();
		catalog.finish().unwrap();
	});

	home.block_on(async {
		for (name, mut track) in readers {
			let (mut stamps, mut starts) = (Vec::new(), Vec::<u128>::new());
			while let Some(mut group) = track.next_group().await.unwrap() {
				let first = stamps.len();
				while let Some(frame) = group.read_frame().await.unwrap() {
					stamps.push(frame.timestamp.as_micros().unwrap());
				}
				starts.extend(stamps.get(first).copied());
			}
			assert!(stamps.is_sorted(), "{name} went back: {stamps:?}");
			// The clock read ten seconds when built, and only `home` advanced it, to 26.
			let timeline = 10_000_000..=26_000_000;
			assert!(
				stamps.iter().all(|stamp| timeline.contains(stamp)),
				"{name}: {stamps:?}"
			);
			if name == "video0" {
				assert_eq!(starts, [14, 18, 22, 26].map(|secs| secs * 1_000_000), "{name}");
			}
		}
	});
}

/// How far `pts` lands from `clock`'s reading now, which is zero for a frame live on arrival.
fn lateness(clock: &crate::Clock, pts: Timestamp) -> Duration {
	let now = clock.now().as_micros().unwrap();
	Duration::from_micros(now.abs_diff(pts.as_micros().unwrap()) as u64)
}

/// A `with_clock` catalog is fixed from the start: even the first importer shifts onto it,
/// landing at the clock's reading on arrival, and the advertised mapping never moves.
#[kio::test]
async fn with_clock_shifts_the_first_importer() {
	kio::clock::sleep(Duration::from_secs(5)).await;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let wall = moq_net::clock::EPOCH + Duration::from_millis(60_000);
	let start = kio::clock::now().saturating_sub(Duration::from_secs(5));
	let config = Config::default().with_clock(crate::Clock::at(start, wall).expect("a representable wall"));
	let catalog = Producer::new(&mut broadcast, config).unwrap();

	let advertised = Some(Timestamp::from_micros(60_000_000).unwrap());
	assert_eq!(catalog.snapshot().sync.clock.map(|clock| clock.wall()), advertised);

	// The stream starts an hour in; the clock reads five seconds.
	let first = Timestamp::from_micros(3_600_000_000).unwrap();
	let shifted = catalog.timebase().shift(first).unwrap();
	assert!(
		lateness(&catalog.clock(), shifted) < Duration::from_secs(1),
		"{shifted:?}"
	);
	assert_eq!(catalog.snapshot().sync.clock.map(|clock| clock.wall()), advertised);
}

/// The first timebase to anchor on a clock nothing fixed places it, keeping its timestamps
/// verbatim; its clones share that, while another timebase offsets onto the placed clock.
#[kio::test]
async fn the_first_input_places_the_clock() {
	let (_broadcast, catalog) = producer();
	let timebase = catalog.timebase();

	let first = Timestamp::from_micros(3_600_000_000).unwrap();
	assert_eq!(
		timebase.clone().shift(first).unwrap(),
		first,
		"the first timebase stays verbatim"
	);
	let clock = catalog.clock();
	assert_eq!(catalog.snapshot().sync.clock, clock.wall(), "the anchor is advertised");
	let actual = clock.wall_clock(first).unwrap();
	let now = kio::clock::wall();
	let drift = actual.max(now).saturating_duration_since(actual.min(now));
	assert!(drift < Duration::from_secs(1), "the first timestamp is live on arrival");

	// Its clones keep the offset, whatever they see first.
	let later = Timestamp::from_micros(3_601_000_000).unwrap();
	assert_eq!(timebase.shift(later).unwrap(), later);

	// A separate timebase starting at zero lands at now, and the clock stays.
	let other = catalog.timebase().shift(Timestamp::from_micros(0).unwrap()).unwrap();
	assert!(lateness(&clock, other) < Duration::from_secs(1), "{other:?}");
	assert_eq!(
		catalog.clock().wall(),
		clock.wall(),
		"a second timebase never moves the clock"
	);
}

/// Taking the clock fixes it, so a copy handed to a capture never goes stale.
#[kio::test]
async fn taking_the_clock_fixes_it() {
	let (_broadcast, catalog) = producer();
	let clock = catalog.clock();

	let shifted = catalog
		.timebase()
		.shift(Timestamp::from_micros(3_600_000_000).unwrap())
		.unwrap();
	assert_eq!(catalog.clock().wall(), clock.wall());
	assert!(lateness(&clock, shifted) < Duration::from_secs(1), "{shifted:?}");
}

/// The first publish fixes the clock too: a snapshot on the wire is a mapping a reader may have
/// copied. A stream at PTS zero would otherwise step it back ten seconds.
#[kio::test]
async fn the_first_publish_fixes_the_clock() {
	let (_broadcast, mut catalog) = producer();
	catalog
		.mutate(
			|c| {
				c.audio
					.renditions
					.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
			},
			catalog.next_timestamp(),
		)
		.unwrap();
	let published = catalog.snapshot().sync.clock;

	let shifted = catalog.timebase().shift(Timestamp::from_micros(0).unwrap()).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, published);
	assert!(
		shifted.as_micros().unwrap() >= 10_000_000,
		"{shifted:?} lands at the clock's reading"
	);
}

/// A timebase that knows when its timestamps happened places them there, on a clock it places
/// or one already fixed alike, so two importers of one stream publish identical timestamps.
#[kio::test]
async fn a_placed_input_lands_where_it_says() {
	let wall = kio::clock::Wall::now() - Duration::from_secs(2);
	let pts = Timestamp::from_micros(100_000_000).unwrap();
	let later = Timestamp::from_micros(101_000_000).unwrap();

	let (_broadcast, catalog) = producer();
	let timebase = catalog.timebase();
	timebase.place(pts, wall).unwrap();
	assert_eq!(
		timebase.shift(later).unwrap(),
		later,
		"it placed the clock, so it stays verbatim"
	);
	let placed = catalog.clock();
	assert_eq!(placed.reading(wall).unwrap(), pts.as_micros().unwrap() as i128);

	// Placed again on the now fixed clock, the same mapping shifts by nothing.
	let again = catalog.timebase();
	again.place(pts, wall).unwrap();
	assert_eq!(again.shift(later).unwrap(), later);
	assert_eq!(catalog.clock().wall(), placed.wall());

	// A timebase that already anchored keeps its offset.
	assert!(matches!(
		timebase.place(pts, wall),
		Err(crate::Error::UnmappableTimestamp(_))
	));
}

/// Step the simulated host wall clock to a day past the moq epoch, returning a `sync.clock` an
/// hour before it in `scale` units.
fn an_hour_ago(scale: moq_net::Timescale) -> hang::catalog::Clock {
	let now = Duration::from_secs(86_400);
	kio::clock::sim::step_wall(moq_net::clock::EPOCH + now);
	let zero = Timestamp::from_secs(now.as_secs() - 3600).unwrap();
	hang::catalog::Clock::new(zero.convert(scale).unwrap()).unwrap()
}

/// A derivative writes its input's mapping through `modify()` without re-basing the capture clock.
#[kio::test]
async fn a_root_clock_written_before_the_clock_is_fixed_keeps_capture_clock() {
	let input = an_hour_ago(moq_net::Timescale::MICRO);
	let (_broadcast, mut catalog) = producer();
	// The catalog edit remains on the producer's local capture timeline.
	let at = Timestamp::from_secs(3_590).unwrap();
	catalog.mutate(|c| c.sync.clock = Some(input), at).unwrap();
	assert_eq!(starts(&catalog), stamped(&catalog, 3_590_000));

	assert_eq!(catalog.snapshot().sync.clock, Some(input), "advertised unchanged");
	let clock = catalog.clock();
	assert_ne!(clock.wall(), Some(input));

	// The simulated host wall clock moves with time, as a real one does.
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert_eq!(
		catalog.timestamp(None).unwrap(),
		Timestamp::from_micros(13_000_000).unwrap()
	);

	// Re-applying the same mapping once fixed changes nothing.
	edit(&mut catalog, |c| c.sync.clock = Some(input)).unwrap();
	assert_eq!(catalog.clock(), clock);
}

/// A seeded `sync.clock` is retained independently from the producer's capture clock.
#[kio::test]
async fn a_seeded_root_clock_is_informal_metadata() {
	let input = an_hour_ago(moq_net::Timescale::MICRO);
	let mut seed = Catalog::<()>::default();
	seed.sync.clock = Some(input);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = Producer::new(&mut broadcast, Config::default().with_catalog(seed.clone())).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, Some(input));
	assert_ne!(catalog.clock().wall(), Some(input));

	// The same mapping from `with_clock` agrees in any units, without reading the host's wall
	// clock, which may be unset.
	let zero = moq_net::clock::EPOCH + Duration::from_micros(input.wall().as_micros().unwrap() as u64);
	let fixed = crate::Clock::at(kio::clock::now(), zero).unwrap();
	seed.sync.clock = Some(an_hour_ago(moq_net::Timescale::MILLI));
	kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(86_400));
	let config = Config::default().with_catalog(seed.clone()).with_clock(fixed.clone());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = Producer::new(&mut broadcast, config).unwrap();
	assert_eq!(catalog.clock(), fixed);
	edit(&mut catalog, |c| c.sync.clock = seed.sync.clock).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, seed.sync.clock);

	// A different metadata value is accepted before any catalog track exists.
	let other = crate::Clock::at(kio::clock::now(), zero + Duration::from_secs(1)).unwrap();
	let metadata = seed.sync.clock;
	let config = Config::default().with_catalog(seed).with_clock(other);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = Producer::new(&mut broadcast, config).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, metadata);
}

/// Catalog metadata keeps the source's original timescale and does not move the capture clock.
#[kio::test]
async fn a_millisecond_root_clock_converts() {
	let input = an_hour_ago(moq_net::Timescale::MILLI);
	let (_broadcast, mut catalog) = producer();
	edit(&mut catalog, |c| c.sync.clock = Some(input)).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, Some(input));
	assert_ne!(catalog.clock().wall(), Some(input));

	// The millisecond spelling of the fixed mapping is no change.
	edit(&mut catalog, |c| c.sync.clock = Some(input)).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, Some(input));
}

/// Any structurally valid root `clock` is accepted as informal metadata, including an inexact
/// timescale and a PTS zero ahead of the host.
#[kio::test]
async fn an_informal_root_clock_is_accepted() {
	let (_broadcast, mut catalog) = producer();
	let own = catalog.current_clock();
	let accepted = |catalog: &mut Producer, clock: Option<hang::catalog::Clock>| {
		edit(catalog, |c| c.sync.clock = clock).unwrap();
		assert_eq!(catalog.snapshot().sync.clock, clock);
		assert_eq!(catalog.current_clock(), own);
	};

	// One 90 kHz tick is no whole microsecond.
	let inexact = an_hour_ago(moq_net::Timescale::MICRO)
		.wall()
		.convert(moq_net::Timescale::new(90_000).unwrap());
	let inexact = Timestamp::new(inexact.unwrap().value() + 1, moq_net::Timescale::new(90_000).unwrap());
	accepted(&mut catalog, Some(hang::catalog::Clock::new(inexact.unwrap()).unwrap()));

	// PTS zero a minute after this host's now.
	let future = an_hour_ago(moq_net::Timescale::SECOND).wall().value() + 3660;
	let future = hang::catalog::Clock::new(Timestamp::from_secs(future).unwrap()).unwrap();
	accepted(&mut catalog, Some(future));

	// A change once the clock is handed out, clearing it included.
	let taken = catalog.clock();
	accepted(&mut catalog, Some(an_hour_ago(moq_net::Timescale::MICRO)));
	accepted(&mut catalog, None);
	assert_eq!(catalog.clock(), taken);
}

/// A derivative of a source with no `sync.clock` clears the producer's host wall clock before
/// anything fixes it, and advertises none, on the same timeline. Once fixed, a mapping is refused.
#[kio::test]
async fn a_cleared_root_clock_before_the_clock_is_fixed_advertises_none() {
	let _ = an_hour_ago(moq_net::Timescale::MICRO);
	let (_broadcast, mut catalog) = producer();
	assert!(catalog.snapshot().sync.clock.is_some());
	let before = catalog.current_clock();

	edit(&mut catalog, |c| c.sync.clock = None).unwrap();
	assert_eq!(catalog.snapshot().sync.clock, None, "no wall is invented");
	let clock = catalog.clock();
	assert!(clock.wall().is_some());
	assert_eq!(clock, before, "the timeline is unchanged");

	// Clearing it again is no change; metadata can be restored without moving the clock.
	edit(&mut catalog, |c| c.sync.clock = None).unwrap();
	edit(&mut catalog, |c| {
		c.sync.clock = Some(an_hour_ago(moq_net::Timescale::MICRO))
	})
	.unwrap();
}

/// A host whose wall clock reads before 2020 (booted before NTP sync) publishes its media on the
/// monotonic timeline with no root `clock`, rather than advertise a false one. Placing a source's
/// wall time is refused, whether it would place the clock or offset onto it.
#[kio::test]
async fn an_unset_host_clock_publishes_without_a_wall() {
	kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(86_400));
	let (broadcast, catalog) = producer();
	assert_eq!(catalog.snapshot().sync.clock, None);

	let wall = moq_net::clock::EPOCH;
	let pts = Timestamp::from_micros(1_000_000).unwrap();
	assert!(matches!(
		catalog.timebase().place(pts, wall),
		Err(crate::Error::UnmappableTimestamp(_))
	));

	let net = broadcast
		.create_track("video0", catalog.track_info(PRIORITY.video))
		.unwrap();
	let mut video = catalog.video(net, Wire::legacy(Kind::Video), vp8()).unwrap();
	let mut subscriber = video.consume();
	let timestamp = catalog.timestamp(None).unwrap();
	video.write(frame(timestamp, 8, true)).unwrap();

	let snapshot = catalog.snapshot();
	assert!(snapshot.video.renditions.contains_key("video0"));
	assert_eq!(snapshot.sync.clock, None, "publishing never invents a wall");
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the frame's group is published");
	};
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("the frame is published");
	};
	assert_eq!(frame.timestamp, timestamp);

	// The catalog clock is fixed now, and has no wall to offset a placement onto.
	assert!(matches!(
		catalog.timebase().place(pts, wall),
		Err(crate::Error::UnmappableTimestamp(_))
	));
}

/// MSF can't say where a track stops being played, so one cut short of what it wrote, or still
/// written, isn't listed.
#[test]
fn msf_lists_a_window_only_once_it_covers_the_track() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer();
	let names = || {
		(msf_wire(&catalog).tracks.into_iter())
			.map(|track| track.name)
			.collect::<Vec<_>>()
	};
	let track = |name: &str, end: Option<u64>| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let mut config = opus();
		config.end = end;
		let mut track = (catalog.reserve())
			.audio(
				broadcast.create_track(name, info).unwrap(),
				Wire::legacy(Kind::Audio),
				config,
			)
			.unwrap();
		track
			.write(Frame {
				timestamp: ms(0),
				duration: Some(ms(20)),
				decode: None,
				payload: Bytes::from_static(b"frame"),
				keyframe: true,
			})
			.unwrap();
		track
	};
	let whole = track("whole", None);
	assert_eq!(names(), ["whole"]);
	drop(whole.finish().unwrap());
	assert_eq!(names(), ["whole"]);
	let cut = track("cut", Some(10));
	assert_eq!(names(), ["whole"]);
	drop(cut.finish().unwrap());
	assert_eq!(names(), ["whole"]);
	let covered = track("covered", Some(20));
	assert_eq!(names(), ["whole"]);
	drop(covered.finish().unwrap());
	assert_eq!(names(), ["covered", "whole"]);
}
