//! A delivery-rate controller outside kongest builds its samples from the public [`Delivery`]
//! counters and [`kongest::Packet`] stamps alone, and they match the rate BBR3 estimates.

use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;
use kongest::{Ack, Acked, Delivery, Factory, Init, Sent, bbr3};

const MSS: u16 = 1200;
const RTT: Duration = Duration::from_millis(100);

/// equivalent to the draft's GenerateRateSample, from public inputs only: bytes delivered since
/// the newest acknowledged packet was sent, over the longer of its send and ACK intervals.
/// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#section-4.1.2.3>
fn delivery_rate(delivery: &Delivery, ack: &Ack<'_>) -> Option<f64> {
    let newest = ack.packets.iter().max_by_key(|acked| acked.sent)?;
    let stamp = newest.packet;
    let send_elapsed = newest.sent.saturating_duration_since(stamp.first_send_time);
    let ack_elapsed = ack.now.saturating_duration_since(stamp.delivered_time);
    let interval = Ord::max(send_elapsed, ack_elapsed);
    let delivered = delivery.delivered() - stamp.delivered;
    Some(delivered as f64 / interval.as_secs_f64())
}

/// Each round sends what BBR3's window allows from an empty flight, and one ACK a round trip
/// later acknowledges it all, so Startup's growing window makes each round's sample the largest
/// so far, which BBR3 reports as its estimate.
#[test]
fn outside_rate_matches_bbr3() {
    let start = Instant::ZERO;
    let mut bbr = Arc::new(bbr3::Config::default()).build(Init::new(start, MSS, RTT));
    let mut delivery = Delivery::default();

    let mut now = start;
    let mut total = 0;
    for round in 0..6 {
        let count = bbr.window() / u64::from(MSS);
        let mut acked = Vec::new();
        for i in 1..=count {
            let sent = Sent::new(now, MSS, i * u64::from(MSS));
            let mut packet = delivery.on_sent(sent);
            bbr.on_sent(sent, &mut packet);
            acked.push(Acked::new(now, MSS, packet));
        }

        now = now.checked_add(RTT).unwrap();
        let ack = Ack::new(now, &acked, 0, RTT);
        delivery.on_ack(&ack);
        let expected = delivery_rate(&delivery, &ack).unwrap().round();
        bbr.on_ack(ack, &mut delivery);

        total += count * u64::from(MSS);
        assert_eq!(delivery.delivered(), total);
        let estimate = bbr.metrics().bandwidth_estimate.unwrap();
        assert_eq!(
            estimate as f64, expected,
            "round {round} sent {count} packets"
        );
    }
}
