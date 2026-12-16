//! Dense ACK feedback during initial congestion window growth.

use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;
use kongest::{Ack, Acked, Controller, Delivery, Factory, Init, Loss, Lost, Sent, bbr3, cubic};

const MSS: u16 = 1200;
const RTT: Duration = Duration::from_millis(100);

/// Sends a round of at most `cap` packets the window allows, all acknowledged a round trip later
fn round(controller: &mut dyn Controller, delivery: &mut Delivery, now: &mut Instant, cap: u64) {
    let count = (controller.window() / u64::from(MSS)).min(cap);
    let mut acked = Vec::new();
    for i in 1..=count {
        let sent = Sent::new(*now, MSS, i * u64::from(MSS));
        let mut packet = delivery.on_sent(sent);
        controller.on_sent(sent, &mut packet);
        acked.push(Acked::new(*now, MSS, packet));
    }
    *now = now.checked_add(RTT).unwrap();
    let ack = Ack::new(*now, &acked, 0, RTT);
    delivery.on_ack(&ack);
    controller.on_ack(ack, delivery);
}

/// BBR3 stays in Startup while its delivery rate grows, and leaves once a bottleneck holds it
/// flat for three rounds
#[test]
fn bbr3_leaves_startup_at_full_bandwidth() {
    let start = Instant::ZERO;
    let mut bbr = Arc::new(bbr3::Config::default()).build(Init::new(start, MSS, RTT));
    let mut delivery = Delivery::default();
    let mut now = start;
    for _ in 0..4 {
        round(&mut *bbr, &mut delivery, &mut now, u64::MAX);
        assert!(bbr.needs_dense_acks());
    }
    for _ in 0..4 {
        round(&mut *bbr, &mut delivery, &mut now, 40);
    }
    assert!(!bbr.needs_dense_acks());
}

/// Application-limited samples keep BBR3 in Startup, even after window growth stops.
#[test]
fn bbr3_relaxes_dense_acks_during_app_limited_startup() {
    let mut now = Instant::ZERO;
    let mut bbr = Arc::new(bbr3::Config::default()).build(Init::new(now, MSS, RTT));
    let mut delivery = Delivery::default();
    let initial_window = bbr.window();
    for _ in 0..initial_window.div_ceil(u64::from(MSS)) {
        assert!(bbr.needs_dense_acks());
        bbr.on_app_limited(0, &mut delivery);
        round(&mut *bbr, &mut delivery, &mut now, 1);
    }
    assert!(!bbr.needs_dense_acks());

    // A non-application-limited round resets the count even after window growth stops.
    round(&mut *bbr, &mut delivery, &mut now, 1);
    assert!(bbr.needs_dense_acks());
    for dense in [true, true, false] {
        bbr.on_app_limited(0, &mut delivery);
        round(&mut *bbr, &mut delivery, &mut now, 1);
        assert_eq!(bbr.needs_dense_acks(), dense);
    }

    // Window pressure matters in both the current round and the previous one.
    bbr.on_cwnd_limited();
    assert!(bbr.needs_dense_acks());
    for dense in [true, false] {
        bbr.on_app_limited(0, &mut delivery);
        round(&mut *bbr, &mut delivery, &mut now, 1);
        assert_eq!(bbr.needs_dense_acks(), dense);
    }
}

/// CUBIC is in slow start until its first congestion event, and back in it when that event proves
/// spurious and restores the unbounded slow start threshold
#[test]
fn cubic_leaves_slow_start_at_first_loss() {
    let start = Instant::ZERO;
    let mut cubic = Arc::new(cubic::Config::default()).build(Init::new(start, MSS, RTT));
    let mut delivery = Delivery::default();
    let mut now = start;
    round(&mut *cubic, &mut delivery, &mut now, u64::MAX);
    assert!(cubic.needs_dense_acks());

    let sent = Sent::new(now, MSS, u64::from(MSS));
    let packet = delivery.on_sent(sent);
    let lost = [Lost::new(now, MSS, packet)];
    let loss = Loss::new(now, &lost, 0);
    delivery.on_loss(&loss);
    cubic.on_loss(loss, &delivery);
    assert!(!cubic.needs_dense_acks());

    cubic.on_spurious_loss();
    assert_eq!(cubic.metrics().ssthresh, Some(u64::MAX));
    assert!(cubic.needs_dense_acks());
}
