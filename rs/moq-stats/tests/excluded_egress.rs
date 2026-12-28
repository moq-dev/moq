use moq_net::{Path, origin, stats};
use moq_stats::{Producer, TOTALS_TRACK, produce::Config};

#[tokio::test(start_paused = true)]
async fn excluded_egress_stops_while_the_publisher_keeps_serving() {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut config = Config::new(origin.clone()).with_prefix(".metrics".parse().unwrap());
	config.registry.tracks = true;
	let tier = stats::Tier::new(Path::from_static("viewer"));
	let total = config
		.registry
		.track_excluded_egress(config.prefix.clone(), tier.clone());
	let (producer, publisher) = Producer::new(config).unwrap();
	let _whole = producer.registry().level(Path::empty());
	tokio::spawn(publisher.run());
	let session = producer
		.registry()
		.tier(tier)
		.session(stats::SessionInfo::new(Path::empty()));
	let consumer = origin.consume().with_stats(session.clone());
	let broadcast = consumer
		.follow(".metrics/node", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let track = broadcast.track(TOTALS_TRACK).unwrap();
	let mut first = track.subscribe(None).await.unwrap().ordered();
	let mut group = first.next_group().await.unwrap().unwrap();
	assert_eq!(total.bytes(), 0);
	let frame = group.read_frame().await.unwrap().unwrap();
	assert!(!frame.payload.is_empty());
	let bytes = frame.payload.len() as u64;
	assert_eq!(total.bytes(), bytes);

	total.stop();
	let mut second = track.subscribe(None).await.unwrap().ordered();
	let mut group = second.next_group().await.unwrap().unwrap();
	assert!(!group.read_frame().await.unwrap().unwrap().payload.is_empty());
	total.stop();
	assert_eq!(total.bytes(), bytes);
	assert!(session.tracks().is_empty());
	let mut report = stats::Report::default();
	producer.registry().report(&mut report, moq_net::clock::Instant::now());
	assert!(report.traffic.is_empty());
	assert_eq!(producer.registry().snapshot().sessions()[0].1.sent_bytes, 0);
}
