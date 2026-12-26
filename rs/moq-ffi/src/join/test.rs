use super::*;
use moq_net::{Timescale, Timestamp, track};

fn ms(ms: u64) -> Duration {
	Duration::from_millis(ms)
}

fn delay(min: Option<u64>, max: Option<u64>) -> Delay {
	Delay::default().with_min(min.map(ms)).with_max(max.map(ms))
}

fn live(max: Option<u64>) -> Start {
	Start::Live {
		min: None,
		max: max.map(ms),
	}
}

fn ranges(ranges: &[Range]) -> Subscription {
	Subscription::default().with_ranges(ranges.iter().copied())
}

/// A raw reader subscribed to `asked` at `delay` that has yet to read, and its keeper running.
fn reader(track: &track::Producer, asked: &[Range], delay: Delay) -> (track::Subscriber, Join) {
	let subscriber = track.subscribe(subscription(delay, ranges(asked)));
	let (join, keeper) = Join::new(subscriber.control(), delay);
	kio::clock::sim::spawn(keeper.run());
	(subscriber, join)
}

fn track(timescale: Option<Timescale>) -> track::Producer {
	let info = track::Info::default().with_timescale(timescale).with_max_age(None);
	moq_net::broadcast::Info::default()
		.produce()
		.create_track("raw", Some(info))
		.unwrap()
}

/// Publish the groups starting at `starts`.
fn publish(track: &track::Producer, starts: &[u64]) {
	for start in starts {
		let at = match track.info().timescale {
			Some(scale) => Timestamp::new(*start, scale).unwrap(),
			None => Timestamp::unscaled(*start),
		};
		let group = track.append_group(moq_net::frame::Frame::new(at, b"x".as_slice()));
		group.unwrap().finish().unwrap();
	}
}

fn starts(join: &Join) -> Vec<Start> {
	(join.control().subscription().ranges.iter())
		.map(|range| range.start)
		.collect()
}

/// A stated min narrows the join, never past the max, and without one it reaches back by the max.
#[test]
fn a_join_reaches_back_by_the_min() {
	for (asked, start) in [
		(delay(None, None), Start::Oldest),
		(delay(None, Some(200)), live(Some(200))),
		(delay(Some(0), None), Start::LATEST),
		(delay(Some(100), Some(200)), live(Some(100))),
		(delay(Some(300), Some(200)), live(Some(200))),
	] {
		let asked = subscription(asked, ranges(&[Range::ALL, Range::from(Start::Time(7))]));
		let starts: Vec<_> = asked.ranges.iter().map(|range| range.start).collect();
		assert_eq!(starts, [start, Start::Time(7)], "{asked:?}");
	}
}

/// A join narrower than the max is held at the start its range resolved to until the max has
/// passed, with or without media time.
#[kio::test]
async fn a_narrow_join_is_held_until_the_max_passes() {
	for timescale in [Some(Timescale::MILLI), None] {
		let track = track(timescale);
		for start in [1_000, 2_000, 3_000] {
			publish(&track, &[start]);
			kio::clock::sleep(ms(1_000)).await;
		}
		// Reaching 1.5 s back from a second after the third group, which the second still covers.
		let (reader, join) = reader(&track, &[Range::ALL], delay(Some(1_500), Some(5_000)));
		assert_eq!(starts(&join), [live(Some(1_500))]);
		assert!(join.starting());
		let floor = reader.floor();
		join.start(floor, Some(3_000));
		assert!(!join.starting());
		let held = [Start::Time(floor.unwrap())];
		assert_ne!(held, [Start::Time(3_000)], "the reach is kept, {timescale:?}");
		assert_eq!(starts(&join), held);
		kio::clock::sleep(ms(4_990)).await;
		assert_eq!(starts(&join), held);
		kio::clock::sleep(ms(20)).await;
		assert_eq!(starts(&join), [live(Some(5_000))]);
	}
}

/// Beside history, only a join at the latest group knows where it started. One reaching further
/// widens once nothing it left out can come back.
#[kio::test]
async fn a_join_beside_history_starts_at_the_latest_group() {
	let past = Range::from(Start::Time(1_000)).with_end(2_000);
	let track = track(Some(Timescale::MILLI));
	publish(&track, &[1_000, 2_000, 3_000]);

	let (_reader, join) = reader(&track, &[past, Range::ALL], delay(Some(0), None));
	join.start(Some(1_000), Some(1_000));
	assert_eq!(starts(&join), [past.start, Start::LATEST], "history's own group");
	join.start(Some(1_000), Some(3_000));
	assert_eq!(starts(&join), [past.start, Start::Time(3_000)]);

	let (_reader, join) = reader(&track, &[past, Range::ALL], delay(Some(200), Some(1_000)));
	assert!(!join.starting());
	join.start(Some(1_000), Some(3_000));
	kio::clock::sleep(ms(790)).await;
	assert_eq!(starts(&join), [past.start, live(Some(200))]);
	kio::clock::sleep(ms(20)).await;
	assert_eq!(starts(&join), [past.start, live(Some(1_000))]);
}

/// A join already as wide as the max is never held, and takes a new max in place.
#[kio::test]
async fn a_whole_join_is_left_alone() {
	let track = track(Some(Timescale::MILLI));
	publish(&track, &[5_000]);
	let (reader, join) = reader(&track, &[Range::ALL], delay(None, Some(200)));
	assert!(!join.starting());
	join.start(reader.floor(), Some(5_000));
	for max in [200, 100, 900] {
		join.update(ranges(&[Range::ALL]), delay(None, Some(max))).unwrap();
		assert_eq!(starts(&join), [live(Some(max))]);
	}
}

/// An update keeps the join of a range already asked, before and after it is held, and joins only
/// an added range at the new delay. A max already past lets go of a held join at once, and one
/// lowered or raised moves when that is.
#[kio::test]
async fn an_update_keeps_the_joins_already_asked() {
	let added = Range::ALL.with_end(9_000);
	let track = track(Some(Timescale::MILLI));
	publish(&track, &[5_000]);
	let (_reader, join) = reader(&track, &[Range::ALL], delay(Some(0), Some(1_000)));
	let update = |asked: &[Range], delay| {
		join.update(ranges(asked), delay).unwrap();
		starts(&join)
	};

	let wide = delay(Some(500), Some(2_000));
	assert_eq!(update(&[Range::ALL, added], wide), [Start::LATEST, live(Some(500))]);
	assert_eq!(update(&[Range::ALL], wide), [Start::LATEST]);
	join.start(None, Some(5_000));
	let held = [Start::Time(5_000)];
	assert_eq!(starts(&join), held);
	kio::clock::sleep(ms(1_000)).await;
	assert_eq!(update(&[Range::ALL], delay(Some(50), Some(1_500))), held);
	kio::clock::sleep(ms(501)).await;
	assert_eq!(starts(&join), [live(Some(1_500))], "the reader never had to read");

	let own = Range::from(Start::Time(1));
	assert_eq!(
		update(&[own], wide),
		[own.start],
		"a start of its own replaces the join"
	);
	assert_eq!(update(&[Range::ALL], delay(Some(0), None)), [Start::LATEST]);
	join.start(None, Some(6_000));
	assert_eq!(update(&[Range::ALL], delay(Some(0), None)), [Start::Time(6_000)]);
	kio::clock::sleep(ms(700)).await;
	assert_eq!(update(&[Range::ALL], delay(Some(0), Some(600))), [live(Some(600))]);
}

/// The keeper leaves with its reader, releasing the subscription at once.
#[kio::test]
async fn a_dropped_join_ends_its_keeper() {
	let track = track(Some(Timescale::MILLI));
	let asked = delay(Some(0), None);
	let subscriber = track.subscribe(subscription(asked, ranges(&[Range::ALL])));
	let (join, keeper) = Join::new(subscriber.control(), asked);
	let keeper = kio::clock::sim::spawn(keeper.run());
	kio::clock::sleep(ms(1)).await;
	assert!(!keeper.is_finished());
	drop((subscriber, join));
	assert!(track.subscription().is_none(), "still in demand");
	keeper.await.unwrap();
}
