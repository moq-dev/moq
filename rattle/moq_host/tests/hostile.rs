//! Peers that send anything at all. A session closes for that at most, and whoever else is there never notices.

mod net;

use moq_host::{End, Finish, Got, Out, Peek, Read, Since};
use net::raw::leb;
use net::{KIXEL, Net, Random, few, moqt};

/// A publisher and a viewer of moq-lite-07 with a relay between them, and a session of that with whoever is hostile.
struct Scene {
	net: Net,
	track: u32,
	reader: (u32, usize),
	key: u64,
	hostile: u64,
}

impl Scene {
	fn new(version: u64, is_relay: bool) -> Self {
		let mut net = Net::new(4);
		net.link(0, 1, 7, false);
		net.link(2, 1, 7, false);
		let hostile = net.link(3, 1, version, is_relay);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		Self { net, track, reader, key: 0, hostile }
	}

	/// The others go on as ever.
	fn check(&mut self) {
		self.net.nodes[0].write(self.track, self.key, &[b"one", b"two"]);
		self.net.run();
		loop {
			match self.net.nodes[2].poll(self.reader) {
				Got::Group { key, .. } if key == self.key => break,
				Got::Dropped { .. } | Got::Again => {}
				got => panic!("{got:?}, not group {}", self.key),
			}
		}
		assert_eq!(self.net.nodes[2].frames(self.reader, self.key), (vec![b"one".to_vec(), b"two".to_vec()], true));
		self.net.run();
		self.key += 10;
	}

	/// Whatever it did leaves nothing behind.
	fn close(mut self) {
		self.check();
		self.net.cut(self.hostile);
		self.check();
		for (at, node) in self.net.nodes.iter_mut().enumerate() {
			assert!(node.close(), "node {at} leaks");
		}
	}
}

fn seeds(count: u64) -> std::ops::Range<u64> {
	0..if cfg!(miri) { count / 50 } else { count }
}

fn bytes(random: &mut Random) -> Vec<u8> {
	let len = 1 + random.below(24);
	// Small numbers are types, lengths and names of what is there.
	(0..len).map(|_| if random.below(4) == 0 { random.below(256) } else { random.below(48) } as u8).collect()
}

/// Bytes that are no protocol, on any stream.
fn any_talk(versions: &[u64]) {
	for version in few(versions) {
		for seed in seeds(60) {
			let mut random = Random::new(seed);
			let mut scene = Scene::new(*version, false);
			for _ in 0..40 {
				let stream = random.below(6) * 4 + if random.below(2) == 0 { 100 } else { 102 };
				match random.below(12) {
					0 => scene.net.inject_end(1, scene.hostile, stream),
					1 => {
						let code = random.below(64);
						scene.net.inject_code(1, scene.hostile, stream, code);
					}
					_ => {
						let bytes = bytes(&mut random);
						scene.net.inject(1, scene.hostile, stream, &bytes);
					}
				}
				if random.below(4) == 0 {
					scene.net.run();
				}
			}
			scene.net.run();
			scene.net.wait(1_000_000_000);
			scene.close();
		}
	}
}

/// A peer that means well, whose bytes come bent, both as a publisher and as a viewer.
fn any_bend(versions: &[u64]) {
	for version in few(versions) {
		for seed in seeds(60) {
			let mut scene = Scene::new(*version, seed % 3 == 0 && *version != moqt(18));
			// So that it gets somewhere first.
			let mut random = Random::new(seed);
			let one_of = 1 + random.below(40);
			scene.net.bent = Some((scene.hostile, 1, one_of, random));
			let own = scene.net.nodes[3].publish("hall", "own", "video");
			scene.net.run();
			// Even what there is may have come bent.
			let mut readers = Vec::new();
			for (at, path) in [(2, "hall"), (3, "room")] {
				if scene.net.nodes[at].origin.latest_number(path, "video").is_some() {
					readers.push((at, scene.net.nodes[at].subscribe_from(path, "video", Since::Oldest, End::None)));
				}
			}
			for key in 0..if cfg!(miri) { 2 } else { 4 } {
				scene.net.nodes[3].write(own, key * 10, &[b"one", b"two"]);
				scene.net.run();
				scene.check();
				scene.net.wait(500_000_000);
				for (at, reader) in readers.iter().copied() {
					for _ in 0..64 {
						match scene.net.nodes[at].poll(reader) {
							Got::Group { key, .. } => {
								scene.net.nodes[at].frames(reader, key);
							}
							Got::Pending | Got::Finished | Got::Failed => break,
							Got::Dropped { .. } | Got::Again => {}
						}
					}
				}
				scene.net.run();
			}
			scene.net.nodes[3].finish(own, None);
			scene.net.run();
			scene.net.bent = None;
			scene.close();
		}
	}
}

/// Each has a test of its own, so that they run at once.
macro_rules! versions {
	($($(#[$attr:meta])? $name:ident: $versions:expr,)*) => {
		$($(#[$attr])? mod $name {
			use super::*;

			#[test]
			fn anything_at_all() {
				any_talk(&$versions);
			}

			#[test]
			fn bent_talk() {
				any_bend(&$versions);
			}
		})*
	};
}

versions! {
	#[cfg(not(miri))] lite_oldest: [1, 2, 3],
	lite_older: [4, 5, 6],
	#[cfg(not(miri))] lite_07: [7],
	lite_08: [8],
	#[cfg(not(miri))] kixel: [KIXEL],
	draft_18: [moqt(18)],
	#[cfg(not(miri))] draft_20: [moqt(20)],
	#[cfg(not(miri))] draft_22: [moqt(22)],
	#[cfg(not(miri))] draft_23: [moqt(23)],
}

/// Someone who asks again and again, and wants none of it once it has begun, or asks for all of it at once.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_flood_of_requests() {
	for version in few([8, KIXEL]) {
		for is_cancelled in [false, true] {
			let mut scene = Scene::new(version, false);
			let kind = if version == KIXEL { 34 } else { 2 };
			for id in 0..if cfg!(miri) { 8 } else { 500 } {
				let mut body = leb(id);
				body.extend(b"\x04room\x03cam\x00\x05video\x00\x00\x00\x04\x00\x00");
				let stream = 100 + id * 4;
				scene.net.inject(1, scene.hostile, stream, &[&[kind, body.len() as u8][..], &body].concat());
				if is_cancelled {
					scene.net.run();
					scene.net.inject_reset(1, scene.hostile, stream);
				}
			}
			scene.net.run();
			// One subscription does for all of them.
			assert!(scene.net.nodes[0].requests(scene.track) <= 1);
			scene.check();
			scene.close();
		}
	}
}

/// A rejected moq-transport `SUBSCRIBE` (e.g. unsupported ranged filter) must return its allocated reader slot
/// via `Readers::cancel`, keeping the track idle once real subscribers leave instead of permanently pinning it.
#[test]
fn invalid_ietf_subscribe_does_not_pin_track_readers() {
	let mut net = Net::new(3);
	net.link(0, 1, 7, false);
	let hostile = net.link(2, 1, moqt(23), false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	net.deaf = [2].into();

	// Draft 23 SUBSCRIBE (0x03) with req_id = 10 and a ranged filter param (key 0x25, len 0 -> params.is_ranged = true).
	let body = b"\x0a\x01\x04room\x05video\x01\x25\x00";
	let mut msg = vec![0x03, body.len() as u8];
	msg.extend_from_slice(body);
	net.inject(1, hostile, 100, &msg);
	net.run();

	// Verify the server actually rejected with REQUEST_ERROR (0x05) INVALID_FILTER (0x21).
	let got_error = net.unheard.iter().any(|(to, out)| match out {
		Out::Write { stream, bytes } if *to == 2 && *stream == 101 => bytes.first() == Some(&0x05),
		_ => false,
	});
	assert!(got_error, "expected REQUEST_ERROR for ranged filter, got {:?}", net.unheard);

	// Relay node 1 must NOT have pinned the track with a leaked reader slot.
	let relayed = net.nodes[1].origin.number("room", "cam", "video").expect("track number");
	assert!(
		net.nodes[1].is_idle(relayed),
		"rejected moq-transport SUBSCRIBE leaked a reader slot and pinned the track"
	);
	assert_eq!(net.nodes[0].requests(track), 0);
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// Queueing more than `MAX_EARLY` (8) `REQUEST_UPDATE`s before `SUBSCRIBE_OK` on a moq-transport subscription
/// must refuse the subscription with `EXCESSIVE_LOAD` (0x03) rather than growing `Live.early` unboundedly.
#[test]
fn early_subscribe_updates_capped_at_max_early() {
	let mut net = Net::new(3);
	let up = net.link(0, 1, 7, false);
	let hostile = net.link(2, 1, moqt(23), false);
	// Publish broadcast on node 0, but do NOT create the track yet so node 1 waits for SUBSCRIBE_OK from node 0.
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	// Stall upstream link so node 1 holds the pending subscription unanswered while updates arrive.
	net.stalled.insert(up);
	net.deaf = [2].into();

	// Draft 23 SUBSCRIBE (0x03), req_id = 10, namespace = ["room"], name = "video", 0 params.
	let sub_body = b"\x0a\x01\x04room\x05video\x00";
	let mut bytes = vec![0x03, sub_body.len() as u8];
	bytes.extend_from_slice(sub_body);
	// Follow with 9 REQUEST_UPDATE (0x02) messages on the same bidi stream before SUBSCRIBE_OK arrives.
	// Draft 23 REQUEST_UPDATE body: [update_id, param_count=1, 0x20 (priority), prio].
	for i in 1..=9u8 {
		let upd = [10 + i * 2, 1, 0x20, i];
		bytes.push(0x02);
		bytes.push(upd.len() as u8);
		bytes.extend_from_slice(&upd);
	}
	net.inject(1, hostile, 100, &bytes);
	net.run();

	// Peer must receive REQUEST_ERROR (0x05) with code EXCESSIVE_LOAD (0x09) on stream 101 (server response to 100).
	let refused_excessive = net.unheard.iter().any(|(to, out)| match out {
		Out::Write { stream, bytes } if *to == 2 && *stream == 101 => {
			// Draft 23 REQUEST_ERROR: [0x05, len, error_code=0x09, ...]
			bytes.windows(3).any(|w| w[0] == 0x05 && w[2] == 0x09)
		}
		_ => false,
	});
	assert!(
		refused_excessive,
		"expected REQUEST_ERROR(EXCESSIVE_LOAD=0x09) after >8 early updates, got {:?}",
		net.unheard
	);
	net.stalled.clear();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// Warm relay (#15134): a warm moq-lite-07 relay with an active primary live line salvages both an open group
/// and an `Incomplete(Cause::Closed)` group for a bounded moq-lite-07 subscriber instead of dropping them.
#[test]
fn warm_relay_salvages_open_and_closed_groups_for_lite07_bounded_pull() {
	let mut net = Net::new(4);
	net.link(0, 1, 7, false);
	net.link(2, 1, 7, false);
	net.link(3, 1, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();

	// Node 2 keeps relay node 1 warm via a live subscription.
	let warm = net.nodes[2].subscribe("room", "video");
	net.run();

	// Group 0 is open (2 frames written, NOT ended yet).
	net.nodes[0].append(track, 0, 0, b"open-0", None);
	net.nodes[0].append(track, 0, 1, b"open-1", None);
	net.run();
	assert_eq!(net.nodes[2].poll(warm), Got::Group { key: 0, frame: 0 });

	// Node 3 asks for a bounded pull [0, 1) over moq-lite-07.
	let pull_open = net.nodes[3].subscribe_from("room", "video", Since::Position { group: 0, frame: 0 }, End::BeforeKey(1));
	net.run();
	let got_open = loop {
		match net.nodes[3].poll(pull_open) {
			Got::Dropped { .. } | Got::Again => {}
			other => break other,
		}
	};
	assert_eq!(got_open, Got::Group { key: 0, frame: 0 }, "warm relay must salvage open group 0");
	let mut buf = Vec::new();
	assert!(matches!(net.nodes[3].read(pull_open, 0, &mut buf), Read::Frame { index: 0, .. }));
	assert_eq!(buf, b"open-0");
	buf.clear();
	assert!(matches!(net.nodes[3].read(pull_open, 0, &mut buf), Read::Frame { index: 1, .. }));
	assert_eq!(buf, b"open-1");

	// Finish group 0 cleanly so node 3's first pull completes.
	net.nodes[0].end(track, 0);
	net.run();
	buf.clear();
	assert!(matches!(net.nodes[3].read(pull_open, 0, &mut buf), Read::End { is_complete: true, .. }));
	assert_eq!(net.nodes[3].poll(pull_open), Got::Finished);
	net.nodes[3].unsubscribe(pull_open);
	net.run();

	// Group 10 is opened (past group 0's [0, 2) timestamp span), delivered to warm relay node 1,
	// and ended as `Finish::Closed` (bare FIN -> Cause::Closed on warm relay node 1).
	net.nodes[0].append(track, 10, 0, b"closed-0", None);
	net.run();
	net.nodes[0].with(track, |t, _, now| {
		t.end(10, Finish::Closed, now);
	});
	net.run();

	// Node 3 asks for a bounded pull [10, 11) over moq-lite-07 -> warm relay must salvage group 10!
	let pull_closed = net.nodes[3].subscribe_from("room", "video", Since::Position { group: 10, frame: 0 }, End::BeforeKey(11));
	net.run();
	let mut got_closed = Got::Pending;
	for _ in 0..8 {
		match net.nodes[3].poll(pull_closed) {
			Got::Dropped { .. } | Got::Again => {}
			Got::Pending => net.run(),
			other => {
				got_closed = other;
				break;
			}
		}
	}
	assert_eq!(got_closed, Got::Group { key: 10, frame: 0 }, "warm relay must salvage Incomplete(Closed) group 10");
	let (frames, is_complete) = net.nodes[3].frames(pull_closed, 10);
	assert_eq!(frames, vec![b"closed-0".to_vec()]);
	assert!(!is_complete);
	net.nodes[3].unsubscribe(pull_closed);
	net.nodes[2].unsubscribe(warm);
	net.run();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// `Track::peek_frame` works non-consumingly on `Place::Pulled` groups streaming from an upstream relay fetch.
#[test]
fn peek_frame_works_on_pulled_groups() {
	let mut net = Net::new(2);
	net.link(1, 0, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].write(track, 5, &[b"pulled-a", b"pulled-bb"]);
	net.run();

	// Node 1 pulls historical group 5 from node 0.
	let reader = net.nodes[1].subscribe_from("room", "video", Since::Position { group: 5, frame: 0 }, End::BeforeKey(6));
	net.run();
	let got = loop {
		match net.nodes[1].poll(reader) {
			Got::Dropped { .. } | Got::Again => {}
			other => break other,
		}
	};
	assert_eq!(got, Got::Group { key: 5, frame: 0 });
	let peek0 = net.nodes[1].with(reader.0, |t, _, now| t.peek_frame(reader.1, 5, now));
	assert_eq!(peek0, Peek::Frame { index: 0, ts: 5, size: 8, inflated_size: None });
	// Peeking again does not consume frame 0.
	assert_eq!(net.nodes[1].with(reader.0, |t, _, now| t.peek_frame(reader.1, 5, now)), peek0);
	let mut buf = Vec::new();
	assert_eq!(net.nodes[1].read(reader, 5, &mut buf), Read::Frame { index: 0, ts: 5, inflated_size: None });
	assert_eq!(buf, b"pulled-a");
	assert_eq!(
		net.nodes[1].with(reader.0, |t, _, now| t.peek_frame(reader.1, 5, now)),
		Peek::Frame { index: 1, ts: 6, size: 9, inflated_size: None }
	);
	buf.clear();
	assert_eq!(net.nodes[1].read(reader, 5, &mut buf), Read::Frame { index: 1, ts: 6, inflated_size: None });
	assert_eq!(buf, b"pulled-bb");
	assert_eq!(
		net.nodes[1].with(reader.0, |t, _, now| t.peek_frame(reader.1, 5, now)),
		Peek::End { is_complete: true, end_ts: Some(7) }
	);
	net.nodes[1].unsubscribe(reader);
	net.run();
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// `moq-lite-08` `Session::wrote()` on a full announce stream returns `Some(Freed::Announce)` instead of stalling,
/// and `moq-transport` `Session::wrote()` on a full bidi request stream returns `Some(Freed::Reader { .. })`.
#[test]
#[cfg_attr(miri, ignore = "fills 256 KiB outbox buffer")]
fn eight_announce_and_ietf_request_backpressure_return_freed() {
	use moq_host::{Freed, Need, Origin, Session, Track};

	let leading_ones_varint = |v: u64| -> Vec<u8> {
		if v < 0x80 {
			vec![v as u8]
		} else if v < 0x4000 {
			vec![(0x80 + v / 0x100) as u8, (v % 0x100) as u8]
		} else {
			vec![(0xc0 + v / 0x1_0000) as u8, ((v / 0x100) % 0x100) as u8, (v % 0x100) as u8]
		}
	};

	// Part A: Direct test on `Session::wrote` for `Wire::Eight` announce stream (`Freed::Announce`).
	{
		let mut s_origin = Origin::new(1, 1).expect("server origin");
		let mut c_origin = Origin::new(2, 1).expect("client origin");
		let mut server = Session::new(&mut s_origin, 0, vec![8], false, false, 1, 1).expect("server");
		let mut client = Session::new(&mut c_origin, 0, vec![8], false, true, 1, 3).expect("client");
		let pump = |s: &mut Session, so: &mut Origin, c: &mut Session, co: &mut Origin| {
			for _ in 0..64 {
				let mut moved = false;
				while c.announce(co) {
					moved = true;
				}
				while s.announce(so) {
					moved = true;
				}
				while let Some(out) = c.next() {
					moved = true;
					match out {
						Out::Open { stream } => s.accept(stream ^ 1),
						Out::Write { stream, bytes } => {
							c.wrote(stream, bytes.len());
							s.recv(stream ^ 1, &bytes, false, 1);
						}
						Out::Fin { stream } => {
							s.recv(stream ^ 1, &[], true, 1);
						}
						_ => {}
					}
				}
				loop {
					match s.hear(so, 1) {
						Need::Verdict { stream, .. } => s.verdict(so, stream, Some((vec![String::new()], vec![String::new()]))),
						Need::Again => {}
						_ => break,
					}
				}
				while let Some(out) = s.next() {
					moved = true;
					match out {
						Out::Open { stream } => c.accept(stream ^ 1),
						Out::Write { stream, bytes } => {
							s.wrote(stream, bytes.len());
							c.recv(stream ^ 1, &bytes, false, 1);
						}
						Out::Fin { stream } => {
							c.recv(stream ^ 1, &[], true, 1);
						}
						_ => {}
					}
				}
				loop {
					match c.hear(co, 1) {
						Need::Verdict { stream, .. } => c.verdict(co, stream, Some((vec![String::new()], vec![String::new()]))),
						Need::Again => {}
						_ => break,
					}
				}
				if !moved {
					break;
				}
			}
		};
		pump(&mut server, &mut s_origin, &mut client, &mut c_origin);

		// Fill server's announce stream buffer beyond 256 KiB without calling `server.wrote(...)`.
		for i in 0..4_500 {
			let path = format!("ann-{i:04}/padding-to-fill-outbox-window-beyond-256kib-rapidly");
			s_origin.publish(&path, "cam").expect("publish");
		}
		while server.announce(&mut s_origin) {}
		let mut pending: Vec<(u64, usize)> = Vec::new();
		while let Some(out) = server.next() {
			if let Out::Write { stream, bytes } = out {
				pending.push((stream, bytes.len()));
			}
		}
		let mut saw_announce = false;
		for (stream, len) in pending {
			if server.wrote(stream, len) == Some(Freed::Announce) {
				saw_announce = true;
			}
		}
		assert!(saw_announce, "moq-lite-08 Session::wrote on full announce stream must return Some(Freed::Announce)");

		server.leave(&mut s_origin);
		server.end();
		client.leave(&mut c_origin);
		client.end();
	}

	// Part B: `Wire::Ietf` bidi request stream backpressure relief returns `Some(Freed::Reader { .. })`.
	{
		let mut s_origin = Origin::new(1, 1).expect("server origin");
		let mut c_origin = Origin::new(2, 1).expect("client origin");
		s_origin.publish("room", "cam").expect("publish");
		let num = s_origin.number("room", "cam", "video").expect("num");
		let mut track = Track::new(&mut s_origin, num, 1 << 20, 4096, 64).expect("track");
		let mut cast = moq_host::Cast::new(&mut s_origin, num).expect("cast");
		assert!(track.publish(&mut s_origin, 0, 1000, None, false, 1));

		let mut server = Session::new(&mut s_origin, 0, vec![moqt(23)], false, false, 1, 1).expect("server");
		let mut client = Session::new(&mut c_origin, 0, vec![moqt(23)], false, true, 1, 3).expect("client");
		for _ in 0..32 {
			while let Some(out) = client.next() {
				match out {
					Out::Open { stream } => server.accept(stream ^ 1),
					Out::Write { stream, bytes } => {
						client.wrote(stream, bytes.len());
						server.recv(stream ^ 1, &bytes, false, 1);
					}
					_ => {}
				}
			}
			loop {
				match server.hear(&mut s_origin, 1) {
					Need::Verdict { stream, .. } => server.verdict(&mut s_origin, stream, Some((vec![String::new()], vec![String::new()]))),
					Need::Again => {}
					_ => break,
				}
			}
			while let Some(out) = server.next() {
				match out {
					Out::Open { stream } => client.accept(stream ^ 1),
					Out::Write { stream, bytes } => {
						server.wrote(stream, bytes.len());
						client.recv(stream ^ 1, &bytes, false, 1);
					}
					_ => {}
				}
			}
			loop {
				match client.hear(&mut c_origin, 1) {
					Need::Verdict { stream, .. } => client.verdict(&mut c_origin, stream, Some((vec![String::new()], vec![String::new()]))),
					Need::Again => {}
					_ => break,
				}
			}
		}

		// Client opens bidi stream 100 (server sees 101) and sends SUBSCRIBE (req_id = 10) for room/video.
		let sub_body = b"\x0a\x01\x04room\x05video\x00";
		let mut sub = vec![0x03, sub_body.len() as u8];
		sub.extend_from_slice(sub_body);
		server.accept(101);
		server.recv(101, &sub, false, 1);
		loop {
			match server.hear(&mut s_origin, 1) {
				Need::Act(_) => server.act(&mut track, &mut s_origin, 1),
				Need::Cast(_) => server.cast(&mut cast, &mut s_origin, 1),
				Need::Again => {}
				_ => break,
			}
		}
		let mut reader_slot = None;
		while let Some(w) = track.woken() {
			if let moq_host::Wake::Session { reader, .. } = w {
				reader_slot = Some(reader);
				for _ in 0..8 {
					match track.serve(reader, &mut server, &s_origin, 1) {
						moq_host::Served::Routes => track.attach(reader, &mut s_origin, 1),
						moq_host::Served::Again => {}
						_ => break,
					}
				}
			}
		}
		let reader = reader_slot.expect("ietf subscriber registered");
		// Hold all writes on bidi stream 101 without calling `server.wrote(101, ...)` while sending valid updates
		// until stream 101 fills `Outbox::ROOM` (256 KiB), then drain `server.wrote(101, len)`.
		let mut pending_101: Vec<usize> = Vec::new();
		while let Some(out) = server.next() {
			if let Out::Write { stream: 101, bytes } = out {
				pending_101.push(bytes.len());
			}
		}
		let mut saw_reader_freed = false;
		let mut upd_id = 12u64;
		let mut buffered = pending_101.iter().sum::<usize>();
		for _ in 0..120_000 {
			let mut body = leading_ones_varint(upd_id);
			upd_id += 2;
			body.extend_from_slice(&[1, 0x20, 1]);
			let mut msg = vec![0x02, body.len() as u8];
			msg.extend_from_slice(&body);
			server.recv(101, &msg, false, 1);
			loop {
				match server.hear(&mut s_origin, 1) {
					Need::Act(_) => server.act(&mut track, &mut s_origin, 1),
					Need::Cast(_) => server.cast(&mut cast, &mut s_origin, 1),
					Need::Again => {}
					_ => break,
				}
			}
			while let Some(out) = server.next() {
				if let Out::Write { stream: 101, bytes } = out {
					buffered += bytes.len();
					pending_101.push(bytes.len());
				}
			}
			if buffered >= 270_000 {
				break;
			}
		}
		assert!(buffered >= 262_144, "stream 101 did not fill Outbox::ROOM: buffered={buffered}");
		for len in pending_101 {
			if server.wrote(101, len) == Some(Freed::Reader { number: num, reader }) {
				saw_reader_freed = true;
			}
		}
		assert!(
			saw_reader_freed,
			"moq-transport Session::wrote on full bidi request stream must return Some(Freed::Reader)"
		);

		server.leave(&mut s_origin);
		while let Some(n) = server.tied() {
			server.untie(n, (n == num).then_some(&mut track), &mut s_origin, 1);
		}
		while let Some(n) = server.tied_cast() {
			server.untie_cast(n, (n == num).then_some(&mut cast), &mut s_origin);
		}
		server.end();
		client.leave(&mut c_origin);
		client.end();
		assert!(track.close(&mut s_origin, 1));
		assert!(cast.close(&mut s_origin));
	}
}
