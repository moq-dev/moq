use super::super::{Servable, Subscription};
use super::*;
use crate::Error;
use crate::frame::Frame;

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct Flag(AtomicBool);
impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

/// A refusal starts a deferred grace after the judge returned: either no handler
/// could take the fill, or one refused it later. Both must arm the gap's own deadline.
#[test]
fn a_refused_fill_wakes_at_the_live_gaps_deadline() {
	for handled in [false, true] {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast.create_track("grace", crate::track::Info::default()).unwrap();
		let pool = &broadcast.info().pool;
		let opened = track.consume().now();
		let noop = kio::Waiter::noop();
		pool.poll(opened, &noop);
		let budget = Duration::from_secs(1);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		track.received();
		for key in [0, 2] {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		let requests = handled.then(|| track.requests());
		let state = track.state.consume();
		let fills = state.read().data.fills.clone();
		let mut misses = Misses::default();
		let mut given_up = Vec::new();
		misses.ask(
			&state,
			&fills,
			&RangeSet::from_iter(std::iter::once(1..2)),
			&Asking {
				priority: 0,
				order: Order::Ascending,
				max_age: std::time::Duration::MAX,
			},
			&mut given_up,
		);
		let flag = Arc::new(Flag::default());
		let waiter = kio::Waiter::new(flag.clone().into());
		misses.resolve(&state, &mut given_up, &waiter);
		if let Some(requests) = requests {
			pool.poll(opened.saturating_add(budget / 2), &noop);
			let Poll::Ready(Ok(fill)) = requests.poll_requested_fill_group(&noop) else {
				panic!("the queued fill");
			};
			fill.reject(Error::Stream(crate::StreamError::NotFound));
			misses.resolve(&state, &mut given_up, &waiter);
		}
		assert!(misses.refused.contains(&1));
		assert!(given_up.is_empty(), "the live feed may still deliver the group");
		flag.0.store(false, Ordering::Relaxed);
		let deadline = opened.saturating_add(budget);
		assert_eq!(
			pool.poll(deadline.saturating_sub(Duration::from_micros(1)), &noop),
			Some(deadline)
		);
		assert!(!flag.0.load(Ordering::Relaxed));
		pool.poll(deadline, &noop);
		assert!(
			flag.0.load(Ordering::Relaxed),
			"handled={handled}: the refusal's grace wakes the reader"
		);
	}
}

/// A stale drop adopted as the reader's own verdict rests on the groups the upstream saw
/// under its cap: the reader lowering its cap afterwards no longer reads them, so it asks
/// the run again instead of keeping a verdict it never saw the grounds of.
#[kio::test]
async fn an_adopted_stale_verdict_is_asked_again_once_the_cap_moves() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("adopted", crate::track::Info::default())
		.unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	for key in [4, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.give_up(1..3, Hole::stale(budget).capped(Some(5)));
	let state = track.state.read();
	let drift = |cap: u64| Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable { end: Some(cap) }),
	};
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	misses.judge(
		&state,
		(0, 0, Some(5)),
		None,
		None,
		None,
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift(5),
		&mut given_up,
		&waiter,
	);
	assert!(misses.given_up.contains(&1) && misses.given_up.contains(&2), "adopted");
	assert!(
		misses.retake(&drift(5)).is_empty(),
		"the cap it was judged within still holds"
	);
	assert!(misses.unanswered(&state, 1..3, &drift(5)).is_empty());

	// Lowered to 4, the reader never sees what lies at 4, which the upstream's verdict
	// may rest on.
	let run: RangeSet<u64> = std::iter::once(1..3).collect();
	assert_eq!(misses.unanswered(&state, 1..3, &drift(4)), run);
	assert_eq!(misses.retake(&drift(4)), run);
	assert!(misses.stale.is_empty() && misses.adopted_under.is_none());
}

/// A budget that varies by group is held to its widest over the verdict's run: a wider range
/// elsewhere leaves an adopted verdict standing, and one over any of it asks it again.
#[kio::test]
async fn an_adopted_stale_verdict_stands_while_no_group_of_it_gets_a_wider_budget() {
	use super::super::super::subscription::{Unheld, Window};
	use crate::track::{Range, Start};

	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("varied", crate::track::Info::default()).unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	for key in [4, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.give_up(1..3, Hole::stale(budget).capped(Some(5)));
	let state = track.state.read();
	let drift = |budget: Budget| Drift {
		asked: budget.clone(),
		budget,
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable { end: Some(5) }),
	};
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let uniform = drift(Budget::uniform(budget));
	misses.judge(
		&state,
		(0, 0, Some(5)),
		None,
		None,
		None,
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&uniform,
		&mut given_up,
		&waiter,
	);
	assert!(misses.given_up.contains(&1) && misses.given_up.contains(&2), "adopted");

	// A second join twice as wide raises the widest budget past the verdict's.
	let join = |max| {
		Range::from(Start::Live {
			min: None,
			max: Some(max),
		})
	};
	let mut varied = |at| {
		let ranges = [(0, join(budget)), (1, join(budget * 2))];
		let placed = |key| Some(if key == 0 { 1 } else { at });
		let varied = Window::keyed_placed(ranges, placed, false, None, &Unheld).budget();
		assert!(!varied.is_uniform() && varied.at(1) == budget && varied.widest() == budget * 2);
		let varied = drift(varied);
		let left = misses.unanswered(&state, 1..3, &varied);
		(left, misses.retake(&varied))
	};
	assert_eq!(varied(4), Default::default(), "past the run");
	let wider: RangeSet<u64> = std::iter::once(2..3).collect();
	assert_eq!(varied(2), (wider.clone(), wider), "over group 2");
}

#[kio::test]
async fn a_recreated_accounted_group_clears_its_earlier_fill_refusal() {
	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("recreated", crate::track::Info::default())
		.unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
	// may answer.
	for key in [4, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.start_at(3).unwrap();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	let fills = state.data.fills.clone();
	drop(state);
	misses.ask(
		&track.state.consume(),
		&fills,
		&asks,
		&Asking {
			priority: 0,
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		},
		&mut given_up,
	);
	assert!(
		misses.refused.contains(&2),
		"a missing fill is refused while the live gap stays open"
	);

	// An arrival and cut happen while the cursor is idle. The drop suppresses asking
	// again, and reclaiming the cut removes the cached incarnation before the probe.
	track
		.create_empty(crate::group::Info { start: 2 })
		.unwrap()
		.handle()
		.abort(Error::Stream(crate::StreamError::Cancel))
		.unwrap();
	track.drop_groups(2..3);
	track.modify().unwrap().uncache(2);
	let state = track.state.read();
	assert!(state.data.drops.map.contains_key(&2));
	assert!(!state.data.lookup.contains_key(&2));
	misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|_| panic!("the edge has not moved"),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	assert!(misses.given_up.contains(&2), "the drop is the verdict now");
	assert!(!misses.refused.contains(&2), "and replaces the refusal");
	let revision = state.data.production.arrivals.changes().revision();
	drop(state);
	track
		.create_empty(crate::group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	let state = track.state.read();
	assert!(state.data.drops.map.is_empty(), "recreation removed the last drop run");
	assert!(state.data.production.arrivals.covers(2..3));
	assert!(
		state.data.production.arrivals.changes().revision() > revision,
		"the real incarnation invalidates its current run"
	);
	misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|_| panic!("recreation extends no span"),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	assert!(
		!misses.refused.contains(&2),
		"the live cached incarnation is no longer refused"
	);
	assert!(given_up.is_empty(), "a live recreation is never given up");
}

/// A group the reader finds cached before it hears its own fill answered it is still
/// acknowledged, so the fill goes on to its next group.
#[test]
#[cfg(feature = "async")]
fn an_answer_found_cached_first_still_paces_its_fill() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("early", crate::track::Info::default()).unwrap();
	let requests = track.requests();
	let state = track.state.consume();
	let fills = state.read().data.fills.clone();
	let noop = kio::Waiter::noop();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	misses.ask(
		&state,
		&fills,
		&RangeSet::from_iter(std::iter::once(4..6)),
		&Asking {
			priority: 0,
			order: Order::Ascending,
			max_age: Duration::MAX,
		},
		&mut given_up,
	);
	misses.resolve(&state, &mut given_up, &noop);
	let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&noop) else {
		panic!("the queued fill");
	};
	fill.accept(5, None).unwrap().unwrap().finish().unwrap();
	assert!(fill.poll_paced(&noop).is_pending(), "no reader saw it yet");
	misses.refill(5);
	misses.resolve(&state, &mut given_up, &noop);
	misses.pick_up();
	assert!(fill.poll_paced(&noop).is_ready(), "the reader saw it");
	misses.assert_agreement();
}

#[kio::test]
async fn releasing_both_pieces_of_a_split_join_drops_it_once() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("split", crate::track::Info::default()).unwrap();
	let fills = track.state.read().data.fills.clone();
	fills.lock().add_handler();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	misses.ask(
		&track.state.consume(),
		&fills,
		&RangeSet::from_iter(std::iter::once(0..3)),
		&Asking {
			priority: 0,
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		},
		&mut given_up,
	);
	assert_eq!(misses.joins.len(), 1, "one fill covers the whole run");

	// Refusing the middle group splits the join's holder in two.
	misses.release(&RangeSet::from_iter(std::iter::once(1..2)));
	assert_eq!(misses.joins.len(), 1);
	misses.release(&RangeSet::from_iter([0..1, 2..3]));
	assert!(misses.joins.is_empty(), "the join goes with its last piece");
	assert!(misses.holders.is_empty());
}

#[kio::test]
async fn an_aborted_live_group_is_asked_again_after_a_fill_refusal() {
	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("aborted", crate::track::Info::default())
		.unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
	// may answer.
	for key in [4, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.start_at(3).unwrap();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	let fills = state.data.fills.clone();
	drop(state);
	misses.ask(
		&track.state.consume(),
		&fills,
		&asks,
		&Asking {
			priority: 0,
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		},
		&mut given_up,
	);
	assert!(misses.refused.contains(&2));

	// The live feed delivers group 2 but aborts it: an abort is retryable, so like an
	// evicted group it is lost rather than refused, and the reader asks for it again.
	track
		.create_empty(crate::group::Info { start: 2 })
		.unwrap()
		.handle()
		.abort(Error::Stream(crate::StreamError::Cancel))
		.unwrap();
	let state = track.state.read();
	assert!(!state.data.lookup.contains_key(&2), "the track reclaims it at once");
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|_| panic!("the edge has not moved"),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	assert!(asks.contains(&2), "an aborted group is asked again");
	assert!(given_up.is_empty(), "an abort is no verdict");
}

/// A group a fill refused that then arrives live and is evicted before the reader takes
/// it was delivered, not passed over: the reader asks for it again rather than giving it
/// up as never sent.
#[kio::test]
async fn a_refused_group_evicted_after_it_arrived_is_asked_again() {
	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("evicted", crate::track::Info::default())
		.unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	// Newest first, so the publisher skips nothing below it: group 2 is a live gap a fill
	// may answer.
	for key in [4, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.start_at(3).unwrap();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	let fills = state.data.fills.clone();
	drop(state);
	let asking = Asking {
		priority: 0,
		order: Order::Ascending,
		max_age: std::time::Duration::MAX,
	};
	misses.ask(&track.state.consume(), &fills, &asks, &asking, &mut given_up);
	assert!(misses.refused.contains(&2));

	// Group 2 arrives whole and the pool evicts it before this reader judges again.
	track
		.create_empty(crate::group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();
	track.modify().unwrap().evict_for_debt(2);
	let state = track.state.read();
	assert!(!state.data.lookup.contains_key(&2));
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|_| panic!("the edge has not moved"),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	assert!(given_up.is_empty(), "a delivered group is never given up as unsent");
	assert!(asks.contains(&2), "the evicted group is asked again");
	assert!(!misses.refused.contains(&2), "its arrival lifted the refusal");
}

/// An eviction remains retryable while another subscription's start is pending. The feed may
/// never report that group again, so the pending-start filter must leave it in the ask.
#[kio::test]
#[cfg(feature = "async")]
async fn an_evicted_group_is_asked_again_while_the_feed_start_is_pending() {
	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("pending-evicted", crate::track::Info::default())
		.unwrap();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	for key in [4, 1, 0] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	track.request_start(None).unwrap();
	track
		.create_empty(crate::group::Info { start: 2 })
		.unwrap()
		.finish()
		.unwrap();

	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: None,
	};
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let noop = kio::Waiter::noop();
	misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		Some(Bound { end: 3, fetch: true }),
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&noop,
	);
	drop(state);
	track.set_fed(crate::track::Fed::Groups(std::iter::once(0..3).collect()));
	track.modify().unwrap().evict_for_debt(2);
	let state = track.state.read();
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		Some(Bound { end: 3, fetch: true }),
		|span| [span].into_iter().collect(),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&noop,
	);
	assert!(
		asks.contains(&2),
		"the evicted group remains retryable during a pending start"
	);
	assert!(!asks.contains(&1), "a group covered by the pending feed is not asked");
}

/// Groups past the track's max age are named by what the ranges covering them asked: no limit for
/// history, so a wire names a drop, and a live join's own max beside it. Settling, dropping, and
/// taking back parts of the run then keeps every verdict within what was given up.
#[kio::test]
async fn a_run_past_the_max_age_is_named_and_taken_back_in_parts() {
	use super::super::super::subscription::{Unheld, Window};
	use super::super::expiry::Stale;
	use crate::track::{Range, Start};

	let track = crate::broadcast::Info::default()
		.produce()
		.create_track("parts", crate::track::Info::default())
		.unwrap();
	let edge = track.state.read().drift_edge(&Servable::ALL);
	let (bound, max) = (Duration::from_secs(1), Duration::from_secs(5));
	let history = Range {
		end: Some(2),
		..Range::from(Start::Time(0))
	};
	let ranges = [(0, history), (1, Range::from(Start::live(Some(max))))];
	let asked = Window::keyed_placed(ranges, |_| Some(0), false, None, &Unheld).budget();
	let drift = |asked: Budget, bound| Drift {
		budget: asked.clone().clamped(bound),
		naming: bound.map(|_| asked.clone()),
		asked,
		bound,
		edge: edge.clone(),
		judged: Some(Servable::ALL),
	};
	let expired = drift(asked.clone(), Some(bound));
	assert_eq!(expired.named_for(1, Stale::MaxAge), Duration::MAX);
	assert_eq!(expired.named_for(3, Stale::MaxAge), max);
	let narrow = drift(Budget::uniform(bound / 2), Some(bound));
	assert_eq!(narrow.named_for(3, Stale::Budget), bound / 2);
	assert_eq!(
		narrow.named_for(3, Stale::MaxAge),
		bound,
		"no wider budget overturns it"
	);

	let runs = |set: &RangeSet<u64>| set.iter().cloned().collect::<Vec<_>>();
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	misses.give_up_stale(0..6, bound, &expired, &mut given_up);
	assert_eq!(given_up, [(0..3, Hole::stale(Duration::MAX)), (3..6, Hole::stale(max))]);
	misses.give_up_skipped(1..2, &mut given_up);
	misses.give_up(4..5, &mut given_up);
	assert_eq!(misses.stale_runs().cloned().collect::<Vec<_>>(), [0..1, 2..4, 5..6]);
	#[cfg(debug_assertions)]
	misses.assert_agreement();

	assert!(misses.retake(&expired).is_empty(), "nothing passes the track's max age");
	// Without that bound the stale parts are owed again, and the final ones stand.
	let reopened = misses.retake(&drift(asked, None));
	assert_eq!(runs(&reopened), [0..1, 2..4, 5..6]);
	for run in reopened {
		misses.reopen(run);
	}
	assert_eq!(runs(misses.given_up()), [1..2, 4..5]);
	#[cfg(debug_assertions)]
	misses.assert_agreement();
}

/// A peer repeating a drop of the same run costs one entry, not one per message, and a
/// wider repeat records what it adds.
#[test]
fn a_repeated_drop_costs_one_entry() {
	let start = crate::clock::Instant::ZERO;
	let mut lost = Lost::default();
	for _ in 0..100 {
		lost.dropped(0..1, start);
	}
	assert_eq!(lost.len(), 1);
	lost.dropped(0..2, start.saturating_add(Duration::from_millis(1)));
	assert_eq!(lost.len(), 2);
	assert!(lost.holds(0..=1));
}

/// What the pool evicted, and what the feed's subscription dropped, is kept a grace, so a
/// flood of them holds only those of the last grace, and a key cached again is no longer
/// lost.
#[test]
fn lost_groups_are_kept_a_grace() {
	let grace = Duration::from_millis(500);
	let start = crate::clock::Instant::ZERO;
	let mut lost = Lost::default();
	lost.evicted(1, start, 1);
	lost.evicted(2, start.saturating_add(Duration::from_millis(100)), 1);
	lost.dropped(5..8, start.saturating_add(Duration::from_millis(150)));
	lost.evicted(3, start.saturating_add(Duration::from_millis(200)), 1);
	lost.cached(3);
	lost.cached(6);
	let at = start.saturating_add(Duration::from_millis(550));
	assert_eq!(
		lost.within(0..10, at, grace).iter().cloned().collect::<Vec<_>>(),
		vec![2..3, 5..6, 7..8],
		"1 aged out, 3 and 6 cached again"
	);
	assert!(lost.holds(7..=9) && !lost.holds(8..=9));
	lost.expire(at, grace);
	assert_eq!(
		lost.len(),
		3,
		"the entries still within the grace and the re-cached one wait"
	);
	lost.expire(start.saturating_add(Duration::from_millis(700)), grace);
	assert_eq!(lost.len(), 0);
	assert!(lost.keys.is_empty() && lost.dropped.is_empty());
}

/// Whatever changes the runs the feed dropped for itself moves their revision, which is all a
/// reader awaiting groups looks at, and what leaves them alone does not.
#[test]
fn only_a_change_to_the_dropped_runs_moves_their_revision() {
	let start = crate::clock::Instant::ZERO;
	let grace = Duration::from_millis(500);
	let later = start.saturating_add(grace / 2);
	let mut lost = Lost::default();
	let mut check = |name: &str, change: &dyn Fn(&mut Lost), changes: bool| {
		let (runs, revision) = (lost.dropped.clone(), lost.revision);
		change(&mut lost);
		assert_eq!(lost.dropped != runs, changes, "{name}");
		assert_eq!(lost.revision != revision, changes, "{name}");
	};
	check("a drop", &|lost| lost.dropped(1..6, start), true);
	check("the same drop", &|lost| lost.dropped(1..6, later), false);
	check("an eviction", &|lost| lost.evicted(9, later, 1), false);
	check("another group cached", &|lost| lost.cached(9), false);
	check("a dropped group cached", &|lost| lost.cached(2), true);
	check("the track's end", &|lost| lost.forget_dropped_from(5), true);
	check("a second drop", &|lost| lost.dropped(7..8, later), true);
	check("nothing past the grace", &|lost| lost.expire(later, grace), false);
	check(
		"the first past it",
		&|lost| lost.expire(start.saturating_add(grace), grace),
		true,
	);
	check("the oldest, an eviction", &|lost| assert!(lost.forget_oldest()), false);
	check("the oldest, a drop", &|lost| assert!(lost.forget_oldest()), true);
	check("a third drop", &|lost| lost.dropped(3..4, later), true);
	check("a new subscription", &|lost| lost.forget_dropped(), true);
}

#[kio::test]
async fn unchanged_probes_and_late_arrivals_keep_other_gap_deadlines() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("sparse", crate::track::Info::default()).unwrap();
	// A received copy, whose live gaps are filled or waited for, not skipped.
	track.received();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	for key in [0, 2, 4] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				|span| [span].into_iter().collect(),
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![1..2, 3..4]);
	let deadline = misses.deferred.deadline();
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				|_| panic!("an unchanged probe rebuilds no span"),
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	drop(state);
	track
		.create_empty(crate::group::Info { start: 1 })
		.unwrap()
		.finish()
		.unwrap();
	let state = track.state.read();
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				|_| panic!("a late arrival extends no span"),
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![3..4]);
	assert_eq!(misses.deferred.deadline(), deadline);
	drop(state);
	broadcast.info().pool.step(budget);
	let state = track.state.read();
	let asks = misses.judge(
		&state,
		(0, 0, None),
		None,
		None,
		None,
		|_| panic!("a due gap extends no span"),
		&Delivered::default(),
		&RangeSet::new(),
		&drift,
		&mut given_up,
		&waiter,
	);
	assert!(asks.is_empty(), "the successor has aged past this reader's budget too");
	assert_eq!(
		given_up,
		vec![(3..4, Hole::stale(drift.budget.widest()))],
		"judged stale under the reader's budget"
	);
	assert!(misses.deferred.runs.is_empty());
}

/// A grace change with nothing deferred has no deadline to move, so an unchanged probe
/// skips it; the next gap is still timed by the new grace.
#[kio::test]
async fn a_grace_change_with_nothing_deferred_times_the_next_gap() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track("grace", crate::track::Info::default().with_max_age(None))
		.unwrap();
	// A received copy, whose live gaps are filled or waited for, not skipped.
	track.received();
	let budget = Duration::from_secs(5);
	let _reader = track.subscribe(Subscription::default().with_max(budget));
	for key in 0..3 {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	let mut misses = Misses::default();
	let mut given_up = Vec::new();
	let waiter = kio::Waiter::noop();
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(budget),
		budget: Budget::uniform(budget),
		naming: None,
		bound: None,
		edge: state.drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let full = |span| [span].into_iter().collect();
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				full,
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	assert!(misses.deferred.runs.is_empty(), "a contiguous feed defers nothing");
	drop(state);

	let wider = Duration::from_secs(20);
	let _wide = track.subscribe(Subscription::default().with_max(wider));
	let state = track.state.read();
	assert_eq!(state.arrival_grace(), wider);
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				|_| panic!("nothing deferred: the new grace waits for a change"),
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	drop(state);

	track
		.create_empty(crate::group::Info { start: 4 })
		.unwrap()
		.finish()
		.unwrap();
	let state = track.state.read();
	let opened = state.cache.pool().now_wall();
	assert!(
		misses
			.judge(
				&state,
				(0, 0, None),
				None,
				None,
				None,
				full,
				&Delivered::default(),
				&RangeSet::new(),
				&drift,
				&mut given_up,
				&waiter
			)
			.is_empty()
	);
	assert_eq!(misses.deferred.overlapping(0..5).collect::<Vec<_>>(), vec![3..4]);
	assert_eq!(
		misses.deferred.deadline(),
		Some(opened.saturating_add(wider)),
		"timed by the new grace"
	);
}

#[test]
fn adopting_a_prefix_rejudges_a_parked_fill() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"expiry",
			crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
		)
		.unwrap();
	let frame = |ms| Frame::new(crate::Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new());
	let mut prefix = crate::group::Info { start: 10 }.produce();
	prefix.write_frame(frame(10)).unwrap();
	let head = prefix.consume().handoff().head().unwrap();
	let mut successor = track.create_empty(crate::group::Info { start: 10 }).unwrap();
	successor.start_at(1).unwrap();
	successor.write_frame(frame(100)).unwrap();
	let mut edge = track.create_empty(crate::group::Info { start: 120 }).unwrap();
	edge.write_frame(frame(120)).unwrap();
	let drift = Drift {
		asked: Budget::uniform(Duration::from_millis(50)),
		budget: Budget::uniform(Duration::from_millis(50)),
		naming: None,
		bound: None,
		edge: track.state.read().drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let mut misses = Misses::default();
	misses.wanted.insert(1..2);
	let mut given_up = Vec::new();
	let state = track.state.consume();
	let waiter = kio::Waiter::noop();
	misses.expire(&state, &drift, &mut given_up, &waiter);
	assert!(given_up.is_empty());
	successor.handle().adopt_head(&head);
	misses.expire(&state, &drift, &mut given_up, &waiter);
	assert_eq!(given_up.first().map(|(run, _)| run.clone()), Some(1..2));
}

/// A departed stamp bounds only wanted keys below it, even when the preceding
/// departure is empty.
#[test]
fn a_departed_stamp_splits_the_wanted_keys() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"expire",
			crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
		)
		.unwrap();
	let frame = |ms| Frame::new(crate::Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new());
	let mut groups = Vec::new();
	for (key, stamps) in [(500, &[][..]), (900, &[900][..]), (2000, &[2000, 3000][..])] {
		let mut group = track.create_empty(crate::group::Info { start: key }).unwrap();
		for &ms in stamps {
			group.write_frame(frame(ms)).unwrap();
		}
		match stamps.is_empty() {
			true => drop(group.finish().unwrap()),
			false => groups.push(group),
		}
	}
	// 900 leaves after the empty 500. Each bounds a different clock.
	for key in [500, 900] {
		track.modify().unwrap().evict_group(key, crate::group::Abort::Evicted);
	}
	let servable = Servable::ALL;
	let state = track.state.read();
	let drift = Drift {
		asked: Budget::uniform(Duration::from_millis(1500)),
		budget: Budget::uniform(Duration::from_millis(1500)),
		naming: None,
		bound: None,
		edge: state.drift_edge(&servable),
		judged: Some(Servable::ALL),
	};
	let mut misses = Misses::default();
	misses.wanted.insert(300..301);
	misses.wanted.insert(1500..1501);
	let (stale, _) = misses.expired(&state, &drift, &kio::Waiter::noop(), &mut Fresh::default());
	assert!(stale.contains(&300), "900 bounds 300 past the empty 500");
	// 2000 bounds 1500 at 1 s behind the edge, inside the budget.
	assert!(!stale.contains(&1500), "1500 is fresh: {stale:?}");
	// Each wanted key judged alone agrees.
	for key in [300, 1500] {
		let alone = state.poll_drifted_wall(key, &servable, drift.budget.at(key), None, &kio::Waiter::noop(), |_| {});
		assert_eq!(stale.contains(&key), alone, "{key} judged alone");
	}
}

/// Each wanted key judged alone under its own budget, or arrived when the live feed cached it.
fn each(misses: &Misses, state: &TrackState, drift: &Drift) -> (RangeSet<u64>, RangeSet<u64>) {
	let waiter = kio::Waiter::noop();
	let (mut stale, mut arrived) = (RangeSet::new(), RangeSet::new());
	for key in misses.wanted.iter().flat_map(|run| run.clone()) {
		let walked = (state.data.lookup.get(&key)).is_some_and(|slot| slot.is_walked());
		if walked {
			arrived.insert(key..key + 1);
		} else if state.poll_drifted_wall(key, &drift.edge.servable, drift.budget.at(key), None, &waiter, |_| {}) {
			stale.insert(key..key + 1);
		}
	}
	(stale, arrived)
}

/// Replacing the edge and re-parking must not lose an older successor's abort watch.
#[test]
fn a_sparse_fill_wakes_on_old_and_new_aborts() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"abort",
			crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
		)
		.unwrap();
	let publish = |key| {
		let mut group = track.create_empty(crate::group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(key).unwrap(),
				bytes::Bytes::new(),
			))
			.unwrap();
		group
	};
	let mut misses = Misses::default();
	let mut groups = Vec::new();
	for key in (2..=64).step_by(2) {
		groups.push(publish(key));
		misses.wanted.insert(key - 1..key);
	}
	let drift = Drift {
		asked: Budget::uniform(Duration::MAX),
		budget: Budget::uniform(Duration::MAX),
		naming: None,
		bound: None,
		edge: track.state.read().drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let flag = Arc::new(Flag::default());
	let waiter = kio::Waiter::new(flag.clone().into());
	let state = track.state.consume();
	let mut given_up = Vec::new();
	misses.expire(&state, &drift, &mut given_up, &waiter);
	let edge = publish(66);
	for group in [groups.remove(0), edge] {
		misses.expire(&state, &drift, &mut given_up, &waiter);
		flag.0.store(false, Ordering::Relaxed);
		group.abort();
		assert!(flag.0.load(Ordering::Relaxed));
	}
	misses.unwant(0..60);
	let fresh = &misses.expiry.as_ref().unwrap().fresh;
	assert!(fresh.stretches.keys().all(|key| *key >= 60));
}

/// Two fill answers can clip the same stretch before the scan runs again.
#[test]
fn a_clipped_gap_expires_across_an_empty_group() {
	for clip in [false, true] {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track(
				"clip",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		let frame = |ms| Frame::new(crate::Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new());
		let empty = track.create_empty(crate::group::Info { start: 6 }).unwrap();
		empty.finish().unwrap();
		let mut edge = track.create_empty(crate::group::Info { start: 8 }).unwrap();
		if clip {
			edge.write_frame(frame(8)).unwrap();
		}
		let servable = Servable::ALL;
		let state = track.state.consume();
		let drift = Drift {
			asked: Budget::uniform(Duration::from_millis(100)),
			budget: Budget::uniform(Duration::from_millis(100)),
			naming: None,
			bound: None,
			edge: state.read().drift_edge(&servable),
			judged: Some(Servable::ALL),
		};
		let flag = Arc::new(Flag::default());
		let waiter = kio::Waiter::new(flag.clone().into());
		let mut misses = Misses::default();
		misses.wanted.insert(1..5);
		let mut given_up = Vec::new();
		misses.expire(&state, &drift, &mut given_up, &waiter);
		if clip {
			misses.unwant(1..2);
			misses.unwant(2..3);
			misses.expire(&state, &drift, &mut given_up, &waiter);
		} else {
			flag.0.store(false, Ordering::Relaxed);
			edge.write_frame(frame(8)).unwrap();
			assert!(flag.0.load(Ordering::Relaxed), "first frame beyond the empty group");
			misses.expire(&state, &drift, &mut given_up, &waiter);
		}
		edge.write_frame(frame(200)).unwrap();
		misses.expire(&state, &drift, &mut given_up, &waiter);
		assert_eq!(
			given_up.first().map(|(run, _)| run.clone()),
			Some(if clip { 3..5 } else { 1..5 })
		);
	}
}

/// A late first frame can replace the stamped successor of a parked gap.
#[test]
fn a_first_frame_under_a_fresh_stretch_judges_it_again() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"expire",
			crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
		)
		.unwrap();
	let frame = |ms| Frame::new(crate::Timestamp::from_millis(ms).unwrap(), bytes::Bytes::new());
	// Key 1's arrival holds no frame yet, so the group past it is its successor.
	let mut arrival = track.create_empty(crate::group::Info { start: 2 }).unwrap();
	let mut successor = track.create_empty(crate::group::Info { start: 6 }).unwrap();
	successor.write_frame(frame(120)).unwrap();
	let mut edge = track.create_empty(crate::group::Info { start: 10 }).unwrap();
	edge.write_frame(frame(250)).unwrap();
	let drift = Drift {
		asked: Budget::uniform(Duration::from_millis(150)),
		budget: Budget::uniform(Duration::from_millis(150)),
		naming: None,
		bound: None,
		edge: track.state.read().drift_edge(&Servable::ALL),
		judged: Some(Servable::ALL),
	};
	let mut misses = Misses::default();
	misses.wanted.insert(1..2);
	let flag = Arc::new(Flag::default());
	let (state, waiter) = (track.state.consume(), kio::Waiter::new(flag.clone().into()));
	let mut given_up = Vec::new();
	// 130 ms behind the edge.
	misses.expire(&state, &drift, &mut given_up, &waiter);
	assert!(given_up.is_empty(), "{given_up:?}");
	// 210 ms behind it once its arrival starts at 40 ms.
	flag.0.store(false, Ordering::Relaxed);
	arrival.write_frame(frame(40)).unwrap();
	assert!(flag.0.load(Ordering::Relaxed));
	misses.expire(&state, &drift, &mut given_up, &waiter);
	assert_eq!(given_up.first().map(|(run, _)| run.clone()), Some(1..2));
}

/// A sparse feed's hand-out judges again only the stretches it moved, however many gaps a fill
/// still owes, on either clock, and gives up and keeps what judging each key alone would.
#[test]
fn a_hand_out_judges_only_the_stretches_it_moved() {
	const GAPS: u64 = 512;
	for timescale in [None, Some(crate::Timescale::MILLI)] {
		let broadcast = crate::broadcast::Info::default().produce();
		let info = crate::track::Info::default().with_timescale(timescale);
		let track = broadcast.create_track("sparse", info).unwrap();
		let publish = |key: u64| {
			let mut group = track.create_empty(crate::group::Info { start: key }).unwrap();
			let stamp = match timescale {
				Some(_) => crate::Timestamp::from_millis(key).unwrap(),
				None => crate::Timestamp::unscaled(key),
			};
			group.write_frame(Frame::new(stamp, bytes::Bytes::new())).unwrap();
			drop(group.finish().unwrap());
		};
		let mut misses = Misses::default();
		// Every odd key is missing and owed by a fill.
		for gap in 0..GAPS {
			publish(gap * 2);
			misses.wanted.insert(gap * 2 + 1..gap * 2 + 2);
		}
		let drift = Drift {
			asked: Budget::uniform(Duration::from_secs(3600)),
			budget: Budget::uniform(Duration::from_secs(3600)),
			naming: None,
			bound: None,
			edge: track.state.read().drift_edge(&Servable::ALL),
			judged: Some(Servable::ALL),
		};
		let (state, waiter) = (track.state.consume(), kio::Waiter::noop());
		let mut given_up = Vec::new();
		let judged = |misses: &Misses| misses.expiry.as_ref().map_or(0, |expiry| expiry.fresh.judged);
		misses.expire(&state, &drift, &mut given_up, &waiter);
		assert_eq!(judged(&misses), GAPS as usize, "the first scan judges every stretch");
		for round in 0..8 {
			// A new top group opens a gap below it, and the lowest missing group lands late.
			let top = (GAPS + round) * 2;
			publish(top);
			misses.want(top - 1..top);
			publish(round * 2 + 1);
			let expected = {
				let state = track.state.read();
				let (stale, arrived) = each(&misses, &state, &drift);
				let mut remaining = misses.wanted.clone();
				for run in stale.iter().chain(arrived.iter()) {
					remaining.remove(run.clone());
				}
				remaining
			};
			misses.expire(&state, &drift, &mut given_up, &waiter);
			assert!(
				judged(&misses) <= 4,
				"round {round} judged {} stretches",
				judged(&misses)
			);
			assert_eq!(misses.wanted, expected, "round {round}");
			let fresh = &misses.expiry.as_ref().unwrap().fresh;
			assert!(
				fresh.stretches.keys().all(|key| misses.wanted.contains(key)),
				"retained settled gaps"
			);
		}
		assert!(given_up.is_empty(), "{given_up:?}");
	}
}

/// Judging the stretches a fill still owes by their shared successor gives up exactly
/// what judging each key alone would, as groups arrive, start, abort, leave the cache, or
/// are evicted past a departure record in any order, on either clock, against a window of
/// one run or several, under one budget or several.
#[test]
fn expiring_by_successor_matches_each_key_judged_alone() {
	use super::super::super::subscription::{Unheld, Window};
	use crate::Timestamp;
	use crate::track::{Range, Start};

	let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	const KEYS: u64 = 32;
	let at = |millis| Timestamp::from_millis(millis).unwrap();
	let mut judged = 0;
	for round in 0..400 {
		let broadcast = crate::broadcast::Info::default().produce();
		let track = broadcast
			.create_track(
				"expire",
				crate::track::Info::default().with_timescale(crate::Timescale::MILLI),
			)
			.unwrap();
		let mut groups = Vec::new();
		let mut parked = Misses::default();
		let waiter = kio::Waiter::noop();
		let millis = || Duration::from_millis(50 + next(200));
		let budget = match next(2) {
			0 => Budget::uniform(millis()),
			// Two live joins placed anywhere, one maybe unlimited, beside history.
			_ => {
				let join = |max| {
					Range::from(Start::Live {
						min: Some(Duration::from_millis(1 + next(100))),
						max,
					})
				};
				let mut ranges = vec![(0, join(Some(millis()))), (1, join((next(2) == 0).then(millis)))];
				if next(2) == 0 {
					let history = Range {
						start: Start::Oldest,
						end: Some(next(KEYS)),
						..Default::default()
					};
					ranges.push((2, history));
				}
				let placed = [next(KEYS), next(KEYS)];
				let joining = |key: u64| Some(placed[key as usize]);
				Window::keyed_placed(ranges, joining, false, None, &Unheld).budget()
			}
		};
		let servable = Servable {
			end: (next(2) == 0).then(|| KEYS - next(8)),
		};
		let mut misses = Misses::default();
		for _ in 0..1 + next(6) {
			let start = next(KEYS);
			misses.wanted.insert(start..start + 1 + next(6));
		}
		parked.wanted = misses.wanted.clone();
		for step in 0..12 {
			let key = next(KEYS);
			match next(8) {
				0..=2 => {
					if let Ok(mut group) = track.create_empty(crate::group::Info { start: key }) {
						match next(8) {
							// Finished empty: shown, so a departure record with no stamp of its own.
							0 => drop(group.finish().unwrap()),
							1 => groups.push(group),
							_ => {
								group
									.write_frame(Frame::new(at(key * 20), bytes::Bytes::from_static(b"x")))
									.unwrap();
								groups.push(group);
							}
						}
					}
				}
				3 => {
					if let Some(index) = groups.iter().position(|group| group.start == key) {
						let _ = groups
							.swap_remove(index)
							.handle()
							.abort(Error::Stream(crate::StreamError::Cancel));
					}
				}
				4 => {
					let mut state = track.modify().unwrap();
					match next(2) {
						0 => drop(state.uncache(key)),
						// Recorded for the groups below it, as the pool lets a group go.
						_ if state.data.lookup.contains_key(&key) => {
							state.evict_group(key, crate::group::Abort::Evicted);
							// A producer dropping takes the track lock.
							drop(state);
							groups.retain(|group| group.start != key);
						}
						_ => {}
					}
				}
				5 => broadcast.info().pool.step(Duration::from_millis(next(120))),
				6 => {
					if let Some(group) = groups.iter_mut().find(|group| group.start == key) {
						group
							.write_frame(Frame::new(at(key * 20 + 1), bytes::Bytes::new()))
							.unwrap();
					}
				}
				// A fill owes more, inside or between what the parked reader already holds.
				_ => {
					let run = key..key + 1 + next(4);
					misses.wanted.insert(run.clone());
					parked.want(run);
				}
			}
			let state = track.state.read();
			let drift = Drift {
				asked: budget.clone(),
				budget: budget.clone(),
				naming: None,
				bound: None,
				edge: state.drift_edge(&servable),
				judged: None,
			};
			let expected = each(&misses, &state, &drift);
			let found = misses.expired(&state, &drift, &kio::Waiter::noop(), &mut Fresh::default());
			judged += expected.0.iter().count();
			assert_eq!(
				(
					found.0.iter().cloned().collect::<Vec<_>>(),
					found.1.iter().cloned().collect::<Vec<_>>()
				),
				(
					expected.0.iter().cloned().collect::<Vec<_>>(),
					expected.1.iter().cloned().collect::<Vec<_>>()
				),
				"round {round} step {step}: wanted {:?}",
				misses.wanted.iter().collect::<Vec<_>>()
			);
			let (stale, arrived) = each(&parked, &state, &drift);
			drop(state);
			let mut remaining = parked.wanted.clone();
			for run in stale.iter().chain(arrived.iter()) {
				remaining.remove(run.clone());
			}
			let mut given_up = Vec::new();
			parked.expire(&track.state.consume(), &drift, &mut given_up, &waiter);
			assert_eq!(parked.wanted, remaining, "cached scan, round {round} step {step}");
			let reported: RangeSet<u64> = given_up.into_iter().map(|(run, _)| run).collect();
			assert_eq!(reported, stale, "stale verdicts, round {round} step {step}");
		}
	}
	assert!(judged > 100, "only {judged} stale runs judged");
}

/// A window edited from the one before is followed by what the edit moved over, and ends
/// up judging and holding exactly what judging the whole window again would: the second
/// reader below forgets its last window before each move, so it always judges the window
/// whole.
#[kio::test]
async fn a_moved_window_is_judged_as_the_whole_window_would_be() {
	use super::super::super::subscription::Cover;

	let seed = std::cell::Cell::new(0x2545_f491_4f6c_dd1d_u64);
	let next = |bound: u64| {
		let mut x = seed.get();
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		seed.set(x);
		x % bound
	};
	const KEYS: u64 = 40;
	let runs = |count: u64| -> Vec<_> {
		(0..next(count + 1))
			.map(|_| {
				let start = next(KEYS);
				start..=start + next(5)
			})
			.collect()
	};
	let snapshot = |misses: &Misses| {
		let sets = [&misses.wanted, &misses.judged, &misses.refused, &misses.given_up]
			.map(|set| set.iter().cloned().collect::<Vec<_>>());
		let deferred: Vec<_> = misses.deferred.overlapping(0..u64::MAX).collect();
		let filled: Vec<_> = misses.filled.iter().copied().collect();
		(sets, deferred, filled, misses.joins.len())
	};
	let mut asked = 0;
	for round in 0..150 {
		let broadcast = crate::broadcast::Info::default().produce();
		let mut track = broadcast.create_track("moved", crate::track::Info::default()).unwrap();
		let budget = Duration::from_secs(5);
		let _reader = track.subscribe(Subscription::default().with_max(budget));
		// A feed with holes, some of them under where it starts, created newest first so the
		// publisher skips none of them.
		let keys: Vec<_> = (0..KEYS).filter(|_| next(3) > 0).collect();
		for &key in keys.iter().rev() {
			track
				.create_empty(crate::group::Info { start: key })
				.unwrap()
				.finish()
				.unwrap();
		}
		if next(2) == 0 {
			track.start_at(next(KEYS / 2)).unwrap();
		}
		let fills = track.state.read().data.fills.clone();
		fills.lock().add_handler();
		let fixed = runs(6);
		let mut shared = Cover::new(fixed.clone());
		let mut moving: Vec<RangeInclusive<u64>> = Vec::new();
		let cap = (next(3) == 0).then(|| next(KEYS + 4));
		let asking = Asking {
			priority: 0,
			order: Order::Ascending,
			max_age: std::time::Duration::MAX,
		};
		let (mut moved, mut whole) = (Misses::default(), Misses::default());
		let (mut given_moved, mut given_whole) = (Vec::new(), Vec::new());
		for revision in 0..8 {
			let layer = runs(3);
			for run in std::mem::replace(&mut moving, layer.clone()) {
				shared.add(run, -1);
			}
			for run in &layer {
				shared.add(run.clone(), 1);
			}
			let unshared = Cover::new(fixed.iter().chain(&layer).cloned());
			(whole.view, whole.clipped) = (None, None);
			let id = (0, revision, cap);
			for (misses, view, given_up) in [
				(&mut moved, &shared, &mut given_moved),
				(&mut whole, &unshared, &mut given_whole),
			] {
				let target = |span: RangeInclusive<u64>| -> RangeInclusiveSet<u64> {
					let end = cap.map_or(*span.end(), |cap| (*span.end()).min(cap.saturating_sub(1)));
					if cap == Some(0) || *span.start() > end {
						return RangeInclusiveSet::new();
					}
					view.runs(*span.start())
						.take_while(|run| *run.start() <= end)
						.map(|run| *run.start()..=(*run.end()).min(end))
						.collect()
				};
				misses.retain(id, Some(view), || target(0..=u64::MAX - 1));
				let state = track.state.read();
				let drift = Drift {
					asked: Budget::uniform(budget),
					budget: Budget::uniform(budget),
					naming: None,
					bound: None,
					edge: state.drift_edge(&Servable::ALL),
					judged: None,
				};
				let asks = misses.judge(
					&state,
					id,
					Some(view),
					None,
					None,
					target,
					&Delivered::default(),
					&RangeSet::new(),
					&drift,
					given_up,
					&kio::Waiter::noop(),
				);
				drop(state);
				asked += asks.iter().count();
				misses.ask(&track.state.consume(), &fills, &asks, &asking, given_up);
			}
			assert_eq!(
				snapshot(&moved),
				snapshot(&whole),
				"round {round} revision {revision}: {fixed:?} under {moving:?}",
			);
			assert_eq!(given_moved, given_whole, "round {round} revision {revision}");
		}
	}
	assert!(asked > 100, "only {asked} runs asked");
}

/// A reader waiting on many fills looks only at the ones that answered, yet each still
/// wakes it, and wakes the task that read it last: a reader read by another task since
/// parked learns of the answer too. The read resolves through its idle gate, which wakes
/// only the task that parked it last.
#[kio::test]
async fn an_answered_fill_wakes_the_task_that_read_last() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[derive(Default)]
	struct Count(AtomicUsize);
	impl Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::Relaxed);
		}
	}

	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("fills", crate::track::Info::default().with_max_age(None))
		.unwrap();
	let requests = track.requests();
	track.start_at(12).unwrap();
	// Every range starts at a group held, so each knows where it starts without a lookup.
	for key in [0, 3, 6, 9, 12] {
		track
			.create_empty(crate::group::Info { start: key })
			.unwrap()
			.finish()
			.unwrap();
	}
	// Four groups below where the feed starts, 1, 4, 7, and 10, each a fill of its own,
	// and each in a run of the ranges of its own, so the reader asks them all at once.
	let ranges = [0..2, 3..5, 6..8, 9..11].map(crate::track::Range::groups);
	let mut reader = track.subscribe(
		Subscription::default()
			.with_ranges(ranges.into_iter().chain([crate::track::Range::groups(12..)]))
			.with_max(Duration::from_secs(60)),
	);
	let (first, second) = (Arc::new(Count::default()), Arc::new(Count::default()));
	let waiter = |count: &Arc<Count>| kio::Waiter::new(Waker::from(count.clone()));
	let first_waiter = waiter(&first);
	while let Poll::Ready(Ok(Some(_))) = reader.poll_recv_group(&first_waiter) {}
	let second_waiter = waiter(&second);
	assert!(reader.poll_recv_group(&second_waiter).is_pending());
	let super::super::Inner::Plain(cursor) = &reader.inner else {
		unreachable!("a local subscriber reads its own cursor");
	};
	let misses = cursor.misses.as_ref().expect("the reader asked fills");
	assert_eq!(misses.joins.len(), 4, "one join per fill");
	assert!(
		misses.answered.ids.lock().unwrap().is_empty(),
		"every join was looked at once and parked"
	);

	// One fill answers: only its join is looked at again, and the later task wakes.
	let fill = std::future::poll_fn(|cx| requests.poll_requested_fill(&kio::Waiter::new(cx.waker().clone())))
		.await
		.unwrap()
		.expect("a live track");
	let woken = second.0.load(Ordering::Relaxed);
	fill.drop_groups(fill.start().group..fill.end());
	assert!(
		second.0.load(Ordering::Relaxed) > woken,
		"the task that read last wakes"
	);
	let super::super::Inner::Plain(cursor) = &reader.inner else {
		unreachable!("a local subscriber reads its own cursor");
	};
	let answered = cursor.misses.as_ref().unwrap().answered.ids.lock().unwrap().len();
	assert_eq!(answered, 1, "only the join that answered is looked at again");
	let _ = reader.poll_recv_group(&second_waiter);
	let super::super::Inner::Plain(cursor) = &reader.inner else {
		unreachable!("a local subscriber reads its own cursor");
	};
	assert_eq!(
		cursor.misses.as_ref().unwrap().joins.len(),
		3,
		"the answered fill's join is gone"
	);
}

/// A read parked on a fill wakes once it answers, though a drop poll resolved with a
/// waiter of its own after the read parked: the read then sees the fill give up its
/// group and ends with the track.
#[kio::test]
async fn an_answered_fill_wakes_a_read_a_drop_poll_resolved_after() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	#[derive(Default)]
	struct Count(AtomicUsize);
	impl Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::Relaxed);
		}
	}

	let broadcast = crate::broadcast::Info::default().produce();
	let mut track = broadcast
		.create_track("fills", crate::track::Info::default().with_max_age(None))
		.unwrap();
	let requests = track.requests();
	track.start_at(8).unwrap();
	track
		.create_empty(crate::group::Info { start: 8 })
		.unwrap()
		.finish()
		.unwrap();
	let track = track.finish().unwrap();
	// Group 0 lies below where the feed starts: only a fill may deliver it.
	let ranges = [crate::track::Range::groups(0..1), crate::track::Range::groups(8..)];
	let mut reader = track.subscribe(
		Subscription::default()
			.with_ranges(ranges)
			.with_max(Duration::from_secs(60)),
	);
	let (read, drops) = (Arc::new(Count::default()), Arc::new(Count::default()));
	let read_waiter = kio::Waiter::new(Waker::from(read.clone()));
	let drops_waiter = kio::Waiter::new(Waker::from(drops.clone()));
	let mut handed = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = reader.poll_recv_group(&read_waiter) {
		handed.push(group.start);
	}
	assert_eq!(handed, [8]);
	assert!(
		reader.poll_recv_group(&read_waiter).is_pending(),
		"the read waits on the fill for group 0"
	);
	assert!(reader.poll_drop(&drops_waiter).is_pending(), "nothing given up yet");
	assert!(
		reader.poll_drop(&kio::Waiter::noop()).is_pending(),
		"a no-op poll leaves the real registrations in place"
	);

	let fill = std::future::poll_fn(|cx| requests.poll_requested_fill(&kio::Waiter::new(cx.waker().clone())))
		.await
		.unwrap()
		.expect("a live track");
	let (read_woken, drops_woken) = (read.0.load(Ordering::Relaxed), drops.0.load(Ordering::Relaxed));
	fill.drop_groups(fill.start().group..fill.end());
	assert!(read.0.load(Ordering::Relaxed) > read_woken, "the parked read wakes");
	assert!(drops.0.load(Ordering::Relaxed) > drops_woken, "the drop poll wakes");

	// The drop poll takes the answer first, as a publisher forwarding drops may.
	assert!(matches!(reader.poll_drop(&drops_waiter), Poll::Ready((groups, _)) if groups == (0..1)));
	assert!(
		matches!(reader.poll_recv_group(&read_waiter), Poll::Ready(Ok(None))),
		"the read ends once the fill gave up the last group it owed"
	);
}

/// The forget log stays a few entries, and a reader behind its coalesced entries judges a
/// span covering every run it missed, while a current one judges only what is new.
#[test]
fn the_forget_log_coalesces_into_spans_covering_what_a_reader_missed() {
	let mut forgotten = Forgotten::default();
	for run in 0..10u64 {
		forgotten.record(10 * run..10 * run + 1);
	}
	assert_eq!(forgotten.runs.len(), FORGOTTEN_KEPT);
	let (runs, revision) = forgotten.since(0);
	let mut missed = RangeSet::new();
	for run in runs {
		missed.insert(run);
	}
	for run in 0..10u64 {
		assert!(missed.contains(&(10 * run)), "run {run} is judged again");
	}
	assert_eq!(revision, 10);
	let (runs, _) = forgotten.since(9);
	let runs: Vec<_> = runs.collect();
	assert_eq!(runs.len(), 1);
	assert_eq!(runs[0], 90..91);
	assert_eq!(forgotten.since(10).0.count(), 0);
}

#[test]
fn deferred_splits_and_replacements_retire_the_old_age_entries() {
	let mut deferred = Deferred::default();
	let early = crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(1));
	let late = early.saturating_add(Duration::from_secs(1));
	deferred.insert(0..u64::MAX, Some(early));
	deferred.insert(10..20, Some(late));
	deferred.remove(5..25);
	assert_eq!(deferred.ages.len(), 2);
	assert_eq!(
		deferred.due(early).iter().cloned().collect::<Vec<_>>(),
		vec![0..5, 25..u64::MAX]
	);
	assert!(deferred.due(late).is_empty());
	assert!(deferred.runs.is_empty());
}

/// One thing that settles a group a fetch awaits from the feed, or leaves it awaited again.
#[cfg(feature = "async")]
#[derive(Clone, Copy, Debug)]
enum Awaits {
	/// The publisher skipped the group.
	Skip(u64),
	/// The publisher gave the group up.
	Drop(u64),
	/// The subscription feeding the copy dropped the group for itself alone.
	Own(u64),
	/// The subscription's ranges leave the group out.
	Unfeed(u64),
	/// The subscription's ranges cover every group.
	Refeed,
	/// The group arrives.
	Land(u64),
	/// A new subscription may deliver what the last one dropped.
	Supersede,
	/// Every grace passes.
	Pass,
	/// A debt forgets what the feed dropped for itself.
	Forget,
}

/// A fetch parked on what the feed still owes is woken by whatever settles a group, or leaves
/// one awaited again, and then awaits exactly what the track says it should and asks for all
/// that a fetch judging afresh does: every history of three changes, polled only when woken. It
/// may ask for more, since what it asked while the feed left a group out stays asked.
#[kio::test]
#[cfg(feature = "async")]
async fn a_parked_fetch_keeps_up_with_what_it_awaits() {
	use super::super::{Fed, Inner, Range, Start, Subscriber};
	use Awaits::*;

	/// The groups the fetch reads and the feed covers.
	const END: u64 = 4;
	let ops = [
		Skip(1),
		Skip(2),
		Drop(1),
		Drop(2),
		Own(1),
		Own(2),
		Unfeed(1),
		Unfeed(2),
		Refeed,
		Land(1),
		Land(2),
		Supersede,
		Pass,
		Forget,
	];
	let depth = if cfg!(miri) { 1 } else { 3 };

	fn misses(subscriber: &Subscriber) -> &Misses {
		let Inner::Plain(cursor) = &subscriber.inner else {
			panic!("a plain reader");
		};
		cursor.misses.as_ref().expect("the fetch judged its misses")
	}

	for history in 0..ops.len().pow(depth) {
		// Each history polls more than one turn of the simulated clock allows several.
		kio::clock::sim::yield_now().await;
		let history: Vec<Awaits> = (0..depth)
			.map(|at| ops[history / ops.len().pow(at) % ops.len()])
			.collect();
		let info = Arc::new(crate::broadcast::Info::default());
		let mut track = super::super::Producer::new(info.clone(), "awaits", super::super::Info::timed());
		track.received();
		let _requests = track.requests();
		let land = |track: &mut super::super::Producer, key| {
			let Ok(mut group) = track.create_empty(crate::group::Info { start: key }) else {
				return;
			};
			let frame = Frame::new(group.key_time(), bytes::Bytes::from_static(b"x"));
			group.write_frame(frame).unwrap();
			group.finish().unwrap();
		};
		land(&mut track, 0);
		track.report_largest(Position::group(END), false);
		track.set_fed(Fed::Groups(std::iter::once(0..END).collect()));
		let subscribe = |track: &super::super::Producer| {
			track.subscribe(Subscription {
				session: true,
				placed: [(0, 0)].into(),
				..Subscription::default().with_ranges([Range {
					start: Start::Time(0),
					end: Some(END - 1),
					..Default::default()
				}])
			})
		};
		// Read whatever is cached, then park.
		let park = |fetch: &mut Subscriber| {
			loop {
				let flag = Arc::new(Flag::default());
				match fetch.poll_group(false, &kio::Waiter::new(flag.clone().into())) {
					Poll::Ready(group) => assert!(group.unwrap().is_some(), "group 3 is still owed"),
					Poll::Pending => return flag,
				}
			}
		};
		let awaited = |track: &super::super::Producer| {
			let state = track.state.read();
			let (_, at) = state.bounded_misses(Some(Bound { end: END, fetch: true }));
			state.awaited(&at.span)
		};

		let mut fetch = subscribe(&track);
		let mut flag = park(&mut fetch);
		assert_eq!(*misses(&fetch).awaited, std::iter::once(1..END).collect());
		for op in &history {
			match *op {
				Skip(key) => track.skip_groups(key..key + 1),
				Drop(key) => track.drop_groups(key..key + 1),
				Own(key) => track.drop_received(key..key + 1, Vec::new()),
				Unfeed(key) => track.set_fed(Fed::Groups(RangeSet::from_iter([0..key, key + 1..END]))),
				Refeed => track.set_fed(Fed::Groups(std::iter::once(0..END).collect())),
				Land(key) => land(&mut track, key),
				Supersede => drop(track.supersede_stale()),
				Pass => info.pool.step(crate::ledger::GRACE * 2),
				Forget => track.forget_lost(),
			}
			if flag.0.load(Ordering::Relaxed) {
				flag = park(&mut fetch);
			}
			assert_eq!(*misses(&fetch).awaited, awaited(&track), "{history:?} at {op:?}");
		}
		let mut fresh = subscribe(&track);
		park(&mut fresh);
		for run in misses(&fresh).wanted.iter() {
			let unasked = misses(&fetch).wanted.gaps(run).next();
			assert_eq!(unasked, None, "{history:?}");
		}
	}
}
