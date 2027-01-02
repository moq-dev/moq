use super::*;

/// Neither a rendition's drop nor a window read locks the feed, so either can happen under it.
/// Relocking exits under `KIO_LOCK_ORDER=1`, which `just rs test` sets.
#[test]
fn a_rendition_drops_while_the_feed_is_held() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, _driver) = Spawner::new();
	let window = Duration::from_secs(30);
	let producer = Producer::new(window, spawner, false);
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(1));
	let video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	catalog.video.renditions.insert("video".to_string(), video);
	producer.sync(&source, &catalog);
	let rendition = producer.get(Kind::Video, "video").expect("synced");
	producer.clear();
	assert_eq!(Arc::strong_count(&rendition), 1, "only the test holds it");

	let feed = producer.fanout.feed.write().ok().expect("the feed is open");
	assert_eq!(producer.fanout.window, window);
	drop(rendition);
	drop(feed);
}

#[test]
fn windowed_catalog_rows_follow_hls_live_kind_rules() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, _driver) = Spawner::new();
	let producer = Producer::new(Duration::from_secs(30), spawner, false);
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(1));
	let mut first = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	first.start = Some(0);
	first.end = Some(1_200);
	let second = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	catalog.audio.renditions.insert("first".into(), first);
	catalog.audio.renditions.insert("second".into(), second);
	producer.sync(&source, &catalog);
	assert!(producer.get(Kind::Audio, "first").is_none());
	let second = producer.get(Kind::Audio, "second").expect("synced");
	assert!(second.is_enabled());

	// The same identity may finish in place. Keep the rendition and its master-playlist status so
	// its existing window remains readable, rather than treating the update like a new ended-only row.
	catalog.audio.renditions.get_mut("second").unwrap().end = Some(2_000);
	producer.sync(&source, &catalog);
	let finished = producer
		.get(Kind::Audio, "second")
		.expect("finished rendition stays listed");
	assert!(Arc::ptr_eq(&second, &finished));
	assert!(finished.is_enabled());

	let mut end_only = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	end_only.end = Some(2_000);
	catalog.audio.renditions.clear();
	catalog.audio.renditions.insert("end-only".into(), end_only);
	producer.sync(&source, &catalog);
	assert!(producer.get(Kind::Audio, "end-only").is_none());

	catalog.audio.renditions.clear();
	let mut vod = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	vod.start = Some(0);
	vod.end = Some(2_000);
	catalog.audio.renditions.insert("vod".into(), vod);
	producer.sync(&source, &catalog);
	assert!(producer.get(Kind::Audio, "vod").is_some());
}

#[test]
fn wait_ignores_windowed_renditions() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, _driver) = Spawner::new();
	let producer = Producer::new(Duration::from_secs(30), spawner, false);
	let mut catalog = Catalog::default();
	let _watching = producer.subscribe();
	let mut ended = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	ended.autoselect = true;
	catalog.audio.renditions.insert("live".into(), ended.clone());
	ended.end = Some(2_000);
	catalog.audio.renditions.insert("ended".into(), ended);

	producer.sync(&source, &catalog);
	let state = producer.state.read();
	assert!(state.waiting.contains_key(&(Kind::Audio, "live".into())));
	assert!(!state.waiting.contains_key(&(Kind::Audio, "ended".into())));
}

#[test]
fn waiting_skips_unservable_paths() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, _driver) = Spawner::new();
	let producer = Producer::new(Duration::from_secs(30), spawner, false);
	let _watching = producer.subscribe();
	let mut catalog = Catalog::default();
	for name in ["valid", ".."] {
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.autoselect = true;
		catalog.audio.renditions.insert(name.into(), audio);
		catalog.video.renditions.insert(
			name.into(),
			hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
		);
		catalog.text.renditions.insert(
			name.into(),
			hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8),
		);
	}
	producer.sync(&source, &catalog);
	let state = producer.state.read();
	for kind in [Kind::Video, Kind::Audio, Kind::Text] {
		assert!(state.waiting.contains_key(&(kind, "valid".into())));
		assert!(!state.waiting.contains_key(&(kind, "..".into())));
	}
}
