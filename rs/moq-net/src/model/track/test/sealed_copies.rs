//! A copy whose final group is declared but not held.

use super::*;

/// End the subscription feeding `producer` where it is, on a track ending at 8001.
fn seal(producer: &Producer) {
	producer.clone().finish_at(Position::group(8001)).unwrap();
	producer.finish_shared().unwrap();
}

/// A [`short`] copy whose subscription ended far short of the track's end.
fn sealed_short() -> (Producer, Requests) {
	let (producer, requests) = short();
	seal(&producer);
	(producer, requests)
}

/// The final group of a sealed copy is unknown until its upstream names it, so while a live
/// join asks for it the largest held is not final, and the join reads nothing below.
#[test]
fn a_sealed_copy_asks_for_its_final_group_before_a_live_join() {
	let (producer, _requests) = sealed_short();
	let noop = kio::Waiter::noop();
	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert!(reader.poll_recv_group(&noop).is_pending());
	assert_eq!(producer.subscription().unwrap().asks, [8000]);
	let mut edge = producer.consume();
	assert_eq!(edge.poll_largest(&noop), Poll::Ready(Some(Position::group(2000))));
	assert!(edge.poll_largest(&noop).is_pending(), "the final group may be newer");

	// Nothing starts past 2000: the publisher skipped the rest.
	producer.time_starts([(8000, Some(2000))]);
	assert_eq!(drain_groups(&mut reader), [2000]);
	assert!(matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))));
	assert_eq!(edge.poll_largest(&noop), Poll::Ready(None));

	// The copy keeps that answer once nobody asks, so a later join starts at once.
	drop(reader);
	producer.time_starts([]);
	let mut later = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut later), [2000]);
	assert!(producer.subscription().unwrap().asks.is_empty());
}

/// A read already open when its copy is sealed asks for the final group before it ends, having
/// read what is held.
#[test]
fn an_open_read_asks_for_a_sealed_copys_final_group_before_it_ends() {
	for ordered in [false, true] {
		let (producer, _requests) = short();
		let waiter = kio::Waiter::noop();
		producer.drop_groups(1..2000);
		let open = Range::from(Start::Oldest).with_order(Order::Ascending);
		let mut reader = producer.subscribe(Subscription::default().with_ranges([open]));
		let mut read = |waiter: &kio::Waiter| match ordered {
			true => reader.poll_next_group(waiter),
			false => reader.poll_recv_group(waiter),
		};
		for start in [0, 2000] {
			assert!(matches!(read(&waiter), Poll::Ready(Ok(Some(group))) if group.start == start));
		}
		assert!(read(&waiter).is_pending());
		seal(&producer);
		assert!(read(&waiter).is_pending(), "ordered={ordered}: 8000 is unknown");
		assert_eq!(producer.subscription().unwrap().asks, [8000], "ordered={ordered}");
		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let parked = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(read(&parked).is_pending());
		producer.time_starts([(8000, Some(2000))]);
		assert!(woken.load(std::sync::atomic::Ordering::Relaxed), "ordered={ordered}");
		assert!(matches!(read(&waiter), Poll::Ready(Ok(None))), "ordered={ordered}");
	}
}

/// A refusal to name the final group costs an open read none of the groups held: it asks only once
/// it handed them all out.
#[test]
fn an_open_read_asks_for_a_sealed_copys_final_group_after_every_group_held() {
	for ordered in [false, true] {
		let (producer, _requests) = sealed_short();
		producer.drop_groups(1..2000);
		let noop = kio::Waiter::noop();
		let every = Range::from(Start::Live { min: None, max: None }).with_order(Order::Ascending);
		let mut reader = producer.subscribe(Subscription::default().with_ranges([every]));
		let mut read = || match ordered {
			true => reader.poll_next_group(&noop),
			false => reader.poll_recv_group(&noop),
		};
		for start in [0, 2000] {
			assert!(matches!(read(), Poll::Ready(Ok(Some(group))) if group.start == start));
			assert!(producer.subscription().unwrap().asks.is_empty(), "ordered={ordered}");
		}
		assert!(read().is_pending());
		assert_eq!(producer.subscription().unwrap().asks, [8000], "ordered={ordered}");
		producer.refuse_time(8000, Error::Stream(StreamError::NotFound));
		assert!(matches!(read(), Poll::Ready(Err(_))), "ordered={ordered}");
	}
}

/// The final group's first frame ends an open read that already took the group, though nothing else
/// about the track changes.
#[test]
fn an_open_read_on_a_sealed_copy_wakes_at_its_final_groups_first_frame() {
	for ordered in [false, true] {
		let (producer, _requests) = sealed_short();
		producer.drop_groups(1..2000);
		producer.drop_groups(2001..8000);
		let open = Range::from(Start::Oldest).with_order(Order::Ascending);
		let mut reader = producer.subscribe(Subscription::default().with_ranges([open]));
		let mut read = |waiter: &kio::Waiter| match ordered {
			true => reader.poll_next_group(waiter),
			false => reader.poll_recv_group(waiter),
		};
		let noop = kio::Waiter::noop();
		let mut last = producer.create_empty(group::Info { start: 8000 }).unwrap();
		for start in [0, 2000, 8000] {
			assert!(matches!(read(&noop), Poll::Ready(Ok(Some(group))) if group.start == start));
		}
		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let parked = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(read(&parked).is_pending(), "ordered={ordered}");
		last.write_frame(Frame::new(last.key_time(), &b"x"[..])).unwrap();
		assert!(woken.load(std::sync::atomic::Ordering::Relaxed), "ordered={ordered}");
	}
}

/// The final group reported but never delivered, a sealed copy asks for it once, even when the
/// answer only repeats what the live subscription was told of that time before the end: a widening
/// read then ends rather than wait for good.
#[test]
fn a_sealed_copy_takes_an_answer_its_live_subscription_heard() {
	let (producer, _requests) = short();
	producer.report_largest(Position::group(8000), true);
	producer.time_starts([(8000, Some(2000))]);
	seal(&producer);
	let noop = kio::Waiter::noop();
	let latest = Subscription::default().with_ranges([Range::from(Start::LATEST)]);
	let mut reader = producer.subscribe(latest.with_max(None));
	assert_eq!(drain_groups(&mut reader), [2000, 0]);
	assert!(
		reader.poll_recv_group(&noop).is_pending(),
		"the final group may be newer"
	);
	assert_eq!(producer.subscription().unwrap().asks, [8000]);
	producer.time_starts([(8000, Some(2000))]);
	assert!(reader.poll_recv_group(&noop).is_pending(), "the rest is fetched");
	assert!(producer.subscription().unwrap().asks.is_empty(), "answered");
	producer.skip_groups(1..2000);
	producer.skip_groups(2001..8001);
	assert!(matches!(reader.poll_recv_group(&noop), Poll::Ready(Ok(None))), "ended");
}

/// The publisher dropping every group past the newest held leaves none to ask for.
#[test]
fn a_sealed_copy_asks_for_no_dropped_final_group() {
	let (producer, _requests) = sealed_short();
	producer.drop_groups(2001..8001);
	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert_eq!(drain_groups(&mut reader), [2000]);
	assert!(producer.subscription().unwrap().asks.is_empty());
}

/// A reader following the largest waits for the tail only as long as another asks for it: the
/// last one leaving unanswered wakes it to the end.
#[test]
fn a_sealed_copys_largest_ends_once_no_join_asks_for_its_tail() {
	let (producer, _requests) = sealed_short();
	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let mut edge = producer.consume();
	assert_eq!(
		edge.poll_largest(&kio::Waiter::noop()),
		Poll::Ready(Some(Position::group(2000)))
	);
	let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
	assert!(edge.poll_largest(&waiter).is_pending());
	drop(reader);
	assert!(
		woken.load(std::sync::atomic::Ordering::Relaxed),
		"nothing asks for the tail any more"
	);
	assert_eq!(edge.poll_largest(&waiter), Poll::Ready(None));
}

/// Until the final group's first frame, nothing says the groups below it are too old for the
/// join, so none is delivered. The one just below may then reach right up to it. Mirrors JS.
#[test]
fn a_sealed_copy_holds_a_live_join_until_its_final_group_starts() {
	let (producer, _requests) = sealed_short();
	let noop = kio::Waiter::noop();
	let max = Some(Duration::from_secs(1));
	let mut reader =
		producer.subscribe(Subscription::default().with_ranges([Range::from(Start::Live { min: None, max })]));
	assert!(reader.poll_recv_group(&noop).is_pending());
	let mut last = producer.create_empty(group::Info { start: 8000 }).unwrap();
	assert!(reader.poll_recv_group(&noop).is_pending(), "no frame measures 2000 yet");
	last.write_frame(Frame::new(last.key_time(), &b"x"[..])).unwrap();
	last.finish().unwrap();
	assert_eq!(drain_groups(&mut reader), [8000, 2000]);
}

/// A live join on an ended copy starts at the final group its upstream names, not at the edge an
/// earlier answer named, below which it would report history it never asked for as given up. Mirrors
/// JS `a late live join on a sealed copy starts at its final group`.
#[test]
fn a_late_live_join_on_a_sealed_copy_starts_at_its_final_group() {
	for updated in [false, true] {
		for ordered in [false, true] {
			let producer = track_producer("test", Info::timed().with_max_age(None));
			producer.received();
			producer.anchored();
			producer.await_edge();
			let _requests = producer.requests();
			write_group(&producer, 0);
			producer.report_latest(Some(crate::track::Latest { through: None }));
			for key in [3000, 4000, 5000] {
				write_group(&producer, key);
			}
			seal(&producer);
			let noop = kio::Waiter::noop();
			let latest = Subscription::default().with_ranges([Range::from(Start::LATEST)]);
			let mut reader = match updated {
				true => producer.subscribe(
					Subscription::default().with_ranges([Range::from(Start::Time(5000)).with_end(Some(5000))]),
				),
				false => producer.subscribe(latest.clone()),
			};
			if updated {
				reader.update(latest).unwrap();
			}
			let read = |reader: &mut Subscriber| match ordered {
				true => reader.poll_next_group(&noop),
				false => reader.poll_recv_group(&noop),
			};
			assert!(read(&mut reader).is_pending());
			let mut last = producer.create_empty(group::Info { start: 8000 }).unwrap();
			last.write_frame(Frame::new(last.key_time(), &b"x"[..])).unwrap();
			last.finish().unwrap();
			assert!(matches!(read(&mut reader), Poll::Ready(Ok(Some(group))) if group.start == 8000));
			assert!(matches!(read(&mut reader), Poll::Ready(Ok(None))));
			let start = reader.resolved_keys([0])[0].map(|range| range.start);
			assert_eq!(start, Some(8000), "updated {updated}, ordered {ordered}");
			assert!(
				reader.poll_drop(&noop).is_pending(),
				"updated {updated}, ordered {ordered}"
			);
		}
	}
}

/// A fetched slice of the final group names it, but a live join reads it whole.
#[test]
fn a_sealed_copy_asks_past_a_fetched_slice_of_its_final_group() {
	let (producer, requests) = sealed_short();
	let noop = kio::Waiter::noop();
	let _fetch = producer.consume().fetch_group(
		7000,
		group::Fetch {
			frame_start: 1,
			..Default::default()
		},
	);
	let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
		panic!("no fill for the fetch");
	};
	let mut slice = fill.accept(Info::timed().with_max_age(None)).unwrap().unwrap();
	slice.write_frame(Frame::new(slice.key_time(), &b"tail"[..])).unwrap();
	slice.finish().unwrap();

	let mut reader = producer.subscribe(Subscription::default().with_ranges([Range::from(Start::LATEST)]));
	assert!(reader.poll_recv_group(&noop).is_pending(), "neither 2000 nor the slice");
	let asks = producer.subscription().unwrap().asks;
	assert!(asks.contains(&8000), "{asks:?}");
}
