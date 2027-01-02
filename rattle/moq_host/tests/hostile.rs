//! Peers that send anything at all. A session closes for that at most, and whoever else is there never notices.

mod net;

use moq_host::{End, Finish, Got, Out, Since};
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

/// A rejected request must never make the relay rest a track that still has a reader.
#[test]
fn rejected_subscribe_keeps_the_other_reader_live() {
	let mut scene = Scene::new(moqt(23), false);
	scene.check();
	let net = &mut scene.net;
	net.deaf.insert(3);
	let relayed = net.nodes[1].origin.number("room", "cam", "video").unwrap();
	// Draft 23, unsupported ranged filter.
	net.inject(1, scene.hostile, 100, b"\x03\x10\x0a\x01\x04room\x05video\x01\x25\x00");
	net.run();
	assert!(net.unheard.iter().any(|(to, out)| {
		*to == 3 && matches!(out, Out::Write { stream: 101, bytes } if bytes.first() == Some(&0x05))
	}));
	assert!(!net.nodes[1].is_idle(relayed));
	assert_eq!(net.nodes[0].requests(scene.track), 1);
	scene.close(); // Includes a fresh group before and after disconnecting the hostile peer.
}

const SUBSCRIBE: &[u8] = b"\x03\x0e\x0a\x01\x04room\x05video\x00";

/// The whole session window of updates may precede the answer.
#[test]
fn all_sixteen_early_updates_get_answers() {
	let mut net = Net::new(3);
	let up = net.link(0, 1, 7, false);
	let hostile = net.link(2, 1, moqt(23), false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].write(track, 0, &[b"live"]);
	net.run();
	net.stalled.insert(up);
	net.deaf.insert(2);
	let mut bytes = SUBSCRIBE.to_vec();
	for i in 1..=16u8 {
		bytes.extend_from_slice(&[2, 4, 10 + i * 2, 1, 0x20, i]);
	}
	net.inject(1, hostile, 100, &bytes);
	net.run();
	let answers = |net: &Net| {
		net.unheard
			.iter()
			.filter(|(to, out)| *to == 2 && matches!(out, Out::Write { stream: 101, .. }))
			.count()
	};
	assert_eq!(answers(&net), 0);
	net.stalled.clear();
	net.run();
	assert_eq!(answers(&net), 17, "{:?}", net.unheard);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

/// Both before and after SUBSCRIBE_OK, exceeding the update window ends just that request.
#[test]
fn a_seventeenth_update_spares_the_other_subscription() {
	for early in [true, false] {
		let mut net = Net::new(2);
		let conn = net.link(0, 1, moqt(23), false);
		let track = net.nodes[1].publish("room", "cam", "video");
		net.run();
		net.deaf.insert(0);
		let mut other = SUBSCRIBE.to_vec();
		other[2] = 8;
		net.inject(1, conn, 104, &other);
		net.inject(1, conn, 100, SUBSCRIBE);
		if !early {
			net.run();
			assert!(
				net.unheard
					.iter()
					.any(|(_, out)| matches!(out, Out::Write { stream: 101, bytes } if bytes[0] == 4))
			);
		}
		let updates: Vec<_> = (1..=17u8).flat_map(|i| [2, 4, 10 + i * 2, 1, 0x20, i]).collect();
		net.inject(1, conn, 100, &updates);
		net.run();
		let replies: Vec<_> = net
			.unheard
			.iter()
			.filter_map(|(_, out)| match out {
				Out::Write { stream: 101, bytes } => Some(bytes[0]),
				_ => None,
			})
			.collect();
		assert_eq!(replies, if early { vec![5] } else { vec![4, 5, 11] });
		assert!(
			net.unheard
				.iter()
				.any(|(_, out)| matches!(out, Out::Write { stream: 101, bytes } if bytes == &[5, 3, 9, 0, 0]))
		);
		// The other request can still be updated and receive new groups.
		net.inject(1, conn, 104, &[2, 4, 46, 1, 0x20, 1]);
		net.nodes[1].write(track, 1, &[b"survived"]);
		net.run();
		assert!(
			net.unheard
				.iter()
				.any(|(_, out)| matches!(out, Out::Write { stream: 105, bytes } if bytes[0] == 7))
		);
		assert!(
			net.unheard
				.iter()
				.any(|(_, out)| matches!(out, Out::Write { bytes, .. } if bytes == b"survived"))
		);
		for node in &mut net.nodes {
			assert!(node.close());
		}
	}
}

/// A resume update can be the last event on a quiet track.
#[test]
fn resume_update_sends_the_waiting_group() {
	let mut net = Net::new(2);
	let conn = net.link(0, 1, moqt(23), false);
	let track = net.nodes[1].publish("room", "cam", "video");
	net.nodes[1].append(track, 0, 0, b"waiting", None);
	net.run();
	net.deaf.insert(0);
	net.inject(1, conn, 100, b"\x03\x10\x0a\x01\x04room\x05video\x01\x11\x01");
	net.run();
	let sent = |net: &Net| net.unheard.iter().any(|(_, out)| matches!(out, Out::Write { bytes, .. } if bytes == b"waiting"));
	assert!(!sent(&net));
	net.inject(1, conn, 100, &[2, 4, 12, 1, 0x11, 0]);
	net.run();
	assert!(sent(&net), "{:?}", net.unheard);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

/// A failed update is terminal for both the track and its datagram view.
#[test]
fn refused_update_releases_datagrams() {
	let mut net = Net::new(2);
	let conn = net.link(0, 1, moqt(23), false);
	net.nodes[1].publish("room", "cam", "video");
	net.nodes[1].create_cast("room", "cam", "video", 0);
	net.run();
	net.deaf.insert(0);
	net.inject(1, conn, 100, SUBSCRIBE);
	net.run();
	assert!(net.nodes[1].tied_cast(conn).is_some());
	net.inject(1, conn, 100, &[2, 4, 12, 1, 0x25, 0]);
	net.run();
	assert!(
		net.unheard
			.iter()
			.any(|(_, out)| matches!(out, Out::Write { stream: 101, bytes } if bytes.first() == Some(&5)))
	);
	assert_eq!(net.nodes[1].tied_cast(conn), None);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

/// A bounded range that upstream refuses can still be served from the relay's live line.
#[test]
fn warm_relay_salvages_open_and_closed_groups_for_lite07_bounded_pull() {
	for closed in [false, true] {
		let mut net = Net::new(4);
		net.nodes[1].cache = 0;
		let up = net.link(0, 1, 7, false);
		net.link(2, 1, 7, false);
		let down = net.link(3, 1, 7, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		let warm = net.nodes[2].subscribe("room", "video");
		net.run();
		net.nodes[0].append(track, 0, 0, b"from the live line", None);
		net.run();
		assert_eq!(net.nodes[2].poll(warm), Got::Group { key: 0, frame: 0 });
		if closed {
			net.nodes[0].with(track, |t, _, now| t.end(0, Finish::Closed, now));
			net.run();
		}

		// Ask only for [0, 1). A local Viewer would also start a live subscription.
		net.deaf = [0, 3].into();
		net.inject(
			1,
			down,
			100,
			b"\x02\x1c\x00\x04room\x03cam\x00\x00\x05video\x01\x80\x01\x02\x00\x00\x02\x01\x00\x00",
		);
		net.run();
		let fetch = net
			.unheard
			.iter()
			.find_map(|(to, out)| match out {
				Out::Open { stream } if *to == 0 => Some(*stream),
				_ => None,
			})
			.expect("upstream fetch");
		net.inject_reset(1, up, fetch ^ 1);
		net.run();
		let data = net
			.unheard
			.iter()
			.find_map(|(to, out)| match out {
				Out::Write { stream, bytes } if *to == 3 && bytes == b"from the live line" => Some(*stream),
				_ => None,
			})
			.unwrap_or_else(|| panic!("closed={closed}: {:?}", net.unheard));
		let finished = |net: &Net| {
			net.unheard
				.iter()
				.any(|(to, out)| *to == 3 && matches!(out, Out::Fin { stream } if *stream == data))
		};
		assert_eq!(finished(&net), closed);
		if !closed {
			net.nodes[0].end(track, 0);
			net.run();
			assert!(finished(&net));
		}
		net.nodes[2].unsubscribe(warm);
		for node in &mut net.nodes {
			assert!(node.close());
		}
	}
}

#[test]
#[cfg_attr(miri, ignore = "fills the announcement window")]
fn eight_announce_resumes_on_write_credit() {
	let mut net = Net::new(2);
	let conn = net.link(0, 1, 8, false);
	net.run();
	net.deaf.insert(0);
	net.nodes[1].clogs = Some(b"ann-".to_vec());
	for i in 0..1500 {
		let path = format!("ann-{i:04}/padding-to-fill-the-announcement-stream-send-window");
		net.nodes[1].origin.publish(&path, "cam").unwrap();
	}
	net.run();
	assert!(
		net.nodes[1]
			.clogged
			.iter()
			.all(|&(c, stream, _)| c == conn && stream & 2 != 0)
	);
	assert_eq!(net.nodes[1].unclog(), [moq_host::Freed::Announce]);
	net.unheard.clear();
	net.run();
	assert!(
		net.unheard
			.iter()
			.any(|(_, out)| matches!(out, Out::Write { bytes, .. } if bytes.windows(8).any(|s| s == b"ann-1499")))
	);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

#[test]
#[cfg_attr(miri, ignore = "fills the 64 KiB request window")]
fn ietf_updates_stop_at_the_window_and_resume_on_write_credit() {
	updates_under_backpressure(RequestKind::Live);
}

#[test]
#[cfg_attr(miri, ignore = "fills the 64 KiB request window")]
fn fetch_updates_wait_for_request_credit() {
	updates_under_backpressure(RequestKind::Fetch);
}

#[test]
#[cfg_attr(miri, ignore = "fills the 64 KiB request window")]
fn datagram_updates_wait_for_request_credit() {
	updates_under_backpressure(RequestKind::Datagrams);
}

enum RequestKind {
	Live,
	Fetch,
	Datagrams,
}

fn updates_under_backpressure(kind: RequestKind) {
	const WINDOW: usize = 1 << 16;
	let mut net = Net::new(2);
	let conn = net.link(0, 1, moqt(23), false);
	let track = if !matches!(kind, RequestKind::Datagrams) {
		net.nodes[1].publish("room", "cam", "video")
	} else {
		net.nodes[1].origin.publish("room", "cam").unwrap();
		net.nodes[1].create_cast("room", "cam", "video", 0)
	};
	net.run();
	net.deaf.insert(0);
	let mut ask = SUBSCRIBE.to_vec();
	if matches!(kind, RequestKind::Fetch) {
		// FETCH waits for the first frame of an open group.
		net.nodes[1].with(track, |track, _, now| {
			assert!(track.open(1, moq_host::Prev::First, now))
		});
		ask[0] = 0x16;
	}
	net.inject(1, conn, 100, &ask);
	net.run();
	if matches!(kind, RequestKind::Datagrams) {
		net.nodes[1].refuse_all();
		net.run();
		assert!(net.nodes[1].casts[&track].demand().is_some());
	}
	net.nodes[1].clogs = Some(vec![7]); // REQUEST_OK
	let mut buffered = 0;
	let mut queued = 0;
	// Even one-byte answers would fill the window in this many turns.
	for i in 0..WINDOW {
		let mut body = leading_ones_varint(12 + 2 * i as u64);
		body.extend_from_slice(&[1, 0x20, 1]);
		let mut msg = vec![0x02, body.len() as u8];
		msg.extend_from_slice(&body);
		let before = net.nodes[1].clogged.len();
		net.inject(1, conn, 100, &msg);
		net.run();
		let writes = &net.nodes[1].clogged[before..];
		for &(c, stream, len) in writes {
			assert_eq!((c, stream), (conn, 101));
			assert!(buffered < WINDOW, "more output on a full stream");
			buffered += len;
		}
		if writes.is_empty() {
			assert!(buffered >= WINDOW, "stopped at {buffered} bytes after {i} updates");
			queued += 1;
			if queued == 16 {
				break;
			}
		}
	}
	assert_eq!(queued, 16);
	let freed = net.nodes[1].unclog();
	if matches!(kind, RequestKind::Live) {
		assert!(matches!(freed.as_slice(), [moq_host::Freed::Reader { number, .. }] if *number == track));
	}
	net.unheard.clear();
	net.run();
	let replies = net
		.unheard
		.iter()
		.filter(|(_, out)| matches!(out, Out::Write { stream: 101, .. }))
		.count();
	assert_eq!(replies, queued);
	for node in &mut net.nodes {
		assert!(node.close());
	}
}

fn leading_ones_varint(v: u64) -> Vec<u8> {
	if v < 0x80 {
		vec![v as u8]
	} else if v < 0x4000 {
		vec![(0x80 + v / 0x100) as u8, (v % 0x100) as u8]
	} else {
		vec![
			(0xc0 + v / 0x1_0000) as u8,
			((v / 0x100) % 0x100) as u8,
			(v % 0x100) as u8,
		]
	}
}

/// Fill the host backlog before lending the origin, then offer one more request with its FIN.
#[test]
#[cfg_attr(miri, ignore = "fills a 4096-entry backlog")]
fn eight_full_note_queue_retains_the_last_request_and_fin() {
	check_note_limit(8);
}

#[test]
#[cfg_attr(miri, ignore = "fills a 4096-entry backlog")]
fn ietf_full_note_queue_retains_the_last_request_and_fin() {
	check_note_limit(moqt(23));
}

#[test]
#[cfg_attr(miri, ignore = "fills a 4096-entry backlog")]
fn batched_updates_stop_at_the_last_event_credit() {
	for version in [moqt(23), 8] {
		let mut net = Net::new(2);
		let conn = net.link(0, 1, version, false);
		net.nodes[1].publish("room", "cam", "video");
		net.run();
		net.deaf.insert(0);
		let ask = if version == 8 {
			&b"\x02\x18\x00\x04room\x03cam\x00\x05video\x00\x01\x00\x01\x01\x00\x00"[..]
		} else {
			SUBSCRIBE
		};
		net.inject(1, conn, 100, ask);
		net.run();
		let update = |i| {
			if version == 8 {
				vec![4, i, 1, 0, 0]
			} else {
				vec![2, 4, 10 + i * 2, 1, 0x20, i]
			}
		};
		// Split the first update before the last byte. Only that message fits.
		let first = update(1);
		let (last, prefix) = first.split_last().unwrap();
		net.inject(1, conn, 100, prefix);
		for n in 0..4095 {
			let mut body = if version == 8 {
				leb(100 + n)
			} else {
				leading_ones_varint(100 + 2 * n)
			};
			body.extend_from_slice(&ask[3..]);
			// Ask for an absent track so draining the backlog needs no data streams.
			let pos = body.windows(5).position(|s| s == b"video").unwrap();
			body[pos] = b'x';
			net.inject(1, conn, 104 + 4 * n, &[&[ask[0], body.len() as u8][..], &body].concat());
		}
		let suffix = [update(2), update(3)].concat();
		net.nodes[1].recv(conn, 101, &[&[*last][..], &suffix].concat(), true);
		assert_eq!(net.nodes[1].retained(conn, 101), &(suffix, true), "version {version}");
		net.run();
		assert_eq!(net.nodes[1].retained(conn, 101), &(Vec::new(), true));
		if version != 8 {
			assert_eq!(
				net.unheard
					.iter()
					.filter(|(_, out)| matches!(out, Out::Write { stream: 101, bytes } if bytes[0] == 7))
					.count(),
				3
			);
		}
		for node in &mut net.nodes {
			assert!(node.close());
		}
	}
}

fn check_note_limit(version: u64) {
	let mut net = Net::new(2);
	let conn = net.link(0, 1, version, false);
	net.run();
	net.deaf.insert(0);
	let request = |n| {
		let mut body = if version == 8 {
			leb(n)
		} else {
			leading_ones_varint(10 + 2 * n) // Leave room for the namespace request from setup.
		};
		let kind = if version == 8 {
			body.extend_from_slice(b"\x04room\x03cam\x00\x05video\x00\x01\x00\x04\x00\x00");
			2
		} else {
			body.extend_from_slice(&SUBSCRIBE[3..]);
			3
		};
		[&[kind, body.len() as u8][..], &body].concat()
	};
	const LIMIT: u64 = 4096;
	for n in 0..LIMIT {
		net.inject(1, conn, 100 + 4 * n, &request(n));
	}
	let last = 100 + 4 * LIMIT;
	assert!(net.nodes[1].retained(conn, last - 3).0.is_empty());
	net.inject(1, conn, last, &request(LIMIT));
	net.inject_end(1, conn, last);
	assert_eq!(
		net.nodes[1].retained(conn, last + 1),
		&(request(LIMIT), true),
		"version {version}"
	);
	net.run();
	assert_eq!(net.nodes[1].retained(conn, last + 1), &(Vec::new(), true));
	// No publisher. The host refuses the retained request exactly once.
	let replies = net
		.unheard
		.iter()
		.filter(|(_, out)| matches!(out, Out::Reset { stream, .. } | Out::Write { stream, .. } if *stream == last + 1))
		.count();
	assert_eq!(replies, 1, "version {version}");
	for node in &mut net.nodes {
		assert!(node.close());
	}
}
