use std::collections::BTreeMap;
use std::task::Poll;

use crate::{Bucket, BucketFrame, Prefix, PrefixFrame, Totals, TotalsFrame};

use super::*;

#[test]
fn consumer_wraps_a_broadcast() {
	let broadcast = moq_net::broadcast::Info::new().produce().consume();
	let _consumer = Consumer::new(broadcast);
	assert_eq!(
		crate::prefix_track(moq_net::Path::from_static("room")),
		"room/prefix.json"
	);
	assert!(crate::bucket_track(moq_net::Path::empty(), &crate::Epoch::mint()).starts_with("bucket."));
}

#[test]
fn every_surviving_track_round_trips_a_snapshot() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let totals_track = broadcast
		.create_track(crate::TOTALS_TRACK, moq_net::track::Info::default())
		.unwrap();
	let prefix_track = broadcast
		.create_track(
			crate::prefix_track(moq_net::Path::from_static("room")),
			moq_net::track::Info::default(),
		)
		.unwrap();
	let epoch = crate::Epoch::mint();
	let bucket_track = broadcast
		.create_track(
			crate::bucket_track(moq_net::Path::empty(), &epoch),
			moq_net::track::Info::default(),
		)
		.unwrap();
	let mut totals_writer = moq_json::snapshot::Producer::new(totals_track, Default::default());
	let mut prefix_writer = moq_json::snapshot::Producer::new(prefix_track, Default::default());
	let mut bucket_writer = moq_json::snapshot::Producer::new(bucket_track, Default::default());
	let mut totals = Consumer::new(broadcast.consume()).totals().unwrap();
	let mut prefix = Consumer::new(broadcast.consume())
		.prefix(moq_net::Path::from_static("room"))
		.unwrap();
	let mut bucket = Consumer::new(broadcast.consume())
		.bucket(moq_net::Path::empty())
		.unwrap();
	let mut total = TotalsFrame::new();
	total.insert("".into(), Totals::default());
	let prefix_frame = PrefixFrame::from([("".into(), Prefix::default())]);
	let bucket_frame = BucketFrame {
		epoch,
		tiers: BTreeMap::from([("".into(), Bucket::default())]),
	};
	totals_writer.update(&total, moq_net::Timestamp::unscaled(0)).unwrap();
	prefix_writer
		.update(&prefix_frame, moq_net::Timestamp::unscaled(0))
		.unwrap();
	bucket_writer
		.update(&bucket_frame, moq_net::Timestamp::unscaled(0))
		.unwrap();
	let Poll::Ready(Ok(Some(received_totals))) = totals.poll_next(&kio::Waiter::noop()) else {
		panic!("totals snapshot did not round-trip")
	};
	assert_eq!(received_totals, total);
	let Poll::Ready(Ok(Some(received_prefix))) = prefix.poll_next(&kio::Waiter::noop()) else {
		panic!("prefix snapshot did not round-trip")
	};
	assert_eq!(received_prefix, prefix_frame);
	let received_bucket = (0..3).find_map(|_| match bucket.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(frame))) => Some(frame),
		Poll::Pending => None,
		Poll::Ready(Ok(None)) => panic!("bucket listing ended before its snapshot"),
		Poll::Ready(Err(err)) => panic!("bucket snapshot failed: {err}"),
	});
	assert_eq!(received_bucket, Some(bucket_frame));
}
