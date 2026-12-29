//! One peer that says whatever the test has it say, to a node that others use too.

mod air;

use std::collections::{BTreeMap, BTreeSet};

use air::{Act, Air, CHAT, Cut, DRAFTS, How, Join, Op, Reply, State, VIDEO, few, piece, untimed};

const PROTOCOL_VIOLATION: u64 = 0x3;
const INVALID_REQUEST_ID: u64 = 0x4;
const DUPLICATE_TRACK_ALIAS: u64 = 0x5;

const REQUEST_UPDATE: u8 = 0x02;
const SUBSCRIBE: u8 = 0x03;
const SUBSCRIBE_OK: u8 = 0x04;
const REQUEST_ERROR: u8 = 0x05;
const PUBLISH_NAMESPACE: u8 = 0x06;
const REQUEST_OK: u8 = 0x07;
const PUBLISH_DONE: u8 = 0x0b;
const TRACK_STATUS: u8 = 0x0d;
const FETCH: u8 = 0x16;
const FETCH_OK: u8 = 0x18;

/// A message with a type of one byte. Since draft 23 its length is an integer of any size.
fn message(draft: u64, kind: u8, body: &[u8]) -> Vec<u8> {
	let len = if draft >= 23 {
		assert!(body.len() < 0x80);
		vec![body.len() as u8]
	} else {
		(body.len() as u16).to_be_bytes().to_vec()
	};
	[&[kind], &len[..], body].concat()
}

/// The parameter that holds back all objects, and the one that lets them go. Draft 23 turned it round.
fn paused(draft: u64, is_paused: bool) -> [u8; 2] {
	if draft >= 23 {
		[0x11, is_paused as u8]
	} else {
		[0x10, !is_paused as u8]
	}
}

/// `cam` and `video`.
const TRACK: &[u8] = b"\x01\x03cam\x05video";

fn ask(draft: u64, kind: u8, id: u8, rest: &[u8]) -> Vec<u8> {
	message(draft, kind, &[&[id], TRACK, rest].concat())
}

struct Peer {
	wire: u64,
	draft: u64,
	control: u64,
	/// What came on each stream.
	came: BTreeMap<u64, Vec<u8>>,
	/// The streams that are over, and whether they were given up.
	over: BTreeMap<u64, bool>,
	datagrams: Vec<Vec<u8>>,
}

impl Peer {
	/// Dials a node, or is dialed by it, and has the SETUPs over with.
	fn new(air: &mut Air, node: u64, draft: u64, is_client: bool, is_limited: bool) -> Self {
		let mut peer = Self::dial(air, node, draft, is_client, is_limited);
		peer.write(air, peer.control, &ietf_cases::setup(draft));
		peer.look(air);
		peer
	}

	fn dial(air: &mut Air, node: u64, draft: u64, is_client: bool, is_limited: bool) -> Self {
		let op = Op::Dial {
			node,
			draft,
			is_client: !is_client,
			is_limited,
		};
		let Reply::Number(wire) = air.op(op) else { panic!() };
		let mut peer = Self {
			wire,
			draft,
			control: 0,
			came: BTreeMap::new(),
			over: BTreeMap::new(),
			datagrams: Vec::new(),
		};
		peer.control = peer.open(air, false);
		peer
	}

	fn open(&self, air: &mut Air, is_bidi: bool) -> u64 {
		match air.op(Op::PeerOpens {
			wire: self.wire,
			is_bidi,
		}) {
			Reply::Number(stream) => stream,
			other => panic!("{other:?}"),
		}
	}

	fn send(&self, air: &mut Air, stream: u64, bytes: &[u8], is_fin: bool) {
		air.op(Op::PeerWrites {
			wire: self.wire,
			stream,
			bytes: bytes.to_vec(),
			is_fin,
		});
	}

	fn write(&self, air: &mut Air, stream: u64, bytes: &[u8]) {
		self.send(air, stream, bytes, false);
	}

	fn reset(&self, air: &mut Air, stream: u64) {
		air.op(Op::PeerResets {
			wire: self.wire,
			stream,
		});
	}

	/// How many FETCH or TRACK_STATUS streams the node opened to this peer.
	fn fetches(&self) -> usize {
		self.came
			.values()
			.filter(|bytes| matches!(bytes.first(), Some(&FETCH) | Some(&TRACK_STATUS)))
			.count()
	}

	/// Opens a stream for a request.
	fn ask(&self, air: &mut Air, bytes: &[u8]) -> u64 {
		let stream = self.open(air, true);
		self.write(air, stream, bytes);
		stream
	}

	/// A whole stream with objects.
	fn data(&self, air: &mut Air, bytes: &[u8]) -> u64 {
		let stream = self.open(air, false);
		self.send(air, stream, bytes, true);
		stream
	}

	/// Goes on until nothing moves, and takes what came.
	fn look(&mut self, air: &mut Air) {
		air.run();
		for _ in 0..1000 {
			let Reply::Peer { streams, datagrams } = air.op(Op::PeerGot { wire: self.wire }) else {
				panic!()
			};
			if streams.is_empty() && datagrams.is_empty() {
				return;
			}
			self.datagrams.extend(datagrams);
			for (stream, act) in streams {
				match act {
					Act::Open { .. } => {
						self.came.entry(stream).or_default();
					}
					Act::Write(bytes) => self.came.entry(stream).or_default().extend(bytes),
					Act::Finish => {
						self.over.entry(stream).or_insert(false);
					}
					Act::Reset(_) => {
						self.over.insert(stream, true);
					}
					Act::Stop(_) => {}
				}
			}
			// There is room in the windows again.
			air.run();
		}
		panic!("it never ends");
	}

	/// All messages on a stream, each with its type.
	fn messages(&self, stream: u64) -> Vec<(u8, Vec<u8>)> {
		let mut rest = self.came.get(&stream).map_or(&[][..], Vec::as_slice);
		let mut all = Vec::new();
		while let [kind, body @ ..] = rest {
			let (len, body) = match body {
				[len, body @ ..] if self.draft >= 23 => (*len as usize, body),
				[a, b, body @ ..] => (u16::from_be_bytes([*a, *b]) as usize, body),
				_ => panic!("half a message"),
			};
			let (body, after) = body.split_at(len);
			all.push((*kind, body.to_vec()));
			rest = after;
		}
		assert!(rest.is_empty());
		all
	}

	fn kinds(&self, stream: u64) -> Vec<u8> {
		self.messages(stream).into_iter().map(|it| it.0).collect()
	}

	/// The code of the error that a request got.
	fn refused(&self, stream: u64) -> Option<u8> {
		self.messages(stream)
			.iter()
			.find(|it| it.0 == REQUEST_ERROR)
			.map(|it| it.1[0])
	}

	/// The last stream that the node opened for this message.
	fn asked(&self, kind: u8) -> Option<u64> {
		let mut streams = self.came.iter().rev();
		Some(*streams.find(|it| it.1.first() == Some(&kind))?.0)
	}

	/// The streams with objects of the node, without its control stream.
	fn objects(&self) -> Vec<(u64, Vec<u8>)> {
		let kinds = |bytes: &&Vec<u8>| bytes.first().is_some_and(|it| *it == 5 || (0x10..0x80).contains(it));
		self.came
			.iter()
			.filter(|(stream, bytes)| *stream % 2 == 0 && kinds(bytes) && !matches!(bytes[0], 0x16 | 0x50 | 0x51))
			.map(|(stream, bytes)| (*stream, bytes.clone()))
			.collect()
	}
}

/// A relay with a publisher and a viewer of its own, and a peer.
struct Scene {
	air: Air,
	peer: Peer,
	viewer: (u64, u64),
	next: u64,
}

impl Scene {
	fn new(draft: u64, is_client: bool, is_limited: bool) -> Self {
		let mut air = Air::row(draft, &[How::Draft(23), How::Native]);
		air.make(VIDEO, untimed());
		air.publish();
		air.group(0, &[piece(0, b"zero", None)]);
		let viewer = air.read(2, Join::Oldest, None);
		air.run();
		let peer = Peer::new(&mut air, 1, draft, is_client, is_limited);
		Self {
			air,
			peer,
			viewer,
			next: 1,
		}
	}

	/// Whatever the peer did, others still get what they want, and nothing is left behind.
	fn others_are_fine(mut self) {
		let key = self.next;
		self.air.group(key, &[piece(key, b"more", None)]);
		self.air.run();
		self.air.is_fine();
		let body = self.air.got(self.viewer);
		assert_eq!(body.groups[&key].frames, [piece(key, b"more", None)]);
		self.air.close();
	}
}

/// A SUBSCRIBE for what comes next, with nothing else.
fn subscribe(draft: u64, id: u8) -> Vec<u8> {
	ask(draft, SUBSCRIBE, id, &[&[1, 0x21][..], next_object(draft)].concat())
}

/// The value of the filter that has what comes next.
fn next_object(draft: u64) -> &'static [u8] {
	match draft {
		18 => &[1, 2],
		20 => &[2, 0, 0],
		_ => &[5],
	}
}

/// The bytes of a stream that isn't what any draft lets a peer say close the session, and only that.
#[test]
fn nonsense_closes_the_session() {
	struct Case {
		name: &'static str,
		is_bidi: bool,
		bytes: Vec<u8>,
		is_fin: bool,
		code: u64,
	}
	let case = |name, is_bidi, bytes: &[u8], is_fin, code| Case {
		name,
		is_bidi,
		bytes: bytes.to_vec(),
		is_fin,
		code,
	};
	for draft in few(DRAFTS) {
		let deep = [&[0u8, 33][..], &[1, b'a'].repeat(33), &[1, b'v', 0]].concat();
		let cases = [
			case(
				"a stream of no known type",
				false,
				&[0x3f, 1, 2],
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"another control stream",
				false,
				&ietf_cases::setup(draft),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"a request of no known type",
				true,
				&message(draft, 0x3f, &[]),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"an answer that nobody asked for",
				true,
				&message(draft, REQUEST_OK, &[0]),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"half a message",
				true,
				&subscribe(draft, 0)[..9],
				true,
				PROTOCOL_VIOLATION,
			),
			case("no message", true, &[], true, PROTOCOL_VIOLATION),
			case(
				"a message with more than it has",
				true,
				&ask(draft, SUBSCRIBE, 0, &[0, 7]),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"a message with less than it has",
				true,
				&ask(draft, SUBSCRIBE, 0, &[1, 0x21]),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"a namespace with too many parts",
				true,
				&message(draft, SUBSCRIBE, &deep),
				false,
				PROTOCOL_VIOLATION,
			),
			case(
				"an id of the other side",
				true,
				&subscribe(draft, 1),
				false,
				INVALID_REQUEST_ID,
			),
			case(
				"no parameter",
				true,
				&ask(draft, SUBSCRIBE, 0, &[1, 0x7f, 0]),
				false,
				PROTOCOL_VIOLATION,
			),
		];
		for Case {
			name,
			is_bidi,
			bytes,
			is_fin,
			code,
		} in cases.into_iter().take(if cfg!(miri) { 4 } else { usize::MAX })
		{
			// It is as wrong in one piece as byte by byte.
			for is_slow in few([true, false]) {
				let mut scene = Scene::new(draft, true, false);
				let Scene { air, peer, .. } = &mut scene;
				let stream = peer.open(air, is_bidi);
				let last = bytes.len().saturating_sub(1);
				if is_slow {
					for (at, byte) in bytes.iter().enumerate() {
						peer.send(air, stream, &[*byte], is_fin && at == last);
					}
				} else {
					peer.send(air, stream, &bytes, is_fin);
				}
				if bytes.is_empty() {
					peer.send(air, stream, &[], true);
				}
				peer.look(air);
				assert_eq!(air.code(peer.wire), Some(code), "draft {draft}: {name}");
				scene.others_are_fine();
			}
		}
	}
}

#[test]
fn a_datagram_that_is_none_closes_the_session() {
	for draft in few(DRAFTS) {
		for bytes in few([&[0x22, 1, 1, 0, 9][..], &[], &[0x10], &[0x00, 1], &[0x3f, 0, 0, 0]]) {
			let mut scene = Scene::new(draft, true, false);
			let wire = scene.peer.wire;
			scene.air.op(Op::PeerSends {
				wire,
				bytes: bytes.to_vec(),
			});
			scene.peer.look(&mut scene.air);
			assert_eq!(
				scene.air.code(wire),
				Some(PROTOCOL_VIOLATION),
				"draft {draft}: {bytes:?}"
			);
			scene.others_are_fine();
		}
	}
}

/// What is wrong with one request costs that, and the session goes on.
#[test]
fn a_request_fails_alone() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		let cases = [
			(
				"a namespace that isn't there",
				message(draft, SUBSCRIBE, b"\x00\x01\x02no\x05video\x00"),
				0x10,
			),
			(
				"a status of that",
				message(draft, TRACK_STATUS, b"\x02\x01\x02no\x05video\x00"),
				0x10,
			),
			// PUBLISH: we ask for what we want.
			("a track that it wants to send", ask(draft, PUBLISH, 4, &[9, 0]), 0x3),
		];
		for (name, bytes, code) in cases {
			let stream = peer.ask(air, &bytes);
			peer.look(air);
			assert_eq!(peer.refused(stream), Some(code), "draft {draft}: {name}");
		}
		let stream = peer.ask(air, &subscribe(draft, 6));
		peer.look(air);
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK], "draft {draft}");
		assert_eq!(air.code(peer.wire), None);
		scene.others_are_fine();
	}
}

/// An id is only good for one request at a time.
#[test]
fn an_id_is_taken_once() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		peer.ask(air, &subscribe(draft, 0));
		peer.look(air);
		assert_eq!(air.code(peer.wire), None);
		peer.ask(air, &subscribe(draft, 0));
		peer.look(air);
		assert_eq!(air.code(peer.wire), Some(INVALID_REQUEST_ID), "draft {draft}");
		scene.others_are_fine();
	}
}

/// The groups that come to a peer, live and from before, while it changes its mind.
#[test]
fn a_subscription_goes_through_its_life() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, next, .. } = &mut scene;
		let [pause, is_paused] = paused(draft, true);
		// Paused, and only what comes next.
		let hold = [&[2, pause, is_paused, 0x21 - pause][..], next_object(draft)].concat();
		let stream = peer.ask(air, &ask(draft, SUBSCRIBE, 0, &hold));
		peer.look(air);
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK], "draft {draft}");
		air.group(1, &[piece(1, b"one", None)]);
		peer.look(air);
		assert!(peer.objects().is_empty(), "draft {draft}: it is paused");
		let [pause, is_paused] = paused(draft, false);
		peer.write(air, stream, &message(draft, REQUEST_UPDATE, &[2, 1, pause, is_paused]));
		peer.look(air);
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK, REQUEST_OK], "draft {draft}");
		air.group(2, &[piece(2, b"two", None)]);
		peer.look(air);
		let has = |peer: &Peer, payload: &[u8]| {
			let found = |it: &(u64, Vec<u8>)| it.1.windows(payload.len()).any(|it| it == payload);
			peer.objects().iter().filter(|it| found(it)).count()
		};
		assert_eq!(
			(has(peer, b"one"), has(peer, b"two")),
			(0, 1),
			"draft {draft}: {:?}",
			peer.objects()
		);
		// It resets the request, and hears no more of it.
		air.op(Op::PeerResets {
			wire: peer.wire,
			stream,
		});
		peer.look(air);
		air.group(3, &[piece(3, b"three", None)]);
		peer.look(air);
		assert_eq!(has(peer, b"three"), 0);
		assert_eq!(air.code(peer.wire), None);
		*next = 4;
		scene.others_are_fine();
	}
}

/// No peer has us remember any number of updates.
#[test]
fn updates_have_a_limit() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		let mut bytes = subscribe(draft, 0);
		for at in 1..=17 {
			bytes.extend(message(draft, REQUEST_UPDATE, &[at * 2, 1, 0x20, at]));
		}
		peer.ask(air, &bytes);
		peer.look(air);
		assert_eq!(air.code(peer.wire), Some(PROTOCOL_VIOLATION), "draft {draft}");
		scene.others_are_fine();
	}
}

/// The AUTHORIZATION TOKEN parameter with a value of type 0, as the first one of a message.
fn token(value: &[u8]) -> Vec<u8> {
	[&[3, value.len() as u8 + 2, 3, 0], value].concat()
}

/// A peer that sees nothing gets in with a good token, and with no other.
#[test]
fn a_token_opens_the_door() {
	for draft in few(DRAFTS) {
		for kind in [SUBSCRIBE, TRACK_STATUS] {
			let mut scene = Scene::new(draft, true, true);
			let Scene { air, peer, .. } = &mut scene;
			let bare = peer.ask(air, &ask(draft, kind, 0, &[0]));
			let bad = peer.ask(air, &ask(draft, kind, 2, &[&[1][..], &token(b"bad")].concat()));
			peer.look(air);
			for stream in [bare, bad] {
				assert!(
					matches!(peer.refused(stream), Some(0x1 | 0x10)),
					"draft {draft}: {:?}",
					peer.messages(stream)
				);
			}
			let good = peer.ask(air, &ask(draft, kind, 4, &[&[1][..], &token(b"good")].concat()));
			// It goes for the whole session from now on.
			let after = peer.ask(air, &ask(draft, kind, 6, &[0]));
			peer.look(air);
			assert_eq!(peer.refused(good), None, "draft {draft}");
			assert_eq!(peer.refused(after), None, "draft {draft}");
			assert_eq!(air.code(peer.wire), None);
			scene.others_are_fine();
		}
	}
}

/// However many bad tokens there were, a good one is still looked at.
#[test]
fn many_bad_tokens_keep_no_good_one_out() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, true);
		let Scene { air, peer, .. } = &mut scene;
		let bad: Vec<u64> = (0..40u8)
			.map(|at| peer.ask(air, &ask(draft, SUBSCRIBE, at * 2, &[&[1][..], &token(&[at])].concat())))
			.collect();
		let good = peer.ask(air, &ask(draft, SUBSCRIBE, 80, &[&[1][..], &token(b"good")].concat()));
		peer.look(air);
		assert!(peer.refused(bad[0]).is_some(), "draft {draft}");
		assert_eq!(peer.refused(good), None, "draft {draft}");
		assert_eq!(air.code(peer.wire), None);
		scene.others_are_fine();
	}
}

/// A peer that has the track, and a relay whose reader wants it.
struct Source {
	air: Air,
	peer: Peer,
	reader: (u64, u64),
	stream: u64,
}

impl Source {
	/// The answer has these parameters, and says these properties of the track.
	fn new(draft: u64, is_client: bool, params: &[u8], properties: &[u8]) -> Self {
		let mut air = Air::empty(draft);
		air.node(true);
		air.node(false);
		air.connect(1, 0, How::Native);
		let mut peer = Peer::new(&mut air, 0, draft, is_client, false);
		// PUBLISH_NAMESPACE for `cam`.
		let id = if is_client { 0 } else { 1 };
		peer.ask(
			&mut air,
			&message(draft, PUBLISH_NAMESPACE, &[id, 1, 3, b'c', b'a', b'm', 0]),
		);
		peer.look(&mut air);
		let reader = air.read(1, Join::Latest, None);
		peer.look(&mut air);
		let stream = peer.asked(SUBSCRIBE).expect("nobody asked");
		peer.write(
			&mut air,
			stream,
			&message(draft, SUBSCRIBE_OK, &[&[9][..], params, properties].concat()),
		);
		peer.look(&mut air);
		Self {
			air,
			peer,
			reader,
			stream,
		}
	}

	fn data(&mut self, bytes: &[u8]) -> u64 {
		let stream = self.peer.data(&mut self.air, bytes);
		self.peer.look(&mut self.air);
		stream
	}

	fn body(&mut self) -> air::Body {
		self.air.run();
		self.air.got(self.reader)
	}

	fn is_open(&mut self) -> bool {
		self.air.code(self.peer.wire).is_none()
	}
}

/// Objects of one group with ids that aren't one after another. That says nothing to a reader, which gets frames in order.
#[test]
fn ids_may_have_gaps() {
	for draft in few(DRAFTS) {
		for is_client in [false, true] {
			let mut it = Source::new(draft, is_client, &[0], &[]);
			// Each object: how many ids it skips, its length and its payload. The header says that the first one is there.
			it.data(&[0x70, 9, 4, 0, 1, b'a', 5, 1, b'b', 0, 1, b'c', 3, 0, 3]);
			// The second one says by its properties that ids are missing.
			it.data(&[0x71, 9, 5, 0, 0, 1, b'd', 2, 2, 0x3e, 2, 1, b'e', 0, 0, 0, 3]);
			let body = it.body();
			assert_eq!(body.keys(), [4, 5], "draft {draft}");
			let payloads = |key: u64| {
				body.groups[&key]
					.frames
					.iter()
					.map(|it| it.payload.clone())
					.collect::<Vec<_>>()
			};
			assert_eq!(payloads(4), [b"a", b"b", b"c"], "draft {draft}");
			assert_eq!(payloads(5), [b"d", b"e"], "draft {draft}");
			for group in body.groups.values() {
				assert_eq!(group.state, Some(State::Complete { end_ts: None }), "draft {draft}");
			}
			assert!(it.is_open());
			it.air.close();
		}
	}
}

/// A group that can't be read costs that group, or its track, or the session, as the drafts say.
#[test]
fn bad_groups_cost_what_they_have_to() {
	for draft in few(DRAFTS) {
		// Without its start nobody can use it.
		let mut it = Source::new(draft, true, &[0], &[]);
		it.data(&[0x30, 9, 4, 7, 1, b'a']);
		it.data(&[0x70, 9, 5, 0, 1, b'b']);
		assert_eq!(it.body().keys(), [5], "draft {draft}");
		assert!(it.is_open());
		it.air.close();

		// Another subgroup than the first.
		let mut it = Source::new(draft, true, &[0], &[]);
		it.data(&[0x74, 9, 4, 1, 0, 1, b'a']);
		it.data(&[0x70, 9, 5, 0, 1, b'b']);
		assert_eq!(it.body().keys(), [5], "draft {draft}");
		assert!(it.is_open());
		it.air.close();

		// No draft has a status 1 any more.
		for status in [1, 2, 9] {
			let mut it = Source::new(draft, true, &[0], &[]);
			it.data(&[0x70, 9, 4, 0, 0, status]);
			assert_eq!(
				it.air.code(it.peer.wire),
				Some(PROTOCOL_VIOLATION),
				"draft {draft}, status {status}"
			);
			it.air.close();
		}

		// It ends in the middle of an object.
		let mut it = Source::new(draft, true, &[0], &[]);
		it.data(&[0x70, 9, 4, 0, 5, b'a']);
		assert_eq!(it.air.code(it.peer.wire), Some(PROTOCOL_VIOLATION), "draft {draft}");
		it.air.close();
	}
}

/// Streams of a subscription may come before its answer, and those that nobody asked for go nowhere.
#[test]
fn a_stream_may_be_early() {
	for draft in few(DRAFTS) {
		let mut air = Air::empty(draft);
		air.node(true);
		air.node(false);
		air.connect(1, 0, How::Native);
		let mut peer = Peer::new(&mut air, 0, draft, true, false);
		peer.ask(
			&mut air,
			&message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]),
		);
		peer.look(&mut air);
		peer.data(&mut air, &[0x70, 9, 3, 0, 1, b'x']);
		let reader = air.read(1, Join::Latest, None);
		peer.look(&mut air);
		let stream = peer.asked(SUBSCRIBE).unwrap();
		peer.data(&mut air, &[0x70, 9, 4, 0, 1, b'a']);
		peer.data(&mut air, &[0x70, 8, 4, 0, 1, b'y']);
		peer.look(&mut air);
		assert!(air.got(reader).groups.is_empty());
		peer.write(&mut air, stream, &message(draft, SUBSCRIBE_OK, &[9, 0]));
		peer.look(&mut air);
		let body = air.got(reader);
		assert_eq!(body.keys(), [4], "draft {draft}");
		assert_eq!(body.groups[&4].frames[0].payload, b"a");
		assert_eq!(air.code(peer.wire), None);
		air.close();
	}
}

/// The peer ends a subscription before its streams are all here. The track ends after these.
#[test]
fn an_end_waits_for_the_streams() {
	for draft in few(DRAFTS) {
		let mut it = Source::new(draft, true, &[0], &[]);
		let slow = it.peer.open(&mut it.air, false);
		it.peer.write(&mut it.air, slow, &[0x70, 9, 0, 0, 1, b'a']);
		// TRACK_ENDED, after two streams.
		it.peer
			.write(&mut it.air, it.stream, &message(draft, PUBLISH_DONE, &[2, 2, 0]));
		assert!(!it.body().is_finished, "draft {draft}");
		it.peer.send(&mut it.air, slow, &[0, 1, b'b'], true);
		assert!(!it.body().is_finished, "draft {draft}");
		it.data(&[0x70, 9, 1, 0, 1, b'c']);
		let body = it.body();
		assert!(body.is_finished, "draft {draft}: {body:?}");
		assert_eq!(body.keys(), [0, 1]);
		assert_eq!(body.groups[&0].frames.len(), 2);
		it.air.close();
	}
}

/// Two tracks can't share an alias.
#[test]
fn an_alias_is_taken_once() {
	for draft in few(DRAFTS) {
		let mut it = Source::new(draft, true, &[0], &[]);
		let op = Op::Listen {
			node: 1,
			reader: 77,
			path: air::PATH.into(),
			name: CHAT.into(),
		};
		it.air.does(op);
		it.peer.look(&mut it.air);
		let stream = it.peer.asked(SUBSCRIBE).unwrap();
		assert_ne!(stream, it.stream);
		it.peer
			.write(&mut it.air, stream, &message(draft, SUBSCRIBE_OK, &[9, 0]));
		it.peer.look(&mut it.air);
		assert_eq!(it.air.code(it.peer.wire), Some(DUPLICATE_TRACK_ALIAS), "draft {draft}");
		it.air.close();
	}
}

/// The session is gone in the middle of everything. All that it had goes first, and then what the routes know of it.
#[test]
fn a_cut_ends_all_that_the_peer_had() {
	for draft in few(DRAFTS) {
		let mut it = Source::new(draft, true, &[0], &[]);
		let slow = it.peer.open(&mut it.air, false);
		it.peer.write(&mut it.air, slow, &[0x70, 9, 4, 0, 9, b'a']);
		it.peer.look(&mut it.air);
		assert!(it.air.has(1));
		it.air.op(Op::Cut { wire: it.peer.wire });
		it.air.run();
		let body = it.body();
		assert!(!body.is_finished, "draft {draft}: nobody said that it ended");
		assert!(!it.air.has(1), "draft {draft}");
		it.air.close();

		// The other way round: the peer had a subscription, a fetch and a status.
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		for (id, kind) in [0u64, 1, 2, 3, 4, 6].into_iter().enumerate() {
			let bytes = ietf_cases::request(kind as u8, id as u64 * 2, draft);
			peer.ask(air, &bytes);
			if id % 2 == 1 {
				air.run();
			}
		}
		air.op(Op::Cut { wire: peer.wire });
		scene.others_are_fine();
	}
}

/// Bytes that were good before some of them changed. Whatever becomes of the session, the node goes on, and nothing leaks.
#[test]
fn noise_does_no_harm() {
	let rounds = if cfg!(miri) { 4 } else { 400 };
	let mut codes = BTreeSet::new();
	for round in 0..rounds {
		let mut dice = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(round + 1) | 1;
		let mut roll = move |sides: u64| {
			dice ^= dice << 13;
			dice ^= dice >> 7;
			dice ^= dice << 17;
			(dice >> 11) % sides
		};
		let draft = [18, 20, 22, 23][roll(4) as usize];
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		if roll(2) == 0 {
			air.does(Op::List {
				wire: peer.wire,
				list: 0,
				path: air::PATH.into(),
			});
		}
		let mut streams = vec![peer.control];
		for at in 0..12 {
			let is_data = roll(4) == 0;
			let stream = if roll(24) == 0 {
				streams[roll(streams.len() as u64) as usize]
			} else {
				peer.open(air, !is_data)
			};
			streams.push(stream);
			let mut bytes = match roll(2) {
				0 if is_data => vec![0x70, 9, 4, 0, 1, b'a', 0, 0, 3],
				_ if is_data => vec![5, 0, 0x1c, 0, 0, 0x80, 1, b'x', 0x80, 0x8c, 1, 1],
				_ => ietf_cases::request(roll(9) as u8, at * 2, draft),
			};
			for _ in 0..roll(9).saturating_sub(6) {
				let at = roll(bytes.len() as u64) as usize;
				bytes[at] = roll(256) as u8;
			}
			let len = if roll(16) == 0 {
				roll(bytes.len() as u64) as usize
			} else {
				bytes.len()
			};
			peer.send(air, stream, &bytes[..len], roll(16) == 0);
			if roll(30) == 0 {
				let bytes = (0..roll(20)).map(|_| roll(256) as u8).collect();
				air.op(Op::PeerSends { wire: peer.wire, bytes });
			}
			if roll(3) == 0 {
				peer.look(air);
			}
		}
		peer.look(air);
		codes.insert(air.code(peer.wire));
		scene.others_are_fine();
	}
	if rounds > 100 {
		// It got further than the first few bytes in some of them.
		assert!(
			codes.contains(&None) && codes.contains(&Some(PROTOCOL_VIOLATION)),
			"{codes:?}"
		);
	}
}

/// Datagrams of a track, for a peer that asked for them.
#[test]
fn a_peer_gets_datagrams() {
	for draft in few(DRAFTS) {
		let mut air = Air::row(draft, &[How::Native]);
		air.make(CHAT, untimed());
		air.publish();
		let mut peer = Peer::new(&mut air, 1, draft, true, false);
		let name = [&[0u8, 1, 3][..], b"cam", &[CHAT.len() as u8], CHAT.as_bytes(), &[0]].concat();
		let stream = peer.ask(&mut air, &message(draft, SUBSCRIBE, &name));
		peer.look(&mut air);
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK], "draft {draft}");
		air.send(piece(5, b"hello", None));
		peer.look(&mut air);
		assert_eq!(peer.datagrams.len(), 1, "draft {draft}");
		assert!(peer.datagrams[0].ends_with(b"hello"));
		air.close();
	}
}

/// A FETCH for more than there is, and one for a track with nothing yet, get an answer all the same.
#[test]
fn a_fetch_is_answered() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, next, .. } = &mut scene;
		air.group(1, &[piece(1, b"one", None), piece(1, b"uno", None)]);
		*next = 2;
		peer.look(air);
		let bytes = ietf_cases::request(3, 0, draft);
		assert_eq!(bytes[0], FETCH);
		let stream = peer.ask(air, &bytes);
		peer.look(air);
		assert_eq!(peer.refused(stream), None, "draft {draft}");
		let objects = peer.objects();
		assert_eq!(objects.len(), 1, "draft {draft}");
		for payload in [&b"zero"[..], b"one", b"uno"] {
			assert!(
				objects[0].1.windows(payload.len()).any(|it| it == payload),
				"draft {draft}"
			);
		}
		assert_eq!(peer.over.get(&objects[0].0), Some(&false), "draft {draft}");
		scene.others_are_fine();
	}
}

/// A peer may publish before it has our SETUP, and even before its own is all here.
#[test]
fn a_namespace_may_come_first() {
	for draft in few(DRAFTS) {
		for is_setup_first in [true, false] {
			let mut air = Air::empty(draft);
			air.node(true);
			let mut peer = Peer::dial(&mut air, 0, draft, true, false);
			let setup = ietf_cases::setup(draft);
			let (now, later) = setup.split_at(if is_setup_first { setup.len() } else { 2 });
			peer.write(&mut air, peer.control, now);
			let stream = peer.ask(
				&mut air,
				&message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]),
			);
			peer.write(&mut air, peer.control, later);
			peer.look(&mut air);
			assert_eq!(peer.kinds(stream), [REQUEST_OK], "draft {draft}");
			assert!(air.has(0), "draft {draft}");
			air.close();
		}
	}
}

/// The answer to a FETCH says how far it goes, in the words of its draft.
#[test]
fn a_fetch_says_where_it_ends() {
	const WHOLE: [u8; 9] = [0xff, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, next, .. } = &mut scene;
		air.group(1, &[piece(1, b"one", None), piece(1, b"uno", None)]);
		air.open(2);
		air.write(2, piece(2, b"two", None));
		air.write(2, piece(2, b"dos", None));
		*next = 3;
		peer.look(air);

		// The groups 0 and 1.
		let bytes = match draft {
			18 => message(draft, FETCH, &[&[0, 1][..], TRACK, &[0, 0, 1, 0, 0]].concat()),
			// The 3 is a length in draft 20, and since then the type for whole groups.
			_ => ask(draft, FETCH, 0, &[1, 0x21, 3, 0, 0, 1]),
		};
		let stream = peer.ask(air, &bytes);
		peer.look(air);
		let (kind, body) = peer.messages(stream).remove(0);
		if draft >= 23 {
			// It doesn't have the newest object, so it has nothing to say.
			assert_eq!((kind, body[0]), (REQUEST_OK, 0), "draft {draft}");
		} else {
			assert_eq!((kind, &body[..2]), (FETCH_OK, &[0, 1][..]), "draft {draft}");
			let end = if draft == 18 { &[0][..] } else { &WHOLE[..] };
			assert_eq!(&body[2..2 + end.len()], end, "draft {draft}");
		}

		// All that there is, which is only a part of the last group.
		let bytes = match draft {
			18 => message(draft, FETCH, &[&[2, 1][..], TRACK, &[0, 0, 2, 2, 0]].concat()),
			_ => ask(draft, FETCH, 2, &[0]),
		};
		let stream = peer.ask(air, &bytes);
		peer.look(air);
		let (kind, body) = peer.messages(stream).remove(0);
		match draft {
			18 => assert_eq!((kind, &body[..3]), (FETCH_OK, &[0, 2, 2][..])),
			20 | 22 => assert_eq!((kind, &body[..3]), (FETCH_OK, &[0, 2, 1][..]), "draft {draft}"),
			_ => assert_eq!((kind, &body[..4]), (REQUEST_OK, &[1, 9, 2, 1][..])),
		}
		air.end(2, air::Finish::Whole { end_ts: None });
		scene.others_are_fine();
	}
}

/// Drafts 20 and 22 name the last object in a FETCH_OK, be that the last of its group or only the newest there is. So the
/// node asks for the newest one first, and calls a group whole only if it knows of a later one, or is told so.
#[test]
fn a_vague_end_makes_no_whole_group() {
	const WHOLE: &[u8] = &[0xff, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
	for draft in [20, 22] {
		// The newest object by the TRACK_STATUS, if that gets an answer, and the last one by the FETCH_OK.
		for (newest, last, is_whole) in [
			(Some([9, 0]), &[0u8][..], true),
			(Some([2, 0]), &[0], false),
			(None, &[0], false),
			(None, WHOLE, true),
		] {
			let mut air = Air::empty(draft);
			air.node(true);
			let mut peer = Peer::new(&mut air, 0, draft, true, false);
			peer.ask(
				&mut air,
				&message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]),
			);
			peer.look(&mut air);
			// Somebody else wants the groups 0 to 2, and is told by draft 23 how each of them ends.
			let mut other = Peer::new(&mut air, 0, 23, true, false);
			other.ask(&mut air, &ask(23, FETCH, 0, &[1, 0x21, 3, 0, 0, 2]));
			peer.look(&mut air);
			assert_eq!(peer.asked(FETCH), None, "draft {draft}");
			let status = peer.asked(TRACK_STATUS).expect("it asked for nothing");
			let answer = match newest {
				Some([group, object]) => message(draft, REQUEST_OK, &[1, 9, group, object]),
				None => message(draft, REQUEST_ERROR, &[0x3, 0, 0]),
			};
			peer.write(&mut air, status, &answer);
			peer.look(&mut air);
			let fetch = peer.asked(FETCH).expect("it gave up");
			let id = peer.messages(fetch)[0].1[0];
			peer.write(
				&mut air,
				fetch,
				&message(draft, FETCH_OK, &[&[0, 2][..], last, &[0]].concat()),
			);
			let groups = [
				&[5, id, 0x1c, 0, 0, 0x80, 1, b'a'][..],
				b"\x0c\0\0\x01b",
				b"\x0c\0\0\x01c",
			];
			peer.data(&mut air, &groups.concat());
			peer.look(&mut air);
			other.look(&mut air);
			let [(_, got)] = &other.objects()[..] else {
				panic!("draft {draft}: {:x?}", other.came)
			};
			let whole = |payload: u8| got.windows(4).any(|it| it == [1, payload, 0x80, 0x80]);
			assert!(whole(b'a') && whole(b'b'), "draft {draft}: {got:x?}");
			assert_eq!(whole(b'c'), is_whole, "draft {draft}: {got:x?}");
			assert_eq!(air.code(peer.wire), None, "draft {draft}");
			air.close();
		}
	}
}

/// Whether some of the bytes are these.
fn has(bytes: &[u8], part: &[u8]) -> bool {
	bytes.windows(part.len()).any(|it| it == part)
}

/// Drafts up to 22 name the last object in a FETCH_OK, and draft 23 the newest one if a FETCH gets to that. Either way there is
/// no more, however far the FETCH would go.
#[test]
fn a_fetch_past_the_newest_group_leaves_that_open() {
	let mut air = Air::empty(23);
	air.node(true);
	let mut peer = Peer::new(&mut air, 0, 23, true, false);
	peer.ask(&mut air, &message(23, PUBLISH_NAMESPACE, b"\x00\x01\x03cam\x00"));
	peer.look(&mut air);
	let mut other = Peer::new(&mut air, 0, 23, true, false);
	other.ask(&mut air, &ask(23, FETCH, 0, &[1, 0x21, 3, 0, 0, 99]));
	peer.look(&mut air);
	let fetch = peer.asked(FETCH).expect("it asked for nothing");
	let id = peer.messages(fetch)[0].1[0];
	peer.write(&mut air, fetch, &message(23, REQUEST_OK, &[1, 9, 1, 0]));
	peer.data(
		&mut air,
		&[&[5, id, 0x1c, 0, 0, 0x80, 1, b'a'][..], b"\x0c\0\0\x01b"].concat(),
	);
	peer.look(&mut air);
	other.look(&mut air);
	let [(_, got)] = &other.objects()[..] else {
		panic!("{:x?}", other.came)
	};
	// The one has its end, and all from the other one on is unknown.
	assert!(has(got, &[1, b'a', 0x80, 0x80]), "{got:x?}");
	assert!(has(got, &[1, b'b', 0x81, 0x0c]), "{got:x?}");
	assert_eq!(air.code(peer.wire), None);
	air.close();
}

/// A stream count of 0 is what a peer says that doesn't count.
#[test]
fn an_end_without_a_count_waits() {
	for draft in few(DRAFTS) {
		let mut it = Source::new(draft, true, &[0], &[]);
		it.peer
			.write(&mut it.air, it.stream, &message(draft, PUBLISH_DONE, &[2, 0, 0]));
		assert!(!it.body().is_finished, "draft {draft}");
		it.data(&[0x70, 9, 0, 0, 1, b'a']);
		it.data(&[0x70, 9, 1, 0, 1, b'b']);
		let body = it.body();
		assert_eq!((body.keys(), body.is_finished), (vec![0, 1], false), "draft {draft}");
		it.air.does(Op::Advance(5000));
		assert!(it.body().is_finished, "draft {draft}");
		it.air.close();
	}
}

/// If nothing else comes for a while, the head of a track that ended was all of its last group.
#[test]
fn a_head_without_a_tail_is_whole() {
	for draft in [20, 22, 23] {
		let mut it = Source::new(draft, true, &[1, 9, 5, 0], &[]);
		let id = it.peer.messages(it.stream)[0].1[0];
		it.data(&[5, id, 0x1c, 5, 0, 0x80, 1, b'a']);
		it.peer
			.write(&mut it.air, it.stream, &message(draft, PUBLISH_DONE, &[2, 0, 0]));
		it.peer.look(&mut it.air);
		assert_eq!(it.body().groups[&5].state, None, "draft {draft}");
		it.air.does(Op::Advance(5000));
		let body = it.body();
		assert_eq!(
			body.groups[&5].state,
			Some(State::Complete { end_ts: None }),
			"draft {draft}"
		);
		assert!(body.is_finished, "draft {draft}");
		it.air.close();
	}
}

/// What comes after a hole isn't the next frame of its group.
#[test]
fn a_hole_in_a_head_ends_the_group() {
	for draft in [20, 22, 23] {
		// The newest object is the fifth of group 5.
		let mut it = Source::new(draft, true, &[1, 9, 5, 5], &[]);
		let id = it.peer.messages(it.stream)[0].1[0];
		// Two objects, and then the end of an unknown range up to the fourth.
		let mut head = vec![5, id, 0x1c, 5, 0, 0x80, 1, b'a', 0, 1, b'b', 0x82, 0x0c];
		head.extend(if draft == 23 { [0, 2] } else { [5, 4] });
		head.extend([0, 1, b'c']);
		it.data(&head);
		it.data(&[0x70, 9, 6, 0, 1, b'd']);
		let body = it.body();
		let group = &body.groups[&5];
		assert_eq!(group.frames.len(), 2, "draft {draft}: {group:?}");
		assert!(matches!(group.state, Some(State::Incomplete(_))), "draft {draft}");
		assert_eq!(body.groups[&6].frames.len(), 1, "draft {draft}");
		assert!(it.is_open());
		it.air.close();
	}
}

/// A subscription for some groups is over after these. Only draft 18 has a word for that which isn't an error for others.
#[test]
fn a_subscription_with_an_end_ends_well() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, next, .. } = &mut scene;
		let range: &[u8] = if draft == 18 {
			&[1, 0x21, 4, 4, 0, 0, 1]
		} else {
			&[1, 0x21, 3, 0, 0, 1]
		};
		let stream = peer.ask(air, &ask(draft, SUBSCRIBE, 0, range));
		peer.look(air);
		for key in 1..3 {
			air.group(key, &[piece(key, b"more", None)]);
			peer.look(air);
		}
		*next = 3;
		assert_eq!(peer.kinds(stream), [SUBSCRIBE_OK, PUBLISH_DONE], "draft {draft}");
		let status = if draft == 18 { 0x3 } else { 0x2 };
		assert_eq!(peer.messages(stream)[1].1[..2], [status, 2], "draft {draft}");
		scene.others_are_fine();
	}
}

/// One group has only one order.
#[test]
fn a_fetch_of_one_group_has_any_order() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, next, .. } = &mut scene;
		air.group(1, &[piece(1, b"one", None)]);
		*next = 2;
		peer.look(air);
		for (last, code) in [(0, None), (1, Some(0x3))] {
			let id = last * 2;
			let bytes = match draft {
				18 => message(
					draft,
					FETCH,
					&[&[id, 1][..], TRACK, &[0, 0, last, 0, 1, 0x22, 2]].concat(),
				),
				_ => ask(draft, FETCH, id, &[2, 0x21, 3, 0, 0, last, 1, 2]),
			};
			let stream = peer.ask(air, &bytes);
			peer.look(air);
			assert_eq!(peer.refused(stream), code, "draft {draft}, up to {last}");
		}
		scene.others_are_fine();
	}
}

const NAMESPACE: u8 = 0x08;
const NAMESPACE_DONE: u8 = 0x0e;
const SUBSCRIBE_NAMESPACE: u8 = 0x50;

/// A peer that looks elsewhere hears that all from before is gone, or it would wait for that for good.
#[test]
fn another_prefix_ends_the_first() {
	for draft in few(DRAFTS) {
		let mut scene = Scene::new(draft, true, false);
		let Scene { air, peer, .. } = &mut scene;
		let stream = peer.ask(air, &message(draft, SUBSCRIBE_NAMESPACE, &[0, 0, 0]));
		peer.look(air);
		assert_eq!(peer.kinds(stream), [REQUEST_OK, NAMESPACE], "draft {draft}");
		peer.write(air, stream, &message(draft, REQUEST_UPDATE, &[2, 1, 0x34, 1, 1, b'x']));
		peer.look(air);
		assert_eq!(
			peer.kinds(stream),
			[REQUEST_OK, NAMESPACE, NAMESPACE_DONE, REQUEST_OK],
			"draft {draft}"
		);
		scene.others_are_fine();
	}
}

/// The peer says once that it has a namespace. If ours is gone later, there is still the peer's.
#[test]
fn a_namespace_of_the_peer_outlives_ours() {
	for draft in few(DRAFTS) {
		let mut air = Air::row(draft, &[How::Native, How::Native]);
		air.make(VIDEO, untimed());
		air.publish();
		air.run();
		let mut peer = Peer::new(&mut air, 1, draft, true, false);
		let stream = peer.asked(SUBSCRIBE_NAMESPACE).expect("nobody searched");
		let found = [
			message(draft, REQUEST_OK, &[0]),
			message(
				draft,
				NAMESPACE,
				if draft == 23 {
					b"\x01\x03cam\x00"
				} else {
					b"\x01\x03cam"
				},
			),
		];
		peer.write(&mut air, stream, &found.concat());
		peer.look(&mut air);
		air.unpublish();
		peer.look(&mut air);
		assert!(air.has(2), "draft {draft}");
		// The table passes on no two changes of a path at once.
		air.does(Op::Advance(1000));
		peer.write(&mut air, stream, &message(draft, NAMESPACE_DONE, b"\x01\x03cam"));
		peer.look(&mut air);
		air.does(Op::Advance(1000));
		peer.look(&mut air);
		assert!(!air.has(2), "draft {draft}");
		assert_eq!(air.code(peer.wire), None, "draft {draft}");
		air.close();
	}
}

const PUBLISH_SKIPPED: u8 = 0x0f;
const PUBLISH: u8 = 0x1d;
const PUBLISH_OK: u8 = 0x1e;
const SUBSCRIBE_TRACKS: u8 = 0x51;

/// A relay that lists the tracks of a peer, and another node behind it.
struct Lister {
	air: Air,
	peer: Peer,
	/// Of the SUBSCRIBE_TRACKS.
	stream: u64,
}

impl Lister {
	fn new(draft: u64) -> Self {
		Self::with(draft, false)
	}

	/// A peer that `is_limited` may publish `cam` only by a token.
	fn with(draft: u64, is_limited: bool) -> Self {
		let mut air = Air::empty(draft);
		air.node(true);
		air.node(false);
		air.connect(1, 0, How::Native);
		let mut peer = Peer::new(&mut air, 0, draft, true, is_limited);
		peer.ask(&mut air, &message(draft, PUBLISH_NAMESPACE, b"\x00\x01\x03cam\x00"));
		peer.look(&mut air);
		let mut it = Self { air, peer, stream: 0 };
		it.list(0, "cam");
		it.stream = it.peer.asked(SUBSCRIBE_TRACKS).expect("it didn't ask");
		let still = paused(draft, true);
		assert_eq!(
			it.peer.messages(it.stream)[0].1[1..],
			[&b"\x01\x03cam\x01"[..], &still].concat()
		);
		it.peer.write(&mut it.air, it.stream, &message(draft, REQUEST_OK, &[0]));
		it.look();
		it
	}

	fn look(&mut self) {
		self.peer.look(&mut self.air);
	}

	fn list(&mut self, list: u64, path: &str) {
		self.air.does(Op::List {
			wire: self.peer.wire,
			list,
			path: path.into(),
		});
		self.look();
	}

	fn listed(&mut self, list: u64) -> Option<Vec<String>> {
		match self.air.op(Op::Listed {
			wire: self.peer.wire,
			list,
		}) {
			Reply::Listed(names) => names,
			other => panic!("{other:?}"),
		}
	}

	fn says(&mut self, stream: u64, kind: u8, body: &[u8]) {
		let bytes = message(self.peer.draft, kind, body);
		self.peer.write(&mut self.air, stream, &bytes);
		self.look();
	}

	/// Offers `cam/video` by the alias 9.
	fn offer(&mut self, id: u8) -> u64 {
		self.offer_with(id, &[])
	}

	/// The same with these tokens.
	fn offer_with(&mut self, id: u8, tokens: &[&[u8]]) -> u64 {
		let mut params = vec![9, tokens.len() as u8 + 1];
		for (at, value) in tokens.iter().enumerate() {
			// A parameter's type is how far it is from the one before.
			let mut token = token(value);
			token[0] = if at == 0 { 3 } else { 0 };
			params.extend(token);
		}
		let mut still = paused(self.peer.draft, true);
		if !tokens.is_empty() {
			still[0] -= 3;
		}
		let bytes = ask(self.peer.draft, PUBLISH, id, &[&params[..], &still].concat());
		let stream = self.peer.ask(&mut self.air, &bytes);
		self.look();
		stream
	}

	/// Does as an update says. The newest object is the first one of this group.
	fn resume(&mut self, stream: u64, update: u8, group: u8, payload: u8) {
		self.says(stream, REQUEST_OK, &[1, 9, group, 0]);
		let mut id = update;
		if self.peer.draft == 18 {
			let fetch = self.peer.asked(FETCH).expect("it wants no head");
			id = self.peer.messages(fetch)[0].1[0];
			self.says(fetch, FETCH_OK, &[0, group, 1, 0]);
		}
		self.peer
			.data(&mut self.air, &[5, id, 0x1c, group, 0, 0x80, 1, payload]);
		self.look();
	}

	/// The reader goes, and with it all that the node behind has of the track, and then what the relay has.
	fn leave(&mut self, reader: (u64, u64)) {
		self.air.stop(reader);
		for node in [1, 0] {
			self.air.does(Op::Quit {
				node,
				path: air::PATH.into(),
				name: VIDEO.into(),
			});
			self.look();
		}
	}

	/// The update that came last on a stream: its id, and whether the peer should send.
	#[track_caller]
	fn update(&self, stream: u64) -> (u8, bool) {
		let messages = self.peer.messages(stream);
		let (kind, body) = messages.last().unwrap();
		assert_eq!(*kind, REQUEST_UPDATE);
		let [yes, no] = [false, true].map(|it| has(body, &paused(self.peer.draft, it)));
		assert!(yes != no, "{body:x?}");
		(body[0], yes)
	}
}

/// A track that the peer offers is listed, and brings nothing until somebody reads it. All of that goes over the one request.
#[test]
fn a_listed_track_is_read_by_its_offer() {
	for draft in few(DRAFTS) {
		let mut it = Lister::new(draft);
		assert_eq!(it.listed(0), Some(vec![]), "draft {draft}");
		let stream = it.offer(2);
		assert_eq!(it.listed(0), Some(vec!["video".into()]), "draft {draft}");
		let ok = if draft == 18 {
			(PUBLISH_OK, vec![1, 0x10, 0])
		} else {
			(REQUEST_OK, vec![0])
		};
		assert_eq!(it.peer.messages(stream), [ok], "draft {draft}");

		// Nobody asked for this.
		it.peer.data(&mut it.air, &[0x70, 9, 1, 0, 1, b'x']);
		let reader = it.air.read(1, Join::Latest, None);
		it.look();
		assert_eq!(it.peer.asked(SUBSCRIBE), None, "draft {draft}");
		let (id, is_on) = it.update(stream);
		assert!(is_on, "draft {draft}");
		// The rest of the newest group may be faster than the answer.
		it.peer.data(&mut it.air, &[0x30, 9, 4, 1, 1, b'b']);
		it.look();
		assert!(it.air.got(reader).groups.is_empty(), "draft {draft}");
		it.resume(stream, id, 4, b'a');
		it.peer.data(&mut it.air, &[0x70, 9, 5, 0, 1, b'c']);
		it.look();
		let body = it.air.got(reader);
		assert_eq!(body.keys(), [4, 5], "draft {draft}: {body:?}");
		let payloads: Vec<_> = body.groups[&4].frames.iter().map(|it| &it.payload[..]).collect();
		assert_eq!(payloads, [b"a", b"b"], "draft {draft}");

		// Nobody reads it for a while.
		it.leave(reader);
		assert!(!it.update(stream).1, "draft {draft}");
		it.says(stream, REQUEST_OK, &[0]);
		it.peer.data(&mut it.air, &[0x70, 9, 6, 0, 1, b'x']);
		it.look();
		let reader = it.air.read(1, Join::Latest, None);
		it.look();
		let (id, is_on) = it.update(stream);
		assert!(is_on, "draft {draft}");
		it.resume(stream, id, 6, b'x');
		it.peer.data(&mut it.air, &[0x70, 9, 7, 0, 1, b'd']);
		it.look();
		let body = it.air.got(reader);
		assert_eq!(body.keys(), [6, 7], "draft {draft}");
		assert_eq!(body.groups[&6].frames.len(), 1, "draft {draft}");

		// The track ended.
		it.says(stream, PUBLISH_DONE, &[2, 0, 0]);
		assert_eq!(it.listed(0), Some(vec![]), "draft {draft}");
		it.air.does(Op::Advance(5000));
		it.look();
		assert!(it.air.got(reader).is_finished, "draft {draft}");
		assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}");
		it.air.close();
	}
}

/// A reader that comes and goes before the peer answers leaves nothing behind.
#[test]
fn a_hasty_reader_does_no_harm() {
	for draft in few(DRAFTS) {
		let mut it = Lister::new(draft);
		let stream = it.offer(2);
		let first = it.air.read(1, Join::Latest, None);
		it.look();
		let (id, _) = it.update(stream);
		it.leave(first);
		let second = it.air.read(1, Join::Latest, None);
		it.look();
		// One answer is all that it waits for, and then it has the peer stop and begin anew.
		assert_eq!(it.update(stream), (id, true), "draft {draft}");
		it.says(stream, REQUEST_OK, &[0]);
		assert!(!it.update(stream).1, "draft {draft}");
		it.says(stream, REQUEST_OK, &[0]);
		assert!(it.update(stream).1, "draft {draft}");
		it.says(stream, REQUEST_OK, &[0]);
		it.peer.data(&mut it.air, &[0x70, 9, 3, 0, 1, b'a']);
		it.look();
		assert_eq!(it.air.got(second).keys(), [3], "draft {draft}");
		assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}");
		it.air.close();
	}
}

/// To a track that the peer doesn't offer the relay subscribes. One that it reads already is listed by that.
#[test]
fn a_skipped_track_is_listed_too() {
	for draft in few(DRAFTS) {
		let mut it = Lister::new(draft);
		it.says(it.stream, PUBLISH_SKIPPED, b"\x00\x05video");
		assert_eq!(it.listed(0), Some(vec![]), "draft {draft}");
		let stream = it.peer.asked(SUBSCRIBE).expect("it didn't subscribe");
		assert!(
			has(&it.peer.messages(stream)[0].1, &paused(draft, true)),
			"draft {draft}"
		);
		it.says(stream, SUBSCRIBE_OK, &[9, 0]);
		assert_eq!(it.listed(0), Some(vec!["video".into()]), "draft {draft}");
		let reader = it.air.read(1, Join::Latest, None);
		it.look();
		assert_eq!(it.peer.asked(SUBSCRIBE), Some(stream), "draft {draft}");
		assert!(it.update(stream).1, "draft {draft}");
		it.says(stream, REQUEST_OK, &[0]);
		it.peer.data(&mut it.air, &[0x70, 9, 3, 0, 1, b'a']);
		it.look();
		assert_eq!(it.air.got(reader).keys(), [3], "draft {draft}");
		it.air.close();

		// Its reader came first, and the offer is one too many.
		for is_answered in [true, false] {
			let mut it = Lister::new(draft);
			let reader = it.air.read(1, Join::Latest, None);
			it.look();
			let stream = it.peer.asked(SUBSCRIBE).expect("it didn't subscribe");
			if is_answered {
				it.says(stream, SUBSCRIBE_OK, &[9, 0]);
			}
			let offer = it.offer(2);
			let code = if draft == 18 { 0x19 } else { 0x20 };
			assert_eq!(it.peer.refused(offer), Some(code), "draft {draft}");
			if !is_answered {
				it.says(stream, SUBSCRIBE_OK, &[9, 0]);
			}
			assert_eq!(it.listed(0), Some(vec!["video".into()]), "draft {draft}");
			it.peer.data(&mut it.air, &[0x70, 9, 3, 0, 1, b'a']);
			it.look();
			assert_eq!(it.air.got(reader).keys(), [3], "draft {draft}");
			it.leave(reader);
			assert!(!it.update(stream).1, "draft {draft}");
			it.air.close();
		}
	}
}

/// A track that ends before the peer says that it sends anything had something in it all the same, so the relay asks again.
#[test]
fn a_track_may_end_before_it_is_resumed() {
	for draft in few(DRAFTS) {
		for streams in [0, 1] {
			let mut it = Lister::new(draft);
			let stream = it.offer(2);
			let reader = it.air.read(1, Join::Latest, None);
			it.look();
			assert!(it.update(stream).1, "draft {draft}");
			it.says(stream, PUBLISH_DONE, &[2, streams, 0]);
			assert_eq!(it.listed(0), Some(vec![]), "draft {draft}");
			let body = it.air.got(reader);
			assert!(!body.is_finished, "draft {draft}: {body:?}");
			let next = it.air.read(1, Join::Latest, None);
			it.look();
			let again = it.peer.asked(SUBSCRIBE).expect("nobody asked again");
			it.says(again, SUBSCRIBE_OK, &[8, 0]);
			it.peer.data(&mut it.air, &[0x70, 8, 3, 0, 1, b'a']);
			it.look();
			assert_eq!(it.air.got(next).keys(), [3], "draft {draft}");
			assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}");
			it.air.close();
		}
	}
}

/// An offer needs the right to publish as much as a namespace does. The list lacks a track that is refused.
#[test]
fn an_offer_needs_its_grant() {
	for draft in few(DRAFTS) {
		let tokens: [(&[&[u8]], _); 5] = [
			(&[], Some(0x1)),
			(&[b"bad"], Some(0x1)),
			(&[b"bad", b"good"], Some(0x3)),
			(&[b"good", b"good"], Some(0x4)),
			(&[b"good"], None),
		];
		for (tokens, code) in tokens {
			let mut it = Lister::with(draft, true);
			let stream = it.offer_with(2, tokens);
			assert_eq!(it.peer.refused(stream), code, "draft {draft}, {tokens:?}");
			let names = if code.is_none() {
				Some(vec!["video".into()])
			} else {
				None
			};
			assert_eq!(it.listed(0), names, "draft {draft}, {tokens:?}");
			assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}, {tokens:?}");
			it.air.close();
		}
	}
}

/// A list lacks nothing if the peer may not publish what is below it. Whoever lists that once the peer may gets all of it.
#[test]
fn what_is_denied_below_a_list_does_it_no_harm() {
	for draft in few(DRAFTS) {
		let mut it = Lister::with(draft, true);
		let below = |id: u8| {
			let params = [&[9, 1][..], &paused(draft, true)].concat();
			message(
				draft,
				PUBLISH,
				&[&[id][..], b"\x02\x03cam\x01x\x05video", &params].concat(),
			)
		};
		let stream = it.peer.ask(&mut it.air, &below(2));
		it.look();
		assert_eq!(it.peer.refused(stream), Some(0x1), "draft {draft}");
		assert_eq!(it.listed(0), Some(vec![]), "draft {draft}");

		let params = [&[1][..], &token(b"good")].concat();
		it.peer.ask(&mut it.air, &ask(draft, TRACK_STATUS, 4, &params));
		it.look();
		it.list(1, "cam/x");
		assert_eq!(it.listed(0), None, "draft {draft}");
		it.peer.send(&mut it.air, it.stream, &[], true);
		it.look();
		let search = it.peer.asked(SUBSCRIBE_TRACKS).unwrap();
		assert_ne!(search, it.stream, "draft {draft}");
		it.says(search, REQUEST_OK, &[0]);
		it.peer.ask(&mut it.air, &below(6));
		it.look();
		assert_eq!(it.listed(1), Some(vec!["video".into()]), "draft {draft}");
		assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}");
		it.air.close();
	}
}

/// A list that may lack a track is over, and the session goes on.
#[test]
fn a_list_fails_rather_than_lack_a_track() {
	let is_over = |it: &mut Lister, name: &str| {
		assert_eq!(it.listed(0), None, "draft {}: {name}", it.peer.draft);
		assert_eq!(it.peer.over.get(&it.stream).is_some(), name != "refused", "{name}");
		assert_eq!(it.air.code(it.peer.wire), None, "draft {}: {name}", it.peer.draft);
	};
	for draft in few(DRAFTS) {
		// Nobody knows why it stops, so the track may be there still.
		let mut it = Lister::new(draft);
		let stream = it.offer(2);
		it.says(stream, PUBLISH_DONE, &[0, 0, 0]);
		is_over(&mut it, "an end that isn't one");
		// A late offer is refused, as is one that nobody asked for.
		let late = it.offer(4);
		assert_eq!(it.peer.refused(late), Some(0x20), "draft {draft}");
		it.peer.send(&mut it.air, it.stream, &[], true);
		it.look();
		let late = it.offer(6);
		assert_eq!(it.peer.refused(late), Some(0x3), "draft {draft}");
		it.air.close();

		let mut it = Lister::new(draft);
		let stream = it.offer(2);
		it.air.op(Op::PeerResets {
			wire: it.peer.wire,
			stream,
		});
		it.look();
		is_over(&mut it, "a reset");
		it.air.close();

		let mut it = Lister::new(draft);
		it.says(it.stream, PUBLISH_SKIPPED, b"\x00\x05video");
		let stream = it.peer.asked(SUBSCRIBE).unwrap();
		it.says(stream, REQUEST_ERROR, &[0, 0, 0]);
		is_over(&mut it, "a track that can't be had");
		it.air.close();

		// It would send at once, which only the answer of draft 18 keeps it from.
		let mut it = Lister::new(draft);
		let stream = it.peer.ask(&mut it.air, &ask(draft, PUBLISH, 2, &[9, 0]));
		it.look();
		if draft == 18 {
			assert_eq!(it.peer.kinds(stream), [PUBLISH_OK]);
		} else {
			assert_eq!(it.peer.refused(stream), Some(0x3), "draft {draft}");
			is_over(&mut it, "a loud one");
		}
		it.air.close();

		// Two tracks with one alias are the end of the session.
		let mut it = Lister::new(draft);
		it.offer(2);
		let still = paused(draft, true);
		let other = message(
			draft,
			PUBLISH,
			&[&b"\x04\x01\x03cam\x05audio\x09\x01"[..], &still].concat(),
		);
		it.peer.ask(&mut it.air, &other);
		it.look();
		assert_eq!(it.air.code(it.peer.wire), Some(DUPLICATE_TRACK_ALIAS), "draft {draft}");
		assert_eq!(it.listed(0), None, "draft {draft}");
		it.air.close();
	}
}

/// A peer refuses a prefix that overlaps with another. So a broader list waits for the peer to let go of the one below, which it
/// then serves too.
#[test]
fn one_search_serves_all_below_it() {
	for draft in few(DRAFTS) {
		let mut it = Lister::new(draft);
		it.offer(2);
		// Only its own tracks are in a list.
		it.list(1, "cam/below");
		assert_eq!(it.listed(1), Some(vec![]), "draft {draft}");
		assert_eq!(it.peer.asked(SUBSCRIBE_TRACKS), Some(it.stream), "draft {draft}");
		it.list(2, "");
		assert!(it.peer.over.contains_key(&it.stream), "draft {draft}");
		assert_eq!(it.peer.asked(SUBSCRIBE_TRACKS), Some(it.stream), "draft {draft}");
		it.peer.send(&mut it.air, it.stream, &[], true);
		it.look();
		let broad = it.peer.asked(SUBSCRIBE_TRACKS).unwrap();
		assert_eq!(it.peer.messages(broad)[0].1[1], 0, "draft {draft}");
		it.says(broad, REQUEST_OK, &[0]);
		for (list, names) in [(0, vec!["video".to_string()]), (1, vec![]), (2, vec![])] {
			assert_eq!(it.listed(list), Some(names), "draft {draft}, {list}");
		}
		// Nobody lists anything any more, so nothing of it stays.
		for list in [2, 1, 0] {
			assert!(!it.peer.over.contains_key(&broad), "draft {draft}");
			it.air.does(Op::Unlist {
				wire: it.peer.wire,
				list,
			});
			it.look();
		}
		assert!(it.peer.over.contains_key(&broad), "draft {draft}");
		assert_eq!(it.air.code(it.peer.wire), None, "draft {draft}");
		it.air.close();
	}
}

/// Decodes a subgroup stream with small (< 128) header/object varints into `(has_end, group, payloads, has_end_of_group)`.
fn decode_subgroup(bytes: &[u8]) -> (bool, u64, Vec<Vec<u8>>, bool) {
	assert!(bytes.len() >= 3, "short subgroup header: {bytes:x?}");
	let kind = bytes[0];
	let has_properties = (kind & 0x01) != 0;
	let has_subgroup = (kind & 0x04) != 0;
	let has_end = (kind & 0x08) != 0;
	let no_priority = (kind & 0x20) != 0;
	let mut at = 1;
	// alias
	assert!(bytes[at] < 0x80);
	at += 1;
	// group
	assert!(bytes[at] < 0x80);
	let group = bytes[at] as u64;
	at += 1;
	if has_subgroup {
		assert!(bytes[at] < 0x80);
		at += 1;
	}
	if !no_priority {
		at += 1;
	}
	let mut payloads = Vec::new();
	let mut has_end_of_group = false;
	while at < bytes.len() {
		// delta
		assert!(bytes[at] < 0x80);
		at += 1;
		if has_properties {
			let prop_len = bytes[at] as usize;
			assert!(prop_len < 0x80);
			at += 1 + prop_len;
		}
		let len = bytes[at] as usize;
		assert!(len < 0x80);
		at += 1;
		if len == 0 {
			let status = bytes[at];
			at += 1;
			match status {
				0 => payloads.push(Vec::new()),
				3 | 4 => has_end_of_group = true,
				other => panic!("unexpected object status {other} in {bytes:x?}"),
			}
		} else {
			payloads.push(bytes[at..at + len].to_vec());
			at += len;
		}
	}
	(has_end, group, payloads, has_end_of_group)
}

/// Finds the subgroup stream for `group` delivered to `peer`.
fn subgroup_of(peer: &Peer, group: u64) -> (u64, bool, Vec<Vec<u8>>, bool) {
	for (stream, bytes) in peer.objects() {
		if bytes.first().is_some_and(|kind| (0x10..0x80).contains(kind)) {
			let (has_end, key, payloads, has_eog) = decode_subgroup(&bytes);
			if key == group {
				return (stream, has_end, payloads, has_eog);
			}
		}
	}
	panic!("no subgroup stream for group {group} in {:x?}", peer.objects());
}

/// Single-relay: `has_end = true` + FIN and `has_end = false` + `EndOfGroup` become `Complete` and serve from cache, while
/// `has_end = false` + plain FIN stores `Cut::Truncated` (late readers still ask upstream) and forwards to a downstream
/// `moq-transport` viewer via plain FIN without resetting the stream.
#[test]
fn subgroup_fin_honors_has_end_and_end_of_group() {
	for draft in few(DRAFTS) {
		let mut air = Air::empty(draft);
		air.node(true);
		let mut up = Peer::new(&mut air, 0, draft, true, false);
		up.ask(&mut air, &message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]));
		up.look(&mut air);

		// Active live reader on the relay + raw downstream moq-transport viewer.
		let live = air.read(0, Join::Latest, None);
		let mut down = Peer::new(&mut air, 0, draft, true, false);
		down.ask(&mut air, &subscribe(draft, 0));
		up.look(&mut air);
		let up_sub = up.asked(SUBSCRIBE).expect("relay did not subscribe upstream");
		up.write(&mut air, up_sub, &message(draft, SUBSCRIBE_OK, &[9, 0]));
		up.look(&mut air);
		down.look(&mut air);

		// Group 4: has_end = true (0x78) + plain FIN -> Complete & cached as proven boundary.
		up.data(&mut air, &[0x78, 9, 4, 0, 1, b'a', 0, 1, b'b']);
		up.look(&mut air);
		down.look(&mut air);
		assert_eq!(air.got(live).groups[&4].state, Some(State::Complete { end_ts: None }), "draft {draft}");
		assert_eq!(air.cached(0, 4), Some(State::Complete { end_ts: None }), "draft {draft}");
		let (s4, _, p4, eog4) = subgroup_of(&down, 4);
		assert_eq!(p4, [b"a", b"b"], "draft {draft}");
		assert!(eog4, "draft {draft}");
		assert_eq!(down.over.get(&s4), Some(&false), "draft {draft}");

		// Group 5: has_end = false (0x70) + explicit EndOfGroup (0, 0, 3) + FIN -> Complete & cached.
		up.data(&mut air, &[0x70, 9, 5, 0, 1, b'c', 0, 1, b'd', 0, 0, 3]);
		up.look(&mut air);
		down.look(&mut air);
		assert_eq!(air.got(live).groups[&5].state, Some(State::Complete { end_ts: None }), "draft {draft}");
		assert_eq!(air.cached(0, 5), Some(State::Complete { end_ts: None }), "draft {draft}");
		let (s5, _, p5, eog5) = subgroup_of(&down, 5);
		assert_eq!(p5, [b"c", b"d"], "draft {draft}");
		assert!(eog5, "draft {draft}");
		assert_eq!(down.over.get(&s5), Some(&false), "draft {draft}");

		// Group 6: has_end = false (0x70) + plain FIN (no EndOfGroup) -> Cut::Truncated in cache, clean plain FIN downstream.
		// Send frame 'e' first so the active `live` reader opens group 6 while live, then send frame 'f' + plain FIN.
		let s6_up = up.open(&mut air, false);
		up.write(&mut air, s6_up, &[0x70, 9, 6, 0, 1, b'e']);
		up.look(&mut air);
		down.look(&mut air);
		let _ = air.got(live);
		up.send(&mut air, s6_up, &[0, 1, b'f'], true);
		up.look(&mut air);
		down.look(&mut air);
		assert_eq!(
			air.got(live).groups[&6].state,
			Some(State::Incomplete(Cut::Truncated)),
			"draft {draft}"
		);
		assert_eq!(air.cached(0, 6), Some(State::Incomplete(Cut::Truncated)), "draft {draft}");
		let (s6, has_end6, p6, eog6) = subgroup_of(&down, 6);
		assert_eq!(p6, [b"e", b"f"], "draft {draft}");
		assert!(!has_end6 && !eog6, "unproven FIN must not claim end of group (draft {draft})");
		assert_eq!(down.over.get(&s6), Some(&false), "unproven FIN must forward as plain FIN, not reset (draft {draft})");

		// Late readers for proven groups 4 and 5 hit cache without asking upstream.
		let fetches_before = up.fetches();
		let hit4 = air.read(0, Join::Time(4), Some(4));
		let hit5 = air.read(0, Join::Time(5), Some(5));
		up.look(&mut air);
		assert_eq!(air.got(hit4).groups[&4].state, Some(State::Complete { end_ts: None }), "draft {draft}");
		assert_eq!(air.got(hit5).groups[&5].state, Some(State::Complete { end_ts: None }), "draft {draft}");
		assert_eq!(up.fetches(), fetches_before, "proven groups must not fetch upstream (draft {draft})");

		// Late reader for unproven bare-FIN group 6 MUST still ask upstream while upstream is reachable.
		let _late6 = air.read(0, Join::Time(6), Some(6));
		up.look(&mut air);
		assert!(up.fetches() > fetches_before, "unproven bare-FIN group must ask upstream (draft {draft})");

		assert_eq!(air.code(up.wire), None, "draft {draft}");
		assert_eq!(air.code(down.wire), None, "draft {draft}");
		air.close();
	}
}

/// Upstream moq-transport stream reset cleanly between frames (with `has_end` false or true) or dropped upstream session
/// reaches a downstream moq-transport viewer as a stream reset, never a clean FIN.
#[test]
fn upstream_reset_between_frames_or_session_drop_resets_downstream() {
	for draft in few(DRAFTS) {
		for has_end in [false, true] {
			let mut air = Air::empty(draft);
			air.node(true);
			let mut up = Peer::new(&mut air, 0, draft, true, false);
			up.ask(&mut air, &message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]));
			up.look(&mut air);
			let live = air.read(0, Join::Latest, None);
			let mut down = Peer::new(&mut air, 0, draft, true, false);
			down.ask(&mut air, &subscribe(draft, 0));
			up.look(&mut air);
			let up_sub = up.asked(SUBSCRIBE).unwrap();
			up.write(&mut air, up_sub, &message(draft, SUBSCRIBE_OK, &[9, 0]));
			up.look(&mut air);
			down.look(&mut air);

			// Open subgroup stream, deliver 5 complete frames, then reset cleanly between frames.
			let stream = up.open(&mut air, false);
			let kind = if has_end { 0x78 } else { 0x70 };
			let mut bytes = vec![kind, 9, 4];
			for i in 0..5u8 {
				bytes.extend([0, 1, b'0' + i]);
			}
			up.write(&mut air, stream, &bytes);
			up.look(&mut air);
			down.look(&mut air);
			let (down_stream, _, payloads, _) = subgroup_of(&down, 4);
			assert_eq!(payloads.len(), 5, "draft {draft}, has_end {has_end}");
			assert_eq!(down.over.get(&down_stream), None, "stream still open before reset");

			up.reset(&mut air, stream);
			up.look(&mut air);
			down.look(&mut air);
			assert_eq!(
				air.got(live).groups[&4].state,
				Some(State::Incomplete(Cut::Truncated)),
				"draft {draft}, has_end {has_end}"
			);
			assert_eq!(
				down.over.get(&down_stream),
				Some(&true),
				"reset between frames must reach downstream as reset (draft {draft}, has_end {has_end})"
			);
			air.close();
		}

		// Dropped upstream session mid-group also resets downstream.
		let mut air = Air::empty(draft);
		air.node(true);
		let mut up = Peer::new(&mut air, 0, draft, true, false);
		up.ask(&mut air, &message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]));
		up.look(&mut air);
		let mut down = Peer::new(&mut air, 0, draft, true, false);
		down.ask(&mut air, &subscribe(draft, 0));
		up.look(&mut air);
		let up_sub = up.asked(SUBSCRIBE).unwrap();
		up.write(&mut air, up_sub, &message(draft, SUBSCRIBE_OK, &[9, 0]));
		up.look(&mut air);
		down.look(&mut air);

		let stream = up.open(&mut air, false);
		up.write(&mut air, stream, &[0x70, 9, 4, 0, 1, b'a', 0, 1, b'b', 0, 1, b'c']);
		up.look(&mut air);
		down.look(&mut air);
		let (down_stream, _, payloads, _) = subgroup_of(&down, 4);
		assert_eq!(payloads.len(), 3, "draft {draft}");

		air.does(Op::Cut { wire: up.wire });
		air.run();
		air.does(Op::Advance(10_000));
		down.look(&mut air);
		assert_eq!(
			down.over.get(&down_stream),
			Some(&true),
			"dropped upstream session must reset downstream (draft {draft})"
		);
		air.close();
	}
}

/// Two-relay mesh (Upstream -> Relay A -> native hop -> Relay B -> moq-transport viewer):
/// - bare FIN (`has_end = false`, no `EndOfGroup`) delivers every frame via plain FIN while both relay caches store
///   `Cut::Truncated` and late readers on Relay B still ask upstream;
/// - reset cleanly between frames propagates across both relays to the downstream moq-transport viewer as a stream reset.
#[test]
fn two_relay_mesh_bare_fin_and_reset_between_frames() {
	for draft in few(DRAFTS) {
		let mut air = Air::empty(draft);
		air.node(true); // Relay A (0)
		air.node(true); // Relay B (1)
		air.connect(1, 0, How::Native);
		let mut up = Peer::new(&mut air, 0, draft, true, false);
		up.ask(&mut air, &message(draft, PUBLISH_NAMESPACE, &[0, 1, 3, b'c', b'a', b'm', 0]));
		up.look(&mut air);

		let live_a = air.read(0, Join::Latest, None);
		let live_b = air.read(1, Join::Latest, None);
		let mut down = Peer::new(&mut air, 1, draft, true, false);
		down.ask(&mut air, &subscribe(draft, 0));
		up.look(&mut air);
		let up_sub = up.asked(SUBSCRIBE).unwrap();
		up.write(&mut air, up_sub, &message(draft, SUBSCRIBE_OK, &[9, 0]));
		up.look(&mut air);
		down.look(&mut air);

		// Group 1: bare FIN (has_end = false, no EndOfGroup) -> plain FIN at downstream viewer, Cut::Truncated on both relays.
		// Send frame 'x' first so active live readers attach while open, then send 'y', 'z' + plain FIN.
		let s1_up = up.open(&mut air, false);
		up.write(&mut air, s1_up, &[0x70, 9, 1, 0, 1, b'x']);
		up.look(&mut air);
		down.look(&mut air);
		let _ = air.got(live_a);
		let _ = air.got(live_b);
		up.send(&mut air, s1_up, &[0, 1, b'y', 0, 1, b'z'], true);
		up.look(&mut air);
		down.look(&mut air);
		assert_eq!(air.got(live_a).groups[&1].state, Some(State::Incomplete(Cut::Truncated)), "draft {draft}");
		assert_eq!(air.got(live_b).groups[&1].state, Some(State::Incomplete(Cut::Truncated)), "draft {draft}");
		assert_eq!(air.cached(0, 1), Some(State::Incomplete(Cut::Truncated)), "draft {draft}");
		assert_eq!(air.cached(1, 1), Some(State::Incomplete(Cut::Truncated)), "draft {draft}");
		let (s1, has_end1, p1, eog1) = subgroup_of(&down, 1);
		assert_eq!(p1, [b"x", b"y", b"z"], "draft {draft}");
		assert!(!has_end1 && !eog1, "draft {draft}");
		assert_eq!(down.over.get(&s1), Some(&false), "bare FIN must stay plain FIN across two relays (draft {draft})");

		// Late reader on Relay B still asks all the way upstream.
		let fetches_before = up.fetches();
		let _late_b = air.read(1, Join::Time(1), Some(1));
		up.look(&mut air);
		assert!(up.fetches() > fetches_before, "late reader on Relay B must ask upstream (draft {draft})");

		// Group 2: stream reset cleanly between frames -> propagates as reset across both relays.
		let stream = up.open(&mut air, false);
		let mut bytes = vec![0x70, 9, 2];
		for i in 0..5u8 {
			bytes.extend([0, 1, b'a' + i]);
		}
		up.write(&mut air, stream, &bytes);
		up.look(&mut air);
		down.look(&mut air);
		let (s2, _, p2, _) = subgroup_of(&down, 2);
		assert_eq!(p2.len(), 5, "draft {draft}");
		assert_eq!(down.over.get(&s2), None, "draft {draft}");

		up.reset(&mut air, stream);
		up.look(&mut air);
		down.look(&mut air);
		assert_eq!(
			down.over.get(&s2),
			Some(&true),
			"reset between frames must propagate as reset across two relays (draft {draft})"
		);

		assert_eq!(air.code(up.wire), None, "draft {draft}");
		assert_eq!(air.code(down.wire), None, "draft {draft}");
		air.close();
	}
}
