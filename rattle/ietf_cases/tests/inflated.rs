//! A compressed track on its way to a peer. moq-transport has no word for that, so the host inflates what goes out.

mod air;
mod far;

use air::{Air, DRAFTS, Finish, How, Piece, Shape, VIDEO, few, piece, untimed};
use far::*;
use flate2::{Compress, Compression, FlushCompress};

/// The frames of one group, each compressed with those before it in mind.
struct Deflater(Compress);

impl Deflater {
	fn new() -> Self {
		Self(Compress::new(Compression::fast(), false))
	}

	fn next(&mut self, ts: u64, payload: &[u8]) -> Piece {
		let (mut out, before) = (Vec::new(), self.0.total_in());
		// Once some room is left, there is no more to come.
		while out.len() == out.capacity() {
			out.reserve(payload.len() + 1024);
			let rest = &payload[(self.0.total_in() - before) as usize..];
			self.0.compress_vec(rest, &mut out, FlushCompress::Sync).unwrap();
		}
		assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
		out.truncate(out.len() - 4);
		Piece {
			inflated_size: Some(payload.len() as u32),
			..piece(ts, &out, None)
		}
	}
}

/// It is in each frame, so that no frame but the first inflates without the first.
const SAME: &[u8] = b"the quick brown fox jumps over the lazy dog";

fn text(at: u8) -> Vec<u8> {
	[SAME, &[b'0' + at]].concat()
}

/// A publisher of a compressed track, and a relay.
fn deflated(draft: u64) -> Air {
	let mut air = Air::row(draft, &[How::Native]);
	air.make(
		VIDEO,
		Shape {
			is_deflated: true,
			..untimed()
		},
	);
	air.publish();
	air
}

fn group(air: &mut Air, key: u64, texts: std::ops::Range<u8>) {
	let mut deflater = Deflater::new();
	let frames: Vec<_> = texts.map(|at| deflater.next(key, &text(at))).collect();
	assert!(frames[1..].iter().all(|it| it.payload.len() < SAME.len() / 2), "they depend on nothing");
	air.group(key, &frames);
}

#[test]
fn a_peer_gets_live_groups_inflated() {
	for draft in few(DRAFTS) {
		let mut air = deflated(draft);
		let mut peer = Peer::new(&mut air, 1, draft, true, false);
		group(&mut air, 0, 0..3);
		peer.ask(&mut air, &ask(draft, SUBSCRIBE, 0, &[0]));
		peer.look(&mut air);
		group(&mut air, 1, 3..5);
		peer.look(&mut air);
		for (key, texts) in [(0, 0..3), (1, 3..5)] {
			let texts: Vec<_> = texts.map(text).collect();
			let (stream, _, payloads, has_end) = subgroup_of(&peer, key);
			assert_eq!(payloads, texts, "draft {draft}");
			assert!(has_end, "draft {draft}");
			assert_eq!(peer.over.get(&stream), Some(&false), "draft {draft}");
		}
		assert_eq!(air.code(peer.wire), None);
		air.close();
	}
}

/// A peer that wants what comes next gets that, though it takes the frames before to inflate it.
#[test]
fn the_rest_of_a_group_is_inflated_too() {
	for draft in few(DRAFTS) {
		let mut air = deflated(draft);
		let mut peer = Peer::new(&mut air, 1, draft, true, false);
		let mut deflater = Deflater::new();
		air.open(0);
		let _reader = air.read(1, air::Join::Latest, None);
		for at in 0..2 {
			air.write(0, deflater.next(0, &text(at)));
		}
		air.run();
		let stream = peer.ask(&mut air, &subscribe(draft, 0));
		peer.look(&mut air);
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK], "draft {draft}");
		for at in 2..4 {
			air.write(0, deflater.next(0, &text(at)));
		}
		air.end(0, Finish::Whole { end_ts: None });
		peer.look(&mut air);
		assert_eq!(subgroup_of(&peer, 0).2, [text(2), text(3)], "draft {draft}");
		assert_eq!(air.code(peer.wire), None);
		air.close();
	}
}

/// One stream has all groups of a FETCH, and each of them is compressed on its own.
#[test]
fn a_fetch_gets_groups_inflated() {
	for draft in few(DRAFTS) {
		for first in [0, 1] {
			let mut air = deflated(draft);
			let mut peer = Peer::new(&mut air, 1, draft, true, false);
			air.read(1, air::Join::Latest, None);
			for key in 0..3 {
				let at = key as u8 * 2;
				group(&mut air, key, at..at + 2);
			}
			// The groups 0 and 1, from this object on.
			let bytes = match draft {
				18 => message(draft, FETCH, &[&[0, 1][..], TRACK, &[0, first, 1, 0, 0]].concat()),
				_ => ask(draft, FETCH, 0, &[1, 0x21, 3, 0, first, 1]),
			};
			let stream = peer.ask(&mut air, &bytes);
			peer.look(&mut air);
			assert_eq!(peer.refused(stream), None, "draft {draft}");
			let [(stream, got)] = &peer.objects()[..] else {
				panic!("draft {draft}: {:x?}", peer.came)
			};
			let has: Vec<u8> = (0..6).filter(|at| has(got, &text(*at))).collect();
			assert_eq!(has, Vec::from_iter(first..4), "draft {draft}");
			assert_eq!(peer.over.get(stream), Some(&false), "draft {draft}");
			air.close();
		}
	}
}

/// A group outgrows the window, which loses its first frame. Whoever has that goes on, for its inflater is as good as ever. Who
/// comes only now can't have the group, and gets the next one.
#[test]
#[cfg_attr(miri, ignore = "it takes more than a window of bytes")]
fn who_has_the_first_frame_needs_it_no_more() {
	const LEN: usize = 8 << 20;
	let mut dice = 1u64;
	let mut noise = move || -> Vec<u8> {
		let roll = |_| {
			dice ^= dice << 13;
			dice ^= dice >> 7;
			dice ^= dice << 17;
			dice.to_le_bytes()
		};
		(0..LEN / 8).flat_map(roll).collect()
	};
	let draft = 23;
	let mut air = deflated(draft);
	let mut early = Peer::new(&mut air, 1, draft, true, false);
	early.ask(&mut air, &ask(draft, SUBSCRIBE, 0, &[0]));
	early.look(&mut air);
	let mut deflater = Deflater::new();
	air.open(0);
	air.write(0, deflater.next(0, &text(0)));
	early.look(&mut air);
	for _ in 0..4 {
		let payload = noise();
		air.write(0, deflater.next(0, &payload));
		early.look(&mut air);
		assert!(early.objects()[0].1.ends_with(&payload));
	}
	let mut late = Peer::new(&mut air, 1, draft, true, false);
	let stream = late.ask(&mut air, &ask(draft, SUBSCRIBE, 0, &[0]));
	late.look(&mut air);
	assert_eq!(late.kinds(stream), [SUBSCRIBE_OK]);
	air.write(0, deflater.next(0, &text(1)));
	air.end(0, Finish::Whole { end_ts: None });
	group(&mut air, 1, 2..4);
	early.look(&mut air);
	late.look(&mut air);
	assert!(has(&early.objects()[0].1[4 * LEN..], &text(1)));
	assert_eq!((early.objects().len(), late.objects().len()), (2, 1));
	early.came.retain(|_, bytes| bytes.len() < LEN);
	for peer in [&early, &late] {
		assert_eq!(subgroup_of(peer, 1).2, [text(2), text(3)]);
		assert!(peer.over.values().all(|is_reset| !is_reset));
		assert_eq!(air.code(peer.wire), None);
	}
	air.close();
}
