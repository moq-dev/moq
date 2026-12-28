use super::*;

#[test]
fn clock_timestamps_round_trip_whole_millis_from_their_own_zero() {
	for millis in [0, 1, 1_700_000_000_123, u64::MAX / 1_000_000] {
		let elapsed = Duration::from_millis(millis);
		let instant = Instant::ZERO.checked_add(elapsed).unwrap();
		let wall = Wall::UNIX_EPOCH + elapsed;
		let monotonic = Timestamp::from_instant(instant).unwrap();
		let unix = Timestamp::from_wall(wall).unwrap();
		assert_eq!(monotonic, Timestamp::from_millis(millis).unwrap());
		assert_eq!(unix, monotonic);
		assert_eq!(Instant::ZERO.checked_add(monotonic.try_into().unwrap()), Some(instant));
		assert_eq!(Wall::UNIX_EPOCH + Duration::try_from(unix).unwrap(), wall);
	}
}

#[test]
fn clock_timestamps_round_down_even_at_the_last_nanosecond() {
	let last = Duration::from_nanos(u64::MAX);
	let expected = Timestamp::from_millis(u64::MAX / 1_000_000).unwrap();
	assert_eq!(
		Timestamp::from_instant(Instant::ZERO.saturating_add(last)),
		Ok(expected)
	);
	assert_eq!(Timestamp::from_wall(Wall::UNIX_EPOCH + last), Ok(expected));
}

#[test]
fn duration_timestamps_round_trip_through_the_nanosecond_limit() {
	for nanos in [0, 1, MAX_TIMESTAMP] {
		let elapsed = Duration::from_nanos(nanos);
		let timestamp = Timestamp::from_duration(elapsed).unwrap();
		assert_eq!(timestamp.scale(), Some(Timescale::NANO));
		assert_eq!(Duration::try_from(timestamp).unwrap(), elapsed);
	}
	assert!(Timestamp::from_duration(Duration::from_nanos(MAX_TIMESTAMP + 1)).is_err());
	assert!(Timestamp::from_duration(Duration::MAX).is_err());
}

#[test]
fn test_from_secs() {
	let time = Timestamp::from_secs(5).unwrap();
	assert_eq!(time.scale(), Some(Timescale::SECOND));
	assert_eq!(time.as_secs().unwrap(), 5);
	assert_eq!(time.as_millis().unwrap(), 5000);
	assert_eq!(time.as_micros().unwrap(), 5_000_000);
	assert_eq!(time.as_nanos().unwrap(), 5_000_000_000);
}

#[test]
fn test_from_millis() {
	let time = Timestamp::from_millis(5000).unwrap();
	assert_eq!(time.scale(), Some(Timescale::MILLI));
	assert_eq!(time.as_secs().unwrap(), 5);
	assert_eq!(time.as_millis().unwrap(), 5000);
}

#[test]
fn test_from_micros() {
	let time = Timestamp::from_micros(5_000_000).unwrap();
	assert_eq!(time.scale(), Some(Timescale::MICRO));
	assert_eq!(time.as_secs().unwrap(), 5);
	assert_eq!(time.as_micros().unwrap(), 5_000_000);
}

#[test]
fn test_from_nanos() {
	let time = Timestamp::from_nanos(5_000_000_000).unwrap();
	assert_eq!(time.scale(), Some(Timescale::NANO));
	assert_eq!(time.as_secs().unwrap(), 5);
	assert_eq!(time.as_nanos().unwrap(), 5_000_000_000);
}

#[test]
fn test_timescale_new_rejects_zero_and_overflow() {
	assert!(Timescale::new(0).is_err());
	assert!(Timescale::new(1).is_ok());
	assert_eq!(Timescale::new(1).unwrap(), Timescale::SECOND);
	assert_eq!(Timescale::new(1_000).unwrap(), Timescale::MILLI);

	// Above the QUIC varint range.
	assert!(Timescale::new(1u64 << 62).is_err());
	// Right at the top of the varint range is still valid.
	assert!(Timescale::new((1u64 << 62) - 1).is_ok());
}

/// A timestamp is refused where any version could not carry it as a group's first frame,
/// which lite-05/06 zigzag from zero into a QUIC varint.
#[test]
fn test_timestamp_fits_a_lite06_first_frame() {
	let max = Timestamp::new(MAX_TIMESTAMP, Timescale::MICRO).unwrap();
	assert!(crate::coding::varint::zigzag(max.value() as i64) <= MAX_QUIC);

	for value in [MAX_TIMESTAMP + 1, MAX_QUIC] {
		assert!(Timestamp::from_micros(value).is_err(), "{value}");
	}
	assert!(max.checked_add(Timestamp::from_micros(1).unwrap()).is_err());
	assert!(max.convert(Timescale::NANO).is_err());
	assert!(Timestamp::try_from(std::time::Duration::from_nanos(MAX_TIMESTAMP + 1)).is_err());
}

#[test]
fn test_timescale_try_from_nonzero_enforces_varint() {
	use std::num::NonZero;

	assert_eq!(
		Timescale::try_from(NonZero::new(1).unwrap()).unwrap(),
		Timescale::SECOND
	);
	assert_eq!(
		Timescale::try_from(NonZero::new((1u64 << 62) - 1).unwrap())
			.unwrap()
			.as_u64(),
		(1u64 << 62) - 1
	);
	assert!(Timescale::try_from(NonZero::new(1u64 << 62).unwrap()).is_err());
	assert!(Timescale::try_from(NonZero::new(u64::MAX).unwrap()).is_err());
}

#[test]
fn test_convert_to_finer() {
	let time_ms = Timestamp::from_millis(5000).unwrap();
	let time_us = time_ms.convert(Timescale::MICRO).unwrap();
	assert_eq!(time_us.scale(), Some(Timescale::MICRO));
	assert_eq!(time_us.as_micros().unwrap(), 5_000_000);
}

#[test]
fn test_convert_to_coarser() {
	let time_ms = Timestamp::from_millis(5000).unwrap();
	let time_s = time_ms.convert(Timescale::SECOND).unwrap();
	assert_eq!(time_s.scale(), Some(Timescale::SECOND));
	assert_eq!(time_s.as_secs().unwrap(), 5);
}

#[test]
fn test_convert_precision_loss() {
	// 1234 ms = 1.234 s, rounds down to 1 s
	let time_ms = Timestamp::from_millis(1234).unwrap();
	let time_s = time_ms.convert(Timescale::SECOND).unwrap();
	assert_eq!(time_s.as_secs().unwrap(), 1);
}

#[test]
fn test_convert_roundtrip() {
	let original = Timestamp::from_millis(5000).unwrap();
	let as_micros = original.convert(Timescale::MICRO).unwrap();
	let back = as_micros.convert(Timescale::MILLI).unwrap();
	assert_eq!(original.value(), back.value());
	assert_eq!(original.scale(), back.scale());
}

#[test]
fn test_convert_same_scale() {
	let time = Timestamp::from_millis(5000).unwrap();
	let converted = time.convert(Timescale::MILLI).unwrap();
	assert_eq!(time, converted);
}

#[test]
fn test_add_same_scale() {
	let a = Timestamp::from_millis(1000).unwrap();
	let b = Timestamp::from_millis(2000).unwrap();
	let c = a.checked_add(b).unwrap();
	assert_eq!(c.as_millis().unwrap(), 3000);
	assert_eq!(c.scale(), Some(Timescale::MILLI));
}

#[test]
fn test_add_mismatched_scale() {
	let a = Timestamp::from_millis(1000).unwrap();
	let b = Timestamp::from_micros(1000).unwrap();
	assert!(a.checked_add(b).is_err());
}

#[test]
fn test_new_const_matches_fallible() {
	const C: Timestamp = Timestamp::new_const(42, Timescale::MICRO);
	assert_eq!(C, Timestamp::new(42, Timescale::MICRO).unwrap());
}

#[test]
fn test_zero_is_scale_aware() {
	// ZERO is second-scale. is_zero() sees the value regardless of scale, but
	// equality is structural, so it's not interchangeable with 0 at another scale.
	assert!(Timestamp::ZERO.is_zero());
	let zero_ms = Timestamp::from_millis(0).unwrap();
	assert!(zero_ms.is_zero());
	assert_ne!(Timestamp::ZERO, zero_ms);
	assert_ne!(Timestamp::ZERO.partial_cmp(&zero_ms), Some(std::cmp::Ordering::Equal));
}

#[test]
fn test_sub_underflow() {
	let a = Timestamp::from_millis(1000).unwrap();
	let b = Timestamp::from_millis(2000).unwrap();
	assert!(a.checked_sub(b).is_err());
}

#[test]
fn test_ordering_same_scale() {
	let a = Timestamp::from_secs(1).unwrap();
	let b = Timestamp::from_secs(2).unwrap();
	assert!(a < b);
	assert!(b > a);
}

#[test]
fn test_ordering_across_known_scales() {
	// Cross-scale ordering normalizes to a common scale.
	let one_sec = Timestamp::from_secs(1).unwrap();
	let two_ms = Timestamp::from_millis(2).unwrap();
	assert!(one_sec > two_ms);
	assert!(two_ms < one_sec);

	// Temporally-equivalent timestamps with different representations are NOT
	// Equal under cmp: derived Eq compares fields, and Ord must agree.
	let one_sec_b = Timestamp::from_millis(1000).unwrap();
	assert_ne!(one_sec.partial_cmp(&one_sec_b), Some(std::cmp::Ordering::Equal));
	assert_ne!(one_sec, one_sec_b);
	assert_eq!(one_sec.partial_cmp(&one_sec), Some(std::cmp::Ordering::Equal));

	// Mixed-scale sort lands in correct temporal order.
	let mut items = [
		Timestamp::from_secs(2).unwrap(),
		Timestamp::from_millis(500).unwrap(),
		Timestamp::from_micros(1_500_000).unwrap(),
	];
	items.sort_by(|a, b| a.partial_cmp(b).unwrap());
	assert_eq!(items[0], Timestamp::from_millis(500).unwrap());
	assert_eq!(items[1], Timestamp::from_micros(1_500_000).unwrap());
	assert_eq!(items[2], Timestamp::from_secs(2).unwrap());
}

#[test]
fn test_duration_conversion() {
	let duration = std::time::Duration::from_secs(5);
	let time: Timestamp = duration.try_into().unwrap();
	assert_eq!(time.scale(), Some(Timescale::NANO));
	assert_eq!(time.as_secs().unwrap(), 5);

	let duration_back: std::time::Duration = time.try_into().unwrap();
	assert_eq!(duration_back.as_secs(), 5);
}

#[test]
fn test_debug_format_units() {
	let t = Timestamp::from_millis(100_000).unwrap();
	assert_eq!(format!("{:?}", t), "100s");

	let t = Timestamp::from_millis(100).unwrap();
	assert_eq!(format!("{:?}", t), "100ms");

	let t = Timestamp::from_micros(1500).unwrap();
	assert_eq!(format!("{:?}", t), "1500µs");

	let t = Timestamp::from_micros(1000).unwrap();
	assert_eq!(format!("{:?}", t), "1ms");
}

/// A scale-less key carries no time: anything needing a scale fails, it orders only
/// against other keys, and arithmetic stays among keys.
#[test]
fn test_unscaled_has_no_time() {
	let key = Timestamp::unscaled(7);
	assert_eq!((key.value(), key.scale()), (7, None));
	assert!(key.convert(Timescale::MILLI).is_err());
	assert!(key.as_millis().is_err());
	assert!(key.as_secs().is_err());
	assert!(std::time::Duration::try_from(key).is_err());
	// A key spans every group key, past where a time stops.
	assert_eq!(Timestamp::unscaled(u64::MAX - 1).value(), u64::MAX - 1);
	assert!(
		Timestamp::unscaled(u64::MAX)
			.checked_add(Timestamp::unscaled(1))
			.is_err()
	);

	let millis = Timestamp::from_millis(7).unwrap();
	assert_ne!(key, millis);
	assert_eq!(key.partial_cmp(&millis), None);
	assert_eq!(millis.partial_cmp(&key), None, "incomparable either way");
	assert!(key.checked_add(millis).is_err());

	let next = Timestamp::unscaled(8);
	assert!(key < next);
	assert_eq!(key.checked_add(Timestamp::unscaled(1)).unwrap(), next);
	assert_eq!(format!("{key:?}"), "#7");
}

#[test]
fn test_custom_scale_convert() {
	// 120 units at 60Hz = 2 seconds, expressed at 1000Hz = 2000 ms.
	let scale_60 = Timescale::new(60).unwrap();
	let t = Timestamp::new(120, scale_60)
		.unwrap()
		.convert(Timescale::MILLI)
		.unwrap();
	assert_eq!(t.scale(), Some(Timescale::MILLI));
	assert_eq!(t.as_millis().unwrap(), 2000);
}
