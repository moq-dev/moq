use super::*;
use crate::{Acked, Lost};

// Induction step for arbitrary ACK and loss batches. Each packet advances
// exactly one counter and its stamp captures the state before the advance.
#[kani::proof]
#[kani::unwind(2)]
fn delivery_counters() {
    let delivered: u64 = kani::any();
    let lost: u64 = kani::any();
    let mut d = Delivery {
        delivered,
        lost,
        ..Default::default()
    };
    let now = Instant::ZERO;
    let bytes: u16 = kani::any();
    let flight: u64 = kani::any();
    d.mark_app_limited(flight);
    assert_eq!(d.app_limited, delivered.saturating_add(flight).max(1));
    let stamp = d.on_sent(Sent::new(now, bytes, flight));
    assert_eq!(stamp.delivered, delivered);
    assert_eq!(stamp.lost, lost);
    assert_eq!(u64::from(stamp.tx_in_flight), flight.min(u32::MAX.into()));
    if kani::any() {
        let packet = Acked::new(now, bytes, stamp);
        d.on_ack(&Ack::new(now, &[packet], 0, Duration::ZERO));
        assert_eq!(d.delivered(), delivered.saturating_add(bytes.into()));
        assert_eq!(d.lost(), lost);
    } else {
        let packet = Lost::new(now, bytes, stamp);
        d.on_loss(&Loss::new(now, &[packet], 0));
        assert_eq!(d.delivered(), delivered);
        assert_eq!(d.lost(), lost.saturating_add(bytes.into()));
    }
}
