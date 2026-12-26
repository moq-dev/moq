#![cfg(feature = "async")]

//! Delivery stalls that neither transport failure nor reconnect recovers, and the
//! route-health standby that recovers them. The same-epoch diamond `P -> O -> M1/M2 -> E`
//! expands to more candidates in the cost sweep and two interconnected edges in the shared outage.
//!
//! `E` reads through `M1`, and `M2` is an eligible same-epoch route priced to stand by. With
//! standbys off (the default), these pin what `E` gets: a silent death loses what the idle
//! timeout outlasts, and a payload stall on a live session is never recovered. With them on
//! ([`origin::Config::standby`]), `E` watches `M2` with a metadata subscription and moves the
//! track there once a frame `M2` reported is still missing past the reader's budget.

use super::route_change::{Delivery, link, payload, priced_link, read, read_concurrently, settle, timed};
use crate::WithMax as _;
use crate::support::EveryRange;
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock};

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::time::Duration;

use futures_channel::mpsc;
use futures_util::stream::FusedStream;
use moq_net::clock::Instant;
use moq_net::{Error, StreamError, Timestamp, Version, origin, stats, track};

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
	let version: Version = "moq-lite-07".parse().unwrap();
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

/// A default reader skips superseded groups but still needs the current payload.
#[kio::test]
async fn a_default_reader_recovers_a_payload_stall_within_two_seconds() {
	const SPAN: Duration = Duration::from_secs(6);
	for stall in [Stall::Upstream, Stall::Downstream, Stall::Headers] {
		let Stalled { e, gap, .. } = kio::clock::timeout(
			TEST_TIMEOUT,
			payload_stall(stall, SPAN, track::Subscription::default(), true, After::Nothing),
		)
		.await
		.expect("timed out");
		assert!(!e.ended, "{stall:?}: E's subscription ended");
		assert!(
			gap <= Duration::from_secs(2) + HANDOVER,
			"{stall:?}: E went {gap:?} without a frame"
		);
		for group in 4..2 + SPAN.as_secs() {
			for frame in 0..FRAMES {
				assert!(
					e.arrivals.contains_key(&(group, frame)),
					"{stall:?}: E lost frame {frame} of group {group}"
				);
			}
		}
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

/// `origin`'s handle on the track, once `live` is announced to it.
async fn video(origin: &origin::Producer) -> track::Consumer {
	let consumer = origin.consume();
	let remote = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	remote.track("video").unwrap()
}

/// A live subscription to the track at `origin` with the given preferences, once answered.
async fn subscribe(origin: &origin::Producer, prefs: track::Subscription) -> track::Subscriber {
	video(origin).await.subscribe(prefs).await.unwrap()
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
	// A clean end drops the only sender without sending an error.
	observed.ended |= rx.is_terminated();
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
	/// When `P` wrote group 0's first frame: group `n` starts `n` seconds after.
	start: Instant,
}

impl Stalled {
	/// The frames `E` read after the group holding them went stale under `budget`: a full budget
	/// after its successor began, plus the frame interval arrivals are stamped at.
	fn late(&self, budget: Duration) -> Vec<(u64, u64)> {
		(self.e.arrivals.iter())
			.filter(|((group, _), at)| {
				at.saturating_duration_since(self.start) > Duration::from_secs(group + 1) + budget + STEP
			})
			.map(|(key, _)| *key)
			.collect()
	}
}

/// What follows the stall in [`payload_stall`].
#[derive(Clone, Copy, Debug)]
enum After {
	/// Nothing: the stall lasts.
	Nothing,
	/// `M1` delivers again and `M2` stalls, and what `E` observed is from that second stall on.
	Relapse,
	/// `M1`'s session to `E` closes cleanly after [`CLOSED_AFTER`] stalled groups.
	Close,
}

/// The groups a stall that ends in a close holds back.
const CLOSED_AFTER: u64 = 2;

/// `E` reads through `M1` while `W` reads the same track through `M2`, and `M1` stalls
/// per `stall` after group 1 while `P` keeps writing for `span`, then `after` it. `E` keeps a
/// standby when `standby`, and reads with `prefs`.
async fn payload_stall(
	stall: Stall,
	span: Duration,
	prefs: track::Subscription,
	standby: bool,
	after: After,
) -> Stalled {
	let version: Version = "moq-lite-07".parse().unwrap();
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

	let mut e_sub = subscribe(&e, prefs.clone()).await;
	let mut e_rx = read_concurrently(subscribe(&e, prefs.clone()).await);
	let mut w_sub = subscribe(&w, prefs.clone()).await;
	let mut w_rx = read(subscribe(&w, prefs).await);
	let m2_e = priced_link(version, &m2, &e, Some(1_000)).await;
	settle().await;

	let mut tick = 0u64;
	let start = kio::clock::now();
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
	if let After::Close = after {
		write(CLOSED_AFTER, &mut e_rx, &mut e_sub, &mut e_seen).await;
		m1_e.server.abort(Error::Stream(StreamError::Cancel));
		m1_e.client.abort(Error::Stream(StreamError::Cancel));
		write(span.as_secs() - CLOSED_AFTER, &mut e_rx, &mut e_sub, &mut e_seen).await;
	} else {
		write(span.as_secs(), &mut e_rx, &mut e_sub, &mut e_seen).await;
	}
	let mut written = kio::clock::now();
	settle().await;
	e_seen.absorb(observe(&mut e_rx, &mut e_sub));
	let w_seen = observe(&mut w_rx, &mut w_sub);
	let mut stalled = stalled;
	if let After::Relapse = after {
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
		start,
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
			payload_stall(
				stall,
				SPAN,
				track::Subscription::default().with_max(Duration::from_secs(2)),
				false,
				After::Nothing,
			),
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
/// it reads every group from the one the move lands in, and it reads no group past the budget.
/// The two groups before it began a budget or less before the move. `E` reads every group it is
/// handed at once, so it reads the second whatever the stall, however the move's groups land,
/// and the first when it held that group's header: already reading it, it recovers from `M2`.
#[kio::test]
async fn a_standby_recovers_a_payload_stall_within_its_budget() {
	const SPAN: Duration = Duration::from_secs(10);
	const BUDGET: Duration = Duration::from_secs(2);
	for stall in [Stall::Upstream, Stall::Downstream, Stall::Headers] {
		let stalled = kio::clock::timeout(
			TEST_TIMEOUT,
			payload_stall(
				stall,
				SPAN,
				track::Subscription::default().with_max(BUDGET),
				true,
				After::Nothing,
			),
		)
		.await
		.expect("timed out");
		assert_eq!(stalled.late(BUDGET), [], "{stall:?}: E read frames past its budget");
		let Stalled { e, w, gap, .. } = stalled;
		assert!(!e.ended, "{stall:?}: E's subscription ended");
		assert_eq!(w.frames, (SPAN.as_secs() * FRAMES) as usize, "{stall:?}: W lost media");
		assert!(
			gap <= BUDGET + HANDOVER,
			"{stall:?}: E went {gap:?} without a frame, past its budget {BUDGET:?}"
		);
		let read = (3..2 + SPAN.as_secs()).chain(matches!(stall, Stall::Headers).then_some(2));
		for group in read {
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

/// When `M1` closes its session to `E` cleanly partway through a stall, `E` moves to `M2` at
/// once, as it does without one, whatever `E` held of the stalled groups: it reads every group
/// written after the close, none past its budget, and goes without a frame only for the stall.
#[kio::test]
async fn a_clean_close_ends_a_payload_stall() {
	const SPAN: Duration = Duration::from_secs(10);
	const BUDGET: Duration = Duration::from_secs(2);
	for stall in [Stall::Upstream, Stall::Downstream, Stall::Headers] {
		let stalled = kio::clock::timeout(
			TEST_TIMEOUT,
			payload_stall(
				stall,
				SPAN,
				track::Subscription::default().with_max(BUDGET),
				false,
				After::Close,
			),
		)
		.await
		.expect("timed out");
		assert_eq!(stalled.late(BUDGET), [], "{stall:?}: E read frames past its budget");
		let Stalled { e, gap, .. } = stalled;
		assert!(!e.ended, "{stall:?}: E's subscription ended");
		assert!(
			gap <= Duration::from_secs(CLOSED_AFTER) + HANDOVER,
			"{stall:?}: E went {gap:?} without a frame"
		);
		// The stall starts after group 1, and the close after the groups it held back.
		for group in 2 + CLOSED_AFTER..2 + SPAN.as_secs() {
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
	let Stalled { e, gap, .. } = kio::clock::timeout(
		TEST_TIMEOUT,
		payload_stall(
			Stall::Held,
			SPAN,
			track::Subscription::default().with_max(BUDGET),
			true,
			After::Relapse,
		),
	)
	.await
	.expect("timed out");
	assert!(!e.ended, "E's subscription ended");
	assert!(
		gap <= BUDGET + HANDOVER,
		"E went {gap:?} without a frame, past its budget {BUDGET:?}"
	);
	// The second stall starts after group 9: two before it, six through the first, two between.
	// Every group from the first written after the move back is read whole, including group 11
	// which remains inside the reader's budget.
	for group in 11..10 + SPAN.as_secs() {
		for frame in 0..FRAMES {
			assert!(
				e.arrivals.contains_key(&(group, frame)),
				"E lost frame {frame} of group {group}: {:?}",
				e.arrivals.keys().collect::<Vec<_>>()
			);
		}
	}
}

/// The stream type of a lite SUBSCRIBE, which a standby's metadata subscription is too.
const SUBSCRIBE: u8 = 2;

/// The diamond with `P` writing one group a second, `E` keeping standbys, and `M2`'s link to `E`
/// priced to stand by and counting the subscriptions `M2` serves `E` over it.
struct Diamond {
	o: origin::Producer,
	e: origin::Producer,
	m1_e: MockPair,
	m2_e: MockPair,
	registry: stats::Registry,
	_held: (origin::Route, [origin::Producer; 3], [MockPair; 3]),
}

impl Diamond {
	async fn new() -> Self {
		let version: Version = "moq-lite-07".parse().unwrap();
		let (p, o, m1, m2, e) = (
			relay(1, false),
			relay(2, false),
			relay(3, false),
			relay(4, false),
			relay(5, true),
		);
		let broadcast = p.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		kio::clock::sim::spawn(async move {
			// A minute, longer than any test here reads.
			for key in 0..60 {
				let mut group = crate::support::LazyGroup::append(&track);
				for frame in 0..FRAMES {
					let timestamp = Timestamp::from_millis((key * FRAMES + frame) * STEP.as_millis() as u64).unwrap();
					group.write_frame(timestamp, payload(key, frame)).unwrap();
					kio::clock::sleep(STEP).await;
				}
				group.finish().unwrap();
			}
		});
		let p_o = link(version, &p, &o).await;
		let o_m1 = link(version, &o, &m1).await;
		let o_m2 = link(version, &o, &m2).await;
		let m1_e = link(version, &m1, &e).await;
		let registry = stats::Registry::new(Default::default());
		let mut options = MockConnectOptions::new(version);
		options.server_publish = Some(m2.consume());
		options.client_subscribe = Some(e.clone());
		options.cost = Some(1_000);
		options.server_stats = registry
			.tier(stats::Tier::new(moq_net::Path::from_static("m2_e")))
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		let m2_e = connect_mock(options).await;
		settle().await;
		Self {
			o,
			e,
			m1_e,
			m2_e,
			registry,
			_held: (broadcast, [p, m1, m2], [p_o, o_m1, o_m2]),
		}
	}

	/// The subscriptions `M2` serves `E` now: a standby's, or a track that moved there.
	fn on_m2(&self) -> u64 {
		(self.registry.snapshot().traffic())
			.into_iter()
			.filter(|(_, role, _)| *role == stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.active_subscriptions())
			.sum()
	}
}

/// A relay whose only reader of a track is a downstream standby, which holds the track for its
/// info alone, opens no standby of its own, neither while its first copy is unanswered nor
/// after: nothing about the track reaches the wire to its alternate.
#[kio::test]
async fn an_info_only_reader_opens_no_standby() {
	let version: Version = "moq-lite-07".parse().unwrap();
	let diamond = Diamond::new().await;
	// `D` reads through `O` and stands by on `E`.
	let d = relay(6, true);
	let _o_d = link(version, &diamond.o, &d).await;
	let e_d = priced_link(version, &diamond.e, &d, Some(1_000)).await;
	settle().await;
	let quiet = diamond.m2_e.client_transport.bidi_types();
	let asked = diamond.m1_e.client_transport.bidi_types().len();
	// What `E` asks `M1` goes unanswered for now.
	diamond.m1_e.client_transport.hold_bidis();
	let mut rx = read(subscribe(&d, track::Subscription::default().with_max(Duration::from_secs(2))).await);
	settle().await;
	assert!(
		e_d.client_transport.bidi_types().contains(&SUBSCRIBE),
		"D stands by on E"
	);
	assert!(
		diamond.m1_e.client_transport.bidi_types().len() > asked,
		"E asked M1 for the track"
	);
	assert_eq!(
		diamond.m2_e.client_transport.bidi_types(),
		quiet,
		"E asked M2 before its first copy"
	);
	diamond.m1_e.client_transport.release_bidis();
	kio::clock::sleep(Duration::from_secs(4)).await;
	assert_eq!(
		diamond.m2_e.client_transport.bidi_types(),
		quiet,
		"E asked M2 after its first copy"
	);
	let mut seen = BTreeMap::new();
	drain(&mut rx, &mut seen);
	assert!(!seen.is_empty(), "D read nothing");
}

/// `E` opens a standby on `M2` with the track's first payload subscription and closes it once
/// the last one leaves.
#[kio::test]
async fn a_standby_lasts_while_a_payload_subscription_does() {
	let diamond = Diamond::new().await;
	assert_eq!(diamond.on_m2(), 0);
	let first = subscribe(
		&diamond.e,
		track::Subscription::default().with_max(Duration::from_secs(2)),
	)
	.await;
	let second = subscribe(
		&diamond.e,
		track::Subscription::default().with_max(Duration::from_secs(2)),
	)
	.await;
	settle().await;
	assert_eq!(diamond.on_m2(), 1, "one standby for both readers");
	drop(first);
	settle().await;
	assert_eq!(diamond.on_m2(), 1, "the standby left with a reader still subscribed");
	drop(second);
	settle().await;
	assert_eq!(diamond.on_m2(), 0, "the standby outlived its readers");
}

/// `E` closes its standby on `M2` once `M2` drains, since the subscription would keep that
/// session from going idle until its deadline.
#[kio::test]
async fn a_standby_leaves_a_draining_route() {
	let diamond = Diamond::new().await;
	let mut rx = read(
		subscribe(
			&diamond.e,
			track::Subscription::default().with_max(Duration::from_secs(2)),
		)
		.await,
	);
	settle().await;
	assert_eq!(diamond.on_m2(), 1, "no standby on M2");
	diamond.m2_e.server.goaway(moq_net::goaway::Goaway::new()).unwrap();
	settle().await;
	assert_eq!(diamond.on_m2(), 0, "the standby stayed on the draining route");
	let mut seen = BTreeMap::new();
	drain(&mut rx, &mut seen);
	seen.clear();
	kio::clock::sleep(Duration::from_secs(1)).await;
	drain(&mut rx, &mut seen);
	assert!(!seen.is_empty(), "the reader stopped with its standby");
}

/// A subscription whose first query `M1` never answers moves to `M2` once a frame the standby
/// reported is a budget late, though the track never had a copy to compare against.
#[kio::test]
async fn an_unanswered_first_query_moves_to_the_standby() {
	const BUDGET: Duration = Duration::from_secs(2);
	let diamond = Diamond::new().await;
	diamond.m1_e.client_transport.hold_bidis();
	let asked = kio::clock::now();
	let track = video(&diamond.e).await;
	let subscribing = track.subscribe(track::Subscription::default().with_max(BUDGET));
	let (tx, mut rx) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		let _track = track;
		let mut inner = read(subscribing.await.unwrap());
		while let Some(delivery) = futures_util::StreamExt::next(&mut inner).await {
			if tx.unbounded_send(delivery).is_err() {
				return;
			}
		}
	});
	let mut seen = BTreeMap::new();
	while kio::clock::now() - asked < BUDGET * 3 {
		kio::clock::sleep(STEP).await;
		drain(&mut rx, &mut seen);
	}
	let first = seen.values().min().copied().expect("the track never moved");
	let waited = first - asked;
	assert!(
		waited >= BUDGET && waited <= BUDGET + HANDOVER + STEP,
		"the first frame arrived {waited:?} after the subscription"
	);
}

/// Measure the last hop separately on every candidate. Metadata counts as a SUBSCRIBE
/// but never as a payload subscription in the session's per-track traffic.
struct Hop {
	pair: MockPair,
	session: stats::Session,
	work: crate::support::harness::DriverWork,
}

impl Hop {
	async fn new(from: &origin::Producer, to: &origin::Producer, cost: u64) -> Self {
		let registry = stats::Registry::new(stats::Config::new().with_tracks(true));
		let mut options = MockConnectOptions::new("moq-lite-07".parse().unwrap());
		options.server_publish = Some(from.consume());
		options.client_subscribe = Some(to.clone());
		options.cost = Some(cost);
		let session = registry
			.tier(stats::Tier::new(moq_net::Path::from_static("edge")))
			.session(stats::SessionInfo::new(moq_net::Path::from_static("")));
		options.server_stats = session.clone();
		let work = crate::support::harness::DriverWork::default();
		options.server_work = Some(work.clone());
		let pair = connect_mock(options).await;
		pair.client_transport.record_bidi_writes();
		Self { pair, session, work }
	}

	fn serves(&self, name: &str) -> bool {
		self.session
			.track(&moq_net::Path::from_static("live"), name)
			.is_some_and(|entry| entry.egress.subscriptions > 0)
	}
}

const BUDGET: Duration = Duration::from_secs(2);

async fn readers(
	edge: &origin::Producer,
	name: &str,
	count: usize,
	first: Option<&mpsc::UnboundedSender<moq_net::group::Consumer>>,
) -> Vec<mpsc::UnboundedReceiver<Delivery>> {
	let remote = edge
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let track = remote.track(name).unwrap();
	let mut readers = Vec::new();
	for _ in 0..count {
		readers.push(super::route_change::read_groups(
			track
				.subscribe(track::Subscription::default().with_max(BUDGET))
				.await
				.unwrap(),
			true,
			first.cloned(),
		));
	}
	readers
}

/// Fixed width so a frame can be identified unambiguously in the mock's group stream log.
fn video_frame(tick: u64, index: usize) -> Vec<u8> {
	format!("{tick:08}.{index:08}").into_bytes()
}

/// One frame per new group. The mock's unit of queuing and tail drop is a group stream,
/// so a blocked one-group FIFO overflows on the second write. Existing streams keep flowing.
fn publish(tracks: &[track::Producer], tick: u64, at: Timestamp) {
	for (index, track) in tracks.iter().enumerate() {
		let mut group = crate::support::LazyGroup::append(track);
		group.write_frame(at, video_frame(tick, index)).unwrap();
		group.finish().unwrap();
	}
}

async fn publish_tick(tracks: &[track::Producer], tick: u64) {
	publish(tracks, tick, Timestamp::from_millis(tick * 1000).unwrap());
	kio::clock::sleep(Duration::from_secs(1)).await;
}

/// Measure the edge's cache charge, upstream server wakes and SUBSCRIBE request bytes
/// (including the stream type) across one outage and recovery. Audio keeps its open stream.
#[kio::test]
async fn only_stalled_tracks_move_and_stay_on_the_working_route() {
	for tracks in [1, 4] {
		let mut baseline = None;
		for candidates in [2, 4] {
			for count in [1, 4] {
				// One standby per demanded track, shared by every reader.
				let traffic = outage(tracks, candidates, count).await;
				assert_eq!(
					traffic,
					*baseline.get_or_insert(traffic),
					"{tracks} tracks, {candidates} routes, {count} readers"
				);
			}
		}
	}
}

async fn outage(tracks: usize, candidates: u64, count: usize) -> (usize, usize) {
	const STALL: std::ops::Range<u64> = 1..5;
	// Keep the four-second outage and the same deadlines. Publish the frame due
	// at handover one frame interval early: racing it against the cap at the
	// very same instant legitimately sends it down either one or both paths.
	let at = |tick| {
		let time = Duration::from_secs(tick);
		if time == Duration::from_secs(STALL.start) + BUDGET {
			time - STEP
		} else {
			time
		}
	};
	let p = relay(1, false);
	let e = relay(2, true);
	let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
	let names: Vec<_> = (0..tracks).map(|i| format!("video{i}")).collect();
	let videos: Vec<_> = names
		.iter()
		.map(|name| broadcast.broadcast().create_track(name.clone(), timed()).unwrap())
		.collect();
	let audio = broadcast.broadcast().create_track("audio", timed()).unwrap();
	let mut sound = crate::support::LazyGroup::append(&audio);
	broadcast.announce().unwrap();
	let mut links = Vec::new();
	let mut hops = Vec::new();
	for i in 0..candidates {
		let mid = relay(3 + i, false);
		links.push(link("moq-lite-07".parse().unwrap(), &p, &mid).await);
		hops.push(Hop::new(&mid, &e, 1 + i * 1000).await);
	}
	settle().await;
	// Keep the first group leased through handover. Otherwise an immediate
	// cancellation can overtake the cap, legitimately saving an update.
	let (hold, mut held) = mpsc::unbounded();
	let mut listeners = readers(&e, "audio", count, None).await;
	let mut viewers = Vec::new();
	for name in &names {
		viewers.extend(readers(&e, name, count, Some(&hold)).await);
	}
	let active = &hops[0].pair.server_transport;
	let mut dropped = 0;
	let mut switches = 0;

	let mut previous = vec![0; tracks];
	for tick in 0..9 {
		if tick == STALL.start {
			// After failover a fresh third route can become the next standby.
			assert!(
				hops[2..]
					.iter()
					.all(|hop| hop.pair.client_transport.bidi_writes(SUBSCRIBE).is_empty())
			);
			active.hold_unis();
		}
		if tick == STALL.end {
			active.release_unis();
		}
		let timestamp = Timestamp::from_millis(at(tick).as_millis() as u64).unwrap();
		sound.write_frame(timestamp, payload(0, tick)).unwrap();
		publish(&videos, tick, timestamp);
		kio::clock::sleep(at(tick + 1) - at(tick)).await;
		if tick == 3 {
			for _ in &viewers {
				drop(held.try_recv().unwrap());
			}
		}
		if STALL.contains(&tick) {
			dropped += active.trim_unis(tracks);
		}
		for listener in &mut listeners {
			assert_eq!(listener.try_recv().unwrap().1.unwrap().1, payload(0, tick));
		}
		assert!(hops[0].serves("audio") && hops[1..].iter().all(|hop| !hop.serves("audio")));
		for (i, name) in names.iter().enumerate() {
			if tick == 4 {
				hops[0].work.at_this_instant(|| !hops[0].serves(name)).await;
			}
			let serving: Vec<_> = hops
				.iter()
				.enumerate()
				.filter(|(_, hop)| hop.serves(name))
				.map(|(j, _)| j)
				.collect();

			if serving.len() == 1 && serving[0] != previous[i] {
				switches += 1;
				previous[i] = serving[0];
			}
			if tick == 0 {
				assert_eq!(serving, [0]);
			}
			if tick >= 4 {
				assert_eq!(
					serving,
					[1],
					"tick={tick} count={count} tracks={tracks} candidates={candidates} {name}"
				);
			}
		}
		for (i, viewer) in viewers.iter_mut().enumerate() {
			let mut seen = BTreeMap::new();
			drain(viewer, &mut seen);
			if tick == 0 || tick >= 4 {
				assert!(seen.contains_key(&(tick, (i / count) as u64)));
			}
		}
	}
	sound.finish().unwrap();
	assert!(dropped > 0);
	assert_eq!(switches, tracks);
	// Count media written on more than one last hop, including streams still queued
	// when the track moved. A subscription snapshot misses that overlap.
	let logs: Vec<_> = hops.iter().map(|hop| hop.pair.server_transport.uni_writes(0)).collect();
	let mut overlap = 0;
	for tick in 0..9 {
		for index in 0..tracks {
			let frame = video_frame(tick, index);
			let copies = logs
				.iter()
				.filter(|streams| {
					streams
						.iter()
						.any(|stream| stream.windows(frame.len()).any(|w| w == frame))
				})
				.count();
			assert!(copies > 0);
			if !STALL.contains(&tick) {
				assert_eq!(copies, 1, "video{index} at tick {tick}");
			}
			overlap += copies - 1;
		}
	}
	assert!(overlap <= tracks * STALL.count());
	let wakes: usize = hops.iter().map(|hop| hop.work.polls()).sum();
	let control: usize = hops
		.iter()
		.flat_map(|hop| hop.pair.client_transport.bidi_writes(SUBSCRIBE))
		.map(|bytes| bytes.len() + 1)
		.sum();
	let cache = e.config().pool.used();
	eprintln!(
		"video={tracks} candidates={candidates} readers={count} extra_video_copies={overlap} subscribe_bytes={control} woken_polls={wakes} switches={switches} cache_bytes={cache}"
	);
	(overlap, control)
}

/// Both edges read through O and watch each other. The two apparent paths share P -> O.
/// Silence alone must leave both readers where they are. Once an independent route via M
/// reports frames, both edges must escape without subscribing to each other's payload.
#[kio::test]
async fn simultaneous_decisions_escape_a_shared_bottleneck_without_swapping() {
	let version = "moq-lite-07".parse().unwrap();
	let (p, o, m, a, b) = (
		relay(1, false),
		relay(2, false),
		relay(3, false),
		relay(4, true),
		relay(5, true),
	);
	let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
	let tracks = [broadcast.broadcast().create_track("video", timed()).unwrap()];
	broadcast.announce().unwrap();
	let trunk = link(version, &p, &o).await;
	let _independent = link(version, &p, &m).await;
	let primary = [Hop::new(&o, &a, 1).await, Hop::new(&o, &b, 1).await];
	let cross = [Hop::new(&a, &b, 100).await, Hop::new(&b, &a, 100).await];
	settle().await;
	let mut viewers = [
		readers(&a, "video", 1, None).await.pop().unwrap(),
		readers(&b, "video", 1, None).await.pop().unwrap(),
	];
	publish_tick(&tracks, 0).await;
	for viewer in &mut viewers {
		assert_eq!(viewer.try_recv().unwrap().1.unwrap().1, video_frame(0, 0));
	}
	for hop in &cross {
		assert!(hop.pair.client_transport.bidi_types().contains(&SUBSCRIBE));
	}
	kio::clock::sleep(BUDGET * 3).await;
	assert!(primary.iter().all(|hop| hop.serves("video")));
	assert!(cross.iter().all(|hop| !hop.serves("video")));
	// Reset the quiet backoff with progress on both routes before adding the third.
	publish_tick(&tracks, 1).await;
	let third = [Hop::new(&m, &a, 1000).await, Hop::new(&m, &b, 1000).await];
	settle().await;
	// The cheaper cross link must still be the standby to exercise quiet rotation.
	assert!(
		third
			.iter()
			.all(|hop| !hop.pair.client_transport.bidi_types().contains(&SUBSCRIBE))
	);
	trunk.server_transport.hold_unis();
	let mut dropped = 0;
	for tick in 2..12 {
		publish_tick(&tracks, tick).await;
		dropped += trunk.server_transport.trim_unis(2);
		assert!(cross.iter().all(|hop| !hop.serves("video")));
		// The two drivers can run on opposite sides of this poll at the very same instant.
		if third.iter().any(|hop| hop.serves("video")) {
			for hop in &third {
				hop.work.at_this_instant(|| hop.serves("video")).await;
			}
		}
		assert_eq!(third[0].serves("video"), third[1].serves("video"), "tick {tick}");
	}
	assert!(dropped > 0);
	assert!(third.iter().all(|hop| hop.serves("video")));
	// Even a swap shorter than the sampling interval would leave payload on the cross links.
	for hop in &cross {
		for stream in hop.pair.server_transport.uni_writes(0) {
			for tick in 0..12 {
				let frame = video_frame(tick, 0);
				assert!(!stream.windows(frame.len()).any(|w| w == frame));
			}
		}
	}
	for viewer in &mut viewers {
		let mut seen = BTreeMap::new();
		drain(viewer, &mut seen);
		assert!(seen.contains_key(&(1, 0)) && seen.contains_key(&(11, 0)), "{seen:?}");
	}
}
