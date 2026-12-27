//! Differential check against one independent bit per byte. A packet or probe can cover
//! any subrange, including a late ACK or loss crossing a reliable reset's truncation.

use super::*;
use klaw::{Disabled, Machine};

const DATA: &[u8] = b"abcde";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Buffer {
	send: SendBuffer,
	acked: u8,
	lost: u8,
	end: u64,
}

#[derive(Clone, Debug)]
enum Event {
	Ack(Range<u64>),
	Lose(Range<u64>),
	Truncate(u64),
	Send,
}

fn bits(r: Range<u64>) -> u8 {
	r.fold(0, |mask, n| mask | (1 << n))
}

impl Machine for Buffer {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		match event {
			Event::Ack(range) => {
				let mask = bits(range.clone()) & bits(0..next.end);
				next.acked |= mask;
				next.lost &= !mask;
				next.send.ack(range);
			}
			Event::Lose(range) => {
				next.lost |= bits(range.clone()) & bits(0..next.end) & !next.acked;
				next.send.retransmit(range);
			}
			Event::Truncate(end) => {
				next.end = end;
				next.acked &= bits(0..end);
				next.lost &= bits(0..end);
				next.send.truncate(end);
			}
			Event::Send => {
				let (range, _) = next.send.poll_transmit(16);
				let first = next.lost.trailing_zeros() as u64;
				let len = (next.lost >> first).trailing_ones() as u64;
				assert_eq!(range, first..first + len);
				next.lost &= !bits(range);
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let base = self.acked.trailing_ones() as u64;
		assert_eq!(self.send.acked(), base);
		assert_eq!(self.send.sent(), self.end);
		assert_eq!(self.send.offset(), self.end);
		assert_eq!(self.send.is_fully_acked(), base == self.end);
		assert_eq!(self.send.has_unsent_data(), self.lost != 0);
		assert_eq!(self.send.buffered() == 0, base == self.end);
		assert!(
			self.send
				.get(base..self.end)
				.flatten()
				.eq(&DATA[base as usize..self.end as usize])
		);
		for (set, expected) in [
			(&self.send.acks, self.acked & !bits(0..base)),
			(&self.send.retransmits, self.lost),
		] {
			let mut last = None;
			let mut actual = 0;
			for range in set.overlapping(0..u64::MAX) {
				assert!(!range.is_empty() && range.end <= self.end && last.is_none_or(|n| n < range.start));
				last = Some(range.end);
				actual |= bits(range);
			}
			assert_eq!(actual, expected);
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		for start in 0..self.end {
			out.push(Event::Truncate(start));
			for end in start + 1..=DATA.len() as u64 {
				out.extend([Event::Ack(start..end), Event::Lose(start..end)]);
			}
		}
		if self.lost != 0 {
			out.push(Event::Send);
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		assert_eq!(self.end, 0);
		Ok(())
	}
}

#[test]
fn selective_ack_loss_and_reset() {
	let mut send = SendBuffer::new();
	for part in DATA.chunks(3) {
		send.share(Bytes::from_static(part));
	}
	let end = DATA.len() as u64;
	assert_eq!(send.poll_transmit(16).0, 0..end);
	let init = Buffer {
		send,
		end,
		acked: 0,
		lost: 0,
	};
	klaw::checker(init.clone()).check().unwrap();
	assert!(
		klaw::checker(init)
			.find(|s| s.lost == 0b101 && s.acked == 0b010 && s.end == 3)
			.unwrap()
			.is_some()
	);
}
