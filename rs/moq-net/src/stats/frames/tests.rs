use std::collections::VecDeque;

use proptest::prelude::*;

use super::*;

#[derive(Clone, Debug)]
enum Op {
	Push {
		header: u64,
		size: u64,
		opens: bool,
		timed: bool,
	},
	PopFront,
	PopBack,
}

fn op() -> impl Strategy<Value = Op> {
	let size = prop_oneof![4 => 0..4u64, 2 => 0..140u64, 1 => 0..5000u64];
	prop_oneof![
		6 => (0..4u64, size, any::<bool>(), any::<bool>())
			.prop_map(|(header, size, opens, timed)| Op::Push { header, size, opens, timed }),
		3 => Just(Op::PopFront),
		1 => Just(Op::PopBack),
	]
}

proptest! {
	/// It answers as a plain queue of the same frames, whichever end they leave by.
	#[test]
	#[cfg_attr(miri, ignore = "hundreds of random cases")]
	fn matches_a_queue_of_every_frame(ops in proptest::collection::vec(op(), 1..200)) {
		let mut frames = Frames::default();
		let mut every = VecDeque::new();
		let mut at = 0;
		for op in ops {
			match op {
				Op::Push { header, size, opens, timed } => {
					let start = at + header;
					at = start + size;
					let frame = Frame { start, end: at, opens, timed };
					frames.push_back(frame);
					every.push_back(frame);
				}
				Op::PopFront => prop_assert_eq!(frames.pop_front(), every.pop_front()),
				Op::PopBack => prop_assert_eq!(frames.pop_back(), every.pop_back()),
			}
			prop_assert_eq!(frames.is_empty(), every.is_empty());
			prop_assert_eq!(frames.front(), every.front().copied());
			prop_assert_eq!(frames.back(), every.back().copied());
			prop_assert!(frames.iter().eq(every.iter().copied()));
			prop_assert!(frames.iter_rev().eq(every.iter().rev().copied()));
			let middle = every.get(every.len() / 2).map_or(at, |frame| frame.end);
			prop_assert!(
				frames.after(middle).filter(|frame| frame.end > middle)
					.eq(every.iter().copied().filter(|frame| frame.end > middle))
			);
		}
	}
}
