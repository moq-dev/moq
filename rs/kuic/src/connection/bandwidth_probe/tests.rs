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
	probe.phase = Phase::probing(estimate, round(n).next);
}

/// Miss two round trips after `now`, with an attempt whose duplicates raised nothing
fn stall(probe: &mut BandwidthProbe, now: Instant) -> Instant {
	attempt(probe, 0, now, PATH);
	assert!(
		probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)),
		"stopped before a round of duplicates came back"
	);
	let missed = now.saturating_add(2 * RTT);
	assert!(
		!probe.judge(true, Some(PATH), round(2), missed),
		"kept filling a stalled attempt"
	);
	missed
}

#[test]
fn late_raise_resumes_the_probe_without_counting_a_miss() {
	let now = Instant::now();
	let mut probe = probe(now);
	let missed = stall(&mut probe, now);
	let tail = Rounds {
		acked: Some(round(2).next - 1),
		..round(2)
	};
	assert!(probe.judge(true, Some(PATH + 1), tail, missed));
	assert_eq!(probe.poll_timeout(), None);
	let next = stall(&mut probe, missed);
	assert_eq!(probe.poll_timeout(), Some(next.saturating_add(BACKOFF)));
}

#[test]
fn only_outstanding_feedback_can_resume_the_same_probe() {
	for (probing, acked) in [(true, round(2).next - 1), (false, 2 * ROUND)] {
		let now = Instant::now();
		let mut probe = probe(now);
		let missed = stall(&mut probe, now);
		let feedback = Rounds {
			acked: Some(acked),
			..round(2)
		};
		assert!(!probe.judge(probing, Some(PATH), feedback, missed));
		assert!(!probe.judge(true, Some(PATH + 1), round(3), missed));
	}
}

#[test]
fn fully_acked_stall_keeps_its_backoff() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH);
	assert!(probe.judge(true, Some(PATH), round(1), now));
	let all = Rounds {
		acked: Some(round(2).next - 1),
		..round(2)
	};
	assert!(!probe.judge(true, Some(PATH), all, now));
	assert!(!probe.judge(true, Some(PATH + 1), round(3), now));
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
			round(2),
			now.saturating_add(backoff).saturating_sub(MS)
		));
		now = now.saturating_add(backoff);
	}
}

/// Asking again before the instant the probe's pacing named, with nothing sent, names it
/// again, however little time passed: a driver's timer armed for it stays put
#[test]
fn pacing_keeps_its_release() {
	let start = Instant::now();
	let mtu = 1200;
	// A byte every 1.6 µs, asked again every 700 ns
	let rate = 625_000;
	let mut bucket = Bucket::full(u64::from(mtu), start);
	assert_eq!(bucket.delay(rate, u64::from(mtu), mtu, start), None);
	bucket.on_transmit(mtu);
	let release = bucket
		.delay(rate, u64::from(mtu), mtu, start)
		.expect("an empty bucket waits");
	let mut now = start;
	while now < release {
		assert_eq!(
			bucket.delay(rate, u64::from(mtu), mtu, now),
			Some(release),
			"at {now:?}"
		);
		now = now.saturating_add(Duration::from_nanos(700));
	}
	assert_eq!(bucket.delay(rate, u64::from(mtu), mtu, release), None);
}

/// Sitting out names when it ends, so a connection with nothing else due is woken to
/// probe again then
#[test]
fn sitting_out_wakes_when_it_ends() {
	let start = Instant::now();
	let mut probe = probe(start);
	assert_eq!(probe.poll_timeout(), None);
	let missed = stall(&mut probe, start);
	let resume = missed.saturating_add(BACKOFF);
	assert_eq!(probe.poll_timeout(), Some(resume));

	probe.handle_timeout(resume.saturating_sub(MS));
	assert_eq!(probe.poll_timeout(), Some(resume), "cleared early");
	probe.handle_timeout(resume);
	assert_eq!(probe.poll_timeout(), None, "still due once handled");
	assert!(probe.judge(true, Some(PATH), round(2), resume));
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

/// A small rise at the ceiling still misses when the controller's probe ends.
#[test]
fn small_rise_still_backs_off() {
	let now = Instant::now();
	let mut probe = probe(now);
	attempt(&mut probe, 0, now, PATH);
	let later = now.saturating_add(4 * RTT);
	assert!(probe.judge(true, Some(PATH + 1), round(4), later));
	assert!(!probe.judge(false, Some(PATH + 1), round(4), later));
	assert!(!probe.judge(
		true,
		Some(PATH + 1),
		round(5),
		later.saturating_add(BACKOFF).saturating_sub(MS)
	));
	assert!(probe.judge(true, Some(PATH + 1), round(5), later.saturating_add(BACKOFF)));
}

/// A climb interrupted by the controller can continue on its next probe. Count
/// the whole climb, even when no individual ACK raised the estimate by a quarter.
#[test]
fn controller_ending_a_climb_does_not_add_a_backoff() {
	let now = Instant::now();
	let mut probe = probe(now);
	let resume = stall(&mut probe, now).saturating_add(BACKOFF);
	let start = PATH / 2;
	attempt(&mut probe, 3, resume, start);
	assert!(probe.judge(true, Some(start + start / 8), round(4), resume));
	let raised = start + start.div_ceil(4);
	assert!(!probe.judge(false, Some(raised), round(5), resume));
	assert_eq!(probe.poll_timeout(), None);
	assert!(probe.judge(true, Some(raised), round(6), resume));
	let missed = stall(&mut probe, resume);
	assert_eq!(probe.poll_timeout(), Some(missed.saturating_add(BACKOFF)));
}

/// A raise followed by a dip or a full round at the same rate has already
/// stopped climbing when the controller withdraws headroom.
#[test]
fn controller_ending_a_plateau_still_backs_off() {
	for (rate, ack) in [(PATH - 1, round(1)), (PATH, round(2))] {
		let now = Instant::now();
		let mut probe = probe(now);
		attempt(&mut probe, 0, now, PATH / 2);
		assert!(probe.judge(true, Some(PATH), round(1), now));
		assert!(!probe.judge(false, Some(rate), ack, now));
		assert_eq!(probe.poll_timeout(), Some(now.saturating_add(BACKOFF)));
	}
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
	assert!(!probe.judge(true, Some(TARGET), round(2), now));
	now = stall(&mut probe, now);
	assert!(
		probe.judge(true, Some(PATH), round(2), now.saturating_add(BACKOFF)),
		"the misses before still count"
	);

	now = stall(&mut probe, now.saturating_add(BACKOFF));
	probe.set_target(TARGET);
	assert!(
		!probe.judge(true, Some(PATH), round(2), now),
		"the same target retried at once"
	);
	probe.set_target(2 * TARGET);
	assert!(probe.judge(true, Some(PATH), round(2), now));
}
