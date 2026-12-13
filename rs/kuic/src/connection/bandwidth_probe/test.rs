use super::*;

const RTT: Duration = Duration::from_millis(200);
const TARGET: u64 = 500_000;
/// The path's rate, short of the target
const PATH: u64 = 375_000;
const MS: Duration = Duration::from_millis(1);
/// Packets sent each round
const ROUND: u64 = 10;

fn probe(now: Instant) -> BandwidthProbe {
	let mut probe = BandwidthProbe::new(&transport::Config::default(), now);
	probe.set_target(TARGET);
	probe
}

/// Packet numbers `n` rounds on: the first packet of this round acknowledged, the rest in
/// flight
fn round(n: u64) -> Rounds {
	Rounds {
		acked: (n > 0).then(|| n * ROUND),
		next: (n + 1) * ROUND,
	}
}

/// Begin an attempt in round `n` at `now`, as the first probe packet does
fn attempt(probe: &mut BandwidthProbe, n: u64, now: Instant, estimate: u64) {
	assert!(
		probe.judge(true, Some(estimate), round(n), now),
		"sitting out at {now:?}"
	);
	probe.attempt.get_or_insert(Attempt::new(estimate, round(n).next));
}

/// Miss three round trips after `now`, with an attempt whose duplicates raised nothing
fn stall(probe: &mut BandwidthProbe, now: Instant) -> Instant {
	attempt(probe, 0, now, PATH);
	assert!(
		probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)),
		"stopped before a round of duplicates came back"
	);
	assert!(
		!probe.judge(true, Some(PATH), round(2), now.saturating_add(2 * RTT)),
		"filled a round that lands after the attempt is decided"
	);
	let missed = now.saturating_add(3 * RTT);
	assert!(
		!probe.judge(true, Some(PATH), round(3), missed),
		"kept filling a stalled attempt"
	);
	missed
}

/// Each miss in a row sits out longer, up to the bound
#[test]
fn backs_off_each_miss() {
	let mut now = Instant::now();
	let mut probe = probe(now);
	for backoff in [BACKOFF, MAX_BACKOFF, MAX_BACKOFF] {
		now = stall(&mut probe, now);
		assert!(!probe.judge(
			true,
			Some(PATH),
			round(3),
			now.saturating_add(backoff).saturating_sub(MS)
		));
		now = now.saturating_add(backoff);
	}
}

/// A round that takes many round trips, as the controller's pacing or the peer's ACK delay
/// spreads it out, is still judged whole
#[test]
fn slow_round_is_not_a_stall() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH);
	let late = now.saturating_add(10 * RTT);
	assert!(probe.judge(true, Some(PATH), round(0), late));
	assert!(probe.judge(true, Some(PATH), round(1), late));
	assert!(
		probe.judge(true, Some(PATH + 1), round(1), late.saturating_add(RTT)),
		"a raise in the second round"
	);
	assert!(probe.judge(true, Some(PATH + 1), round(2), late.saturating_add(RTT)));
}

/// An attempt that raises the estimate goes on until the controller's probe ends, and then
/// leaves the next attempt to the controller's next probe: the path had room the attempt had
/// not yet found, as when the controller ends its probe on rounds that each grew too little
#[test]
fn rising_attempt_ends_without_a_miss() {
	let mut now = Instant::now();
	let mut probe = probe(now);
	now = stall(&mut probe, now).saturating_add(BACKOFF);
	attempt(&mut probe, 3, now, PATH);
	let later = now.saturating_add(4 * RTT);
	assert!(probe.judge(true, Some(PATH + 1), round(7), later));
	assert!(!probe.judge(false, Some(PATH + 1), round(7), later));
	assert!(
		probe.judge(true, Some(PATH + 1), round(8), later.saturating_add(RTT)),
		"sat out after a rising attempt"
	);

	// The misses before it no longer count
	now = stall(&mut probe, later.saturating_add(RTT));
	assert!(probe.judge(true, Some(PATH), round(3), now.saturating_add(BACKOFF)));
}

/// An attempt the controller's probe ends before any raise found nothing, and misses
#[test]
fn unraised_attempt_misses_when_the_probe_ends() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH);
	let later = now.saturating_add(RTT);
	assert!(!probe.judge(false, Some(PATH), round(1), later));
	assert!(!probe.judge(
		true,
		Some(PATH),
		round(2),
		later.saturating_add(BACKOFF).saturating_sub(MS)
	));
	assert!(probe.judge(true, Some(PATH), round(2), later.saturating_add(BACKOFF)));
}

/// An attempt's first round left before its first duplicate, and its second ramps up from the
/// application's inflight, so a raise that lands in its third round still counts, and fills the
/// controller's probe again
#[test]
fn first_raise_may_take_three_rounds() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH);
	assert!(probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)));
	assert!(!probe.judge(true, Some(PATH), round(2), now.saturating_add(2 * RTT)));
	assert!(probe.judge(true, Some(PATH + 1), round(3), now.saturating_add(3 * RTT)));
	assert!(probe.judge(true, Some(PATH + 1), round(4), now.saturating_add(4 * RTT)));
	assert!(
		!probe.judge(true, Some(PATH + 1), round(5), now.saturating_add(5 * RTT)),
		"two rounds after a raise, the attempt stalled"
	);
}

/// An attempt that begins below the plateau stalls two rounds after it climbs back, rather
/// than going on until the controller's probe ends; dipping and recovering to the plateau
/// is not a raise
#[test]
fn climbing_back_stalls_at_the_plateau() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH / 2);
	assert!(probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)));
	assert!(
		probe.judge(true, Some(PATH * 3 / 4), round(2), now.saturating_add(2 * RTT)),
		"stalled before a round of duplicates came back"
	);
	assert!(
		!probe.judge(true, Some(PATH), round(3), now.saturating_add(3 * RTT)),
		"kept filling once the estimate stopped rising"
	);
}

/// Reaching the target, or the caller changing it, retries the target at once
#[test]
fn reach_or_new_target_resets() {
	let mut now = Instant::now();
	let mut probe = probe(now);
	now = stall(&mut probe, now);
	now = stall(&mut probe, now.saturating_add(BACKOFF));

	// The estimate reached the target, then aged below it
	assert!(!probe.judge(true, Some(TARGET), round(3), now));
	now = stall(&mut probe, now);
	assert!(
		probe.judge(true, Some(PATH), round(3), now.saturating_add(BACKOFF)),
		"the misses before still count"
	);

	now = stall(&mut probe, now.saturating_add(BACKOFF));
	probe.set_target(TARGET);
	assert!(
		!probe.judge(true, Some(PATH), round(3), now),
		"the same target retried at once"
	);
	probe.set_target(2 * TARGET);
	assert!(probe.judge(true, Some(PATH), round(3), now));
}
