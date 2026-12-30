use super::*;

#[test]
fn vbr_publishes_zero_once_and_survives_reuse() {
	for initial in [None, Some(0), Some(2_499_999)] {
		let mut meter = Meter::measured(initial);
		assert_eq!(meter.published(), initial);
		let mut count = 1;
		assert!(!meter.pcr(0, count));
		// Four half-second samples, with alternating bursts of traffic.
		let mut changes = Vec::new();
		for i in 0..240 {
			count += if (i / 7) % 2 == 0 { 10 } else { 60 };
			if meter.pcr((i + 1) * 450_000, count) {
				changes.push((i, meter.published()));
			}
		}
		if initial == Some(0) {
			assert!(changes.is_empty());
		} else {
			assert_eq!(changes, [(119, Some(0))]);
		}
		meter.discontinuity();
		assert_eq!(meter.published(), Some(0));
		assert_eq!(meter.constant(), None);
		assert!(!meter.pcr(0, count + 1));
		for i in 1..=76 {
			assert_eq!(meter.pcr(i * 714_701, count + 1 + i * 44), i == 76);
		}
		assert_eq!(meter.published(), Some(2_499_999));
	}
}
