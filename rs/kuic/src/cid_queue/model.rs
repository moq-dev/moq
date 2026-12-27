//! Compare the peer CID ring with an ordered set of absolute sequence numbers.
//! The sequence domain spans a wrap and a jump bigger than the entire ring.

use super::*;
use klaw::{Disabled, Machine};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Model {
	ring: CidQueue,
	known: BTreeSet<u64>,
}

#[derive(Clone, Copy, Debug)]
enum Event {
	Issue(u64, u64),
	Rotate,
	InOrder,
}

fn cid(n: u64) -> ConnectionId {
	ConnectionId::new(&n.to_be_bytes())
}

fn token(n: u64) -> ResetToken {
	[n as u8; crate::RESET_TOKEN_SIZE].into()
}

impl Machine for Model {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		let first = *next.known.first().unwrap();
		let len = CidQueue::LEN as u64;
		match event {
			Event::Issue(sequence, retire_prior_to) => {
				let result = next.ring.insert(NewConnectionId {
					path: None,
					sequence,
					retire_prior_to,
					id: cid(sequence),
					reset_token: token(sequence),
				});
				if sequence < first {
					assert_eq!(result, Ok(Inserted::Stale));
				} else if sequence >= first.max(retire_prior_to) + len {
					assert_eq!(result, Err(ExceedsLimit));
				} else {
					next.known.retain(|&n| n >= retire_prior_to);
					next.known.insert(sequence);
					let active = *next.known.first().unwrap();
					let expected = if first == active {
						Inserted::Queued
					} else {
						Inserted::Advanced {
							retired: first..active.min(first + len),
							reset_token: token(active),
						}
					};
					assert_eq!(result, Ok(expected));
				}
			}
			Event::Rotate | Event::InOrder => {
				let ordered = matches!(event, Event::InOrder);
				let second = next
					.known
					.iter()
					.nth(1)
					.copied()
					.filter(|&n| !ordered || n == first + 1);
				let rotated = if ordered {
					next.ring.next_in_order()
				} else {
					next.ring.next()
				};
				assert_eq!(rotated, second.map(|n| (token(n), first..n)));
				if second.is_some() {
					next.known.remove(&first);
				}
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let first = *self.known.first().unwrap();
		assert_eq!(self.ring.active_seq(), first);
		assert_eq!(self.ring.active(), cid(first));
		assert!(
			self.ring
				.iter()
				.map(|(i, (id, _))| (first + i as u64, id))
				.eq(self.known.iter().map(|&n| (n, cid(n))))
		);
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Event::Rotate, Event::InOrder]);
		for n in 1..=2 * CidQueue::LEN as u64 {
			out.extend((0..=n).map(|before| Event::Issue(n, before)));
		}
	}
}

#[test]
fn wraps_without_reviving_retired_ids() {
	let init = Model {
		ring: CidQueue::new(cid(0)),
		known: BTreeSet::from([0]),
	};
	klaw::checker(init.clone()).check().unwrap();
	assert!(
		klaw::checker(init)
			.find(|s| s.ring.active_seq() > CidQueue::LEN as u64 && s.known.len() == CidQueue::LEN)
			.unwrap()
			.is_some()
	);
}
