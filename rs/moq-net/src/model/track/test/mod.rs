use super::*;
use crate::frame;
use crate::frame::Frame;
use crate::test_tracing::count_drop_warnings;
use std::time::Duration;

mod bounded_reads;
mod bounded_records;
mod budgets;
mod cache_expiry;
#[cfg(feature = "async")]
mod canonical_content;
mod demand;
mod endings;
#[cfg(feature = "async")]
mod failed_copies;
mod fetches;
mod fill_max_delay;
mod fill_refusals;
mod fills;
mod flights;
#[cfg(feature = "async")]
mod fresh_history;
mod gaps;
mod heads;
mod kept;
#[cfg(feature = "async")]
mod lapses;
mod live_edge;
mod live_joins;
#[cfg(feature = "async")]
mod lookups;
mod ordered_frames;
mod pool_model;
mod pool_pressure;
#[cfg(feature = "async")]
mod range_caps;
mod ranges;
#[cfg(feature = "async")]
mod ranked;
mod read_order;
mod refills;
mod refreshes;
mod routes;
#[cfg(feature = "async")]
mod sealed_copies;
mod skips;
mod time_anchors;
mod timestamps;
#[cfg(feature = "async")]
mod unheld;
#[cfg(feature = "async")]
mod widened_budgets;
mod writes;

/// Mint a track for tests with a default parent broadcast, since tracks are
/// normally born from a [`broadcast::Producer`]. `None` is an untimed track with no
/// publisher max age.
fn track_producer(name: impl Into<Arc<str>>, info: impl Into<Option<Info>>) -> Producer {
	let info = info.into().unwrap_or_else(|| Info::default().with_max_age(None));
	Producer::new(Arc::new(broadcast::Info::default()), name, info)
}

/// Read as a wire publisher does, whose budget still sheds a group its reader fell behind on
/// whatever it holds.
fn as_session(subscription: Subscription) -> Subscription {
	Subscription {
		session: true,
		..subscription
	}
}

/// [`as_session`] of the default subscription.
#[cfg(feature = "async")]
fn session() -> Subscription {
	as_session(Subscription::default())
}

/// Let `duration` pass on the cache pool `producer`'s groups charge into.
fn elapse(producer: &Producer, duration: Duration) {
	producer.broadcast.pool.step(duration);
}

/// A bounded replay window for tests whose subject requires every buffered group.
fn replay() -> Subscription {
	Subscription::default().with_max(Duration::from_secs(30))
}

/// Every group still within `max` of the live edge, through the one starting at `last` or
/// onward for `None`: a live join reaching back past every group.
fn within(max: Duration, last: impl Into<Option<u64>>) -> Subscription {
	Subscription::default().with_ranges([Range {
		start: Start::live(Some(max)),
		end: last.into(),
		..Default::default()
	}])
}

/// Helper: joining live at the latest group.
fn live_join() -> Subscription {
	Subscription::default().with_ranges([Range::from(Start::LATEST)])
}

/// Helper: every group from the first through the one starting at `last`, or onward for `None`,
/// each skipped as soon as a newer one supersedes it: a join at the latest group, placed at 0.
fn superseding(last: impl Into<Option<u64>>) -> Subscription {
	let mut subscription = within(Duration::ZERO, last);
	subscription.placed = [(0, 0)].into();
	subscription
}

/// Helper: count live cached groups in state.
fn live_groups(state: &TrackState) -> usize {
	state.data.lookup.len()
}

/// Helper: the position of the first arrival entry still held, or the next one's.
fn first_arrival(state: &TrackState) -> usize {
	state
		.data
		.arrival
		.front()
		.map_or(state.data.next_arrival, |entry| entry.at)
}

/// Helper: get the key of the first live group in arrival order.
fn first_live_key(state: &TrackState) -> u64 {
	state
		.data
		.arrival
		.iter()
		.find(|entry| state.is_current(entry.key, entry.stamp))
		.map(|entry| entry.key)
		.unwrap()
}

/// Wakes record that a parked poll was woken.
struct Flag(std::sync::atomic::AtomicBool);

impl futures_util::task::ArcWake for Flag {
	fn wake_by_ref(flag: &Arc<Self>) {
		flag.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

impl Flag {
	fn waiter() -> (Arc<Self>, kio::Waiter) {
		let flag = Arc::new(Self(Default::default()));
		let waiter = kio::Waiter::new(futures_util::task::waker(flag.clone()));
		(flag, waiter)
	}

	fn take(&self) -> bool {
		self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
	}
}

/// Write group `key` with `frames` frames, left open.
fn framed(producer: &Producer, key: u64, frames: usize) -> group::Producer {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	for _ in 0..frames {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"x"[..]))
			.unwrap();
	}
	group
}

/// Every group a reader hands out with the frame indices it reads, until one would block.
/// What an ordered read returns until it ends, as `group 2` or `gap 1..2 (error)`.
#[cfg(feature = "async")]
fn items(ordered: &mut Ordered) -> Vec<String> {
	let mut items = Vec::new();
	while let Some(next) = ordered.next_item().now_or_never() {
		match next {
			Ok(Some(Item::Group(group))) => items.push(format!("group {}", group.start)),
			Ok(Some(Item::Gap { range, error, .. })) => items.push(format!("gap {range:?} ({error})")),
			Ok(None) => return items,
			Err(err) => {
				items.push(format!("error ({err})"));
				return items;
			}
		}
	}
	items.push("pending".to_string());
	items
}

/// An ordered read that expects no gap, as the groups it returns.
fn read_groups(mut next: impl FnMut(&kio::Waiter) -> Poll<Result<Option<group::Consumer>>>) -> Vec<(u64, Vec<u64>)> {
	let noop = kio::Waiter::noop();
	let mut groups = Vec::new();
	while let Poll::Ready(group) = next(&noop) {
		let Some(mut group) = group.unwrap() else { break };
		let mut frames = Vec::new();
		loop {
			let index = group.index();
			match group.poll_read_frame(&noop) {
				Poll::Ready(Ok(Some(_))) => frames.push(index),
				Poll::Ready(Ok(None)) => break,
				res => panic!("group {} read {res:?}", group.start),
			}
		}
		groups.push((group.start, frames));
	}
	groups
}

/// What an ordered frame read returns until it would wait or ends, as `group.index`.
fn frames(ordered: &mut Ordered) -> Vec<String> {
	let noop = kio::Waiter::noop();
	let mut frames = Vec::new();
	loop {
		match ordered.poll_read_frame(&noop) {
			Poll::Ready(Ok(Some(read))) => {
				assert_eq!(read.frame.payload, &b"x"[..]);
				assert_eq!(read.frame.timestamp.value(), read.group);
				frames.push(format!("{}.{}", read.group, read.index));
			}
			Poll::Ready(Ok(None)) => frames.push("end".to_string()),
			Poll::Ready(Err(err)) => frames.push(format!("error ({err})")),
			Poll::Pending => frames.push("pending".to_string()),
		}
		if !frames.last().unwrap().contains('.') {
			return frames;
		}
	}
}

/// A relay copy holding groups 0 to 3 from an ended feed, idle until its route answers.
fn idle_copy() -> Producer {
	let mut producer = track_producer("test", None);
	for key in 0..4 {
		framed(&producer, key, 1).finish().unwrap();
	}
	producer.set_idle();
	producer
}

/// Every group `reader` can take right now, in delivery order.
fn ready_groups(reader: &mut Subscriber) -> Vec<u64> {
	let noop = kio::Waiter::noop();
	let mut keys = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&noop) {
		keys.push(group.start);
	}
	keys
}

/// A timed track of 500 ms groups starting at 0 through 5 s, each presenting at its start.
fn half_second_groups() -> Producer {
	let mut producer = track_producer("test", Info::timed());
	for _ in (0..=5000).step_by(500) {
		append_half_second(&mut producer);
	}
	producer
}

/// Append the next 500 ms group, presenting at its start.
fn append_half_second(producer: &mut Producer) -> u64 {
	let start = producer.state.read().data.latest_group.map_or(0, |latest| latest + 500);
	let mut group = producer.create_empty(group::Info { start }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(start).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
	start
}

/// Mint a timed track caching for [`cache::DEFAULT_EXPIRY`] whose publisher keeps a group
/// `max_age`.
fn track_producer_aged(max_age: Duration) -> Producer {
	let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
	Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		"test",
		Info::timed().with_max_age(max_age),
	)
}

/// Mint a track under an origin caching into `pool`.
fn track_producer_pooled(name: impl Into<Arc<str>>, pool: cache::Pool) -> Producer {
	Producer::new(
		Arc::new(broadcast::Info {
			pool,
			..Default::default()
		}),
		name,
		Info::timed(),
	)
}

/// Mint a track under an origin whose max age ceiling is `cap`, so the
/// local delivery budget is capped without rewriting the publisher's max age.
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
fn track_producer_capped(name: impl Into<Arc<str>>, info: Info, cap: Duration) -> Producer {
	Producer::new(
		Arc::new(broadcast::Info {
			cache_duration: Some(cap),
			..Default::default()
		}),
		name,
		info,
	)
}

/// Append a finished group presenting at `millis`, so the track carries a media
/// timeline for the drift budget to measure against.
fn append_at(producer: &mut Producer, millis: u64) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(
			Timestamp::from_millis(millis).unwrap(),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// Append a finished group presenting at its key in milliseconds: a timeline that barely
/// advances, since starts strictly increase and can't stop.
fn append_frozen(producer: &mut Producer) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from_static(b"x")))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// Every group the subscriber can read right now, in delivery order.
#[cfg(feature = "async")]
fn drain(subscriber: &mut Subscriber) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Some(Ok(Some(group))) = subscriber.recv_group().now_or_never() {
		keys.push(group.start);
	}
	keys
}

/// A frame presenting at second `at`.
#[cfg(feature = "async")]
fn second(at: u64) -> Frame {
	Frame::new(Timestamp::from_secs(at).unwrap(), bytes::Bytes::from_static(b"x"))
}

/// Every group `reader` hands out before it waits or ends, lowest first.
#[cfg(feature = "async")]
fn read_all(reader: &mut Subscriber, ordered: bool) -> Vec<u64> {
	let mut got: Vec<_> = std::iter::from_fn(|| read_now(reader, ordered).flatten()).collect();
	if !ordered {
		got.sort_unstable();
	}
	got
}

/// The ordered read's next item now: a group's start, a gap's range, or `None` while it waits.
#[cfg(feature = "async")]
fn held_next(ordered: &mut Ordered) -> Option<std::result::Result<u64, ops::Range<u64>>> {
	match ordered.next_item().now_or_never() {
		None => None,
		Some(Ok(Some(Item::Group(group)))) => Some(Ok(group.start)),
		Some(Ok(Some(Item::Gap { range, .. }))) => Some(Err(range)),
		Some(res) => panic!("ended: {:?}", res.map(|_| ())),
	}
}

/// A lite-07 copy holding groups 0 and 2000, with the session's handler that recovers groups.
#[cfg(feature = "async")]
fn short() -> (Producer, Requests) {
	let producer = track_producer("test", Info::timed().with_max_age(None));
	producer.received();
	producer.anchored();
	producer.proven();
	producer.await_edge();
	let requests = producer.requests();
	write_group(&producer, 0);
	write_group(&producer, 2000);
	(producer, requests)
}

/// A waiter that counts its wakes.
#[cfg(feature = "async")]
fn counted() -> (Arc<std::sync::atomic::AtomicUsize>, kio::Waiter) {
	struct Count(Arc<std::sync::atomic::AtomicUsize>);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}
	let count = Arc::<std::sync::atomic::AtomicUsize>::default();
	let waker = std::task::Waker::from(Arc::new(Count(count.clone())));
	(count, kio::Waiter::new(waker))
}

fn untimed_producer() -> Producer {
	track_producer("test", None)
}

/// A group of untimed frames.
#[cfg(feature = "async")]
fn append_untimed(producer: &mut Producer) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(
			crate::Timestamp::unscaled(group.start),
			bytes::Bytes::from_static(b"x"),
		))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// Every group the ordered cursor can read right now, in key order.
#[cfg(feature = "async")]
fn drain_ordered(subscriber: &mut Ordered) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Some(Ok(Some(group))) = subscriber.next_group().now_or_never() {
		keys.push(group.start);
	}
	keys
}

/// An [`ArcWake`] that just records that it was woken.
struct FlagWake(Arc<std::sync::atomic::AtomicBool>);

impl futures_util::task::ArcWake for FlagWake {
	fn wake_by_ref(arc_self: &Arc<Self>) {
		arc_self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

/// A received copy, as a session's subscription feeds it, on a pinned wall clock.
#[cfg(feature = "async")]
fn received_producer(info: impl Into<Option<Info>>) -> Producer {
	let producer = track_producer("test", info);
	producer.received();
	elapse(&producer, Duration::ZERO);
	producer
}

/// Create and finish group `key`, with one frame at `millis` on a timed track.
#[cfg(feature = "async")]
fn put(producer: &Producer, key: u64, millis: Option<u64>) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	if let Some(millis) = millis {
		group
			.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
			.unwrap();
	}
	group.finish().unwrap();
}

/// The key a peek reserves, without taking it.
fn peek(subscriber: &mut Subscriber, ordered: bool) -> Poll<Option<u64>> {
	subscriber
		.poll_peek_group(&mut Scan::next(ordered), &kio::Waiter::noop())
		.map(|res| res.unwrap().map(|reserved| reserved.key()))
}

/// Mint a track whose groups charge into a bounded [`cache::Pool`].
fn pooled_producer(capacity: u64) -> (Producer, cache::Pool) {
	let config = cache::Config::default()
		.with_capacity(capacity)
		.with_expiry(cache::DEFAULT_EXPIRY);
	let pool = cache::Pool::new(config);
	let broadcast = broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let producer = Producer::new(Arc::new(broadcast), "test", Info::timed());
	(producer, pool)
}

fn finished_group(producer: &mut Producer, size: usize) -> u64 {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(group.key_time(), bytes::Bytes::from(vec![0u8; size])))
		.unwrap();
	let group = group.finish().unwrap();
	group.start
}

/// A broadcast ingested by a session whose live edges may hold `limit` bytes, caching into
/// `pool`.
#[cfg(feature = "async")]
fn session_broadcast(pool: &cache::Pool, limit: Option<u64>) -> Arc<broadcast::Info> {
	Arc::new(broadcast::Info {
		pool: pool.clone(),
		edges: cache::Edges::new(limit),
		..Default::default()
	})
}

/// Append a finished group of a 3 byte first frame and a `delta` byte delta.
fn refresh_group(producer: &Producer, delta: usize) {
	let mut group = producer.append_next().unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"key"[..]))
		.unwrap();
	if delta > 0 {
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), vec![0u8; delta]))
			.unwrap();
	}
	group.finish().unwrap();
}

/// Whether `demand` asks for a new group now.
fn refreshing(demand: &Demand) -> bool {
	match demand.poll_refresh(&kio::Waiter::noop()) {
		Poll::Ready(res) => {
			res.unwrap();
			true
		}
		Poll::Pending => false,
	}
}

/// Whether `refresh` resolved, without waiting.
fn sent(refresh: &mut Refreshing) -> bool {
	match refresh.poll(&kio::Waiter::noop()) {
		Poll::Ready(res) => {
			res.unwrap();
			true
		}
		Poll::Pending => false,
	}
}

/// A feed declared to start at group 2, with groups 2 and 3 written, read from group 0.
#[cfg(feature = "async")]
fn started_late() -> (Producer, Requests, Subscriber) {
	let mut producer = track_producer("test", Info::timed());
	producer.received();
	let dynamic = producer.requests();
	let subscriber = producer.subscribe(replay().with_range(0..));
	producer.start_at(2).unwrap();
	write_group(&producer, 2);
	write_group(&producer, 3);
	(producer, dynamic, subscriber)
}

fn write_filled(group: Result<Option<group::Producer>>, millis: u64) {
	let mut group = group.unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

#[cfg(feature = "async")]
fn drained_drops(subscriber: &mut Subscriber) -> Vec<(u64, u64)> {
	let mut dropped = Vec::new();
	while let Poll::Ready((range, _)) = subscriber.poll_drop(&kio::Waiter::noop()) {
		dropped.push((range.start, range.end));
	}
	dropped
}

/// Write `key` as one group of `size` bytes.
#[cfg(feature = "async")]
fn write_sized(group: Result<Option<group::Producer>>, key: u64, size: usize) {
	let mut group = group.unwrap().expect("a fresh group");
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), vec![0u8; size]))
		.unwrap();
	group.finish().unwrap();
}

/// Serve every fill `requests` has queued or taken, writing each group it asks for as
/// `size` bytes, until none asks for more. Returns how many groups it wrote.
#[cfg(feature = "async")]
fn serve_fills(requests: &Requests, fills: &mut Vec<FillGroups>, size: usize) -> u64 {
	let waiter = kio::Waiter::noop();
	while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) {
		fills.push(fill);
	}
	let mut wrote = 0;
	fills.retain_mut(|fill| {
		loop {
			match fill.poll_wanted_changed(&waiter) {
				Poll::Ready(Some(key)) => {
					write_sized(fill.accept(key, None), key, size);
					wrote += 1;
				}
				Poll::Ready(None) => break false,
				Poll::Pending => break true,
			}
		}
	});
	wrote
}

#[cfg(feature = "async")]
const GROUPS: u64 = 40;

fn drops(producer: &Producer) -> Vec<ops::Range<u64>> {
	producer
		.state
		.read()
		.data
		.drops
		.map
		.iter()
		.map(|(range, _)| range.clone())
		.collect()
}

/// Write a finished one-frame group, presented at its key in milliseconds.
fn write_group(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish().unwrap();
}

/// Every group the subscriber hands out right now, in arrival order.
fn drain_groups(subscriber: &mut Subscriber) -> Vec<u64> {
	let mut keys = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = subscriber.poll_recv_group(&kio::Waiter::noop()) {
		keys.push(group.start);
	}
	keys
}

/// A group `key` whose first frame lands at `millis`, or the write's refusal. A
/// refused group is aborted, as a caller would.
fn start_at_millis(producer: &Producer, key: u64, millis: u64) -> Result<group::Producer> {
	let mut group = producer.create_empty(group::Info { start: key })?;
	match group.write_frame(Frame::new(Timestamp::from_millis(millis).unwrap(), &b"x"[..])) {
		Ok(()) => Ok(group),
		Err(err) => {
			group.handle().abort(err.clone()).unwrap();
			Err(err)
		}
	}
}

/// Take group `key` out of the cache as eviction does.
fn evict(producer: &Producer, key: u64) {
	producer.modify().unwrap().evict_group(key, group::Abort::Evicted);
}

/// Cache a history handler's copy of group `key`, starting there.
#[cfg(feature = "async")]
fn fetch_group(producer: &Producer, key: u64) -> group::Producer {
	let mut group = (producer.modify().unwrap())
		.insert_group_request(key, group::Bounds::default(), None)
		.unwrap()
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
	group
}

/// A subscription whose budget outlasts any run, so it would wait on a forgotten one.
#[cfg(feature = "async")]
fn patient() -> Subscription {
	Subscription::default()
		.with_range(0..)
		.with_max(Duration::from_secs(3600))
}

/// The next fill asked of `requests`, if any.
#[cfg(feature = "async")]
fn asked(requests: &Requests) -> Option<FillGroups> {
	match requests.poll_requested_fill(&kio::Waiter::noop()) {
		Poll::Ready(fill) => Some(fill.unwrap().expect("a live track")),
		Poll::Pending => None,
	}
}

/// What a read returns right now: `Some(Some(key))` for a group, `Some(None)` for
/// its end, `None` while it parks.
fn read_now(subscriber: &mut Subscriber, ordered: bool) -> Option<Option<u64>> {
	match subscriber.poll_group(ordered, &kio::Waiter::noop()) {
		Poll::Ready(res) => Some(res.expect("would have errored").map(|group| group.start)),
		Poll::Pending => None,
	}
}

/// Land group `key` whole, a frame long.
#[cfg(feature = "async")]
fn land(producer: &Producer, key: u64) {
	let mut group = producer.create_empty(group::Info { start: key }).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(key).unwrap(), &b"x"[..]))
		.unwrap();
	group.finish_at(key + 1).unwrap();
}
