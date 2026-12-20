use moq_net::{TimeOverflow, Timescale, Timestamp};

use super::{NINETY_KHZ as TICKS, ticks};

#[test]
fn converts_rounding_down() {
	assert_eq!(ticks(Timestamp::from_millis(1_000).unwrap(), TICKS), Ok(90_000));
	// Straight from the source scale: eight 48 kHz samples are exactly 15 ticks, which a detour
	// through whole nanoseconds would floor to 14.
	assert_eq!(ticks(Timestamp::from_scale(8, 48_000).unwrap(), TICKS), Ok(15));
	assert_eq!(ticks(Timestamp::from_micros(11).unwrap(), TICKS), Ok(0));
	assert_eq!(ticks(Timestamp::from_micros(12).unwrap(), Timescale::MILLI), Ok(0));
}

/// A timestamp near the largest one holds stays exact at its own scale, and one whose finer ticks
/// pass it is refused rather than wrapped into a small time.
#[test]
fn refuses_ticks_past_a_timestamp() {
	// A timestamp holds up to 2^61 - 1, so `u64::MAX` itself never reaches a conversion.
	assert!(Timestamp::from_scale(u64::MAX, 90_000).is_err());
	let largest = (1 << 61) - 1;
	assert_eq!(
		ticks(Timestamp::from_scale(largest, 90_000).unwrap(), TICKS),
		Ok(largest)
	);
	assert_eq!(
		ticks(Timestamp::from_scale(largest, 1).unwrap(), TICKS),
		Err(TimeOverflow)
	);
	assert_eq!(
		ticks(Timestamp::from_secs(largest).unwrap(), Timescale::MILLI),
		Err(TimeOverflow)
	);
	// The largest whole second that fits 90 kHz, and the one past it.
	let fits = largest / 90_000;
	assert_eq!(ticks(Timestamp::from_secs(fits).unwrap(), TICKS), Ok(fits * 90_000));
	assert_eq!(ticks(Timestamp::from_secs(fits + 1).unwrap(), TICKS), Err(TimeOverflow));
}

#[test]
fn refuses_unscaled() {
	assert_eq!(ticks(Timestamp::unscaled(7), TICKS), Err(TimeOverflow));
}
