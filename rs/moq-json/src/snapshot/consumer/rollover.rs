use super::*;
use crate::snapshot::{Producer, encoder::MAX_DELTA_FRAMES};
use serde_json::{Value, json};

/// Drain every update before the next publish, as on a link that acknowledged the last
/// delta before rollover. Check the live reader's EOF directly: a read of just the next
/// value would also pass if it logged "snapshot group lost" and resynchronized.
#[test]
fn live_rollover_ends_the_previous_group_cleanly() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("data", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::<Value>::new(track.consume(), Config::default());
	let mut producer = Producer::new(track, crate::snapshot::Config::default().with_deltas(true));
	let waiter = kio::Waiter::noop();
	for n in 0..=MAX_DELTA_FRAMES {
		let value = json!({"n": n, "stable": "unchanged across deltas"});
		producer.update(&value, moq_net::Timestamp::unscaled(n as u64)).unwrap();
		if n == MAX_DELTA_FRAMES {
			let mut group = consumer.group.clone().unwrap();
			assert_eq!(group.index(), MAX_DELTA_FRAMES as u64);
			assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
		}
		let Poll::Ready(Ok(Some(next))) = consumer.poll_next(&waiter) else {
			panic!("missing update {n}");
		};
		assert_eq!(next.value, value);
	}
}
