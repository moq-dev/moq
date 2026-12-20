use super::*;

#[test]
fn waiting_earns_an_oversized_packet_but_idle_does_not() {
    let mut p = Pacer::new(8_000, Duration::from_millis(100), Instant::ZERO);
    let now = Instant::ZERO.saturating_add(Duration::from_secs(5));
    assert!(!p.take(300, now));
    let due = now.saturating_add(Duration::from_millis(200));
    assert_eq!(p.ready_at(300, now), Some(due));
    assert!(!p.take(300, due.saturating_sub(Duration::from_nanos(1))));
    assert!(p.take(300, due));
    assert_eq!(p.available(due), 0);
    assert_eq!(p.available(due.saturating_add(Duration::from_secs(5))), 100);
}

#[test]
fn changing_rate_never_refills_retroactively() {
    let start = Instant::ZERO;
    let mut p = Pacer::new(1, Duration::from_secs(8), start);
    assert!(p.take(1, start));
    let at = |i| start.saturating_add(Duration::from_millis(i));
    for i in 1..=4000 {
        assert_eq!(p.ready_at(1, at(i)), Some(at(8000)));
    }
    p.set(8, Duration::from_secs(1), at(4000));
    assert_eq!(p.ready_at(1, at(4000)), Some(at(4500)));
    assert!(p.take(1, at(4500)));
    p.set(0, Duration::from_secs(1), at(5500));
    assert_eq!(p.ready_at(1, at(6000)), None);
    p.set(8000, Duration::ZERO, at(7000));
    assert_eq!(p.ready_at(1, at(7000)), Some(at(7001)));
    assert!(p.take(1, at(7001)));
}

#[test]
fn packet_trains_respect_the_envelope_in_every_interval() {
    for bps in [8000, 15_001, 1_000_000] {
        let mut p = Pacer::new(bps, Duration::from_secs(1), Instant::ZERO);
        let mut sent = 0u128;
        let mut starts = Vec::new();
        for i in 0..500u64 {
            let elapsed = Duration::from_micros(i * 11_111);
            let now = Instant::ZERO.saturating_add(elapsed);
            starts.push((elapsed, sent));
            let bytes = i * 113 % 997 + 1;
            if p.take(bytes, now) {
                sent += u128::from(bytes);
            }
            for &(at, before) in &starts {
                assert!(
                    (sent - before) * BYTE
                        <= u128::from(bps) * (elapsed - at + Duration::from_secs(1)).as_nanos()
                );
            }
        }
        assert!(sent > u128::from(bps / 8));
    }
}

#[test]
fn oversized_credit_belongs_only_to_the_reserved_size() {
    let mut p = Pacer::new(8000, Duration::from_millis(100), Instant::ZERO);
    let due = p.ready_at(300, Instant::ZERO).unwrap();
    assert!(!p.take(200, due));
    assert_eq!(p.available(due), 100);
    assert!(p.take(300, due));
}

#[test]
fn cancel_clamps_earned_and_future_credit() {
    let mut p = Pacer::new(8000, Duration::from_millis(100), Instant::ZERO);
    let due = p.ready_at(300, Instant::ZERO).unwrap();
    assert_eq!(p.available(due), 100);
    p.cancel_wait();
    assert!(!p.take(300, due));
    assert!(p.take(100, due));
    assert!(!p.take(1, due));
    assert!(!p.take(300, due.saturating_add(Duration::from_secs(1))));
}

#[test]
fn full_width_packets_and_deadlines_do_not_wrap() {
    let mut p = Pacer::new(1, Duration::ZERO, Instant::ZERO);
    assert_eq!(p.ready_at(u64::MAX, Instant::ZERO), None);
    p.set(u64::MAX, Duration::ZERO, Instant::ZERO);
    let due = Instant::ZERO.saturating_add(Duration::from_secs(8));
    assert_eq!(p.ready_at(u64::MAX, Instant::ZERO), Some(due));
    assert!(p.take(u64::MAX, due));
    assert!(!p.take(1, due));
    let mut p = Pacer::new(u64::MAX, Duration::MAX, Instant::ZERO);
    assert!(p.take(u64::MAX, Instant::ZERO.saturating_add(Duration::MAX)));
}

#[test]
fn preempting_packets_cannot_drain_reserved_credit() {
    let mut p = Pacer::new(8000, Duration::from_millis(100), Instant::ZERO);
    let due = p.ready_at(300, Instant::ZERO).unwrap();
    assert!(p.take(100, due));
    assert!(!p.take(1, due));
    let next = due.saturating_add(Duration::from_millis(100));
    assert_eq!(p.ready_at(300, due), Some(next));
    assert!(p.take(300, next));
}

#[test]
fn waiting_for_normal_credit_preserves_suspended_excess() {
    let mut p = Pacer::new(8000, Duration::from_millis(100), Instant::ZERO);
    let at = |ms| Instant::ZERO.saturating_add(Duration::from_millis(ms));
    assert_eq!(p.ready_at(300, at(0)), Some(at(200)));
    p.preempt(at(120));
    assert!(p.take(80, at(120)));
    p.cancel_wait();
    p.preempt(at(121));
    assert_eq!(p.ready_at(80, at(121)), Some(at(180)));
    assert!(p.take(80, at(180)));
    p.cancel_wait();
    assert_eq!(p.ready_at(300, at(180)), Some(at(360)));
    assert!(p.take(300, at(360)));
}
