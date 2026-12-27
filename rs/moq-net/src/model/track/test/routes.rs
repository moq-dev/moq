//! A routed track's readers as its serving copy changes.

use super::*;

/// A front reader's pending refresh outlives the copy it asked: once that copy closes
/// while the logical track is open, it asks the copy the route serves next, and resolves
/// when that one is sent. Only the logical track closing rejects it. The same holds
/// through a chain of fronts, where the switch happens on the inner one.
#[test]
fn a_front_refresh_moves_to_the_next_copy() {
	let info = Info::default().with_refresh(Refresh::default().with_interval(Duration::from_secs(5)));
	let copy = || {
		let copy = track_producer("test", info.clone());
		elapse(&copy, Duration::ZERO);
		refresh_group(&copy, 0);
		copy
	};
	let front = || {
		let routes = super::super::super::resume::Producer::new();
		let logical =
			RouteRequest::new(Arc::new(broadcast::Info::default()), "test", routes.consume()).accept(info.clone());
		(routes, logical)
	};
	for chained in [false, true] {
		let (routes, logical) = front();
		// The front whose route switches: the outer one's own, or the one it serves from.
		let (routes, _inner) = match chained {
			false => (routes, None),
			true => {
				let (inner_routes, inner) = front();
				routes.serve(inner.consume());
				(inner_routes, Some((routes, inner)))
			}
		};
		let first = copy();
		routes.serve(first.consume());
		let subscriber = logical.consume().subscribe(None).now_or_never().unwrap().unwrap();

		let (woken, waiter) = Flag::waiter();
		let mut refresh = subscriber.refresh();
		assert!(refresh.poll(&waiter).is_pending(), "deferred on the first copy");
		first.abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert!(woken.take());
		assert!(refresh.poll(&waiter).is_pending(), "the logical track is still open");

		let second = copy();
		// Something reading the copy, so its publisher sees demand: a chained front's
		// reader subscribes only once it reads.
		let _reader = second.subscribe(None);
		routes.serve(second.consume());
		assert!(woken.take(), "the new copy wakes it");
		assert!(refresh.poll(&waiter).is_pending(), "deferred on the new copy");
		elapse(&second, Duration::from_secs(5));
		assert!(refreshing(&second.demand()), "asked of the new copy");
		assert!(sent(&mut refresh));

		refresh_group(&second, 0);
		let mut refresh = subscriber.refresh();
		assert!(refresh.poll(&waiter).is_pending());
		logical.abort(Error::Stream(StreamError::Cancel));
		assert!(matches!(
			refresh.poll(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
		));
		assert!(
			matches!(
				subscriber.refresh().poll(&waiter),
				Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
			),
			"asked after the logical track closed"
		);
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn ordered_next_skip_follows_front_route_switches_and_wakes() {
	let routes = super::super::super::resume::Producer::new();
	let logical =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(Info::timed());

	let track1 = track_producer("video", Info::timed());
	track1.received();
	let req1 = track1.requests();
	routes.serve(track1.consume());

	let mut ordered = logical
		.consume()
		.subscribe(replay().ordered(Order::Ascending))
		.await
		.unwrap()
		.ordered();

	write_group(&track1, 0);
	req1.skip_groups(1..4);
	write_group(&track1, 4);
	assert_eq!(ordered.next_skip().await, Some(1..4));
	assert_eq!(ordered.next_group().await.unwrap().unwrap().start, 0);
	assert_eq!(ordered.next_group().await.unwrap().unwrap().start, 4);

	// Switch to route 2 of the same identity; skips from route 2 (including a late skip) arrive.
	let track2 = track_producer("video", Info::timed());
	track2.received();
	let req2 = track2.requests();
	routes.serve(track2.consume());

	req2.skip_groups(5..8);
	write_group(&track2, 8);
	assert_eq!(ordered.next_skip().await, Some(5..8));

	// Late skip below cursor on route 2 still arrives.
	req2.skip_groups(0..1);
	assert_eq!(ordered.next_skip().await, Some(0..1));

	// Closing both routes and logical track ends next_skip cleanly.
	drop(req1);
	drop(req2);
	drop(track1);
	drop(track2);
	drop(routes);
	drop(logical);
	assert_eq!(ordered.next_skip().await, None);
}

#[test]
#[cfg(feature = "async")]
fn ordered_next_skip_front_wakes_on_route_switch_without_media_reads() {
	let routes = super::super::super::resume::Producer::new();
	let logical =
		RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(Info::timed());

	let track1 = track_producer("video", Info::timed());
	track1.received();
	let req1 = track1.requests();
	routes.serve(track1.consume());

	let mut ordered = logical
		.consume()
		.subscribe(Subscription::default().with_ranges([Range::ALL.with_order(Order::Ascending)]))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let (flag, waiter) = Flag::waiter();

	// Park strictly on `poll_next_skip` with no skips on route 1.
	assert!(ordered.poll_next_skip(&waiter).is_pending());
	flag.take();

	// Switching to route 2 must wake the parked skip reader (registered against `self.generation`).
	let track2 = track_producer("video", Info::timed());
	track2.received();
	let req2 = track2.requests();
	req2.skip_groups(5..8);
	routes.serve(track2.consume());
	assert!(flag.take(), "route switch wakes parked poll_next_skip");

	// Even if route 1 and route 2 close and the front concludes right away, `poll_next_skip` must
	// sync route 2 and deliver `5..8` before returning `None`.
	drop(req1);
	drop(req2);
	drop(track1);
	drop(track2);
	drop(routes);
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(Some(5..8)));
	assert_eq!(ordered.poll_next_skip(&waiter), Poll::Ready(None));
}

/// A front bills its readers to the pool even though it has no groups to evict.
#[test]
fn routed_track_pays_only_through_its_readers() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let routes = super::super::super::resume::Producer::new();
	let request = RouteRequest::new(broadcast, "video", routes.consume());
	let account = request.state.read().cache.clone();
	assert!(account.track().is_none());
	let mut reader = account.reader();
	reader.set(1024);
	assert_eq!(pool.recorded(), 1024);
	assert!(reader.debt() > 0);
	reader.set(0);
	assert_eq!(reader.debt(), 0);
	assert_eq!(pool.recorded(), 0);
}

/// The front has not taken the request yet when the first reads park. They already
/// watch its routes, and resolve as soon as a copy serves.
#[test]
fn routed_track_consumer_waits_on_routes_from_birth() {
	let front = broadcast::Producer::front(broadcast::Info::default());
	let mut handler = front.requests();
	let consumer = front.consume().track("video").unwrap();
	let noop = kio::Waiter::noop();

	assert!(matches!(
		consumer.fetch_group(u64::MAX, None).now_or_never(),
		Some(Err(Error::Stream(StreamError::NotFound)))
	));
	let mut fetch = consumer.fetch_group(0, None);
	let (fetch_woken, fetch_waiter) = Flag::waiter();
	assert!(kio::Task::poll(&mut *fetch, &fetch_waiter).is_pending());
	let (group_woken, group_waiter) = Flag::waiter();
	assert!(consumer.poll_group(0, &group_waiter).is_pending());
	let (grouped_woken, grouped_waiter) = Flag::waiter();
	assert!(consumer.poll_past(None, &grouped_waiter).is_pending());
	let mut seen = None;
	let (largest_woken, largest_waiter) = Flag::waiter();
	assert!(
		consumer
			.poll_largest_after(&mut seen, Bounds::default(), &largest_waiter)
			.is_pending()
	);

	assert!(
		consumer.arrivals().is_none(),
		"even the queued track has no arrival ledger"
	);
	let Poll::Ready(Ok((request, routes))) = handler.poll_routed(&noop) else {
		panic!("front request")
	};
	let producer = request.accept(Info::timed());

	// Consumer queries with no serving copy return empty-cache answers without panicking.
	assert!(consumer.arrivals().is_none(), "a logical track owns no arrival ledger");
	assert_eq!(consumer.span_end(5), 5);
	assert_eq!(consumer.landed(0..5), None);
	assert_eq!(consumer.hole_end(0, true), None);
	let mut lacking = None;
	consumer.debts(&noop, &mut |debt_of| lacking = debt_of(0, 3..=3).lacking);
	assert_eq!(lacking, Some(3), "nothing held, so the rest is owed");
	let mut skipped = None;
	consumer.with_skips(&mut |skip_end| skipped = Some(skip_end(0)));
	assert_eq!(skipped, Some(None));
	assert!(consumer.skips().is_empty());
	assert!(consumer.skipped_in(0..5, &noop).is_empty());
	assert!(consumer.skips_since(&mut SkipsSeen::default(), 5, &noop).is_empty());
	assert!(
		consumer.may_land(0..5, true, Duration::ZERO, None, &noop),
		"with the floor, any group may still land"
	);
	assert!(
		!consumer.may_land(0..5, false, Duration::ZERO, None, &noop),
		"without the floor, nothing has arrived to land past"
	);
	consumer.ask(Ask::Refresh);

	// Once a copy serves group 0, each original waiter wakes and resolves through it.
	let copy = Producer::new(Arc::new(broadcast::Info::default()), "video", Info::timed());
	let mut group = copy.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(Timestamp::ZERO, &b"ok"[..])).unwrap();
	group.finish().unwrap();
	for flag in [&fetch_woken, &group_woken, &grouped_woken, &largest_woken] {
		flag.take();
	}
	routes.serve(copy.consume());
	for (name, woken) in [
		("fetch", &fetch_woken),
		("group", &group_woken),
		("grouped", &grouped_woken),
		("largest", &largest_woken),
	] {
		assert!(woken.take(), "serving a copy wakes the {name} waiting on the route");
	}

	let fetched = match kio::Task::poll(&mut *fetch, &noop) {
		Poll::Ready(Ok(group)) => group,
		other => panic!(
			"expected routed fetch to resolve, got {:?}",
			other.map(|res| res.map(|g| g.start))
		),
	};
	assert_eq!(fetched.start, 0);
	match consumer.poll_group(0, &noop) {
		Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, 0),
		other => panic!(
			"expected group 0 through the serving copy, got {:?}",
			other.map(|res| res.map(|g| g.map(|g| g.start)))
		),
	}
	assert!(consumer.poll_past(None, &noop).is_ready());
	assert_eq!(
		consumer.poll_largest_after(&mut seen, Bounds::default(), &noop),
		Poll::Ready(Some(Position::group(0)))
	);
	drop(producer);
}

#[test]
fn routed_track_rejection_wakes_readers_after_unlocking() {
	struct Reenter(broadcast::Consumer, std::sync::atomic::AtomicBool);
	impl std::task::Wake for Reenter {
		fn wake(self: Arc<Self>) {
			let _ = self.0.track("other");
			self.1.store(true, std::sync::atomic::Ordering::SeqCst);
		}
	}

	for close in [true, false] {
		let front = broadcast::Producer::front(broadcast::Info::default());
		let handler = front.requests();
		let consumer = front.consume().track("video").unwrap();
		let mut fetch = consumer.fetch_group(0, None);
		let mut subscribe = consumer.subscribe(None);
		let reenter = Arc::new(Reenter(front.consume(), false.into()));
		let waiter = kio::Waiter::new(reenter.clone().into());
		let noop = kio::Waiter::noop();
		assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
		assert!(kio::Task::poll(&mut *subscribe, &noop).is_pending());
		if close {
			front.close();
		} else {
			drop(handler);
		}
		assert!(reenter.1.load(std::sync::atomic::Ordering::SeqCst));
		for error in [
			fetch.now_or_never().unwrap().err(),
			subscribe.now_or_never().unwrap().err(),
		] {
			assert!(matches!(
				(close, error),
				(true, Some(Error::Stream(StreamError::Unroutable))) | (false, Some(Error::Dropped))
			));
		}
	}
}

#[test]
fn routed_track_drop_does_not_renew_a_readers_routes() {
	let front = broadcast::Producer::front(broadcast::Info::default());
	let mut handler = front.requests();
	let consumer = front.consume().track("video").unwrap();
	let noop = kio::Waiter::noop();
	let mut first = consumer.info();
	let Poll::Ready(Ok((request, routes))) = handler.poll_routed(&noop) else {
		panic!("first request")
	};
	let producer = request.accept(Info::timed());
	drop((producer, routes));
	assert!(handler.poll_routed(&noop).is_pending());
	assert!(matches!(kio::Task::poll(&mut *first, &noop), Poll::Ready(Ok(info)) if info == Info::timed()));

	// A new lookup creates a new logical track with its own verdict.
	let mut next = consumer.info();
	let Poll::Ready(Ok((request, _routes))) = handler.poll_routed(&noop) else {
		panic!("fresh request")
	};
	let retry = Some(Duration::from_secs(2));
	request.refuse(Refusal::Failed {
		err: Error::Stream(StreamError::NotFound),
		retry,
	});
	assert_eq!(next.refusal().and_then(|refusal| refusal.retry()), retry);
	assert!(matches!(
		kio::Task::poll(&mut *next, &noop),
		Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
	));
}

#[test]
fn routed_group_read_follows_a_replaced_copy() {
	let woken = Arc::new(AtomicBool::new(false));
	let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
	let broadcast = Arc::new(broadcast::Info::default());
	let routes = super::super::super::resume::Producer::new();
	let request = RouteRequest::new(broadcast.clone(), "video", routes.consume());
	let consumer = request.consume();
	let _producer = request.accept(Info::default());

	// The first copy lacks group 0, so the read waits on it.
	let first = Producer::new(broadcast.clone(), "video", Info::timed());
	routes.serve(first.consume());
	assert!(consumer.poll_group(0, &waiter).is_pending());

	// The front replaces it with one holding group 0: the read wakes and resolves there.
	let second = Producer::new(broadcast, "video", Info::timed());
	let mut group = second.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(Timestamp::ZERO, &b"ok"[..])).unwrap();
	group.finish().unwrap();
	routes.serve(second.consume());
	assert!(woken.load(Ordering::SeqCst), "replacing the copy wakes the read");
	match consumer.poll_group(0, &kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, 0),
		other => panic!(
			"expected group 0 through the replacement copy, got {:?}",
			other.map(|res| res.map(|g| g.map(|g| g.start)))
		),
	}
	drop(first);
}
