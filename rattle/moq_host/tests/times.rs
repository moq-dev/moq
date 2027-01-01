//! A peer that only wants to know when the frames of a track are gets no more than that, and neither does the relay that it asks,
//! where that can ask for the same.

mod net;

use std::collections::BTreeMap;

use moq_host::{Got, Out};
use net::{KIXEL, Net, few, moqt};

const PAYLOAD: &[u8] = b"all of a payload";

/// All that came to a node over a session, by stream.
fn came(net: &Net, conn: u64, to: usize) -> BTreeMap<u64, Vec<u8>> {
	let mut came: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
	for (node, out) in &net.tapped[&conn] {
		if let (true, Out::Write { stream, bytes }) = (*node == to, out) {
			came.entry(*stream).or_default().extend(bytes);
		}
	}
	came
}

fn count(net: &Net, conn: u64, to: usize) -> usize {
	let all = came(net, conn, to);
	all.values().map(|it| it.windows(PAYLOAD.len()).filter(|it| *it == PAYLOAD).count()).sum()
}

/// The key of a Group Stream, and how long after the one before it each of its frames is, where it says so. All numbers are so small that
/// each is a byte, and there is none that it doesn't know, such as those of a payload.
fn read(bytes: &[u8], kind: u8) -> (u8, Vec<Option<u8>>) {
	assert_eq!(bytes[0], kind, "{bytes:?}");
	let (header, mut rest) = bytes[2..].split_at(bytes[1] as usize);
	let mut frames = Vec::new();
	loop {
		rest = match *rest {
			// The end, without a time or with one.
			[0] | [1, _] => return (header[1], frames),
			[2, 2 | 0, ..] | [2] => {
				frames.push(None);
				&rest[1..]
			}
			[2, after, ..] => {
				frames.push(Some(after));
				&rest[2..]
			}
			_ => panic!("{bytes:?}"),
		};
	}
}

/// The publisher, a relay, one that asks for times by hand, and a viewer.
fn check(up: u64, down: u64) {
	let mut net = Net::new(4);
	let source = net.link(0, 1, up, false);
	let asker = net.link(2, 1, down, false);
	net.link(3, 1, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	net.tapped.insert(source, Vec::new());
	net.tapped.insert(asker, Vec::new());
	net.deaf.insert(2);
	// For the times of what is live.
	let body = b"\x00\x04room\x00\x00\x05video\x00\x00\x01\x04\x00\x00";
	let kind = if down == KIXEL { 34 } else { 2 };
	net.inject(1, asker, 100, &[&[kind, body.len() as u8][..], body].concat());
	net.run();
	for key in [0, 10, 20] {
		net.nodes[0].write(track, key, &[PAYLOAD, PAYLOAD]);
		net.run();
	}
	net.wait(1_000_000_000);
	// Its groups: two frames each, with a time and no byte.
	let groups: Vec<_> = came(&net, asker, 2).into_iter().filter(|(stream, _)| stream % 4 == 2).map(|it| it.1).collect();
	let mut groups: Vec<_> = groups.iter().map(|bytes| read(bytes, if down == KIXEL { 32 } else { 0 })).collect();
	groups.sort();
	// Of moq-lite-06 and older no frame has a time, so each counts as of its group's.
	let after = if up < 7 { None } else { Some(1) };
	let expected = [0, 10, 20].map(|key| (key, vec![None, after]));
	assert_eq!(groups, expected, "from {up} to {down}");
	assert_eq!(count(&net, asker, 2), 0);
	// Only those that have no word for it bring the payload instead, and that once.
	let can_bring = matches!(up, 7 | 8 | KIXEL);
	assert_eq!(count(&net, source, 1), if can_bring { 0 } else { 6 }, "from {up} to {down}");
	// Whoever wants the payload has none of that in the way.
	let reader = net.nodes[3].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 30, &[PAYLOAD, PAYLOAD]);
	net.run();
	let mut had = Vec::new();
	loop {
		match net.nodes[3].poll(reader) {
			Got::Group { key, .. } => had.push((key, net.nodes[3].frames(reader, key))),
			Got::Pending => break,
			Got::Dropped { .. } | Got::Again => {}
			got => panic!("{got:?}"),
		}
	}
	let last = had.pop().map(|it| (it.0, it.1.0, it.1.1));
	assert_eq!(last, Some((30, vec![PAYLOAD.to_vec(); 2], true)), "from {up} to {down}");
	assert!(count(&net, source, 1) <= if can_bring { 4 } else { 8 }, "from {up} to {down}");
	net.cut(asker);
	net.nodes[3].unsubscribe(reader);
	net.run();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

#[test]
fn times_come_without_the_payload() {
	let mut failed = Vec::new();
	for up in few(net::VERSIONS.iter().rev()) {
		for down in few([8, KIXEL]) {
			if std::panic::catch_unwind(|| check(*up, down)).is_err() {
				failed.push((*up, down));
			}
		}
	}
	assert!(failed.is_empty(), "from and to: {failed:?} of {}", moqt(0));
}
