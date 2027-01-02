//! What a session of moq-lite-08 begins its streams with, next to the numbers that every implementation is held to.

mod net;

use std::collections::{BTreeMap, BTreeSet};

use moq_host::Out;
use net::{KIXEL, Net};

/// The names in one section, by their numbers.
fn names<'a>(vectors: &'a str, section: &str) -> BTreeMap<u64, &'a str> {
	let rest = vectors.split(&format!("\"{section}\": {{")).nth(1).expect("the section");
	let body = rest.split('}').next().unwrap();
	let fields = body.split(',').map(|field| field.split_once(':').expect("a field"));
	fields.map(|(name, number)| (number.trim().parse().unwrap(), name.trim().trim_matches('"'))).collect()
}

fn varint(bytes: &mut &[u8]) -> u64 {
	let extra = bytes[0].leading_ones() as usize;
	assert!(extra < 8, "a longer number than any here");
	let mut value = (bytes[0] as u64) & (0x7f >> extra);
	for byte in &bytes[1..=extra] {
		value = value << 8 | *byte as u64;
	}
	*bytes = &bytes[extra + 1..];
	value
}

/// One of each: a track, one of datagrams, a list, a token, and a goodbye. `shift` is what the version adds to the types.
fn check(version: u64, shift: u64) {
	let mut net = Net::new(2);
	net.tapped.insert(0, Vec::new());
	let conn = net.dial(1, 0, &[version], false, 1, (version == 8).then_some(&b"secret"[..]));
	assert_eq!(conn, 0);
	let video = net.nodes[0].publish("room", "cam", "video");
	let voice = net.nodes[0].create_cast("room", "cam", "voice", 1000);
	net.run();
	let reader = net.nodes[1].subscribe("room", "video");
	let ears = net.nodes[1].listen("room", "voice", 0);
	let list = net.nodes[1].enumerate("room");
	net.run();
	net.nodes[0].write(video, 0, &[b"one"]);
	net.nodes[0].send_datagram(voice, 0, b"one");
	net.run();
	net.nodes[1].unsubscribe(reader);
	net.nodes[1].unlisten(ears);
	net.nodes[1].forget(list);
	if version == 8 {
		net.nodes[0].goaway(conn);
	}
	net.run();

	let mut streams: BTreeMap<(usize, u64), Vec<u8>> = BTreeMap::new();
	let mut opened = BTreeSet::new();
	for (to, out) in &net.tapped[&conn] {
		match out {
			Out::Open { stream } => assert!(opened.insert((*to, *stream))),
			Out::Write { stream, bytes } => streams.entry((*to, *stream)).or_default().extend(bytes),
			_ => {}
		}
	}
	let vectors = rattle_test_support::fixture!("vectors/protocol/lite08.json");
	let (bidi, uni) = (names(&vectors, "bidi"), names(&vectors, "uni"));
	let mut had = BTreeSet::new();
	for (to, stream) in opened {
		let Some(bytes) = streams.get(&(to, stream)) else { continue };
		let mut bytes = &bytes[..];
		let kind = varint(&mut bytes).checked_sub(shift).expect("a type of this version");
		let known = if stream & 2 == 0 { &bidi } else { &uni };
		let name = known.get(&kind).unwrap_or_else(|| panic!("nobody knows {kind} on stream {stream}"));
		had.insert(*name);
		if *name == "Setup" {
			// It has nothing to say of itself.
			assert_eq!(bytes, [1, 0]);
		}
	}
	// A node measures nothing itself, so it asks for no Probe. A link says for itself who is at its other end, and what the ways are.
	let mut wanted: BTreeSet<_> = bidi.values().chain(uni.values()).copied().filter(|name| *name != "Probe").collect();
	if version != 8 {
		wanted.retain(|name| !matches!(*name, "Auth" | "Setup" | "Announce" | "Goaway"));
	}
	assert_eq!(had, wanted);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

#[test]
fn moq_lite_08_has_the_numbers_of_the_vectors() {
	check(8, 0);
}

/// The service has the same ones, out of the way of what else is on a link.
#[test]
fn a_link_has_them_too() {
	check(KIXEL, 32);
}

/// A client says all of itself that there are numbers for, and the node takes each for what it is.
#[test]
fn a_setup_is_read_by_the_same_numbers() {
	let mut net = Net::new(1);
	net.join(0, 0, usize::MAX, &[8], false, false, 1);
	let mut fields = Vec::new();
	let vectors = rattle_test_support::fixture!("vectors/protocol/lite08.json");
	let names = names(&vectors, "setup");
	for (id, name) in &names {
		let value: &[u8] = match *name {
			"Probe" => &[1],
			"Path" => b"/a?b",
			"Role" => &[2],
			"Implementation" => b"test/1",
			"Token" => b"secret",
			name => panic!("nobody here knows of {name}"),
		};
		fields.extend([*id as u8, value.len() as u8]);
		fields.extend(value);
	}
	let body = [&[names.len() as u8][..], &fields].concat();
	net.inject(0, 0, 2, &[&[1, body.len() as u8][..], &body].concat());
	net.inject_end(0, 0, 2);
	while net.nodes[0].turn() {}
	let node = &net.nodes[0];
	assert_eq!((&node.paths, &node.tokens), (&vec![Some("/a?b".to_string())], &vec![b"secret".to_vec()]));
	net.cut(0);
	assert!(net.nodes[0].close());
}
