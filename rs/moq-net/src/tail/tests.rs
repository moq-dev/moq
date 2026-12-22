use super::*;
use crate::ledger::RUN_OVERHEAD;

/// The grace gives up on streams that never arrived, never on one still being read:
/// its group, or the END_OF_TRACK it carries, still belongs to the track.
#[kio::test]
async fn the_grace_waits_for_a_stream_being_read() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::default());
	let reading = Reading::open(&tail, Some(0), runtime.now());
	let mut settle = Settle::new(&runtime, tail.consume());
	let mut settled = std::pin::pin!(kio::wait(|waiter| settle.poll(waiter, |_, _| false)));

	kio::clock::sleep(GRACE * 2).await;
	assert!(
		futures::poll!(settled.as_mut()).is_pending(),
		"a stream is still being read"
	);

	drop(reading);
	settled.await;
}

/// A proven tail waits for what it owes however long that takes, and settles once it has it.
#[kio::test]
async fn a_proven_tail_waits_out_no_grace() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::proven());
	if let Ok(mut tail) = tail.write() {
		tail.set_grace(GRACE);
		tail.account(0..1, runtime.now());
	}
	let mut settle = Settle::new(&runtime, tail.consume());
	let mut settled = std::pin::pin!(kio::wait(|waiter| settle.poll(waiter, |tail, _| tail.covers(0..3))));

	kio::clock::sleep(GRACE * 100).await;
	if let Ok(mut tail) = tail.write() {
		tail.expire(runtime.now());
	}
	assert!(futures::poll!(settled.as_mut()).is_pending(), "1 and 2 are still owed");

	if let Ok(mut tail) = tail.write() {
		tail.account(1..3, runtime.now());
	}
	settled.await;
}

/// A proven tail past MAX_RUNS forgets its lowest runs rather than folding a gap: a range
/// reaching below what it forgot has lost its proof, while one above still settles.
#[test]
fn a_proven_tail_loses_proof_only_below_what_it_forgot() {
	let now = Instant::ZERO;
	let lost = |tail: &Tail, owed: Range<u64>| tail.lost(std::slice::from_ref(&owed), now.saturating_add(GRACE));
	let mut tail = Tail::proven();
	let cap = crate::ledger::MAX_RUNS as u64;
	for i in 0..=cap {
		tail.account(i * 2..i * 2 + 1, now);
	}
	// The lowest run, 0..1, was forgotten; 1..2 was never named.
	assert!(lost(&tail, 0..1), "forgotten");
	assert!(!lost(&tail, 1..2), "a gap above what it forgot is still waited for");
	assert!(lost(&tail, 0..2), "reaches below what it forgot");
	let top = cap * 2;
	assert!(!lost(&tail, top..top + 1), "above what it forgot");
	assert!(tail.covers(top..top + 1));
	assert!(!lost(&tail, top + 1..top + 2), "still owed, and waited for");

	// Everything below what it forgot is spent, as is what it still accounts for above.
	let spent: Vec<_> = tail.spent(0..5, Instant::ZERO).collect();
	assert_eq!(spent, [0..1, 2..3, 4..5]);

	// Once a merging arrival covers the forgotten prefix again, what it owes above that is still on
	// the wire, so it has not lost proof.
	tail.account(0..2, now);
	assert!(!lost(&tail, 0..4), "only 3 is owed, above what it forgot");
}

/// Lite-07: a group stream evicted before its GROUP_END took the proof of its span with it,
/// so the start past its key is given up on, until the wire names it after all: a SKIP of
/// the span, or the next group's own stream. An unproven tail waits out its grace instead.
#[test]
fn an_evicted_span_loses_only_the_proof_it_carried() {
	let now = Instant::ZERO;
	let lost = |tail: &Tail, owed: Range<u64>| tail.lost(std::slice::from_ref(&owed), now.saturating_add(GRACE));
	let evicted = || {
		let mut tail = Tail::proven();
		tail.account(0..6, now);
		tail.forget_span(5, Instant::ZERO);
		tail
	};
	let mut tail = evicted();
	assert!(lost(&tail, 6..7), "the span's next start went unread");
	assert!(lost(&tail, 6..9), "reaches below what it forgot");
	assert!(!lost(&tail, 5..6), "the evicted group's own key was accounted for");
	assert!(lost(&tail, 7..9), "the expired span reaches to the next accounted run");

	// A SKIP of the span names its starts after all.
	let mut skipped = evicted();
	skipped.account(6..9, now);
	assert!(!lost(&skipped, 6..9));
	// So does the next group's own stream, where the span held no other start.
	tail.account(6..7, now);
	assert!(!lost(&tail, 6..7));

	let mut unproven = Tail::new(Duration::from_secs(1));
	unproven.account(0..6, now);
	unproven.forget_span(5, Instant::ZERO);
	assert!(!lost(&unproven, 6..7), "an unproven tail never loses proof");
}

/// An evicted span remains retryable during grace, then settles the whole missing span at once.
#[kio::test]
async fn an_evicted_span_expires_as_one_gap_at_grace() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::proven());
	{
		let Ok(mut state) = tail.write() else {
			panic!("tail closed")
		};
		state.account(0..1, runtime.now());
		state.forget_span(0, runtime.now());
		assert!(!state.lost(std::slice::from_ref(&(1..1000)), runtime.now()));
	}
	let mut settle = Settle::new(&runtime, tail.consume());
	let mut waiting = std::pin::pin!(kio::wait(|waiter| {
		settle.poll(waiter, |tail, now| tail.lost(std::slice::from_ref(&(1..1000)), now))
	}));
	assert!(futures::poll!(waiting.as_mut()).is_pending());
	kio::clock::sleep(GRACE).await;
	waiting.await;
	assert!(tail.read().lost(std::slice::from_ref(&(1..1000)), runtime.now()));
}

/// An already-expired eviction mark does not hide a later mark's deadline in `Settle` or `eviction_expiry`.
#[kio::test]
async fn an_expired_eviction_mark_does_not_mask_a_later_marks_deadline() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::proven());
	let half = GRACE / 2;
	{
		let Ok(mut state) = tail.write() else {
			panic!("tail closed")
		};
		state.account(0..1, runtime.now());
		state.account(1000..1001, runtime.now());
		state.forget_span(0, runtime.now());
	}
	kio::clock::sleep(half).await;
	let second_mark = runtime.now();
	{
		let Ok(mut state) = tail.write() else {
			panic!("tail closed")
		};
		state.forget_span(1000, second_mark);
	}

	let mut settle = Settle::new(&runtime, tail.consume());
	let mut waiting = std::pin::pin!(kio::wait(|waiter| {
		settle.poll(waiter, |tail, now| tail.lost(std::slice::from_ref(&(1001..2000)), now))
	}));
	assert!(futures::poll!(waiting.as_mut()).is_pending());

	// First mark expires; second mark has `half` left and must still arm a deadline.
	kio::clock::sleep(half).await;
	assert!(futures::poll!(waiting.as_mut()).is_pending());
	assert_eq!(
		tail.read().eviction_expiry(1..2000, runtime.now()),
		second_mark.checked_add(GRACE)
	);

	kio::clock::sleep(half).await;
	waiting.await;
	assert!(tail.read().lost(std::slice::from_ref(&(1001..2000)), runtime.now()));
}

/// Overflowing `evicted` past `MAX_RUNS` forgets through the overflowed span, not only `key + 1`.
#[test]
fn eviction_overflow_forgets_the_full_timed_span() {
	let now = Instant::ZERO;
	let mut tail = Tail::proven();
	let cap = crate::ledger::MAX_RUNS as u64;
	for i in 0..=cap {
		let key = i * 1000;
		tail.account(key..key + 1, now);
		tail.forget_span(key, now);
	}
	assert!(tail.lost(std::slice::from_ref(&(500..600)), now));
}

/// A stream that outlives the grace still reaches `complete` once it finishes.
#[kio::test]
async fn completion_is_judged_after_the_grace() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::default());
	let reading = Reading::open(&tail, Some(0), runtime.now());
	let mut settle = Settle::new(&runtime, tail.consume());
	kio::clock::sleep(GRACE * 2).await;

	drop(reading);
	let mut complete = false;
	kio::wait(|waiter| {
		settle.poll(waiter, |tail, _| {
			complete = tail.streams() == 1;
			complete
		})
	})
	.await;
	assert!(complete);
}

/// A stream parked on another one does not hold the end open.
#[kio::test]
async fn a_parked_stream_does_not_hold_the_end() {
	let runtime = crate::clock::sim();
	let tail = kio::Producer::new(Tail::default());
	let mut reading = Reading::open(&tail, None, runtime.now());
	reading.park();
	let mut settle = Settle::new(&runtime, tail.consume());
	kio::wait(|waiter| settle.poll(waiter, |tail, _| tail.streams() == 1)).await;

	reading.resume();
	assert_eq!(tail.read().active, 1);
	drop(reading);
	assert_eq!(tail.read().active, 0);
}

/// A publisher's alternating single-group drops, all within the grace, bill the pool, and
/// the oldest gaps fold once it is short of room.
#[kio::test]
async fn drops_are_billed_and_fold_under_pressure() {
	const DROPS: u64 = 1000;
	let runtime = crate::clock::sim();
	let capacity = 64 * RUN_OVERHEAD;
	let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity));
	let broadcast = crate::broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let track = track::Producer::new(std::sync::Arc::new(broadcast), "test", track::Info::timed());
	let base = pool.used();

	let mut tail = Tail::default();
	tail.follow(&track, Duration::MAX);
	assert_eq!(
		tail.ledger.grace(),
		crate::ledger::GRACE,
		"an unbounded budget still ages a gap out"
	);
	let now = runtime.now();
	for drop in 0..DROPS {
		tail.account(2 * drop..2 * drop + 1, now);
	}
	assert!(tail.ledger.len() < DROPS as usize, "the oldest gaps folded");
	assert!(
		pool.used() <= base + capacity + 2 * RUN_OVERHEAD,
		"the ledger stayed within the pool: {}",
		pool.used()
	);
	assert_eq!(
		pool.used(),
		base + (tail.ledger.len() - 1) as u64 * RUN_OVERHEAD,
		"what is left is billed"
	);

	drop(tail);
	assert_eq!(pool.used(), base, "the bill went with the tail");
}

/// Without pressure nothing folds early: the pool bills the gaps and keeps them.
#[kio::test]
async fn drops_are_kept_while_the_pool_has_room() {
	let runtime = crate::clock::sim();
	let pool = cache::Pool::unbounded();
	let broadcast = crate::broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let track = track::Producer::new(std::sync::Arc::new(broadcast), "test", track::Info::timed());
	let base = pool.used();

	let mut tail = Tail::default();
	tail.follow(&track, Duration::MAX);
	for drop in 0..100 {
		tail.account(2 * drop..2 * drop + 1, runtime.now());
	}
	assert_eq!(tail.ledger.len(), 100);
	assert_eq!(pool.used(), base + 99 * RUN_OVERHEAD);
}

/// A fill's tail bills no copy, so a publisher naming range after range beside the group it was
/// asked for leaves nothing behind.
#[test]
fn a_fill_accounts_for_its_own_group_alone() {
	let mut tail = Tail::proven_at(10);
	for key in (0..200).filter(|key| key % 2 == 1) {
		tail.account(key..key + 1, Instant::ZERO);
	}
	assert_eq!(tail.ledger.len(), 0);
	assert!(!tail.covers(10..11));

	tail.account(0..50, Instant::ZERO);
	assert_eq!(tail.ledger.len(), 1);
	assert!(tail.covers(10..11));
}
