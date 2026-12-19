use super::*;

#[tokio::test(start_paused = true)]
async fn capture_gaps_accumulate_in_codec_packets() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let options = Options {
		track: Some("audio".into()),
		..Options::default()
	};
	let input = Input::new(44_100, crate::Layout::Stereo);
	let producer = Producer::new(&broadcast, catalog.clone(), input, &options).unwrap();
	let mut remainder = 0;
	// A 20 ms packet at this stereo input is 1,764 interleaved samples.
	for (lost, packets) in [(1_763, 0), (2, 1), (3_527, 3)] {
		producer.report_capture_loss(lost, &mut remainder);
		assert_eq!(catalog.stats()["audio"].skipped, packets);
	}
}
