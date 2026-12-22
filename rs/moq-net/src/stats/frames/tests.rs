use std::collections::VecDeque;

use proptest::prelude::*;

use super::*;

#[derive(Clone, Debug)]
enum Op {
	Push {
		header: u64,
		size: u64,
		opens: bool,
		time: Option<u64>,
	},
	PopFront,
	PopBack,
}

fn op() -> impl Strategy<Value = Op> {
	let size = prop_oneof![4 => 0..4u64, 2 => 0..140u64, 1 => 0..5000u64];
	prop_oneof![
		6 => (0..4u64, size, any::<bool>(), proptest::option::weighted(0.8, 0..50u64))
			.prop_map(|(header, size, opens, time)| Op::Push { header, size, opens, time }),
		3 => Just(Op::PopFront),
		1 => Just(Op::PopBack),
	]
}

/// What a frame is but for its exact timestamp.
fn shape(frame: Frame) -> (u64, u64, bool, bool) {
	(frame.start, frame.end, frame.opens, frame.timestamp.is_some())
}

fn newest(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
	match (a, b) {
		(Some(a), Some(b)) => Some(if b > a { b } else { a }),
		(a, b) => a.or(b),
	}
}

proptest! {
	/// It answers as a plain queue of the same frames, whichever end they leave by.
	#[test]
	#[cfg_attr(miri, ignore = "hundreds of random cases")]
	fn matches_a_queue_of_every_frame(ops in proptest::collection::vec(op(), 1..200)) {
		let mut frames = Frames::default();
		let mut every = VecDeque::new();
		let mut at = 0;
		// The newest timestamp that left by the front, as told and in truth.
		let (mut told, mut truth) = (None, None);
		let mut cut = false;
		for op in ops {
			match op {
				Op::Push { header, size, opens, time } => {
					let start = at + header;
					at = start + size;
					let timestamp = time.map(|ms| Timestamp::from_millis(ms).unwrap());
					let frame = Frame { start, end: at, opens, timestamp };
					frames.push_back(frame);
					every.push_back(frame);
				}
				Op::PopFront => {
					let (frame, exact) = (frames.pop_front(), every.pop_front());
					prop_assert_eq!(frame.map(shape), exact.map(shape));
					told = newest(told, frame.and_then(|frame| frame.timestamp));
					truth = newest(truth, exact.and_then(|frame| frame.timestamp));
				}
				Op::PopBack => {
					cut |= !every.is_empty();
					prop_assert_eq!(frames.pop_back().map(shape), every.pop_back().map(shape));
				}
			}
			prop_assert!(told <= truth, "no timestamp is told before its frame leaves");
			prop_assert!(!every.is_empty() || cut || told == truth, "an empty queue told them all");

			prop_assert_eq!(frames.is_empty(), every.is_empty());
			prop_assert_eq!(frames.front().map(shape), every.front().copied().map(shape));
			prop_assert_eq!(frames.back().map(shape), every.back().copied().map(shape));
			prop_assert!(frames.iter().map(shape).eq(every.iter().copied().map(shape)));
			prop_assert!(frames.iter_rev().map(shape).eq(every.iter().rev().copied().map(shape)));
			let middle = every.get(every.len() / 2).map_or(at, |frame| frame.end);
			prop_assert!(
				frames.after(middle).filter(|frame| frame.end > middle).map(shape)
					.eq(every.iter().copied().filter(|frame| frame.end > middle).map(shape))
			);
		}
	}
}
