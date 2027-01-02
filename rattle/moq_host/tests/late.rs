//! What comes too late, or never.

mod net;

use moq_host::{End, Got, Out, Read, Since, Want};
use net::{KIXEL, Net, few, moqt, want};

/// How a publisher of moq-lite-06 or 07 says what the track is, on a stream of its own.
const INFO_6: &[u8] = &[11, 128, 192, 31, 255, 255, 255, 255, 255, 255, 67, 232];
const INFO_7: &[u8] = &[7, 128, 0, 131, 232, 0, 0, 0];

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// The groups are here before the relay hears what the track is. No peer gets any before that, and each gets them right after.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn groups_wait_for_what_their_track_is() {
	for (up, info) in few([(7, INFO_7), (6, INFO_6)]) {
		for down in few([8, KIXEL, moqt(18), moqt(23), 7, 6, 5]) {
			// All of a range that is over comes by fetches alone.
			for is_over in [false, true] {
				let what = format!("from {up} to {down}, {is_over}");
				let mut net = Net::new(3);
				let conn = net.link(1, 0, up, false);
				net.link(2, 1, down, false);
				let track = net.nodes[0].publish("room", "cam", "video");
				let write = |net: &mut Net| {
					for key in [0, 10] {
						net.nodes[0].write(track, key, &[b"one", b"two"]);
						net.run();
					}
				};
				if is_over {
					write(&mut net);
					net.nodes[0].write(track, 20, &[b"three"]);
				}
				net.run();
				net.holds = vec![(conn, info.to_vec())];
				let end = if is_over { End::BeforeKey(20) } else { End::None };
				let reader = net.nodes[2].subscribe_from("room", "video", Since::Oldest, end);
				net.run();
				if !is_over {
					write(&mut net);
				}
				assert!(!net.held.is_empty(), "{what}");
				assert!(!matches!(net.nodes[2].poll(reader), Got::Group { .. }), "{what}");
				(net.holds, net.held) = Default::default();
				net.run();
				let mut had = Vec::new();
				for _ in 0..20 {
					match net.nodes[2].poll(reader) {
						Got::Group { key, .. } => had.push((key, net.nodes[2].frames(reader, key))),
						Got::Dropped { .. } | Got::Again => {}
						_ => net.run(),
					}
				}
				had.sort();
				let whole = (vec![b"one".to_vec(), b"two".to_vec()], true);
				assert_eq!(had, [(0, whole.clone()), (10, whole)], "{what}");
				close(net);
			}
		}
	}
}

/// A FETCH alone is answered with what the track is, which its source may say last.
#[test]
fn a_fetch_waits_for_what_its_track_is() {
	for (up, info) in few([(6, INFO_6), (7, INFO_7)]) {
		let mut net = Net::new(3);
		let conn = net.link(1, 0, up, false);
		let raw = net.link(2, 1, moqt(18), false);
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in [0, 10, 20] {
			net.nodes[0].write(track, key, &[b"one", b"two"]);
		}
		net.run();
		net.deaf = [2].into();
		net.holds = vec![(conn, info.to_vec())];
		// The groups up to 10, all of that one.
		net.inject(1, raw, 100, b"\x16\0\x13\x02\x01\x01\x04room\x05video\0\0\x0a\0\0");
		net.run();
		assert!(!net.held.is_empty(), "{up}");
		let said = |net: &Net| -> Vec<u8> {
			let bytes = |out: &Out| if let Out::Write { bytes, .. } = out { bytes.clone() } else { vec![] };
			net.unheard.iter().flat_map(|(_, out)| bytes(out)).collect()
		};
		assert_eq!(said(&net), [0; 0], "{up}");
		(net.holds, net.held) = Default::default();
		net.run();
		let all = said(&net);
		assert_eq!(all.windows(3).filter(|it| it == b"two").count(), 2, "{up}: {all:?}");
		// That its times are in milliseconds, of which a frame of moq-lite-06 has none.
		let has_scale = all.windows(5).any(|it| it == [196, 11, 78, 131, 232]);
		assert_eq!(has_scale, up == 7, "{up}: {all:?}");
		net.cut(raw);
		close(net);
	}
}

/// What a peer wants otherwise comes right behind what it asked for, and its publisher hasn't said yet what the track is.
#[test]
fn an_update_is_answered_second() {
	let mut net = Net::new(3);
	let conn = net.link(1, 0, 7, false);
	let raw = net.link(2, 1, moqt(22), false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].write(track, 0, &[b"one"]);
	net.run();
	net.deaf = [2].into();
	net.holds = vec![(conn, INFO_7.to_vec())];
	net.inject(1, raw, 100, b"\x03\0\x0e\x02\x01\x04room\x05video\0");
	net.run();
	assert!(!net.held.is_empty());
	// It wants nothing any more.
	net.inject(1, raw, 100, b"\x02\0\x04\x04\x01\x10\0");
	net.run();
	let kinds = |net: &Net| -> Vec<u8> {
		let kind = |out: &Out| if let Out::Write { stream: 101, bytes } = out { Some(bytes[0]) } else { None };
		net.unheard.iter().filter_map(|(_, out)| kind(out)).collect()
	};
	assert_eq!(kinds(&net), [0; 0]);
	(net.holds, net.held) = Default::default();
	net.run();
	assert_eq!(kinds(&net), [4, 7], "SUBSCRIBE_OK, and REQUEST_OK");
	net.cut(raw);
	close(net);
}

/// Its publisher gives up a group for a peer that wants none so old, by itself and just then.
#[test]
fn a_group_goes_once_it_is_too_old() {
	for version in few([8, KIXEL, 7]) {
		let mut net = Net::new(2);
		let conn = net.link(1, 0, version, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		// This one has the track made.
		let other = net.nodes[1].subscribe("room", "video");
		let want = Want { max_delay: Some(500_000_000), ..want(Since::Latest, End::None) };
		let (number, reader) = (other.0, net.nodes[1].with(other.0, |track, origin, now| track.subscribe(origin, want, now)).unwrap());
		net.nodes[1].unsubscribe(other);
		net.run();
		net.nodes[0].append(track, 0, 0, b"one", None);
		net.run();
		assert_eq!(net.nodes[1].poll((number, reader)), Got::Group { key: 0, frame: 0 });
		net.nodes[0].append(track, 10, 0, b"two", None);
		net.run();
		net.tapped.insert(conn, Vec::new());
		let is_reset = |net: &Net| net.tapped[&conn].iter().any(|(to, out)| matches!((to, out), (1, Out::Reset { .. })));
		net.wait(499_000_000);
		assert!(!is_reset(&net), "over {version}");
		// The one who wanted it hears of no time that goes by.
		net.nodes[0].tick(2_000_000);
		net.run();
		assert!(is_reset(&net), "over {version}");
		net.nodes[1].unsubscribe((number, reader));
		net.run();
		for key in [0, 10] {
			net.nodes[0].end(track, key);
		}
		close(net);
	}
}

/// A FETCH says no more of the last group than it was asked for, be that there or not.
#[test]
fn a_range_ends_where_it_was_asked_to() {
	for (last, wanted) in [(0, [0x80, 0x8c, 10, 2]), (4, [0x80, 0x8c, 10, 4])].map(|(at, bytes)| (at.max(2), bytes)) {
		let mut net = Net::new(2);
		let raw = net.link(1, 0, moqt(18), false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.nodes[0].write(track, 0, &[b"one", b"two"]);
		net.nodes[0].write(track, 20, &[b"one", b"two"]);
		net.run();
		net.deaf = [1].into();
		// From the first object of group 0 up to one of group 10, which there is none of. It names the one after the last.
		let mut body = b"\x02\x01\x01\x04room\x05video\0\0\x0a".to_vec();
		body.extend([last + 1, 0]);
		net.inject(0, raw, 100, &[&[0x16, 0, body.len() as u8][..], &body].concat());
		net.run();
		let said: Vec<u8> = net
			.unheard
			.iter()
			.filter_map(|(_, out)| if let Out::Write { bytes, .. } = out { Some(bytes.clone()) } else { None })
			.flatten()
			.collect();
		assert!(said.windows(4).any(|it| it == wanted), "{said:?}");
		net.cut(raw);
		close(net);
	}
}

/// What is left of a group may be nothing but the header of its stream, and then it is over for whoever had the rest.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_group_goes_on_with_nothing_but_a_header() {
	// The header, and how much of it its sender writes at first.
	let headers = [(7, &[0, 3, 0, 0, 2][..], 5), (8, &[0, 5, 0, 0, 0, 2, 0], 1), (KIXEL, &[32, 5, 0, 0, 0, 2, 0], 1)];
	for ((version, header, len), is_split) in few(headers.into_iter().flat_map(|it| [(it, false), (it, true)])) {
		let mut net = Net::new(4);
		net.link(1, 0, version, false);
		net.link(2, 0, version, false);
		let first = net.dial(3, 1, &[version], true, 5, None);
		let second = net.dial(3, 2, &[version], true, 20, None);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let track = net.nodes[0].create("room", "cam", "video", false);
		for index in 0..2 {
			net.nodes[0].append(track, 0, index, b"one", None);
		}
		net.run();
		let reader = net.nodes[3].subscribe("room", "video");
		net.run();
		assert_eq!(net.nodes[3].poll(reader), Got::Group { key: 0, frame: 0 });
		let read = |net: &mut Net| net.nodes[3].read(reader, 0, &mut Vec::new());
		assert!(matches!(read(&mut net), Read::Frame { index: 0, .. }));
		assert!(matches!(read(&mut net), Read::Frame { index: 1, .. }));
		// This relay goes on with the third frame, but its stream is late.
		net.holds = vec![(second, header[..len].to_vec())];
		net.cut(first);
		net.nodes[0].append(track, 0, 2, b"one", None);
		net.run();
		assert!(!net.held.is_empty(), "{version}");
		assert!(matches!(read(&mut net), Read::Pending));
		// So another one comes before it.
		net.inject(3, second, 102, header);
		if is_split {
			net.run();
		}
		net.inject_end(3, second, 102);
		net.run();
		let end = read(&mut net);
		assert!(matches!(end, Read::End { is_complete: false, .. }), "{version}: {end:?}");
		net.nodes[3].unsubscribe(reader);
		close(net);
	}
}

/// A FETCH may ask from before the first group that there is. What isn't there is known before what the track is, and is said
/// once that is, too.
#[test]
fn a_fetch_from_before_the_first_group_waits_as_well() {
	for (up, info) in few([(7, INFO_7), (6, INFO_6)]) {
		for is_over in few([true, false]) {
			let mut net = Net::new(3);
			let conn = net.link(1, 0, up, false);
			let raw = net.link(2, 1, moqt(18), false);
			let track = net.nodes[0].publish("room", "cam", "video");
			for key in [5, 10] {
				net.nodes[0].write(track, key, &[b"one", b"two"]);
			}
			if is_over {
				net.nodes[0].finish(track, Some(10));
			} else {
				net.nodes[0].append(track, 20, 0, b"one", None);
			}
			net.run();
			net.deaf = [2].into();
			net.holds = vec![(conn, info.to_vec())];
			// The groups from 0 up to 10, all of that one.
			net.inject(1, raw, 100, b"\x16\0\x13\x02\x01\x01\x04room\x05video\0\0\x0a\0\0");
			net.run();
			assert!(!net.held.is_empty(), "{up}, {is_over}");
			let has_answer = net.unheard.iter().any(|(_, out)| matches!(out, Out::Write { .. } | Out::Fin { .. } | Out::Reset { .. }));
			assert!(!has_answer, "{up}, {is_over}: {:?}", net.unheard);
			(net.holds, net.held) = Default::default();
			net.run();
			let is_end = net.unheard.iter().any(|(_, out)| matches!(out, Out::Reset { .. }));
			assert!(!is_end, "{up}, {is_over}: {:?}", net.unheard);
			let all: Vec<u8> = net
				.unheard
				.iter()
				.flat_map(|(_, out)| if let Out::Write { bytes, .. } = out { bytes.clone() } else { vec![] })
				.collect();
			assert_eq!(all.windows(3).filter(|it| it == b"two").count(), 2, "{up}, {is_over}: {all:?}");
			net.cut(raw);
			close(net);
		}
	}
}

/// A live group that a peer doesn't read is given up once it is too old, even if the track has no more of it and nothing else happens.
#[test]
#[cfg_attr(miri, ignore = "others reach its code, and it takes more than a thousand groups")]
fn an_unread_group_that_is_gone_is_given_up() {
	for version in few([8, KIXEL]) {
		let mut net = Net::new(2);
		let raw = net.link(1, 0, version, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		net.deaf = [1].into();
		net.nodes[0].clogs = Some(b"unread".to_vec());
		// From what is live on, each until a second after the next one came.
		let body = b"\x00\x04room\x00\x00\x05video\x00\x00\x00\x04\x00\x83\xe9";
		let kind = if version == KIXEL { 34 } else { 2 };
		net.inject(0, raw, 100, &[&[kind, body.len() as u8][..], body].concat());
		net.run();
		let long = vec![b'.'; 30_000];
		net.nodes[0].write(track, 0, &[b"unread", &long, &long, &long, &long]);
		net.run();
		assert!(!net.nodes[0].clogged.is_empty(), "{version}");
		// So many that there is no more room for the first one.
		for key in 1..1100 {
			net.nodes[0].write(track, key, &[b"read"]);
			if key % 16 == 0 {
				net.run();
			}
		}
		net.run();
		let given_up = |net: &Net| net.unheard.iter().filter(|(_, out)| matches!(out, Out::Reset { .. })).count();
		net.wait(900_000_000);
		assert_eq!(given_up(&net), 0, "{version}");
		net.wait(200_000_000);
		assert_eq!(given_up(&net), 1, "{version}");
		net.cut(raw);
		close(net);
	}
}

fn sent(net: &Net, data: &[u8]) -> bool {
	net.unheard
		.iter()
		.any(|(_, out)| matches!(out, Out::Write { bytes, .. } if bytes == data))
}

/// A skip passes the bounded end without aging group 1. Group 3 arrives later and waits for its slot.
#[test]
fn stop_grace_does_not_hide_the_next_stream_expiry() {
	let mut net = Net::new(2);
	let conn = net.link(1, 0, 8, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].append(track, 1, 0, b"first", None);
	net.run();
	net.nodes[0].limit(conn, 3); // Announce, GOAWAY, and a single data slot.
	net.deaf.insert(1);
	// Subscribe to [1, 5) with 100 ms Max Delay.
	net.inject(
		0,
		conn,
		100,
		b"\x02\x19\x00\x04room\x03cam\x00\x05video\x00\x01\x00\x01\x01\x04\x05\x65",
	);
	net.run();
	assert!(sent(&net, b"first"), "{:?}", net.unheard);
	let base = net.nodes[0].now;
	let deadline = |net: &mut Net| net.nodes[0].with(track, |track, _, _| track.deadline());
	net.nodes[0].with(track, |track, _, now| track.skip(5, moq_host::Prev::Unknown, now));
	net.run();
	assert_eq!(deadline(&mut net), Some(base + 100_000_000));
	net.wait(20_000_000);
	net.nodes[0].append(track, 3, 0, b"waiting", None);
	net.run();
	assert!(!sent(&net, b"waiting"));
	net.wait(80_000_000);
	assert_eq!(deadline(&mut net), Some(base + 120_000_001));
	net.wait(20_000_001);
	assert!(sent(&net, b"waiting"));
	close(net);
}

/// The lower-numbered track tries the new slot first. It has to try again after the higher priority waiter expires.
#[test]
fn expiring_a_waiter_releases_its_priority_on_the_next_slot() {
	competing_waiters(true);
}

#[test]
fn lowering_a_waiters_priority_wakes_the_new_winner() {
	competing_waiters(false);
}

fn competing_waiters(expire: bool) {
	let mut net = Net::new(2);
	let conn = net.link(1, 0, 8, false);
	let low = net.nodes[0].publish("room", "cam", "audio");
	let high = net.nodes[0].create("room", "cam", "video", false);
	assert!(low < high);
	net.run();
	net.nodes[0].limit(conn, 3);
	net.deaf.insert(1);
	// Two live subscriptions from key 1. Only the second has a delay limit.
	net.inject(
		0,
		conn,
		100,
		b"\x02\x18\x00\x04room\x03cam\x00\x05audio\x00\x01\x00\x01\x01\x00\x00",
	);
	net.inject(
		0,
		conn,
		104,
		b"\x02\x18\x01\x04room\x03cam\x00\x05video\x0a\x01\x00\x01\x01\x00\x65",
	);
	net.run();
	let open = |net: &mut Net, number, key, data: &[u8]| {
		net.nodes[0].with(number, |track, _, now| {
			assert!(track.open(key, moq_host::Prev::Unknown, now));
			assert_eq!(track.append(key, key, data, None, now), moq_host::Wrote::Kept);
		});
		net.run();
	};
	open(&mut net, high, 3, b"occupied");
	open(&mut net, high, 2, b"old");
	open(&mut net, low, 1, b"waiting");
	assert!(sent(&net, b"occupied"), "{:?}", net.unheard);
	assert!(!sent(&net, b"waiting"));
	assert!(!sent(&net, b"old"));
	let due = net.nodes[0].with(high, |track, _, _| track.deadline());
	assert_eq!(due, Some(net.nodes[0].now + 100_000_001));
	net.nodes[0].limit(conn, 4);
	if expire {
		net.nodes[0].tick(100_000_001);
	} else {
		// In the same turn as the new credit, change priority +10 to -1.
		net.inject(0, conn, 104, &[4, 255, 1, 101, 0]);
	}
	net.run();
	assert!(!sent(&net, b"old"));
	assert!(sent(&net, b"waiting"), "{:?}", net.unheard);
	close(net);
}

/// The requests of this kind that node 1 made and node 0 has yet to hear, each with the stream for the answer.
fn asked(net: &Net, kind: u8) -> Vec<(u64, Vec<u8>)> {
	let mut all = std::collections::BTreeMap::<u64, Vec<u8>>::new();
	for (to, out) in &net.unheard {
		if let Out::Write { stream, bytes } = out
			&& (*to, stream % 4) == (0, 0)
		{
			all.entry(stream ^ 1).or_default().extend(bytes);
		}
	}
	all.into_iter().filter(|(_, bytes)| bytes[0] == kind).collect()
}

const SECOND: u64 = 1_000_000_000;

/// The second stream that a client opens both ways, as its peer names it. The first one asks for the broadcasts.
const REQUEST: u64 = 5;

/// PUBLISH_DONE overtakes the last groups. Each may take as long as it goes on, but none may stall for 5 seconds. A third one
/// that never comes has 5 seconds from when the others landed.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn groups_that_still_come_outlive_publish_done() {
	for (stalls, count) in [(false, 2), (false, 3), (true, 2)] {
		for (version, done) in [(moqt(18), &[11, 0, 3, 2][..]), (moqt(23), &[11, 3, 2])] {
			let what = format!("{version:x}, {stalls}, {count}");
			let mut net = Net::new(2);
			let conn = net.link(1, 0, version, false);
			let track = net.nodes[0].publish("room", "cam", "video");
			net.run();
			let reader = net.nodes[1].subscribe("room", "video");
			net.run();
			// It said that it is done, so nothing makes it reset what is still on its way.
			net.deaf.insert(0);
			for key in [0, 10] {
				net.nodes[0].append(track, key, 0, b"first", None);
			}
			net.run();
			assert_eq!(net.nodes[1].deadline(conn), None, "{what}");
			net.inject(1, conn, REQUEST, &[done, &[count, 0]].concat());
			net.run();
			let due = net.nodes[1].now + 5 * SECOND;
			assert_eq!(net.nodes[1].deadline(conn), Some(due), "{what}");
			for index in 1..4 {
				net.wait(3 * SECOND);
				for key in [0, 10] {
					if key == 0 || !stalls {
						net.nodes[0].append(track, key, index, b"more", None);
					}
				}
				net.run();
				let due = match (stalls, index) {
					(false, _) => Some(net.nodes[1].now + 5 * SECOND),
					(true, 1) => Some(due),
					(true, _) => None,
				};
				assert_eq!(net.nodes[1].deadline(conn), due, "{what}");
			}
			if !stalls {
				net.nodes[0].end(track, 0);
				net.nodes[0].end(track, 10);
				net.run();
				let due = (count == 3).then_some(net.nodes[1].now + 5 * SECOND);
				assert_eq!(net.nodes[1].deadline(conn), due, "{what}");
				for _ in 0..2 {
					let Got::Group { key, .. } = net.nodes[1].poll(reader) else { panic!("{what}") };
					let (frames, is_whole) = net.nodes[1].frames(reader, key);
					assert_eq!((frames.len(), is_whole), (4, true), "{what}, {key}");
				}
				net.wait(5 * SECOND);
				assert_eq!(net.nodes[1].deadline(conn), None, "{what}");
			}
			close(net);
		}
	}
}

/// The tail of a group waits for its head, which takes its time after PUBLISH_DONE. Once that is here, nobody gives up the tail
/// before it was read.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_slow_head_does_not_cost_the_tail() {
	for version in [moqt(18), moqt(23)] {
		let scene = || {
			let mut net = Net::new(2);
			let conn = net.link(1, 0, version, false);
			let track = net.nodes[0].publish("room", "cam", "video");
			net.nodes[0].append(track, 0, 0, b"one", None);
			net.nodes[0].append(track, 0, 1, b"two", None);
			net.run();
			(net, conn, track)
		};
		// What the publisher says, if nothing is slow.
		let (mut net, conn, track) = scene();
		net.tapped.insert(conn, Vec::new());
		net.nodes[1].subscribe("room", "video");
		net.run();
		net.nodes[0].append(track, 0, 2, b"tail", None);
		net.nodes[0].end(track, 0);
		net.nodes[0].finish(track, Some(0));
		net.run();
		let all = net.tapped.remove(&conn).unwrap().into_iter().filter(|(to, _)| *to == 1).map(|(_, out)| out);
		close(net);
		let stream_of = |out: &Out| match out {
			Out::Open { stream } | Out::Write { stream, .. } | Out::Fin { stream } => Some(*stream),
			_ => None,
		};
		let all: Vec<_> = all.filter(|out| stream_of(out).is_some()).collect();
		let has = |out: &&Out| matches!(out, Out::Write { bytes, .. } if bytes == b"one");
		let head = all.iter().find(has).and_then(stream_of);
		let (slow, quick): (Vec<_>, Vec<_>) = all.into_iter().partition(|out| stream_of(out) == head);
		assert!(slow.iter().filter(|out| matches!(out, Out::Write { .. })).count() >= 4, "{slow:?}");

		let (mut net, conn, _) = scene();
		net.deaf.insert(0);
		let reader = net.nodes[1].subscribe("room", "video");
		net.run();
		for out in quick {
			net.nodes[1].take(conn, out);
			net.run();
		}
		assert!(net.nodes[1].deadline(conn).is_some(), "{version:x}");
		for out in slow {
			if let Out::Write { .. } = &out {
				net.wait(3 * SECOND);
			}
			net.nodes[1].take(conn, out);
			net.run();
		}
		assert_eq!(net.nodes[1].deadline(conn), None, "{version:x}");
		assert_eq!(net.nodes[1].poll(reader), Got::Group { key: 0, frame: 0 }, "{version:x}");
		let whole = [b"one".to_vec(), b"two".to_vec(), b"tail".to_vec()].to_vec();
		assert_eq!(net.nodes[1].frames(reader, 0), (whole, true), "{version:x}");
		close(net);
	}
}

/// This side holds back the header of one more group than may be open at once. The peer isn't late with that once all others
/// landed, however long these took.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_header_held_back_here_is_not_late() {
	let mut net = Net::new(3);
	let conn = net.link(1, 0, 8, false);
	let down = net.link(2, 1, 8, false);
	net.nodes[0].publish("room", "cam", "video");
	net.run();
	// A peer that wants [1, 34), which makes the relay ask for no more than that.
	net.deaf = [0, 2].into();
	net.inject(1, down, 100, b"\x02\x19\x00\x04room\x03cam\x00\x05video\x00\x01\x00\x01\x01\x04\x22\x00");
	net.run();
	let all = asked(&net, 2);
	let [(stream, ask)] = &all[..] else { panic!("{all:?}") };
	let (stream, id) = (*stream, ask[2]);
	net.inject(1, conn, stream, &[0, 11, 128, 0, 131, 232, 0, 0, 0, 2, 35, 0, 34]);
	net.inject_end(1, conn, stream);
	net.run();
	let lane = |key: u8| 98 + 4 * key as u64;
	for key in 1..=33u8 {
		let prev = if key == 1 { vec![1] } else { vec![2, key - 1] };
		let body = [vec![id, key], prev, vec![0, 0]].concat();
		net.inject(1, conn, lane(key), &[vec![0, body.len() as u8], body, vec![3]].concat());
		net.run();
	}
	assert!(!net.nodes[1].retained(conn, lane(33) ^ 1).0.is_empty(), "the last one waits here");
	// Each goes on in time, and lands in time after that.
	for rest in [b"*", b"\0"] {
		net.wait(4 * SECOND);
		for key in 1..=32 {
			net.inject(1, conn, lane(key), rest);
		}
	}
	net.run();
	assert_eq!(asked(&net, 2).len(), 1);
	assert!(net.nodes[1].retained(conn, lane(33) ^ 1).0.is_empty());
	assert_eq!(net.nodes[1].deadline(conn), Some(net.nodes[1].now + 5 * SECOND));
	// From then on it is as late as any.
	net.wait(5 * SECOND);
	assert_eq!(net.nodes[1].deadline(conn), None);
	let is_stopped = |(_, out): &(usize, Out)| matches!(out, Out::Stop { stream, .. } if *stream == lane(33) ^ 1);
	assert!(net.unheard.iter().any(is_stopped));
	close(net);
}
