//! [`Producer::finish`]: the last counters off the interval, then the end of the broadcast.

use super::*;

/// Everything buffered on `reader`, which must have ended: the newest state, if any.
fn drain<T: serde::de::DeserializeOwned + Unpin>(reader: &mut Reader<T>) -> Option<T> {
	let mut last = None;
	loop {
		match reader.0.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(value))) => last = Some(value.value),
			Poll::Ready(Ok(None)) => return last,
			Poll::Ready(Err(err)) => panic!("read: {err}"),
			Poll::Pending => panic!("the track never ended"),
		}
	}
}

/// Let the publisher run without moving the clock.
async fn settle() {
	for _ in 0..8 {
		tokio::task::yield_now().await;
	}
}

/// Counters that moved since the last interval are published by `finish` at once, and every
/// track then ends cleanly, while a clone of the producer lives. A reader that just joined
/// gets them too.
#[tokio::test(start_paused = true)]
async fn finish_publishes_the_final_counters_and_ends() {
	let origin = produce_origin();
	let mut events = origin.consume().with_hidden(true).routes();
	let config = Config::new(origin.clone()).with_node(Path::from_static("sjc"));
	let (producer, publisher) = Producer::new(config).unwrap();
	hold_whole(producer.registry());
	let publisher = tokio::spawn(publisher.run());
	let clone = producer.clone();
	let session = || {
		producer
			.registry()
			.tier(Tier::default())
			.session(moq_net::stats::SessionInfo::new(Path::from_static("acme")).with_root(Path::from_static("acme")))
	};
	let _first = session();
	drive_tick().await;

	let announced = take_identities(&mut events);
	let node = announced
		.iter()
		.find(|(path, ..)| path == ".stats/node/sjc")
		.expect("announced");
	let stats = origin.consume().request(node.0.as_str(), None).await.expect("resolve");
	let mut totals: Reader<TotalsFrame> = reader(&stats, crate::TOTALS_TRACK).await;
	assert_eq!(totals.try_last().expect("a first frame")[""].sessions.active(), 1);
	let mut presence = hold_presence(&stats, "acme").await;
	presence.try_last();

	let _second = session();
	settle().await;
	assert!(totals.try_next().is_none(), "published before the interval was up");
	let mut late: Reader<TotalsFrame> = reader(&stats, crate::TOTALS_TRACK).await;

	let before = kio::clock::now();
	producer.finish();
	producer.finish();
	settle().await;
	assert_eq!(kio::clock::now(), before, "the finish waited for the clock");
	assert!(publisher.is_finished(), "a producer clone held the publisher");
	publisher.await.unwrap();

	for reader in [&mut totals, &mut late] {
		let last = drain(reader).expect("a final frame");
		assert_eq!(last[""].sessions.active(), 2, "the final counters were dropped");
	}
	assert_eq!(drain(&mut presence).expect("a final frame")[""].active(), 2);
	let ended = take_identities(&mut events);
	assert_eq!(ended.len(), announced.len(), "{ended:?}");
	assert!(ended.iter().all(|(_, active, _)| !active), "{ended:?}");
	clone.finish();
}

/// The final drain lands in the same millisecond as the last one, and still publishes every
/// track that wants a new group, under a key past the last.
#[tokio::test(start_paused = true)]
async fn the_final_drain_passes_the_last_one() {
	let origin = produce_origin();
	let (producer, publisher) = Producer::new(Config::new(origin.clone())).unwrap();
	hold_whole(producer.registry());
	let Publisher(Run::Idle(task, ..)) = publisher else {
		panic!("not yet run");
	};
	let mut drain = Drain::new(*task);
	let now = kio::clock::now();
	drain.collect();
	drain.publish(now);
	let totals = |drain: &mut Drain| {
		node(&mut drain.top)
			.totals
			.output
			.as_ref()
			.unwrap()
			.snapshot
			.largest
			.expect("a group")
	};
	let first = totals(&mut drain);

	let _session = producer
		.registry()
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(Path::from_static("acme")));
	// The next frame opens a group, as one for a joiner does.
	node(&mut drain.top)
		.totals
		.output
		.as_mut()
		.unwrap()
		.snapshot
		.encoder
		.reset();
	drain.collect();
	drain.publish_final(now);
	assert_eq!(totals(&mut drain), first + 1);
}

/// A producer finished before its publisher first runs announces nothing, and neither a
/// disabled producer nor one with no publisher minds a finish.
#[tokio::test(start_paused = true)]
async fn finish_before_the_first_poll_announces_nothing() {
	let origin = produce_origin();
	let mut events = origin.consume().with_hidden(true).routes();
	let (producer, publisher) = Producer::new(Config::new(origin.clone())).unwrap();
	hold_whole(producer.registry());
	producer.finish();
	publisher.run().await;
	settle().await;
	assert_eq!(take_identities(&mut events), []);

	Producer::disabled().finish();
}

/// Outcomes recorded since the last interval reach their reader before the track ends.
#[tokio::test(start_paused = true)]
async fn finish_flushes_pending_outcomes() {
	let (producer, origin) = test_producer(None);
	let (_, stats) = announced(&origin).await;
	let mut outcomes = crate::consume::Consumer::new(stats)
		.outcomes(Path::from_static("acme"))
		.unwrap();
	assert!(outcomes.poll_next(&kio::Waiter::noop()).is_pending());
	drive_tick().await;
	assert!(outcomes.poll_next(&kio::Waiter::noop()).is_pending());

	// Enough that the rest wait for the interval's end, as one summary.
	let handle = producer.registry().tier(Tier::default());
	for _ in 0..100 {
		handle.refuse(moq_net::stats::Refusal::new(
			Path::from_static("acme"),
			moq_net::stats::RefusalKind::Forbidden,
		));
	}
	producer.finish();
	settle().await;
	let mut refused = 0;
	loop {
		match outcomes.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(crate::Outcome::Refused { .. }))) => refused += 1,
			Poll::Ready(Ok(Some(crate::Outcome::Summary { refused: rest, .. }))) => refused += rest.forbidden,
			Poll::Ready(Ok(None)) => break,
			other => panic!("{other:?}"),
		}
	}
	assert_eq!(refused, 100);
}

#[derive(Debug)]
struct SeenObservation {
	is_final: bool,
	traffic: usize,
	sessions: usize,
	closed_sessions: usize,
}

fn observer(seen: std::sync::Arc<std::sync::Mutex<Vec<SeenObservation>>>) -> Observer {
	Observer::new(move |observation| {
		seen.lock().unwrap().push(SeenObservation {
			is_final: observation.is_final,
			traffic: observation.report.traffic.len(),
			sessions: observation.report.sessions.len(),
			closed_sessions: observation.report.sessions.iter().filter(|entry| entry.closed).count(),
		});
	})
}

/// Every scheduled drain invokes the observer, and finishing invokes one final drain that can
/// contain rows pruned by that readout.
#[tokio::test(start_paused = true)]
async fn observer_sees_periodic_and_final_pruned_reports() {
	let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let origin = produce_origin();
	let (producer, publisher) = Producer::new(
		Config::new(origin)
			.with_interval(std::time::Duration::from_secs(1))
			.with_observer(observer(seen.clone())),
	)
	.unwrap();
	let publisher = tokio::spawn(publisher.run());
	let session = producer
		.registry()
		.tier(Tier::default())
		.session(moq_net::stats::SessionInfo::new(Path::from_static("observer")));
	drive_tick().await;
	{
		let observed = seen.lock().unwrap();
		let periodic = observed
			.iter()
			.find(|observation| !observation.is_final)
			.expect("periodic observation");
		assert!(periodic.sessions > 0);
		assert_eq!(periodic.traffic, 0);
	}

	drop(session);
	producer.finish();
	publisher.await.unwrap();
	let seen = seen.lock().unwrap();
	let final_observation = seen.last().expect("final observation");
	assert!(final_observation.is_final);
	assert!(
		final_observation.closed_sessions > 0,
		"final drain prunes the dropped session"
	);
}

/// Dropping the last producer clone closes the publisher at the next tick, without a final
/// observer readout because no explicit finish requested one.
#[tokio::test(start_paused = true)]
async fn observer_has_no_final_report_when_producer_drops() {
	let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let origin = produce_origin();
	let (producer, publisher) = Producer::new(Config::new(origin).with_observer(observer(seen.clone()))).unwrap();
	let publisher = tokio::spawn(publisher.run());
	drive_tick().await;
	drop(producer);
	publisher.await.unwrap();
	assert!(seen.lock().unwrap().iter().all(|observation| !observation.is_final));
}
