//! What a peer of moq-transport may ask for that no session here does.

mod net;

use moq_host::Out;
use net::raw::Raw;
use net::{Net, few, moqt};

/// A request of draft 22.
fn message(kind: u8, body: &[&[u8]]) -> Vec<u8> {
	let body = body.concat();
	[&[kind, 0, body.len() as u8][..], &body].concat()
}

/// All that got to a node since the last time, on streams and in datagrams.
fn heard(net: &mut Net) -> (Vec<u8>, usize) {
	let mut all = Vec::new();
	let mut count = 0;
	for (_, out) in net.unheard.drain(..) {
		match out {
			Out::Write { bytes, .. } => all.extend(bytes),
			Out::Datagram { .. } => count += 1,
			_ => {}
		}
	}
	(all, count)
}

fn has(all: &[u8], bytes: &[u8]) -> bool {
	all.windows(bytes.len()).any(|it| it == bytes)
}

fn close(mut net: Net, conn: u64) {
	net.cut(conn);
	net.run();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// The datagrams of a subscription stop while the peer says so.
#[test]
fn datagrams_pause() {
	let mut net = Net::new(2);
	let conn = net.link(1, 0, moqt(22), false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let voice = net.nodes[0].create_cast("room", "cam", "voice", 0);
	net.run();
	net.deaf = [1].into();
	// FORWARD is its first parameter.
	let ask = |is_on: u8| message(3, &[b"\x02\x01\x04room\x05voice\x01\x10", &[is_on]]);
	net.inject(0, conn, 100, &ask(0));
	net.run();
	for (number, _) in net.nodes[0].asked() {
		net.nodes[0].with(number, |track, origin, now| track.refuse(origin, now));
	}
	net.run();
	let mut ts = 0;
	let mut send = |net: &mut Net| {
		ts += 1;
		net.nodes[0].send_datagram(voice, ts, b"hello");
		net.run();
		heard(net).1
	};
	assert_eq!(send(&mut net), 0);
	for (id, is_on) in [(4, 1), (6, 0), (8, 1)] {
		// An update names itself, and goes where the request went.
		net.inject(0, conn, 100, &message(2, &[&[id, 1, 0x10, is_on]]));
		net.run();
		assert_eq!(send(&mut net), is_on as usize);
	}
	close(net, conn);
}

/// A relay that nobody subscribes to still has what is past fetched from its publisher, whatever that speaks.
#[test]
fn a_fetch_needs_no_subscription() {
	for up in few([moqt(18), moqt(22), moqt(23), 8, 7, 6]) {
		let mut net = Net::new(3);
		net.link(1, 0, up, false);
		let conn = net.link(2, 1, moqt(18), false);
		let track = net.nodes[0].publish("room", "cam", "video");
		for key in [0, 10, 20] {
			net.nodes[0].write(track, key, &[b"one", format!("of {key}").as_bytes()]);
		}
		net.run();
		net.deaf = [2].into();
		// Of draft 18: the groups up to 10, all of that one.
		net.inject(1, conn, 100, &message(0x16, &[b"\x02\x01\x01\x04room\x05video\0\0\x0a\0\0"]));
		net.run();
		net.wait(1_000_000_000);
		let (all, _) = heard(&mut net);
		assert!(has(&all, b"of 0") && has(&all, b"of 10"), "from {up}: {all:?}");
		assert!(!has(&all, b"of 20"), "from {up}: {all:?}");
		close(net, conn);
	}
}

/// A node and a peer of draft 22 that it hears nothing of yet.
fn stranger() -> (Net, u32) {
	let mut net = Net::new(1);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].write(track, 0, &[b"one"]);
	net.deaf = [usize::MAX].into();
	net.join(0, 0, usize::MAX, &[moqt(22)], false, false, 1);
	(net, track)
}

/// An empty SETUP, on a stream of its own.
const SETUP: &[u8] = &[0xaf, 0, 0, 0];

/// What a peer asks for right behind its SETUP waits for what its connection may do, as nothing tells it when to ask.
#[test]
fn a_request_waits_for_the_connection() {
	for is_late in [false, true] {
		let (mut net, _) = stranger();
		net.nodes[0].unjudged = is_late.then(Vec::new);
		net.inject(0, 0, 2, SETUP);
		net.inject(0, 0, 0, &message(3, &[b"\0\x01\x04room\x05video\0"]));
		let mut all = Vec::new();
		net.run();
		all.extend(heard(&mut net).0);
		if is_late {
			assert!(!has(&all, b"one"), "{all:?}");
			net.nodes[0].judge();
			net.run();
			all.extend(heard(&mut net).0);
		}
		assert!(has(&all, b"one"), "{is_late}: {all:?}");
		close(net, 0);
	}
}

/// Nothing is kept of what a peer asks for before anyone knows what it may do, however often it does.
#[test]
fn a_stranger_is_held_by_its_transport() {
	let (mut net, _) = stranger();
	net.nodes[0].unjudged = Some(Vec::new());
	net.inject(0, 0, 2, SETUP);
	net.run();
	heard(&mut net);
	for at in 0..if cfg!(miri) { 5 } else { 200 } {
		// It names a namespace of 100 bytes.
		let ask = message(3, &[b"\0\x01\x40\x64", &[b'a'; 100], b"\x05video\0"]);
		net.inject(0, 0, at * 4, &ask);
		net.run();
		assert_eq!(net.nodes[0].left(0, at * 4 + 1), ask.len(), "{at}");
		net.inject_reset(0, 0, at * 4);
		net.run();
	}
	// Once someone does, it is served like any other.
	net.nodes[0].judge();
	net.inject(0, 0, 4000, &message(3, &[b"\0\x01\x04room\x05video\0"]));
	net.run();
	assert!(has(&heard(&mut net).0, b"one"));
	close(net, 0);
}

/// A peer that always has another token keeps only what the last ones allow.
#[test]
fn a_session_has_only_so_many_tokens() {
	const MOST: u8 = 16;
	let (mut net, _) = stranger();
	net.nodes[0].admits = None;
	net.nodes[0].grants = |token| {
		let name = String::from_utf8(token.to_vec()).unwrap();
		if name.starts_with("bad") {
			return None;
		}
		// Its connection may do nothing.
		Some((vec![], if name.is_empty() { vec![] } else { vec![name] }))
	};
	let mut tracks = Vec::new();
	for at in 0..=MOST {
		let track = net.nodes[0].publish(&format!("room{at}"), "cam", "video");
		net.nodes[0].write(track, 0, &[b"one"]);
		tracks.push(track);
	}
	net.inject(0, 0, 2, SETUP);
	net.run();
	let ask = |at: u8, id: u8, token: &[u8]| {
		let name = format!("room{at}");
		let token = if token.is_empty() { vec![0] } else { [&[1, 3, token.len() as u8 + 2, 3, 0], token].concat() };
		message(3, &[&[id, 1, name.len() as u8], name.as_bytes(), b"\x05video", &token])
	};
	let mut id = 0;
	let mut try_it = |net: &mut Net, at: u8, token: &str| {
		heard(net);
		net.inject(0, 0, id as u64 * 2, &ask(at, id, token.as_bytes()));
		net.run();
		id += 2;
		has(&heard(net).0, b"one")
	};
	assert!(!try_it(&mut net, 0, ""));
	for at in 0..=MOST {
		assert!(try_it(&mut net, at, &format!("room{at}")), "{at}");
	}
	assert!(try_it(&mut net, MOST, ""), "the last one is gone");
	assert!(!try_it(&mut net, 0, ""), "the first one still counts");
	// One that allows nothing makes room for the next before any other does.
	for at in 0..4 {
		assert!(!try_it(&mut net, 0, &format!("bad{at}")));
	}
	assert!(!try_it(&mut net, 1, ""), "there is no room for the first of these");
	assert!(try_it(&mut net, 2, ""), "one that allows something went for one that doesn't");
	close(net, 0);
}

/// An update may come right behind its request, and is answered after that.
#[test]
fn an_update_waits_for_the_answer() {
	for is_made in [true, false] {
		let (mut net, mut track) = stranger();
		net.inject(0, 0, 2, SETUP);
		net.run();
		heard(&mut net);
		// The other one is a track that the publisher is yet to make.
		let name = if is_made { "video" } else { "audio" };
		net.inject(0, 0, 0, &message(3, &[b"\0\x01\x04room\x05", name.as_bytes(), b"\0"]));
		// It wants nothing any more.
		net.inject(0, 0, 0, &message(2, &[&[2, 1, 0x10, 0]]));
		net.run();
		if !is_made {
			assert_eq!(heard(&mut net).0, [0; 0]);
			track = net.nodes[0].publish("room", "cam", name);
			net.run();
		}
		let kinds: Vec<_> = net
			.unheard
			.iter()
			.filter_map(|(_, out)| match out {
				Out::Write { stream: 1, bytes } => Some(bytes[0]),
				_ => None,
			})
			.collect();
		// SUBSCRIBE_OK, and REQUEST_OK.
		assert_eq!(kinds, [4, 7], "{is_made}");
		heard(&mut net);
		net.nodes[0].write(track, 10, &[b"two"]);
		net.run();
		assert!(!has(&heard(&mut net).0, b"two"), "{is_made}");
		close(net, 0);
	}
}

/// The same for a track that only has datagrams, which nobody knows at first. The update comes whenever it does.
#[test]
fn an_update_of_datagrams_waits_for_the_answer() {
	// It has no groups by that name.
	let refuse = |net: &mut Net| {
		for (number, _) in net.nodes[0].asked() {
			net.nodes[0].with(number, |track, origin, now| track.refuse(origin, now));
		}
	};
	for version in few([moqt(22), moqt(18)]) {
		for rounds in few((0..20).rev()) {
			let mut net = Net::new(3);
			net.link(1, 0, 7, false);
			let raw = net.link(2, 1, version, false);
			net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
			let cast = net.nodes[0].create_cast("room", "cam", "sound", 1000);
			net.run();
			net.deaf = [2].into();
			heard(&mut net);
			net.inject(1, raw, 100, &message(3, &[b"\x02\x01\x04room\x05sound\0"]));
			for _ in 0..rounds {
				net.round();
				refuse(&mut net);
			}
			let kinds = |net: &Net| -> Vec<u8> {
				let kind = |out: &Out| if let Out::Write { stream: 101, bytes } = out { Some(bytes[0]) } else { None };
				net.unheard.iter().filter_map(|(_, out)| kind(out)).collect()
			};
			// It wants nothing any more, and then it does again.
			net.inject(1, raw, 100, &message(2, &[&[4, 1, 0x10, 0]]));
			net.run();
			refuse(&mut net);
			net.run();
			assert_eq!(kinds(&net), [4, 7], "{version} after {rounds}");
			heard(&mut net);
			net.nodes[0].send_datagram(cast, 1, b"one");
			net.run();
			assert_eq!(heard(&mut net).1, 0, "{version} after {rounds}");
			net.inject(1, raw, 100, &message(2, &[&[6, 1, 0x10, 1]]));
			net.run();
			assert_eq!(kinds(&net), [7], "{version} after {rounds}");
			heard(&mut net);
			net.nodes[0].send_datagram(cast, 2, b"two");
			net.run();
			assert_eq!(heard(&mut net).1, 1, "{version} after {rounds}");
			close(net, raw);
		}
	}
}

/// What nobody can use yet stays in the transport, which gives the peer no more room then.
#[test]
fn a_stream_of_nobody_stays_in_the_transport() {
	let mut net = Net::new(2);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let raw = Raw::new(&mut net, 1, 0, moqt(22), false);
	net.run();
	let reader = net.nodes[1].subscribe("room", "video");
	net.run();
	// A subgroup of a track that no answer named yet, in pieces.
	net.inject(1, raw.conn, 102, &[0x71]);
	net.inject(1, raw.conn, 102, &[9, 0, 0, 0]);
	let before = net.nodes[1].left(raw.conn, 103);
	const SIZE: usize = 1000;
	for at in 1..=20 {
		net.inject(1, raw.conn, 102, &[0; SIZE]);
		net.run();
		assert_eq!(net.nodes[1].left(raw.conn, 103), before + at * SIZE);
	}
	net.nodes[1].unsubscribe(reader);
	close(net, raw.conn);
}

/// What a peer shows in its SETUP says who it is, so that lasts as long as its connection, however many tokens come after it.
#[test]
fn what_a_setup_grants_lasts() {
	let (mut net, track) = stranger();
	net.nodes[0].admits = None;
	net.nodes[0].grants = |token| {
		let name = String::from_utf8(token.to_vec()).unwrap();
		Some((vec![], if name.is_empty() { vec![] } else { vec![name] }))
	};
	net.nodes[0].finish(track, Some(0));
	// AUTHORIZATION_TOKEN is option 3: a token by value, of no type.
	net.inject(0, 0, 2, &[0xaf, 0, 0, 8, 3, 6, 3, 0, b'r', b'o', b'o', b'm']);
	net.run();
	// More than it keeps, and each number takes a byte.
	for id in 0..if cfg!(miri) { 18 } else { 30 } {
		heard(&mut net);
		let token = [&[1, 3, 9, 3, 0][..], format!("other{id:02}").as_bytes()].concat();
		net.inject(0, 0, id as u64 * 8, &message(3, &[&[id * 4], b"\x01\x04none\x05video", &token]));
		net.inject(0, 0, id as u64 * 8 + 4, &message(3, &[&[id * 4 + 2], b"\x01\x04room\x05video\0"]));
		net.run();
		assert!(has(&heard(&mut net).0, b"one"), "after {id} more");
	}
	close(net, 0);
}

/// A datagram that nobody can trust ends its subscription, whose groups are half here by then. Nothing of them stays.
#[test]
fn a_broken_datagram_gives_all_back() {
	for version in few([22, 23, 20, 18]) {
		let mut net = Net::new(3);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let mut raw = Raw::new(&mut net, 1, 0, moqt(version), false);
		net.link(2, 1, 7, false);
		net.run();
		let groups = net.nodes[2].subscribe("room", "video");
		let datagrams = net.nodes[2].listen("room", "video", 0);
		net.run();
		while raw.answer(&mut net) {
			net.run();
		}
		let asked = raw.wanted(&net);
		// The first 4 of 100 bytes, and all of a datagram.
		net.inject(1, raw.conn, 1002, &[&[0x71, asked.id, 0, 0, 0, 100][..], b"half"].concat());
		let datagram = |ts: u8, properties: &[u8]| {
			let bytes = [&[1, asked.id, ts, 0, 0, properties.len() as u8], properties, b"datagram"].concat();
			Out::Datagram { bytes, priority: 0 }
		};
		net.nodes[1].take(raw.conn, datagram(1, &[2, 0]));
		net.run();
		assert_eq!(net.nodes[2].catch(datagrams).0, [(1, b"datagram".to_vec())], "{version}");
		// A property with no value.
		net.nodes[1].take(raw.conn, datagram(2, &[2]));
		net.run();
		let is_over = net.unheard.iter().any(|(node, out)| *node == 0 && matches!(out, Out::Reset { stream, .. } if *stream == asked.stream));
		assert!(is_over, "{version}");
		net.nodes[2].unsubscribe(groups);
		net.nodes[2].unlisten(datagrams);
		close(net, raw.conn);
	}
}
