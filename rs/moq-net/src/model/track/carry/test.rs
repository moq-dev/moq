use std::time::Duration;

use super::super::*;
use super::{Carries, Carry, MAX_GROUPS, MAX_TRACKS, OVERHEAD};
use crate::frame::Frame;
use crate::model::broadcast::SourceGuard;

const SECOND: Duration = Duration::from_secs(1);

/// A relay's end of a broadcast, whose copies of one track come and go.
struct Relay {
	source: SourceGuard,
	pool: cache::Pool,
}

impl Relay {
	fn new() -> Self {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		let info = broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		};
		Self {
			source: SourceGuard::new(info.produce(), true),
			pool,
		}
	}

	/// The next copy of the track, replacing one released before.
	fn copy(&self) -> Producer {
		let copy = (self.source).create_track("video", Info::timed().with_max_age(None));
		let copy = copy.expect("the last copy was released");
		copy.received();
		copy
	}

	/// Drop `copy` as a session does once nobody reads it.
	fn release(&self, mut copy: Producer) {
		copy.set_idle();
		assert!(
			copy.abort_unwanted(Error::Stream(StreamError::Cancel)).is_ok(),
			"unread"
		);
	}
}

/// Deliver group `key` live, still open.
fn open(copy: &Producer, key: u64) -> group::Producer {
	let mut group = copy.create_empty(group::Info { start: key }).unwrap();
	write(&mut group, key);
	group
}

fn write(group: &mut group::Producer, key: u64) {
	let at = Timestamp::new(key, Timescale::MILLI).unwrap();
	group.write_frame(Frame::new(at, &b"x"[..])).unwrap();
}

fn whole(copy: &Producer, key: u64) {
	open(copy, key).finish().unwrap();
}

/// The groups a new live reader within a second gets from `copy`.
fn live(copy: &Producer) -> Vec<u64> {
	let mut reader = copy.subscribe(Subscription::default().with_max(SECOND));
	let mut groups = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&kio::Waiter::noop()) {
		groups.push(group.start);
	}
	groups
}

fn stale(copy: &Producer, key: u64) -> bool {
	let state = copy.state.read();
	state.is_stale(key, &state.drift_edge(&Servable::ALL), SECOND)
}

/// Whether `copy` took group `key` from an earlier one, checking that nothing else but the clock of
/// the group before it moved.
fn carried(copy: &Producer, key: u64) -> bool {
	let state = copy.state.read();
	let slot = &state.data.lookup[&key];
	assert_eq!(slot.arrived, state.cache.pool().now_wall(), "this copy's own arrival");
	assert_eq!(state.started_at(slot), state.presented(key), "its presentation");
	assert!(slot.carried.is_none_or(|first| first < slot.arrived));
	slot.carried.is_some()
}

/// The successor arrived whole four seconds ago, on a copy since dropped. One made in between, which
/// never saw it, or only fetched it, hands its arrival on.
#[test]
fn a_whole_successor_keeps_its_arrival_across_copies() {
	for fetched in [None, Some(false), Some(true)] {
		let relay = Relay::new();
		let first = relay.copy();
		let _cut = open(&first, 0);
		whole(&first, 10);
		assert!(!stale(&first, 0), "the successor just arrived");
		relay.release(first);

		relay.pool.step(SECOND * 2);
		if let Some(fetched) = fetched {
			let between = relay.copy();
			if fetched {
				let mut state = between.modify().unwrap();
				let info = state.info.clone().unwrap();
				let fill = state
					.insert_group_request(10, group::Bounds::default(), Some(info))
					.unwrap();
				drop(state);
				write(&mut fill.expect("a fresh group"), 10);
				assert!(between.state.read().data.lookup[&10].carried.is_none(), "history");
			}
			relay.release(between);
		}
		relay.pool.step(SECOND * 2);

		let last = relay.copy();
		let _open = open(&last, 0);
		assert!(!stale(&last, 0), "nothing superseded it here yet");
		whole(&last, 10);
		assert!(carried(&last, 10));
		assert!(stale(&last, 0), "superseded four seconds ago");
		assert_eq!(live(&last), [10], "fetched: {fetched:?}");
	}
}

/// A group whose carried successor convicts it is past the publisher's max age here too, so a landing
/// between the two does not start its clock over. The successor itself is fresh on this copy.
#[test]
fn a_carried_arrival_lapses_the_group_before_it() {
	let relay = Relay::new();
	let copy = || {
		let info = Info::timed().with_max_age(SECOND * 3);
		let copy = relay.source.create_track("video", info).unwrap();
		copy.received();
		copy.anchored();
		copy
	};
	let first = copy();
	whole(&first, 0);
	whole(&first, 10);
	relay.release(first);
	relay.pool.step(SECOND * 4);

	let last = copy();
	whole(&last, 0);
	assert!(!last.state.read().lapsed(0), "nothing superseded it here yet");
	whole(&last, 10);
	assert!(carried(&last, 10));
	whole(&last, 5);
	let state = last.state.read();
	assert!(state.data.lookup[&0].lapsed, "superseded four seconds ago");
	assert!(!state.lapsed(10), "fresh from upstream");
}

/// The cache let the successor go before the copy was dropped, so no copy held it when the next was
/// made. The first arrival also stands when the same copy gets the group again, and when a copy
/// drops it half received.
#[test]
fn an_evicted_successor_keeps_its_arrival() {
	let relay = Relay::new();
	let first = relay.copy();
	let _cut = open(&first, 0);
	whole(&first, 10);
	whole(&first, 20);
	first.modify().unwrap().evict_group(10, group::Abort::Evicted);
	relay.pool.step(SECOND * 2);
	whole(&first, 10);
	assert!(carried(&first, 10), "back on the copy that evicted it");
	assert!(stale(&first, 0));
	first.modify().unwrap().evict_group(10, group::Abort::Evicted);
	relay.release(first);

	let second = relay.copy();
	let _half = open(&second, 10);
	assert!(carried(&second, 10));
	relay.release(second);

	let last = relay.copy();
	let _open = open(&last, 0);
	whole(&last, 10);
	assert!(carried(&last, 10));
	assert_eq!(live(&last), [10]);
}

/// A successor still open when its copy let it go is reset there, so it arrives anew on the next.
#[test]
fn an_open_successor_arrives_anew() {
	let relay = Relay::new();
	let first = relay.copy();
	let _cut = (open(&first, 0), open(&first, 10));
	relay.release(first);
	relay.pool.step(SECOND * 4);

	let last = relay.copy();
	let _open = open(&last, 0);
	whole(&last, 10);
	assert!(!carried(&last, 10));
	assert!(!stale(&last, 0));
	relay.pool.step(SECOND);
	assert!(stale(&last, 0), "a second after it came here");
}

/// An idle copy whose route answers behind it held another track, which says nothing of this one.
#[test]
fn a_mismatched_copy_hands_nothing_on() {
	let relay = Relay::new();
	let mut first = relay.copy();
	whole(&first, 10);
	first.set_idle();
	assert!(first.set_live(None, None, None).is_err());
	assert_eq!(first.state.read().data.carry.get().unwrap().len(), 0);
}

/// Only a relayed track's copies stand for one another: a publisher's own are its own to time.
#[test]
fn a_local_track_carries_nothing() {
	let broadcast = broadcast::Info::new().produce();
	let track = broadcast.create_track("video", None).unwrap();
	assert!(track.state.read().data.carry.get().is_none());
}

#[test]
fn a_record_is_capped_billed_and_expired() {
	let relay = Relay::new();
	let empty = relay.pool.used();
	let key = Key::payload("video");
	let mut carries = Carries::default();
	let carry = carries.join(&key, &relay.pool);
	let now = relay.pool.now_wall();
	for group in 0..2 * MAX_GROUPS as u64 {
		carry.keep(group, now);
	}
	assert_eq!(carry.len(), MAX_GROUPS);
	assert_eq!(relay.pool.used() - empty, MAX_GROUPS as u64 * OVERHEAD);
	assert_eq!(carry.take(0), None, "the oldest goes first");

	let last = 2 * MAX_GROUPS as u64 - 1;
	carry.keep(last, now.checked_add(SECOND).unwrap());
	assert_eq!(carry.take(last), Some(now), "the first arrival stands");
	assert_eq!(relay.pool.used() - empty, (MAX_GROUPS as u64 - 1) * OVERHEAD);

	relay.pool.step(cache::DEFAULT_EXPIRY / 2);
	relay.pool.sweep();
	assert_eq!(carry.len(), MAX_GROUPS - 1);
	relay.pool.step(cache::DEFAULT_EXPIRY / 2);
	relay.pool.sweep();
	assert_eq!((carry.len(), relay.pool.used()), (0, empty));

	// The pool holds it again once it keeps another, and gives the bytes back with it.
	carry.keep(1, now);
	relay.pool.step(cache::DEFAULT_EXPIRY);
	relay.pool.sweep();
	assert_eq!((carry.len(), relay.pool.used()), (0, empty));
	carry.keep(1, now);
	drop((carry, carries));
	assert_eq!(relay.pool.used(), empty);
}

#[test]
fn a_broadcast_forgets_the_track_served_longest_ago() {
	let pool = cache::Pool::default();
	let mut carries = Carries::default();
	let mut join = |name: usize| -> Arc<Carry> { carries.join(&Key::payload(name.to_string()), &pool) };
	for name in 0..MAX_TRACKS {
		join(name).keep(name as u64, pool.now_wall());
	}
	assert_eq!(join(0).len(), 1);
	assert_eq!(join(MAX_TRACKS).len(), 0, "a new track");
	assert_eq!(join(0).len(), 1, "served since");
	assert_eq!(join(1).len(), 0, "forgotten");
	drop(carries);
	assert_eq!(pool.used(), 0);
}

/// A relay's cache is full in its steady state, so pressure frees no record.
#[test]
fn a_full_pool_keeps_its_records() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(1));
	let carry = Carries::default().join(&Key::payload("video"), &pool);
	carry.keep(1, pool.now_wall());
	assert!(pool.excess().is_some());
	pool.reclaim_held();
	assert_eq!(carry.len(), 1);
}
