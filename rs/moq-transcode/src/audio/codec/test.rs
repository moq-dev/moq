use super::*;

/// AudioToolbox primes for 2112 samples, two whole packets and part of a third.
/// Whole priming packets disappear, and the remainder never wraps below zero.
#[test]
fn aac_priming_at_the_origin_and_later() {
	for (anchor, first) in [(0, 0), (1, 0), (100_000, 98_666)] {
		let mut clock = Clock::new(Timestamp::from_micros(anchor).unwrap(), 48_000);
		assert_eq!(clock.packet_time(1024, 2112).unwrap(), None);
		assert_eq!(clock.packet_time(1024, 2112).unwrap(), None);
		let start = clock.packet_time(1024, 2112).unwrap().unwrap().value();
		assert_eq!(start, first);
		let next = clock.packet_time(1024, 2112).unwrap().unwrap().value();
		assert_eq!(next - start, 21_334);
		let end = Timestamp::from_micros(anchor + 20_000).unwrap();
		for (frames, cap) in [(960, None), (1024, Some(end))] {
			let stop = clock.stop(frames, 1024, 2112, cap).unwrap();
			assert_eq!(stop.value() - start, 21_334);
		}
	}
}
