//! What `group_cache` answers, hit by hit.

use cache_cases::{Cut, Lookup, Made, Op, Prev, Reply, State, Totals, World};

/// What a group of one frame is billed: `ENTRY_BYTES`, `FRAME_BYTES` and four bytes.
const ONE: u64 = 256 + 64 + 4;

/// A cache of one shard with track 0 open, which has to give all its bytes back.
struct Cache(World);

impl Cache {
	fn new(capacity: u64) -> Self {
		Self::with_max_age(capacity, None)
	}

	fn with_max_age(capacity: u64, max_age: Option<u64>) -> Self {
		let mut cache = Self(World::new(1, capacity));
		cache.run(Op::Open { track: 0, max_age });
		cache
	}

	fn run(&mut self, op: Op) -> Reply {
		self.0.take(op)
	}

	fn insert(&mut self, group: Made) -> bool {
		let op = Op::Insert {
			track: 0,
			group,
			is_live: false,
			superseded: None,
		};
		self.run(op) == Reply::Was(true)
	}

	/// A group that arrived live, just now.
	fn live(&mut self, group: Made) -> bool {
		self.run(Op::Arrive {
			track: 0,
			key: group.key,
			prev: group.prev,
		});
		let op = Op::Insert {
			track: 0,
			group,
			is_live: true,
			superseded: None,
		};
		self.run(op) == Reply::Was(true)
	}

	fn skip(&mut self, key: u64, prev: Prev) {
		self.run(Op::Skip { track: 0, key, prev });
	}

	fn lookup(&mut self, op: Op) -> Lookup {
		match self.run(op) {
			Reply::Found(found) => found,
			other => panic!("{other:?}"),
		}
	}

	fn time(&mut self, t: u64) -> Lookup {
		self.lookup(Op::Time { track: 0, t })
	}

	fn key(&mut self, key: u64) -> Lookup {
		self.lookup(Op::Key { track: 0, key })
	}

	fn oldest(&mut self) -> Lookup {
		self.lookup(Op::Oldest { track: 0 })
	}

	fn frames(&mut self, key: u64) -> Option<u64> {
		match self.run(Op::Frames { track: 0, key }) {
			Reply::Frames(count) => count,
			other => panic!("{other:?}"),
		}
	}

	fn live_back(&mut self, latest: u64, millis: u64) -> Option<u64> {
		let op = Op::LiveBack {
			track: 0,
			latest,
			millis,
		};
		match self.run(op) {
			Reply::At(key) => key,
			other => panic!("{other:?}"),
		}
	}

	fn totals(&mut self) -> Totals {
		match self.run(Op::Totals) {
			Reply::Totals(totals) => totals,
			other => panic!("{other:?}"),
		}
	}

	fn ticket(&mut self, op: Op) -> Option<u64> {
		match self.run(op) {
			Reply::Ticket(waiter) => waiter,
			other => panic!("{other:?}"),
		}
	}
}

impl Drop for Cache {
	fn drop(&mut self) {
		let is_clean = self.0.close();
		assert!(is_clean || std::thread::panicking(), "some bytes were never released");
	}
}

fn made(key: u64, prev: Prev, state: State) -> Made {
	Made {
		key,
		prev,
		state,
		first_frame: 0,
		frames: 1,
	}
}

fn until(key: u64, prev: Prev, end: u64) -> Made {
	made(key, prev, State::Complete { end_ts: Some(end) })
}

/// A group whose end is the next one's start.
fn implicit(key: u64, prev: Prev) -> Made {
	made(key, prev, State::Complete { end_ts: None })
}

fn cut(key: u64, prev: Prev, cut: Cut, frames: u8) -> Made {
	Made {
		frames,
		..made(key, prev, State::Incomplete(cut))
	}
}

#[test]
fn a_time_is_in_the_span_that_holds_it() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(until(2, Prev::First, 4)));
	assert!(cache.insert(until(10, Prev::Group(2), 12)));
	assert_eq!(cache.time(0), Lookup::Hit(2), "nothing is below the first");
	assert_eq!(cache.time(2), Lookup::Hit(2));
	assert_eq!(cache.time(3), Lookup::Hit(2));
	assert_eq!(cache.time(4), Lookup::Hit(10), "a pause belongs to the next group");
	assert_eq!(cache.time(11), Lookup::Hit(10));
	assert_eq!(cache.time(12), Lookup::Miss, "there may be more");
	assert_eq!(cache.oldest(), Lookup::Hit(2));
}

#[test]
fn a_span_always_holds_its_own_key() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(until(2, Prev::First, 2)));
	assert_eq!(cache.time(2), Lookup::Hit(2));
}

#[test]
fn a_key_is_empty_only_if_a_later_group_says_so() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(until(2, Prev::Unknown, 4)));
	assert!(cache.insert(until(10, Prev::Group(6), 12)));
	assert_eq!(cache.key(7), Lookup::Skipped);
	assert_eq!(cache.key(9), Lookup::Skipped);
	assert_eq!(cache.key(6), Lookup::Miss, "there was something at 6");
	assert_eq!(cache.key(1), Lookup::Miss);
	assert_eq!(cache.key(11), Lookup::Miss);
	assert_eq!(cache.time(5), Lookup::Miss, "6 may hold it");
	assert_eq!(cache.time(1), Lookup::Miss);
	assert_eq!(cache.oldest(), Lookup::Miss);
}

#[test]
fn skips_link_groups_in_any_order() {
	for order in [[3, 4, 5, 8], [8, 5, 4, 3], [5, 3, 8, 4], [4, 8, 3, 5]] {
		let mut cache = Cache::new(1 << 20);
		assert!(cache.insert(until(2, Prev::First, 3)));
		for key in order {
			match key {
				3 => cache.skip(3, Prev::Group(2)),
				4 => cache.skip(4, Prev::Group(3)),
				5 => cache.skip(5, Prev::Group(4)),
				_ => assert!(cache.insert(until(8, Prev::Group(5), 9))),
			}
		}
		assert_eq!(cache.time(6), Lookup::Hit(8), "{order:?}");
		for key in [3, 4, 5, 6, 7] {
			assert_eq!(cache.key(key), Lookup::Skipped, "{order:?} {key}");
		}
	}
}

/// moq-dev/moq#12885: a catalog's snapshot has no end of its own, and stands until the next one.
#[test]
fn a_snapshot_stands_until_the_next() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(implicit(2, Prev::First)));
	assert_eq!(cache.time(7), Lookup::Miss, "a later one may be at 7");
	assert!(cache.insert(implicit(10, Prev::Group(2))));
	assert_eq!(cache.time(7), Lookup::Hit(2));
	assert_eq!(cache.time(10), Lookup::Hit(10));
	cache.run(Op::EndTrack { track: 0, end: 11 });
	assert_eq!(cache.time(1000), Lookup::Hit(10), "the last one stands for good");
}

#[test]
fn an_ended_track_answers_for_what_is_above() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(until(2, Prev::First, 4)));
	cache.run(Op::EndTrack { track: 0, end: 3 });
	assert_eq!(cache.time(5), Lookup::Ended);
	assert_eq!(cache.key(3), Lookup::Ended);

	let mut empty = Cache::new(1 << 20);
	assert_eq!(empty.oldest(), Lookup::Miss);
	empty.run(Op::EndTrack { track: 0, end: 0 });
	assert_eq!(empty.oldest(), Lookup::Ended);
	assert_eq!(empty.time(5), Lookup::Ended);
}

#[test]
fn an_incomplete_group_proves_no_end() {
	for held in [Cut::Declared, Cut::Truncated] {
		let mut cache = Cache::new(1 << 20);
		assert!(cache.insert(cut(2, Prev::First, held, 1)));
		assert!(cache.insert(until(10, Prev::Group(2), 12)));
		assert_eq!(cache.time(5), Lookup::Miss);
		assert_eq!(cache.time(2), Lookup::Miss);
	}
}

#[test]
fn a_truncated_group_is_only_a_fallback() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(cut(2, Prev::First, Cut::Truncated, 2)));
	assert_eq!(cache.key(2), Lookup::MissWithFallback(2));
	assert_eq!(cache.frames(2), Some(2));

	assert!(!cache.insert(cut(2, Prev::First, Cut::Truncated, 1)), "it is shorter");
	assert!(!cache.insert(cut(2, Prev::First, Cut::Truncated, 2)), "it is no longer");
	assert!(cache.insert(cut(2, Prev::First, Cut::Truncated, 4)));
	assert_eq!(cache.frames(2), Some(4));

	assert!(
		cache.insert(cut(2, Prev::First, Cut::Declared, 3)),
		"the publisher knows"
	);
	assert_eq!(cache.key(2), Lookup::Hit(2));
	assert!(!cache.insert(cut(2, Prev::First, Cut::Truncated, 4)));

	assert!(cache.insert(until(2, Prev::First, 4)));
	assert!(!cache.insert(cut(2, Prev::First, Cut::Declared, 4)));
	assert_eq!(cache.frames(2), Some(1));
	assert_eq!(cache.time(3), Lookup::Hit(2));
	assert_eq!(cache.totals().used, ONE, "each copy gave its bytes back");
}

#[test]
fn a_group_without_its_start_is_refused() {
	let mut cache = Cache::new(1 << 20);
	let late = Made {
		first_frame: 1,
		..until(2, Prev::First, 4)
	};
	assert!(!cache.insert(late));
	assert!(!cache.insert(Made { frames: 0, ..late }));
	assert!(!cache.insert(until(5, Prev::First, 4)), "it ends before it starts");
	assert!(!cache.insert(until(5, Prev::Group(5), 6)), "it is its own `Prev`");
	assert_eq!(cache.totals().used, 0);
}

#[test]
fn the_group_used_longest_ago_goes_first() {
	let mut cache = Cache::new(3 * ONE);
	for key in 0..3 {
		assert!(cache.insert(implicit(key, Prev::Unknown)));
	}
	assert_eq!(cache.key(0), Lookup::Hit(0));
	assert!(cache.insert(implicit(3, Prev::Unknown)));
	assert_eq!(cache.key(1), Lookup::Miss);
	assert_eq!(cache.key(0), Lookup::Hit(0));
	assert_eq!(cache.totals().evictions, 1);
}

#[test]
fn a_smaller_capacity_evicts_at_once() {
	let mut cache = Cache::new(8 * ONE);
	for key in 0..8 {
		assert!(cache.insert(implicit(key, Prev::Unknown)));
	}
	assert_eq!(cache.totals().used, 8 * ONE);
	cache.run(Op::Resize(3 * ONE + 1));
	let totals = cache.totals();
	assert_eq!((totals.used, totals.capacity), (3 * ONE, 3 * ONE + 1));
	assert_eq!(totals.charged, 8 * ONE, "it never goes down");
	assert_eq!(totals.evictions, 5);
	for key in 0..8 {
		let wanted = if key < 5 { Lookup::Miss } else { Lookup::Hit(key) };
		assert_eq!(cache.key(key), wanted);
	}
	let totals = cache.totals();
	assert_eq!((totals.hits, totals.misses), (3, 5));
	cache.run(Op::Resize(8 * ONE));
	assert_eq!(cache.totals().capacity, 8 * ONE);
}

#[test]
fn shards_share_a_capacity_by_use() {
	let mut world = World::new(2, 8 * ONE);
	for track in [0, 1] {
		world.take(Op::Open { track, max_age: None });
	}
	// Each shard has half of it, and one of them uses all of that.
	for key in 0..6 {
		let op = Op::Insert {
			track: 0,
			group: implicit(key, Prev::Unknown),
			is_live: false,
			superseded: None,
		};
		world.take(op);
	}
	let totals = |world: &mut World| match world.take(Op::Totals) {
		Reply::Totals(totals) => totals,
		other => panic!("{other:?}"),
	};
	assert_eq!(totals(&mut world).used, 4 * ONE);
	world.take(Op::Resize(8 * ONE));
	assert!(totals(&mut world).capacity <= 8 * ONE);
	for key in 6..12 {
		let op = Op::Insert {
			track: 0,
			group: implicit(key, Prev::Unknown),
			is_live: false,
			superseded: None,
		};
		world.take(op);
	}
	assert_eq!(
		totals(&mut world).used,
		6 * ONE,
		"what the other doesn't use is parted again"
	);
	assert!(world.close());
}

/// However often a busy shard fills all that it gets, another can still begin.
#[test]
fn a_quiet_shard_keeps_a_part() {
	let mut world = World::new(2, 8 * ONE);
	for track in [0, 1] {
		world.take(Op::Open { track, max_age: None });
	}
	let insert = |track, key| Op::Insert {
		track,
		group: implicit(key, Prev::Unknown),
		is_live: false,
		superseded: None,
	};
	for round in 0..10 {
		for key in 0..10 {
			world.take(insert(0, round * 10 + key));
		}
		world.take(Op::Resize(8 * ONE));
	}
	for key in 0..2 {
		assert_eq!(world.take(insert(1, key)), Reply::Was(true));
	}
	for capacity in [3 * ONE, 4 * ONE] {
		world.take(Op::Resize(capacity));
	}
	assert_eq!(world.take(insert(1, 5)), Reply::Was(true));
	assert!(world.close());
}

/// A group says what is below it long before it is over.
#[test]
fn a_group_that_arrives_links_those_before() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.insert(implicit(3, Prev::First)));
	assert_eq!(cache.time(5), Lookup::Miss);
	cache.run(Op::Arrive {
		track: 0,
		key: 8,
		prev: Prev::Group(3),
	});
	assert_eq!(cache.time(5), Lookup::Hit(3));
	assert_eq!(cache.key(5), Lookup::Skipped);
	assert_eq!(cache.key(8), Lookup::Miss);
	assert_eq!(cache.time(8), Lookup::Miss);
}

/// What `moq-relay`'s memory governor does.
#[test]
fn a_governor_wakes_once_enough_was_charged() {
	let mut cache = Cache::new(2 * ONE);
	let poll = |next| Op::PollCharged { waiter: 7, next };
	assert_eq!(cache.ticket(poll(0)), Some(7), "it is due already");
	assert_eq!(cache.ticket(poll(2 * ONE)), None);
	assert!(cache.insert(implicit(0, Prev::Unknown)));
	assert_eq!(cache.ticket(Op::Due), None);
	assert!(cache.insert(implicit(1, Prev::Unknown)));
	assert_eq!(cache.ticket(Op::Due), Some(7));
	assert_eq!(cache.ticket(Op::Due), None, "a wait ends once");

	assert_eq!(cache.ticket(poll(3 * ONE)), None);
	assert_eq!(cache.ticket(poll(5 * ONE)), None, "a later poll takes its place");
	assert!(cache.insert(implicit(2, Prev::Unknown)));
	assert!(cache.insert(implicit(3, Prev::Unknown)));
	assert_eq!(cache.ticket(Op::Due), None);
	assert_eq!(cache.ticket(Op::CancelCharged { waiter: 7 }), Some(7));
	assert_eq!(cache.ticket(Op::CancelCharged { waiter: 7 }), None);
}

#[test]
fn the_latest_group_never_expires() {
	let mut cache = Cache::with_max_age(1 << 20, Some(0));
	assert!(cache.live(implicit(1, Prev::First)));
	cache.run(Op::Advance(60_000));
	assert_eq!(cache.key(1), Lookup::Hit(1));
	assert!(cache.live(implicit(2, Prev::Group(1))));
	assert_eq!(cache.key(1), Lookup::Hit(1), "no time has passed");
	cache.run(Op::Advance(1));
	assert_eq!(cache.key(1), Lookup::Miss);
	assert_eq!(cache.key(2), Lookup::Hit(2));
	assert_eq!(cache.totals().used, ONE, "a look-up takes out what expired");
}

#[test]
fn a_live_group_ages_from_when_a_later_one_arrived() {
	let mut cache = Cache::with_max_age(1 << 20, Some(100));
	assert!(cache.live(implicit(1, Prev::First)));
	cache.run(Op::Advance(1000));
	// The next one only began to arrive.
	cache.run(Op::Arrive {
		track: 0,
		key: 2,
		prev: Prev::Group(1),
	});
	cache.run(Op::Advance(100));
	assert_eq!(cache.key(1), Lookup::Hit(1));
	cache.run(Op::Advance(1));
	assert_eq!(cache.key(1), Lookup::Miss);

	// One that was complete only after a later one arrived ages from that time too.
	let late = Op::Insert {
		track: 0,
		group: implicit(1, Prev::First),
		is_live: true,
		superseded: Some(90),
	};
	assert_eq!(cache.run(late), Reply::Was(true));
	cache.run(Op::Advance(10));
	assert_eq!(cache.key(1), Lookup::Hit(1));
	cache.run(Op::Advance(1));
	assert_eq!(cache.key(1), Lookup::Miss);
}

#[test]
fn a_fetched_group_ages_from_the_fetch() {
	let mut cache = Cache::with_max_age(1 << 20, Some(100));
	assert!(cache.live(implicit(9, Prev::Unknown)));
	cache.run(Op::Advance(1000));
	assert!(cache.insert(implicit(1, Prev::First)));
	cache.run(Op::Advance(100));
	assert_eq!(cache.oldest(), Lookup::Hit(1));
	cache.run(Op::Advance(1));
	assert_eq!(cache.oldest(), Lookup::Miss);
}

#[test]
fn no_capacity_holds_nothing() {
	let mut cache = Cache::new(0);
	assert!(!cache.insert(implicit(1, Prev::First)));
	assert!(!cache.live(implicit(2, Prev::Group(1))));
	cache.skip(3, Prev::Group(2));
	assert_eq!(cache.key(1), Lookup::Miss);
	assert_eq!(cache.key(3), Lookup::Miss);
	assert_eq!(cache.time(1), Lookup::Miss);
	assert_eq!(cache.oldest(), Lookup::Miss);
	let totals = cache.totals();
	assert_eq!((totals.used, totals.capacity, totals.charged), (0, 0, 0));
	// It is enough to be told where the track ends.
	cache.run(Op::EndTrack { track: 0, end: 3 });
	assert_eq!(cache.key(3), Lookup::Ended);
}

#[test]
fn live_back_needs_a_chain_of_groups_that_arrived_live() {
	let mut cache = Cache::new(1 << 20);
	assert_eq!(cache.live_back(8, 0), None, "nothing is live yet");
	for key in 5..9 {
		assert!(cache.live(implicit(key, Prev::Group(key - 1))));
		cache.run(Op::Advance(100));
	}
	// 8 arrived 100 ago, 7 did 200 ago, and so on.
	assert_eq!(cache.live_back(8, 50), Some(8));
	assert_eq!(
		cache.live_back(9, 50),
		None,
		"the one that is live now never arrived here"
	);
	assert_eq!(cache.live_back(8, 150), Some(7));
	assert_eq!(cache.live_back(8, 350), Some(5));
	assert_eq!(cache.live_back(8, 1000), None, "nobody knows what was before 5");

	// A fetch that fills it in doesn't say when that was live.
	assert!(cache.insert(implicit(4, Prev::First)));
	assert_eq!(cache.live_back(8, 1000), None);
	assert_eq!(cache.live_back(8, 350), Some(5));
}

#[test]
fn live_back_reaches_the_first_group() {
	let mut cache = Cache::new(1 << 20);
	assert!(cache.live(implicit(3, Prev::First)));
	cache.run(Op::Advance(100));
	cache.skip(4, Prev::Group(3));
	assert!(cache.live(implicit(5, Prev::Group(4))));
	cache.run(Op::Advance(100));
	assert_eq!(cache.live_back(5, 150), Some(3), "a skip doesn't break the chain");
	assert_eq!(cache.live_back(5, 1 << 40), Some(3));
}

#[test]
fn a_closed_track_leaves_nothing() {
	let mut cache = Cache::new(1 << 20);
	for key in 0..5 {
		assert!(cache.live(implicit(key, Prev::Unknown)));
	}
	cache.run(Op::CloseTrack { track: 0 });
	assert_eq!(cache.totals().used, 0);
	assert_eq!(cache.key(0), Lookup::Miss);
	assert!(!cache.insert(implicit(0, Prev::First)), "it isn't open");
}
