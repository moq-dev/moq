//! Drive the public controller interface, including the transport's Delivery stamps.
use super::*;

fn acknowledge(controller: &mut dyn Controller, bytes: u16, elapsed: Duration, received: Duration) {
    let mut delivery = Delivery::default();
    let sent = Sent::new(Instant::ZERO, bytes, bytes.into());
    let mut stamp = delivery.on_sent(sent);
    controller.on_sent(sent, &mut stamp);
    let mut packet = Acked::new(sent.now, bytes, stamp);
    packet.received = Some(received);
    let packets = [packet];
    let ack = Ack::new(sent.now.saturating_add(elapsed), &packets, 0, elapsed);
    delivery.on_ack(&ack);
    controller.on_ack(ack, &mut delivery);
    assert_eq!(delivery.delivered(), u64::from(bytes));
}

#[test]
fn cubic_ack_at_window_ceiling() {
    let mut config = cubic::Config::default();
    config.initial_window(u64::MAX - 1);
    let rtt = Duration::from_millis(20);
    let mut controller = Arc::new(config).build(Init::new(Instant::ZERO, 1200, rtt));
    acknowledge(&mut *controller, 1200, rtt, rtt);
    assert_eq!(controller.window(), u64::MAX);
}

#[test]
fn bbr_ack_at_window_ceiling() {
    let mut config = bbr3::Config::default();
    config.initial_window(u64::MAX - 1);
    let rtt = Duration::from_millis(20);
    let mut controller = Arc::new(config).build(Init::new(Instant::ZERO, 1200, rtt));
    acknowledge(&mut *controller, 1200, rtt, rtt);
    assert_eq!(controller.window(), u64::MAX);
}

#[test]
fn delivery_counter_ceiling() {
    let mut delivery = Delivery {
        delivered: u64::MAX - 1,
        ..Default::default()
    };
    let sent = Sent::new(Instant::ZERO, 1200, 1200);
    let packet = Acked::new(sent.now, sent.bytes, delivery.on_sent(sent));
    delivery.on_ack(&Ack::new(sent.now, &[packet], 0, Duration::ZERO));
    assert_eq!(delivery.delivered(), u64::MAX);
}

#[test]
fn loss_counter_ceiling() {
    let mut delivery = Delivery {
        lost: u64::MAX - 1,
        ..Default::default()
    };
    let sent = Sent::new(Instant::ZERO, 1200, 1200);
    let packet = Lost::new(sent.now, sent.bytes, delivery.on_sent(sent));
    delivery.on_loss(&Loss::new(sent.now, &[packet], 0));
    assert_eq!(delivery.lost(), u64::MAX);
}

#[test]
fn application_limit_ceiling() {
    let mut delivery = Delivery {
        delivered: u64::MAX - 1,
        ..Default::default()
    };
    delivery.mark_app_limited(1200);
    assert!(delivery.is_app_limited());
    assert_eq!(delivery.app_limited, u64::MAX);
}

#[test]
fn ce_before_first_delivery_keeps_initial_pacing() {
    let now = Instant::ZERO;
    let mut controller = Arc::new(bbr3::Config::kbr()).build(Init::new(now, 1200, Duration::ZERO));
    let initial = controller.metrics().pacing_rate;
    assert!(initial.is_some_and(|rate| rate > 0));
    controller.on_ce(Ce::new(now, now));
    assert_eq!(controller.metrics().pacing_rate, initial);
}
