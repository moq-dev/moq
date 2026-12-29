use super::*;
use moq_net::bandwidth::{Allocator, Rate};

#[tokio::test(start_paused = true)]
async fn publication_reads_the_live_grant_between_frames() {
	local(async {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let estimate = moq_net::bandwidth::Producer::new();
		let options = Capture {
			encode: CaptureOptions {
				config: CaptureConfig {
					backend: encoder::Backend::Software,
					bitrate: Some(Rate::from_mbps(4)),
					..Default::default()
				},
				bandwidth: Allocator::new(estimate.consume()),
				..Default::default()
			},
			renditions: vec![Rendition::new("sd", 0.25).unwrap()],
			on_demand: false,
			..Capture::default()
		};
		let (_camera, stream) = camera();
		let (mut publication, driver) = publish_capture(broadcast.clone(), catalog, options).unwrap();
		let observer = publication.clone();
		assert_eq!(observer.grant(), None);
		let run = tokio::task::spawn_local(driver.run_from(Streams::new([stream])));
		status(&mut publication, |status| matches!(status, Status::Live)).await;
		assert_eq!(publication.grant(), None);
		estimate.set(Some(Rate::from_mbps(1))).unwrap();
		assert_eq!(observer.grant(), Some(Rate::from_mbps(1)));
		estimate.set(Some(Rate::from_mbps(8))).unwrap();
		assert_eq!(publication.grant(), Some(Rate::from_mbps(4)));
		run.abort();
		assert!(run.await.unwrap_err().is_cancelled());
		assert_eq!(observer.grant(), None);
	})
	.await
}
