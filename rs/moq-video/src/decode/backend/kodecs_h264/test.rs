use super::*;
use crate::decode::conformance::{AccessUnit, BUFFERED_IDR, PARTIAL_P, split};

fn at(millis: u64) -> Timestamp {
	Timestamp::from_millis(millis).unwrap()
}

/// I P P P I, one slice each.
fn sequence() -> Vec<AccessUnit> {
	split(include_bytes!("../../test_data/seq_64x64_pattern_5f.h264"))
}

/// Where the second slice of [`BUFFERED_IDR`] starts, start code included.
fn second_slice() -> usize {
	BUFFERED_IDR
		.windows(4)
		.rposition(|window| window == [0, 0, 1, 0x65])
		.unwrap()
}

/// Submits an access unit that costs its picture and nothing else.
fn lose(decoder: &mut KodecsH264, access_unit: impl Into<Bytes>, timestamp: Timestamp, keyframe: bool) {
	let lost = decoder.missing;
	assert!(
		decoder
			.decode_all(access_unit.into(), timestamp, keyframe)
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.missing, lost + 1);
}

/// The two-slice keyframe decodes whole, at its own timestamp.
fn recovers(decoder: &mut KodecsH264, timestamp: Timestamp) {
	let mut frames = decoder
		.decode_all(Bytes::from_static(BUFFERED_IDR), timestamp, true)
		.unwrap();
	frames.extend(decoder.flush_all().unwrap());
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, timestamp);
	assert_eq!(decoder.missing, 0);
}

#[test]
fn missing_reference_recovers_at_the_next_keyframe() {
	let units = sequence();
	let mut decoder = KodecsH264::new();
	assert_eq!(
		decoder.decode_all(units[0].payload.clone(), at(0), true).unwrap().len(),
		1
	);
	// The first P picture never arrives, so the two behind it have no reference.
	lose(&mut decoder, units[2].payload.clone(), at(2), false);
	lose(&mut decoder, units[3].payload.clone(), at(3), false);
	let frames = decoder.decode_all(units[4].payload.clone(), at(4), true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, at(4));
	assert_eq!(decoder.missing, 0);
}

#[test]
fn damaged_later_slice_loses_the_picture() {
	let second = second_slice();
	// Cut in the slice's data, and in its header, which leaves the picture open.
	for end in [BUFFERED_IDR.len() - 4, second + 4] {
		let mut decoder = KodecsH264::new();
		lose(&mut decoder, &BUFFERED_IDR[..end], at(1), true);
		lose(&mut decoder, PARTIAL_P, at(2), false);
		recovers(&mut decoder, at(3));
	}
}

/// The decoder learns that a picture's last slice is missing only from the next
/// picture's first slice, which must not cost that picture too.
#[test]
fn missing_last_slice_spares_the_next_picture() {
	let mut decoder = KodecsH264::new();
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	assert!(decoder.decode_all(partial, at(1), true).unwrap().is_empty());
	assert!(
		decoder
			.decode_all(Bytes::from_static(BUFFERED_IDR), at(2), true)
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.missing, 1);
	assert!(!decoder.keyframe_lost);
	let frames = decoder.flush_all().unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, at(2));
}

#[test]
fn flush_clears_damage() {
	let second = second_slice();
	for end in [second, second + 4, BUFFERED_IDR.len() - 4] {
		let mut decoder = KodecsH264::new();
		let damaged = Bytes::from_static(&BUFFERED_IDR[..end]);
		assert!(decoder.decode_all(damaged, at(1), true).unwrap().is_empty());
		assert!(decoder.flush_all().unwrap().is_empty());
		assert!(decoder.missing > 0);
		recovers(&mut decoder, at(1));
	}
}

#[test]
fn unsupported_stream_fails_until_flushed() {
	// Data partition B, which only the Extended profile codes.
	const PARTITION: &[u8] = b"\0\0\0\x01\x63\x80";
	let mut decoder = KodecsH264::new();
	assert!(decoder.decode(Bytes::from_static(PARTITION), at(1), true).is_err());
	assert!(decoder.flush_all().unwrap().is_empty());
	recovers(&mut decoder, at(2));
}

/// Metadata sent without a picture is not a lost one.
#[test]
fn an_access_unit_without_a_slice_loses_nothing() {
	let units = sequence();
	let mut decoder = KodecsH264::new();
	let pictures = decoder
		.decode_all(units[0].payload.clone(), units[0].timestamp, true)
		.unwrap();
	assert_eq!(pictures.len(), 1);
	let sei = Bytes::from_static(b"\0\0\0\x01\x06\x05\x01\x00\x80");
	assert!(decoder.decode_all(sei, units[1].timestamp, false).unwrap().is_empty());
	assert_eq!(decoder.lost(), 0);
}

/// A damaged access unit leaves the unfinished picture before it alone, so when that one never
/// finishes either, both are lost, however the decoder finds out.
#[test]
fn an_unfinished_picture_counts_beside_the_damage_after_it() {
	const HEADER: &[u8] = b"\0\0\0\x01\x41";
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	for next in [None, Some(BUFFERED_IDR)] {
		let mut decoder = KodecsH264::new();
		assert!(decoder.decode_all(partial.clone(), at(1), true).unwrap().is_empty());
		assert_eq!(decoder.lost(), 0);
		lose(&mut decoder, HEADER, at(2), false);
		assert_eq!(decoder.lost(), 1);
		if let Some(next) = next {
			decoder.decode_all(Bytes::from_static(next), at(3), true).unwrap();
			assert_eq!(decoder.lost(), 2, "the next picture revealed it");
		}
		let pictures = decoder.flush_all().unwrap().len();
		assert_eq!((pictures, decoder.lost()), (usize::from(next.is_some()), 2));
	}
}

/// Damage past the header drops the unfinished picture before it without saying so.
#[test]
fn an_unfinished_picture_dropped_unannounced_is_counted_by_the_flush() {
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	let mut decoder = KodecsH264::new();
	assert!(decoder.decode_all(partial.clone(), at(1), true).unwrap().is_empty());
	// The start of a picture of its own, cut in its first slice's data.
	let cut = partial.slice(..partial.len() - 4);
	assert!(decoder.decode_all(cut, at(2), true).unwrap().is_empty());
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 2);
}

/// A picture whose own damage is counted is not counted again when it never finishes.
#[test]
fn a_damaged_unfinished_picture_is_counted_once() {
	let mut decoder = KodecsH264::new();
	let damaged = Bytes::from_static(&BUFFERED_IDR[..second_slice() + 4]);
	lose(&mut decoder, damaged, at(1), true);
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 1);
}
