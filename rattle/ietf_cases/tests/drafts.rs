//! Tracks between a publisher, a relay and a viewer, over every draft and over native sessions, in each combination.

mod air;

use air::{Air, CHAT, DRAFTS, How, Join, VIDEO, few, piece, timed, untimed};

fn hows() -> impl Iterator<Item = How> {
	few([
		How::Draft(18),
		How::Draft(20),
		How::Draft(22),
		How::Draft(23),
		How::Native,
	])
}

/// Each pair of protocols, the publisher's side and the viewer's, a few times with other dice.
fn pairs() -> impl Iterator<Item = (u64, [How; 2])> {
	let rounds = if cfg!(miri) { 1 } else { 20 };
	(0..rounds)
		.flat_map(|_| hows().flat_map(|a| hows().map(move |b| [a, b])))
		.enumerate()
		.map(|(dice, pair)| (dice as u64, pair))
}

#[test]
fn a_viewer_gets_what_was_and_what_comes() {
	for (dice, pair) in pairs() {
		let mut air = Air::row(dice, &pair);
		air.make(VIDEO, untimed());
		air.publish();
		for key in 0..3 {
			air.group(key, &[piece(key, b"head", None), piece(key, &[7; 300], None)]);
		}
		air.open(3);
		air.write(3, piece(3, b"now", None));
		let latest = air.read(2, Join::Latest, None);
		let oldest = air.read(2, Join::Oldest, None);
		air.run();
		air.is_fine();
		assert_eq!(air.got(latest).keys(), [3], "{pair:?}, dice {dice}");
		assert_eq!(
			air.got(latest).groups[&3].frames,
			[piece(3, b"now", None)],
			"{pair:?}, dice {dice}"
		);
		assert_eq!(air.got(oldest).keys(), [0, 1, 2, 3], "{pair:?}, dice {dice}");

		air.write(3, piece(3, b"", None));
		air.end(3, air::Finish::Whole { end_ts: None });
		air.group(4, &[piece(4, b"more", None)]);
		air.finish();
		air.run();
		air.is_fine();
		for reader in [latest, oldest] {
			let body = air.got(reader);
			let first = if reader == latest { 3 } else { 0 };
			assert_eq!(body.keys(), (first..5).collect::<Vec<_>>(), "{pair:?}, dice {dice}");
			for (key, group) in &body.groups {
				assert!(
					matches!(group.state, Some(air::State::Complete { .. })),
					"{pair:?} {key}: {group:?}"
				);
				assert_eq!(group.first, 0);
				let len = group.frames.iter().map(|it| it.payload.len()).collect::<Vec<_>>();
				let expected: &[usize] = match key {
					3 => &[3, 0],
					4 => &[4],
					_ => &[4, 300],
				};
				assert_eq!(len, expected, "{pair:?} {key}");
				assert!(group.frames.iter().all(|it| it.ts == *key));
			}
			assert!(body.is_finished, "{pair:?}: {body:?}");
			assert_eq!(body.dropped, []);
		}
	}
}

/// The group's key is a time, frames can share one, and the group ends at another.
#[test]
fn times_go_through() {
	for (dice, pair) in pairs() {
		let mut air = Air::row(dice, &pair);
		air.make(VIDEO, timed());
		air.publish();
		let first = [
			piece(100, b"a", None),
			piece(100, b"b", None),
			piece(101, b"c", None),
			piece(133, b"d", None),
			piece(133, b"e", None),
		];
		air.open(100);
		for frame in &first {
			air.write(100, frame.clone());
		}
		air.end(100, air::Finish::Whole { end_ts: Some(200) });
		air.open(200);
		air.write(200, piece(200, b"f", None));
		let latest = air.read(2, Join::Latest, None);
		air.run();
		let oldest = air.read(2, Join::Oldest, None);
		air.run();
		air.write(200, piece(200, b"g", None));
		air.write(200, piece(250, b"h", None));
		air.run();
		air.end(200, air::Finish::Whole { end_ts: Some(250) });
		air.open(300);
		air.write(300, piece(300, b"i", None));
		air.run();
		air.is_fine();
		let second = [piece(200, b"f", None), piece(200, b"g", None), piece(250, b"h", None)];
		let body = air.got(oldest);
		assert_eq!(body.keys(), [100, 200, 300], "{pair:?}, dice {dice}");
		assert_eq!(body.groups[&100].frames, first, "{pair:?}, dice {dice}");
		assert_eq!(
			body.groups[&100].state,
			Some(air::State::Complete { end_ts: Some(200) }),
			"{pair:?}, dice {dice}"
		);
		for reader in [latest, oldest] {
			let body = air.got(reader);
			assert_eq!(body.groups[&200].frames, second, "{pair:?}, dice {dice}");
			assert_eq!(
				body.groups[&200].state,
				Some(air::State::Complete { end_ts: Some(250) }),
				"{pair:?}, dice {dice}"
			);
			assert_eq!(body.groups[&200].prev, air::Prev::Group(100), "{pair:?}, dice {dice}");
			assert_eq!(body.groups[&300].prev, air::Prev::Group(200), "{pair:?}, dice {dice}");
		}
		assert_eq!(air.shape(2, VIDEO).unwrap().timescale, 1000);
	}
}

/// A publisher that leaves keys out says which group was before, and a viewer knows of that.
#[test]
fn gaps_between_groups_stay_gaps() {
	for (dice, pair) in pairs() {
		let mut air = Air::row(dice, &pair);
		air.make(VIDEO, untimed());
		air.publish();
		for key in [0, 1, 5, 9] {
			air.group(key, &[piece(key, b"x", None)]);
		}
		let reader = air.read(2, Join::Oldest, None);
		air.run();
		air.group(20, &[piece(20, b"x", None)]);
		air.run();
		air.is_fine();
		let body = air.got(reader);
		assert_eq!(body.keys(), [0, 1, 5, 9, 20], "{pair:?}, dice {dice}");
		assert_eq!(body.dropped, [], "{pair:?}, dice {dice}");
		assert_eq!(body.groups[&20].prev, air::Prev::Group(9), "{pair:?}, dice {dice}");
	}
}

/// What stops without claiming completion ends cleanly without becoming whole.
#[test]
fn a_group_that_stops_is_no_whole_one() {
	for (dice, pair) in pairs() {
		let mut air = Air::row(dice, &pair);
		air.make(VIDEO, untimed());
		air.publish();
		air.open(0);
		air.write(0, piece(0, b"x", None));
		let reader = air.read(2, Join::Latest, None);
		air.run();
		air.end(0, air::Finish::Cut);
		air.group(1, &[piece(1, b"y", None)]);
		air.run();
		air.is_fine();
		let body = air.got(reader);
		assert_eq!(body.groups[&0].frames.len(), 1, "{pair:?}, dice {dice}");
		assert!(
			!matches!(body.groups[&0].state, Some(air::State::Complete { .. })),
			"{pair:?}, dice {dice}"
		);
		assert!(
			matches!(body.groups[&1].state, Some(air::State::Complete { .. })),
			"{pair:?}, dice {dice}"
		);
	}
}

#[test]
fn datagrams_go_through() {
	for shape in [untimed(), timed()] {
		for (dice, pair) in pairs() {
			let mut air = Air::row(dice, &pair);
			air.make(CHAT, shape.clone());
			air.publish();
			let reader = air.listen(2);
			air.run();
			let mut sent = vec![piece(5, b"one", None), piece(6, b"", None), piece(9, b"three", None)];
			if shape.timescale > 0 {
				// Two at the same time.
				sent.push(piece(9, b"four", None));
				sent.push(piece(10, b"five", None));
			}
			for datagram in &sent {
				air.send(datagram.clone());
			}
			air.run();
			air.is_fine();
			assert_eq!(air.got(reader).datagrams, sent, "{pair:?}, dice {dice}");
			assert_eq!(air.shape(2, CHAT).unwrap().timescale, shape.timescale);
			air.does(air::Op::Finish {
				node: 0,
				path: air::PATH.into(),
				name: CHAT.into(),
			});
			for _ in 0..2 {
				// A stream count of 0 says nothing, so each node waits for a group for a while.
				air.run();
				air.does(air::Op::Advance(5000));
			}
			air.run();
			assert!(air.got(reader).is_finished, "{pair:?}, dice {dice}");
		}
	}
}

/// A broadcast comes and goes.
#[test]
fn a_namespace_comes_and_goes() {
	for (dice, pair) in pairs() {
		let mut air = Air::row(dice, &pair);
		air.make(VIDEO, untimed());
		air.run();
		assert!(!air.has(2), "{pair:?}, dice {dice}");
		air.publish();
		air.run();
		assert!(air.has(1), "{pair:?}, dice {dice}");
		assert!(air.has(2), "{pair:?}, dice {dice}");
		air.unpublish();
		air.run();
		assert!(!air.has(1), "{pair:?}, dice {dice}");
		assert!(!air.has(2), "{pair:?}, dice {dice}");
		air.is_fine();
	}
}

/// Streams race each other in another way for each number, and a viewer gets the same.
#[test]
fn any_order_brings_the_same() {
	for draft in few(DRAFTS) {
		for dice in 0..if cfg!(miri) { 1 } else { 60 } {
			let mut air = Air::row(dice, &[How::Draft(draft), How::Draft(draft)]);
			air.make(VIDEO, untimed());
			air.publish();
			air.group(0, &[piece(0, &[1; 500], None), piece(0, &[2; 500], None)]);
			air.open(1);
			air.write(1, piece(1, &[3; 400], None));
			let latest = air.read(2, Join::Latest, None);
			let oldest = air.read(2, Join::Oldest, None);
			for _ in 0..dice % 7 {
				air.does(air::Op::Advance(1));
			}
			air.write(1, piece(1, &[4; 400], None));
			if dice % 2 == 0 {
				air.run();
			}
			air.write(1, piece(1, &[5; 400], None));
			air.end(1, air::Finish::Whole { end_ts: None });
			air.group(2, &[piece(2, b"end", None)]);
			air.finish();
			air.run();
			air.is_fine();
			let body = air.got(oldest);
			assert_eq!(body.keys(), [0, 1, 2], "draft {draft}, dice {dice}");
			assert!(body.is_finished, "draft {draft}, dice {dice}: {body:?}");
			let late = air.got(latest);
			assert!(late.is_finished, "draft {draft}, dice {dice}: {late:?}");
			for (key, group) in &late.groups {
				assert_eq!(group.frames, body.groups[key].frames, "draft {draft}, dice {dice}");
				assert_eq!(group.first, 0);
			}
			assert_eq!(body.groups[&1].frames.len(), 3);
			assert!(late.groups.contains_key(&2));
		}
	}
}
