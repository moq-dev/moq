//! Fetching a group: cache hits, misses, handlers, and the copies that answer.

use super::*;

/// A bounded fetch of a track whose TRACK_INFO is still unknown keeps its cap, so which
/// upstream may serve it never depends on whether TRACK_INFO landed first; only a track known
/// compressed widens it to the whole group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_fetch_keeps_its_cap_until_the_track_is_known_compressed() {
	let bounded = FetchOptions {
		options: group::Fetch::default(),
		end: Some(3),
	};
	let broadcast = broadcast::Info::default().produce();
	let request = broadcast.reserve_track("unknown").unwrap();
	let dynamic = request.requests();
	let _fetch = request.consume().fetch_range(4, bounded.clone());
	let asked = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((asked.frame_start(), asked.frame_end()), (0, Some(3)));

	let compressed = broadcast
		.reserve_track("compressed")
		.unwrap()
		.stage(Info::timed().with_compression(crate::track::Compression::Deflate))
		.commit();
	let dynamic = compressed.requests();
	let _fetch = compressed.consume().fetch_range(4, bounded);
	let asked = dynamic.requested_fill_group().await.unwrap();
	assert_eq!(asked.frame_end(), None, "a compressed group needs its whole dictionary");
}

/// A fetch limited to the first frames asks its publisher for no more, and the copy that answers it
/// serves only fetches asking no further: one of more frames, or of the whole group, asks again.
#[kio::test]
#[cfg(feature = "async")]
async fn a_frame_limit_fills_a_copy_of_those_frames_alone() {
	let producer = track_producer("test", Info::timed().with_max_age(None));
	let requests = producer.requests();
	let consumer = producer.consume();
	let limited = |limit| group::Fetch::default().with_frame_limit(std::num::NonZeroU64::new(limit));
	let read = async |group: &mut group::Consumer| {
		let mut frames = Vec::new();
		while let Some(frame) = group.read_frame().await.unwrap() {
			frames.push(frame.payload.to_vec());
		}
		frames
	};
	let write = |group: &mut group::Producer, count: u8| {
		for frame in 0..count {
			group.write_frame(Frame::new(group.key_time(), vec![frame])).unwrap();
		}
	};

	let fetching = consumer.fetch_group(0, limited(2));
	let asked = requests.requested_fill_group().await.unwrap();
	assert_eq!((asked.frame_start(), asked.frame_end()), (0, Some(2)));
	let mut slice = asked.accept(Info::timed()).unwrap().expect("a fresh group");
	write(&mut slice, 2);
	assert!(
		slice.write_frame(Frame::new(slice.key_time(), vec![2])).is_err(),
		"past the limit"
	);
	let mut slice = Some(slice);
	assert_eq!(read(&mut fetching.await.unwrap()).await, [[0], [1]]);

	// As far as it reaches it answers from the cache, open or finished.
	for _ in 0..2 {
		let mut fewer = consumer.fetch_group(0, limited(1)).now_or_never().unwrap().unwrap();
		assert_eq!(read(&mut fewer).await, [[0]]);
		assert!(requests.requested_fill_group().now_or_never().is_none());
		if let Some(slice) = slice.take() {
			slice.finish().unwrap();
		}
	}

	let more = consumer.fetch_group(0, limited(3));
	let whole = consumer.fetch_group(0, None);
	let asked = loop {
		let asked = requests.requested_fill_group().await.unwrap();
		if asked.frame_end().is_none() {
			break asked;
		}
		assert_eq!(asked.frame_end(), Some(3));
	};
	let mut group = asked
		.accept(Info::timed())
		.unwrap()
		.expect("a group in place of the slice");
	write(&mut group, 4);
	let end = group.start + 1;
	group.finish_at(end).unwrap();
	assert_eq!(read(&mut whole.await.unwrap()).await, [[0], [1], [2], [3]]);
	assert_eq!(read(&mut more.await.unwrap()).await, [[0], [1], [2]]);

	// The whole copy answers any limit, and an end it declares belongs to it.
	for limit in 1..=5 {
		let mut held = consumer.fetch_group(0, limited(limit)).now_or_never().unwrap().unwrap();
		assert_eq!(read(&mut held).await.len() as u64, limit.min(4));
	}
	assert!(requests.requested_fill_group().now_or_never().is_none());
}

/// A copy filled up to its limit never says where the group ends: more frames may follow. One the
/// group ended within does.
#[kio::test]
#[cfg(feature = "async")]
async fn a_copy_filled_to_its_limit_declares_no_end() {
	for (frames, whole) in [(2, false), (1, true)] {
		let producer = track_producer("test", Info::timed().with_max_age(None));
		let requests = producer.requests();
		let consumer = producer.consume();
		let limit = group::Fetch::default().with_frame_limit(std::num::NonZeroU64::new(2));
		let fetching = consumer.fetch_group(0, limit);
		let asked = requests.requested_fill_group().await.unwrap();
		let mut slice = asked.accept(Info::timed()).unwrap().expect("a fresh group");
		for _ in 0..frames {
			slice.write_frame(Frame::new(slice.key_time(), &b"a"[..])).unwrap();
		}
		let end = slice.start + 1;
		let held = fetching.now_or_never().unwrap().unwrap();
		assert_eq!(slice.finish_at(end).is_ok(), whole);
		assert_eq!(held.end(), whole.then_some(end));
		let fetched = consumer.fetch_group(0, None).now_or_never();
		assert_eq!(fetched.is_some(), whole, "a group that ended within the limit is whole");
	}
}

#[test]
fn only_a_whole_backfill_clears_an_unscoped_drop() {
	for hole in [Hole::Drop, Hole::superseded(), Hole::stale(Duration::ZERO)] {
		for frames in [
			group::Bounds { start: 1, end: None },
			group::Bounds { start: 0, end: Some(1) },
			group::Bounds::default(),
		] {
			let producer = track_producer("test", Info::default());
			producer
				.create_empty(group::Info { start: 1 })
				.unwrap()
				.finish()
				.unwrap();
			producer.give_up(0..1, hole.clone());
			let _group = producer
				.state
				.write()
				.ok()
				.unwrap()
				.insert_group_request(0, frames, None)
				.unwrap()
				.unwrap();
			let state = producer.state.read();
			let keep = frames.start != 0 || frames.end.is_some() || hole.stale_budget().is_some();
			assert_eq!(state.data.drops.map.get(&0), keep.then_some(&hole), "{frames:?}");
		}
	}
}

/// A fill that lands before the track's metadata installs provisional info with no
/// publisher max age: the real bound is unknown, and an authored track's zero would
/// refuse history an unlimited publisher still serves.
#[test]
fn a_fill_before_metadata_claims_no_max_age() {
	let state = TrackState::spawn(Arc::new(broadcast::Info::default()), false);
	let _group = state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	let state = state.read();
	assert_eq!(state.info.as_ref().unwrap().max_age, None);
	assert_eq!(state.max_age_bound(), None);
}

/// A refused request stops protecting the live edge a fill cached before the refusal: it
/// joins the eviction order, so pool pressure and idle expiry can still reclaim it.
#[test]
fn a_refusal_releases_the_live_edge_a_fill_cached() {
	let state = TrackState::spawn(Arc::new(broadcast::Info::default()), false);
	let mut guard = state.write().ok().unwrap();
	let _group = guard
		.insert_group_request(0, group::Bounds::default(), None)
		.unwrap()
		.expect("a fresh group");
	assert!(guard.protects(0));
	guard.reject(Refusal::Absent);
	assert!(!guard.protects(0));
	assert!(
		guard.data.eviction.order.iter().any(|(key, _)| *key == 0),
		"the released live edge is reclaimable"
	);
	// Before the group, whose drop tells the track.
	drop(guard);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_cache_hit() {
	let producer = track_producer("test", Info::timed());

	// Produce a cached group.
	let mut group = producer.append_next().unwrap(); // seq 0
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hello")))
		.unwrap();
	group.finish().unwrap();

	// A cached group resolves immediately and never queues a request. `peek_group`
	// also returns it synchronously.
	let dynamic = producer.requests();
	let consumer = producer.consume();
	assert!(consumer.peek_group(0).is_some());
	let mut g = consumer.fetch_group(0, None).await.unwrap();
	assert_eq!(g.start, 0);
	assert_eq!(&g.read_frame().await.unwrap().unwrap().payload[..], b"hello");

	// Nothing was queued for the dynamic handler to serve.
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_group_given_up() {
	for skip in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		let consumer = producer.consume();
		let mut pending = consumer.fetch_group(5, None);
		let _unanswered = requests.requested_fill_group().await.unwrap();
		let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let waiter = kio::Waiter::new(futures_util::task::waker(Arc::new(FlagWake(woken.clone()))));
		assert!(kio::Task::poll(&mut *pending, &waiter).is_pending());
		if skip {
			requests.skip_groups(5..7);
		} else {
			requests.drop_groups(5..7).unwrap();
		}
		assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
		for fetch in [pending, consumer.fetch_group(6, None)] {
			let result = fetch.now_or_never().expect("no fill answer needed");
			if skip {
				assert!(matches!(result, Err(Error::Stream(StreamError::Skip))));
			} else {
				assert!(matches!(result, Err(Error::Stream(StreamError::NotFound))));
			}
		}
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_group_refills_old_and_evicted() {
	for old in [false, true] {
		let producer = track_producer("test", Info::timed());
		let requests = producer.requests();
		if old {
			producer.give_up(0..1, Hole::superseded());
		} else {
			producer.append_next().unwrap().finish().unwrap();
			producer.evict(0);
		}
		let mut fetch = producer.consume().fetch_group(0, None);
		let fill = requests.requested_fill_group().now_or_never().unwrap().unwrap();
		producer.give_up(0..1, Hole::stale(Duration::ZERO));
		assert!(kio::Task::poll(&mut *fetch, &kio::Waiter::noop()).is_pending());
		fill.accept(Info::timed()).unwrap().unwrap().finish().unwrap();
		assert_eq!(fetch.await.unwrap().start, 0);
	}
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_signals_dynamic() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// A cache miss isn't in `peek_group`, but a dynamic handler exists, so
	// `fetch_group` stays pending and queues a request. `*pending` derefs the
	// wrapper to the inner `Fetching` (a `kio::Task`).
	assert!(consumer.peek_group(5).is_none());
	let mut pending = consumer.fetch_group(5, group::Fetch::default().with_priority(7));
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());

	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
	assert_eq!(req.priority(), 7);

	// Serve it by accepting the request; the fetch then resolves.
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	let mut g = pending.await.unwrap();
	assert_eq!(g.start, 5);
	assert_eq!(&g.read_frame().await.unwrap().unwrap().payload[..], b"hi");
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_rejects() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();

	req.reject(Error::Stream(StreamError::Cancel));
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::Cancel))));
	let fetch = producer.state.read().data.fills.clone();
	assert!(fetch.read().is_empty());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_drop_rejects() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();

	drop(req);
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::NotFound))));
}

/// A request stays wanted while any joined fetch waits, and once the last leaves it
/// is withdrawn: a later fetch starts a fresh request instead of joining it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_request_unused_once_every_fetch_leaves() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let second = consumer.fetch_group(5, None);

	drop(first);
	assert!(req.is_wanted());
	drop(second);
	assert!(!req.is_wanted());

	let retry = consumer.fetch_group(5, None);
	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	drop(req);
	assert!(fresh.is_wanted());
	fresh
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert_eq!(retry.await.unwrap().start, 5);
}

/// A [`Requests`] handler doesn't keep its track open: dropping the last producer ends the
/// track for its readers, and a handler waiting on a fill learns the track ended.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_fill_handler_doesnt_keep_a_dropped_track_open() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let mut subscriber = producer.subscribe(None);
	assert!(
		subscriber.recv_group().now_or_never().is_none(),
		"wanted, so the drop fails it"
	);
	let waiting = dynamic.requested_fill();
	drop(producer);
	assert!(matches!(subscriber.recv_group().await, Err(Error::Dropped)));
	assert!(matches!(waiting.await, Ok(None)), "the fill loop exits");
	assert!(matches!(dynamic.requested_fill().await, Ok(None)), "and stays exited");
}

/// A fetch queued for a handler when the last producer drops ends rather than waiting on a
/// handler that will never serve it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_queued_fetch_ends_with_its_dropped_track() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_group(5, None);
	drop(producer);
	assert!(fetch.await.is_err());
	drop(dynamic);
}

/// A fetch whose waker polls it inline, as a waker may. Polling reads the track, so a wake under
/// the track lock hangs.
#[cfg(feature = "async")]
struct Inline {
	fetch: Mutex<kio::Pending<Fetching>>,
	/// Whether each inline poll was answered.
	polls: Mutex<Vec<bool>>,
}

#[cfg(feature = "async")]
impl std::task::Wake for Inline {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}
	fn wake_by_ref(self: &Arc<Self>) {
		let Ok(mut fetch) = self.fetch.try_lock() else { return };
		let answered = kio::Task::poll(&mut **fetch, &kio::Waiter::noop()).is_ready();
		self.polls.lock().unwrap().push(answered);
	}
}

#[cfg(feature = "async")]
impl Inline {
	/// A pending fetch of `group`, and the waiter it is parked on.
	fn parked(consumer: &Consumer, group: u64) -> (Arc<Self>, kio::Waiter) {
		let inline = Arc::new(Self {
			fetch: Mutex::new(consumer.fetch_group(group, None)),
			polls: Default::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(inline.clone()));
		let queued = kio::Task::poll(&mut **inline.fetch.lock().unwrap(), &waiter);
		assert!(queued.is_pending(), "queued for the handler");
		(inline, waiter)
	}
}

/// Dropping the last fill handler ends a fetch it queued with the track unlocked.
#[test]
#[cfg(feature = "async")]
fn dropping_the_last_handler_wakes_its_queued_fetch_unlocked() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let (inline, _waiter) = Inline::parked(&producer.consume(), 5);
	drop(dynamic);
	assert_eq!(
		inline.polls.lock().unwrap().last(),
		Some(&true),
		"the fetch ended once its handler left"
	);
	drop(producer);
}

/// Saying the store holds more wakes the reads parked on it with the track unlocked.
#[test]
#[cfg(all(feature = "async", feature = "_archive"))]
fn storing_through_wakes_a_queued_fetch_unlocked() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let (inline, _waiter) = Inline::parked(&producer.consume(), 5);
	requests.store_through(6);
	let polls = inline.polls.lock().unwrap();
	assert!(
		!polls.is_empty() && !polls.contains(&true),
		"it looks again, and still waits for its fill: {polls:?}"
	);
}

/// The live edge and a time past an open group's end stand where an archive says it stores them,
/// while the group itself reads as open until it finishes there.
#[kio::test]
#[cfg(all(feature = "async", feature = "_archive"))]
async fn a_stored_group_places_times_before_it_is_written() {
	let producer = track_producer("test", Info::timed());
	let requests = producer.requests();
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let info = frame::Info {
		size: 1,
		timestamp: at(1000),
	};
	let mut open = requests.create_frame(info).unwrap();
	requests.store_group(1000, at(1200), Some(1250));
	let from = |start| {
		let range = Range::from(Start::Time(start)).with_order(Order::Ascending);
		let consumer = producer.consume();
		async move {
			let subscription = Subscription::default().with_ranges([range]);
			consumer.subscribe(subscription).await.unwrap().ordered()
		}
	};
	let edge = producer.state.read().live_edge(&Servable::ALL).unwrap();
	assert_eq!(edge.timestamp, at(1200));
	let (mut inside, mut past) = (from(1249).await, from(1250).await);
	let held = inside.next_group().await.unwrap().unwrap();
	assert_eq!((held.start, held.end()), (1000, None));
	assert!(past.next_group().now_or_never().is_none());

	open.write(b"a".as_slice()).unwrap();
	open.finish().unwrap().finish_at(1250).unwrap();
	assert_eq!(held.end(), Some(1250));
	assert!(past.next_group().now_or_never().is_none());
	let next = producer.append_group(frame::Frame::new(at(2000), "b")).unwrap();
	assert_eq!(past.next_group().await.unwrap().unwrap().start, 2000);
	drop(next);
}

/// A finished track's handler stops too once its last producer drops, so a fill loop over a
/// finished track exits rather than outliving it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fill_handler_exits_once_a_finished_track_drops() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let finished = producer.finish().unwrap();
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"still served while held"
	);
	drop(finished);
	assert!(matches!(dynamic.requested_fill().await, Ok(None)));
}

/// A fetch abandoned before any handler took it is withdrawn from the queue too, so
/// no handler serves it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_abandoned_while_queued_never_reaches_the_handler() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	drop(consumer.fetch_group(5, None));
	assert!(dynamic.requested_fill_group().now_or_never().is_none());
	let fetch = producer.state.read().data.fills.clone();
	assert!(fetch.read().is_empty());
}

/// The withdrawal happens as the last caller leaves, not when the handler notices: a
/// fetch arriving before the handler drops the abandoned request is not failed with it.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_after_the_last_caller_left_is_not_dropped() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	drop(first);

	let mut retry = consumer.fetch_group(5, None);
	drop(req);
	assert!(kio::Task::poll(&mut *retry, &kio::Waiter::noop()).is_pending());

	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	fresh
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert_eq!(retry.await.unwrap().start, 5);
}

/// A handler that accepts after every caller left still caches the group, so a fetch
/// that queued a fresh request meanwhile resolves from it and that request is moot.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_accept_after_withdrawal_caches_the_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	drop(first);

	let retry = consumer.fetch_group(5, None);
	let fresh = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();

	let mut group = req
		.accept(Info::timed())
		.expect("a withdrawn request still accepts")
		.expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	let mut fetched = retry.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"hi");
	assert!(!fresh.is_wanted(), "the retry left the fresh request");
	assert!(matches!(fresh.accept(Info::timed()), Ok(None)));
}

/// Published handles retain unwind safety as part of the additive API.
#[test]
fn fetching_is_unwind_safe() {
	fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	assert_unwind_safe::<Fetching>();
	assert_unwind_safe::<group::Consumer>();
	assert_unwind_safe::<crate::frame::Consumer>();
	assert_unwind_safe::<crate::frame::Producer>();
}

/// A fetch that hits the cache holds the group until polled, so a handler that aborts
/// the group once nobody wants it (an abandoned upstream fetch) leaves it alone.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_hit_keeps_the_group_wanted() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	drop(first.await.unwrap());

	let hit = consumer.fetch_group(5, None);
	assert!(
		!group.handle().abort_unwanted(Error::Stream(StreamError::Cancel)),
		"the pending hit wants the group"
	);
	let mut fetched = hit.await.unwrap();
	assert_eq!(&fetched.read_frame().await.unwrap().unwrap().payload[..], b"head");
}

/// A bounded FIN is local to its request, never proof that the original group ended.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_transport_copies_never_answer_whole_fetches() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let request = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end,
	};
	let bounded = consumer.fetch_range(0, request(2, Some(4)));
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, Some(4)));
	let mut prefix = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	for _ in 0..4 {
		prefix
			.write_frame(Frame::new(prefix.key_time(), b"prefix".as_slice()))
			.unwrap();
	}
	prefix.finish().unwrap();
	let mut bounded = bounded.await.unwrap().with_range(2..).with_end(Some(4));
	for expected in 2..4 {
		assert_eq!(bounded.index(), expected);
		assert!(bounded.read_frame().await.unwrap().is_some());
	}
	assert!(bounded.read_frame().await.unwrap().is_none());
	assert!(
		consumer.cached_groups(0..1).is_empty(),
		"a bounded prefix is no whole cached group"
	);
	// A narrower bound reuses the same stored prefix.
	assert!(
		consumer
			.fetch_range(0, request(1, Some(3)))
			.now_or_never()
			.unwrap()
			.is_ok()
	);
	let mut whole = consumer.fetch_group(0, None);
	assert!(kio::Task::poll(&mut *whole, &kio::Waiter::noop()).is_pending());
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, None));
	let mut complete = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	for _ in 0..6 {
		complete
			.write_frame(Frame::new(complete.key_time(), b"prefix".as_slice()))
			.unwrap();
	}
	complete.finish().unwrap();
	let mut whole = whole.await.unwrap();
	for _ in 0..6 {
		assert!(whole.read_frame().await.unwrap().is_some());
	}
	assert!(whole.read_frame().await.unwrap().is_none());
	assert_eq!(producer.state.read().data.lookup[&0].copies().count(), 1);
}

/// Tail starts replace one backfill slot rather than retaining a copy per peer range.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_tail_refills_coalesce_behind_a_live_copy() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	for start in (1..100).rev() {
		let fetched = consumer.fetch_range(
			0,
			FetchOptions {
				options: group::Fetch {
					frame_start: start,
					..Default::default()
				},
				end: Some(start + 1),
			},
		);
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (start, Some(start + 1)));
		let mut tail = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		tail.write_frame(Frame::new(tail.key_time(), b"tail".as_slice()))
			.unwrap();
		tail.finish().unwrap();
		assert_eq!(fetched.await.unwrap().index(), start);
		assert_eq!(producer.state.read().data.lookup[&0].copies().count(), 2);
	}
	let mut sub = producer.subscribe(None);
	let group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(
		group.with_range(0..).index(),
		200,
		"a bounded head does not replace the live feed for whole-group readers"
	);
	live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	// The backfill remains cache-owned after the live copy failed.
	assert!(!producer.state.read().data.lookup[&0].is_aborted());
}

/// A bounded fill that a later, disjoint one displaces from the cache still answers the
/// fetch that asked for it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_displaced_bounded_fill_still_answers_its_fetch() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	let range = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end: Some(end),
	};
	let fill = async |frames: std::ops::Range<u64>| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (frames.start, Some(frames.end)));
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		for _ in frames {
			group
				.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
				.unwrap();
		}
		group.finish().unwrap();
	};
	let later = consumer.fetch_range(0, range(4, 10));
	fill(4..10).await;
	let earlier = consumer.fetch_range(0, range(0, 3));
	fill(0..3).await;
	assert_eq!(earlier.await.unwrap().index(), 0);
	assert_eq!(later.await.unwrap().index(), 4);
}

/// A copy cut short at the back never displaces a fetched one that reaches the group's
/// end, so whole-group readers keep it, and it still answers its own fetch.
#[kio::test]
#[cfg(feature = "async")]
async fn a_bounded_fill_never_displaces_a_whole_tail() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(200).unwrap();
	live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
		.unwrap();
	let fill = async |start: u64, end: Option<u64>| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!((fill.frame_start(), fill.frame_end()), (start, end));
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"tail".as_slice()))
			.unwrap();
		group
	};
	let tail = consumer.fetch_group(
		0,
		group::Fetch {
			frame_start: 5,
			..Default::default()
		},
	);
	let _tail = fill(5, None).await;
	let head = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(1),
		},
	);
	fill(0, Some(1)).await.finish().unwrap();
	assert_eq!(head.await.unwrap().index(), 0);
	assert_eq!(tail.await.unwrap().index(), 5);
	let mut sub = producer.subscribe(None);
	assert_eq!(sub.assert_group().with_range(0..).index(), 5);
}

/// A track abort ends every copy still being written, including one the cache never held
/// or has since displaced: its reader gets the abort and its writer fails.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_abort_ends_uncached_copies() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let range = |start, end| FetchOptions {
		options: group::Fetch {
			frame_start: start,
			..Default::default()
		},
		end,
	};
	let fill = async |frames: FetchOptions| {
		let fill = dynamic.requested_fill_group().await.unwrap();
		assert_eq!(
			(fill.frame_start(), fill.frame_end()),
			(frames.options.frame_start, frames.end)
		);
		let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
			.unwrap();
		group
	};
	let fetch = async |key, frames: FetchOptions| {
		let pending = consumer.fetch_range(key, frames.clone());
		let held = fill(frames).await;
		(held, pending.await.unwrap())
	};
	let mut lives = Vec::new();
	for key in 0..2 {
		let mut live = producer.create_empty(group::Info { start: key }).unwrap();
		live.start_at(200).unwrap();
		live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
			.unwrap();
		lives.push(live);
	}
	// A bounded copy beside a cached whole tail never enters the cache.
	let _tail = fetch(0, range(5, None)).await;
	let kept = fetch(0, range(0, Some(3))).await;
	// A later copy displaces a live group's bounded head, and a fetched-only bounded copy.
	let head = fetch(1, range(4, Some(10))).await;
	let _wider = fetch(1, range(0, Some(3))).await;
	let fetched = fetch(2, range(0, Some(3))).await;
	let _wider = fetch(2, range(0, None)).await;
	let mut detached = [kept, head, fetched];
	for (_, fetched) in &mut detached {
		fetched.read_frame().await.unwrap().unwrap();
	}

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	for (mut held, mut fetched) in detached {
		assert!(matches!(
			fetched.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Cancel)))
		));
		assert!(
			held.write_frame(Frame::new(held.key_time(), b"late".as_slice()))
				.is_err()
		);
	}
}

/// A track abort keeps a finished bounded copy for the reader still draining it, as it
/// does a finished whole group.
#[kio::test]
#[cfg(feature = "async")]
async fn a_track_abort_keeps_a_finished_bounded_copy() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(2),
		},
	);
	let mut group = dynamic
		.requested_fill_group()
		.await
		.unwrap()
		.accept(Info::timed())
		.unwrap()
		.expect("a fresh group");
	for _ in 0..2 {
		group
			.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
			.unwrap();
	}
	group.finish().unwrap();
	let mut fetched = fetch.await.unwrap();

	producer.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(fetched.read_frame().await.unwrap().is_some());
	assert!(fetched.read_frame().await.unwrap().is_some());
	assert!(fetched.read_frame().await.unwrap().is_none());
}

/// A finished bounded copy below the declared end is nothing in flight, so an abort after
/// the end is reached still ends the track cleanly.
#[kio::test]
#[cfg(feature = "async")]
async fn a_finished_bounded_copy_lets_the_end_settle() {
	let mut producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let fetch = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch::default(),
			end: Some(1),
		},
	);
	let fill = dynamic.requested_fill_group().await.unwrap();
	assert_eq!(fill.frame_end(), Some(1));
	let mut group = fill.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), b"copy".as_slice()))
		.unwrap();
	// The end is reached while the copy is still being written, so only the abort
	// can find it settled.
	producer
		.create_empty(group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	producer.finish_at(Position::group(2)).unwrap();
	group.finish().unwrap();
	fetch.await.unwrap();

	producer.abort(Error::Timeout).unwrap();
	assert!(matches!(
		consumer.poll_complete(&kio::Waiter::noop()),
		Poll::Ready(Ok(()))
	));
}

/// A copy cut short at the back never answers a whole-group reader: a live group the
/// publisher aborted stays a hole, whatever bounded copy of it remains.
#[kio::test]
#[cfg(feature = "async")]
async fn a_back_cut_copy_never_answers_a_whole_group_reader() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let bounded = async |key: u64| {
		let fetch = consumer.fetch_range(
			key,
			FetchOptions {
				options: group::Fetch::default(),
				end: Some(1),
			},
		);
		let mut group = dynamic
			.requested_fill_group()
			.await
			.unwrap()
			.accept(Info::timed())
			.unwrap()
			.expect("a fresh group");
		group
			.write_frame(Frame::new(group.key_time(), b"head".as_slice()))
			.unwrap();
		group.finish().unwrap();
		fetch.await.unwrap();
	};
	let history = Subscription::default().with_ranges([Range::ALL]);
	let mut arrival = producer.subscribe(history.clone());
	let mut ordered = producer.subscribe(history).ordered();
	for key in 0..2 {
		let mut live = producer.create_empty(group::Info { start: key }).unwrap();
		live.start_at(200).unwrap();
		live.write_frame(Frame::new(live.key_time(), b"live".as_slice()))
			.unwrap();
		bounded(key).await;
		live.abort();
	}
	// Fetched only, so it reaches the ordered reader alone.
	bounded(2).await;

	arrival.assert_no_group();
	assert!(
		ordered.next_group().now_or_never().is_none(),
		"neither an aborted group nor a copy ending short of its group is read"
	);
}

/// Queued ranges widen before dispatch; a taken cap does not promise an unseen suffix.
#[kio::test]
#[cfg(feature = "async")]
async fn bounded_fetches_widen_before_dispatch_and_split_after() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let request = |end| FetchOptions {
		options: group::Fetch::default(),
		end: Some(end),
	};
	let _a = consumer.fetch_range(0, request(3));
	let _b = consumer.fetch_range(0, request(5));
	let first = dynamic.requested_fill_group().await.unwrap();
	assert_eq!(first.frame_end(), Some(5));
	let _c = consumer.fetch_range(0, request(8));
	let second = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((first.frame_end(), second.frame_end()), (Some(5), Some(8)));
}

/// An accepted group starts where its request did before anyone can see it, so a
/// wider fetch arriving before the handler writes misses instead of being handed a
/// reader that would skip the head it asked for.
#[kio::test]
#[cfg(feature = "async")]
async fn accepted_group_starts_at_the_request() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let _tail = consumer.fetch_group(
		5,
		group::Fetch {
			frame_start: 3,
			..Default::default()
		},
	);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let _group = req.accept(Info::timed()).unwrap().expect("a fresh group");

	let mut whole = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the wider fetch misses and queues its own request")
		.unwrap();
	assert_eq!(req.frame_start(), 0);
	assert!(kio::Task::poll(&mut *whole, &kio::Waiter::noop()).is_pending());
}

/// Once a group nobody wanted is aborted, a later fetch misses rather than reading
/// the abort, and queues a fresh request.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_misses_an_abandoned_group() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	drop(first.await.unwrap());
	assert!(group.handle().abort_unwanted(Error::Stream(StreamError::Cancel)));

	let retry = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("the retry queues a fresh request")
		.unwrap();
	req.accept(Info::timed())
		.unwrap()
		.expect("a fresh group")
		.finish()
		.unwrap();
	assert!(retry.await.unwrap().read_frame().await.unwrap().is_none());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_reject_does_not_poison_retry() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let pending = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	req.reject(Error::Stream(StreamError::Cancel));
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::Cancel))));

	let retry = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"retry")))
		.unwrap();
	group.finish().unwrap();

	let mut group = retry.await.unwrap();
	assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"retry");
}

/// A group cached from a frame-bounded subscription starts partway in. Serving it to
/// someone who asked for the whole group would silently hand back a tail, so it is a
/// miss and the fetch goes upstream instead.
#[kio::test]
#[cfg(feature = "async")]
async fn fetch_ignores_a_group_that_starts_too_late() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// The live subscription resumed mid-group, so only the tail is cached.
	let mut group = producer.create_empty(group::Info { start: 0 }).unwrap();
	group.start_at(3).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"tail")))
		.unwrap();
	group.finish().unwrap();

	// A fetch for the tail is covered and resolves from the cache.
	let fetch = consumer.fetch_group(
		0,
		group::Fetch {
			frame_start: 3,
			..Default::default()
		},
	);
	let cached = fetch.now_or_never().expect("covered by the cache").unwrap();
	assert_eq!(cached.index(), 3);

	// A fetch for the whole group is not, so it queues for a handler rather than
	// resolving to the tail.
	let mut fetch = std::pin::pin!(consumer.fetch_group(0, None));
	assert!(
		futures_util::poll!(fetch.as_mut()).is_pending(),
		"must not answer from the tail"
	);

	let request = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 0));

	// Serving it replaces the too-narrow entry rather than colliding with it.
	let mut whole = request.accept(Info::timed()).unwrap().expect("a fresh group");
	whole
		.write_frame(Frame::new(whole.key_time(), bytes::Bytes::from_static(b"head")))
		.unwrap();
	whole.finish().unwrap();

	let mut served = fetch.await.unwrap();
	assert_eq!(served.index(), 0);
	assert_eq!(
		served.read_frame().await.unwrap().unwrap().payload,
		bytes::Bytes::from_static(b"head")
	);
}

/// A fetch of a group's later frames reads what it would alone though a wider fill
/// already asks for that group from its first frame, whichever arrives first: the source
/// may hold only the later frames, so the fetch asks for them on its own, and a fill
/// asking more of the group never widens it.
#[cfg(feature = "async")]
fn a_suffix_fetch_keeps_its_start(fetch_first: bool) {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();
	let subscribe = || {
		let mut subscriber = producer.subscribe(replay().with_range(0..));
		assert_eq!(drain_groups(&mut subscriber), [3]);
		subscriber
	};
	let suffix = || {
		consumer.fetch_group(
			1,
			group::Fetch {
				frame_start: 2,
				..Default::default()
			},
		)
	};

	let _subscriber;
	let mut fetch;
	match fetch_first {
		true => {
			fetch = suffix();
			_subscriber = subscribe();
		}
		false => {
			_subscriber = subscribe();
			fetch = suffix();
		}
	}
	assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
	// A whole-group fetch arriving later leaves the suffix's start alone too.
	let _whole = consumer.fetch_group(1, None);

	let mut fills = Vec::new();
	while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let (own, rest): (Vec<_>, Vec<_>) = fills
		.into_iter()
		.partition(|fill| fill.start() == Position { group: 1, frame: 2 });
	let [own] = <[_; 1]>::try_from(own).ok().expect("the suffix asks once");
	assert_eq!(own.end(), 2);
	let asked: RangeSet<u64> = rest.iter().map(|fill| fill.start().group..fill.end()).collect();
	assert!(
		asked.gaps(&(0..3)).next().is_none(),
		"the rest asks every group of the history"
	);
	let wholes: Vec<_> = rest
		.iter()
		.filter(|fill| (fill.start().group..fill.end()).contains(&1))
		.collect();
	assert_eq!(
		wholes.len(),
		1,
		"the whole-group fetch joins the fill asking group 1 whole"
	);

	// The source holds only group 1's frames from 2 on.
	for fill in wholes {
		assert_eq!(fill.frame_start(1), 0);
		fill.refuse_groups(1..2, Error::Stream(StreamError::NotFound));
	}
	assert!(kio::Task::poll(&mut *fetch, &waiter).is_pending());
	let mut group = own.accept(1, None).unwrap().expect("a fresh group");
	group.start_at(2).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from2")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *fetch, &waiter) else {
		panic!("the fetch reads the suffix");
	};
	assert_eq!(group.index(), 2);
}

#[test]
#[cfg(feature = "async")]
fn a_suffix_fetch_and_wider_fill_keep_their_starts() {
	for fetch_first in [false, true] {
		a_suffix_fetch_keeps_its_start(fetch_first);
	}
}

/// A lite-07 drop answering a fill of a group's later frames refuses that fetch alone: it
/// says nothing of the group's earlier frames, nor of the group to another request, so a
/// whole-group fetch after it still asks the source, which delivers the group.
#[test]
#[cfg(feature = "async")]
fn a_dropped_suffix_fill_refuses_only_its_own_fetch() {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let consumer = producer.consume();
	producer.start_at(3).unwrap();
	write_group(&producer, 3);
	let waiter = kio::Waiter::noop();

	let mut suffix = consumer.fetch_group(
		1,
		group::Fetch {
			frame_start: 2,
			..Default::default()
		},
	);
	assert!(kio::Task::poll(&mut *suffix, &waiter).is_pending());
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the suffix asks its source");
	};
	assert_eq!(fill.start(), Position { group: 1, frame: 2 });
	fill.group(1).drop_groups(1..2);
	assert!(
		matches!(
			kio::Task::poll(&mut *suffix, &waiter),
			Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
		),
		"the drop refuses the suffix"
	);

	let mut whole = consumer.fetch_group(1, None);
	assert!(
		kio::Task::poll(&mut *whole, &waiter).is_pending(),
		"the drop is not cached for the whole group"
	);
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) else {
		panic!("the whole group asks its source again");
	};
	assert_eq!(fill.start(), Position { group: 1, frame: 0 });
	let mut group = fill.accept(1, None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"whole")))
		.unwrap();
	group.finish().unwrap();
	let Poll::Ready(Ok(group)) = kio::Task::poll(&mut *whole, &waiter) else {
		panic!("the whole-group fetch reads the group");
	};
	assert_eq!(group.index(), 0);
}

/// A source holding groups `0..4`, each from frame `held[group]` of its 4, answering every
/// fill it takes: what it has, and a refusal for a group asked from a frame it lacks.
#[cfg(feature = "async")]
fn answer_from(fill: &FillGroups, held: &[u64; 4]) {
	for key in fill.start().group..fill.end().min(4) {
		let from = fill.frame_start(key);
		if from < held[key as usize] {
			fill.refuse_groups(key..key + 1, Error::Stream(StreamError::NotFound));
			continue;
		}
		let Ok(Some(mut group)) = fill.accept(key, None) else {
			continue;
		};
		group.start_at(from).unwrap();
		for _ in from..4 {
			group
				.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
				.unwrap();
		}
		group.finish().unwrap();
	}
}

#[cfg(feature = "async")]
proptest::proptest! {
	/// Fetches from any frame, a history reader, and a source taking and answering fills
	/// in any interleaving: every fetch reads what it would alone, its group from its start
	/// frame when the source holds that much of it, and nothing otherwise.
	#[test]
	fn a_fetch_reads_what_it_would_alone(
		held in proptest::array::uniform4(0u64..4),
		ops in proptest::collection::vec((0u8..4, 0u64..4, 0u64..4), 1..12),
	) {
		let mut producer = track_producer("test", Info::timed());
		producer.received();
		let dynamic = producer.requests();
		let consumer = producer.consume();
		producer.start_at(4).unwrap();
		write_group(&producer, 4);
		let waiter = kio::Waiter::noop();
		let mut fetches = Vec::new();
		let mut readers = Vec::new();
		let mut taken = Vec::new();
		for (op, key, frame_start) in ops {
			match op {
				0 | 1 => {
					let mut fetch = consumer.fetch_group(key, group::Fetch { frame_start, ..Default::default() });
					let _ = kio::Task::poll(&mut *fetch, &waiter);
					fetches.push((key, frame_start, fetch));
				}
				2 => {
					let mut reader = producer.subscribe(replay().with_range(0..));
					let _ = drain_groups(&mut reader);
					readers.push(reader);
				}
				_ => {
					// Take what is queued, answering only what was taken before: a fill
					// stays on the wire while later readers arrive.
					for fill in taken.drain(..) {
						answer_from(&fill, &held);
					}
					while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
						taken.push(fill);
					}
				}
			}
		}
		loop {
			for fill in taken.drain(..) {
				answer_from(&fill, &held);
			}
			while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&waiter) {
				taken.push(fill);
			}
			if taken.is_empty() {
				break;
			}
		}
		for (key, frame_start, mut fetch) in fetches {
			let Poll::Ready(result) = kio::Task::poll(&mut *fetch, &waiter) else {
				panic!("fetch of {key} from {frame_start} never answered");
			};
			match frame_start >= held[key as usize] {
				true => proptest::prop_assert_eq!(result.map(|group| group.index()).ok(), Some(frame_start), "fetch of {} from {}", key, frame_start),
				false => proptest::prop_assert!(result.is_err(), "fetch of {} from {}", key, frame_start),
			}
		}
	}
}

/// A fetch from another frame of a group already asked, queued or taken, asks for its
/// own: a source may hold the group's later frames and not its earlier ones, so no fetch
/// moves another's start. One from the same frame joins.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_from_another_frame_asks_its_own() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();
	let from = |frame_start| group::Fetch {
		frame_start,
		..Default::default()
	};

	let mut narrow = std::pin::pin!(consumer.fetch_group(0, from(5)));
	assert!(futures_util::poll!(narrow.as_mut()).is_pending());
	let mut wider = std::pin::pin!(consumer.fetch_group(0, from(2)));
	assert!(futures_util::poll!(wider.as_mut()).is_pending());
	let request = dynamic.requested_fill_group().await.unwrap();
	let wide = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((request.frame_start(), wide.frame_start()), (5, 2), "neither widened");

	// Taken now, and the same once on the wire.
	let mut whole = std::pin::pin!(consumer.fetch_group(0, from(0)));
	assert!(futures_util::poll!(whole.as_mut()).is_pending());
	let mut again = std::pin::pin!(consumer.fetch_group(0, from(0)));
	assert!(futures_util::poll!(again.as_mut()).is_pending());
	let mut twin = std::pin::pin!(consumer.fetch_group(0, from(5)));
	assert!(futures_util::poll!(twin.as_mut()).is_pending());
	let head = dynamic.requested_fill_group().await.unwrap();
	assert_eq!((head.key(), head.frame_start()), (0, 0), "the earlier frames are asked");
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"a fetch from the same frame joins"
	);

	// A handler may keep tracking the group's readers past the accept, as the lite
	// subscriber does, which holds the result channel open.
	let _readers = request.readers();
	let mut group = request.accept(Info::timed()).unwrap().expect("a fresh group");
	// A handler numbers the frames from where it was asked to start, as `serve_fetch`
	// does; that offset is what makes the cached group too narrow for the wider fetches.
	group.start_at(5).unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from5")))
		.unwrap();
	assert_eq!(narrow.await.unwrap().index(), 5);
	assert_eq!(twin.await.unwrap().index(), 5);
	assert!(futures_util::poll!(wider.as_mut()).is_pending());
	group.finish().unwrap();
	// The fill routed for the group answered, and one from frame 2 still owes it.
	let mut late = std::pin::pin!(consumer.fetch_group(0, from(2)));
	assert!(futures_util::poll!(late.as_mut()).is_pending());
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"a fetch from frame 2 joins the fill asking it"
	);

	let mut group = head.accept(None).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"from0")))
		.unwrap();
	assert_eq!(whole.await.unwrap().index(), 0);
	assert_eq!(again.await.unwrap().index(), 0);
	group.finish().unwrap();
	drop(wide);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_coalesces_concurrent() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// Two fetches for the same uncached group produce ONE handler request,
	// carrying the higher of the two priorities.
	let mut first = consumer.fetch_group(5, group::Fetch::default().with_priority(1));
	let second = consumer.fetch_group(5, group::Fetch::default().with_priority(7));
	assert!(kio::Task::poll(&mut *first, &kio::Waiter::noop()).is_pending());

	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
	assert_eq!(req.priority(), 7);
	assert!(
		dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"the second fetch queued a duplicate request"
	);

	// A fetch arriving while the request is already in flight joins it too.
	let third = consumer.fetch_group(5, None);

	// One accept resolves all of them.
	let mut group = req.accept(Info::timed()).unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"hi")))
		.unwrap();
	group.finish().unwrap();

	assert_eq!(first.await.unwrap().start, 5);
	assert_eq!(second.await.unwrap().start, 5);
	assert_eq!(third.await.unwrap().start, 5);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_coalesced_reject_fails_all() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	let first = consumer.fetch_group(5, None);
	let second = consumer.fetch_group(5, None);
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	req.reject(Error::Stream(StreamError::Cancel));

	assert!(matches!(first.await, Err(Error::Stream(StreamError::Cancel))));
	assert!(matches!(second.await, Err(Error::Stream(StreamError::Cancel))));

	// The rejected attempt is gone: a retry starts a fresh one.
	let mut retry = consumer.fetch_group(5, None);
	assert!(kio::Task::poll(&mut *retry, &kio::Waiter::noop()).is_pending());
	let req = dynamic
		.requested_fill_group()
		.now_or_never()
		.expect("should not block")
		.unwrap();
	assert_eq!(req.key(), 5);
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_queued_fails_when_handlers_leave() {
	let producer = track_producer("test", Info::timed());
	let dynamic = producer.requests();
	let consumer = producer.consume();

	// Queued but never popped: the last handler leaving fails it fast.
	let mut pending = consumer.fetch_group(5, None);
	assert!(kio::Task::poll(&mut *pending, &kio::Waiter::noop()).is_pending());
	drop(dynamic);
	assert!(matches!(pending.await, Err(Error::Stream(StreamError::NotFound))));

	// And the attempt didn't leak.
	let fetch = producer.state.read().data.fills.clone();
	assert!(fetch.read().is_empty());
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_miss_no_dynamic_not_found() {
	// A track with no `Requests` can't serve old content, so a cache miss
	// resolves to NotFound instead of blocking forever.
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0, but we miss on seq 5
	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(5, None).await,
		Err(Error::Stream(StreamError::NotFound))
	));
}

#[kio::test]
#[cfg(feature = "async")]
async fn fetch_past_final_not_found() {
	let producer = track_producer("test", Info::timed());
	let _open = producer.append_next().unwrap(); // seq 0
	producer.finish_shared().unwrap(); // final_key = 1

	// A group at or past the final key can never exist, even with a handler,
	// so it resolves to NotFound.
	let dynamic = producer.requests();
	let consumer = producer.consume();
	assert!(matches!(
		consumer.fetch_group(5, None).await,
		Err(Error::Stream(StreamError::NotFound))
	));

	// And it doesn't signal the dynamic handler.
	assert!(dynamic.poll_requested_fill_group(&kio::Waiter::noop()).is_pending());
}

/// A read naming every group it reads, as a lite-07 peer's fetch, counts once in `fetches`
/// as it is requested, even one its track then refuses, and as a subscription and viewer
/// too once a change makes it live.
#[kio::test]
#[cfg(feature = "async")]
async fn a_fetch_counts_as_requested_and_as_a_viewer_once_live() {
	let registry = stats::Registry::new(stats::Config::new());
	let scope = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::from_static("")))
		.egress(crate::Path::from_static("room"));
	// Fetches, subscriptions opened, and viewers opened.
	let counts = || {
		(registry.snapshot().traffic().into_iter())
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.fold((0, 0, 0), |(fetches, subscriptions, viewers), (_, _, traffic)| {
				(
					fetches + traffic.fetches,
					subscriptions + traffic.subscriptions_started,
					viewers + traffic.broadcasts_started,
				)
			})
	};
	let fetch = || Subscription {
		session: true,
		placed: [(0, 0)].into(),
		..Subscription::default().with_ranges([Range {
			start: Start::Time(0),
			end: Some(0),
			..Default::default()
		}])
	};

	let request = Request::new(Arc::new(broadcast::Info::default()), "missing");
	let refused = request.consume().with_stats(scope.clone()).subscribe(fetch());
	request.reject(Error::Stream(StreamError::NotFound));
	assert!(refused.await.is_err());
	assert_eq!(counts(), (1, 0, 0), "a refused fetch still counts");

	let producer = track_producer("test", Info::timed());
	producer
		.append_group(Frame::new(Timestamp::ZERO, b"0".as_ref()))
		.unwrap()
		.finish()
		.unwrap();
	let mut subscriber = producer.consume().with_stats(scope).subscribe(fetch()).await.unwrap();
	assert_eq!(counts(), (2, 0, 0));
	subscriber
		.edit(Edit {
			retire: Vec::new(),
			add: vec![(
				1,
				Range {
					start: Start::Time(1),
					end: None,
					..Default::default()
				},
			)],
			placed: BTreeMap::new(),
			feed: false,
		})
		.unwrap();
	assert_eq!(counts(), (2, 1, 1), "made live, it counts as a viewer too");
}
