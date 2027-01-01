//! What one reader, session or source asked for is never taken for what another one did.

mod net;

use std::collections::BTreeMap;

use moq_host::{End, Finish, Got, Out, Prev, Read, Request, Since};
use net::{KIXEL, Net, UNROUTABLE, VERSIONS, few};

const SECOND: u64 = 1_000_000_000;

/// The versions that have a wish for a group, and a broadcast of its own identity.
const INNER: [u64; 3] = [7, 8, KIXEL];

/// Any three of them.
fn trios() -> impl DoubleEndedIterator<Item = (u64, u64, u64)> {
	let pairs = INNER.into_iter().flat_map(|near| INNER.map(|far| (near, far)));
	pairs.flat_map(|(near, far)| INNER.map(|last| (near, far, last)))
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// All that a reader gets now, which are whole groups, and what it hears after these.
fn all(net: &mut Net, at: usize, reader: (u32, usize), got: &mut BTreeMap<u64, Vec<u8>>) -> Got {
	loop {
		match net.nodes[at].poll(reader) {
			Got::Group { key, .. } => {
				let mut bytes = Vec::new();
				loop {
					match net.nodes[at].read(reader, key, &mut bytes) {
						Read::Frame { .. } => {}
						Read::Pending => net.run(),
						Read::End { is_complete: true, .. } => break,
						it => panic!("{key} {it:?}"),
					}
				}
				assert!(got.insert(key, bytes).is_none(), "{key} comes twice");
			}
			Got::Again | Got::Dropped { .. } => {}
			it @ (Got::Pending | Got::Finished) => return it,
			it => panic!("{it:?}"),
		}
	}
}

/// The same up to the end of the track, though it takes a while.
fn finish(net: &mut Net, at: usize, reader: (u32, usize), got: &mut BTreeMap<u64, Vec<u8>>) {
	for _ in 0..30 {
		if all(net, at, reader, got) == Got::Finished {
			return;
		}
		net.run();
		net.wait(SECOND / 10);
	}
	panic!("no end after {} groups", got.len());
}

/// A message of up to 63 bytes, after its kind.
fn message(kind: &[u8], body: &[u8]) -> Vec<u8> {
	let mut bytes = kind.to_vec();
	bytes.push(u8::try_from(body.len()).expect("a short one"));
	bytes.extend(body);
	bytes
}

/// A subscription that edits its ranges for ever runs out of numbers for them, and is refused before it takes those of the next
/// reader. Until then it gets what it asks for, and so does the other.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_subscription_never_takes_the_numbers_of_the_next() {
	// What is live, for each of which it takes two numbers. The most that there can be at once is 16.
	const LIVE: [u8; 6] = [0x80, 1, 3, 1, 1, 0];
	// What is before 10, which only a fetch brings.
	const PAST: [u8; 6] = [0x80, 1, 0, 2, 10, 0];
	let edits = |ids: std::ops::Range<u64>, add: &[&[u8]]| {
		let mut body = vec![(ids.end - ids.start) as u8];
		for id in ids {
			body.extend((id as u32 | 0xe000_0000).to_be_bytes());
		}
		body.push(add.len() as u8);
		add.iter().for_each(|range| body.extend(*range));
		body.extend([0, 0]);
		let len = body.len() as u16 | 0x8000;
		[&len.to_be_bytes()[..], &body].concat()
	};
	for count in few([40_000, 0]) {
		let mut net = Net::new(4);
		net.link(1, 0, 7, false);
		let raw = net.link(2, 1, 7, false);
		net.link(3, 1, 7, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].write(track, 0, &[b"one"]);
		net.nodes[0].write(track, 10, &[b"two"]);
		net.run();
		net.deaf = [2].into();
		let mut ask = b"\0\x04room\x03cam\0\0\x05video\x01".to_vec();
		ask.extend(LIVE);
		ask.push(0);
		net.inject(1, raw, 100, &message(&[2], &ask));
		net.run();
		let other = net.nodes[3].subscribe_from("room", "video", Since::Latest, End::None);
		net.run();
		let mut got = BTreeMap::new();
		assert_eq!(all(&mut net, 3, other, &mut got), Got::Pending);
		let relayed = net.nodes[1].origin.number("room", "cam", "video").unwrap();
		assert_eq!(net.nodes[1].requests(relayed), 2, "{:?}", net.unheard);
		let mut next = 0..1;
		let is_refused = |net: &Net| {
			net.unheard
				.iter()
				.any(|(_, out)| matches!(out, Out::Reset { stream: 101, .. }))
		};
		let mut edited = 0;
		while edited < count && !is_refused(&net) {
			net.unheard.clear();
			for _ in 0..50 {
				net.inject(1, raw, 100, &edits(next.clone(), &[&LIVE[..]; 15]));
				next = next.end..next.end + 15;
				edited += 1;
			}
			net.run();
		}
		if is_refused(&net) {
			assert!(count > 40, "after {edited}");
		} else {
			net.unheard.clear();
			net.inject(1, raw, 100, &edits(next.clone(), &[&PAST]));
			net.run();
			let is_there = |out: &Out| matches!(out, Out::Write { bytes, .. } if bytes == b"one");
			assert!(net.unheard.iter().any(|(_, out)| is_there(out)), "{:?}", net.unheard);
		}
		net.nodes[0].write(track, 20, &[b"three"]);
		net.nodes[0].finish(track, Some(20));
		net.run();
		finish(&mut net, 3, other, &mut got);
		assert_eq!(
			got.into_values().collect::<Vec<_>>(),
			[b"two".to_vec(), b"three".to_vec()]
		);
		net.nodes[3].unsubscribe(other);
		close(net);
	}
}

/// Runs many of these at once, but for Miri, which takes the first alone.
fn each<T: Copy + Send>(all: Vec<T>, run: impl Fn(T) + Copy + Send) {
	let all: Vec<_> = few(all).collect();
	std::thread::scope(|scope| {
		for some in all.chunks(all.len().div_ceil(8)) {
			let some = some.to_vec();
			scope.spawn(move || some.into_iter().for_each(run));
		}
	});
}

/// How the way that a fetch went ends before the next part of it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
	Cut,
	Goaway,
	Better,
	/// There is a better one before the first part is over, and it is cut after that.
	Both,
}

/// A fetch of more groups than there is room for asks for the rest once it has the first ones. When there is another way by then,
/// that brings them, and nothing that the first one still says counts for the second, nor does its end.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_has_parts_of_two_sessions() {
	const GROUPS: u64 = 300;
	let ways = [Way::Cut, Way::Goaway, Way::Better, Way::Both];
	let cases = ways
		.into_iter()
		.flat_map(|way| (0..if way == Way::Both { 100 } else { 12 }).map(move |rounds| (way, rounds)));
	each(cases.collect(), |(way, rounds)| {
		let mut net = Net::new(4);
		net.link(1, 0, 7, false);
		net.link(2, 0, 7, false);
		let first = net.dial(3, 1, &[7], true, 5, None);
		net.dial(3, 2, &[7], true, 20, None);
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in 0..GROUPS {
			net.nodes[0].write(track, key * 10, &[&key.to_be_bytes()]);
		}
		net.run();
		let reader = net.nodes[3].subscribe_from("room", "video", Since::Oldest, End::None);
		net.run();
		let mut got = BTreeMap::new();
		assert_eq!(all(&mut net, 3, reader, &mut got), Got::Pending);
		// The first group is late, so that no other can go on before it.
		net.holds = vec![(first, vec![0, 3, 1, 0, 0])];
		net.run();
		assert_eq!(net.held.len(), 1);
		if way == Way::Both {
			net.dial(3, 2, &[7], true, 1, None);
			net.random = Some(net::Random::new(rounds + 1000));
			net.nodes[3].lazy = Some(net::Random::new(rounds));
		}
		(net.holds, net.held) = Default::default();
		for _ in 0..if way == Way::Both { 100 } else { rounds } {
			if !net.nodes[3].late.is_empty() {
				break;
			}
			net.round();
		}
		match way {
			Way::Cut | Way::Both => net.sever(first),
			Way::Goaway => net.nodes[1].goaway(first),
			Way::Better => {
				net.dial(3, 2, &[7], true, 1, None);
			}
		}
		net.nodes[0].finish(track, Some((GROUPS - 1) * 10));
		net.run();
		finish(&mut net, 3, reader, &mut got);
		assert!(got.iter().all(|(key, bytes)| bytes[..] == (key / 10).to_be_bytes()));
		assert_eq!(got.len() as u64, GROUPS, "{way:?} {rounds}");
		net.nodes[3].unsubscribe(reader);
		close(net);
	});
}

/// A peer whose way is gone resets the groups of a fetch before the fetch itself. That says nothing of those groups, so the next
/// peer is asked for them, however much of them came.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_group_cut_with_its_fetch_comes_from_the_next() {
	for had in few([1, 2, 4, 0]) {
		let mut net = Net::new(4);
		net.link(1, 0, 7, false);
		net.link(2, 0, 7, false);
		let near = net.dial(3, 1, &[7], true, 5, None);
		net.dial(3, 2, &[7], true, 20, None);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].write(track, 0, &[b"one", b"two"]);
		net.nodes[0].write(track, 10, &[b"three"]);
		net.run();
		let reader = net.nodes[3].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(10));
		let start = [0, 3, 1, 0, 0];
		net.holds = vec![(near, start.to_vec())];
		let mut got = BTreeMap::new();
		// What is live says where the fetch ends.
		for _ in 0..2 {
			net.run();
			assert_eq!(all(&mut net, 3, reader, &mut got), Got::Pending);
		}
		assert!(!net.held.is_empty(), "nothing is fetched");
		let (stream, fetch) = (1002, 13);
		let bytes = [&start[..], &b"\x04one"[..had]].concat();
		for out in [
			Out::Open { stream },
			Out::Write { stream, bytes },
			Out::Reset { stream, code: 1 },
			Out::Reset {
				stream: fetch,
				code: UNROUTABLE,
			},
		] {
			net.nodes[3].take(near, out);
		}
		net.run();
		finish(&mut net, 3, reader, &mut got);
		assert_eq!(got.into_iter().collect::<Vec<_>>(), [(0, b"onetwo".to_vec())], "{had}");
		close(net);
	}
}

/// What a session of moq-lite-07 has of the first groups up to `end` once it fetches these, and whose streams are held.
fn fetching(end: u8) -> (Net, u64, (u32, usize)) {
	let mut net = Net::new(2);
	let conn = net.link(1, 0, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	for key in 0..=end {
		net.nodes[0].write(track, key as u64, &[b"one", b"two"]);
	}
	net.run();
	let reader = net.nodes[1].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(end as u64));
	net.holds = (0..end).map(|key| (conn, vec![0, 3, 1, key, 0])).collect();
	// What is live says where the fetch ends.
	for _ in 0..2 {
		net.run();
		assert_eq!(net.nodes[1].poll(reader), Got::Pending);
	}
	net.run();
	assert_eq!(net.held.len(), end as usize, "not all is fetched");
	(net, conn, reader)
}

/// Such a group comes on another stream, and is cut within its first frame.
fn cut_short(net: &mut Net, conn: u64, key: u8) {
	let stream = 1002 + 4 * key as u64;
	let bytes = vec![0, 3, 1, key, 0, 4, b'o', b'n'];
	net.nodes[1].take(conn, Out::Open { stream });
	net.nodes[1].take(conn, Out::Write { stream, bytes });
	net.nodes[1].take(conn, Out::Reset { stream, code: 1 });
}

const DROPPED: Got = Got::Dropped {
	start: 0,
	end: 1,
	permanent: false,
};

/// A group of a fetch that is cut alone is one that its publisher names, before or after. The reader hears of that at once, and of
/// one that is never named after a while, or once the fetch is over.
#[test]
fn a_group_cut_without_its_fetch_is_dropped() {
	let name = || Out::Write {
		stream: 13,
		bytes: b"\x02\x02\0\x01".to_vec(),
	};
	let end = || Out::Fin { stream: 13 };
	for (before, after) in few([
		(None, None),
		(None, Some(name())),
		(Some(name()), None),
		(None, Some(end())),
	]) {
		let (mut net, conn, reader) = fetching(1);
		let is_named = before.is_some();
		before.into_iter().for_each(|out| net.nodes[1].take(conn, out));
		cut_short(&mut net, conn, 0);
		net.run();
		if !is_named {
			assert_eq!(net.nodes[1].poll(reader), Got::Pending);
			match after {
				Some(out) => net.nodes[1].take(conn, out),
				None => {
					let now = net.nodes[1].now;
					let due = net.nodes[1].with(reader.0, |track, _, _| track.deadline());
					assert_eq!(due, Some(now + SECOND));
					net.wait(SECOND - 1);
					assert_eq!(net.nodes[1].poll(reader), Got::Pending);
					net.wait(1);
				}
			}
			net.run();
		}
		assert_eq!(net.nodes[1].poll(reader), DROPPED);
		assert_eq!(net.nodes[1].poll(reader), Got::Finished);
		close(net);
	}
}

/// Only so many wait for that at a time, and the oldest gives way.
#[test]
#[cfg_attr(miri, ignore = "as slow as its groups are many")]
fn few_cut_groups_wait_for_their_names() {
	const MOST: u8 = 64;
	let (mut net, conn, reader) = fetching(MOST + 1);
	let now = net.nodes[1].now;
	for key in 0..=MOST {
		cut_short(&mut net, conn, key);
		net.run();
		let due = net.nodes[1].with(reader.0, |track, _, _| track.deadline());
		assert_eq!(due, Some(now + SECOND + (key / MOST) as u64), "{key}");
		net.wait(1);
	}
	close(net);
}

/// The latest group of a range that ends may be one that its publisher is yet to end. That goes on live, though none can be fetched.
#[test]
fn the_open_group_of_a_range_that_ends_goes_on() {
	let mut net = Net::new(2);
	let raw = net.link(1, 0, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].with(track, |track, _, now| {
		assert!(track.open(0, Prev::First, now));
		track.append(0, 0, b"one", None, now);
	});
	net.run();
	net.deaf = [1].into();
	let ask = b"\x02\x1a\0\x04room\x03cam\0\0\x05video\x01\x80\x01\0\x02\x02\0\0";
	net.nodes[0].take(raw, Out::Open { stream: 100 });
	net.nodes[0].take(
		raw,
		Out::Write {
			stream: 100,
			bytes: ask.to_vec(),
		},
	);
	net.run();
	let is_one = |out: &(usize, Out)| matches!(out, (1, Out::Write { bytes, .. }) if bytes == b"one");
	assert!(net.unheard.iter().any(is_one), "{:?}", net.unheard);
	close(net);
}

/// How often each of these payloads was sent.
fn sent(net: &Net, payloads: &[&[u8]]) -> Vec<usize> {
	let sent = net.sent.as_ref().expect("all that was sent");
	let count = |payload: &[u8]| {
		sent.iter()
			.filter(|out| matches!(out, Out::Write { bytes, .. } if bytes == payload))
			.count()
	};
	payloads.iter().map(|payload| count(payload)).collect()
}

/// What a reader of group 0, or of that and all later ones, gets when group 1 is the live edge. Group 0 ends after so many rounds.
fn beside_the_live_edge(version: u64, end: End, rounds: usize, seed: Option<u64>) {
	let what = format!("version {version}, {end:?}, {rounds} rounds, seed {seed:?}");
	let mut net = Net::new(2);
	net.link(1, 0, version, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].with(track, |track, _, now| {
		assert!(track.open(0, Prev::First, now));
		track.append(0, 0, b"one", None, now);
		assert!(track.open(1, Prev::Group(0), now));
		track.append(1, 1, b"three", None, now);
		track.end(1, Finish::Whole { end_ts: None }, now);
	});
	net.run();
	net.sent = Some(Vec::new());
	net.random = seed.map(net::Random::new);
	let reader = net.nodes[1].subscribe_from("room", "video", Since::Oldest, end);
	let mut keys = Vec::new();
	let mut hear = |net: &mut Net| {
		loop {
			match net.nodes[1].poll(reader) {
				Got::Group { key, frame: 0 } => keys.push(key),
				Got::Again => {}
				it @ (Got::Pending | Got::Finished) => return it,
				it => panic!("{what}: {it:?}"),
			}
		}
	};
	for _ in 0..rounds {
		net.round();
		hear(&mut net);
	}
	net.nodes[0].with(track, |track, _, now| {
		track.append(0, 0, b"two", None, now);
		track.end(0, Finish::Whole { end_ts: None }, now);
	});
	for _ in 0..4 {
		net.run();
		hear(&mut net);
	}
	let is_bounded = end != End::None;
	assert_eq!(hear(&mut net) == Got::Finished, is_bounded, "{what}");
	keys.sort();
	assert_eq!(keys, if is_bounded { vec![0] } else { vec![0, 1] }, "{what}");
	assert_eq!(
		net.nodes[1].frames(reader, 0),
		(vec![b"one".to_vec(), b"two".to_vec()], true),
		"{what}"
	);
	assert_eq!(sent(&net, &[b"one", b"two"]), [1, 1], "{what}");
	if is_bounded {
		// It may only come as what is live, which says where the past ends.
		assert!(sent(&net, &[b"three"]) <= vec![1], "{what}");
	}
	net.nodes[1].unsubscribe(reader);
	close(net);
}

/// A group that its publisher is yet to end goes on live though a later one came, and comes once. Whether it ends before its reader
/// is there, while that is handed from one part to the next, or long after makes no difference.
#[test]
fn an_open_group_before_the_live_edge_goes_on() {
	let mut cases = Vec::new();
	for version in few([7, 6, 5]) {
		for end in few([End::BeforeKey(1), End::None]) {
			cases.extend((0..16).map(|rounds| (version, end, rounds, None)));
			cases.extend((0..60).map(|seed| (version, end, seed as usize % 20, Some(seed))));
		}
	}
	each(cases, |(version, end, rounds, seed)| {
		beside_the_live_edge(version, end, rounds, seed)
	});
}

/// So do two at once. Neither is given up while the other is on its way, and the reader never gets the one that its range ends before.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn all_open_groups_of_a_range_go_on() {
	for version in [7, 6, 5] {
		let mut net = Net::new(2);
		net.link(1, 0, version, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].with(track, |track, _, now| {
			for (key, prev) in [(0, Prev::First), (1, Prev::Group(0)), (2, Prev::Group(1))] {
				assert!(track.open(key, prev, now));
				track.append(key, key, &[b'a' + key as u8; 9], None, now);
			}
		});
		net.run();
		net.sent = Some(Vec::new());
		let reader = net.nodes[1].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(2));
		let mut got = Vec::new();
		for step in 0..8 {
			net.run();
			loop {
				match net.nodes[1].poll(reader) {
					Got::Group { key, .. } => got.push(key),
					Got::Again => {}
					Got::Pending | Got::Finished => break,
					it => panic!("version {version}: {it:?}"),
				}
			}
			if step == 3 {
				// Both are on their way, though a fetch only gives its reader those that are over.
				assert_eq!(sent(&net, &[&[b'a'; 9], &[b'b'; 9]]), [1, 1], "version {version}");
				for key in [1, 0] {
					net.nodes[0].end(track, key);
				}
			}
		}
		assert_eq!(got, [0, 1], "version {version}");
		assert_eq!(net.nodes[1].poll(reader), Got::Finished, "version {version}");
		for key in got {
			assert_eq!(
				net.nodes[1].frames(reader, key),
				(vec![vec![b'a' + key as u8; 9]], true)
			);
		}
		assert_eq!(sent(&net, &[&[b'a'; 9], &[b'b'; 9]]), [1, 1], "version {version}");
		close(net);
	}
}

/// A group that isn't there is still dropped next to one that is open: for good if its publisher used no such key, and else not.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn what_is_gone_is_dropped_beside_an_open_group() {
	for version in [7, 6, 5] {
		for permanent in [false, true] {
			let what = format!("version {version}, permanent {permanent}");
			let mut net = Net::new(2);
			net.link(1, 0, version, false);
			let track = net.nodes[0].publish("room", "cam", "video");
			net.nodes[0].with(track, |track, _, now| {
				let prev = if permanent { Prev::First } else { Prev::Unknown };
				assert!(track.open(5, prev, now));
				track.append(5, 5, b"one", None, now);
				assert!(track.open(9, Prev::Group(5), now));
				track.append(9, 9, b"two", None, now);
			});
			net.run();
			let reader = net.nodes[1].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(9));
			let (mut got, mut dropped) = (Vec::new(), Vec::new());
			for step in 0..6 {
				net.run();
				loop {
					match net.nodes[1].poll(reader) {
						Got::Group { key, .. } => got.push(key),
						Got::Dropped {
							start,
							end,
							permanent: false,
						} => dropped.push((start, end)),
						Got::Again | Got::Dropped { .. } => {}
						Got::Pending | Got::Finished => break,
						it => panic!("{what}: {it:?}"),
					}
				}
				if step == 3 {
					net.nodes[0].end(track, 5);
				}
			}
			assert_eq!(got, [5], "{what}");
			// Before moq-lite-07 a peer can't say that there never was any.
			let expected = match (version, permanent) {
				(7, true) => vec![],
				(7, false) => vec![(0, 5)],
				_ => vec![(0, 5), (6, 9)],
			};
			assert_eq!(dropped, expected, "{what}");
			assert_eq!(net.nodes[1].frames(reader, 5), (vec![b"one".to_vec()], true), "{what}");
			close(net);
		}
	}
}

/// The rest of such a fetch may be asked for over the same session, on which a group that was let go of is still on its way. What
/// came of that is no part of the group that the next subscription brings.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn what_is_late_for_one_part_is_not_of_the_next() {
	const GROUPS: u64 = 300;
	each((0..80).collect(), |seed: u64| {
		let mut net = Net::new(2);
		let conn = net.link(1, 0, 7, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in 0..GROUPS {
			let bytes = key.to_be_bytes();
			net.nodes[0].write(track, key * 10, &[&bytes[..4], &bytes[4..6], &bytes[6..]]);
		}
		net.run();
		let reader = net.nodes[1].subscribe_from("room", "video", Since::Oldest, End::None);
		net.run();
		let mut got = BTreeMap::new();
		assert_eq!(all(&mut net, 1, reader, &mut got), Got::Pending);
		// The first group and the last one that isn't live, whose key is 2980.
		net.holds = vec![(conn, vec![0, 3, 1, 0, 0]), (conn, vec![0, 4, 1, 139, 164, 0])];
		net.run();
		assert_eq!(net.held.len(), 2);
		(net.holds, net.held) = Default::default();
		net.random = Some(net::Random::new(seed));
		net.nodes[1].lazy = Some(net::Random::new(seed + 1000));
		net.nodes[0].finish(track, Some((GROUPS - 1) * 10));
		finish(&mut net, 1, reader, &mut got);
		assert_eq!(got.len() as u64, GROUPS);
		assert!(got.iter().all(|(key, bytes)| bytes[..] == (key / 10).to_be_bytes()));
		net.nodes[1].unsubscribe(reader);
		close(net);
	});
}

/// Whoever wants a group from a key on asks each source for it, so one that takes over is asked too. The publisher hears it once.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_wish_goes_on_to_the_next_source() {
	for (way, inner) in few([Way::Cut, Way::Goaway, Way::Better].into_iter().flat_map(|way| INNER.map(|inner| (way, inner)))) {
		for rounds in few(0..3) {
			let mut net = Net::new(4);
			net.link(1, 0, inner, false);
			net.link(2, 0, inner, false);
			let first = net.dial(3, 1, &[inner], true, 5, None);
			let second = net.dial(3, 2, &[inner], true, 20, None);
			let track = net.nodes[0].publish("room", "cam", "video");
			net.nodes[0].write(track, 0, &[b"one"]);
			net.run();
			let reader = net.nodes[3].subscribe("room", "video");
			net.run();
			assert_eq!(net.nodes[0].asked(), []);
			net.stalled.insert(first);
			net.nodes[3].want_group("room", "cam", "video", 10);
			for _ in 0..rounds {
				net.round();
			}
			let carried = |net: &Net| net.carried.get(&second).copied().unwrap_or(0);
			let before = carried(&net);
			match way {
				Way::Cut | Way::Both => net.sever(first),
				Way::Goaway => {
					// Nor does that get there.
					net.stalled.clear();
					net.nodes[1].goaway(first);
				}
				Way::Better => {
					net.dial(3, 2, &[inner], true, 1, None);
				}
			}
			net.run();
			let asked = net.nodes[0].asked();
			assert_eq!(
				asked,
				[(track, Request::Refresh { key: 10 })],
				"{way:?} {rounds} by {inner}: {} bytes",
				carried(&net) - before
			);
			net.nodes[3].unsubscribe(reader);
			close(net);
		}
	}
}

/// One that a newer group has met isn't asked for again, though its key is lower: nobody was promised more than that.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_met_wish_goes_nowhere() {
	for inner in few(INNER) {
		let mut net = Net::new(4);
		net.link(1, 0, inner, false);
		net.link(2, 0, inner, false);
		let first = net.dial(3, 1, &[inner], true, 5, None);
		net.dial(3, 2, &[inner], true, 20, None);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].write(track, 0, &[b"one"]);
		net.run();
		let reader = net.nodes[3].subscribe("room", "video");
		net.run();
		net.nodes[3].want_group("room", "cam", "video", 10);
		net.run();
		assert_eq!(net.nodes[0].asked(), [(track, Request::Refresh { key: 10 })], "{inner}");
		net.nodes[0].write(track, 1, &[b"two"]);
		net.run();
		net.cut(first);
		assert_eq!(net.nodes[0].asked(), [], "{inner}");
		net.nodes[3].unsubscribe(reader);
		close(net);
	}
}

/// A relay that has nothing of a track passes on a fetch of what is past, in whichever order it hears of what the track is and gets
/// the groups. It has nothing live that would tell it to go on.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_needs_nothing_live() {
	let versions: &[u64] = if cfg!(miri) { &[7] } else { &VERSIONS[4..] };
	let cases = versions
		.iter()
		.flat_map(|version| (0..100).map(|seed| (*version, seed)));
	each(cases.collect(), |(version, seed)| {
		let inner = if cfg!(miri) { 7 } else { INNER[seed as usize / 2 % 3] };
		let mut net = Net::new(3);
		// A node goes by its sessions in this order.
		if seed % 2 == 0 {
			net.link(1, 0, inner, false);
			net.link(2, 1, version, false);
		} else {
			net.link(2, 1, version, false);
			net.link(1, 0, inner, false);
		}
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in 0..4 {
			net.nodes[0].write(track, key * 10, &[&key.to_be_bytes()]);
		}
		net.run();
		if seed < 2 {
			// All comes at once, and nothing is done of what can wait.
			net.nodes[1].lazy = Some(net::Random::none());
		} else {
			net.random = Some(net::Random::new(seed));
			net.nodes[1].lazy = Some(net::Random::new(seed + 1000));
		}
		let end = End::BeforeKey(20);
		let reader = net.nodes[2].subscribe_from("room", "video", Since::Oldest, end);
		let mut got = BTreeMap::new();
		finish(&mut net, 2, reader, &mut got);
		assert_eq!(
			got.into_keys().collect::<Vec<_>>(),
			[0, 10],
			"version {version} by {inner}, seed {seed}"
		);
		net.nodes[2].unsubscribe(reader);
		close(net);
	});
}

/// A peer asks a cold relay for the past alone, which has nothing live to go by. The relay hears what the track is last.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_alone_waits_for_what_the_track_is() {
	// No group is given before that is known, and it takes nothing else to have it go on.
	let head = (
		2,
		Out::Write {
			stream: 10,
			bytes: vec![0, 3, 0, 0, 0],
		},
	);
	let is_over = |net: &Net, start| {
		net.unheard.contains(&(
			2,
			Out::Write {
				stream: 101,
				bytes: vec![3, 2, start, 8],
			},
		))
	};
	// All up to 8, of which there is only group 0, and what is from 5 on.
	for has_group in few([true, false]) {
		let range: &[u8] = if has_group { &[0, 2, 8, 0] } else { &[2, 5, 0, 2, 8, 0] };
		let mut net = Net::new(3);
		let first = net.link(1, 0, 7, false);
		let raw = net.link(2, 1, 7, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in 0..4 {
			net.nodes[0].write(track, key * 10, &[&key.to_be_bytes()]);
		}
		net.run();
		net.deaf = [2].into();
		// What the track is.
		net.holds = vec![(first, vec![7, 128, 0, 131, 232, 0, 0, 0])];
		let mut ask = b"\0\x04room\x03cam\0\0\x05video\x01\x80\x01".to_vec();
		ask.extend(range);
		ask.push(0);
		net.inject(1, raw, 100, &message(&[2], &ask));
		net.run();
		assert!(
			!net.held.is_empty() && !net.unheard.contains(&head),
			"{:?}",
			net.unheard
		);
		(net.holds, net.held) = Default::default();
		net.run();
		assert_eq!(net.unheard.contains(&head), has_group, "{:?}", net.unheard);
		assert!(is_over(&net, if has_group { 1 } else { 5 }), "{:?}", net.unheard);
		close(net);
	}
}

/// The next source of a fetch may be of another kind than the last one, and is asked for what is left of it.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_goes_on_over_another_kind() {
	for (near, far, last) in few(trios().rev()) {
		for rounds in few((0..16).rev()) {
			let mut net = Net::new(4);
			net.link(1, 0, near, false);
			net.link(2, 0, last, false);
			let first = net.dial(3, 1, &[near], true, 5, None);
			net.dial(3, 2, &[far], true, 20, None);
			let track = net.nodes[0].publish("room", "cam", "video");
			for key in 0..5 {
				net.nodes[0].write(track, key * 10, &[b"one", b"two"]);
			}
			net.run();
			let reader = net.nodes[3].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(40));
			for _ in 0..rounds {
				net.round();
			}
			net.cut(first);
			let mut got = BTreeMap::new();
			finish(&mut net, 3, reader, &mut got);
			let got: Vec<u64> = got.into_keys().collect();
			assert_eq!(got, [0, 10, 20, 30], "{near} to {far} by {last} after {rounds}");
			net.nodes[3].unsubscribe(reader);
			close(net);
		}
	}
}

/// A relay that only brings what comes after the latest group knows which one that is, but doesn't have it. Whoever wants it there
/// still gets it.
#[test]
fn what_is_live_comes_to_a_relay_that_goes_on_after_it() {
	for (near, far, last) in few(trios().rev()) {
		let mut net = Net::new(4);
		net.link(1, 0, near, false);
		net.link(2, 0, last, false);
		let first = net.dial(3, 1, &[near], true, 5, None);
		net.dial(3, 2, &[far], true, 20, None);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].write(track, 40, &[b"one", b"two"]);
		net.run();
		let old = net.nodes[3].subscribe_from("room", "video", Since::Latest, End::None);
		let mut olds = BTreeMap::new();
		net.run();
		assert_eq!(all(&mut net, 3, old, &mut olds), Got::Pending);
		net.cut(first);
		net.run();
		let new = net.nodes[2].subscribe_from("room", "video", Since::Latest, End::None);
		net.run();
		let mut news = BTreeMap::new();
		assert_eq!(all(&mut net, 2, new, &mut news), Got::Pending);
		assert_eq!(news.keys().collect::<Vec<_>>(), [&40], "{near} to {far} by {last}");
		net.nodes[0].write(track, 50, &[b"three"]);
		net.run();
		assert_eq!(all(&mut net, 2, new, &mut news), Got::Pending);
		assert_eq!(all(&mut net, 3, old, &mut olds), Got::Pending);
		assert_eq!(news.keys().collect::<Vec<_>>(), [&40, &50], "{near} to {far} by {last}");
		assert_eq!(olds.keys().collect::<Vec<_>>(), [&40, &50], "{near} to {far} by {last}");
		net.nodes[2].unsubscribe(new);
		net.nodes[3].unsubscribe(old);
		close(net);
	}
}
