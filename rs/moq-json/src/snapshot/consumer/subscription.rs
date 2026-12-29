use super::*;

/// `max` behind the live edge, at priority 5.
fn live(max: Duration) -> Subscription {
	let start = Start::Live {
		min: None,
		max: Some(max),
	};
	moq_net::track::Range::from(start).with_priority(5).into()
}

#[test]
fn a_reader_retunes_its_subscription_and_delay() {
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("data", moq_net::track::Info::default())
		.unwrap();
	let ms = Duration::from_millis;
	let config = Config {
		subscription: live(ms(10)),
		delay: Some(ms(100)),
		..Default::default()
	};
	let mut consumer = Consumer::<serde_json::Value>::new(track.consume(), config);
	let asked = || track.subscription().expect("the consumer subscribed").ranges;
	assert_eq!(asked(), live(ms(100)).ranges, "the delay replaces the live max");
	consumer.set_delay(ms(1000)).unwrap();
	assert_eq!(asked(), live(ms(1000)).ranges);
	// A delay set outlives the subscription it was set over, which it leaves as asked.
	consumer.update(live(ms(20))).unwrap();
	assert_eq!(asked(), live(ms(1000)).ranges);
	consumer.set_delay(None).unwrap();
	assert_eq!(asked(), live(ms(20)).ranges);
	// Only a live join has a delay to replace.
	consumer.set_delay(ms(50)).unwrap();
	consumer.update(Start::Oldest.into()).unwrap();
	assert_eq!(asked(), Subscription::from(Start::Oldest).ranges);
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
