//! What listeners of a track of datagrams hear.

mod common;

use std::collections::VecDeque;

use common::Random;
use live_cases::{Feed, Heard, Unsent};

#[test]
fn a_slow_listener_is_told_what_it_lost() {
	// 3 is no power of two, so there is room for 4.
	let mut feed = Feed::new(3, 1024, 8).unwrap();
	let mut slow = feed.listen(None);
	let mut fast = feed.listen(None);
	for ts in 0..10 {
		assert_eq!(feed.publish(ts, &[ts as u8; 100], ts), Ok(ts));
		assert_eq!(feed.poll(&mut fast, ts), (Heard::Datagram { seq: ts, ts }, Some(&[ts as u8; 100][..])));
		assert_eq!(feed.poll(&mut fast, ts), (Heard::Pending, None));
	}
	assert_eq!(feed.poll(&mut slow, 9).0, Heard::Lost(6));
	for ts in 6..10 {
		assert_eq!(feed.poll(&mut slow, 9), (Heard::Datagram { seq: ts, ts }, Some(&[ts as u8; 100][..])));
	}
	assert_eq!(feed.poll(&mut slow, 9).0, Heard::Pending);
	assert_eq!(feed.poll(&mut feed.listen(None), 9).0, Heard::Pending, "a new listener gets only what comes next");
}

#[test]
fn a_track_ends() {
	let mut feed = Feed::new(4, 2048, 8).unwrap();
	let mut listener = feed.listen(None);
	assert_eq!(feed.publish(1, &[0; 1200], 0), Ok(0));
	assert_eq!(feed.publish(2, &[0; 1201], 0), Err(Unsent::TooLarge));
	assert_eq!(feed.publish(3, &[], 0), Ok(1));
	feed.finish();
	assert_eq!(feed.publish(4, &[], 0), Err(Unsent::Ended));
	assert_eq!(feed.poll(&mut listener, 0).0, Heard::Datagram { seq: 0, ts: 1 });
	assert_eq!(feed.poll(&mut listener, 0), (Heard::Datagram { seq: 1, ts: 3 }, None));
	assert_eq!(feed.poll(&mut listener, 0).0, Heard::End);
	feed.close();
	assert_eq!(feed.poll(&mut listener, 0).0, Heard::Closed);
	assert_eq!(feed.in_use(), 0);
}

/// Listeners against a queue that says what each has to hear.
#[test]
fn it_does_what_a_queue_does() {
	for seed in 0..if cfg!(miri) { 2 } else { 500 } {
		let mut random = Random::new(seed);
		let asked = random.below(9) as u32;
		let room = asked.max(1).next_power_of_two() as usize;
		let mut feed = Feed::new(asked, 256, 32).unwrap();
		let mut kept: VecDeque<(u64, u64)> = VecDeque::new();
		let mut count = 0;
		let mut now = 0;
		let delays = [None, Some(0), Some(6), Some(40)];
		let mut listeners = delays.map(|delay| (feed.listen(delay), 0));
		for _ in 0..if cfg!(miri) { 30 } else { 200 } {
			now += random.below(3);
			if random.below(3) != 0 {
				assert_eq!(feed.publish(count * 7, &count.to_le_bytes(), now), Ok(count));
				kept.push_back((count, now));
				count += 1;
				if kept.len() > room {
					kept.pop_front();
				}
				continue;
			}
			let which = random.below(4) as usize;
			let (listener, next) = &mut listeners[which];
			let wanted = kept
				.iter()
				.map(|&(seq, at)| (seq, at))
				.find(|&(seq, at)| seq >= *next && delays[which].is_none_or(|delay| now - at <= delay));
			let first = wanted.map_or(count, |(seq, _)| seq);
			if first > *next {
				assert_eq!(feed.poll(listener, now).0, Heard::Lost(first - *next));
				*next = first;
			}
			let (heard, bytes) = feed.poll(listener, now);
			if first == count {
				assert_eq!(heard, Heard::Pending);
			} else {
				assert_eq!(heard, Heard::Datagram { seq: first, ts: first * 7 });
				assert_eq!(bytes, Some(&first.to_le_bytes()[..]));
				*next += 1;
			}
		}
		feed.close();
		assert_eq!(feed.in_use(), 0);
	}
}
