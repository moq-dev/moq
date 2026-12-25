use super::*;

#[test]
fn exact_timestamps_survive_reads() {
	for compression in [moq_net::track::Compression::None, moq_net::track::Compression::Deflate] {
		let scale = moq_net::Timescale::new(90_000).unwrap();
		// Every state is read, superseded groups included, so they must stay fresh.
		let info = moq_net::track::Info::default()
			.with_timescale(scale)
			.with_compression(compression)
			.with_max_age(None);
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("data", info)
			.unwrap();
		let mut consumer = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
		let mut newest = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
		let mut producer = crate::snapshot::Producer::new(track, crate::snapshot::Config::default());
		let times = [0, 810_001, 990_007];
		for (n, ticks) in times.into_iter().enumerate() {
			let at = moq_net::Timestamp::new(ticks, scale).unwrap();
			producer
				.update(
					&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
					at,
				)
				.unwrap();
			if n == 1 {
				producer.cut().unwrap();
			}
			let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&kio::Waiter::noop()) else {
				panic!("missing state {n}")
			};
			assert_eq!(value.value["n"].as_u64().unwrap(), n as u64);
			let at = value.at;
			assert_eq!(at.value(), ticks);
			assert_eq!(at.scale(), Some(scale));
		}
		let _finished = producer.finish().unwrap();
		assert!(matches!(
			consumer.poll_next(&kio::Waiter::noop()),
			Poll::Ready(Ok(None))
		));
		let Poll::Ready(Ok(Some(value))) = newest.poll_latest(&kio::Waiter::noop()) else {
			panic!("missing latest state")
		};
		assert_eq!(value.value["n"].as_u64().unwrap(), 2);
		assert_eq!(value.at.value(), 990_007);
		assert_eq!(value.at.scale(), Some(scale));
	}
}

#[test]
fn latest_advances_the_same_cursor_as_next() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track(
			"data",
			moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate),
		)
		.unwrap();
	let mut consumer = Consumer::<serde_json::Value>::new(track.consume(), Default::default());
	let mut producer = crate::snapshot::Producer::new(track, crate::snapshot::Config::default());
	let waiter = kio::Waiter::noop();
	for n in 0..3 {
		producer
			.update(
				&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
				moq_net::Timestamp::unscaled(n),
			)
			.unwrap();
		if n == 0 {
			let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
				panic!("missing first state")
			};
			assert_eq!(value.value["n"].as_u64().unwrap(), 0);
			assert_eq!(value.at.scale(), None);
		}
	}
	let Poll::Ready(Ok(Some(value))) = consumer.poll_latest(&waiter) else {
		panic!("missing latest state")
	};
	assert_eq!(value.value["n"].as_u64().unwrap(), 2);
	assert_eq!(value.at.scale(), None);
	assert!(consumer.poll_next(&waiter).is_pending());
	let n = 3;
	producer
		.update(
			&serde_json::json!({"n": n, "padding": "large-repeated-value-for-deltas"}),
			moq_net::Timestamp::unscaled(n),
		)
		.unwrap();
	let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
		panic!("missing new state")
	};
	assert_eq!(value.value["n"].as_u64().unwrap(), 3);
	let _finished = producer.finish().unwrap();
	assert!(matches!(consumer.poll_latest(&waiter), Poll::Ready(Ok(None))));
}
