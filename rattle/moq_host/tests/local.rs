//! A publisher that makes its tracks when someone asks for them, and that brings what isn't held any more.

mod net;

use moq_host::{End, Finish, Got, Out, Peek, Prev, Read, Request, Since, Wrote};
use net::{Deflater, KIXEL, Net, VERSIONS, few, inflate, moqt};

/// A publisher that has a broadcast and none of its tracks yet, a relay, and two subscribers.
fn hub(version: u64) -> Net {
	let mut net = Net::new(4);
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	net.link(3, 1, version, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	net
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// The track that the publisher is still asked for. What peers want of a track that fails may come and go again on the way.
fn made(net: &mut Net) -> u32 {
	let asked = net.nodes[0].asked();
	let Some((number, Request::Make)) = asked.last().copied() else {
		panic!("{asked:?}")
	};
	for pair in asked.rchunks(2) {
		assert!(
			matches!(pair, [(_, Request::Make)] | [(_, Request::Unmade), (_, Request::Make)]),
			"{asked:?}"
		);
	}
	number
}

/// What a reader gets next besides what there never was.
fn next(net: &mut Net, at: usize, reader: (u32, usize)) -> Got {
	loop {
		match net.nodes[at].poll(reader) {
			Got::Dropped { .. } => {}
			got => return got,
		}
	}
}

/// The publisher is asked once, however many wait, and all of them get the track that it makes.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_track_is_made_when_someone_asks_for_it() {
	for version in few(VERSIONS.iter().rev().copied()) {
		let mut net = hub(version);
		let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "video")));
		net.run();
		let here = net.nodes[0].subscribe("room", "video");
		let asked = net.nodes[0].asked();
		assert_eq!(asked, [(here.0, Request::Make)], "version {version}");
		for (at, reader) in readers {
			assert_eq!(net.nodes[at].poll(reader), Got::Pending);
		}
		assert!(net.nodes[0].with(here.0, |track, origin, now| {
			track.accept(origin, 0, 1000, None, false, now)
		}));
		net.run();
		net.nodes[0].write(here.0, 0, &[b"one"]);
		net.run();
		for (at, reader) in readers {
			assert_eq!(
				net.nodes[at].poll(reader),
				Got::Group { key: 0, frame: 0 },
				"version {version}"
			);
			assert_eq!(net.nodes[at].frames(reader, 0).0, [b"one"]);
		}
		assert_eq!(net.nodes[0].poll(here), Got::Group { key: 0, frame: 0 });
		assert_eq!(net.nodes[0].asked(), []);
		close(net);
	}
}

/// One that the publisher refuses fails for all who wait, and whoever comes later asks again.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_track_that_is_refused_fails_for_those_who_wait() {
	for version in few(VERSIONS.iter().rev().copied()) {
		let mut net = hub(version);
		for _ in 0..2 {
			let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "video")));
			net.run();
			let number = made(&mut net);
			net.nodes[0].with(number, |track, origin, now| track.refuse(origin, now));
			net.run();
			net.nodes[0].refuse_all();
			net.run();
			for (at, reader) in readers {
				assert_eq!(net.nodes[at].poll(reader), Got::Failed, "version {version}");
				net.nodes[at].unsubscribe(reader);
			}
			net.run();
		}
		close(net);
	}
}

/// The publisher hears when nobody waits any more, and nothing is left of the request.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_request_ends_with_the_last_who_waits() {
	for version in few(VERSIONS.iter().rev().copied()) {
		let mut net = hub(version);
		let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "video")));
		net.run();
		let asked = net.nodes[0].asked();
		let [(number, Request::Make)] = asked[..] else {
			panic!("version {version}: {asked:?}")
		};
		for (at, reader) in readers {
			assert_eq!(net.nodes[0].asked(), []);
			net.nodes[at].unsubscribe(reader);
			net.run();
		}
		assert_eq!(net.nodes[0].asked(), [(number, Request::Unmade)], "version {version}");
		assert!(net.nodes[0].is_idle(number));
		close(net);
	}
}

/// Nobody makes a track of a broadcast that is over, so whoever waits for one is told so.
#[test]
fn a_request_ends_with_the_broadcast() {
	for version in few(VERSIONS.iter().rev().copied()) {
		let mut net = Net::new(3);
		net.link(0, 1, version, false);
		net.link(2, 1, version, false);
		let route = net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		let number = net.nodes[0].asked()[0].0;
		net.nodes[0].origin.end(route);
		net.run();
		assert_eq!(net.nodes[0].asked(), [(number, Request::Unmade)], "version {version}");
		assert_eq!(net.nodes[2].poll(reader), Got::Failed, "version {version}");
		net.nodes[2].unsubscribe(reader);
		net.run();
		assert!(net.nodes[0].is_idle(number));
		close(net);
	}
}

/// A publisher that gives a track up fails those who read it, and the next one asks for it again.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_track_that_its_publisher_gives_up_is_asked_for_again() {
	for version in few(VERSIONS.iter().rev().copied()) {
		let mut net = hub(version);
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		let number = net.nodes[0].asked()[0].0;
		let accept = |net: &mut Net| {
			net.nodes[0].with(number, |track, origin, now| {
				track.accept(origin, 0, 1000, None, false, now)
			})
		};
		assert!(accept(&mut net));
		net.nodes[0].write(number, 0, &[b"one"]);
		net.run();
		assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
		net.nodes[0].with(number, |track, origin, now| track.quit(origin, now));
		net.run();
		assert_eq!(net.nodes[2].poll(reader), Got::Failed, "version {version}");
		net.nodes[2].unsubscribe(reader);
		net.run();
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		assert_eq!(made(&mut net), number);
		assert!(accept(&mut net));
		net.nodes[0].write(number, 1, &[b"two"]);
		net.run();
		// The first group is still what it was, and may come again.
		let mut keys = Vec::new();
		while let Got::Group { key, .. } = net.nodes[2].poll(reader) {
			keys.push(key);
			net.nodes[2].frames(reader, key);
		}
		assert_eq!(keys.last(), Some(&1), "version {version}: {keys:?}");
		close(net);
	}
}

/// A subscriber's wish for a group gets to the publisher, once.
#[test]
fn a_refresh_gets_to_the_publisher() {
	let mut net = hub(7);
	let track = net.nodes[0].create("room", "cam", "video", false);
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 3, &[b"one"]);
	net.run();
	assert_eq!(net.nodes[0].asked(), []);
	// SUBSCRIBE_REFRESH on the subscription's stream, for a group at 10 or later, and again.
	let mut carried = Vec::new();
	for _ in 0..3 {
		net.nodes[1].want_group("room", "cam", "video", 10);
		net.run();
		carried.push(net.carried.clone());
	}
	assert!(
		carried[0] == carried[1] && carried[1] == carried[2],
		"it is asked again"
	);
	assert_eq!(net.nodes[0].asked(), [(track, Request::Refresh { key: 10 })]);
	// Whoever else wants it asks for nothing new.
	net.nodes[0].want_group("room", "cam", "video", 10);
	net.nodes[0].want_group("room", "cam", "video", 9);
	assert_eq!(net.nodes[0].asked(), []);
	// One that wants too much is behind a relay, or here.
	const MOST: u64 = (1 << 62) - 1;
	for (at, latest) in [(1, 12), (0, 15)] {
		net.nodes[at].want_group("room", "cam", "video", latest - 1);
		net.nodes[at].want_group("room", "cam", "video", MOST);
		net.run();
		let asked = net.nodes[0].asked();
		assert_eq!(asked.last(), Some(&(track, Request::Refresh { key: MOST })));
		net.nodes[0].write(track, latest, &[b"two"]);
		net.run();
		net.nodes[1].want_group("room", "cam", "video", latest - 1);
		net.run();
		assert_eq!(net.nodes[0].asked(), []);
		// The others want no less since.
		net.nodes[1].want_group("room", "cam", "video", latest + 1);
		net.run();
		assert_eq!(net.nodes[0].asked(), [(track, Request::Refresh { key: latest + 1 })]);
	}
	// Whoever takes none of its requests finds only the last wish.
	net.nodes[0].with(track, |track, _, _| {
		(20..30).for_each(|key| track.refresh(key));
		assert_eq!(track.request(), Some(Request::Refresh { key: 29 }));
		assert_eq!(track.request(), None);
	});
	net.nodes[2].unsubscribe(reader);
	close(net);
}

/// What a reader got of a track that is over there.
#[derive(Debug, Default, PartialEq)]
struct Seen {
	groups: Vec<(u64, Vec<Vec<u8>>, bool)>,
	lost: Vec<(u64, u64, bool)>,
}

/// Answers whatever the publisher is asked to bring, with groups of a frame each at every tenth key, and of nothing at 20.
fn archive(net: &mut Net, track: u32) -> bool {
	let mut is_busy = false;
	for (number, request) in net.nodes[0].asked() {
		assert_eq!(number, track);
		let Request::Open {
			fetch,
			start,
			end,
			is_probe,
			..
		} = request
		else {
			continue;
		};
		is_busy = true;
		net.nodes[0].with(track, |track, _, now| {
			let end = end.unwrap_or(u64::MAX);
			let from = match start {
				Since::Position { group, .. } => group.div_ceil(10) * 10,
				Since::Oldest => 0,
				start => panic!("{start:?}"),
			};
			track.locate(fetch, (from < end).then_some(from), Some(end), now);
			if is_probe {
				return;
			}
			for key in (from..end).step_by(10) {
				let prev = key.checked_sub(10).map_or(Prev::First, Prev::Group);
				if key == 20 {
					track.skip_past(fetch, 11, 21, true, now);
					continue;
				}
				assert_eq!(track.open_past(fetch, key, prev, 0, now), Wrote::Kept);
				for at in 0..2 {
					assert_eq!(
						track.append_past(fetch, key, key + at, format!("{key}.{at}").as_bytes(), None, now),
						Wrote::Kept
					);
				}
				track.end_past(fetch, key, Finish::Whole { end_ts: None }, now);
			}
			track.end_fetch(fetch, false, now);
		});
	}
	is_busy
}

/// What isn't held any more comes from the publisher's handler, frame by frame, and is held after that.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_handler_brings_what_is_not_held() {
	for version in few(VERSIONS.iter().rev().copied().filter(|version| *version >= 5)) {
		let mut net = hub(version);
		net.nodes[0].cache = 0;
		let track = net.nodes[0].create("room", "cam", "video", false);
		net.nodes[0].with(track, |track, _, _| track.handle(true));
		net.nodes[0].passed(track, 30);
		net.nodes[0].write(track, 40, &[b"live"]);
		net.run();
		for at in [2, 3] {
			let reader = net.nodes[at].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(40));
			let (mut seen, mut idle) = (Seen::default(), 0);
			loop {
				match net.nodes[at].poll(reader) {
					Got::Group { key, .. } => {
						let (frames, is_whole) = net.nodes[at].frames(reader, key);
						seen.groups.push((key, frames, is_whole));
					}
					Got::Dropped { start, end, permanent } => seen.lost.push((start, end, permanent)),
					Got::Finished => break,
					Got::Pending => {
						idle += 1;
						assert!(idle < 10, "version {version}: nothing comes after {seen:?}");
						if archive(&mut net, track) {
							idle = 0;
						} else {
							// Older versions can't say that there is nothing between two groups, so it takes them a second.
							net.wait(1_000_000_000);
						}
					}
					got => panic!("version {version}: {got:?} after {seen:?}"),
				}
				net.run();
			}
			seen.groups.sort();
			let group = |key: u64| {
				(
					key,
					(0..2).map(|at| format!("{key}.{at}").into_bytes()).collect::<Vec<_>>(),
					true,
				)
			};
			assert_eq!(seen.groups, [group(0), group(10), group(30)], "version {version}");
			// Older versions can't say that there never was one.
			let is_lost = seen
				.lost
				.iter()
				.any(|(start, end, permanent)| !permanent && (*start..*end).contains(&20));
			assert_eq!(is_lost, version < 7, "version {version}: {:?}", seen.lost);
		}
		close(net);
	}
}

/// A node that fetches groups from a peer publishes the same broadcast itself, and then the peer is gone. Its handler brings the
/// rest, and nothing twice. If the peer said at last that it ends before a group that it brought already, the rest still has that one.
#[test]
fn a_handler_brings_the_rest_of_a_fetch() {
	for (had, is_short) in few([(1, false), (0, false), (0, true)]) {
		let mut net = Net::new(2);
		let conn = net.link(0, 1, 7, false);
		let peers = net.nodes[1].publish("room", "cam", "video");
		for (at, key) in [0, 10, 30, 40].into_iter().enumerate() {
			let prev = [Prev::First, Prev::Group(0), Prev::Group(10), Prev::Group(30)][at];
			net.nodes[1].with(peers, |track, _, now| {
				assert!(track.open(key, prev, now));
				for at in 0..2 {
					let bytes = format!("{key}.{at}");
					assert_eq!(track.append(key, key + at, bytes.as_bytes(), None, now), Wrote::Kept);
				}
				track.end(key, Finish::Whole { end_ts: None }, now);
			});
		}
		net.run();
		let reader = net.nodes[0].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(40));
		net.holds = [0, 10, 30]
			.into_iter()
			.skip(had)
			.take(if is_short { 2 } else { 3 })
			.map(|key| (conn, group_start(key)))
			.collect();
		let mut groups = Vec::new();
		let mut read = |net: &mut Net| {
			loop {
				match net.nodes[0].poll(reader) {
					Got::Group { key, .. } => groups.push((key, net.nodes[0].frames(reader, key))),
					Got::Dropped { .. } => {}
					got => return got,
				}
			}
		};
		assert_eq!(read(&mut net), Got::Pending);
		net.run();
		assert_eq!(read(&mut net), Got::Pending);
		net.run();
		assert!(!net.held.is_empty());
		if is_short {
			net.inject(0, conn, 13, &[1, 1, 11]);
		}
		assert_eq!(read(&mut net), Got::Pending);
		let end = if is_short { 31 } else { 40 };
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let track = net.nodes[0].create("room", "cam", "video", false);
		assert_eq!(track, reader.0);
		net.nodes[0].with(track, |track, _, _| track.handle(true));
		net.cut(conn);
		// Only for what isn't here yet.
		let from = Since::Position {
			group: had as u64 * 10,
			frame: 0,
		};
		let requests = &net.nodes[0].requests;
		assert!(
			matches!(requests[..], [(_, Request::Open { start, end: Some(to), .. })] if start == from && to == end),
			"{requests:?}"
		);
		assert!(archive(&mut net, track), "the handler isn't asked");
		net.run();
		while read(&mut net) != Got::Finished {
			assert!(archive(&mut net, track), "nothing comes");
		}
		let whole = |key: u64| {
			(
				key,
				(
					vec![format!("{key}.0").into_bytes(), format!("{key}.1").into_bytes()],
					true,
				),
			)
		};
		assert_eq!(groups, [whole(0), whole(10), whole(30)], "{had} {is_short}");
		close(net);
	}
}

/// The first bytes of a fetched group in moq-lite-07.
fn group_start(key: u8) -> Vec<u8> {
	vec![0, 3, 1, key, 0]
}

/// Metadata stays available until the reader takes the frame, even before the handler ends the group.
#[test]
fn peek_frame_works_on_pulled_groups() {
	let mut net = Net::new(1);
	let node = &mut net.nodes[0];
	node.cache = 0;
	node.origin.publish("room", "cam").unwrap();
	let track = node.create("room", "cam", "video", false);
	node.with(track, |track, _, _| track.handle(true));
	node.passed(track, 30);
	node.write(track, 40, &[b"live"]);
	let reader = node.subscribe_from("room", "video", Since::Oldest, End::BeforeKey(1));
	assert_eq!(node.poll(reader), Got::Pending);
	let asked = node.asked();
	let [(_, Request::Open { fetch, .. })] = asked[..] else {
		panic!("{asked:?}")
	};
	node.with(track, |track, _, now| {
		assert_eq!(track.open_past(fetch, 0, Prev::First, 0, now), Wrote::Kept);
		assert_eq!(track.append_past(fetch, 0, 0, b"first", None, now), Wrote::Kept);
	});
	assert_eq!(node.poll(reader), Got::Group { key: 0, frame: 0 });
	let peek = |node: &mut net::Node| node.with(track, |track, _, now| track.peek_frame(reader.1, 0, now));
	for index in 0..2 {
		let mut bytes = Vec::new();
		let wanted = Peek::Frame { index, ts: index, size: 5 + index as u32, inflated_size: None };
		assert_eq!(peek(node), wanted);
		assert_eq!(peek(node), wanted);
		assert_eq!(node.read(reader, 0, &mut bytes), Read::Frame { index, ts: index, inflated_size: None });
		assert_eq!(bytes, if index == 0 { &b"first"[..] } else { b"second" });
		assert_eq!(peek(node), Peek::Pending);
		node.with(track, |track, _, now| {
			if index == 0 {
				assert_eq!(track.append_past(fetch, 0, 1, b"second", None, now), Wrote::Kept);
			} else {
				track.end_past(fetch, 0, Finish::Whole { end_ts: Some(2) }, now);
				track.end_fetch(fetch, false, now);
			}
		});
	}
	assert_eq!(peek(node), Peek::End { is_complete: true, end_ts: Some(2) });
	close(net);
}

/// A reader that takes nothing holds its handler back before a group is whole here, and it goes on once there is room again.
#[test]
#[cfg_attr(miri, ignore = "as slow as its frames are long")]
fn a_slow_reader_holds_the_handler_back() {
	const FRAME: usize = 1 << 20;
	const FRAMES: u64 = 80;
	let mut net = Net::new(1);
	let node = &mut net.nodes[0];
	node.cache = 0;
	node.slabs = 20_000;
	node.origin.publish("room", "cam").expect("a broadcast");
	let track = node.create("room", "cam", "video", false);
	node.with(track, |track, _, _| track.handle(true));
	node.passed(track, 30);
	node.write(track, 40, &[b"live"]);
	let reader = node.subscribe_from("room", "video", Since::Oldest, End::BeforeKey(1));
	assert_eq!(node.poll(reader), Got::Pending);
	let asked = node.asked();
	let [(_, Request::Open { fetch, .. })] = asked[..] else {
		panic!("{asked:?}")
	};
	let (mut sent, mut had, mut most) = (0, 0, 0);
	let mut is_open = false;
	while had < FRAMES {
		// As much as it may.
		loop {
			let wrote = node.with(track, |track, _, now| {
				if !std::mem::replace(&mut is_open, true) {
					assert_eq!(track.open_past(fetch, 0, Prev::First, 0, now), Wrote::Kept);
				}
				if sent == FRAMES {
					track.end_past(fetch, 0, Finish::Whole { end_ts: None }, now);
					track.end_fetch(fetch, false, now);
					return Wrote::Unwanted;
				}
				track.append_past(fetch, 0, sent, &vec![sent as u8; FRAME], None, now)
			});
			match wrote {
				Wrote::Kept => sent += 1,
				Wrote::Paused | Wrote::Unwanted => break,
				Wrote::Cut => panic!("no room after {sent}, {had} of them read"),
			}
		}
		most = most.max(sent - had);
		if sent < FRAMES {
			assert!(node.asked().contains(&(track, Request::Pause { fetch, is_all: true })));
		}
		if had == 0 {
			assert_eq!(node.poll(reader), Got::Group { key: 0, frame: 0 });
		}
		let (frames, _) = node.frames(reader, 0);
		assert!(!frames.is_empty(), "nothing after {had}");
		for frame in frames {
			assert!(
				frame.len() == FRAME && frame.iter().all(|it| *it == had as u8),
				"frame {had}"
			);
			had += 1;
		}
		if sent < FRAMES {
			assert!(node.asked().contains(&(track, Request::More { fetch })));
		}
	}
	assert!(most <= 33, "{most} frames of a megabyte were here at once");
	close(net);
}

/// The last who reads a fetch ends it for the handler too, and nothing that it still says counts.
#[test]
fn a_fetch_that_nobody_reads_is_cancelled() {
	let mut net = Net::new(1);
	let node = &mut net.nodes[0];
	node.cache = 0;
	node.origin.publish("room", "cam").expect("a broadcast");
	let track = node.create("room", "cam", "video", false);
	node.with(track, |track, _, _| track.handle(true));
	node.passed(track, 30);
	node.write(track, 40, &[b"live"]);
	let reader = node.subscribe_from("room", "video", Since::Oldest, End::BeforeKey(10));
	assert_eq!(node.poll(reader), Got::Pending);
	let asked = node.asked();
	let [(_, Request::Open { fetch, .. })] = asked[..] else {
		panic!("{asked:?}")
	};
	node.unsubscribe(reader);
	assert_eq!(node.asked(), [(track, Request::Cancel { fetch })]);
	assert_eq!(
		node.with(track, |track, _, now| track.open_past(fetch, 0, Prev::First, 0, now)),
		Wrote::Unwanted
	);
	close(net);
}

/// A group that the handler hasn't got now is asked for again, and one that there never was isn't.
#[test]
fn a_group_that_is_missing_is_final_or_not() {
	for permanent in few([false, true]) {
		let mut net = Net::new(1);
		let node = &mut net.nodes[0];
		node.origin.publish("room", "cam").expect("a broadcast");
		let track = node.create("room", "cam", "video", false);
		node.with(track, |track, _, _| track.handle(true));
		node.passed(track, 30);
		node.write(track, 40, &[b"live"]);
		let mut asks = 0;
		for _ in 0..2 {
			let reader = node.subscribe_from(
				"room",
				"video",
				Since::Position { group: 7, frame: 0 },
				End::BeforeKey(8),
			);
			let got = loop {
				match node.poll(reader) {
					Got::Pending => {}
					got => break got,
				}
				for (_, request) in node.asked() {
					if let Request::Open { fetch, .. } = request {
						asks += 1;
						node.with(track, |track, _, now| {
							track.skip_past(fetch, 7, 8, permanent, now);
							track.end_fetch(fetch, false, now);
						});
					}
				}
			};
			assert_eq!(
				got,
				if permanent {
					Got::Finished
				} else {
					Got::Dropped {
						start: 7,
						end: 8,
						permanent,
					}
				}
			);
			node.unsubscribe(reader);
		}
		assert_eq!(asks, if permanent { 1 } else { 2 });
		close(net);
	}
}

/// Deflated frames get to every reader. Peers since moq-lite-07 and links get them as they are, and the host inflates them for all others.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_deflated_track_gets_to_every_version() {
	for version in VERSIONS.iter().copied() {
		let mut net = hub(version);
		let track = net.nodes[0].create("room", "cam", "video", true);
		let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "video")));
		net.run();
		let frames: [&[u8]; 3] = [b"one one one one one", b"", b"one one one two"];
		for key in [0, 10] {
			let mut deflater = Deflater::new();
			for (index, frame) in frames.iter().enumerate() {
				let bytes = deflater.next(frame);
				net.nodes[0].append(track, key, index as u64, &bytes, Some(frame.len() as u32));
				net.run();
			}
			net.nodes[0].end(track, key);
			net.run();
			for (at, reader) in readers {
				assert_eq!(
					next(&mut net, at, reader),
					Got::Group { key, frame: 0 },
					"version {version}"
				);
				let (got, sizes, is_whole) = net.nodes[at].frames_and_sizes(reader, key);
				assert!(is_whole);
				let got = if [7, 8, KIXEL].contains(&version) {
					let sizes: Vec<_> = sizes.into_iter().map(|size| size.expect("a size")).collect();
					inflate(&got, &sizes)
				} else {
					assert_eq!(sizes, [None; 3], "version {version}");
					got
				};
				assert_eq!(got, frames, "version {version}");
			}
		}
		close(net);
	}
}

/// A frame whose size isn't told, or that says it's deflated though the track isn't, takes the rest of its group with it.
#[test]
fn a_frame_that_does_not_fit_its_track_ends_the_group() {
	for is_deflated in few([false, true]) {
		let mut net = Net::new(1);
		let node = &mut net.nodes[0];
		node.origin.publish("room", "cam").expect("a broadcast");
		let track = node.create("room", "cam", "video", is_deflated);
		node.with(track, |track, _, now| {
			assert!(track.open(0, Prev::First, now));
			assert_eq!(track.append(0, 0, b"one", (!is_deflated).then_some(3), now), Wrote::Cut);
			assert_eq!(
				track.append(0, 1, b"two", is_deflated.then_some(3), now),
				Wrote::Unwanted
			);
		});
		close(net);
	}
}

/// How long a frame is that is hardly smaller once it's deflated, and how many of them are more than a live group keeps.
const LONG: usize = 1 << 20;
const MANY: u64 = 36;

fn long(index: u64) -> Vec<u8> {
	let mut state = index + 1;
	let words = (0..LONG / 8).flat_map(|_| {
		state = state
			.wrapping_mul(6364136223846793005)
			.wrapping_add(1442695040888963407);
		(state ^ (state >> 29)).to_le_bytes()
	});
	words.collect()
}

/// Whoever reads a group already goes on with it after its first frame is gone from here, and whoever comes then can't have it
/// inflated, so it isn't served to them.
fn goes_on(version: u64) {
	let mut net = Net::new(4);
	net.nodes[0].cache = 0;
	for node in &mut net.nodes {
		node.slabs = 40_000;
	}
	net.link(2, 0, version, false);
	net.link(3, 0, version, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let track = net.nodes[0].create("room", "cam", "video", true);
	net.run();
	let early = net.nodes[2].subscribe("room", "video");
	net.run();
	let mut deflater = Deflater::new();
	for index in 0..MANY {
		let frame = long(index);
		net.nodes[0].append(track, 0, index, &deflater.next(&frame), Some(LONG as u32));
		net.run();
		if index == 0 {
			assert_eq!(net.nodes[2].poll(early), Got::Group { key: 0, frame: 0 });
		}
		let (got, _) = net.nodes[2].frames(early, 0);
		assert!(got == [frame], "frame {index} is another");
	}
	assert!(net.nodes[0].is_gone(track, 0), "the first frame is still here");
	let late = net.nodes[3].subscribe("room", "video");
	net.run();
	let got = net.nodes[3].poll(late);
	assert!(!matches!(got, Got::Group { .. }), "{got:?} can't be inflated");
	net.nodes[0].end(track, 0);
	net.run();
	assert_eq!(net.nodes[2].frames(early, 0), (vec![], true));
	// The next group is for both.
	let small = Deflater::new().next(b"small");
	net.nodes[0].append(track, 100, 0, &small, Some(5));
	net.nodes[0].end(track, 100);
	net.run();
	for (at, reader) in [(2, early), (3, late)] {
		assert_eq!(next(&mut net, at, reader), Got::Group { key: 100, frame: 0 }, "at {at}");
		assert_eq!(net.nodes[at].frames(reader, 100), (vec![b"small".to_vec()], true));
	}
	close(net);
}

macro_rules! goes_on {
	($($version:expr, $name:ident;)*) => {$(
		#[test]
		#[cfg_attr(miri, ignore = "as slow as its frames are long")]
		fn $name() {
			goes_on($version);
		}
	)*};
}

goes_on! {
	1, a_group_goes_on_after_its_first_frame_is_gone_01;
	2, a_group_goes_on_after_its_first_frame_is_gone_02;
	3, a_group_goes_on_after_its_first_frame_is_gone_03;
	4, a_group_goes_on_after_its_first_frame_is_gone_04;
	5, a_group_goes_on_after_its_first_frame_is_gone_05;
	6, a_group_goes_on_after_its_first_frame_is_gone_06;
	moqt(18), a_group_goes_on_after_its_first_frame_is_gone_moqt_18;
	moqt(20), a_group_goes_on_after_its_first_frame_is_gone_moqt_20;
	moqt(22), a_group_goes_on_after_its_first_frame_is_gone_moqt_22;
	moqt(23), a_group_goes_on_after_its_first_frame_is_gone_moqt_23;
}

/// A deflated group is inflated from its start for a peer of moq-lite-06, so one that asks for the middle isn't given any of it.
#[test]
fn a_deflated_group_is_never_inflated_from_the_middle() {
	for (first, is_deflated) in few([(2, true), (0, true), (2, false)]) {
		let mut net = Net::new(2);
		let raw = net.link(1, 0, 6, false);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let track = net.nodes[0].create("room", "cam", "video", is_deflated);
		let mut deflater = Deflater::new();
		let frames: [&[u8]; 3] = [b"one one one one one", b"two two", b"one one one two"];
		for (index, frame) in frames.iter().enumerate() {
			let (bytes, size) = match is_deflated {
				true => (deflater.next(frame), Some(frame.len() as u32)),
				false => (frame.to_vec(), None),
			};
			net.nodes[0].append(track, 0, index as u64, &bytes, size);
		}
		net.run();
		net.deaf = [1].into();
		// From this frame of group 0 on.
		let ask = [b"\x02\x12\0\x04room\x05video\x80\0\0\0", &[first, 0][..]].concat();
		net.inject(0, raw, 100, &ask);
		net.nodes[0].end(track, 0);
		net.run();
		let has = |bytes: &[u8]| {
			net.unheard
				.iter()
				.any(|(_, out)| matches!(out, Out::Write { bytes: it, .. } if it.ends_with(bytes)))
		};
		let is_given = first == 0 || !is_deflated;
		assert_eq!(has(frames[2]), is_given, "{first} {is_deflated}: {:?}", net.unheard);
		// Nor does it take that for a group with nothing in it.
		let is_cut = net.unheard.iter().any(|(_, out)| matches!(out, Out::Reset { .. }));
		assert_eq!(is_cut, !is_given, "{first} {is_deflated}: {:?}", net.unheard);
		close(net);
	}
}
