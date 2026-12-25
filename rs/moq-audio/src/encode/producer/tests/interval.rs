use moq_mux::catalog::Stream;

use super::*;

/// A VP8 rendition declaring a 2 s GOP, reserved as moq-video's encoder reserves its own.
fn hinted_video(
	broadcast: &mut moq_net::broadcast::Producer,
	catalog: &moq_mux::catalog::Producer,
) -> moq_mux::container::Rendition<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig> {
	let track = broadcast
		.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	catalog
		.reserve()
		.with_interval(Duration::from_secs(2))
		.video(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
			config,
		)
		.unwrap()
}

/// Audio registered beside a hinted video while a capture holds the catalog, as `moq publish`
/// captures a camera and mic, declares the join interval in the first catalog: the audio states
/// its own longest group, so nothing waits on a window on-demand audio never writes without a
/// viewer.
#[tokio::test(start_paused = true)]
async fn audio_beside_hinted_video_declares_the_interval_in_the_first_catalog() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let gate = catalog.reserve();
	let _video = hinted_video(&mut broadcast, &catalog);
	let input = Input::default();
	let options = Options {
		track: Some("audio".into()),
		config: Config::from_input(crate::encode::Codec::Pcm, &input),
		..Options::default()
	};
	let _audio = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
	drop(gate);

	let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&consumer, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let first = catalogs.next().await.unwrap().expect("a catalog").value;
	assert_eq!(first.audio.renditions.keys().collect::<Vec<_>>(), ["audio"]);
	assert_eq!(first.sync.interval, Some(Duration::from_secs(2)));
}

/// The hint is the longest group the join cuts: whole packets up to the first that reaches it, so a
/// join that is no whole number of packets declares the packet that crosses it.
#[tokio::test(start_paused = true)]
async fn the_declared_interval_is_the_longest_group_the_join_cuts() {
	for (join, interval) in [(100, 100), (50, 60), (15, 20)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let gate = catalog.reserve();
		let input = Input::default();
		let options = Options {
			track: Some("audio".into()),
			// 20 ms packets.
			config: Config::from_input(crate::encode::Codec::Pcm, &input),
			join: Duration::from_millis(join),
			..Options::default()
		};
		let _audio = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
		drop(gate);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(Duration::from_millis(interval)),
			"a {join} ms join"
		);
	}
}
