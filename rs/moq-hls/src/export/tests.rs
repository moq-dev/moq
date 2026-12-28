#[path = "../../tests/fixtures/avc.rs"]
pub(super) mod avc;
mod catalog_format;
mod coarse;
mod cursor;
mod lineage;
mod metadata;
mod parts;
mod sparse;
mod stalled;
mod window;

use moq_net::frame::Frame;

use super::*;

/// Create a group whose first frame is `frame`, in the legacy hang framing.
fn create_with(track: &moq_net::track::Producer, frame: hang::container::Frame) -> moq_net::group::Producer {
	let mut buf = bytes::BytesMut::new();
	frame.encode(&mut buf).unwrap();
	track.append_group(Frame::new(frame.timestamp, buf.freeze())).unwrap()
}

/// A millisecond track with no publisher max age, so a test's playlist window may span more
/// media than the default max age keeps fresh.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}

type Media<R> = moq_mux::container::Producer<moq_mux::catalog::hang::Wire, R>;

/// The join interval every test catalog declares.
const INTERVAL: Duration = Duration::from_secs(2);

/// An empty catalog declaring a two-second join interval.
fn joined() -> moq_mux::catalog::hang::Catalog {
	let mut catalog = moq_mux::catalog::hang::Catalog::default();
	catalog.sync.interval = Some(INTERVAL);
	catalog
}

/// A catalog config declaring a two-second join interval up front (see [`joined`]).
fn catalog_config() -> moq_mux::catalog::Config {
	moq_mux::catalog::Config::default().with_catalog(joined())
}

/// A catalog on `broadcast` declaring its join interval up front (see [`catalog_config`]).
fn hls_catalog(broadcast: &mut moq_net::broadcast::Producer) -> moq_mux::catalog::Producer {
	moq_mux::catalog::Producer::new(broadcast, catalog_config()).unwrap()
}

/// Publish a video track `name` through `catalog`, which owns its rendition.
fn video(
	catalog: &moq_mux::catalog::Producer,
	broadcast: &moq_net::broadcast::Producer,
	name: &str,
	config: hang::catalog::VideoConfig,
) -> Media<hang::catalog::VideoConfig> {
	let track = broadcast.create_track(name, timed()).unwrap();
	let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data);
	catalog.video(track, container, config).unwrap()
}

/// Publish an audio track `name` through `catalog`, as [`video`] does.
fn audio(
	catalog: &moq_mux::catalog::Producer,
	broadcast: &moq_net::broadcast::Producer,
	name: &str,
	config: hang::catalog::AudioConfig,
) -> Media<hang::catalog::AudioConfig> {
	let track = broadcast.create_track(name, timed()).unwrap();
	let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data);
	catalog.audio(track, container, config).unwrap()
}

fn opus() -> hang::catalog::AudioConfig {
	hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2)
}

fn frame(micros: u64, keyframe: bool) -> moq_mux::container::Frame {
	payload_frame(micros, keyframe, &[0xDE, 0xAD, 0xBE, 0xEF])
}

fn payload_frame(micros: u64, keyframe: bool, payload: &'static [u8]) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_micros(micros).unwrap(),
		bytes::Bytes::from_static(payload),
	)
	.with_keyframe(keyframe)
}

/// A VP8 key frame whose 320x240 geometry is only known inline.
const KEYFRAME: &[u8] = &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00];

pub(super) fn vp8_frame(micros: u64, keyframe: bool) -> moq_mux::container::Frame {
	let payload = if keyframe { KEYFRAME } else { &[0x31, 0x00, 0x00][..] };
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_micros(micros).unwrap(),
		bytes::Bytes::copy_from_slice(payload),
	)
	.with_keyframe(keyframe)
}

/// [`vp8_frame`] in the legacy container on a millisecond track.
fn legacy_frame(millis: u64, keyframe: bool) -> Frame {
	let sample = vp8_frame(millis * 1_000, keyframe);
	let mut bytes = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: sample.timestamp,
		payload: sample.payload,
	}
	.encode(&mut bytes)
	.unwrap();
	Frame::new(moq_net::Timestamp::from_millis(millis).unwrap(), bytes.freeze())
}

pub(super) fn video_config() -> hang::catalog::VideoConfig {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(30.0);
	config
}

// Let the origin's spawned attach task run so a created broadcast is routable.
async fn settle() {
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
}

/// An origin serving the broadcast `live`.
async fn live() -> (moq_net::origin::Producer, moq_net::origin::Route) {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("publish allowed");
	settle().await;
	(origin, broadcast)
}

/// A broadcaster of `live`, its driver running.
async fn watch(origin: &moq_net::origin::Producer) -> Broadcaster {
	Broadcaster::spawned(crate::resolved(origin, "live").await, Config::default())
}

/// What `future` resolves to, which must be soon.
async fn within<T>(future: impl Future<Output = T>) -> T {
	kio::clock::timeout(Duration::from_secs(5), future)
		.await
		.expect("resolves within five seconds")
}

/// Wait until `done`, or fail with `what`.
async fn until(what: &str, done: impl Fn() -> bool) {
	for _ in 0..500 {
		if done() {
			return;
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	panic!("never: {what}");
}

/// The next rendition event, or `None` if the set is quiet.
///
/// Callers run on paused time, so the timeout fires only once every task has run.
async fn next_event(cursor: &mut renditions::Consumer) -> Option<renditions::Event> {
	kio::clock::timeout(Duration::from_millis(50), cursor.next())
		.await
		.ok()
		.and_then(Result::unwrap)
}

/// The text between `start` and the next `end` in `haystack`.
fn between<'a>(haystack: &'a str, start: &str, end: &str) -> &'a str {
	let rest = &haystack[haystack.find(start).unwrap_or_else(|| panic!("no {start:?}")) + start.len()..];
	&rest[..rest.find(end).unwrap_or_else(|| panic!("no {end:?}"))]
}

/// The init hash a media playlist maps.
fn init_hash(playlist: &str) -> &str {
	between(playlist, "#EXT-X-MAP:URI=\"init.", ".mp4")
}

/// Whether `haystack` carries `needle` verbatim, i.e. whether a transmuxed segment carries a
/// particular publisher's frame payloads.
fn contains(haystack: &bytes::Bytes, needle: &[u8]) -> bool {
	haystack.windows(needle.len()).any(|window| window == needle)
}

fn numbers(snapshot: &playlist::Snapshot) -> Vec<u64> {
	snapshot.segments.iter().map(|s| s.segment).collect()
}

fn gaps(snapshot: &playlist::Snapshot) -> Vec<u64> {
	snapshot.segments.iter().filter(|s| s.gap).map(|s| s.segment).collect()
}

/// The average bitrate encoded in a synthesized AAC init segment.
fn aac_avg_bitrate(init: &bytes::Bytes) -> u32 {
	use mp4_atom::DecodeMaybe;

	let mut cursor = std::io::Cursor::new(init.as_ref());
	let moov = std::iter::from_fn(|| mp4_atom::Any::decode_maybe(&mut cursor).unwrap())
		.find_map(|atom| match atom {
			mp4_atom::Any::Moov(moov) => Some(moov),
			_ => None,
		})
		.expect("no moov in init");
	let codec = &moov.trak[0].mdia.minf.stbl.stsd.codecs[0];
	let mp4_atom::Codec::Mp4a(mp4a) = codec else {
		panic!("expected mp4a, got {codec:?}");
	};
	mp4a.esds.es_desc.dec_config.avg_bitrate
}

/// Each sample's duration, across every part of a segment.
fn sample_durations(segment: &bytes::Bytes) -> Vec<Option<u32>> {
	use mp4_atom::DecodeMaybe;

	let mut cursor = std::io::Cursor::new(segment.as_ref());
	let mut durations = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		if let mp4_atom::Any::Moof(moof) = atom {
			durations.extend(moof.traf[0].trun[0].samples.iter().map(|entry| entry.duration));
		}
	}
	assert!(!durations.is_empty(), "no moof in segment");
	durations
}

/// A catalog with one video and one audio rendition, both servable.
fn catalog_with_both() -> moq_mux::catalog::hang::Catalog {
	let mut audio = hang::catalog::AudioConfig::new(
		hang::catalog::AudioCodec::AAC(hang::catalog::AAC { profile: 2 }),
		44_100,
		2,
	);
	audio.description = Some(bytes::Bytes::from_static(&[0x12, 0x10]));
	audio.bitrate = Some(96_000);
	let video = video_config();

	let mut catalog = joined();
	catalog.video.renditions.insert("video0".to_string(), video);
	catalog.audio.renditions.insert("audio0".to_string(), audio);
	catalog
}

/// A rendition this export can't read is no rendition, rather than a playlist that never lists
/// anything: a container the catalog doesn't know, a CTS one, whose groups have no defined place
/// on the segment grid, or one in a broadcast above the root.
#[tokio::test]
async fn a_rendition_it_cannot_read_is_not_served() {
	let (origin, _broadcast) = live().await;
	let source = crate::resolved(&origin, "live").await;
	let with = |edit: fn(&mut hang::catalog::VideoConfig)| {
		let mut config = video_config();
		edit(&mut config);
		config
	};
	let unknown = serde_json::json!({"codec": "vp8", "container": {"kind": "future"}});
	let mut catalog = joined();
	let served = |name: &str| ["legacy", "raw"].contains(&name);
	for (name, config) in [
		("legacy", video_config()),
		("raw", with(|config| config.container = hang::catalog::Container::Raw)),
		("cts", with(|config| config.container = hang::catalog::Container::Cts)),
		("unknown", serde_json::from_value(unknown).unwrap()),
		(
			"escaping",
			with(|config| config.broadcast = Some(moq_net::path::Relative::new("../../source").unwrap())),
		),
	] {
		catalog.video.renditions.insert(name.to_string(), config);
	}
	let renditions = renditions::Producer::spawned(Config::default().window);
	renditions.sync(&source, &catalog);
	for name in catalog.video.renditions.keys() {
		assert_eq!(renditions.get(Kind::Video, name).is_some(), served(name), "{name}");
	}
}

#[tokio::test(start_paused = true)]
async fn audio_renditions_follow_catalog_quality_order() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
	let mut catalog = joined();
	for (name, rate, channels, bitrate) in [
		("a", 48_000, 2, None),
		("b", 48_000, 1, Some(64_000)),
		("c", 16_000, 1, Some(128_000)),
		("d", 48_000, 2, Some(64_000)),
		("e", 48_000, 2, Some(64_000)),
		("f", 44_100, 2, Some(64_000)),
		("g", 16_000, 1, None),
	] {
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, rate, channels);
		config.bitrate = bitrate;
		catalog.audio.renditions.insert(name.to_string(), config);
	}
	let renditions = renditions::Producer::spawned(Config::default().window);
	renditions.sync(&source, &catalog);
	let listed = || {
		renditions
			.snapshot()
			.iter()
			.map(|rendition| rendition.name.clone())
			.collect::<Vec<_>>()
	};
	assert_eq!(listed(), ["c", "d", "e", "b", "f", "a", "g"]);
	catalog.audio.renditions.get_mut("c").unwrap().enabled = false;
	renditions.sync(&source, &catalog);
	assert_eq!(listed(), ["d", "e", "b", "f", "a", "g", "c"]);
	catalog.audio.renditions.get_mut("g").unwrap().bitrate = Some(256_000);
	renditions.sync(&source, &catalog);
	assert_eq!(listed(), ["g", "d", "e", "b", "f", "a", "c"]);
	renditions.clear();
	assert!(listed().is_empty());
}

// No rendition is served until the catalog declares its join interval: without that grid
// nothing numbers their segments. Once it does, every rendition is added.
#[tokio::test(start_paused = true)]
async fn renditions_wait_for_the_join_interval() {
	let (origin, _broadcast) = live().await;
	let upstream = crate::resolved(&origin, "live").await;

	let renditions = renditions::Producer::spawned(Config::default().window);
	let mut cursor = renditions.subscribe();
	let mut catalog = catalog_with_both();
	catalog.sync.interval = None;
	renditions.sync(&upstream, &catalog);
	assert!(renditions.get(Kind::Video, "video0").is_none());
	assert!(renditions.get(Kind::Audio, "audio0").is_none());
	assert!(next_event(&mut cursor).await.is_none(), "nothing is announced early");

	catalog.sync.interval = Some(INTERVAL);
	renditions.sync(&upstream, &catalog);
	let mut added = 0;
	while let Some(event) = next_event(&mut cursor).await {
		added += matches!(event, renditions::Event::Added(_)) as usize;
	}
	assert_eq!(added, 2);
	assert_eq!(renditions.get(Kind::Video, "video0").unwrap().interval(), INTERVAL);
}

#[test]
fn a_zero_fallback_interval_is_treated_as_unset() {
	let grid = Grid::new(Some(Duration::ZERO));
	assert_eq!(grid.resolve(None), None);
	assert_eq!(grid.resolve(Some(INTERVAL)), Some(INTERVAL));
}

/// A catalog listing no media numbers nothing on the fallback grid, so the interval a later
/// catalog declares along with its media still takes over.
#[tokio::test(start_paused = true)]
async fn a_metadata_only_catalog_leaves_the_fallback_unpinned() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("publish allowed");
	let track = broadcast
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let _video = broadcast.broadcast().create_track("video0", timed()).unwrap();
	let mut catalog = moq_json::snapshot::Producer::<moq_mux::catalog::hang::Catalog>::new(
		track,
		moq_json::snapshot::Config::default().with_deltas(false),
	);
	let mut value = moq_mux::catalog::hang::Catalog::default();
	catalog.update(&value, moq_net::Timestamp::ZERO).unwrap();
	settle().await;
	let config = Config {
		fallback_interval: Some(Duration::from_secs(4)),
		..Config::default()
	};
	let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, config);
	// The paused clock only advances once the watcher has read the first catalog.
	kio::clock::sleep(Duration::from_secs(1)).await;

	value.sync.interval = Some(INTERVAL);
	value.video.renditions.insert("video0".into(), video_config());
	catalog
		.update(&value, moq_net::Timestamp::from_secs(1).unwrap())
		.unwrap();
	let rendition = kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			if let Some(rendition) = broadcaster.rendition(Kind::Video, "video0") {
				return rendition;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the rendition is listed");
	assert_eq!(rendition.interval(), INTERVAL);
}

/// Without a fallback too, the first declared interval a rendition is numbered on stays in
/// force: a catalog changing or dropping it neither rebuilds that rendition nor numbers a new
/// one on another grid.
#[tokio::test(start_paused = true)]
async fn a_redeclared_interval_renumbers_nothing() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("publish allowed");
	let track = broadcast
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut catalog = moq_json::snapshot::Producer::<moq_mux::catalog::hang::Catalog>::new(
		track,
		moq_json::snapshot::Config::default().with_deltas(false),
	);
	let names = ["video0", "video1", "video2"];
	let _media = names.map(|name| broadcast.broadcast().create_track(name, timed()).unwrap());
	let mut value = moq_mux::catalog::hang::Catalog::default();
	let mut broadcaster = None;
	let mut first = None;
	let intervals = [Some(INTERVAL), Some(Duration::from_secs(3)), None];
	for (second, (name, interval)) in names.into_iter().zip(intervals).enumerate() {
		value.sync.interval = interval;
		value.video.renditions.insert(name.into(), video_config());
		catalog
			.update(&value, moq_net::Timestamp::from_secs(second as u64).unwrap())
			.unwrap();
		settle().await;
		if broadcaster.is_none() {
			let source = crate::resolved(&origin, "live").await;
			broadcaster = Some(Broadcaster::spawned(source, Config::default()));
		}
		let broadcaster = broadcaster.as_ref().unwrap();
		// The paused clock only advances once the watcher has read the catalog.
		kio::clock::sleep(Duration::from_secs(1)).await;
		let added = broadcaster.rendition(Kind::Video, name).expect("listed");
		assert_eq!(added.interval(), INTERVAL, "{name}");
		let kept = broadcaster.rendition(Kind::Video, "video0").expect("listed");
		assert!(Arc::ptr_eq(first.get_or_insert(added), &kept), "{name} rebuilt video0");
	}
}

// Until the interval is declared, each listed media track is held subscribed, so an on-demand
// publisher produces the media its interval is measured from. A rendition that moves to another
// track moves its hold with it.
#[tokio::test]
async fn a_held_track_follows_its_rendition() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::hidden())
		.expect("publish allowed");
	broadcast.announce().expect("publish allowed");
	let first = broadcast.broadcast().create_track("first", timed()).unwrap();
	let second = broadcast.broadcast().create_track("second", timed()).unwrap();
	settle().await;
	let upstream = crate::resolved(&origin, "live").await;

	let renditions = renditions::Producer::spawned(Config::default().window);
	let mut catalog = moq_mux::catalog::hang::Catalog::default();
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.track = Some("first".to_string());
	catalog.video.renditions.insert("video".to_string(), config.clone());
	renditions.sync(&upstream, &catalog);
	settle().await;
	assert!(first.demand().wanted(), "the listed track is held");
	assert!(!second.demand().wanted());

	config.track = Some("second".to_string());
	catalog.video.renditions.insert("video".to_string(), config);
	renditions.sync(&upstream, &catalog);
	settle().await;
	assert!(!first.demand().wanted(), "the old track is released");
	assert!(second.demand().wanted(), "the new track is held");
}

#[tokio::test]
async fn an_opt_in_rendition_starts_on_media_demand() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::hidden())
		.expect("publish allowed");
	broadcast.announce().expect("publish allowed");
	let _track = broadcast.broadcast().create_track("audio", timed()).unwrap();
	let upstream = crate::resolved(&origin, "live").await;
	let renditions = renditions::Producer::spawned(Config::default().window);
	let mut catalog = joined();
	let mut config = opus();
	config.autoselect = false;
	catalog.audio.renditions.insert("audio".into(), config);
	renditions.sync(&upstream, &catalog);
	settle().await;
	let rendition = renditions.get(Kind::Audio, "audio").expect("listed");
	assert!(!rendition.is_watching(), "opt-in media is idle before a request");
	let _demand = rendition.request(false);
	settle().await;
	assert!(rendition.is_watching(), "the media request starts its watcher");
}

#[tokio::test]
async fn enabling_automatic_audio_starts_a_live_watcher() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::hidden())
		.expect("publish allowed");
	broadcast.announce().expect("publish allowed");
	let _track = broadcast.broadcast().create_track("audio", timed()).unwrap();
	let upstream = crate::resolved(&origin, "live").await;
	let renditions = renditions::Producer::spawned(Config::default().window);
	let mut catalog = joined();
	let mut config = opus();
	config.autoselect = false;
	catalog.audio.renditions.insert("audio".into(), config.clone());
	renditions.sync(&upstream, &catalog);
	settle().await;
	let rendition = renditions.get(Kind::Audio, "audio").expect("listed");
	assert!(!rendition.is_watching(), "opt-in media is idle before the update");
	config.autoselect = true;
	catalog.audio.renditions.insert("audio".into(), config);
	renditions.sync(&upstream, &catalog);
	settle().await;
	assert!(
		rendition.is_watching(),
		"enabling automatic selection starts its watcher"
	);
}

/// A catalog edit rebuilds a rendition only when it changes how it decodes or which track it
/// lists, so a cached init never describes media it no longer matches. Rebuilding for anything
/// else would reset the playlist window and churn every recording cursor.
#[tokio::test(start_paused = true)]
async fn a_catalog_edit_rebuilds_only_what_decodes_differently() {
	type Edit = fn(&mut hang::catalog::VideoConfig, &mut hang::catalog::AudioConfig);
	let (origin, _broadcast) = live().await;
	let upstream = crate::resolved(&origin, "live").await;
	let edits: [(&str, bool, Edit); 6] = [
		("bitrate", false, |video, audio| {
			(video.bitrate, audio.bitrate) = (Some(1_800_000), Some(110_000));
		}),
		("no bitrate", false, |video, audio| {
			(video.bitrate, audio.bitrate) = (None, None)
		}),
		("jitter", false, |video, _| {
			video.jitter = Some(Duration::from_millis(33))
		}),
		("framerate", false, |video, _| video.framerate = Some(60_000.0 / 1001.0)),
		("size", true, |video, audio| {
			video.coded_width = Some(640);
			audio.sample_rate = 48_000;
		}),
		("track", true, |video, audio| {
			(video.track, audio.track) = (Some("video1".into()), Some("audio1".into()));
		}),
	];
	for (edit, rebuilds, apply) in edits {
		let mut catalog = catalog_with_both();
		catalog.video.renditions.get_mut("video0").unwrap().framerate = None;
		let renditions = renditions::Producer::spawned(Config::default().window);
		let mut cursor = renditions.subscribe();
		renditions.sync(&upstream, &catalog);
		let get = || {
			let video = renditions.get(Kind::Video, "video0").expect("video rendition");
			(video, renditions.get(Kind::Audio, "audio0").expect("audio rendition"))
		};
		let (video, audio) = get();
		let init = audio.latest_init().await.unwrap().expect("AAC init segment");
		// Never the catalog's bitrate, which an edit rewrites.
		assert_eq!(aac_avg_bitrate(&init), 128_000, "the AAC-LC default");
		while next_event(&mut cursor).await.is_some() {}

		let (config, sound) = (&mut catalog.video.renditions, &mut catalog.audio.renditions);
		let (config, sound) = (config.get_mut("video0").unwrap(), sound.get_mut("audio0").unwrap());
		apply(config, sound);
		let (size, bandwidth) = (config.coded_width, config.bitrate.or(config.expected_bitrate()));
		renditions.sync(&upstream, &catalog);

		let (now, sound) = get();
		assert_eq!(Arc::ptr_eq(&video, &now), !rebuilds, "{edit}");
		assert_eq!(Arc::ptr_eq(&audio, &sound), !rebuilds, "{edit}");
		assert_eq!((now.width, Some(now.bandwidth())), (size, bandwidth), "{edit}");
		if !rebuilds {
			assert_eq!(
				sound.latest_init().await.unwrap(),
				Some(init),
				"{edit}: the init is kept"
			);
			assert_eq!(now.muxer().unwrap().timescale().as_u64(), 90_000, "{edit}");
		}
		let (mut removed, mut added) = (0, 0);
		while let Some(event) = next_event(&mut cursor).await {
			match event {
				renditions::Event::Removed { .. } => removed += 1,
				renditions::Event::Added(_) => added += 1,
			}
		}
		let churned = if rebuilds { 2 } else { 0 };
		assert_eq!((removed, added), (churned, churned), "{edit}");
	}
}

/// A set the catalog empties takes back what it last listed once it closes, as a publisher
/// dropping its tracks before its broadcast does, while one that lists again forgets it.
#[tokio::test]
async fn an_emptied_set_closes_on_what_it_last_listed() {
	let origin = produce_origin();
	let _broadcast = origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("publish allowed");
	settle().await;
	let upstream = crate::resolved(&origin, "live").await;
	let listed = |renditions: &renditions::Producer| -> Vec<String> {
		let snapshot = renditions.snapshot();
		snapshot.iter().map(|rendition| rendition.name.clone()).collect()
	};
	let both = catalog_with_both();
	let mut video = both.clone();
	video.audio.renditions.clear();
	let mut audio = both.clone();
	audio.video.renditions.clear();
	let none = joined();
	let set = |catalogs: &[&moq_mux::catalog::hang::Catalog]| {
		let renditions = renditions::Producer::spawned(Config::default().window);
		for catalog in catalogs {
			renditions.sync(&upstream, catalog);
		}
		renditions
	};

	let emptied = set(&[&both]);
	let mut cursor = emptied.subscribe();
	for _ in 0..2 {
		assert!(matches!(
			next_event(&mut cursor).await,
			Some(renditions::Event::Added(_))
		));
	}
	emptied.sync(&upstream, &none);
	assert!(emptied.is_empty());
	emptied.close();
	assert_eq!(listed(&emptied), ["video0", "audio0"]);
	assert!(emptied.get(Kind::Audio, "audio0").is_some());
	// A recording polled only now still sees both go, and the tail brings none back.
	for _ in 0..2 {
		assert!(matches!(
			next_event(&mut cursor).await,
			Some(renditions::Event::Removed { .. })
		));
	}
	assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));

	// Only the update that emptied the set counts: the audio went while video was listed.
	let dwindled = set(&[&both, &video, &none]);
	dwindled.close();
	assert_eq!(listed(&dwindled), ["video0"]);

	let relisted = set(&[&both, &none, &audio]);
	relisted.close();
	assert_eq!(listed(&relisted), ["audio0"]);

	let cleared = set(&[&both, &none]);
	cleared.clear();
	cleared.close();
	assert!(cleared.is_empty());
}

// A client resolves a `.` or `..` URL segment away and the router refuses an empty one, so
// renditions with those names are never admitted, while their siblings keep serving.
#[tokio::test(start_paused = true)]
async fn renditions_named_outside_one_path_segment_are_refused() {
	// A video and an audio rendition can't share a name, so the refused names split.
	let refused = [(Kind::Video, ""), (Kind::Video, "."), (Kind::Audio, "..")];
	let (origin, broadcast) = live().await;
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
	let all: Vec<_> = refused.into_iter().chain([(Kind::Video, "video0")]).collect();
	catalog
		.mutate(
			|catalog| {
				catalog.sync.interval = Some(INTERVAL);
				for &(kind, name) in &all {
					match kind {
						Kind::Video => {
							catalog.video.renditions.insert(name.into(), video_config());
						}
						Kind::Audio => {
							catalog.audio.renditions.insert(name.into(), opus());
						}
					}
				}
			},
			None,
		)
		.unwrap();
	// Only the servable rendition is ever read.
	let mut video0 = Gops {
		track: broadcast.broadcast().create_track("video0", timed()).unwrap(),
	};
	for sequence in 0..4 {
		video0.gop(sequence);
	}
	let broadcaster = watch(&origin).await;
	kio::clock::timeout(Duration::from_secs(5), broadcaster.advertised())
		.await
		.expect("video0 is advertised");

	let master = broadcaster.master_playlist(None);
	let manifest = broadcaster.manifest(None).unwrap().expect("video0 is listed");
	assert!(master.contains("/video/video0/media.m3u8"), "{master}");
	assert!(manifest.contains("id=\"video/video0\""), "{manifest}");
	for (kind, name) in refused {
		assert!(broadcaster.rendition(kind, name).is_none(), "{kind:?} {name:?}");
		let segment = format!("/{}/{name}/", kind.as_str());
		assert!(!master.contains(&segment), "{master}");
		let id = format!("id=\"{}/{name}\"", kind.as_str());
		assert!(!manifest.contains(&id), "{manifest}");
	}
}

/// A transcoder copies its source rendition into the ladder without a bitrate, beside rungs
/// that declare theirs. The master advertises the source at what its picture typically costs,
/// so a player ranks the 1080p source above a 720p rung rather than at the flat default below it.
#[tokio::test(start_paused = true)]
async fn a_source_without_a_bitrate_advertises_what_its_size_costs() {
	let (origin, broadcast) = live().await;
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
	let mut source = video_config();
	(source.coded_width, source.coded_height) = (Some(1920), Some(1080));
	let mut rung = video_config();
	(rung.coded_width, rung.coded_height, rung.bitrate) = (Some(1280), Some(720), Some(2_500_000));
	let typical = hang::catalog::typical_bitrate(1920 * 1080, 30.0, source.codec.kind());
	catalog
		.mutate(
			|catalog| {
				catalog.sync.interval = Some(INTERVAL);
				catalog.video.renditions.insert("source".into(), source);
				catalog.video.renditions.insert("rung".into(), rung);
			},
			None,
		)
		.unwrap();
	let mut tracks = ["source", "rung"].map(|name| Gops {
		track: broadcast.broadcast().create_track(name, timed()).unwrap(),
	});
	for sequence in 0..4 {
		for track in &mut tracks {
			track.gop(sequence);
		}
	}
	let broadcaster = watch(&origin).await;
	let master = kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			let master = broadcaster.master_playlist(None);
			if master.contains("/video/source/") && master.contains("/video/rung/") {
				return master;
			}
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("both renditions are advertised");
	assert!(typical > 2_500_000, "1080p costs more than the 720p rung: {typical}");
	assert!(
		master.contains(&format!("BANDWIDTH={typical},RESOLUTION=1920x1080")),
		"{master}"
	);
	assert!(master.contains("BANDWIDTH=2500000,RESOLUTION=1280x720"), "{master}");
}

/// A rendition that declares no bitrate is advertised at what its picture typically costs until
/// this edge serves its segments, then never below what they needed, so a player that can't
/// carry a source sending past its size's cost isn't offered it at that cost.
#[tokio::test(start_paused = true)]
async fn a_source_without_a_bitrate_advertises_at_least_what_its_segments_needed() {
	let origin = produce_origin();
	let broadcast = origin
		.route("live", moq_net::origin::RouteOptions::hidden())
		.expect("publish allowed");
	let config = video_config();
	let typical = config.expected_bitrate().expect("a sized picture");
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", config);
	// A 500 kB delta in each 2 s GOP: about 2 Mb/s, several times a 320x240 picture's cost.
	let mut delta = vec![0x31, 0x00, 0x00];
	delta.resize(500_000, 0);
	for gop in 0..3_u64 {
		media.write(vp8_frame(gop * 2_000_000, true)).unwrap();
		let frame = moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(gop * 2_000_000 + 1_000_000).unwrap(),
			bytes::Bytes::from(delta.clone()),
		);
		media.write(frame).unwrap();
	}
	media.write(vp8_frame(6_000_000, true)).unwrap();
	broadcast.announce().unwrap();
	settle().await;
	let broadcaster = watch(&origin).await;
	broadcaster.ready().await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	assert_eq!(rendition.bandwidth(), typical, "nothing served yet");

	let mut cursor = rendition.segments();
	let segment = cursor.next().await.unwrap().expect("completed segment");
	let bytes = segment.media.expect("media, not a gap").len() as u128;
	let needed = u64::try_from(bytes * 8 * 1_000_000_000 / segment.duration.as_nanos()).unwrap();
	assert!(needed > 3 * typical, "{needed} b/s served against {typical}");
	assert_eq!(rendition.bandwidth(), needed);
	let master = broadcaster.master_playlist(None);
	assert!(master.contains(&format!("BANDWIDTH={needed},")), "{master}");

	// A declared bitrate is its encoder's ceiling, which nothing served raises.
	let mut declared = media.modify().unwrap();
	declared.bitrate = Some(1_000_000);
	declared.commit().unwrap();
	until("the declared bitrate is advertised", || {
		rendition.bandwidth() == 1_000_000
	})
	.await;
}

/// A disabled rendition leaves the master playlist but keeps its window and media playlist,
/// so a re-enable lists it again without resetting `EXT-X-MEDIA-SEQUENCE`. The master's
/// long-poll wakes for a re-enable even though the rendition set is unchanged.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_leaves_the_master_and_keeps_its_playlist() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	for i in 0..3 {
		media.write(vp8_frame(i * 2_000_000, true)).unwrap();
	}

	let broadcaster = watch(&origin).await;
	kio::clock::timeout(Duration::from_secs(5), broadcaster.advertised())
		.await
		.expect("the rendition is advertised");
	let rendition = broadcaster.rendition(Kind::Video, "video0").unwrap();
	let sequence = |rendition: &Rendition| {
		let playlist = rendition
			.media_playlist(None)
			.unwrap()
			.expect("the media playlist serves");
		between(&playlist, "#EXT-X-MEDIA-SEQUENCE:", "\n").to_string()
	};
	let before = sequence(&rendition);
	let listed = || broadcaster.master_playlist(None).contains("video/video0/media.m3u8");
	assert!(listed());

	let mut disabled = video_config();
	disabled.enabled = false;
	media.set(disabled).unwrap();
	until("the disabled rendition leaves the master", || !listed()).await;
	let kept = broadcaster.rendition(Kind::Video, "video0").unwrap();
	assert!(Arc::ptr_eq(&rendition, &kept), "the rendition is kept, not rebuilt");
	assert_eq!(sequence(&kept), before, "its media playlist keeps serving");

	// A task of its own, so nothing but the long-poll's own registration can wake it.
	let waiting = tokio::spawn({
		let broadcaster = broadcaster.clone();
		async move { broadcaster.advertised().await }
	});
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!waiting.is_finished(), "nothing enabled is advertised");
	media.set(video_config()).unwrap();
	kio::clock::timeout(Duration::from_secs(5), waiting)
		.await
		.expect("a re-enable wakes the master's long-poll")
		.unwrap();
	assert!(listed());
	assert_eq!(sequence(&rendition), before, "the media sequence did not reset");
}

/// Audio lists a segment before video closes its first GOP, and one rung of a ladder lists
/// before another. A player keeps the variants of the first master it loads, so the master
/// waits for every video rendition instead of answering audio, or one rung, alone, and lists
/// none whose playlist would answer 404.
#[tokio::test(start_paused = true)]
async fn the_master_waits_for_every_video_rendition() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut video0 = video(&catalog, broadcast.broadcast(), "video0", video_config());
	let mut video1 = video(&catalog, broadcast.broadcast(), "video1", video_config());
	let mut audio = audio(&catalog, broadcast.broadcast(), "audio0", opus());
	let broadcaster = watch(&origin).await;
	for _ in 0..3 {
		assert!(matches!(
			next_event(&mut broadcaster.renditions()).await,
			Some(renditions::Event::Added(_))
		));
	}
	let early = broadcaster.rendition(Kind::Video, "video0").unwrap();
	assert!(early.media_playlist(None).unwrap().is_none(), "nothing to play yet");
	assert!(!broadcaster.master_playlist(None).contains("media.m3u8"));
	let ready = kio::clock::timeout(Duration::from_millis(10), broadcaster.ready()).await;
	assert!(ready.is_err(), "ready before a rendition is playable");

	// Video's first GOPs are still open, while audio has cut segments 0 and 1.
	video0.write(vp8_frame(0, true)).unwrap();
	video1.write(vp8_frame(0, true)).unwrap();
	for micros in [0, 2_000_000, 4_000_000] {
		let keyframe = audio.needs_keyframe();
		audio.write(frame(micros, keyframe)).unwrap();
		audio.cut(None).unwrap();
	}
	within(broadcaster.ready()).await;
	assert!(broadcaster.rendition(Kind::Audio, "audio0").unwrap().is_advertised());
	// A task of its own, so nothing but the wait's own registration can wake it.
	let waiting = tokio::spawn({
		let broadcaster = broadcaster.clone();
		async move { broadcaster.advertised().await }
	});
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!waiting.is_finished(), "audio alone does not answer");

	video0.write(vp8_frame(2_000_000, true)).unwrap();
	until("video0 lists a segment", || early.is_advertised()).await;
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!waiting.is_finished(), "one rung alone does not answer");

	video1.write(vp8_frame(2_000_000, true)).unwrap();
	within(waiting).await.unwrap();
	let master = broadcaster.master_playlist(None);
	for name in ["video/video0", "video/video1", "audio/audio0"] {
		assert!(master.contains(&format!("/{name}/media.m3u8")), "{master}");
	}
}

/// Publish a VP8 rendition with three GOPs, 2s apart, so segments 0 and 1 are listable.
fn publish_vp8(
	broadcast: &mut moq_net::broadcast::Producer,
	config: hang::catalog::VideoConfig,
) -> (moq_mux::catalog::Producer, Media<hang::catalog::VideoConfig>) {
	let catalog = hls_catalog(broadcast);
	let mut media = video(&catalog, broadcast, "video0", config);
	for (micros, keyframe) in [(0, true), (1_000_000, false), (2_000_000, true), (4_000_000, true)] {
		media.write(vp8_frame(micros, keyframe)).unwrap();
	}
	(catalog, media)
}

/// A VP8 config whose geometry is only known from a keyframe.
fn inline_vp8() -> hang::catalog::VideoConfig {
	hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8)
}

/// An init bootstrap already blocked on an open group must not hold back a later request
/// once a completed segment has cached the init.
#[tokio::test(start_paused = true)]
async fn a_blocked_init_bootstrap_does_not_hide_a_cached_init() {
	let (origin, broadcast, _catalog, _video0) = inline_pair("video1").await;
	// At first only segment 0 is listed, while its group is still open.
	let (media, _open) = open_tail(broadcast.broadcast(), "video1", 0);

	let broadcaster = watch(&origin).await;
	broadcaster.ready().await;
	let rendition = broadcaster.rendition(Kind::Video, "video1").expect("rendition");
	until_listed(&rendition, 1).await;
	let mut blocked = std::pin::pin!(rendition.latest_init());
	assert!(
		kio::clock::timeout(Duration::from_millis(10), blocked.as_mut())
			.await
			.is_err(),
		"the bootstrap reads the open group"
	);

	// Closed groups follow, and transmuxing one caches the init.
	for group in 2..5 {
		let writing = keyframe_group(&media, group);
		writing.finish().unwrap();
	}
	until_listed(&rendition, 4).await;
	let segment = rendition
		.numbered(rendition.tag(), 2)
		.await
		.unwrap()
		.expect("completed segment");
	assert!(!segment.is_empty());
	kio::clock::timeout(Duration::from_secs(1), rendition.latest_init())
		.await
		.expect("init must not wait behind the blocked bootstrap")
		.unwrap()
		.expect("transmuxed segment has an init");
}

/// `video0` and `video1` on a two-second interval: `inline` is a VP8 whose init needs a keyframe
/// group, and the other's init builds from the catalog. Returns the other's media to write, and
/// leaves the inline one's track to the test.
async fn inline_pair(
	inline: &str,
) -> (
	moq_net::origin::Producer,
	moq_net::origin::Route,
	moq_mux::catalog::Producer,
	Gops,
) {
	let (origin, broadcast) = live().await;
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
	catalog
		.mutate(
			|catalog| {
				catalog.sync.interval = Some(INTERVAL);
				for name in ["video0", "video1"] {
					let config = if name == inline { inline_vp8() } else { video_config() };
					catalog.video.renditions.insert(name.into(), config);
				}
			},
			None,
		)
		.unwrap();
	let other = if inline == "video0" { "video1" } else { "video0" };
	let other = Gops {
		track: broadcast.broadcast().create_track(other, timed()).unwrap(),
	};
	(origin, broadcast, catalog, other)
}

/// [`inline_pair`] with `video1` inline and four [`Gops::gop`]s on `video0`, which lists three
/// segments.
async fn inline_sibling() -> (
	moq_net::origin::Producer,
	moq_net::origin::Route,
	moq_mux::catalog::Producer,
	Gops,
) {
	let (origin, broadcast, catalog, mut video0) = inline_pair("video1").await;
	for sequence in 0..4 {
		video0.gop(sequence);
	}
	(origin, broadcast, catalog, video0)
}

/// Publish `name` with group `sequence` still open and a finished one after it, so the segment
/// of the open group is listed while the group is the only one its init can build from.
fn open_tail(
	broadcast: &moq_net::broadcast::Producer,
	name: &str,
	sequence: u64,
) -> (moq_net::track::Producer, moq_net::group::Producer) {
	let media = broadcast.create_track(name, timed()).unwrap();
	let open = keyframe_group(&media, sequence);
	let next = keyframe_group(&media, sequence + 1);
	next.finish().unwrap();
	(media, open)
}

/// Open the group of [`Gops::gop`] `index` on `media`, holding one VP8 keyframe at its start.
fn keyframe_group(media: &moq_net::track::Producer, index: u64) -> moq_net::group::Producer {
	create_with(
		media,
		hang::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(index * 2_000).unwrap(),
			payload: bytes::Bytes::from_static(KEYFRAME),
		},
	)
}

/// Wait until `rendition` lists at least `count` segments.
async fn until_listed(rendition: &Rendition, count: usize) {
	until("the segments are listed", || {
		rendition.snapshot().segments.len() >= count
	})
	.await;
}

/// Render the manifest until it lists `video1`.
async fn listed_in_manifest(broadcaster: &Broadcaster) -> String {
	kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			let manifest = broadcaster.manifest(None).unwrap().unwrap();
			if manifest.contains("id=\"video/video1\"") {
				return manifest;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("video1 is listed once its init is built")
}

// An inline init bootstraps from a complete group, read from cache, rather than waiting on a
// newer group the publisher is still writing.
#[tokio::test(start_paused = true)]
async fn an_init_bootstraps_from_a_complete_group() {
	let (origin, broadcast, _catalog, _video0) = inline_sibling().await;
	let media = broadcast.broadcast().create_track("video1", timed()).unwrap();
	for sequence in 0..3 {
		let group = keyframe_group(&media, sequence);
		group.finish().unwrap();
	}
	let _open = keyframe_group(&media, 3);

	let broadcaster = watch(&origin).await;
	broadcaster.advertised().await;
	until_listed(&broadcaster.rendition(Kind::Video, "video0").unwrap(), 3).await;
	listed_in_manifest(&broadcaster).await;
}

/// [`inline_sibling`] watched, with `video1`'s init build parked on its only cached group, still
/// open: its earlier ones already left the cache.
struct Parked {
	broadcaster: Broadcaster,
	video0: Gops,
	video1: moq_net::track::Producer,
	open: moq_net::group::Producer,
	catalog: moq_mux::catalog::Producer,
	_broadcast: moq_net::origin::Route,
}

async fn parked() -> Parked {
	let (origin, broadcast, catalog, video0) = inline_sibling().await;
	let (video1, open) = open_tail(broadcast.broadcast(), "video1", 3);
	let broadcaster = watch(&origin).await;
	broadcaster.advertised().await;
	until_listed(&broadcaster.rendition(Kind::Video, "video0").unwrap(), 3).await;
	Parked {
		broadcaster,
		video0,
		video1,
		open,
		catalog,
		_broadcast: broadcast,
	}
}

// A rendition whose init bootstraps from a still-open group never holds up the manifest: its
// sibling renders at once, and it joins once the group closes. A render may run on a thread
// outside the runtime, and still starts the build there.
#[tokio::test(start_paused = true)]
async fn a_stuck_init_leaves_the_manifest_to_its_siblings() {
	let test = parked().await;
	let broadcaster = &test.broadcaster;
	kio::clock::timeout(Duration::from_millis(1), broadcaster.video_init())
		.await
		.expect("one video init is enough to render");
	let render = broadcaster.clone();
	let manifest = std::thread::spawn(move || render.manifest(None).unwrap().expect("video0 renders"))
		.join()
		.expect("the render panicked");
	assert!(manifest.contains("id=\"video/video0\""), "{manifest}");
	let stuck = broadcaster.rendition(Kind::Video, "video1").unwrap();
	assert!(stuck.init_pending(), "the render started no init build");

	// The background build is parked on the open group, and every render stays current.
	kio::clock::sleep(Duration::from_secs(1)).await;
	let manifest = broadcaster.manifest(None).unwrap().expect("video0 renders");
	assert!(!manifest.contains("id=\"video/video1\""), "{manifest}");

	test.open.finish().unwrap();
	let manifest = listed_in_manifest(broadcaster).await;
	assert!(manifest.contains("id=\"video/video0\""), "{manifest}");
}

// A failed rendition answers the manifest only when no sibling can list: one whose init is
// still building lists later, so until then nothing renders rather than the error.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_waits_for_a_sibling_init() {
	let test = parked().await;
	let broadcaster = &test.broadcaster;
	test.video0.cut();
	failed(&broadcaster.rendition(Kind::Video, "video0").unwrap()).await;
	assert!(broadcaster.manifest(None).unwrap().is_none());

	test.open.finish().unwrap();
	until("video1 is listed once its init is built", || {
		broadcaster.manifest(None).unwrap().is_some()
	})
	.await;
	let manifest = listed_in_manifest(broadcaster).await;
	assert!(!manifest.contains("id=\"video/video0\""), "{manifest}");
	drop(test.video1);
}

// A build parked on an open group is released by a new generation, so the new run can build its
// own init, and by dropping the broadcaster, since it never holds its rendition.
#[tokio::test(start_paused = true)]
async fn a_stuck_init_build_ends_with_its_run_and_its_rendition() {
	let test = parked().await;
	test.broadcaster.set_generation(Some("run1")).unwrap();
	let stuck = test.broadcaster.rendition(Kind::Video, "video1").unwrap();
	stuck.start_init();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(stuck.init_pending(), "the build is parked on the open group");
	test.broadcaster.set_generation(Some("run2")).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!stuck.init_pending(), "the old run's build still holds the init lock");

	let test = parked().await;
	let stuck = test.broadcaster.rendition(Kind::Video, "video1").unwrap();
	stuck.start_init();
	kio::clock::sleep(Duration::from_secs(1)).await;
	let weak = Arc::downgrade(&stuck);
	drop((stuck, test.broadcaster));
	settle().await;
	assert!(weak.upgrade().is_none(), "the build kept its rendition alive");
	drop(test.open);
}

// An ended broadcast stays dynamic while an enabled rendition's init is still building, so a
// player keeps refreshing until it is listed instead of loading a static presentation
// without it.
#[tokio::test(start_paused = true)]
async fn an_ended_manifest_stays_dynamic_while_an_init_builds() {
	let mut test = parked().await;
	test.video0.finish();
	let _video1 = test.video1.finish().unwrap();
	test.catalog.finish().unwrap();
	until_finished(&test.broadcaster.rendition(Kind::Video, "video0").unwrap()).await;

	let manifest = test.broadcaster.manifest(None).unwrap().expect("video0 renders");
	assert!(!manifest.contains("id=\"video/video1\""), "{manifest}");
	assert!(!manifest.contains("type=\"static\""), "{manifest}");

	test.open.finish().unwrap();
	let manifest = listed_in_manifest(&test.broadcaster).await;
	assert!(manifest.contains("type=\"static\""), "{manifest}");
}

// The first manifest waits for a video it can list: not for an init alone, which a sibling
// with no listed segment has at once, and not only until the catalog closes.
#[tokio::test(start_paused = true)]
async fn the_first_video_wait_needs_a_listable_video() {
	// The inline `video0` lists nothing while its open group holds its segment; `video1`'s init
	// builds from the catalog alone, but it lists nothing either.
	let (origin, broadcast, mut catalog, _video1) = inline_pair("video0").await;
	// Its earlier groups already left the cache, and the open one lists nothing until it ends.
	let (_media, open) = open_tail(broadcast.broadcast(), "video0", 1);

	let broadcaster = watch(&origin).await;
	kio::clock::sleep(Duration::from_secs(5)).await;
	catalog.finish().unwrap();
	settle().await;
	let video0 = broadcaster.rendition(Kind::Video, "video0").unwrap();
	assert!(
		video0.snapshot().segments.is_empty(),
		"the open group holds its segment"
	);

	let mut waiting = std::pin::pin!(broadcaster.video_init());
	assert!(
		kio::clock::timeout(Duration::from_secs(1), waiting.as_mut())
			.await
			.is_err(),
		"resolved without a listable video"
	);
	open.finish().unwrap();
	kio::clock::timeout(Duration::from_secs(1), waiting)
		.await
		.expect("video0 is listable once its init is built");
}

// An inline video with nothing listed when the wait starts has nothing to build from yet.
// The wait starts its build once its segments are listed, rather than timing out without video.
#[tokio::test(start_paused = true)]
async fn the_first_video_wait_builds_an_init_listed_while_waiting() {
	let (origin, broadcast, _catalog, _video1) = inline_pair("video0").await;
	let media = broadcast.broadcast().create_track("video0", timed()).unwrap();

	let broadcaster = watch(&origin).await;
	while broadcaster.rendition(Kind::Video, "video0").is_none() {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	let mut waiting = std::pin::pin!(broadcaster.video_init());
	assert!(
		kio::clock::timeout(Duration::from_secs(1), waiting.as_mut())
			.await
			.is_err(),
		"resolved without a listable video"
	);

	for sequence in 0..3 {
		let group = keyframe_group(&media, sequence);
		group.finish().unwrap();
	}
	kio::clock::timeout(Duration::from_secs(1), waiting)
		.await
		.expect("the wait builds video0's init once its segments are listed");
}

// The manifest leaves a disabled rendition out, so it never fetches media for its init.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_never_builds_its_init() {
	let (origin, broadcast, mut catalog, _video0) = inline_sibling().await;
	catalog
		.mutate(
			|catalog| catalog.video.renditions.get_mut("video1").unwrap().enabled = false,
			None,
		)
		.unwrap();
	let media = broadcast.broadcast().create_track("video1", timed()).unwrap();
	for sequence in 0..4 {
		let group = keyframe_group(&media, sequence);
		group.finish().unwrap();
	}

	let broadcaster = watch(&origin).await;
	broadcaster.advertised().await;
	until_listed(&broadcaster.rendition(Kind::Video, "video0").unwrap(), 3).await;
	for _ in 0..3 {
		assert!(broadcaster.manifest(None).unwrap().is_some());
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	let disabled = broadcaster.rendition(Kind::Video, "video1").unwrap();
	assert!(!disabled.snapshot().segments.is_empty());
	assert!(
		disabled.media_playlist(None).unwrap().is_none(),
		"no init was built for the disabled rendition"
	);

	catalog
		.mutate(
			|catalog| catalog.video.renditions.get_mut("video1").unwrap().enabled = true,
			None,
		)
		.unwrap();
	listed_in_manifest(&broadcaster).await;
}

// A reconfigure that changes the init bytes changes the init URL, so a cache can never hand a
// player the previous init under the new one. The old URL keeps naming the old bytes while the
// playlist still lists the segments muxed under them.
#[tokio::test(start_paused = true)]
async fn a_reconfigure_versions_the_init_url() {
	let (origin, broadcast) = live().await;
	let (_catalog, mut media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let old = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	let old_playlist = old
		.media_playlist(None)
		.unwrap()
		.expect("an out-of-band init renders without a fetch");
	let old_hash = init_hash(&old_playlist).to_string();

	let mut config = video_config();
	config.coded_width = Some(640);
	config.coded_height = Some(480);
	media.set(config).unwrap();
	// The replacement lists only segments after the reconfigure.
	for micros in [6_000_000, 8_000_000, 10_000_000] {
		media.write(vp8_frame(micros, true)).unwrap();
	}

	let deadline = kio::clock::now().saturating_add(Duration::from_secs(5));
	let new = loop {
		let current = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
		if !Arc::ptr_eq(&current, &old) {
			break current;
		}
		assert!(
			kio::clock::now() < deadline,
			"the reconfigure never rebuilt the rendition"
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	};
	let new_init = new.latest_init().await.unwrap().expect("init segment");
	within(new.playable()).await;
	let new_playlist = new.media_playlist(None).unwrap().expect("playable");
	let maps: Vec<_> = new_playlist
		.split("#EXT-X-MAP:URI=\"init.")
		.skip(1)
		.map(|rest| rest.split_once(".mp4").unwrap().0)
		.collect();
	let new_hash = *maps.last().unwrap();
	assert_ne!(new_hash, old_hash, "different init bytes get a different URL");
	assert_eq!(maps, [old_hash.as_str(), new_hash], "{new_playlist}");
	assert_eq!(new.init(new_hash).await.unwrap(), Some(new_init));
	assert_eq!(
		new.init(&old_hash).await.unwrap(),
		old.latest_init().await.unwrap(),
		"the predecessor's segments still listed map its init"
	);
}

// Background work ends with its owners, not with the publisher: once a reconfigure replaced
// the rendition, dropping the broadcaster and both renditions finishes the driver while the
// media tracks stay open.
#[tokio::test(start_paused = true)]
async fn the_driver_finishes_with_its_owners() {
	let (origin, broadcast) = live().await;
	let (_catalog, mut media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());

	let (broadcaster, driver) = Broadcaster::new(crate::resolved(&origin, "live").await, Config::default());
	let driving = tokio::spawn(driver.run());
	within(broadcaster.ready()).await;
	let old = broadcaster.rendition(Kind::Video, "video0").expect("rendition");

	let mut config = video_config();
	config.coded_width = Some(640);
	media.set(config).unwrap();
	media.write(vp8_frame(6_000_000, true)).unwrap();
	let new = kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			let current = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
			if !Arc::ptr_eq(&current, &old) {
				break current;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the reconfigure rebuilt the rendition");

	drop((broadcaster, new));
	settle().await;
	assert!(!driving.is_finished(), "a held rendition keeps the driver running");
	drop(old);
	kio::clock::timeout(Duration::from_secs(5), driving)
		.await
		.expect("the driver finishes once its owners drop")
		.unwrap();
}

// A generation rides every segment URL. The first one labels the run already listed;
// replacing it drops that run's rows, and the next run lists under the new generation.
#[tokio::test(start_paused = true)]
async fn a_generation_versions_segment_urls_and_a_new_one_resets_the_window() {
	let (origin, broadcast) = live().await;
	let (_catalog, mut media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	let tag = rendition.tag().to_string();
	let unversioned = rendition.media_playlist(None).unwrap().expect("playable");
	assert!(unversioned.contains(&format!("\nseg/{tag}.0.m4s\n")), "{unversioned}");

	assert!(matches!(
		broadcaster.set_generation(Some("run.1")),
		Err(crate::Error::InvalidGeneration(_))
	));
	assert!(broadcaster.set_generation(Some("")).is_err());

	broadcaster.set_generation(Some("run-1")).unwrap();
	let labeled = rendition
		.media_playlist(None)
		.unwrap()
		.expect("the first generation keeps the rows");
	assert!(labeled.contains(&format!("\nseg/run-1.{tag}.0.m4s\n")));
	assert!(labeled.contains(&format!("\nseg/run-1.{tag}.1.m4s\n")));
	assert_eq!(
		init_hash(&labeled),
		init_hash(&unversioned),
		"the init needs no generation"
	);
	let manifest = broadcaster.manifest(None).unwrap().expect("manifest");
	let run = broadcaster.token();
	assert!(manifest.contains(&format!("media=\"@{run}/video/video0/seg/run-1.{tag}.t$Time$.m4s\"")));

	broadcaster.set_generation(Some("run-2")).unwrap();
	assert!(
		rendition.media_playlist(None).unwrap().is_none(),
		"a new generation drops the old run's rows"
	);

	media.write(vp8_frame(6_000_000, true)).unwrap();
	within(rendition.playable()).await;
	let restarted = rendition.media_playlist(None).unwrap().expect("the new run lists");
	assert!(restarted.contains(&format!("\nseg/run-2.{tag}.2.m4s\n")), "{restarted}");
	assert!(!restarted.contains("run-1"));

	broadcaster.set_generation(None).unwrap();
	assert!(
		rendition.media_playlist(None).unwrap().is_none(),
		"clearing the generation is a change too"
	);
}

/// A recorder reads the broadcast it was handed: its own local one, or one it resolved outside
/// what it may look up.
#[tokio::test(start_paused = true)]
async fn a_direct_recording_reads_the_broadcast_it_was_given() {
	let (origin, route) = live().await;
	let (_catalog, _media) = publish_vp8(&mut route.broadcast().clone(), video_config());
	let scope = moq_net::Prefixes::from("other".parse::<moq_net::Prefix>().unwrap());
	let held = crate::resolved(&origin, "live").await.broadcast();
	for source in [
		moq_mux::Source::new(origin.consume(), route.broadcast().consume()),
		moq_mux::Source::pinned(origin.consume().scope("", &scope).unwrap(), held),
	] {
		let broadcaster = Broadcaster::spawned(source, Config::default());
		within(broadcaster.ready()).await;
		until_listed(&broadcaster.rendition(Kind::Video, "video0").expect("video"), 2).await;
	}
}

#[tokio::test(start_paused = true)]
async fn a_direct_recording_ends_at_what_it_listed_on_takeover() {
	let origin = produce_origin();
	let old = origin.route("live", Default::default()).unwrap();
	let (_catalog, mut media) = publish_vp8(&mut old.broadcast().clone(), video_config());
	let (broadcaster, driver) = Broadcaster::new(crate::resolved(&origin, "live").await, Config::default());
	tokio::spawn(driver.run());
	let mut events = broadcaster.renditions();
	let Some(renditions::Event::Added(rendition)) = events.next().await.unwrap() else {
		panic!("expected the video rendition");
	};
	until_listed(&rendition, 2).await;
	let mut segments = rendition.segments();

	let _new = origin.route("live", Default::default()).unwrap();
	kio::clock::timeout(Duration::from_secs(5), async {
		while events.next().await.unwrap().is_some() {}
	})
	.await
	.expect("takeover ends the rendition set");

	// The original publisher keeps sending, but its unlisted tail stays out of the recording.
	for micros in [6_000_000, 8_000_000, 10_000_000] {
		media.write(vp8_frame(micros, true)).unwrap();
	}
	for expected in [0, 1] {
		let segment = segments.next().await.unwrap().expect("listed segment");
		assert_eq!(segment.segment, expected);
		assert!(segment.media.is_some());
	}
	assert!(segments.next().await.unwrap().is_none());
	assert!(!broadcaster.is_closed());
}

// A replaced identity's ended playlists keep their URLs: a generation set after the cut would
// otherwise relabel its frozen rows under a run they never belonged to.
#[tokio::test(start_paused = true)]
async fn a_replaced_identity_keeps_its_generation() {
	let (origin, broadcast) = live().await;
	let (_catalog, _media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	let tag = rendition.tag().to_string();
	broadcaster.set_generation(Some("run-1")).unwrap();
	broadcaster.replaced();
	let ended = rendition.media_playlist(None).unwrap().expect("the cut keeps the rows");
	assert!(ended.contains("#EXT-X-ENDLIST"), "{ended}");

	broadcaster.set_generation(Some("run-2")).unwrap();
	assert_eq!(rendition.media_playlist(None).unwrap().as_deref(), Some(ended.as_str()));
	assert!(ended.contains(&format!("\nseg/run-1.{tag}.0.m4s\n")), "{ended}");
}

// A restarted inline-codec publisher can carry new parameter sets under the same catalog, so
// a new generation drops the init built from the old run's media along with its rows.
#[tokio::test(start_paused = true)]
async fn a_new_generation_rebuilds_an_inline_init() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", inline_vp8());
	for micros in [0, 2_000_000, 4_000_000] {
		media.write(vp8_frame(micros, true)).unwrap();
	}

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	within(rendition.playable()).await;
	let old = rendition.latest_init().await.unwrap().expect("init segment");
	broadcaster.set_generation(Some("run-1")).unwrap();
	broadcaster.set_generation(Some("run-2")).unwrap();

	// The new run's keyframes are 640x480 under the same catalog.
	for micros in [6_000_000, 8_000_000, 10_000_000] {
		media
			.write(
				moq_mux::container::Frame::new(
					moq_net::Timestamp::from_micros(micros).unwrap(),
					bytes::Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x80, 0x02, 0xe0, 0x01]),
				)
				.with_keyframe(true),
			)
			.unwrap();
	}
	within(rendition.playable()).await;
	let new = rendition.latest_init().await.unwrap().expect("init segment");
	assert_ne!(new, old, "the new run's init is built from its own media");
	let playlist = rendition.media_playlist(None).unwrap().expect("playable");
	assert_eq!(rendition.init(init_hash(&playlist)).await.unwrap(), Some(new));
}

#[tokio::test(start_paused = true)]
async fn serves_playlist_and_segments_from_the_media() {
	let (origin, broadcast) = live().await;
	// Three GOPs, 2s apart: segments 0 and 1 are complete, segment 2 is the live edge.
	let (_catalog, _media) = publish_vp8(&mut broadcast.broadcast().clone(), inline_vp8());

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster
		.rendition(Kind::Video, "video0")
		.expect("rendition discovered from the catalog");
	within(rendition.playable()).await;

	let master = broadcaster.master_playlist(None);
	assert!(master.contains("video/video0/media.m3u8"), "master lists the rendition");

	let playlist = rendition.snapshot();
	assert_eq!(numbers(&playlist), [0, 1], "the live-edge segment is not listed");
	assert_eq!(playlist.segments[0].duration, Duration::from_secs(2));
	assert_eq!(playlist.target_duration, 4, "twice the interval");
	assert!(!playlist.finished);

	// Without coded dimensions VP8 learns its init from a keyframe, and the playlist names
	// the init by hash, so nothing renders until the init is built.
	assert!(rendition.media_playlist(None).unwrap().is_none());
	let init = rendition.latest_init().await.unwrap().expect("init segment");
	assert_eq!(&init[4..8], b"ftyp");

	let rendered = rendition.media_playlist(None).unwrap().expect("playable");
	let hash = init_hash(&rendered);
	let tag = rendition.tag();
	assert!(rendered.contains(&format!("seg/{tag}.0.m4s\n")));
	assert!(rendered.contains(&format!("seg/{tag}.1.m4s\n")));
	assert_eq!(rendition.init(hash).await.unwrap(), Some(init));
	assert!(rendition.init("0000000000000000").await.unwrap().is_none());

	// The same render, but carrying a credential into every child URL.
	let signed = rendition
		.media_playlist(Some("jwt=abc.def"))
		.unwrap()
		.expect("playable");
	assert!(signed.contains(&format!("#EXT-X-MAP:URI=\"init.{hash}.mp4?jwt=abc.def\"\n")));
	assert!(signed.contains(&format!("seg/{tag}.0.m4s?jwt=abc.def\n")));

	let segment = rendition
		.listed_segment(0)
		.await
		.unwrap()
		.expect("segment fetched on demand");
	assert_eq!(&segment[4..8], b"moof", "a fetched group transmuxes to moof+mdat");

	// The live-edge segment isn't listed yet, and unknown segments miss.
	assert!(rendition.listed_segment(2).await.unwrap().is_none());
	assert!(rendition.listed_segment(99).await.unwrap().is_none());
}

/// Indexing reads every group of the media, but a stats session on the source's origin counts
/// only the catalog and what a client fetches. Requests for a segment another is still
/// fetching, under either of its names, share that fetch and count once.
#[tokio::test(start_paused = true)]
async fn a_metered_source_counts_only_what_clients_fetch() {
	let (origin, broadcast) = live().await;
	// Coded dimensions, so the init builds from the catalog without reading media.
	let (_catalog, mut media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let consumer = origin.consume().with_stats(
		registry
			.tier(moq_net::stats::Tier::default())
			.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer"))),
	);
	let bytes = || -> u64 {
		let traffic = registry.snapshot().traffic();
		traffic.into_iter().map(|(_, _, traffic)| traffic.bytes).sum()
	};
	let resolved = consumer.request("live", None).await.expect("the broadcast resolves");
	let broadcaster = Broadcaster::spawned(moq_mux::Source::new(consumer, resolved), Config::default());
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	until_listed(&rendition, 2).await;
	let indexed = bytes();
	assert!(indexed > 0, "the catalog counts");
	for micros in [6_000_000, 8_000_000, 10_000_000] {
		media.write(vp8_frame(micros, true)).unwrap();
	}
	until_listed(&rendition, 5).await;
	assert_eq!(bytes(), indexed, "indexing every group counts nothing");

	let id = |at| segments::Id {
		generation: None,
		tag: rendition.tag().to_string(),
		at,
	};
	let (by_number, by_time) = (id(segments::At::Sequence(1)), id(segments::At::Pts(2_000)));
	let alone = rendition.segment(&by_number).await.unwrap().expect("segment 1");
	let once = bytes() - indexed;
	assert!(once > 0, "a fetch counts");
	let mut pending = rendition.start_segment(&by_number).unwrap().expect("listed");
	let shared = rendition.segment(&by_time).await.unwrap().expect("segment 1");
	let whole = kio::wait(|waiter| pending.poll_whole(waiter))
		.await
		.unwrap()
		.expect("segment 1");
	assert_eq!((&shared, &whole), (&alone, &alone));
	assert_eq!(bytes() - indexed, 2 * once, "two overlapping requests fetched twice");
}

// A fetched segment's last sample runs to where the next group starts, as its row says,
// rather than to a guess from the framerate.
#[tokio::test(start_paused = true)]
async fn a_segment_ends_where_its_record_says() {
	let (origin, broadcast) = live().await;
	let (_catalog, _media) = publish_vp8(&mut broadcast.broadcast().clone(), video_config());

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	within(rendition.playable()).await;

	// Segment 0 holds a keyframe at 0s and a delta at 1s; segment 1 starts at 2s.
	let segment = rendition.listed_segment(0).await.unwrap().expect("segment 0");
	let timescale = rendition.muxer().unwrap().timescale().as_u64();
	let durations = sample_durations(&segment);
	assert_eq!(durations.len(), 2);
	let total: u64 = durations.iter().map(|d| u64::from(d.expect("explicit duration"))).sum();
	assert_eq!(total, 2 * timescale, "the samples span the whole segment");
}

// A duration marker already times a video group's last sample, so the segment's end is not
// pinned on an earlier sample instead.
#[tokio::test(start_paused = true)]
async fn a_timed_trailing_sample_keeps_its_duration() {
	let (origin, broadcast) = live().await;
	let mut producer = broadcast.broadcast().clone();
	let catalog = hls_catalog(&mut producer);
	let track = producer.create_track("video0", timed()).unwrap();
	let container = moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video);
	let mut media = catalog.video(track, container, video_config()).unwrap();
	media.write(vp8_frame(0, true)).unwrap();
	media.write(vp8_frame(33_000, false)).unwrap();
	// The marker times the delta; the next segment starts on the grid at 2s.
	media
		.cut(Some(moq_net::Timestamp::from_micros(66_000).unwrap()))
		.unwrap();
	media.write(vp8_frame(2_000_000, true)).unwrap();
	media.write(vp8_frame(4_000_000, true)).unwrap();

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	within(rendition.playable()).await;

	let segment = rendition.listed_segment(0).await.unwrap().expect("segment 0");
	let timescale = rendition.muxer().unwrap().timescale().as_u64();
	let frame = Some(u32::try_from(timescale * 33 / 1_000).unwrap());
	assert_eq!(sample_durations(&segment), [frame, frame]);
}

// The DASH half of the fetch-on-demand path: the manifest renders from the same segment
// windows as the HLS playlists (dynamic while live, matching S entries across renditions),
// and $Time$ addressing resolves a segment's pts to the same bytes its number does.
#[tokio::test(start_paused = true)]
async fn serves_dash_manifest_and_time_addressed_segments() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut video = video(&catalog, broadcast.broadcast(), "video0", video_config());
	let mut audio = audio(&catalog, broadcast.broadcast(), "audio0", opus());

	// Video keyframes every 2s cut the segments; audio contributes one group per cut.
	let mut audio_write = |micros: u64| {
		let keyframe = audio.needs_keyframe();
		audio.write(frame(micros, keyframe)).unwrap();
		audio.cut(None).unwrap();
	};
	video.write(frame(0, true)).unwrap();
	audio_write(0);
	video.write(frame(2_000_000, true)).unwrap();
	audio_write(2_000_000);
	video.write(frame(4_000_000, true)).unwrap(); // live edge
	audio_write(4_000_000);

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let video_rendition = broadcaster.rendition(Kind::Video, "video0").expect("video discovered");
	let audio_rendition = broadcaster.rendition(Kind::Audio, "audio0").expect("audio discovered");
	within(video_rendition.playable()).await;
	within(audio_rendition.playable()).await;

	let manifest = broadcaster
		.manifest(None)
		.unwrap()
		.expect("manifest renders once playable");
	assert!(manifest.contains(" type=\"dynamic\""), "live broadcast is dynamic");
	assert!(
		manifest.contains(" availabilityStartTime=\""),
		"pts 0 is anchored by the catalog root clock"
	);
	assert!(manifest.contains("id=\"video/video0\""));
	assert!(manifest.contains("id=\"audio/audio0\""));
	let run = broadcaster.token();
	let video_tag = broadcaster.rendition(Kind::Video, "video0").unwrap().tag().to_string();
	assert!(manifest.contains(&format!("media=\"@{run}/video/video0/seg/{video_tag}.t$Time$.m4s\"")));
	// Both renditions cut the same segment spans (the live edge is not listed).
	assert_eq!(manifest.matches("<S t=\"0\" d=\"2000\"/>").count(), 2, "{manifest}");
	assert_eq!(manifest.matches("<S t=\"2000\" d=\"2000\"/>").count(), 2);
	assert!(
		!manifest.contains("<S t=\"4000\""),
		"the live-edge segment is not listed"
	);
	assert_eq!(manifest.matches("<Period ").count(), 1);

	// A credential rides every child URL, and the init is named by its hash.
	let signed = broadcaster
		.manifest(Some("jwt=abc.def"))
		.unwrap()
		.expect("manifest renders");
	let hash = between(
		&signed,
		&format!("initialization=\"@{run}/video/video0/init."),
		".mp4?jwt=abc.def\"",
	);
	let init = video_rendition.latest_init().await.unwrap().expect("init segment");
	assert_eq!(video_rendition.init(hash).await.unwrap(), Some(init));
	assert!(signed.contains(&format!(
		"media=\"@{run}/video/video0/seg/{video_tag}.t$Time$.m4s?jwt=abc.def\""
	)));

	// $Time$ resolves to the same bytes the number does; unknown times miss.
	let by_time = video_rendition
		.listed_segment_at(2_000)
		.await
		.unwrap()
		.expect("segment fetched by pts");
	let by_number = video_rendition
		.listed_segment(1)
		.await
		.unwrap()
		.expect("segment by number");
	assert_eq!(by_time, by_number);
	assert!(video_rendition.listed_segment_at(999).await.unwrap().is_none());
}

/// The `tfdt` base decode time of a fragment, in its track's timescale.
fn tfdt(fragment: &bytes::Bytes) -> u64 {
	use mp4_atom::DecodeMaybe;

	let mut cursor = std::io::Cursor::new(fragment.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		if let mp4_atom::Any::Moof(moof) = atom {
			return moof.traf[0].tfdt.as_ref().expect("a tfdt").base_media_decode_time;
		}
	}
	panic!("no moof in fragment");
}

/// A segment whose first keyframe lands past its line, a little late or resuming after a pause
/// that a long GOP overran, keeps its grid line in HLS but is timed by its media everywhere else:
/// its DASH `S@t` is its `tfdt`, the `$Time$` URL the manifest advertises fetches it, and its
/// wall-clock time is its first sample's.
#[tokio::test(start_paused = true)]
async fn a_segment_is_timed_by_its_media() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut video = video(&catalog, broadcast.broadcast(), "video0", video_config());
	// Segment 1 starts 50 ms late; the GOP from 4 s overruns segment 3 and segment 4 resumes
	// 1.3 s past its line; 12 s is the live edge.
	for millis in [0, 2_050, 4_000, 9_300, 10_000, 12_000] {
		video.write(frame(millis * 1_000, true)).unwrap();
	}

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("video discovered");
	until_listed(&rendition, 6).await;

	let snapshot = rendition.snapshot();
	let listed: Vec<_> = snapshot
		.segments
		.iter()
		.map(|segment| (segment.segment, segment.duration.as_millis(), segment.gap))
		.collect();
	assert_eq!(
		listed,
		[
			(0, 2_000, false),
			(1, 2_000, false),
			(2, 2_000, false),
			(3, 2_000, true),
			(4, 2_000, false),
			(5, 2_000, false)
		],
		"HLS keeps the grid"
	);
	let first = snapshot.segments[0].program_date_time.expect("a clock");
	let late = snapshot.segments[1].program_date_time.expect("a clock");
	let resumed = snapshot.segments[4].program_date_time.expect("a clock");
	assert_eq!(late.checked_duration_since(first), Some(Duration::from_millis(2_050)));
	assert_eq!(
		resumed.checked_duration_since(first),
		Some(Duration::from_millis(9_300))
	);

	let manifest = broadcaster.manifest(None).unwrap().expect("manifest renders");
	for s in [
		"<S t=\"0\" d=\"2050\"/>",
		"<S t=\"2050\" d=\"1950\"/>",
		"<S t=\"4000\" d=\"5300\"/>",
		"<S t=\"9300\" d=\"700\"/>",
		"<S t=\"10000\" d=\"2000\"/>",
	] {
		assert!(manifest.contains(s), "{s} in {manifest}");
	}

	let timescale = rendition.muxer().unwrap().timescale().as_u64();
	for (time, segment) in [(2_050, 1), (9_300, 4)] {
		let fetched = rendition
			.listed_segment_at(time)
			.await
			.unwrap()
			.expect("the advertised $Time$ resolves");
		assert_eq!(fetched, rendition.listed_segment(segment).await.unwrap().unwrap());
		assert_eq!(tfdt(&fetched), time * timescale / 1_000, "S@t is the tfdt");
	}
	assert!(
		rendition.listed_segment_at(2_000).await.unwrap().is_none(),
		"the grid line names no media"
	);
}

// The catalog root clock times EXT-X-PROGRAM-DATE-TIME and the DASH availabilityStartTime.
#[tokio::test(start_paused = true)]
async fn root_clock_times_playlists_and_manifest() {
	let (origin, broadcast) = live().await;

	// PTS zero at exactly the moq epoch, so every timestamp maps to a fixed string.
	let wall = moq_net::clock::EPOCH;
	let config = catalog_config()
		.with_clock(moq_mux::Clock::at(moq_net::clock::Instant::now(), wall).expect("a representable wall"));
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), config).unwrap();
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	media.write(frame(0, true)).unwrap();
	media.write(frame(2_000_000, true)).unwrap();
	media.write(frame(4_000_000, true)).unwrap(); // live edge

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("video discovered");
	within(rendition.playable()).await;

	let snapshot = rendition.snapshot();
	assert_eq!(snapshot.segments[0].program_date_time, Some(wall));
	let playlist = rendition.media_playlist(None).unwrap().expect("playlist renders");
	assert!(
		playlist.contains("#EXT-X-PROGRAM-DATE-TIME:2020-01-01T00:00:00.000Z\n"),
		"pts 0 maps through the root clock: {playlist}"
	);

	let manifest = broadcaster
		.manifest(None)
		.unwrap()
		.expect("manifest renders once playable");
	assert!(
		manifest.contains(" availabilityStartTime=\"2020-01-01T00:00:00.000Z\""),
		"the manifest anchors at the root clock: {manifest}"
	);
}

// Without a catalog clock the DASH manifest still anchors, estimating pts 0 from the first
// segment's arrival, and playlists simply omit EXT-X-PROGRAM-DATE-TIME.
#[tokio::test(start_paused = true)]
async fn manifest_falls_back_to_arrival_anchor_without_a_clock() {
	let (origin, broadcast) = live().await;

	// Write the catalog directly: a moq-mux catalog producer always advertises its clock, as a
	// publisher on a host whose wall clock is set does.
	let mut snapshot = joined();
	snapshot.video.renditions.insert("video0".to_string(), video_config());
	let mut json = moq_json::snapshot::Config::default();
	json.deltas = false;
	let mut catalog = moq_json::snapshot::Producer::new(
		broadcast
			.broadcast()
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap(),
		json,
	);
	catalog.update(&snapshot, moq_net::Timestamp::ZERO).unwrap();
	let mut media = Gops {
		track: broadcast.broadcast().create_track("video0", timed()).unwrap(),
	};
	for sequence in 0..3 {
		media.gop(sequence);
	}

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("video discovered");
	within(rendition.playable()).await;

	assert_eq!(rendition.snapshot().segments[0].program_date_time, None);
	let playlist = rendition.media_playlist(None).unwrap().expect("playlist renders");
	assert!(!playlist.contains("PROGRAM-DATE-TIME"), "{playlist}");

	let manifest = broadcaster
		.manifest(None)
		.unwrap()
		.expect("manifest renders once playable");
	assert!(
		manifest.contains(" availabilityStartTime=\""),
		"pts 0 is anchored even without a catalog clock"
	);
}

// The playlist copies the root clock when it first sees a rendition, so an fMP4 import must
// not publish its catalog on a provisional clock that the first fragment then re-anchors.
#[tokio::test(start_paused = true)]
async fn fmp4_import_times_playlists_by_the_anchored_clock() {
	// An hour into the encoder's own timeline, a keyframe every 2s.
	let start = 3_600_000_000;
	let muxer = moq_mux::container::fmp4::Muxer::video(&video_config()).unwrap();
	let init = muxer.init().unwrap().expect("a VP8 init from the coded size");
	let mut fragments = Vec::new();
	for i in 0..6u64 {
		let frame = vp8_frame(start + i * 1_000_000, i % 2 == 0);
		fragments.extend_from_slice(&muxer.fragment(i as u32, &[frame], None).unwrap());
	}

	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut import = moq_mux::container::fmp4::Import::new(broadcast.broadcast().clone(), catalog.reserve());
	import.decode(&init).unwrap();

	// Watch before the first fragment, as a live viewer would, so a catalog the moov
	// published on a provisional clock would stick.
	let broadcaster = watch(&origin).await;
	assert!(
		next_event(&mut broadcaster.renditions()).await.is_none(),
		"the moov alone lists no rendition"
	);

	import.decode(&fragments).unwrap();
	let anchored = catalog.snapshot().sync.clock.expect("the catalog advertises a clock");

	kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
		.await
		.expect("a rendition becomes playable");
	let video = catalog
		.snapshot()
		.video
		.renditions
		.into_keys()
		.next()
		.expect("a video rendition");
	let rendition = broadcaster.rendition(Kind::Video, &video).expect("video discovered");
	let playlist = kio::clock::timeout(Duration::from_secs(5), rendition.playlist(None))
		.await
		.expect("a listed segment")
		.unwrap()
		.expect("playlist renders");

	let first = anchored
		.wall_clock(moq_net::Timestamp::from_micros(start).unwrap())
		.unwrap();
	let expected = format!(
		"#EXT-X-PROGRAM-DATE-TIME:{}\n",
		humantime::format_rfc3339_millis(first.into())
	);
	assert!(playlist.contains(&expected), "{expected} in {playlist}");
}

#[tokio::test(start_paused = true)]
async fn a_live_fmp4_import_serves_segments_over_lite07() {
	live_fmp4_segments(Some("moq-lite-07"), false).await;
}

#[tokio::test(start_paused = true)]
async fn lite05_export_serves_and_records_every_group() {
	untimed_export_serves_and_records_every_group("moq-lite-05").await;
}

#[tokio::test(start_paused = true)]
async fn lite06_export_serves_and_records_every_group() {
	untimed_export_serves_and_records_every_group("moq-lite-06").await;
}

async fn untimed_export_serves_and_records_every_group(version: &str) {
	let origin = produce_origin();
	let relay = produce_origin();
	let _sessions = relay_publisher(&origin, &relay, version).await;
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
	catalog
		.mutate(
			|catalog| {
				catalog.video.renditions.insert("video0".into(), inline_vp8());
			},
			None,
		)
		.unwrap();
	let video = broadcast.broadcast().create_track("video0", timed()).unwrap();
	let source = crate::resolved(&relay, "live").await;
	let broadcaster = Broadcaster::spawned(source.clone(), Config::default());
	let Some(renditions::Event::Added(rendition)) = broadcaster.renditions().next().await.unwrap() else {
		panic!("the catalog did not list the rendition");
	};
	let mut preserved = rendition.segments();
	let mut demand = video.demand();
	{
		let mut first = std::pin::pin!(preserved.peek());
		tokio::select! {
			_ = first.as_mut() => panic!("a segment before publishing media"),
			_ = async { while !demand.wanted_changed().await.unwrap() {} } => {}
		}
		// Millisecond group keys, so most keys never hold a group.
		for (pts, frames) in [(0, 2), (1000, 1), (2000, 4), (4000, 2), (5000, 3)] {
			let mut encoded = (0..frames).map(|index| legacy_frame(pts + index * 200, index == 0));
			let mut group = video.append_group(encoded.next().unwrap()).unwrap();
			for frame in encoded {
				group.write_frame(frame).unwrap();
			}
			group.finish().unwrap();
		}
		let first = kio::clock::timeout(Duration::from_secs(5), first).await;
		assert_eq!(first.expect("a listed segment").unwrap().unwrap().segment, 0);
	}
	let copy = source.broadcast().track("video0").unwrap().info().await.unwrap();
	assert_eq!(copy.timescale, None, "{version} must deliver an untimed copy");
	assert!(
		preserved.init().await.unwrap().is_some(),
		"init from an inline keyframe"
	);
	let _video = video.finish().unwrap();
	for (number, count) in [(0, 3), (1, 4), (2, 5)] {
		assert_eq!(preserved.peek().await.unwrap().unwrap().segment, number);
		let segment = preserved.next().await.unwrap().expect("a recorded segment");
		assert_eq!(segment.segment, number);
		let fragment = segment.media.expect("the recording has media");
		let playlist = rendition.playlist(None).await.unwrap().unwrap();
		assert!(playlist.contains(&format!("seg/{}.{number}.m4s\n", rendition.tag())));
		assert_eq!(rendition.listed_segment(number).await.unwrap().unwrap(), fragment);
		assert_eq!(
			rendition.listed_segment_at(number * 2000).await.unwrap().unwrap(),
			fragment
		);
		assert_eq!(sample_durations(&fragment).len(), count);
	}
	assert!(preserved.next().await.unwrap().is_none());
}

/// On a timed copy, a group missing from the feed is asked for again, and placed when the
/// publisher still serves it, else a gap. An untimed copy can't tell it from keys that never held
/// a group, so its segment lists without it, servable or not.
#[tokio::test(start_paused = true)]
async fn a_group_missing_among_sparse_keys_is_recovered_only_when_timed() {
	for (version, servable, samples) in [
		("moq-lite-05", true, Some(2)),
		("moq-lite-06", true, Some(2)),
		("moq-lite-07", true, Some(4)),
		("moq-lite-05", false, Some(2)),
		("moq-lite-06", false, Some(2)),
		("moq-lite-07", false, None),
	] {
		let context = format!("{version}, servable {servable}");
		let origin = produce_origin();
		let relay = produce_origin();
		let _sessions = relay_publisher(&origin, &relay, version).await;
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.insert("video0".into(), video_config());
				},
				None,
			)
			.unwrap();
		let video = broadcast.broadcast().create_track("video0", timed()).unwrap();
		// Two frames a group and two groups a segment, all but the group at 3 s cached.
		let frames = |start: u64| [legacy_frame(start, true), legacy_frame(start + 500, false)];
		const MISSING: u64 = 3_000;
		let requests = video.requests();
		let answer = async {
			// The feed asks for it first, then a timed export once the feed gave up on it.
			let fill = requests.requested_fill().await.unwrap().unwrap();
			let missing = MISSING..MISSING + 1;
			assert_eq!(fill.start().group..fill.end(), missing, "{context}");
			if !servable {
				return fill.drop_groups(missing);
			}
			fill.refuse_groups(missing, moq_net::Error::Stream(moq_net::StreamError::NotSupported));
			if samples != Some(4) {
				return;
			}
			let fill = requests.requested_fill().await.unwrap().unwrap();
			let mut group = fill.accept(MISSING, None).unwrap().expect("still missing");
			for frame in frames(MISSING) {
				group.write_frame(frame).unwrap();
			}
			group.finish().unwrap();
		};
		let source = crate::resolved(&relay, "live").await;
		let broadcaster = Broadcaster::spawned(source, Config::default());
		let Some(renditions::Event::Added(rendition)) = broadcaster.renditions().next().await.unwrap() else {
			panic!("the catalog did not list the rendition");
		};
		let mut segments = rendition.segments();
		let mut demand = video.demand();
		let publish = async {
			while !demand.wanted_changed().await.unwrap() {}
			for start in (0..=6_000).step_by(1_000) {
				let [first, second] = frames(start);
				let mut group = video.append_group(first).unwrap();
				group.write_frame(second).unwrap();
				group.finish().unwrap();
				if start == MISSING {
					video.evict(start);
				}
				kio::clock::sleep(Duration::from_secs(1)).await;
			}
		};
		let read = async {
			for (number, samples) in [(0, Some(4)), (1, samples), (2, Some(4))] {
				let segment = kio::clock::timeout(Duration::from_secs(20), segments.next())
					.await
					.unwrap_or_else(|_| panic!("{context}: segment {number} was never listed"))
					.unwrap()
					.expect("a segment");
				assert_eq!(segment.segment, number, "{context}");
				let read = segment.media.map(|media| sample_durations(&media).len());
				assert_eq!(read, samples, "{context}: segment {number}");
			}
		};
		tokio::join!(publish, read, answer);
	}
}

#[tokio::test(start_paused = true)]
async fn a_live_fmp4_import_serves_segments_to_a_late_edge() {
	live_fmp4_segments(None, true).await;
}

async fn relay_publisher(
	origin: &moq_net::origin::Producer,
	relay: &moq_net::origin::Producer,
	version: &str,
) -> (moq_net::Session, moq_net::Session, moq_net::stats::Registry) {
	let version: moq_net::Version = version.parse().unwrap();
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = moq_net::transport::memory::pair(config);
	let registry = moq_net::stats::Registry::new(Default::default());
	let client = moq_net::Client::new()
		.with_stats(
			registry
				.tier(Default::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static(""))),
		)
		.with_versions(version.into())
		.with_publisher(origin.consume());
	let server = moq_net::Server::new()
		.with_versions(version.into())
		.with_subscriber(relay.clone());
	let (publisher, subscriber) = tokio::join!(
		async {
			let (session, driver) = client
				.connect(moq_net::clock::Instant::now(), client_transport)
				.await
				.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
		async {
			let (session, driver) = server
				.accept(moq_net::clock::Instant::now(), server_transport)
				.await
				.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			session
		}
	);
	(publisher, subscriber, registry)
}

async fn live_fmp4_segments(version: Option<&str>, late: bool) {
	use mp4_atom::{DecodeMaybe, Encode};
	// Reuse the A/V descriptors; opaque samples exercise segment discovery and FETCH,
	// without involving a codec decoder.
	let mut fixture =
		std::io::Cursor::new(include_bytes!("../../../moq-mux/src/container/fmp4/test_data/bbb.mp4").as_slice());
	let mut init = Vec::new();
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut fixture).unwrap() {
		let complete = matches!(atom, mp4_atom::Any::Moov(_));
		atom.encode(&mut init).unwrap();
		if complete {
			break;
		}
	}
	let origin = produce_origin();
	let remote = version.map(|_| produce_origin());
	let _sessions = if let Some((version, remote)) = version.zip(remote.as_ref()) {
		Some(relay_publisher(&origin, remote, version).await)
	} else {
		None
	};
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	settle().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut import = moq_mux::container::fmp4::Import::new(broadcast.broadcast().clone(), catalog.reserve());
	import.decode(&init).unwrap();
	let snapshot = catalog.snapshot();
	let video_muxer =
		moq_mux::container::fmp4::Muxer::video(snapshot.video.renditions.values().next().unwrap()).unwrap();
	let audio_muxer =
		moq_mux::container::fmp4::Muxer::audio(snapshot.audio.renditions.values().next().unwrap()).unwrap();
	let consuming = remote.as_ref().unwrap_or(&origin);
	consuming
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let source = crate::resolved(consuming, "live").await;
	let broadcaster = (!late).then(|| Broadcaster::spawned(source.clone(), Config::default()));
	for i in 0..20u64 {
		let fragment = video_muxer
			.fragment(i as u32, &[vp8_frame(i * 1_000_000, i % 2 == 0)], None)
			.unwrap();
		import.decode(&fragment).unwrap();
		let mut sample = frame(i * 1_000_000, true);
		sample.duration = Some(moq_net::Timestamp::from_secs(1).unwrap());
		let audio = audio_muxer.fragment(i as u32, &[sample], None).unwrap();
		let mut audio = std::io::Cursor::new(audio.as_ref());
		let mut fragment = Vec::new();
		while let Some(mut atom) = mp4_atom::Any::decode_maybe(&mut audio).unwrap() {
			if let mp4_atom::Any::Moof(moof) = &mut atom {
				moof.traf[0].tfhd.track_id = 2;
			}
			atom.encode(&mut fragment).unwrap();
		}
		import.decode(&fragment).unwrap();
		settle().await;
	}
	let broadcaster = broadcaster.unwrap_or_else(|| Broadcaster::spawned(source, Config::default()));
	kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
		.await
		.unwrap();
	for (kind, name) in [
		(
			Kind::Video,
			catalog.snapshot().video.renditions.into_keys().next().unwrap(),
		),
		(
			Kind::Audio,
			catalog.snapshot().audio.renditions.into_keys().next().unwrap(),
		),
	] {
		let rendition = broadcaster.rendition(kind, &name).unwrap();
		kio::clock::timeout(Duration::from_secs(5), rendition.playlist(None))
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let rows = rendition.snapshot().segments;
		assert!(rows.len() >= 2, "multiple completed segments are listed");
		for row in rows {
			assert!(!row.gap, "{kind:?} segment {} lines up", row.segment);
			let media = rendition.numbered(&row.tag, row.segment).await.unwrap();
			assert!(media.is_some(), "listed segment {} must have media", row.segment);
		}
		let mut cursor = rendition.segments();
		let segment = kio::clock::timeout(Duration::from_secs(5), cursor.next())
			.await
			.expect("a live recording produces a media segment")
			.unwrap();
		assert!(segment.is_some(), "the live cursor has media");
	}
}

// A finished broadcast renders a static presentation.
#[tokio::test(start_paused = true)]
async fn dash_manifest_turns_static_when_finished() {
	let (origin, broadcast) = live().await;
	let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	media.write(frame(0, true)).unwrap();
	media.write(frame(2_000_000, true)).unwrap();

	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	within(broadcaster.represented()).await;

	// A clean finish lists the open segment and ends the playlist.
	let _media = media.finish().unwrap();
	catalog.finish().unwrap();

	let deadline = kio::clock::now().saturating_add(Duration::from_secs(5));
	let manifest = loop {
		let manifest = broadcaster.manifest(None).unwrap().expect("manifest renders");
		if manifest.contains(" type=\"static\"") {
			break manifest;
		}
		assert!(kio::clock::now() < deadline, "manifest never turned static");
		kio::clock::sleep(Duration::from_millis(50)).await;
	};
	// The trailing segment runs to the duration marker the finish wrote after its one frame.
	assert!(manifest.contains("<S t=\"0\" d=\"2000\"/>"), "{manifest}");
	assert!(
		manifest.contains("<S t=\"2000\""),
		"the bounded tail is listed: {manifest}"
	);
	assert!(!manifest.contains("presentationTimeOffset"));
	assert!(!manifest.contains("availabilityStartTime"));
}

// Dropping the broadcaster must not truncate a recording in progress. A cursor holds its
// rendition alive, so the rendition's own watcher still lists the final segment once the
// publisher finishes.
#[tokio::test(start_paused = true)]
async fn dropping_the_broadcaster_keeps_a_cursor_drainable() {
	let (origin, broadcast) = live().await;
	let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
	// Segment 0 is complete, while segment 1 stays open until the publisher finishes.
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	media.write(frame(0, true)).unwrap();
	media.write(frame(2_000_000, true)).unwrap();
	media.write(frame(3_000_000, false)).unwrap();

	let (broadcaster, driver) = Broadcaster::new(crate::resolved(&origin, "live").await, Config::default());
	let driving = tokio::spawn(driver.run());
	within(broadcaster.ready()).await;
	let rendition = broadcaster
		.rendition(Kind::Video, "video0")
		.expect("rendition discovered");
	let mut segments = rendition.segments();

	// The recorder drops the broadcaster before finalizing its uploads.
	drop(broadcaster);

	let _media = media.finish().unwrap();
	catalog.finish().unwrap();

	let mut listed = Vec::new();
	while let Some(segment) = kio::clock::timeout(Duration::from_secs(5), segments.next())
		.await
		.expect("the cursor drains without parking")
		.unwrap()
	{
		listed.push((segment.segment, segment.media.is_some()));
	}
	assert_eq!(
		listed,
		[(0, true), (1, true)],
		"the final segment survives dropping the broadcaster"
	);

	// The cursor holds its rendition, and the rendition its share of the driver.
	assert!(!driving.is_finished(), "the driver outlives a held rendition");
	drop((segments, rendition));
	kio::clock::timeout(Duration::from_secs(5), driving)
		.await
		.expect("the driver finishes once the cursor drops")
		.unwrap();
}

/// A one-video-rendition catalog snapshot reconciled by hand, which is what `WatchCatalog`
/// does with each snapshot: the rendition follows its media on its own.
fn export(upstream: &moq_mux::Source, config: &hang::catalog::VideoConfig) -> (renditions::Producer, Arc<Rendition>) {
	let config = config.clone();
	let mut catalog = joined();
	catalog.video.renditions.insert("video0".to_string(), config);
	let renditions = renditions::Producer::spawned(Config::default().window);
	// As a broadcaster does, which holds the broadcast whose catalog lists the renditions.
	upstream.settle();
	renditions.sync(upstream, &catalog);
	let rendition = renditions.get(Kind::Video, "video0").expect("rendition synced");
	(renditions, rendition)
}

/// Write three keyframes of `payload` into `broadcast`'s `video0` track, 2s apart from
/// `start_micros`.
fn write_routed_media(
	broadcast: &mut moq_net::broadcast::Producer,
	payload: &'static [u8],
	start_micros: u64,
) -> moq_mux::container::Producer<moq_mux::catalog::hang::Wire> {
	let track = broadcast.create_track("video0", timed()).unwrap();
	let mut media = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
	);
	for group in 0..3 {
		let micros = start_micros + group * 2_000_000;
		media.write(payload_frame(micros, true, payload)).unwrap();
	}
	media
}

struct Ended {
	rendition: Arc<Rendition>,
	origin: moq_net::origin::Producer,
	_held: Box<dyn std::any::Any>,
}

/// Finish the media before End while retaining its track cache for a late recorder.
async fn ended_rendition(sibling: bool) -> Ended {
	let origin = produce_origin();
	let broadcast = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
	let target = if sibling {
		origin.route("media", moq_net::origin::RouteOptions::default()).unwrap()
	} else {
		broadcast.clone()
	};
	let media = write_routed_media(&mut target.broadcast().clone(), KEYFRAME, 0);
	let media = media.finish().unwrap();
	settle().await;

	let source = crate::resolved(&origin, "live").await;
	let mut config = inline_vp8();
	if sibling {
		config.broadcast = Some(moq_net::path::Relative::new("media").unwrap());
	}
	let (renditions, rendition) = export(&source, &config);
	until_finished(&rendition).await;
	assert!(!rendition.snapshot().segments.is_empty());
	let binding = rendition.poll_media(&kio::Waiter::noop());
	let bound = binding.broadcast().await.unwrap();
	target.broadcast().close();
	bound.closed().await;
	assert!(
		target.broadcast().consume().track("video0").is_err(),
		"new lookups are refused after End"
	);
	Ended {
		rendition,
		origin,
		_held: Box::new((renditions, media, broadcast, target)),
	}
}

// A replacement is readable on a fresh binding, while the old rendition bootstraps
// its first init and drains only the old identity's retained groups.
#[tokio::test(start_paused = true)]
async fn retained_media_after_replacement_keeps_its_original_identity() {
	const NEW: &[u8] = &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x80, 0x02, 0xe0, 0x01];
	for sibling in [false, true] {
		let ended = ended_rendition(sibling).await;
		let path = if sibling { "media" } else { "live" };
		let next = ended
			.origin
			.route(path, moq_net::origin::RouteOptions::default())
			.unwrap();
		let mut media = moq_mux::container::Producer::new(
			next.broadcast().create_track("video0", timed()).unwrap(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
		);
		media.write(payload_frame(0, true, NEW)).unwrap();
		let _finished = media.finish().unwrap();
		settle().await;

		let fresh = crate::resolved(&ended.origin, path).await;
		let mut group = fresh
			.broadcast()
			.track("video0")
			.unwrap()
			.fetch_group(0, None)
			.await
			.unwrap();
		let mut muxer = moq_mux::container::fmp4::Muxer::video(&inline_vp8()).unwrap();
		let frames = muxer.read(&mut group).await.unwrap();
		assert!(frames.iter().any(|frame| frame.payload.as_ref() == NEW));
		let next_init = muxer.init().unwrap().unwrap();
		let old_init = ended.rendition.latest_init().await.unwrap().unwrap();
		assert_ne!(
			old_init, next_init,
			"the old inline init must not acquire replacement geometry"
		);

		let mut cursor = ended.rendition.segments();
		let mut drained = Vec::new();
		while let Some(segment) = cursor.next().await.unwrap() {
			if let Some(media) = &segment.media {
				assert!(contains(media, KEYFRAME));
				assert!(!contains(media, NEW));
			}
			drained.push((segment.segment, segment.media.is_some()));
		}
		assert_eq!(
			drained,
			[(0, true), (1, true), (2, true)],
			"the recorder drains the complete retained tail"
		);
	}
}

// A path published again after its broadcast ended is a brand new broadcast. Renditions
// derived from the old broadcast's catalog must not serve the replacement's media: its group
// numbering restarts, so those bytes would be served under the replaced broadcast's segment
// number, duration, and PROGRAM-DATE-TIME.
#[tokio::test(start_paused = true)]
async fn a_replacement_publisher_is_not_served_under_the_replaced_catalog() {
	const OLD: &[u8] = b"OLDOLDOLDOLDOLDO";
	const NEW: &[u8] = b"NEWNEWNEWNEWNEWN";

	// Publish broadcast "live": a `video0` rendition plus three keyframe groups whose frames
	// carry `payload`, so the two publishers' media differs byte for byte. The returned handle
	// keeps the publisher alive until it is dropped.
	fn publish(origin: &moq_net::origin::Producer, payload: &'static [u8]) -> Box<dyn std::any::Any> {
		let broadcast = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let catalog = hls_catalog(&mut broadcast.broadcast().clone());
		let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
		media.write(payload_frame(0, true, payload)).unwrap();
		media.write(payload_frame(2_000_000, true, payload)).unwrap();
		media.write(payload_frame(4_000_000, true, payload)).unwrap();
		Box::new((broadcast, catalog, media))
	}

	let origin = produce_origin();
	let old = publish(&origin, OLD);
	settle().await;

	// The export binds to the broadcast it reads the catalog from.
	let upstream = crate::resolved(&origin, "live").await;

	// The publisher goes away and comes back before the catalog snapshot is reconciled. That
	// gap is wide in practice: `WatchCatalog` retries a not-yet-written catalog track with
	// backoff, so seconds can pass between resolving the broadcast and syncing its first
	// snapshot. The old broadcast ends first: a path still routed is one broadcast, so a
	// publisher back before then would resume it instead.
	drop(old);
	settle().await;
	let _new = publish(&origin, NEW);
	settle().await;

	let (_renditions, rendition) = export(&upstream, &video_config());
	let _ = kio::clock::timeout(Duration::from_secs(1), rendition.playable()).await;
	let served = rendition.listed_segment(0).await.unwrap();
	if let Some(served) = &served {
		assert!(
			!contains(served, NEW),
			"the replacement publisher's media was served under the replaced broadcast's catalog"
		);
	}
	assert!(
		served.is_none(),
		"the replaced broadcast is closed, so it serves nothing"
	);

	// Control: an export started after the takeover does serve the new publisher's media, so
	// the assertion above is about which identity a rendition is bound to, not about a broadcast
	// that happens to be unreadable.
	let fresh = crate::resolved(&origin, "live").await;
	let (_renditions, rendition) = export(&fresh, &video_config());
	kio::clock::timeout(Duration::from_secs(5), rendition.playable())
		.await
		.expect("the new publisher's media arrives");
	let served = rendition
		.listed_segment(0)
		.await
		.unwrap()
		.expect("the new publisher is servable on its own catalog");
	assert!(
		contains(&served, NEW),
		"the new export serves the new publisher's media"
	);
}

async fn until_finished(rendition: &Rendition) {
	until("the playlist did not end", || rendition.snapshot().finished).await;
}

/// A sibling-media fixture: the catalog broadcast `live` lists `video0`, and its media lives in
/// the sibling broadcast `media`.
struct Sibling {
	origin: moq_net::origin::Producer,
	_live: moq_net::origin::Route,
	upstream: moq_mux::Source,
	config: hang::catalog::VideoConfig,
}

impl Sibling {
	async fn new() -> Self {
		let origin = produce_origin();
		let live = origin
			.route("live", moq_net::origin::RouteOptions::hidden())
			.expect("publish allowed");
		live.announce().expect("publish allowed");
		settle().await;
		let upstream = crate::resolved(&origin, "live").await;
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("media").unwrap());
		Self {
			origin,
			_live: live,
			upstream,
			config,
		}
	}

	/// Publish the sibling's media, unannounced.
	fn media(
		&mut self,
		payload: &'static [u8],
		start_micros: u64,
	) -> (
		moq_net::origin::Route,
		moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
	) {
		let media = self
			.origin
			.route("media", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let track = write_routed_media(&mut media.broadcast().clone(), payload, start_micros);
		(media, track)
	}
}

#[test]
fn cache_keys_require_known_identities() {
	let mut sources = Sources::default();
	assert!(sources.is_empty());
	assert!(!sources.is_shareable());
	let mut source = Source {
		path: moq_net::Path::from_static("live"),
		identity: Some(moq_net::Identity::random()),
	};
	sources.0.insert(source.clone());
	assert!(sources.is_shareable());
	let hashed = std::collections::HashSet::from([sources.clone()]);
	let ordered = std::collections::BTreeSet::from([sources.clone()]);
	assert!(hashed.contains(&sources));
	assert!(ordered.contains(&sources));
	source.identity = None;
	sources.0.insert(source);
	assert!(!sources.is_shareable());
	assert!(!hashed.contains(&sources));
	assert!(!ordered.contains(&sources));
}

#[tokio::test(start_paused = true)]
async fn catalog_init_precedes_the_sibling_binding() {
	let test = Sibling::new().await;
	let (_set, rendition) = export(&test.upstream, &test.config);
	assert!(rendition.poll_resolved(&kio::Waiter::noop()).is_pending());
	let hash = rendition.representation().unwrap().unwrap().init;
	let (_, sources) = rendition.init_with_sources(&hash).await.unwrap().unwrap();
	assert_eq!(sources.0, [Source::new(test.upstream.broadcast().info())].into());
}

#[tokio::test(start_paused = true)]
async fn empty_ended_playlist_names_its_binding() {
	let test = Sibling::new().await;
	let (_set, rendition) = export(&test.upstream, &video_config());
	rendition.end();
	let (body, sources) = rendition.media_playlist_with_sources(None).unwrap().unwrap();
	assert!(body.contains("#EXT-X-ENDLIST"));
	assert!(!body.contains("#EXTINF"));
	assert_eq!(sources.0, [Source::new(test.upstream.broadcast().info())].into());
}

#[tokio::test(start_paused = true)]
async fn sources_follow_the_listed_rows_across_publisher_replacement() {
	let mut test = Sibling::new().await;
	let (old, track) = test.media(b"old publisher", 0);
	let _old_track = track.finish().unwrap();
	old.announce().unwrap();
	let (set, previous) = export(&test.upstream, &test.config);
	until_finished(&previous).await;
	let first = Source::new(crate::resolved(&test.origin, "media").await.broadcast().info());
	assert_eq!(first.path.as_str(), "media");
	let (_, sources) = previous.playlist_with_sources(None).await.unwrap().unwrap();
	assert_eq!(sources.0, [first.clone()].into());

	// A fresh catalog at the media path lists its new publisher's local track.
	old.broadcast().close();
	let (new, track) = test.media(b"new publisher", 6_000_000);
	let _new_track = track.finish().unwrap();
	new.announce().unwrap();
	let local = crate::resolved(&test.origin, "media").await;
	let second = Source::new(local.settle().info());
	assert_eq!(first.path, second.path);
	assert_ne!(first.identity, second.identity);
	let mut catalog = joined();
	catalog.video.renditions.insert("video0".into(), video_config());
	set.sync(&local, &catalog);
	let current = set.get(Kind::Video, "video0").unwrap();
	until_finished(&current).await;
	let (body, sources) = current.media_playlist_with_sources(None).unwrap().unwrap();
	assert_eq!(sources.0, [first.clone(), second.clone()].into());
	assert_ne!(
		previous.resolved_tag(),
		current.resolved_tag(),
		"sibling and local publishers get distinct segment tags"
	);
	for (owner, number, source, payload) in [
		(&previous, 0, first, b"old publisher"),
		(&current, 3, second, b"new publisher"),
	] {
		let tag = owner.resolved_tag();
		assert!(body.contains(&format!("seg/{tag}.{number}.m4s")), "{body}");
		let id = segments::Id {
			generation: None,
			tag: tag.to_string(),
			at: segments::At::Sequence(number),
		};
		let (bytes, sources) = current.segment_with_sources(&id).await.unwrap().unwrap();
		assert!(contains(&bytes, payload));
		assert_eq!(sources.0, [source].into());
	}
}

// A bound sibling ends the playlist while its retained rows drain. Another publisher at
// that path is never bound, so its bytes cannot answer the old rows.
#[tokio::test(start_paused = true)]
async fn a_replaced_sibling_ends_the_rendition() {
	const OLD: &[u8] = b"OLDOLDOLDOLDOLDO";
	const NEW: &[u8] = b"NEWNEWNEWNEWNEWN";

	let mut test = Sibling::new().await;
	let (old_media, old_track) = test.media(OLD, 0);
	settle().await;
	let (_renditions, rendition) = export(&test.upstream, &test.config);
	old_media.announce().unwrap();
	kio::clock::timeout(Duration::from_secs(5), rendition.playable())
		.await
		.expect("the media reaches the rendition");
	let served = rendition
		.listed_segment(0)
		.await
		.unwrap()
		.expect("the original sibling is servable");
	assert!(contains(&served, OLD), "the first hop serves the original publisher");
	let mut early = rendition.segments();
	assert_eq!(early.next().await.unwrap().unwrap().discontinuity, 0);

	drop((old_media, old_track));
	until_finished(&rendition).await;
	let served = rendition
		.listed_segment(0)
		.await
		.unwrap()
		.expect("the retained old segment drains");
	assert!(contains(&served, OLD));
	while let Some(segment) = early.next().await.unwrap() {
		assert!(contains(&segment.media.expect("old media, not a gap"), OLD));
	}
	let before = rendition.snapshot().segments.len();

	// A publisher serving the path afterwards is never bound.
	let (new_media, _new_track) = test.media(NEW, 6_000_000);
	new_media.announce().unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	let snapshot = rendition.snapshot();
	assert_eq!(snapshot.segments.len(), before, "nothing of the replacement is listed");
	assert!(snapshot.finished);
}

// A recorder waiting at the live edge ends when the bound sibling ends, with nothing else
// (a playlist request) touching the rendition.
#[tokio::test(start_paused = true)]
async fn a_cursor_at_the_edge_ends_when_its_sibling_ends() {
	const OLD: &[u8] = b"OLDOLDOLDOLDOLDO";

	let mut test = Sibling::new().await;
	let (media, _track) = test.media(OLD, 0);
	settle().await;
	let (_renditions, rendition) = export(&test.upstream, &test.config);
	media.announce().unwrap();
	kio::clock::timeout(Duration::from_secs(5), rendition.playable())
		.await
		.expect("the media reaches the rendition");

	let mut cursor = rendition.segments();
	loop {
		match kio::clock::timeout(Duration::from_secs(1), cursor.next()).await {
			Ok(Ok(Some(_))) => continue,
			Err(_) => break,
			other => panic!(
				"the cursor waits at the live edge: {:?}",
				other.map(|r| r.map(|s| s.is_some()))
			),
		}
	}

	// Only the sibling broadcast goes.
	drop(media);
	let end = kio::clock::timeout(Duration::from_secs(5), cursor.next())
		.await
		.expect("the cursor wakes when its sibling ends")
		.unwrap();
	assert!(end.is_none(), "the cursor ends with its sibling");
}

// A sibling not yet announced when the rendition binds it is waited for: the binding resolves
// on the sibling's first announcement, and its media is listed then.
#[tokio::test(start_paused = true)]
async fn a_sibling_announced_after_export_start_is_bound() {
	const OLD: &[u8] = b"OLDOLDOLDOLDOLDO";

	let mut test = Sibling::new().await;
	let (media, _track) = test.media(OLD, 0);
	settle().await;
	let (_renditions, rendition) = export(&test.upstream, &test.config);
	assert!(
		kio::clock::timeout(Duration::from_secs(1), rendition.playable())
			.await
			.is_err(),
		"nothing is listed before the sibling resolves"
	);

	media.announce().unwrap();
	kio::clock::timeout(Duration::from_secs(5), rendition.playable())
		.await
		.expect("the sibling's media is listed once it resolves");
	let served = rendition
		.listed_segment(0)
		.await
		.unwrap()
		.expect("the late sibling is servable");
	assert!(contains(&served, OLD));
}

// Dropping the broadcaster must release its renditions even when a cursor (and an
// `Arc<Rendition>` it was handed) outlives it.
#[tokio::test(start_paused = true)]
async fn dropping_the_broadcaster_releases_its_renditions() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	media.write(frame(0, true)).unwrap();
	media.write(frame(2_000_000, true)).unwrap();

	let broadcaster = watch(&origin).await;

	let mut renditions = broadcaster.renditions();
	let added = kio::clock::timeout(Duration::from_secs(5), renditions.next())
		.await
		.expect("a rendition is discovered");
	let Ok(Some(renditions::Event::Added(_rendition))) = added else {
		panic!("expected an Added event");
	};

	// The cursor and the handed-out rendition both outlive the broadcaster.
	drop(broadcaster);

	let next = kio::clock::timeout(Duration::from_secs(5), renditions.next())
		.await
		.expect("the cursor resolves after the broadcaster drops");
	assert!(
		matches!(next, Ok(Some(renditions::Event::Removed { .. }))),
		"dropping the broadcaster releases its renditions to a live cursor"
	);

	// ...and the cursor then reaches a terminal state rather than parking.
	let ended = kio::clock::timeout(Duration::from_secs(5), renditions.next())
		.await
		.expect("the cursor terminates after the broadcaster drops");
	assert!(matches!(ended, Err(crate::Error::IncompleteRecording)));
}

// The recording path: the renditions cursor yields the video rendition, its segment cursor
// yields each finalized segment with its media, and losing the publisher fails both cursors
// instead of completing a truncated recording.
#[tokio::test(start_paused = true)]
async fn record_cursors_yield_renditions_and_segments() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	// Segments 0 and 1 are complete; segment 2 is the live edge until the publisher drops.
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	media.write(frame(0, true)).unwrap();
	media.write(frame(2_000_000, true)).unwrap();
	media.write(frame(4_000_000, true)).unwrap();

	let broadcaster = watch(&origin).await;

	let mut renditions = broadcaster.renditions();
	let rendition = match kio::clock::timeout(Duration::from_secs(5), renditions.next())
		.await
		.expect("a rendition is discovered")
		.unwrap()
	{
		Some(renditions::Event::Added(rendition)) => rendition,
		other => panic!("expected an Added event, got {:?}", other.is_some()),
	};
	assert_eq!(rendition.kind, Kind::Video);
	assert_eq!(rendition.name, "video0");

	let mut segments = rendition.segments();
	assert!(segments.init().await.unwrap().is_some(), "init is buildable");

	// Peeking reports the segment's metadata and wire bytes before its media is built, without
	// advancing.
	let peek = segments.peek().await.unwrap().expect("a segment, not end");
	let feed = media.track().subscription().expect("recording holds the feed");
	assert_eq!(feed.ranges[0].order, moq_net::track::Order::Ascending);
	assert_eq!(peek.segment, 0);
	assert_eq!(peek.bytes, 5, "one 4-byte frame and its 1-byte timestamp");
	assert_eq!(peek.duration, Duration::from_secs(2));
	assert_eq!(peek.discontinuity, 0);

	let first = kio::clock::timeout(Duration::from_secs(5), segments.next())
		.await
		.expect("first segment finalizes")
		.unwrap()
		.expect("a segment, not end");
	assert_eq!(first.segment, 0);
	let fragment = first.media.expect("media, not a gap");
	assert_eq!(&fragment[4..8], b"moof", "the segment carries its transmuxed media");
	assert_eq!(first.duration, Duration::from_secs(2));
	assert_eq!(first.discontinuity, 0, "a clean start is not a discontinuity");

	let second = segments.next().await.unwrap().expect("second segment");
	assert_eq!(second.segment, 1);
	assert_eq!(second.discontinuity, 0, "consecutive segments are continuous");

	// Tear down the publisher. The media ends abruptly, so the cursor fails rather than end
	// as if the recording were complete.
	drop((catalog, media));
	broadcast.broadcast().close();

	let end = kio::clock::timeout(Duration::from_secs(5), segments.next())
		.await
		.expect("segment cursor resolves after the source is lost");
	// The record and catalog watchers race to see the close; either fails the recording.
	assert!(
		matches!(
			end,
			Err(crate::Error::MediaFailed { .. } | crate::Error::CatalogFailed { .. })
		),
		"an abrupt end fails the recording: {:?}",
		end.map(|segment| segment.map(|segment| segment.segment))
	);

	// The renditions cursor also fails when the source closes abruptly.
	let ended = kio::clock::timeout(Duration::from_secs(5), renditions.next())
		.await
		.expect("renditions cursor resolves");
	assert!(ended.is_err(), "an abrupt broadcast close fails the renditions cursor");
}

/// A media track written by hand: one keyframe group at each pts given.
pub(super) struct Gops {
	track: moq_net::track::Producer,
}

impl Gops {
	/// Write the group starting at `pts_ms` with a keyframe there and, when `frames` is more
	/// than one, that many frames a tenth of the interval apart.
	pub(super) fn group(&mut self, pts_ms: u64, frames: u64) {
		let mut group: Option<moq_net::group::Producer> = None;
		for index in 0..frames.max(1) {
			let micros = (pts_ms + index * INTERVAL.as_millis() as u64 / 10) * 1_000;
			let frame = vp8_frame(micros, index == 0);
			let frame = hang::container::Frame {
				timestamp: frame.timestamp,
				payload: frame.payload,
			};
			match &mut group {
				Some(group) => frame.write_to(group).unwrap(),
				None => group = Some(create_with(&self.track, frame)),
			}
		}
		group.unwrap().finish().unwrap();
	}

	/// Write the group at `pts_ms` with a single keyframe.
	fn at(&mut self, pts_ms: u64) {
		self.group(pts_ms, 1);
	}

	/// Write the group at `pts_ms` with a single keyframe declaring a `width`x`height`
	/// picture in band.
	pub(super) fn sized(&mut self, pts_ms: u64, size: (u16, u16)) {
		self.sized_until(pts_ms, size, None);
	}

	/// [`sized`](Self::sized), declaring a GROUP_END at `end_ms` when given.
	fn sized_until(&mut self, pts_ms: u64, size: (u16, u16), end_ms: Option<u64>) {
		let group = self.sized_open(pts_ms, size);
		match end_ms {
			Some(end) => group.finish_at(end).unwrap(),
			None => group.finish().unwrap(),
		};
	}

	/// Start the group at `pts_ms` with a single keyframe declaring a `width`x`height` picture
	/// in band, leaving it open.
	fn sized_open(&mut self, pts_ms: u64, (width, height): (u16, u16)) -> moq_net::group::Producer {
		let mut payload = KEYFRAME.to_vec();
		payload[6..8].copy_from_slice(&width.to_le_bytes());
		payload[8..10].copy_from_slice(&height.to_le_bytes());
		create_with(
			&self.track,
			hang::container::Frame {
				timestamp: moq_net::Timestamp::from_micros(pts_ms * 1_000).unwrap(),
				payload: payload.into(),
			},
		)
	}

	/// Write the `index`th GOP at `2 * index` seconds: one GOP per grid line.
	fn gop(&mut self, index: u64) {
		self.at(index * INTERVAL.as_millis() as u64);
	}

	/// Start the group at `pts_ms` with a keyframe, leaving it open for more frames.
	fn open(&mut self, pts_ms: u64) -> moq_net::group::Producer {
		let frame = vp8_frame(pts_ms * 1_000, true);
		create_with(
			&self.track,
			hang::container::Frame {
				timestamp: frame.timestamp,
				payload: frame.payload,
			},
		)
	}

	/// The publisher drops the track unfinished, as when it loses its session.
	fn cut(self) {
		drop(self);
	}

	/// The track ends cleanly, staying retained while the handle lives.
	fn finish(&mut self) {
		drop(self.track.clone().finish().unwrap());
	}
}

/// Renditions over hand-published media groups, reconciled the way `WatchCatalog` does, on a
/// two-second join interval.
pub(super) struct Groups {
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::hang::Catalog,
	renditions: renditions::Producer,
}

impl Groups {
	/// `video0` and `video1` renditions.
	fn new() -> Self {
		Self::with(&["video0", "video1"], &[])
	}

	/// `video` and `audio` renditions, each with its own media track.
	pub(super) fn with(video: &[&str], audio: &[&str]) -> Self {
		Self::joined(video, audio, INTERVAL)
	}

	/// [`with`](Self::with), on a join interval of `interval`.
	fn joined(video: &[&str], audio: &[&str], interval: Duration) -> Self {
		let mut catalog = joined();
		catalog.sync.interval = Some(interval);
		for name in video {
			let config = video_config();
			catalog.video.renditions.insert(name.to_string(), config);
		}
		for name in audio {
			let config = opus();
			catalog.audio.renditions.insert(name.to_string(), config);
		}
		let broadcast = moq_net::broadcast::Info::new().produce();
		let renditions = Self::export(&broadcast, &catalog);
		Self {
			broadcast,
			catalog,
			renditions,
		}
	}

	fn export(
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::hang::Catalog,
	) -> renditions::Producer {
		let renditions = renditions::Producer::spawned(Config::default().window);
		renditions.sync(&Self::source(broadcast), catalog);
		renditions
	}

	fn source(broadcast: &moq_net::broadcast::Producer) -> moq_mux::Source {
		moq_mux::Source::new(produce_origin().consume(), broadcast.consume())
	}

	/// Reconcile the current catalog again.
	fn sync(&self) {
		self.renditions.sync(&Self::source(&self.broadcast), &self.catalog);
	}

	/// Another exporter over the same media: a second edge, or one a fresh viewer starts.
	fn join(&self) -> Self {
		Self {
			broadcast: self.broadcast.clone(),
			catalog: self.catalog.clone(),
			renditions: Self::export(&self.broadcast, &self.catalog),
		}
	}

	/// Publish `track`'s media, written group by group.
	pub(super) fn publish(&self, track: &str) -> Gops {
		Gops {
			track: self.broadcast.create_track(track, timed()).unwrap(),
		}
	}

	pub(super) fn rendition(&self, name: &str) -> Arc<Rendition> {
		self.renditions
			.get(Kind::Video, name)
			.or_else(|| self.renditions.get(Kind::Audio, name))
			.unwrap()
	}

	/// Wait until `name` lists segment `last`.
	async fn listed(&self, name: &str, last: u64) -> playlist::Snapshot {
		for _ in 0..500 {
			let snapshot = self.rendition(name).snapshot();
			if snapshot.segments.last().is_some_and(|s| s.segment >= last) {
				return snapshot;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
		let listed = numbers(&self.rendition(name).snapshot());
		panic!("{name} never listed segment {last}: {listed:?}");
	}

	/// Wait until `name`'s playlist ends.
	async fn finished(&self, name: &str) -> playlist::Snapshot {
		for _ in 0..500 {
			let snapshot = self.rendition(name).snapshot();
			if snapshot.finished {
				return snapshot;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
		panic!("{name} never ended");
	}

	/// Wait until `name`'s playlist fails, returning the error it answers.
	async fn failed(&self, name: &str) -> crate::Error {
		failed(&self.rendition(name)).await
	}

	/// Drain `name`'s recording cursor, which must end rather than park, returning the
	/// segments it yielded and how it ended.
	async fn drain(&self, name: &str) -> (Vec<u64>, crate::Result<()>) {
		let mut segments = self.rendition(name).segments();
		let mut drained = Vec::new();
		let end = kio::clock::timeout(Duration::from_secs(5), async {
			loop {
				match segments.next().await {
					Ok(Some(segment)) => drained.push(segment.segment),
					Ok(None) => return Ok(()),
					Err(err) => return Err(err),
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{name}'s cursor parked"));
		if end.is_err() {
			assert!(segments.next().await.is_err(), "{name}'s cursor ended after failing");
		}
		(drained, end)
	}

	/// Drain `name`'s recording cursor, which must answer a media failure once drained,
	/// returning the segments it yielded first.
	async fn drain_failed(&self, name: &str) -> Vec<u64> {
		let (drained, end) = self.drain(name).await;
		assert!(matches!(end, Err(crate::Error::MediaFailed { .. })), "{end:?}");
		drained
	}
}

/// Wait until `rendition`'s playlist fails, returning the error it answers.
async fn failed(rendition: &Rendition) -> crate::Error {
	for _ in 0..500 {
		if let Err(err) = rendition.try_snapshot() {
			assert!(matches!(err, crate::Error::MediaFailed { .. }), "{err}");
			return err;
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	panic!("{} never failed", rendition.name);
}

#[tokio::test(start_paused = true)]
async fn a_segment_cursor_rejects_an_unfinished_window() {
	let test = Groups::new();
	let rendition = test.rendition("video0");
	let mut cursor = rendition.segments();
	rendition.close();
	assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));
	assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));
}

#[tokio::test(start_paused = true)]
async fn a_failed_catalog_fails_unfinished_segment_windows() {
	let test = Groups::new();
	let rendition = test.rendition("video0");
	let mut segments = rendition.segments();
	test.renditions.finish(Err(crate::Error::Moq(moq_net::Error::Stream(
		moq_net::StreamError::Unroutable,
	))));
	// Wrapped, so a recorder can tell the final failure from a retryable fetch error.
	for _ in 0..2 {
		let Err(err) = segments.next().await else {
			panic!("a failed catalog ends the cursor");
		};
		assert!(
			matches!(&err, crate::Error::CatalogFailed { source } if matches!(**source, crate::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unroutable)))),
			"{err}"
		);
	}
	// A rendition created after the failure starts failed.
	assert!(test.renditions.failure().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_slow_cursor_refuses_evicted_rows_before_its_first_read() {
	let test = Groups::with(&["video0"], &[]);
	let rendition = test.rendition("video0");
	let mut slow = rendition.segments();
	let mut video0 = test.publish("video0");
	for sequence in 0..21 {
		video0.gop(sequence);
	}
	assert!(test.listed("video0", 19).await.media_sequence > 0);
	assert!(matches!(slow.next().await, Err(crate::Error::RecordingLagged)));
	assert!(matches!(slow.next().await, Err(crate::Error::RecordingLagged)));
}

// A failed media track is not retried, and never papered over with gaps or ended as if
// complete: its own listings answer the error, and it leaves the broadcast-wide ones, so new
// players start on a sibling, which goes on.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_leaves_the_manifest_and_master() {
	let (origin, broadcast) = live().await;
	let mut catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let names = ["video0", "video1"];
	catalog
		.mutate(
			|catalog| {
				let listed = names.map(|name| (name.to_string(), video_config()));
				catalog.video.renditions.extend(listed);
			},
			None,
		)
		.unwrap();
	let [mut video0, mut video1] = names.map(|name| Gops {
		track: broadcast.broadcast().create_track(name, timed()).unwrap(),
	});
	for sequence in 0..4 {
		video0.gop(sequence);
		video1.gop(sequence);
	}
	let broadcaster = watch(&origin).await;
	broadcaster.advertised().await;
	let [healthy, broken] = names.map(|name| broadcaster.rendition(Kind::Video, name).unwrap());
	for rendition in [&healthy, &broken] {
		until_listed(rendition, 3).await;
	}
	let before = broadcaster.manifest(None).unwrap().expect("both renditions are listed");
	assert!(before.contains("id=\"video/video1\""), "{before}");
	assert!(broadcaster.master_playlist(None).contains("video/video1/"));

	video1.cut();
	failed(&broken).await;
	assert!(broken.media_playlist(None).is_err() && broken.representation().is_err());
	assert!(broken.failed_alone());
	video0.gop(4);
	until_listed(&healthy, 4).await;
	assert!(!healthy.snapshot().finished, "the other rendition goes on");
	let manifest = broadcaster.manifest(None).unwrap().expect("the sibling stays listed");
	let master = broadcaster.master_playlist(None);
	for listing in [manifest, master] {
		assert!(listing.contains("video/video0"), "{listing}");
		assert!(!listing.contains("video/video1"), "{listing}");
	}
}

// A playlist request waiting for its first row answers media that fails before one, rather
// than timing out as not found or, without a router's timeout, waiting forever.
#[tokio::test(start_paused = true)]
async fn a_pending_playlist_answers_a_media_failure() {
	let test = Groups::new();
	let video1 = test.publish("video1");
	let rendition = test.rendition("video1");
	let pending = tokio::spawn(async move { rendition.playlist(None).await });
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!pending.is_finished(), "nothing is listed yet");

	video1.cut();
	let answer = kio::clock::timeout(Duration::from_secs(5), pending).await;
	let err = answer.expect("the failure wakes the request").unwrap().unwrap_err();
	assert!(matches!(err, crate::Error::MediaFailed { .. }), "{err}");
}

// A media subscription still waiting on its track fails with the broadcast, so nothing parks,
// and media never read is not listed as an empty finished recording.
#[tokio::test(start_paused = true)]
async fn a_pending_media_subscription_ends_with_the_broadcast() {
	let test = Groups::new();
	// A handler keeps the unpublished tracks' requests waiting rather than refused.
	let _handler = test.broadcast.requests();
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert!(!test.rendition("video0").snapshot().finished);

	test.broadcast.close();
	test.failed("video0").await;
	assert!(test.drain_failed("video0").await.is_empty());
}

// A live segment lists once a frame of the group after it passes the next line, not once the
// group after that starts: off the grid, that is a whole GOP sooner.
#[tokio::test(start_paused = true)]
async fn a_segment_lists_once_the_next_group_passes_its_line() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	let frame = |group: &mut moq_net::group::Producer, pts_ms: u64| {
		let frame = vp8_frame(pts_ms * 1_000, false);
		hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		}
		.write_to(group)
		.unwrap();
	};
	// Group 0 holds line 2s, so it is segment 1; group 1 may still end before line 4s.
	video0.at(500);
	let mut next = video0.open(2_500);
	frame(&mut next, 3_900);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(
		test.rendition("video0").snapshot().segments.is_empty(),
		"group 1 may still end before 4s and join segment 1"
	);

	frame(&mut next, 4_100);
	let snapshot = test.listed("video0", 1).await;
	let listed: Vec<_> = snapshot.segments.iter().map(|s| (s.segment, s.duration)).collect();
	assert_eq!(listed, [(1, Duration::from_millis(2_000))], "group 2 never started");
	drop(next);

	// A CMAF group carried whole in one fragment passes the line in its first frame.
	let muxer = moq_mux::container::fmp4::Muxer::video(&video_config()).unwrap();
	let mut config = video_config();
	config.container = hang::catalog::Container::Cmaf {
		init: muxer.init().unwrap().expect("a VP8 init from the coded size"),
	};
	let mut catalog = joined();
	catalog.sync.interval = Some(INTERVAL);
	catalog.video.renditions.insert("video0".to_string(), config);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let test = Groups {
		renditions: Groups::export(&broadcast, &catalog),
		broadcast,
		catalog,
	};
	let track = test.broadcast.create_track("video0", timed()).unwrap();
	// Samples 100ms apart from `pts_ms` up to `last_ms`, in one fragment.
	let fragment = |sequence: u64, pts_ms: u64, last_ms: u64| {
		let frames: Vec<_> = (pts_ms..=last_ms)
			.step_by(100)
			.map(|ms| vp8_frame(ms * 1_000, ms == pts_ms))
			.collect();
		let bytes = muxer.fragment(sequence as u32, &frames, None).unwrap();
		track
			.append_group(Frame::new(frames[0].timestamp, bytes))
			.unwrap()
			.finish()
			.unwrap();
	};
	fragment(0, 500, 2_400);
	fragment(1, 2_500, 4_400);
	let snapshot = test.listed("video0", 1).await;
	let listed: Vec<_> = snapshot.segments.iter().map(|s| (s.segment, s.duration)).collect();
	assert_eq!(listed, [(1, Duration::from_millis(2_000))], "group 2 never started");
}

mod long_gop;

// A recording refuses a listed segment whose media is gone, but reports a grid slot the
// rendition holds nothing for (after an overrun) as a gap that keeps its number, so a recorder
// can tell it from rows it missed.
#[tokio::test(start_paused = true)]
async fn a_recording_refuses_missing_media_but_reports_gaps() {
	let test = Groups::new();
	let mut video0 = test.publish("video0");
	let mut video1 = test.publish("video1");
	video0.at(0);
	video0.at(2_000);
	let lost = video0.open(2_500);
	video0.at(3_000);
	video0.at(4_000);
	video0.finish();
	// A group running from 0 to 7s overruns slots 1 and 2.
	video1.at(0);
	video1.at(7_000);
	video1.finish();
	// Group 2 fails once the watch read it, so segment 1, from groups 1 to 3, can't be served
	// whole.
	kio::clock::sleep(Duration::from_millis(10)).await;
	lost.abort();
	test.finished("video0").await;

	let rendition = test.rendition("video0");
	let mut cursor = rendition.segments();
	assert_eq!(cursor.next().await.unwrap().unwrap().segment, 0);
	assert!(matches!(
		cursor.next().await,
		Err(crate::Error::SegmentUnavailable { segment: 1 })
	));
	assert!(matches!(
		cursor.next().await,
		Err(crate::Error::SegmentUnavailable { segment: 1 })
	));

	let snapshot = test.finished("video1").await;
	assert_eq!(gaps(&snapshot), [1, 2]);
	let rendition = test.rendition("video1");
	assert!(
		rendition.listed_segment(1).await.unwrap().is_none(),
		"a gap is never fetched"
	);
	let mut cursor = rendition.segments();
	let mut next = async || {
		let segment = cursor.next().await.unwrap().unwrap();
		(segment.segment, segment.media.is_some())
	};
	assert_eq!(next().await, (0, true));
	assert_eq!(next().await, (1, false));
	assert_eq!(next().await, (2, false));
	assert_eq!(next().await, (3, true));
	assert!(cursor.next().await.unwrap().is_none());
}

// A cursor opened mid-broadcast lists rows whose media the source already dropped: it starts at
// the oldest segment it can still record instead of refusing the first, having omitted nothing.
#[tokio::test(start_paused = true)]
async fn a_late_cursor_starts_after_media_the_source_dropped() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	let lost = video0.open(0);
	for pts in [2_000, 4_000, 6_000] {
		video0.at(pts);
	}
	lost.abort();
	test.listed("video0", 2).await;

	let mut cursor = test.rendition("video0").segments();
	assert_eq!(cursor.peek().await.unwrap().unwrap().segment, 1);
	assert_eq!(cursor.next().await.unwrap().unwrap().segment, 1);
	assert_eq!(cursor.next().await.unwrap().unwrap().segment, 2);
}

// A cursor skips only rows listed before it opened: media lost from a row listed later is a loss
// it would omit, so it fails the recording.
#[tokio::test(start_paused = true)]
async fn a_late_cursor_refuses_media_lost_after_it_opened() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	let dropped = video0.open(0);
	let lost = video0.open(2_000);
	// A segment is listed once its last group ended, here by failing once the watch read it.
	kio::clock::sleep(Duration::from_millis(10)).await;
	dropped.abort();
	test.listed("video0", 0).await;
	let mut cursor = test.rendition("video0").segments();
	video0.at(4_000);
	lost.abort();
	video0.finish();
	test.finished("video0").await;

	assert!(matches!(
		cursor.next().await,
		Err(crate::Error::SegmentUnavailable { segment: 1 })
	));
}

// Yielding a gap commits the cursor as yielding media does: a later row whose media is gone is
// a loss it would omit, even one listed before it opened, so it fails rather than skip it.
#[tokio::test(start_paused = true)]
async fn a_cursor_never_skips_media_after_a_gap() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	// Segments 0 and 3 lose their media before the cursor opens, and group 0 overruns slots 1
	// and 2. Each group fails only once the watch read it, so its segment is still listed.
	let first = video0.open(0);
	let lost = video0.open(6_000);
	video0.at(8_000);
	video0.at(10_000);
	kio::clock::sleep(Duration::from_millis(10)).await;
	first.abort();
	kio::clock::sleep(Duration::from_millis(10)).await;
	lost.abort();
	video0.finish();
	let snapshot = test.finished("video0").await;
	assert_eq!(gaps(&snapshot), [1, 2]);

	let mut cursor = test.rendition("video0").segments();
	let mut next = async || cursor.next().await.map(|s| s.map(|s| (s.segment, s.media.is_some())));
	assert_eq!(
		next().await.unwrap(),
		Some((1, false)),
		"segment 0's media was gone when it opened"
	);
	assert_eq!(next().await.unwrap(), Some((2, false)));
	assert!(matches!(
		next().await,
		Err(crate::Error::SegmentUnavailable { segment: 3 })
	));
}

// A publisher dropping a listed group it must fetch again, before the read or while a cursor
// already waits on it, with the broadcast still live, is a missing row: one listed before the
// cursor opened is skipped rather than failing the recording, whatever error the drop names.
#[tokio::test(start_paused = true)]
async fn a_dropped_group_is_a_missing_row() {
	for mid_read in [false, true] {
		let test = Groups::with(&["video0"], &[]);
		let mut video0 = test.publish("video0");
		// A copy that can fetch the group again, as a relay's can upstream.
		let requests = video0.track.requests();
		let lost = video0.open(0).finish().unwrap();
		video0.at(2_000);
		video0.at(4_000);
		video0.finish();
		test.finished("video0").await;
		video0.track.evict(lost.start);
		let drop = || requests.drop_groups(0..1);
		if !mid_read {
			drop().unwrap();
		}
		let mut cursor = test.rendition("video0").segments();
		let next = tokio::spawn(async move { cursor.next().await.map(|segment| segment.map(|s| s.segment)) });
		if mid_read {
			kio::clock::sleep(Duration::from_millis(10)).await;
			assert!(!next.is_finished(), "the read waits on the evicted group");
			drop().unwrap();
		}
		let got = next.await.unwrap();
		assert!(matches!(got, Ok(Some(1))), "mid_read={mid_read}: {got:?}");
	}
}

// A CANCELLED reset cutting a listed group mid-read, as a relay's idle upstream cancel does,
// ends only that delivery: the group is fetched again and its segment served whole, rather
// than skipped as lost, reading on past the frames the cut copy gave.
#[tokio::test(start_paused = true)]
async fn a_group_cancelled_mid_read_is_fetched_again() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	// A copy that can fetch the group again, as a relay's can upstream.
	let requests = video0.track.requests();
	let evicted = video0.open(0).finish().unwrap();
	video0.at(2_000);
	video0.at(4_000);
	video0.finish();
	test.finished("video0").await;
	video0.track.evict(evicted.start);
	let mut cursor = test.rendition("video0").segments();
	let next = tokio::spawn(async move { cursor.next().await.map(|segment| segment.map(|s| (s.segment, s.media))) });

	// Other readers ask for the keys between groups, which this test leaves unanswered.
	let mut others = Vec::new();
	let mut fill = async || loop {
		let fill = requests
			.requested_fill()
			.await
			.expect("the group is fetched again")
			.expect("a live track");
		match fill.start().group {
			0 => break fill.accept(0, timed()).unwrap().expect("a fresh copy"),
			_ => others.push(fill),
		}
	};
	let write = |group: &mut moq_net::group::Producer, ms: u64, keyframe: bool| {
		let frame = vp8_frame(ms * 1_000, keyframe);
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		}
		.encode(&mut buf)
		.unwrap();
		group.write_frame(Frame::new(frame.timestamp, buf.freeze())).unwrap();
	};
	let mut cut = fill().await;
	write(&mut cut, 0, true);
	kio::clock::sleep(Duration::from_millis(10)).await;
	assert!(!next.is_finished(), "the read waits on the rest of the group");
	cut.abort();

	let mut group = fill().await;
	write(&mut group, 0, true);
	write(&mut group, 1_000, false);
	group.finish().unwrap();
	let Ok(Some((0, Some(media)))) = next.await.unwrap() else {
		panic!("segment 0 is served whole");
	};
	assert_eq!(sample_durations(&media).len(), 2, "each frame once");
}

// A segment's bytes and its DASH `S@d` never depend on whether its last group's GROUP_END or
// its successor arrives first: the last sample runs to the declared end either way, so the
// segment waits for that end to be listed.
#[tokio::test(start_paused = true)]
async fn a_group_end_times_the_last_sample_whatever_arrives_first() {
	let mut bytes = Vec::new();
	for end_first in [true, false] {
		let test = Groups::with(&["video0"], &[]);
		let mut video0 = test.publish("video0");
		let mut group = video0.open(0);
		let frame = vp8_frame(1_960_000, false);
		hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		}
		.write_to(&mut group)
		.unwrap();
		if end_first {
			group.finish_at(2_000).unwrap();
			video0.at(2_100);
		} else {
			video0.at(2_100);
			kio::clock::sleep(Duration::from_millis(100)).await;
			assert!(
				test.rendition("video0").snapshot().segments.is_empty(),
				"listing waits for the group's end"
			);
			group.finish_at(2_000).unwrap();
		}
		test.listed("video0", 0).await;
		let rendition = test.rendition("video0");
		let dash = rendition.representation().unwrap().expect("an out-of-band init");
		assert_eq!(dash.segments, [(0, 2_000)], "end_first={end_first}");
		let segment = rendition.listed_segment(0).await.unwrap().unwrap();
		bytes.push(segment);
	}
	assert_eq!(bytes[0], bytes[1]);
}

// A group left open while later ones arrive holds listing only until the watch's budget gives
// it up: its successors wait unread in the subscription, which skips those given up with it, so
// the rendition lists on from the groups still worth reading rather than stalling or failing.
#[tokio::test(start_paused = true)]
async fn a_group_left_open_holds_listing_until_given_up() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	let _open = video0.open(0);
	for pts in [2_000, 4_000, 40_000, 42_000, 44_000] {
		video0.at(pts);
	}
	test.listed("video0", 21).await;
}

// A publisher dropping its track mid-playlist, as a retired transcode rung does, leaves each
// listed segment served or missing (a 404), never failed (a 500).
#[tokio::test(start_paused = true)]
async fn a_track_given_up_mid_playlist_answers_its_listed_segments_as_missing() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	for sequence in 0..2 {
		video0.gop(sequence);
	}
	// Segment 2's group ended, as a listed segment's always has, and the cache let it go, so
	// serving it asks the track that gives up, as a relay's copy asks upstream.
	let requests = video0.track.requests();
	let frame = vp8_frame(4_000_000, true);
	let lost = create_with(
		&video0.track,
		hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		},
	)
	.finish()
	.unwrap();
	let _next = video0.open(6_000);
	let listed = numbers(&test.listed("video0", 2).await);
	assert_eq!(listed, [0, 1, 2]);

	let rendition = test.rendition("video0");
	let id = |segment| segments::Id {
		generation: None,
		tag: rendition.tag().to_string(),
		at: segments::At::Sequence(segment),
	};
	video0.track.evict(lost.start);
	// The rung retires whole: a fill handler left behind would keep serving its history.
	drop((video0, requests));
	for segment in listed {
		let got = rendition.segment(&id(segment)).await;
		match segment {
			2 => assert!(matches!(got, Ok(None)), "segment 2 is missing: {got:?}"),
			_ => assert!(matches!(got, Ok(Some(_))), "segment {segment} is held: {got:?}"),
		}
	}
}

// A peek picks the segment `next` yields: if its media is lost in between, `next` fails rather
// than yield a later segment than the caller reserved for.
#[tokio::test(start_paused = true)]
async fn a_peeked_segment_is_never_skipped() {
	let test = Groups::with(&["video0"], &[]);
	let mut video0 = test.publish("video0");
	let frame = vp8_frame(0, true);
	let group = create_with(
		&video0.track,
		hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		},
	);
	let lost = group.finish().unwrap();
	video0.at(2_000);
	test.listed("video0", 0).await;

	let mut cursor = test.rendition("video0").segments();
	assert_eq!(cursor.peek().await.unwrap().unwrap().segment, 0);
	video0.track.evict(lost.start);
	video0.at(4_000);
	test.listed("video0", 1).await;
	assert!(matches!(
		cursor.next().await,
		Err(crate::Error::SegmentUnavailable { segment: 0 })
	));
}

/// What a track publishes and the media playlist listing it.
struct Layout {
	name: &'static str,
	/// The catalog's join interval, in milliseconds.
	interval: u64,
	/// Where each group starts, in milliseconds, and its content.
	groups: Vec<(u64, Content)>,
	/// Whether the track ends after them.
	finished: bool,
	/// Each listed segment's number, its duration in milliseconds, and whether it is a gap.
	listed: Vec<(u64, u64, bool)>,
	/// `EXT-X-TARGETDURATION`: twice the segment length, rounded up.
	target: u64,
}

#[derive(Clone, Copy)]
enum Content {
	/// This many frames, 200 ms apart.
	Frames(u64),
	/// A keyframe, and a GROUP_END at this many milliseconds.
	Until(u64),
}

/// A group of one keyframe at each of `starts`.
fn at(starts: impl IntoIterator<Item = u64>) -> Vec<(u64, Content)> {
	starts.into_iter().map(|start| (start, Content::Frames(1))).collect()
}

fn layouts() -> Vec<Layout> {
	let whole = |count: u64, length| (0..count).map(|number| (number, length, false)).collect();
	let layout = |name, groups, listed| Layout {
		name,
		interval: 2_000,
		groups,
		finished: false,
		listed,
		target: 4,
	};
	vec![
		layout("a group per segment", at([0, 2_000, 4_000, 6_000]), whole(3, 2_000)),
		layout(
			"groups shorter than a segment",
			at((0..13).map(|i| i * 500)),
			whole(3, 2_000),
		),
		// Numbered on the grid, not from the first group seen.
		layout(
			"a late start",
			at([5_500, 8_000, 10_000]),
			vec![(3, 2_500, false), (4, 2_000, false)],
		),
		// Listed as gaps once the content resumes, with no discontinuity, since time never broke.
		layout(
			"a pause",
			at([0, 2_000, 10_000, 12_000]),
			(0..6).map(|number| (number, 2_000, (2..5).contains(&number))).collect(),
		),
		// Each group's end completes its segment, except the last, which a later one may still join.
		layout(
			"declared ends",
			[(0, 2_000), (2_000, 4_000), (4_000, 5_000)]
				.map(|(start, end)| (start, Content::Until(end)))
				.into(),
			whole(2, 2_000),
		),
		// Only a final group can overrun, and it is listed however long.
		Layout {
			finished: true,
			..layout(
				"a long last group",
				vec![(0, Content::Frames(1)), (2_000, Content::Frames(25))],
				vec![(0, 2_000, false), (1, 5_000, false)],
			)
		},
		// A segment is the smallest whole multiple of the interval at least a second long
		// (maintainer, 2026-11-03).
		Layout {
			interval: 20,
			target: 2,
			..layout("20 ms audio frames", at((0..160).map(|i| i * 20)), whole(3, 1_000))
		},
		Layout {
			interval: 300,
			target: 3,
			..layout("an odd interval", at((0..10).map(|i| i * 300)), whole(2, 1_200))
		},
		// Resuming just before a line, so a group reaches it. The gap keeps its grid length.
		Layout {
			interval: 999,
			..layout(
				"a pause resuming late",
				at([0, 5_990, 5_994, 7_992]),
				(0..4).map(|number| (number, 1_998, number == 1)).collect(),
			)
		},
	]
}

/// Every playlist of a track, classic and low-latency HLS and DASH, lists the same segments on
/// the one grid, whether it is video or audio, and serves exactly what it lists.
#[tokio::test(start_paused = true)]
async fn playlists_list_what_the_media_holds() {
	for layout in layouts() {
		let interval = Duration::from_millis(layout.interval);
		let test = Groups::joined(&["video0"], &["audio0"], interval);
		let names = ["video0", "audio0"];
		for (name, mut media) in names.into_iter().zip(names.map(|name| test.publish(name))) {
			if layout.finished && name == "audio0" {
				// Opus times its own last frame, unlike these 200 ms ones.
				continue;
			}
			let case = format!("{}, {name}", layout.name);
			for &(start, content) in &layout.groups {
				match content {
					Content::Frames(frames) => media.group(start, frames),
					Content::Until(end) => drop(media.open(start).finish_at(end).unwrap()),
				}
			}
			if layout.finished {
				media.finish();
			}
			let snapshot = match layout.finished {
				true => test.finished(name).await,
				false => {
					test.listed(name, layout.listed.last().unwrap().0).await;
					// Nothing more follows.
					kio::clock::sleep(Duration::from_secs(1)).await;
					test.rendition(name).snapshot()
				}
			};
			let rows: Vec<_> = snapshot
				.segments
				.iter()
				.map(|segment| (segment.segment, segment.duration.as_millis() as u64, segment.gap))
				.collect();
			assert_eq!(rows, layout.listed, "{case}");

			let rendition = test.rendition(name);
			assert_eq!(rendition.target_duration(), layout.target, "{case}");
			let length = layout.interval * 1_000u64.div_ceil(layout.interval);
			assert_eq!(rendition.segment_length(), Duration::from_millis(length), "{case}");
			let past = |row: &&(u64, u64, bool)| (row.1 as f64 / 1_000.0).round() as u64 > layout.target;
			assert_eq!(rendition.overruns(), rows.iter().filter(past).count() as u64, "{case}");
			assert!(rendition.is_advertised(), "{case}");

			let playlist = within(rendition.playlist(None)).await.unwrap().expect("playable");
			let first = rows[0].0;
			assert!(
				playlist.contains(&format!("#EXT-X-TARGETDURATION:{}\n", layout.target)),
				"{playlist}"
			);
			assert!(
				playlist.contains(&format!("#EXT-X-MEDIA-SEQUENCE:{first}\n")),
				"{playlist}"
			);
			assert_eq!(playlist.contains("#EXT-X-ENDLIST"), layout.finished, "{case}");
			assert!(!playlist.contains("#EXT-X-DISCONTINUITY\n"), "{case}: time never broke");
			let lines: Vec<_> = playlist.lines().filter(|line| line.contains(".m4s")).collect();
			let tag = rendition.tag();
			let urls: Vec<_> = rows
				.iter()
				.map(|(number, ..)| format!("seg/{tag}.{number}.m4s"))
				.collect();
			assert_eq!(lines, urls, "{case}");
			assert_eq!(
				playlist.matches("#EXT-X-GAP\n").count(),
				rows.iter().filter(|row| row.2).count(),
				"{case}"
			);

			// Low-latency playlists add parts to the same segments.
			let low_latency = playlist::LowLatency {
				hold_back: Duration::from_secs(1),
				skip: false,
			};
			let (parts, _) = rendition.render_playlist(None, Some(low_latency)).unwrap().unwrap();
			let segments = |playlist: &str| -> Vec<String> {
				let kept = |line: &&str| !line.starts_with('#') || line.starts_with("#EXTINF") || *line == "#EXT-X-GAP";
				playlist.lines().filter(kept).map(String::from).collect()
			};
			assert_eq!(segments(&parts), segments(&playlist), "{case}");
			assert_eq!(parts.contains("#EXT-X-PART-INF"), name == "video0", "{case}: {parts}");

			// DASH names each segment by where its media starts.
			let dash = rendition
				.representation()
				.unwrap()
				.expect("an out-of-band init")
				.segments;
			let served: Vec<_> = rows.iter().filter(|row| !row.2).map(|row| row.0).collect();
			assert_eq!(dash.len(), served.len(), "{case}");
			for (&(start, _), &number) in dash.iter().zip(&served) {
				let segment = rendition.listed_segment(number).await.unwrap().expect("listed media");
				assert_eq!(&segment[4..8], b"moof", "{case}");
				assert_eq!(
					rendition.listed_segment_at(start).await.unwrap(),
					Some(segment),
					"{case}"
				);
			}
			for (number, ..) in rows.iter().filter(|row| row.2) {
				assert!(
					rendition.listed_segment(*number).await.unwrap().is_none(),
					"{case}: a gap"
				);
			}
			let next = rows.last().unwrap().0 + 1;
			assert!(
				rendition.listed_segment(next).await.unwrap().is_none(),
				"{case}: unlisted"
			);
		}
	}
}

// A discontinuity marker carries no media, so it starts no segment: the content before it
// ends, the slots the pause skipped are gaps, and every listed segment serves media.
#[tokio::test(start_paused = true)]
async fn a_discontinuity_marker_lists_no_segment() {
	let (origin, broadcast) = live().await;
	let catalog = hls_catalog(&mut broadcast.broadcast().clone());
	let mut media = video(&catalog, broadcast.broadcast(), "video0", video_config());
	for micros in [0, 1_000_000, 2_000_000, 3_000_000] {
		media.write(vp8_frame(micros, micros % 2_000_000 == 0)).unwrap();
	}
	media.discontinuity().unwrap();
	for micros in [10_000_000, 12_000_000, 14_000_000] {
		media.write(vp8_frame(micros, true)).unwrap();
	}
	let broadcaster = watch(&origin).await;
	within(broadcaster.ready()).await;
	let rendition = broadcaster.rendition(Kind::Video, "video0").expect("rendition");
	until_listed(&rendition, 7).await;
	let snapshot = rendition.snapshot();
	assert_eq!(numbers(&snapshot), [0, 1, 2, 3, 4, 5, 6]);
	assert_eq!(gaps(&snapshot), [2, 3, 4]);
	for segment in [0, 1, 5] {
		let served = rendition.listed_segment(segment).await.unwrap();
		assert!(served.is_some(), "segment {segment} serves media");
	}
}

#[tokio::test(start_paused = true)]
async fn recording_across_a_long_pause() {
	let test = Groups::with(&["video0"], &["audio0"]);
	let mut video = test.publish("video0");
	let mut audio = test.publish("audio0");
	let mut picture = test.rendition("video0").segments();
	let mut sound = test.rendition("audio0").segments();

	// Video closes before the pause. Audio only closes when the next group arrives.
	video.open(0).finish_at(2_000).unwrap();
	audio.at(0);
	let first = picture.next().await.unwrap().unwrap();
	assert_eq!(first.segment, 0);
	assert!(first.media.is_some());

	let resume = segments::MAX_SEGMENTS as u64 + 10;
	for track in [&mut video, &mut audio] {
		track.gop(resume);
		track.gop(resume + 1);
	}
	for name in ["video0", "audio0"] {
		let snapshot = test.listed(name, resume).await;
		assert!(snapshot.segments[0].segment > 1);
	}

	let info = sound.peek().await.unwrap().unwrap();
	assert_eq!(info.segment, 0);
	assert!(info.bytes > 0);
	let previous = sound.next().await.unwrap().unwrap();
	assert_eq!(previous.segment, 0);
	assert!(previous.media.is_some());
	assert_eq!(previous.discontinuity, first.discontinuity);

	for expected in numbers(&test.rendition("video0").snapshot()) {
		for cursor in [&mut picture, &mut sound] {
			let next = cursor.next().await.unwrap().unwrap();
			assert_eq!(next.segment, expected);
			assert_eq!(next.discontinuity, first.discontinuity);
			assert_eq!(next.media.is_some(), expected == resume);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn catalog_changes_report_removal_and_drain_old_cursors() {
	for reconfigure in [false, true] {
		let mut test = Groups::with(&["video0"], &[]);
		let mut records = test.publish("video0");
		records.gop(0);
		records.gop(1);
		test.listed("video0", 0).await;
		let mut changes = test.renditions.subscribe();
		let Some(renditions::Event::Added(rendition)) = changes.next().await.unwrap() else {
			panic!("the rendition is reported");
		};
		let mut old = rendition.segments();
		if reconfigure {
			test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(1280);
		} else {
			test.catalog.video.renditions.remove("video0");
		}
		test.sync();
		assert!(
			matches!(changes.next().await.unwrap(), Some(renditions::Event::Removed { name, .. }) if name == "video0")
		);
		assert_eq!(old.next().await.unwrap().unwrap().segment, 0);
		// The segment still waiting on a later one is listed once that starts. What starts it
		// is no longer the old identity's.
		records.gop(2);
		assert_eq!(old.next().await.unwrap().unwrap().segment, 1);
		assert!(old.next().await.unwrap().is_none());
		if reconfigure {
			let Some(renditions::Event::Added(new)) = changes.next().await.unwrap() else {
				panic!("the replacement is reported");
			};
			// The replacement muxes the same groups differently, so it lists them under its
			// own URLs, and only those its predecessor didn't. The playlist keeps the
			// predecessor's behind a discontinuity, each under its own init.
			assert_ne!(new.tag(), rendition.tag(), "one URL never names two muxes");
			records.gop(3);
			let snapshot = test.listed("video0", 2).await;
			assert_eq!(numbers(&snapshot), [0, 1, 2]);
			let tags: Vec<_> = snapshot.segments.iter().map(|s| s.tag.as_str()).collect();
			assert_eq!(tags, [rendition.tag(), rendition.tag(), new.tag()]);
			let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
			assert_eq!(breaks, [false, false, true]);
			let maps: Vec<_> = snapshot.segments.iter().map(|s| s.map.is_some()).collect();
			assert_eq!(maps, [true, true, false], "only the predecessor's map their own init");
		}
	}
}

// A reconfigured rendition's playlist URI keeps serving its predecessor's segments, under their
// own URLs, until the window slides past them (RFC 8216 6.2.2), then releases the predecessor.
#[tokio::test(start_paused = true)]
async fn a_reconfigure_keeps_serving_its_predecessors_segments() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	let old = test.rendition("video0");
	test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(1280);
	test.sync();
	let new = test.rendition("video0");
	assert!(!Arc::ptr_eq(&old, &new), "the reconfigure replaces the rendition");
	assert_eq!(
		numbers(&new.snapshot()),
		[0, 1],
		"nothing the predecessor listed is dropped"
	);
	let id = |tag: &str, segment| segments::Id {
		generation: None,
		tag: tag.to_string(),
		at: segments::At::Sequence(segment),
	};
	assert!(new.segment(&id(old.tag(), 0)).await.unwrap().is_some());
	#[cfg(feature = "server")]
	assert!(
		new.poll_indexed(&kio::Waiter::noop(), &id(old.tag(), 0)).is_ready(),
		"a predecessor's listed segment waited for the index"
	);

	// The predecessor lists the segment it was waiting on, then the replacement its own.
	records.gop(3);
	records.gop(4);
	let snapshot = test.listed("video0", 3).await;
	assert_eq!(numbers(&snapshot), [0, 1, 2, 3]);
	let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
	assert_eq!(breaks, [false, false, false, true]);
	let listed = new.segment(&id(old.tag(), 2)).await.unwrap().unwrap();
	assert!(new.segment(&id(new.tag(), 3)).await.unwrap().is_some());
	assert!(
		new.segment(&id(new.tag(), 2)).await.unwrap().is_none(),
		"one URL never names two muxes"
	);

	// Once the window slides past the predecessor's segments, nothing holds it.
	for sequence in 5..24 {
		records.gop(sequence);
	}
	let snapshot = test.listed("video0", 22).await;
	assert!(snapshot.segments.iter().all(|s| s.segment > 3 && s.map.is_none()));
	assert_eq!(
		snapshot.discontinuity_sequence, 1,
		"the slid-out break is still counted"
	);

	// Players still reach what the playlist just dropped, its init included, for a grace period.
	let started = segments::Id {
		at: segments::At::Pts(4_000),
		..id(old.tag(), 2)
	};
	let init = old.built_hash();
	assert_eq!(new.segment(&started).await.unwrap(), Some(listed.clone()));
	assert!(new.init(&init).await.unwrap().is_some());
	assert!(Arc::strong_count(&old) > 1, "released with its grace");

	// Past it nothing holds the predecessor, even before a listing releases it.
	kio::clock::sleep(Duration::from_secs(30)).await;
	assert!(new.segment(&started).await.unwrap().is_none());
	assert!(new.init(&init).await.unwrap().is_none());
	new.snapshot();
	assert_eq!(Arc::strong_count(&old), 1, "the replacement released its predecessor");
	assert_eq!(
		new.segment(&id(old.tag(), 2)).await.unwrap(),
		Some(listed),
		"the recording still serves what the window listed"
	);
}

// An inline-codec replacement builds its init only from a segment of its own, so until it lists
// one, its playlist is the predecessor's segments under the predecessor's init.
#[tokio::test(start_paused = true)]
async fn an_inherited_playlist_needs_no_init_of_its_own() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	let old = test.rendition("video0");
	let rendered = kio::clock::timeout(Duration::from_secs(5), old.playlist(None))
		.await
		.expect("the playlist renders")
		.unwrap()
		.expect("playable");
	let map = rendered
		.lines()
		.find(|line| line.starts_with("#EXT-X-MAP"))
		.expect("a map")
		.to_string();
	// The new config leaves its geometry to the keyframes, so only its media builds its init.
	let config = test.catalog.video.renditions.get_mut("video0").unwrap();
	config.coded_width = None;
	config.coded_height = None;
	test.sync();
	let new = test.rendition("video0");
	assert!(!Arc::ptr_eq(&old, &new), "the reconfigure replaces the rendition");

	let rendered = kio::clock::timeout(Duration::from_secs(5), new.playlist(None))
		.await
		.expect("the playlist renders without the replacement's media")
		.unwrap()
		.expect("the predecessor's segments are playable");
	assert_eq!(new.media_playlist(None).unwrap().as_deref(), Some(rendered.as_str()));
	let maps: Vec<_> = rendered.lines().filter(|line| line.starts_with("#EXT-X-MAP")).collect();
	assert_eq!(maps, [map.as_str()], "{rendered}");
	assert!(rendered.contains(&format!("seg/{}.1.m4s", old.tag())), "{rendered}");

	// Its own first segment needs its own init, which the playlist builds before listing it.
	records.gop(3);
	records.gop(4);
	test.listed("video0", 3).await;
	let rendered = kio::clock::timeout(Duration::from_secs(5), new.playlist(None))
		.await
		.expect("the playlist renders")
		.unwrap()
		.expect("playable");
	assert!(rendered.contains(&format!("seg/{}.3.m4s", new.tag())), "{rendered}");
	assert_eq!(
		new.media_playlist(None).unwrap().as_deref(),
		Some(rendered.as_str()),
		"its own init is built"
	);
}

// The DASH manifest lists only the current identity's segments, so its readiness waits for the
// replacement's own first segment, even while the HLS playlist serves the predecessor's.
#[tokio::test(start_paused = true)]
async fn dash_readiness_waits_for_the_replacements_own_segment() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	resize(&mut test, 1280);
	let new = test.rendition("video0");
	kio::clock::timeout(Duration::from_secs(1), new.playable())
		.await
		.expect("the playlist lists the predecessor's segments");
	assert!(
		kio::clock::timeout(Duration::from_secs(1), new.represented())
			.await
			.is_err(),
		"the replacement lists nothing of its own yet"
	);
	assert!(
		kio::clock::timeout(Duration::from_secs(1), test.renditions.video_init())
			.await
			.is_err(),
		"no manifest lists the replacement yet"
	);

	records.gop(3);
	records.gop(4);
	test.listed("video0", 3).await;
	kio::clock::timeout(Duration::from_secs(1), new.represented())
		.await
		.expect("the replacement lists its own segment");
	kio::clock::timeout(Duration::from_secs(1), test.renditions.video_init())
		.await
		.expect("a manifest lists the replacement");
}

/// Reconfigure `video0` to `width`.
pub(super) fn resize(test: &mut Groups, width: u32) {
	test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(width);
	test.sync();
}

// A predecessor still waiting on its first segment keeps it, whenever the playlist renders.
#[tokio::test(start_paused = true)]
async fn a_predecessors_pending_first_segment_is_kept() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	records.gop(0);
	kio::clock::sleep(Duration::from_millis(100)).await;
	resize(&mut test, 1280);
	assert!(test.rendition("video0").snapshot().segments.is_empty());
	records.gop(1);
	records.gop(2);
	assert_eq!(numbers(&test.listed("video0", 1).await), [0, 1]);
}

// Reconfigures that list nothing keep only the identity that does, however many there are.
#[tokio::test(start_paused = true)]
async fn reconfigures_listing_nothing_hold_nothing() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	records.gop(0);
	records.gop(1);
	test.listed("video0", 0).await;
	for width in 1..=8 {
		resize(&mut test, width);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	assert_eq!(numbers(&test.rendition("video0").snapshot()), [0]);
	assert!(test.renditions.targets() <= 3, "{} targets", test.renditions.targets());
}

// A config that returns while its earlier identity's segments are still listed gets its tag
// back, and each segment URL still reaches the identity that lists it.
#[tokio::test(start_paused = true)]
async fn a_returning_config_serves_both_identities_segments() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	let first = test.rendition("video0");
	resize(&mut test, 1280);
	records.gop(3);
	records.gop(4);
	test.listed("video0", 3).await;
	resize(&mut test, 320);
	let returned = test.rendition("video0");
	assert_eq!(returned.tag(), first.tag(), "the same config muxes the same way");
	records.gop(5);
	records.gop(6);
	assert_eq!(numbers(&test.listed("video0", 5).await), [0, 1, 2, 3, 4, 5]);
	let id = |segment| segments::Id {
		generation: None,
		tag: first.tag().to_string(),
		at: segments::At::Sequence(segment),
	};
	for segment in [0, 2, 5] {
		assert!(
			returned.segment(&id(segment)).await.unwrap().is_some(),
			"segment {segment}"
		);
	}
}

// A replacement reading another track numbers its groups on the same grid, so it continues
// where its predecessor stopped, behind a discontinuity.
#[tokio::test(start_paused = true)]
async fn a_replacement_on_another_track_continues_the_numbering() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..4 {
		records.gop(sequence);
	}
	test.listed("video0", 2).await;

	test.catalog.video.renditions.get_mut("video0").unwrap().track = Some("video0b".into());
	test.sync();
	// The old track ends, completing the segment its rendition was waiting on.
	records.finish();
	let mut fresh = test.publish("video0b");
	for gop in 4..7 {
		fresh.at(gop * INTERVAL.as_millis() as u64);
	}
	let snapshot = test.listed("video0", 5).await;
	assert_eq!(numbers(&snapshot), [0, 1, 2, 3, 4, 5]);
	let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
	assert_eq!(breaks, [false, false, false, false, true, false]);
}

// A segment holding both groups the retired identity had read and groups past them is listed
// by the retired identity, ending where the replacement's first group starts: the replacement
// can't list that number again, so otherwise up to an interval of media would reach neither.
#[tokio::test(start_paused = true)]
async fn a_retire_mid_segment_lists_the_predecessors_part() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	// Four groups to a two-second slot: 0-3 are segment 0, and 4 and 5 open segment 1.
	for sequence in 0..6 {
		media.at(sequence * 500);
	}
	test.listed("video0", 0).await;
	kio::clock::sleep(Duration::from_millis(100)).await;
	let old = test.rendition("video0");
	test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(1280);
	test.sync();
	let new = test.rendition("video0");
	// 6 and 7 finish segment 1 past the retire; 8 to 11 are segment 2, which 12 completes.
	for sequence in 6..13 {
		media.at(sequence * 500);
	}
	let snapshot = test.listed("video0", 2).await;
	assert_eq!(numbers(&snapshot), [0, 1, 2], "no segment is lost to the hand-over");
	let tags: Vec<_> = snapshot.segments.iter().map(|s| s.tag.as_str()).collect();
	// The predecessor's part is a cut, named by where it ends.
	let cut = segments::cut(old.tag(), Some(2_500), Duration::from_secs(3));
	assert_eq!(tags, [old.tag(), &cut, new.tag()]);
	let durations: Vec<_> = snapshot.segments.iter().map(|s| s.duration.as_millis()).collect();
	assert_eq!(
		durations,
		[2_000, 1_000, 2_000],
		"the predecessor's part ends at the group at 3s"
	);
	assert_eq!(
		old.rows().last().and_then(|row| row.content),
		Some(Duration::from_millis(3_000)),
		"its last sample runs to the replacement's first frame"
	);
	let id = segments::Id {
		generation: None,
		tag: cut,
		at: segments::At::Sequence(1),
	};
	assert!(
		new.segment(&id).await.unwrap().is_some(),
		"the predecessor's part serves"
	);
}

// The catalog and the media are separate tracks, so a resize's first group can reach the
// retiring identity before the catalog update declaring it. Its keyframe's size says it is the
// replacement's, so it is listed under the new init rather than muxed under the old, whenever
// its GROUP_END arrives: never, before the catalog update, or after it. On a line the
// predecessor lists the segments before it; mid-segment it lists its part of the segment,
// ending where the resize's first group starts.
//
// Its GROUP_END reaching the next line doesn't list it under the old init first either.
#[tokio::test(start_paused = true)]
async fn a_resize_ahead_of_the_catalog_hands_over_in_every_order() {
	for mid in [false, true] {
		for end in [End::Never, End::BeforeCatalog, End::AfterCatalog] {
			resize_ahead_of_the_catalog(mid, end).await;
		}
	}
}

/// When a resize's first group declares its GROUP_END, relative to the catalog update.
#[derive(Clone, Copy, Debug)]
enum End {
	Never,
	BeforeCatalog,
	AfterCatalog,
}

async fn resize_ahead_of_the_catalog(mid: bool, end: End) {
	let case = format!("mid {mid}, GROUP_END {end:?}");
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	// On a line, group 3 opens segment 3. Mid-segment, four groups to a two-second slot: 0-3
	// are segment 0, 4 and 5 open segment 1, and the resize at 3s joins it.
	let (resize, group_end, segment) = match mid {
		false => {
			for sequence in 0..3 {
				media.gop(sequence);
			}
			test.listed("video0", 1).await;
			(6_000, 8_000, 3)
		}
		true => {
			for sequence in 0..6 {
				media.at(sequence * 500);
			}
			test.listed("video0", 0).await;
			(3_000, 3_500, 1)
		}
	};
	let old = test.rendition("video0");
	let group = media.sized_open(resize, (640, 480));
	let group = match end {
		End::Never => {
			group.finish().unwrap();
			None
		}
		End::BeforeCatalog => {
			group.finish_at(group_end).unwrap();
			None
		}
		End::AfterCatalog => Some(group),
	};
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(
		numbers(&old.snapshot()).iter().all(|listed| *listed < segment),
		"{case}: the resize's segment isn't listed ahead of the catalog"
	);
	let config = test.catalog.video.renditions.get_mut("video0").unwrap();
	config.coded_width = Some(640);
	config.coded_height = Some(480);
	test.sync();
	let new = test.rendition("video0");
	if let Some(group) = group {
		kio::clock::sleep(Duration::from_millis(100)).await;
		group.finish_at(group_end).unwrap();
	}
	kio::clock::sleep(Duration::from_millis(100)).await;
	let next = match mid {
		false => vec![8_000, 10_000],
		true => (7..13).map(|sequence| sequence * 500).collect(),
	};
	for pts in next {
		media.sized(pts, (640, 480));
	}
	let tags =
		|snapshot: &playlist::Snapshot| -> Vec<String> { snapshot.segments.iter().map(|s| s.tag.clone()).collect() };
	match mid {
		false => {
			let snapshot = test.listed("video0", 4).await;
			assert_eq!(numbers(&snapshot), [0, 1, 2, 3, 4], "{case}");
			assert_eq!(
				tags(&snapshot),
				[old.tag(), old.tag(), old.tag(), new.tag(), new.tag()],
				"{case}"
			);
			let breaks: Vec<_> = snapshot.segments.iter().map(|s| s.discontinuity).collect();
			assert_eq!(breaks, [false, false, false, true, false], "{case}");
		}
		true => {
			let snapshot = test.listed("video0", 2).await;
			assert_eq!(numbers(&snapshot), [0, 1, 2], "{case}");
			let cut = segments::cut(old.tag(), Some(2_500), Duration::from_secs(3));
			assert_eq!(tags(&snapshot), [old.tag(), cut.as_str(), new.tag()], "{case}");
			let durations: Vec<_> = snapshot.segments.iter().map(|s| s.duration.as_millis()).collect();
			assert_eq!(
				durations,
				[2_000, 1_000, 2_000],
				"{case}: the predecessor's part ends at the group at 3s"
			);
		}
	}
	assert!(
		old.rows()
			.iter()
			.all(|row| row.groups.starts().all(|start| start < resize)),
		"{case}: the predecessor holds no resized group"
	);
}

// A final group off the grid that resizes in band still ends its content where its GROUP_END
// says, though the resize keeps that end from completing its segment early.
#[tokio::test(start_paused = true)]
async fn a_resizing_final_group_ends_at_its_group_end() {
	let test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 0..3 {
		media.gop(sequence);
	}
	test.listed("video0", 1).await;
	media.sized_until(6_900, (640, 480), Some(7_000));
	kio::clock::sleep(Duration::from_millis(100)).await;
	media.finish();
	let rendition = test.rendition("video0");
	test.listed("video0", 3).await;
	assert_eq!(
		rendition.rows().last().and_then(|row| row.content),
		Some(Duration::from_millis(7_000)),
		"its content stops at the declared end"
	);
}

// A segment spanning more groups than one request fetches is listed as a gap, never as a
// segment that every request refuses.
#[tokio::test(start_paused = true)]
async fn a_segment_too_many_groups_long_is_a_gap() {
	let test = Groups::with(&["video0"], &[]);
	// Groups a microsecond apart: millisecond ones can't outnumber the cap in one segment.
	let media = Gops {
		track: test
			.broadcast
			.create_track("video0", timed().with_timescale(moq_net::Timescale::MICRO))
			.unwrap(),
	};
	let cap = test.rendition("video0").max_groups();
	assert_eq!(
		cap,
		INTERVAL.as_millis() as u64,
		"one group per millisecond of the interval"
	);
	// Go past even the listed prefix, then two groups on the next lines, at 2s and 4s.
	for start in (0..=cap + 2).chain([2_000_000, 4_000_000]) {
		let frame = vp8_frame(start, true);
		let group = create_with(
			&media.track,
			hang::container::Frame {
				timestamp: frame.timestamp,
				payload: frame.payload,
			},
		);
		group.finish().unwrap();
	}
	let snapshot = test.listed("video0", 1).await;
	assert_eq!(numbers(&snapshot), [0, 1]);
	assert_eq!(gaps(&snapshot), [0]);
	assert!(test.rendition("video0").listed_segment(0).await.unwrap().is_none());
}

// A track ending while its last group failed fails the rendition: that group's segment would
// otherwise be listed complete but truncated, under an ENDLIST.
#[tokio::test(start_paused = true)]
async fn a_failed_last_group_fails_the_rendition() {
	let test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	media.gop(0);
	let last = media.open(2_000);
	media.finish();
	// The track has ended, so the watcher reads the last group for its content's end.
	kio::clock::sleep(Duration::from_millis(100)).await;
	last.abort();
	let rendition = test.rendition("video0");
	let failed = kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			if let Err(err) = rendition.media_playlist(None) {
				return err;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the rendition fails");
	assert!(matches!(failed, crate::Error::MediaFailed { .. }), "{failed:?}");
}

// Each playlist URI keeps the EXT-X-TARGETDURATION it first got: a rendition rebuilt on another
// interval keeps its predecessor's, and one that returns derives its own, floored by the first.
#[tokio::test(start_paused = true)]
async fn each_playlist_keeps_its_target_duration() {
	let mut test = Groups::new();
	let target = |test: &Groups, name: &str| test.rendition(name).target_duration();
	assert_eq!((target(&test, "video0"), target(&test, "video1")), (4, 4));

	// The interval is fixed for a broadcast identity; should it change anyway, every rendition
	// is rebuilt on the new grid, keeping its playlist URI's target.
	let original = test.rendition("video0");
	test.catalog.sync.interval = Some(Duration::from_secs(3));
	test.sync();
	let replacement = test.rendition("video0");
	assert!(!Arc::ptr_eq(&original, &replacement), "a new interval rebuilds");
	assert_eq!(replacement.interval(), Duration::from_secs(3));
	assert_eq!(replacement.target_duration(), 4);
	drop((original, replacement));

	let video1 = test.catalog.video.renditions.remove("video1").unwrap();
	test.sync();
	test.catalog.video.renditions.insert("video1".into(), video1);
	test.sync();
	assert_eq!(target(&test, "video1"), 6, "a returning rendition derives its own");
}

// A retired rendition cuts its last segment where its edge stopped reading, and edges that
// see the catalog update at different media points cut it at different groups. Each cut lists
// under a URL naming it, so no URL names one edge's cut on one edge and another's elsewhere.
#[tokio::test(start_paused = true)]
async fn edges_name_a_retired_cut_apart() {
	let mut early = Groups::with(&["video0"], &[]);
	let mut late = early.join();
	let mut video0 = early.publish("video0");
	// Two groups a segment: segment 3 opens at group 6.
	for sequence in 0..7 {
		video0.at(sequence * 1_000);
		settle().await;
	}
	let retired = [&mut early, &mut late].map(|edge| edge.rendition("video0"));
	early.catalog.video.renditions.remove("video0");
	early.sync();
	video0.at(7_000);
	settle().await;
	late.catalog.video.renditions.remove("video0");
	late.sync();
	for sequence in 8..10 {
		video0.at(sequence * 1_000);
		settle().await;
	}

	let [early, late] = retired;
	let [cut, other] = [&early, &late].map(|edge| {
		let snapshot = edge.snapshot();
		assert_eq!(numbers(&snapshot), [0, 1, 2, 3]);
		let tags: Vec<_> = snapshot.segments.iter().map(|s| s.tag.to_string()).collect();
		assert_eq!(tags[..3], [edge.tag(); 3], "a whole segment keeps its URL");
		tags[3].clone()
	});
	assert_ne!(cut, other, "cut at groups 7 and 8");
	assert!(early.numbered(&cut, 3).await.unwrap().is_some());
	for tag in [&other, early.tag()] {
		assert!(
			early.numbered(tag, 3).await.unwrap().is_none(),
			"{tag} names other bytes"
		);
	}
}

// Two edges over one media track agree on the media sequence.
#[tokio::test(start_paused = true)]
async fn edges_agree_on_the_media_sequence() {
	let early = Groups::with(&["video0"], &[]);
	let mut video0 = early.publish("video0");
	for sequence in 0..21 {
		video0.gop(sequence);
		settle().await;
	}
	let late = early.join();
	let joined = late.listed("video0", 19).await;
	let followed = early.listed("video0", 19).await;
	assert_eq!(joined.media_sequence, 12, "eight 2s segments cover the 16s window");
	assert_eq!(numbers(&followed), numbers(&joined));
}

// A publisher may edit its framerate and bitrate in place, and each edge builds its renditions
// at its own moment. Edges on either side of an edit still name every init and segment by one
// URL and serve the same bytes under it.
#[tokio::test(start_paused = true)]
async fn edges_mux_alike_across_in_place_edits() {
	let mut early = Groups::with(&[], &[]);
	let mut video = video_config();
	video.framerate = None;
	let mut audio = catalog_with_both().audio.renditions.remove("audio0").unwrap();
	audio.bitrate = None;
	early.catalog.video.renditions.insert("video0".into(), video);
	early.catalog.audio.renditions.insert("audio0".into(), audio);
	early.sync();
	let mut tracks = [early.publish("video0"), early.publish("audio0")];
	for sequence in 0..4 {
		tracks.iter_mut().for_each(|track| track.gop(sequence));
		settle().await;
	}
	for name in ["video0", "audio0"] {
		early.listed(name, 2).await;
	}

	// The publisher edits them after this edge built its renditions, and before the next one does.
	early.catalog.video.renditions.get_mut("video0").unwrap().framerate = Some(30.0);
	early.catalog.audio.renditions.get_mut("audio0").unwrap().bitrate = Some(110_000);
	early.sync();
	let late = early.join();
	for sequence in 4..7 {
		tracks.iter_mut().for_each(|track| track.gop(sequence));
		settle().await;
	}

	for name in ["video0", "audio0"] {
		let (followed, joined) = (early.listed(name, 5).await, late.listed(name, 5).await);
		let (early, late) = (early.rendition(name), late.rendition(name));
		assert_eq!(early.tag(), late.tag(), "{name}: one segment URL");
		let shared: Vec<_> = numbers(&joined)
			.into_iter()
			.filter(|segment| numbers(&followed).contains(segment))
			.collect();
		assert!(shared.len() >= 2, "{name}: both list {shared:?}");
		for segment in shared {
			let bytes = early.listed_segment(segment).await.unwrap().expect("segment");
			assert_eq!(
				Some(bytes),
				late.listed_segment(segment).await.unwrap(),
				"{name}: segment {segment} names one byte sequence"
			);
		}
		// An init URL names its bytes by hash, so the same bytes are what keep it valid on
		// every edge.
		let init = early.latest_init().await.unwrap().expect("init");
		assert_eq!(Some(init), late.latest_init().await.unwrap(), "{name}: one init");
	}
}
