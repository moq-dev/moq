use super::*;

const SLICE: &[u8] = b"\0\0\x01\x41\x80";
const SEI: &[u8] = b"\0\0\x01\x06\x05\x01\0\x80";

/// What a backend does around a submission.
fn submit(submitted: &mut Submitted, timestamp: Timestamp, access_unit: &[u8]) -> u64 {
	let key = submitted.key(timestamp).unwrap();
	submitted.remember(key, timestamp, access_unit, false);
	key
}

/// Submit a picture.
fn remember(submitted: &mut Submitted, timestamp: Timestamp) -> u64 {
	submit(submitted, timestamp, SLICE)
}

fn micros(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

/// A picture comes back with the timestamp its access unit went in with, at
/// its own scale, however the codec truncated it. Pictures may also come back
/// in presentation rather than submission order.
#[test]
fn a_picture_carries_its_access_unit_timestamp_unchanged() {
	let ninety_khz = moq_net::Timescale::new(90_000).unwrap();
	let first = Timestamp::new(3003, ninety_khz).unwrap();
	let second = Timestamp::new(6006, ninety_khz).unwrap();
	assert_ne!(micros(first.as_micros().unwrap() as u64), first);

	let mut submitted = Submitted::new(Codec::H264);
	let first_key = remember(&mut submitted, first);
	let second_key = remember(&mut submitted, second);

	assert_eq!(submitted.restore(second_key).unwrap(), second);
	assert_eq!(submitted.restore(first_key).unwrap(), first);
	assert!(submitted.units.is_empty());
}

/// The same at nanosecond scale, where almost no tick is a whole microsecond.
#[test]
fn a_nanosecond_timestamp_survives() {
	let timestamp = Timestamp::from_nanos(33_333_333).unwrap();
	assert_ne!(micros(timestamp.as_micros().unwrap() as u64), timestamp);

	let mut submitted = Submitted::new(Codec::H264);
	let key = remember(&mut submitted, timestamp);
	assert_eq!(submitted.restore(key).unwrap(), timestamp);
}

/// An unscaled timestamp has no time to carry, so it is refused before the
/// codec sees the access unit, and nothing is left waiting for it.
#[test]
fn an_unscaled_timestamp_is_refused() {
	assert!(Submitted::new(Codec::H264).key(Timestamp::unscaled(5)).is_err());
}

/// A picture stamped with nothing that was submitted still gets a timestamp,
/// the codec's own, rather than failing the stream.
#[test]
fn an_unknown_picture_keeps_the_codec_timestamp() {
	let mut submitted = Submitted::new(Codec::H264);
	remember(&mut submitted, micros(10));
	assert_eq!(submitted.restore(7).unwrap(), micros(7));
	// The one that was submitted is still waiting for its picture.
	assert_eq!(submitted.units.len(), 1);
}

/// Two pictures whose timestamps share a microsecond still find their own
/// access units when the codec returns them out of submission order.
#[test]
fn timestamps_in_one_microsecond_are_told_apart() {
	let later = Timestamp::from_nanos(33_333_002).unwrap();
	let earlier = Timestamp::from_nanos(33_333_001).unwrap();

	let mut submitted = Submitted::new(Codec::H264);
	let later_key = remember(&mut submitted, later);
	let earlier_key = remember(&mut submitted, earlier);
	assert_ne!(later_key, earlier_key);

	assert_eq!(submitted.restore(earlier_key).unwrap(), earlier);
	assert_eq!(submitted.restore(later_key).unwrap(), later);
}

/// What is remembered is bounded, and it is the oldest that is forgotten.
#[test]
fn remembered_access_units_are_bounded() {
	let mut submitted = Submitted::new(Codec::H264);
	for at in 0..=REMEMBERED as u64 {
		remember(&mut submitted, micros(at));
	}
	assert_eq!(submitted.units.len(), REMEMBERED);
	assert_eq!(submitted.restore(0).unwrap(), micros(0));
	assert_eq!(submitted.units.len(), REMEMBERED);
	assert_eq!(submitted.restore(1).unwrap(), micros(1));
	assert_eq!(submitted.units.len(), REMEMBERED - 1);
}

/// Clearing drops what the codec dropped, so a stale entry never pairs with
/// the next stream's picture.
#[test]
fn clear_forgets_outstanding_units() {
	let mut submitted = Submitted::new(Codec::H264);
	let key = remember(&mut submitted, Timestamp::from_nanos(1_500).unwrap());
	submitted.clear();
	assert_eq!(submitted.restore(key).unwrap(), micros(1));
}

/// What a drain leaves without a picture is counted once, less the pictures leading the first
/// keyframe and any the codec returned under another stamp.
#[test]
fn a_drain_counts_the_units_without_a_picture() {
	let mut submitted = Submitted::new(Codec::H264);
	for at in [16, 14, 13, 15, 20, 18] {
		remember(&mut submitted, micros(at));
	}
	submitted.restore(16).unwrap();
	submitted.clear();
	assert_eq!(submitted.undecoded(), 2, "20 and 18");
	assert_eq!(submitted.undecoded(), 0, "taken");

	remember(&mut submitted, micros(4));
	remember(&mut submitted, micros(5));
	submitted.restore(4).unwrap();
	submitted.restore(7).unwrap();
	submitted.clear();
	assert_eq!(submitted.undecoded(), 0, "7 was the picture of 5");
}

/// Metadata never hides a lost picture, wherever it presents, and costs none itself.
#[test]
fn metadata_neither_owes_a_picture_nor_hides_one() {
	for at in [90, 105] {
		let mut submitted = Submitted::new(Codec::H264);
		let keyframe = remember(&mut submitted, micros(100));
		submit(&mut submitted, micros(at), SEI);
		let delta = remember(&mut submitted, micros(110));
		submitted.restore(keyframe).unwrap();
		submitted.clear();
		assert_eq!(submitted.undecoded(), 1, "SEI at {at} hid the picture at 110");

		let keyframe = remember(&mut submitted, micros(100));
		let sei = submit(&mut submitted, micros(at), SEI);
		assert_ne!(sei, delta);
		submitted.restore(keyframe).unwrap();
		submitted.clear();
		assert_eq!(submitted.undecoded(), 0, "SEI at {at} was lost");
	}
}

/// A picture the codec stamps with the SEI ahead of it is still the slice's.
#[test]
fn a_picture_stamped_with_metadata_is_not_lost() {
	let mut submitted = Submitted::new(Codec::H264);
	let sei = submit(&mut submitted, micros(10), SEI);
	remember(&mut submitted, micros(10));
	assert_eq!(submitted.restore(sei).unwrap(), micros(10));
	submitted.clear();
	assert_eq!(submitted.undecoded(), 0);
}

/// Units forgotten over the bound are still missing their pictures, unless they never owed one
/// or lead the first keyframe.
#[test]
fn evicted_units_are_counted() {
	let mut submitted = Submitted::new(Codec::H264);
	remember(&mut submitted, micros(100));
	remember(&mut submitted, micros(90));
	submit(&mut submitted, micros(101), SEI);
	for at in 0..2 * REMEMBERED as u64 {
		remember(&mut submitted, micros(200 + at));
	}
	// One picture of a unit long forgotten, which must not be counted too.
	submitted.restore(200).unwrap();
	submitted.clear();
	assert_eq!(submitted.undecoded(), 2 * REMEMBERED as u64);
}

/// A loss the backend counted itself is not counted again.
#[test]
fn a_settled_unit_is_counted_once() {
	let mut submitted = Submitted::new(Codec::H264);
	let first = remember(&mut submitted, micros(1));
	remember(&mut submitted, micros(2));
	remember(&mut submitted, micros(3));
	assert!(submitted.settle(first));
	assert!(!submitted.settle(first));
	submitted.settle_unnamed(1);
	submitted.clear();
	assert_eq!(submitted.undecoded(), 1);
}

/// A picture that names no unit takes the oldest one owing a picture.
#[test]
fn an_unnamed_picture_takes_the_oldest_owing_unit() {
	let mut submitted = Submitted::new(Codec::H264);
	submit(&mut submitted, micros(1), SEI);
	remember(&mut submitted, micros(2));
	let named = remember(&mut submitted, micros(3));
	remember(&mut submitted, micros(4));
	assert_eq!(submitted.restore_or_oldest(Some(named)), Some(micros(3)));
	assert_eq!(submitted.restore_or_oldest(Some(99)), Some(micros(2)));
	assert_eq!(submitted.restore_or_oldest(None), Some(micros(4)));
	assert_eq!(submitted.restore_or_oldest(None), None);
	submitted.clear();
	assert_eq!(submitted.undecoded(), 0);
}
