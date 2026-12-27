//! Asking a publisher for a new group, and when that request is sent.

use super::*;

/// Poll `demand` for a change without waiting.
fn wanted_changed(demand: &mut Demand) -> Option<bool> {
	match demand.poll_wanted_changed(&kio::Waiter::noop()) {
		Poll::Ready(res) => Some(res.unwrap()),
		Poll::Pending => None,
	}
}

/// The first consumer of a track with no group asks for one, and nobody wants it once
/// the last one leaves.
#[test]
fn wanted_follows_the_first_consumer() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let mut demand = producer.demand();
	assert!(!demand.wanted());
	assert!(!refreshing(&demand), "nobody asks");
	assert_eq!(wanted_changed(&mut demand), Some(false), "the first call reports");
	assert_eq!(wanted_changed(&mut demand), None, "then only changes");

	let subscriber = producer.subscribe(None);
	assert!(demand.wanted());
	assert!(refreshing(&demand), "the first group");
	assert_eq!(wanted_changed(&mut demand), Some(true));
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand), "the group answered it");
	drop(subscriber);
	assert!(!demand.wanted());
	assert_eq!(wanted_changed(&mut demand), Some(false));
}

/// A join reads the newest group, and once its bytes after the first frame exceed the
/// ratio times the first frame it also wants the group after the newest. The cached group
/// is served either way: refresh is a request, not a hold.
#[test]
fn a_join_over_the_ratio_wants_a_new_group() {
	for (delta, wanted) in [(0, 0), (3, 0), (4, 1)] {
		let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
		refresh_group(&producer, delta);
		let mut subscriber = producer.subscribe(None);
		assert_eq!(producer.demand().wanted_start(), Some(wanted), "{delta} byte delta");
		assert_eq!(subscriber.assert_group().start, 0, "{delta} byte delta");
	}
}

/// A handed-out group keeps its track wanted once its subscription leaves, until a
/// reader reads its end: a finished group owes nothing more, even while still held.
#[test]
fn a_group_read_keeps_its_track_wanted_until_its_end() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let mut group = subscriber.assert_group();
	let other = group.clone();
	drop(subscriber);
	assert_eq!(producer.demand().wanted_start(), Some(0), "the group is read");

	writing.finish().unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0), "not read to its end yet");
	let waiter = kio::Waiter::noop();
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(group.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert!(!producer.demand().wanted(), "a clone reading the end ends it for all");
	drop(other);
}

/// A reader stopping at its range cap has not reached the group's end: the group is
/// still open, so it keeps its track wanted for the others and for a raised cap.
#[test]
fn a_range_cap_is_not_the_groups_end() {
	let producer = track_producer("test", Info::timed());
	let mut subscriber = producer.subscribe(None);
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let group = subscriber.assert_group();
	let mut capped = group.clone().with_range(..1);
	drop(subscriber);

	let waiter = kio::Waiter::noop();
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert!(matches!(capped.poll_finished(&waiter), Poll::Ready(Ok(1))));
	assert_eq!(
		producer.demand().wanted_start(),
		Some(0),
		"the cap is not the group's end"
	);
	drop(group);
	let producer = producer
		.abort_unwanted(Error::Stream(StreamError::Cancel))
		.expect_err("the capped reader can raise its cap");

	writing
		.write_frame(Frame::new(writing.key_time(), &b"delta"[..]))
		.unwrap();
	let mut capped = capped.with_range(..);
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(Some(_)))));
	writing.finish().unwrap();
	assert!(matches!(capped.poll_read_frame(&waiter), Poll::Ready(Ok(None))));
	assert_eq!(producer.demand().wanted_start(), None, "read to the group's end");
}

/// A fetched group keeps its track wanted after the fetch resolved, while it is read.
#[test]
#[cfg(feature = "async")]
fn a_fetched_group_keeps_its_track_wanted() {
	let producer = track_producer("test", Info::timed());
	let mut writing = producer.append_next().unwrap();
	writing
		.write_frame(Frame::new(writing.key_time(), &b"key"[..]))
		.unwrap();
	let group = producer
		.consume()
		.fetch_group(0, None)
		.now_or_never()
		.expect("cached")
		.unwrap();
	assert_eq!(producer.demand().wanted_start(), Some(0));
	drop(group);
	assert_eq!(producer.demand().wanted_start(), None);
}

/// Joins while a request is pending ask for the same group, so the publisher hears it
/// once. The group reaching it leaves nothing pending, and only a join over the ratio of
/// that group asks again.
#[test]
fn joins_coalesce_until_the_group_lands() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let demand = producer.demand();
	refresh_group(&producer, 4);
	let _a = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(1));
	let _b = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(1), "coalesced");

	refresh_group(&producer, 0);
	assert_eq!(demand.asked(), None, "group 1 answers it");
	let _c = producer.subscribe(None);
	assert_eq!(demand.asked(), None, "group 1 is under the ratio");

	refresh_group(&producer, 4);
	let _d = producer.subscribe(None);
	assert_eq!(demand.asked(), Some(3));
	assert!(refreshing(&demand));
}

/// A track without a ratio never asks for a group on a join.
#[test]
fn joins_without_refresh_ask_nothing() {
	let producer = track_producer("test", Info::default());
	refresh_group(&producer, 1000);
	let _subscriber = producer.subscribe(None);
	assert_eq!(producer.demand().wanted_start(), Some(0));
}

/// Only a join at the live edge counts: a subscription resuming from a fixed group
/// already has the newest group's start.
#[test]
fn a_fixed_start_is_no_join() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	refresh_group(&producer, 4);
	let _subscriber = producer.subscribe(Subscription::default().with_range(0..));
	assert_eq!(producer.demand().wanted_start(), Some(0));
}

/// The demand reports the track's closure as its abort reason.
#[test]
fn wanted_changed_errors_once_closed() {
	let producer = track_producer("test", Info::default());
	let mut demand = producer.demand();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		demand.poll_wanted_changed(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
	assert_eq!(demand.wanted_start(), None);
}

/// A refresh on a track with only a ratio is judged like a join: under the ratio it asks
/// nothing, over it the group past the newest.
#[test]
fn a_refresh_without_an_interval_is_judged_by_the_ratio() {
	let producer = track_producer("test", Info::default().with_refresh(Refresh::default().with_ratio(1)));
	let subscriber = producer.subscribe(None);
	refresh_group(&producer, 3);
	assert!(sent(&mut subscriber.refresh()), "nothing to send");
	assert_eq!(producer.demand().asked(), None);
	refresh_group(&producer, 4);
	let _refresh = subscriber.refresh();
	assert_eq!(producer.demand().asked(), Some(2));
}

/// A track that does not refresh never asks, however a reader asks.
#[test]
fn a_refresh_without_opting_in_asks_nothing() {
	let producer = track_producer("test", Info::default());
	let subscriber = producer.subscribe(None);
	refresh_group(&producer, 0);
	assert!(sent(&mut subscriber.refresh()), "nothing to send");
	elapse(&producer, Duration::from_secs(3600));
	assert!(!refreshing(&producer.demand()));
}

/// The interval caps how often a one-frame track makes groups: a request asks at once
/// when the newest group is old enough, and otherwise waits until it is, then asks once
/// however many readers asked meanwhile. A group landing first answers it.
#[test]
fn an_interval_defers_a_refresh_until_the_newest_group_is_old_enough() {
	let interval = Duration::from_secs(5);
	let info = Info::default().with_refresh(Refresh::default().with_interval(interval));
	let producer = track_producer("test", info);
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	assert!(refreshing(&demand), "the first group needs no interval");
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand));

	elapse(&producer, Duration::from_secs(2));
	let _refresh = subscriber.refresh();
	let late = producer.subscribe(None);
	assert!(!refreshing(&demand), "deferred, not dropped");
	elapse(&producer, Duration::from_secs(2));
	assert!(!refreshing(&demand), "still within the interval");
	elapse(&producer, Duration::from_secs(1));
	assert!(refreshing(&demand), "due once the newest group is the interval old");
	assert_eq!(demand.asked(), Some(1), "one group for every request");
	refresh_group(&producer, 0);
	assert!(!refreshing(&demand), "the new group answers every request");

	// A request made long after the newest group asks at once.
	elapse(&producer, Duration::from_secs(60));
	let _late = late.refresh();
	assert!(refreshing(&demand));
	refresh_group(&producer, 0);

	// A group landing while a request waits answers it.
	let _refresh = subscriber.refresh();
	refresh_group(&producer, 0);
	elapse(&producer, interval);
	assert!(!refreshing(&demand), "the landed group answered it");
}

/// A deferred refresh wakes the publisher parked on it once it comes due.
#[test]
fn a_deferred_refresh_wakes_the_publisher() {
	let interval = Duration::from_secs(5);
	let info = Info::default().with_refresh(Refresh::default().with_interval(interval));
	let producer = track_producer("test", info);
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	let _refresh = subscriber.refresh();

	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}
	let count = Arc::new(Count(std::sync::atomic::AtomicUsize::new(0)));
	let waiter = kio::Waiter::new(std::task::Waker::from(count.clone()));
	assert!(demand.poll_refresh(&waiter).is_pending());
	elapse(&producer, Duration::from_secs(4));
	assert_eq!(count.0.load(Ordering::SeqCst), 0, "not due yet");
	elapse(&producer, Duration::from_secs(1));
	assert!(count.0.load(Ordering::SeqCst) > 0, "woken when due");
	assert!(demand.poll_refresh(&waiter).is_ready());
}

/// With both, a join must outweigh the ratio, while a refresh needs only the interval.
#[test]
fn a_refresh_skips_the_ratio_when_an_interval_is_declared() {
	let refresh = Refresh::default().with_ratio(1).with_interval(Duration::from_secs(1));
	let producer = track_producer("test", Info::default().with_refresh(refresh));
	let demand = producer.demand();
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	elapse(&producer, Duration::from_secs(1));
	let _join = producer.subscribe(None);
	assert!(!refreshing(&demand), "a join under the ratio asks nothing");
	let _refresh = subscriber.refresh();
	assert!(refreshing(&demand), "a refresh asks");
}

/// A one-frame track whose refresh interval is 5s, with a subscriber, and a group made at
/// time zero.
fn interval_track() -> (Producer, Subscriber) {
	let info = Info::default().with_refresh(Refresh::default().with_interval(Duration::from_secs(5)));
	let producer = track_producer("test", info);
	let subscriber = producer.subscribe(None);
	elapse(&producer, Duration::ZERO);
	refresh_group(&producer, 0);
	(producer, subscriber)
}

/// A refresh resolves once it is sent: after the interval, when the publisher reads it.
/// Every caller in one interval window shares the one request and resolves with it.
#[test]
fn concurrent_refreshes_resolve_once_the_request_is_sent() {
	let (producer, subscriber) = interval_track();
	let demand = producer.demand();
	let mut first = subscriber.refresh();
	elapse(&producer, Duration::from_secs(2));
	let mut second = subscriber.refresh();
	let other = producer.subscribe(None);
	let mut third = other.ordered().control().refresh();
	assert!(!sent(&mut first) && !sent(&mut second) && !sent(&mut third), "deferred");

	elapse(&producer, Duration::from_secs(3));
	assert!(!sent(&mut first), "due, but nothing has read it");
	assert!(refreshing(&demand), "the publisher reads it");
	assert!(
		sent(&mut first) && sent(&mut second) && sent(&mut third),
		"one send resolves all"
	);
	assert!(
		sent(&mut subscriber.refresh()),
		"a later caller joins the request already sent"
	);
	assert_eq!(demand.asked(), Some(1), "one group answers them all");
}

/// A resolved refresh wakes its caller.
#[test]
#[cfg(feature = "async")]
fn a_sent_refresh_wakes_its_caller() {
	let (producer, subscriber) = interval_track();
	let refresh = subscriber.refresh();
	let mut task = std::pin::pin!(refresh);
	let waker = std::task::Waker::noop();
	let mut cx = std::task::Context::from_waker(waker);
	assert!(task.as_mut().poll(&mut cx).is_pending());
	elapse(&producer, Duration::from_secs(5));
	assert!(refreshing(&producer.demand()));
	assert!(matches!(task.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
}

/// Dropping the last caller's refresh before it is sent withdraws the request, but not
/// one another caller still waits on, one a join also made, or one already sent.
#[test]
fn dropping_a_refresh_withdraws_an_unsent_request() {
	let (producer, subscriber) = interval_track();
	let demand = producer.demand();
	drop(subscriber.refresh());
	elapse(&producer, Duration::from_secs(5));
	assert!(!refreshing(&demand), "withdrawn while deferred");

	// Due, but not yet read.
	drop(subscriber.refresh());
	assert!(!refreshing(&demand), "withdrawn while due");

	let kept = subscriber.refresh();
	drop(subscriber.refresh());
	assert!(refreshing(&demand), "another caller keeps it");
	drop(kept);
	assert!(refreshing(&demand), "sent, so it stays sent");
	refresh_group(&producer, 0);

	let refresh = subscriber.refresh();
	let _join = producer.subscribe(None);
	drop(refresh);
	elapse(&producer, Duration::from_secs(5));
	assert!(refreshing(&demand), "the join's request stays");
}

/// A refresh resolves without sending anything when a group answers it first, and
/// errors when the track closes first.
#[test]
fn a_refresh_ends_with_the_group_or_the_track() {
	let (producer, subscriber) = interval_track();
	let mut refresh = subscriber.refresh();
	refresh_group(&producer, 0);
	assert!(sent(&mut refresh), "the landed group answered it");

	let mut refresh = subscriber.refresh();
	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(matches!(
		refresh.poll(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
	));
}
