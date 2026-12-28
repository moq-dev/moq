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
