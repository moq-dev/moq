#![cfg(feature = "async")]

//! Delivery stalls that neither transport failure nor reconnect recovers, and the
//! route-health standby that recovers them, on the same-epoch diamond `P -> O -> M1/M2 -> E`.
//!
//! `E` reads through `M1`, and `M2` is an eligible same-epoch route priced to stand by. With
//! standbys off (the default), these pin what `E` gets: a silent death loses what the idle
//! timeout outlasts, and a payload stall on a live session is never recovered. With them on
//! ([`origin::Config::standby`]), `E` watches `M2` with a metadata subscription and moves the
//! track there once a frame `M2` reported is still missing past the reader's budget.

use super::route_change::{Delivery, link, payload, priced_link, read, settle, timed};
use crate::WithMax as _;
use crate::support::EveryRange;

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::Duration;

use futures::channel::mpsc;
use moq_net::clock::Instant;
use moq_net::{Error, StreamError, Timestamp, Version, origin, track};

const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Frames per one-second group.
const FRAMES: u64 = 10;
const STEP: Duration = Duration::from_millis(100);

/// moq-relay's default QUIC idle timeout: how long a peer that vanished without a
/// close keeps its sessions.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The group `M1` is killed in, after `E` read its first [`KILLED_AT`] frames. Off the
/// group boundary, so no group's age sits exactly on a budget.
const KILLED: u64 = 4;
const KILLED_AT: u64 = 3;

/// The most a handover may add before the track reads again: opening the payload subscription
/// on the new route and its first frame, over these zero-latency links. Measured at one frame
/// interval, the cadence these tests sample arrivals at.
const HANDOVER: Duration = Duration::from_millis(300);

/// A relay of the diamond, keeping a standby when `standby`.
fn relay(hop: u64, standby: bool) -> origin::Producer {
	let mut config = origin::Config::new(NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	config.standby = standby;
	let (producer, driver) = origin::Producer::new(config);
	crate::support::harness::spawn(driver);
	producer
}

/// Collect the frames the reader has delivered so far. A group that fails, such as one cut as
/// too old, just stops contributing frames.
fn drain(rx: &mut mpsc::UnboundedReceiver<Delivery>, into: &mut BTreeMap<(u64, u64), Instant>) {
	while let Ok((_, frame)) = rx.try_recv() {
		let Ok((_, payload)) = frame else { continue };
		let payload = String::from_utf8(payload).unwrap();
		let (group, frame) = payload.split_once('.').unwrap();
		into.entry((group.parse().unwrap(), frame.parse().unwrap()))
			.or_insert_with(kio::clock::now);
	}
}

/// The longest the reader went without a new frame from `since` until `until`, over `arrivals`.
fn longest_gap(arrivals: &BTreeMap<(u64, u64), Instant>, since: Instant, until: Instant) -> Duration {
	let mut times: Vec<Instant> = (arrivals.values().copied())
		.filter(|at| (since..=until).contains(at))
		.collect();
	times.sort();
	times.push(until);
	let mut gap = Duration::ZERO;
	let mut last = since;
	for at in times {
		gap = gap.max(at.saturating_duration_since(last));
		last = at;
	}
	gap
}

/// What a silent kill cost the reader.
#[derive(Debug)]
struct Killed {
	/// The groups after the killed one it did not read in full.
	lost: Vec<u64>,
	/// The longest it went without a new frame after the kill.
	gap: Duration,
}

/// `M1` is killed without a close partway through group [`KILLED`]. `O` notices at
/// the idle timeout, and `E` notices `detect` after the kill and resumes on the cold `M2`,
/// unless its standby on `M2` moved the track first. `M2`'s route reaches `E` after the
/// reader subscribes, or before when `early`.
async fn silent_kill(budget: Duration, detect: Duration, standby: bool, early: bool) -> Killed {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let (p, o, m1, m2, e) = (
		relay(1, false),
		relay(2, false),
		relay(3, false),
		relay(4, false),
		relay(5, standby),
	);
	let broadcast = p.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let p_o = link(version, &p, &o).await;
	let o_m1 = link(version, &o, &m1).await;
	let o_m2 = link(version, &o, &m2).await;
	let m1_e = link(version, &m1, &e).await;
	let early = match early {
		true => {
			let m2_e = priced_link(version, &m2, &e, Some(1_000)).await;
			settle().await;
			Some(m2_e)
		}
		false => None,
	};

	let consumer = e.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	// Oldest first, so what the resume loses is the budget's verdict alone, not what reading
	// the newest first left to age.
	let prefs = track::Subscription::default()
		.with_max(budget)
		.ordered(track::Order::Ascending);
	let mut rx = read(remote.track("video").unwrap().subscribe(prefs).await.unwrap());
	let m2_e = match early {
		Some(m2_e) => m2_e,
		None => priced_link(version, &m2, &e, Some(1_000)).await,
	};
	settle().await;

	let kill = KILLED * FRAMES + KILLED_AT;
	let e_notices = kill + (detect.as_millis() / STEP.as_millis()) as u64;
	let o_notices = kill + (IDLE_TIMEOUT.as_millis() / STEP.as_millis()) as u64;
	// Run three groups past whichever notices last, so the resumed feed settles.
	let groups = e_notices.max(o_notices) / FRAMES + 3;

	let mut seen = BTreeMap::new();
	let mut killed_at = None;
	let mut tick = 0;
	for key in 0..groups {
		// Each group starts at its first frame's time.
		let mut group = crate::support::LazyGroup::append(&track);
		for frame in 0..FRAMES {
			let timestamp = Timestamp::from_millis(tick * STEP.as_millis() as u64).unwrap();
			group.write_frame(timestamp, payload(key, frame)).unwrap();
			kio::clock::sleep(STEP).await;
			drain(&mut rx, &mut seen);
			tick += 1;
			if tick == kill {
				assert!(seen.contains_key(&(KILLED, KILLED_AT - 1)), "read up to the kill");
				killed_at = Some(kio::clock::now());
				for pair in [&o_m1, &m1_e] {
					pair.client_transport.set_latency(Duration::from_secs(3600));
				}
			}
			if tick == o_notices {
				o_m1.server.abort(Error::Stream(StreamError::Cancel));
				o_m1.client.abort(Error::Stream(StreamError::Cancel));
			}
			if tick == e_notices {
				m1_e.server.abort(Error::Stream(StreamError::Cancel));
				m1_e.client.abort(Error::Stream(StreamError::Cancel));
			}
		}
		group.finish().unwrap();
	}
	let written = kio::clock::now();
	settle().await;
	drain(&mut rx, &mut seen);
	drop((broadcast, p_o, o_m2, m2_e));

	// The rest of the killed group is left out: whether `E` keeps reading it depends on
	// whether `O`'s copy went idle before the resume, not on the detection delay.
	let lost = (KILLED + 1..groups)
		.filter(|key| (0..FRAMES).any(|frame| !seen.contains_key(&(*key, frame))))
		.collect();
	Killed {
		lost,
		gap: longest_gap(&seen, killed_at.unwrap(), written),
	}
}

/// A group is stale once its successor arrived a full budget ago, so a resume at
/// `kill + detect` loses every group older than `detect - budget`: a silent kill costs
/// about `detect - budget` of media, and nothing once detection beats the budget. Without a
/// standby, detection is the idle timeout.
#[kio::test]
async fn silent_kill_loses_what_detection_outlasts() {
	let cases = [
		// (budget, detection, groups lost)
		(Duration::from_secs(2), IDLE_TIMEOUT, (5..=11).collect::<Vec<_>>()),
		(Duration::from_secs(4), IDLE_TIMEOUT, (5..=9).collect()),
		(Duration::from_secs(4), Duration::from_secs(6), vec![5]),
		(Duration::from_secs(2), Duration::from_secs(4), vec![5]),
		(Duration::from_secs(2), Duration::from_secs(3), vec![]),
		(Duration::from_secs(2), Duration::from_millis(500), vec![]),
	];
	for (budget, detect, expected) in cases {
		let killed = kio::clock::timeout(TEST_TIMEOUT, silent_kill(budget, detect, false, false))
			.await
			.expect("timed out");
		assert_eq!(killed.lost, expected, "budget {budget:?}, detection {detect:?}");
	}
}

/// When `M1` closes its session to `E` cleanly, `E` moves to `M2` at once, standby or not: it
/// loses nothing and reads on within one handover.
#[kio::test]
async fn a_clean_close_moves_at_once() {
	for standby in [false, true] {
		let killed = kio::clock::timeout(
			TEST_TIMEOUT,
			silent_kill(Duration::from_secs(2), Duration::ZERO, standby, false),
		)
		.await
		.expect("timed out");
		assert_eq!(killed.lost, Vec::<u64>::new(), "standby {standby}");
		assert!(
			killed.gap <= HANDOVER,
			"standby {standby}: the reader went {:?} without a frame",
			killed.gap
		);
	}
}

/// With a standby on `M2`, `E` moves the track once a frame `M2` reported is a budget late,
/// so a silent kill loses nothing however long the session takes to time out, and the reader
/// goes without a frame for the budget plus one handover.
#[kio::test]
async fn a_standby_recovers_a_silent_kill_within_its_budget() {
	for budget in [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)] {
		let killed = kio::clock::timeout(TEST_TIMEOUT, silent_kill(budget, IDLE_TIMEOUT, true, false))
			.await
			.expect("timed out");
		assert_eq!(killed.lost, Vec::<u64>::new(), "budget {budget:?}");
		assert!(
			killed.gap <= budget + HANDOVER,
			"budget {budget:?}: the reader went {:?} without a frame",
			killed.gap
		);
		assert!(
			killed.gap >= budget,
			"budget {budget:?}: moved before the budget ran out"
		);
	}
}

/// A route the relay knew before the track's first reader is watched as well, though the
/// table never changes after the front resolves.
#[kio::test]
async fn a_standby_watches_a_route_known_before_the_reader() {
	let budget = Duration::from_secs(2);
	let killed = kio::clock::timeout(TEST_TIMEOUT, silent_kill(budget, IDLE_TIMEOUT, true, true))
		.await
		.expect("timed out");
	assert_eq!(killed.lost, Vec::<u64>::new());
	assert!(
		killed.gap <= budget + HANDOVER,
		"the reader went {:?} without a frame",
		killed.gap
	);
}

/// How `M1` stops delivering payload to `E` while every session stays up.
#[derive(Clone, Copy, Debug)]
enum Stall {
	/// `O` runs out of stream credit toward `M1`, so `M1`'s copy receives no group.
	Upstream,
	/// `M1`'s group streams toward `E` park on stream credit `E` never grants.
	Downstream,
	/// `M1`'s group headers reach `E`, but no frame behind them does.
	Headers,
	/// `M1`'s group streams toward `E` are held in flight, until a relapse releases them.
	Held,
}

/// What a reader saw over a stall: frames read, why each failed group failed, the
/// largest it reported if that advanced, and whether its subscription ended.
#[derive(Debug, Default)]
struct Observed {
	frames: usize,
	failed: Vec<Error>,
	largest: Option<track::Position>,
	ended: bool,
	/// The frames read, by group and index, and when each arrived.
	arrivals: BTreeMap<(u64, u64), Instant>,
}

impl Observed {
	/// Add what a later [`observe`] saw.
	fn absorb(&mut self, later: Observed) {
		self.frames += later.frames;
		self.failed.extend(later.failed);
		self.largest = later.largest.or(self.largest);
		self.ended |= later.ended;
		self.arrivals.extend(later.arrivals);
	}
}

/// Drain what a reader saw since the last call, and the newest largest it reports.
fn observe(rx: &mut mpsc::UnboundedReceiver<Delivery>, sub: &mut track::Subscriber) -> Observed {
	let mut observed = Observed::default();
	while let Ok(delivery) = rx.try_recv() {
		match delivery {
			(_, Ok((_, payload))) => {
				observed.frames += 1;
				let payload = String::from_utf8(payload).unwrap();
				let (group, frame) = payload.split_once('.').unwrap();
				let key = (group.parse().unwrap(), frame.parse().unwrap());
				observed.arrivals.insert(key, kio::clock::now());
			}
			(u64::MAX, Err(_)) => observed.ended = true,
			(_, Err(err)) => observed.failed.push(err),
		}
	}
	let waiter = kio::Waiter::noop();
	while let std::task::Poll::Ready(Some(largest)) = sub.poll_largest(&waiter) {
		observed.largest = Some(largest);
	}
	observed
}

/// What a reader saw over a stall, from [`payload_stall`].
struct Stalled {
	/// What `E` observed from the stall on, its arrivals stamped as drained each frame interval.
	e: Observed,
	/// What `W` observed over the first stall.
	w: Observed,
	/// The longest `E` went without a new frame, from the stall until the writing ended.
	gap: Duration,
}

/// `E` reads through `M1` while `W` reads the same track through `M2`, and `M1` stalls
/// per `stall` after group 1 while `P` keeps writing for `span`. `E` keeps a standby when
/// `standby`, and reads under `budget`.
///
/// With `relapse`, `M1` then delivers again and `M2` stalls, and what `E` observed is from that
/// second stall on.
async fn payload_stall(stall: Stall, span: Duration, budget: Duration, standby: bool, relapse: bool) -> Stalled {
	let version: Version = "moq-lite-07-wip".parse().unwrap();
	let (p, o, m1, m2, e, w) = (
		relay(1, false),
		relay(2, false),
		relay(3, false),
		relay(4, false),
		relay(5, standby),
		relay(6, false),
	);
	let broadcast = p.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let p_o = link(version, &p, &o).await;
	let o_m1 = link(version, &o, &m1).await;
	let o_m2 = link(version, &o, &m2).await;
	let m1_e = link(version, &m1, &e).await;
	let m2_w = link(version, &m2, &w).await;

	async fn subscribe(origin: &origin::Producer, budget: Duration) -> track::Subscriber {
		let consumer = origin.consume();
		let remote = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let prefs = track::Subscription::default().with_max(budget);
		remote.track("video").unwrap().subscribe(prefs).await.unwrap()
	}
	let mut e_sub = subscribe(&e, budget).await;
	let mut e_rx = read(subscribe(&e, budget).await);
	let mut w_sub = subscribe(&w, budget).await;
	let mut w_rx = read(subscribe(&w, budget).await);
	let m2_e = priced_link(version, &m2, &e, Some(1_000)).await;
	settle().await;

	let mut tick = 0u64;
	// Each frame interval, drain `E` into `seen` so its arrivals are stamped as they happen.
	let mut write = async |groups: u64,
	                       rx: &mut mpsc::UnboundedReceiver<Delivery>,
	                       sub: &mut track::Subscriber,
	                       seen: &mut Observed| {
		for _ in 0..groups {
			let key = tick / FRAMES;
			let mut group = crate::support::LazyGroup::append(&track);
			for frame in 0..FRAMES {
				let timestamp = Timestamp::from_millis(tick * STEP.as_millis() as u64).unwrap();
				group.write_frame(timestamp, payload(key, frame)).unwrap();
				kio::clock::sleep(STEP).await;
				seen.absorb(observe(rx, sub));
				tick += 1;
			}
			group.finish().unwrap();
		}
	};
	let mut before = Observed::default();
	write(2, &mut e_rx, &mut e_sub, &mut before).await;
	settle().await;
	before.absorb(observe(&mut e_rx, &mut e_sub));
	assert_eq!(before.frames, 2 * FRAMES as usize, "E read through M1 before the stall");
	observe(&mut w_rx, &mut w_sub);

	let stalled = kio::clock::now();
	match stall {
		Stall::Upstream => o_m1.server_transport.withhold_unis(),
		Stall::Downstream => m1_e.server_transport.withhold_unis(),
		Stall::Headers => m1_e.server_transport.split_unis(),
		Stall::Held => m1_e.server_transport.hold_unis(),
	}
	let mut e_seen = Observed::default();
	write(span.as_secs(), &mut e_rx, &mut e_sub, &mut e_seen).await;
	let mut written = kio::clock::now();
	settle().await;
	e_seen.absorb(observe(&mut e_rx, &mut e_sub));
	let w_seen = observe(&mut w_rx, &mut w_sub);
	let mut stalled = stalled;
	if relapse {
		// `M1` delivers again and `M2`, which `E` moved to, stalls the same way.
		assert!(matches!(stall, Stall::Held), "only a held stall relapses");
		m1_e.server_transport.release_unis();
		write(2, &mut e_rx, &mut e_sub, &mut Observed::default()).await;
		stalled = kio::clock::now();
		m2_e.server_transport.withhold_unis();
		e_seen = Observed::default();
		write(span.as_secs(), &mut e_rx, &mut e_sub, &mut e_seen).await;
		written = kio::clock::now();
		settle().await;
		e_seen.absorb(observe(&mut e_rx, &mut e_sub));
	}
	drop((broadcast, p_o, o_m1, o_m2, m1_e, m2_w, m2_e));
	Stalled {
		gap: longest_gap(&e_seen.arrivals, stalled, written),
		e: e_seen,
		w: w_seen,
	}
}

/// `M1` stops delivering payload for 30 seconds while every session stays up, so no idle
/// timeout fires and nothing reconnects. Without a standby, `E` reads nothing and its
/// subscription neither ends nor moves, while `W` reads every frame through `M2`. When only
/// `M1`'s group headers arrive, `E`'s largest keeps pace with `W`'s and its groups fail as too
/// old: comparing the two routes' largest positions finds nothing wrong.
#[kio::test]
async fn a_payload_stall_with_live_sessions_is_never_recovered() {
	const SPAN: Duration = Duration::from_secs(30);
	// The stall starts after group 1, and `P` writes one group per second through it, each keyed by
	// its first frame's millisecond.
	let newest = (1 + SPAN.as_secs()) * 1000;
	for stall in [Stall::Upstream, Stall::Downstream, Stall::Headers] {
		let Stalled { e, w, .. } = kio::clock::timeout(
			TEST_TIMEOUT,
			payload_stall(stall, SPAN, Duration::from_secs(2), false, false),
		)
		.await
		.expect("timed out");
		assert_eq!(e.frames, 0, "{stall:?}: E read through the stall");
		assert!(!e.ended, "{stall:?}: E's subscription ended");
		assert_eq!(w.frames, (SPAN.as_secs() * FRAMES) as usize, "{stall:?}: W lost media");
		assert_eq!(w.largest.map(|largest| largest.group), Some(newest), "{stall:?}");
		match stall {
			Stall::Upstream | Stall::Downstream | Stall::Held => {
				assert_eq!(e.largest, None, "{stall:?}: E's largest moved");
				assert!(e.failed.is_empty(), "{stall:?}: {:?}", e.failed);
			}
			Stall::Headers => {
				assert_eq!(e.largest.map(|largest| largest.group), Some(newest), "{stall:?}");
				assert!(!e.failed.is_empty(), "{stall:?}: no group was cut");
				assert!(
					// `E` cuts a group itself, or `M1` resets it with the same reason.
					e.failed
						.iter()
						.all(|err| matches!(err, Error::Stream(StreamError::Old))),
					"{stall:?}: a group was cut for something other than age: {:?}",
					e.failed
				);
			}
		}
	}
}

/// With a standby on `M2`, each stall moves `E`'s track to `M2` once a frame `M2` reported is a
/// budget late: `E` reads on within the budget plus one handover, its subscription never ends,
/// and it reads every group after the first the stall held back. That first one began a budget
/// before the move, as far behind the newest group as the reader's max age reaches, so whether it
/// is read depends on the stall: it is when `E` already holds its header.
#[kio::test]
async fn a_standby_recovers_a_payload_stall_within_its_budget() {
	const SPAN: Duration = Duration::from_secs(10);
	const BUDGET: Duration = Duration::from_secs(2);
	for stall in [Stall::Upstream, Stall::Downstream, Stall::Headers] {
		let Stalled { e, w, gap } = kio::clock::timeout(TEST_TIMEOUT, payload_stall(stall, SPAN, BUDGET, true, false))
			.await
			.expect("timed out");
		assert!(!e.ended, "{stall:?}: E's subscription ended");
		assert_eq!(w.frames, (SPAN.as_secs() * FRAMES) as usize, "{stall:?}: W lost media");
		assert!(
			gap <= BUDGET + HANDOVER,
			"{stall:?}: E went {gap:?} without a frame, past its budget {BUDGET:?}"
		);
		for group in 3..2 + SPAN.as_secs() {
			for frame in 0..FRAMES {
				assert!(
					e.arrivals.contains_key(&(group, frame)),
					"{stall:?}: E lost frame {frame} of group {group}: {:?}",
					e.arrivals.keys().collect::<Vec<_>>()
				);
			}
		}
	}
}

/// A track that moved to `M2` moves back to `M1` once `M2` stalls too: its standby then watches
/// the route it left, which delivers again, and the move back takes the budget plus one
/// handover like the first.
#[kio::test]
async fn a_moved_track_moves_back_once_its_new_route_stalls() {
	const SPAN: Duration = Duration::from_secs(6);
	const BUDGET: Duration = Duration::from_secs(2);
	let Stalled { e, gap, .. } =
		kio::clock::timeout(TEST_TIMEOUT, payload_stall(Stall::Held, SPAN, BUDGET, true, true))
			.await
			.expect("timed out");
	assert!(!e.ended, "E's subscription ended");
	assert!(
		gap <= BUDGET + HANDOVER,
		"E went {gap:?} without a frame, past its budget {BUDGET:?}"
	);
	// The second stall starts after group 9: two before it, six through the first, two between.
	// Every group from the first written after the move back is read whole. Group 11, still
	// inside the budget, is lost too: the copy the track returns to was capped when it left, and
	// resume does not backfill below a returning copy
	// (https://github.com/moq-dev/moq/issues/10337).
	for group in 12..10 + SPAN.as_secs() {
		for frame in 0..FRAMES {
			assert!(
				e.arrivals.contains_key(&(group, frame)),
				"E lost frame {frame} of group {group}: {:?}",
				e.arrivals.keys().collect::<Vec<_>>()
			);
		}
	}
}
