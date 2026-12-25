use super::*;

#[test]
fn a_reader_can_update_its_live_delay_window() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("data", moq_net::track::Info::default())
		.unwrap();
	let mut consumer = Consumer::<serde_json::Value>::new(
		track.consume(),
		Config {
			priority: 5,
			delay: std::time::Duration::from_millis(100),
			..Default::default()
		},
	);
	assert_eq!(
		track.subscription().expect("the consumer subscribed").ranges,
		[moq_net::track::Range::from(moq_net::track::Start::Live {
			min: None,
			max: Some(std::time::Duration::from_millis(100)),
		})
		.with_priority(5)]
	);
	consumer
		.set_delay(Delay {
			min: std::time::Duration::from_millis(250),
			max: std::time::Duration::from_millis(1000),
		})
		.unwrap();
	assert_eq!(
		track.subscription().expect("the consumer retuned").ranges,
		[moq_net::track::Range::from(moq_net::track::Start::Live {
			min: None,
			max: Some(std::time::Duration::from_millis(1000)),
		})
		.with_priority(5)]
	);
	consumer
		.set_delay(Delay {
			min: std::time::Duration::from_millis(25),
			max: std::time::Duration::from_millis(75),
		})
		.unwrap();
	assert_eq!(
		track.subscription().expect("the consumer retuned").ranges,
		[moq_net::track::Range::from(moq_net::track::Start::Live {
			min: None,
			max: Some(std::time::Duration::from_millis(75)),
		})
		.with_priority(5)]
	);
}

#[test]
fn info_resolves_on_the_consumers_own_subscription() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("data").unwrap();
	let mut consumer =
		Consumer::<serde_json::Value>::new(broadcast.consume().track("data").unwrap(), Config::default());
	let waiter = kio::Waiter::noop();
	assert!(consumer.poll_info(&waiter).is_pending());
	let scale = moq_net::Timescale::new(90_000).unwrap();
	let mut producer = crate::snapshot::Producer::new(
		request.accept(moq_net::track::Info::default().with_timescale(scale)),
		crate::snapshot::Config::default(),
	);
	let Poll::Ready(Ok(info)) = consumer.poll_info(&waiter) else {
		panic!("the accepted track resolves")
	};
	assert_eq!(info.timescale, Some(scale));
	producer
		.update(&serde_json::json!({"n": 1}), moq_net::Timestamp::new(0, scale).unwrap())
		.unwrap();
	let Poll::Ready(Ok(Some(value))) = consumer.poll_next(&waiter) else {
		panic!("the resolved subscription reads")
	};
	assert_eq!(value.value["n"], 1);
}

#[test]
fn a_refusal_fails_info_and_every_read() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let request = broadcast.reserve_track("data").unwrap();
	let mut consumer =
		Consumer::<serde_json::Value>::new(broadcast.consume().track("data").unwrap(), Config::default());
	// Refused after the consumer subscribed, so only its own subscription can carry it.
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	let waiter = kio::Waiter::noop();
	assert!(matches!(
		consumer.poll_info(&waiter),
		Poll::Ready(Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::NotFound
		))))
	));
	assert!(matches!(
		consumer.poll_next(&waiter),
		Poll::Ready(Err(crate::Error::Net(moq_net::Error::Stream(
			moq_net::StreamError::NotFound
		))))
	));
}
