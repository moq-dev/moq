use super::*;
use moq_net::{Timestamp, frame::Frame};

#[tokio::test]
async fn reads_the_latest_still_then_each_newer_one() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	track.write_frame(Frame::new(Timestamp::unscaled(0), "old")).unwrap();
	track.write_frame(Frame::new(Timestamp::unscaled(1), "new")).unwrap();

	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	let still = consumer.latest().await.unwrap().unwrap();
	assert_eq!(still.payload, "new");
	assert_eq!(still.timestamp, Timestamp::unscaled(1));
	assert!(consumer.poll_latest(&kio::Waiter::noop()).is_pending());

	track.write_frame(Frame::new(Timestamp::unscaled(2), "newer")).unwrap();
	assert_eq!(consumer.latest().await.unwrap().unwrap().payload, "newer");

	let _finished = track.finish().unwrap();
	assert!(consumer.latest().await.unwrap().is_none());
}

#[tokio::test]
async fn waits_for_the_first_still() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());
	assert!(consumer.poll_latest(&kio::Waiter::noop()).is_pending());
	track.write_frame(Frame::new(Timestamp::unscaled(0), "first")).unwrap();
	assert_eq!(consumer.latest().await.unwrap().unwrap().payload, "first");
}

#[tokio::test]
async fn a_failed_still_is_skipped_for_the_next() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("thumbnail", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::new(broadcast.consume().track("thumbnail").unwrap());

	// A still still arriving when it is given up, as one a newer sample supersedes mid-transfer.
	let mut partial = track
		.append_frame(moq_net::frame::Info {
			size: 8,
			timestamp: Timestamp::unscaled(0),
		})
		.unwrap();
	partial.write("half").unwrap();
	assert!(consumer.poll_latest(&kio::Waiter::noop()).is_pending());
	partial.abort();

	track.write_frame(Frame::new(Timestamp::unscaled(1), "whole")).unwrap();
	assert_eq!(consumer.latest().await.unwrap().unwrap().payload, "whole");
}
