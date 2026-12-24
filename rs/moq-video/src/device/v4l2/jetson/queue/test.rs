use super::*;

/// A field the library never wrote can hold anything at all.
#[test]
fn a_buffer_timestamp_survives_any_timeval() {
	let at = |tv_sec, tv_usec| timestamp(libc::timeval { tv_sec, tv_usec });
	assert_eq!(at(12, 345_678), Duration::from_micros(12_345_678));
	// Past `u32::MAX` nanoseconds of microseconds.
	assert_eq!(at(0, 5_000_000), Duration::from_secs(5));
	assert_eq!(at(-1, -1), Duration::ZERO);
}

/// `bytesused` counts from the start of the plane, so a buffer whose header is all it holds is
/// empty.
#[test]
fn a_buffer_with_only_a_header_is_empty() {
	let buffer = |bytesused, data_offset| Dequeued {
		index: 0,
		bytesused,
		data_offset,
		timestamp: Duration::ZERO,
		flags: 0,
	};
	assert!(!buffer(10, 4).is_empty());
	assert!(buffer(4, 4).is_empty());
	assert!(buffer(0, 16).is_empty());
}
