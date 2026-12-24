use super::*;

/// Any whole seconds up to 255: the liveness steps only add, compare and halve spans, so finer or
/// longer ones order no differently and only cost the solver nanosecond carries
fn any_duration() -> Duration {
	Duration::from_secs(kani::any::<u8>().into())
}

fn any_instant() -> Instant {
	Instant::ZERO.saturating_add(any_duration())
}

#[kani::proof]
fn probe_precedes_stale() {
	let share: u64 = kani::any();
	kani::assume(share <= Jitter::MAX);
	let interval: u64 = kani::any();
	let probe = Jitter(share).probe_nanos(interval);
	assert!(probe <= interval && interval - probe <= interval / 8);
	assert!(u128::from(probe) * 2 <= u128::from(interval) * u128::from(STALE_INTERVALS));
}

#[kani::proof]
fn outbound_deadlines_and_recovery() {
	let interval = any_duration();
	kani::assume(!interval.is_zero());
	let acked = any_instant();
	let sent = any_instant();
	let now = any_instant();
	kani::assume(acked <= sent && sent <= now);
	let mut live = Liveness::new(acked);
	assert_eq!(live.wants_proof(sent, interval), sent - acked >= interval / 2);
	assert_eq!(live.outbound_due(interval), acked.checked_add(interval));
	live.on_sent(sent);
	live.on_sent(now);
	assert_eq!(live.outbound_due(interval), sent.checked_add(interval));
	live.heard = now;
	assert_eq!(live.stale_deadline(interval), sent.checked_add(stale_after(interval)));
	assert!(!live.wants_proof(now, interval));
	if now - sent >= stale_after(interval) {
		// Silence may have expired first, or both deadlines may be overdue.
		live.on_timeout(if kani::any() { sent } else { now }, interval);
		assert!(!live.on_heard(now, interval));
		assert!(!live.on_heard(now, interval));
		assert!(live.is_stale());
		assert_eq!(live.stale_deadline(interval), None);
		assert_eq!(live.outbound_due(interval), sent.checked_add(interval));
	}
	let remaining = kani::any();
	live.on_ack_progress(now, now, true, remaining);
	assert!(!live.is_stale());
	assert_eq!(live.stale_deadline(interval), now.checked_add(stale_after(interval)));
	if let Some(next) = now.checked_add(interval) {
		assert_eq!(live.wants_proof(next, interval), !remaining);
	}
}

/// Another path's ACK leaves an idle data path's probe due when it was, and an ACK of something the
/// peer heard before a stretch went unanswered changes nothing
#[kani::proof]
fn stale_evidence_is_not_progress() {
	let interval = any_duration();
	kani::assume(!interval.is_zero());
	let (acked, heard_us, sent, now) = (any_instant(), any_instant(), any_instant(), any_instant());
	kani::assume(acked <= sent && sent <= now && heard_us <= now);
	let remaining = kani::any();

	let mut idle = Liveness::new(acked);
	idle.on_ack_progress(now, heard_us, false, remaining);
	assert_eq!(idle.outbound_due(interval), acked.checked_add(interval));

	let mut live = Liveness::new(acked);
	live.on_sent(sent);
	live.heard = now;
	if kani::any() {
		live.on_timeout(now, interval);
	}
	let (stale, due) = (live.is_stale(), live.outbound_due(interval));
	let recovered = live.on_ack_progress(now, heard_us, kani::any(), remaining);
	if heard_us < sent {
		assert!(!recovered);
		assert_eq!((live.is_stale(), live.outbound_due(interval)), (stale, due));
	} else {
		assert!(!live.is_stale() && recovered == stale);
	}
}
