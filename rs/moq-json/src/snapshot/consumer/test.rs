use super::*;
use crate::snapshot::Producer;
use serde_json::{Value, json};

/// The track hands a reader every group that landed since it joined, so a consumer without a delay
/// skips to the newest itself.
#[test]
fn a_reader_that_falls_behind_jumps_to_the_newest_group() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track(
			"data",
			moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(std::time::Duration::from_secs(30)),
		)
		.unwrap();
	let mut consumer = Consumer::<Value>::new(track.consume(), Config::default());
	let mut producer = Producer::new(track, crate::snapshot::Config::default().with_deltas(false));
	let waiter = kio::Waiter::noop();
	let mut put = |n: u64| {
		let at = moq_net::Timestamp::from_millis(n * 50).unwrap();
		producer.update(&json!({ "n": n }), at).unwrap();
	};
	let mut next = || match consumer.poll_next(&waiter) {
		Poll::Ready(Ok(Some(state))) => state.value["n"].as_u64(),
		_ => None,
	};
	put(0);
	assert_eq!(next(), Some(0));
	for n in 1..=5 {
		put(n);
	}
	assert_eq!(next(), Some(5));
	assert_eq!(next(), None);
}
