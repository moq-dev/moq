//! Each sequence starts above the previous one's timestamps. Within a sequence
//! a picture may follow at most depth later-presenting pictures.
use super::*;
use klaw::{Disabled, History};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Op {
	Sequence(usize),
	Picture(u64),
	Drain,
}

struct Order;
impl History for Order {
	type Event = Op;
	type Observation = Result<(), &'static str>;
	fn events(&self, _: &[Op], _: &Self::Observation, out: &mut Vec<Op>) {
		out.extend([
			Op::Sequence(0),
			Op::Sequence(1),
			Op::Sequence(2),
			Op::Picture(0),
			Op::Picture(1),
			Op::Picture(2),
			Op::Drain,
		]);
	}

	fn replay(&self, ops: &[Op], _: &mut klaw::ReplayCx) -> Result<Self::Observation, Disabled> {
		let mut reorder = Reorder::default();
		let mut ready = VecDeque::new();
		let mut expected = Vec::new();
		let mut base = 0;
		let mut depth = 0;
		let mut released = 0;
		for (index, op) in ops.iter().enumerate() {
			match *op {
				Op::Sequence(n) => {
					base += 3;
					depth = n;
					reorder.set_depth(n);
				}
				Op::Picture(offset) => {
					let at = base + offset;
					if expected.iter().filter(|(time, _)| *time > at).count() > depth {
						return Err(Disabled);
					}
					let picture = (at, index);
					expected.push(picture);
					reorder.push(Timestamp::from_micros(at).unwrap(), picture, &mut ready);
					released = released.max(expected.len().saturating_sub(depth));
				}
				Op::Drain => {
					reorder.drain(&mut ready);
					released = expected.len();
					base += 3;
				}
			}
		}
		expected.sort();
		if !ready.iter().eq(&expected[..released]) {
			return Ok(Err("ReorderPresentationOrder"));
		}
		reorder.drain(&mut ready);
		if ready != expected {
			return Ok(Err("ReorderPresentationOrder"));
		}
		Ok(Ok(()))
	}

	fn invariant(&self, result: &Self::Observation) -> Self::Observation {
		*result
	}
}

#[test]
fn presentation_order() {
	// A sequence, two inverted pictures, a shallower sequence and its first push.
	klaw::history(Order).up_to(5).check().unwrap();
}
