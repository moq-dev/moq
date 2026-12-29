//! What a session does with bytes that no honest peer sends: which close it, and which end one stream.

use lite08_cases::{Did, Do, End, In, Node, Note, Op, Order, Out, Piece, Prev, Reply, Side, Span, Start, State, Tap, Track, Verdict};

const CANCELLED: u32 = 0x1;
const PROTOCOL_VIOLATION: u32 = 0x3;
const NOT_SUPPORTED: u32 = 0x30;

/// What came of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
	Closed(u32),
	/// The stream ended with this, and the session goes on.
	Reset(u32),
	Fine,
}

use Fate::*;

fn fate(outs: &[Out]) -> Fate {
	let mut fate = Fine;
	for out in outs {
		match out {
			Out::Close { code } => return Closed(*code),
			Out::End { code: Some(code), .. } | Out::Stop { code, .. } => fate = Reset(*code),
			_ => {}
		}
	}
	fate
}

/// A stream: whether it is bidirectional, its bytes, and whether it ends there.
type Stream<'a> = (bool, &'a [u8], bool);

const UNI: bool = false;
const BIDI: bool = true;
const OPEN: bool = false;
const ENDS: bool = true;

/// Reads a script of streams. They come from a peer that may do anything.
fn node(side: Side, streams: &[Stream]) -> Fate {
	let mut node = Node::new(1, 1 << 20, true);
	node.take(Op::Publish(Track { max_age: None, deflate: false, ext: None }));
	node.take(Op::Connect { link: 5, side });
	node.take(Op::Allow { link: 5, is_allowed: true });
	node.out(5);
	let is_server = side == Side::Server;
	let mut fates = Vec::new();
	for (at, (is_bidi, bytes, is_last)) in streams.iter().enumerate() {
		let stream = 2 * at as u64 + is_server as u64;
		node.take(Op::Hear { link: 5, what: In::Open { stream, is_bidi: *is_bidi } });
		let what = In::Bytes { stream, bytes: bytes.to_vec(), is_last: *is_last };
		assert!(matches!(node.take(Op::Hear { link: 5, what }), Reply::Took(_)));
		fates.push(fate(&node.out(5).0));
	}
	node.take(Op::Cut { link: 5 });
	assert!(node.close(), "it leaked");
	// Only the last stream has something wrong.
	let last = fates.pop().unwrap();
	assert!(fates.iter().all(|it| *it == Fine), "{fates:?}");
	last
}

/// The payload of a message, with its length before it.
fn message(kind: Option<u8>, body: &[u8]) -> Vec<u8> {
	let mut bytes: Vec<u8> = kind.into_iter().collect();
	assert!(body.len() < 128);
	bytes.push(body.len() as u8);
	bytes.extend(body);
	bytes
}

fn on(stream: u8, message: Vec<u8>) -> Vec<u8> {
	[vec![stream], message].concat()
}

/// ID, the names, and then no Start, no priority and so on.
fn subscribe(id: u8) -> Vec<u8> {
	on(2, message(None, &[&[id][..], b"\x03cam\x03one\x00\x05video", &[0; 5]].concat()))
}

const SETUP: &[u8] = &[1, 1, 0];

#[test]
fn a_server_and_requests() {
	let long = [b"\x02\xc1\x00\x00".to_vec(), vec![0; 100]].concat();
	let extra = on(2, message(None, &[&[0][..], b"\x03cam\x03one\x00\x05video", &[0; 6]].concat()));
	let short = on(2, message(None, b"\x00\x03cam\x03one\x00\x05vid"));
	let bad_path = on(2, message(None, &[&[0][..], b"\x04cam/\x03one\x00\x05video", &[0; 5]].concat()));
	let any = on(2, message(None, &[&[0][..], b"\x03cam\x00\x00\x05video", &[0; 5]].concat()));
	let unsaid = on(2, message(None, &[&[0][..], b"\x03cam\x00\x01\x05video", &[0; 5]].concat()));
	let not_utf8 = on(2, message(None, &[&[0][..], b"\x03c\xffm\x03one\x00\x05video", &[0; 5]].concat()));
	let cases: &[(&str, &[Stream], Fate)] = &[
		("a subscription", &[(BIDI, &subscribe(0), OPEN)], Fine),
		("one of whichever identity wins", &[(BIDI, &any, OPEN)], Fine),
		("one of a minted identity that isn't said", &[(BIDI, &unsaid, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("two of them", &[(BIDI, &subscribe(0), OPEN), (BIDI, &subscribe(1), OPEN)], Fine),
		("two with one ID", &[(BIDI, &subscribe(0), OPEN), (BIDI, &subscribe(0), OPEN)], Closed(PROTOCOL_VIOLATION)),
		("a message that is too long", &[(BIDI, &long, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("bytes after the last field", &[(BIDI, &extra, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("a field that ends after its message", &[(BIDI, &short, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("a path with an empty segment", &[(BIDI, &bad_path, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("a path that isn't UTF-8", &[(BIDI, &not_utf8, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("half a subscription", &[(BIDI, &subscribe(0)[..9], ENDS)], Reset(CANCELLED)),
		("an unknown stream", &[(UNI, &[0x3f, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("an unknown request", &[(BIDI, &[0x3f, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("the TRACK stream that is no more", &[(BIDI, &[6, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("a mesh's subscription", &[(BIDI, &[0x22, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("a group of no subscription", &[(UNI, &[0, 5, 0, 1, 0, 0, 0], OPEN)], Reset(CANCELLED)),
	];
	check(cases);
}

#[test]
fn a_server_and_control() {
	let auth = |bodies: &[Vec<u8>]| [vec![7], bodies.concat()].concat();
	let token = message(Some(2), &[2, 9, 9]);
	let cases: &[(&str, &[Stream], Fate)] = &[
		("a setup", &[(UNI, SETUP, ENDS)], Fine),
		("two setups", &[(UNI, SETUP, ENDS), (UNI, SETUP, ENDS)], Closed(PROTOCOL_VIOLATION)),
		("half a setup", &[(UNI, &[1, 4, 1], ENDS)], Closed(PROTOCOL_VIOLATION)),
		("two announce streams", &[(UNI, &[3], OPEN), (UNI, &[3], OPEN)], Closed(PROTOCOL_VIOLATION)),
		("a goaway", &[(UNI, &[5, 2, 0, 0], ENDS)], Fine),
		("a goaway that says where to", &[(UNI, &[5, 3, 1, b'x', 0], ENDS)], Closed(PROTOCOL_VIOLATION)),
		("a token", &[(BIDI, &auth(&[token.clone()]), OPEN)], Fine),
		("an empty token", &[(BIDI, &auth(&[message(Some(2), &[0])]), OPEN)], Closed(PROTOCOL_VIOLATION)),
		("two tokens on a stream", &[(BIDI, &auth(&[token.clone(), token]), OPEN)], Closed(PROTOCOL_VIOLATION)),
	];
	check(cases);
}

fn check(cases: &[(&str, &[Stream], Fate)]) {
	let wrong: Vec<_> = cases
		.iter()
		.map(|(name, streams, expected)| (name, *expected, node(Side::Server, streams)))
		.filter(|it| it.1 != it.2)
		.collect();
	assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A Kixel link has streams of its own for all that isn't content.
#[test]
fn a_mesh() {
	let side = Side::Mesh { me: 1, peer: Some(5) };
	let ask = |id| [vec![0x22], subscribe(id)[1..].to_vec()].concat();
	let cases: &[(&str, &[Stream], Fate)] = &[
		("a subscription", &[(BIDI, &ask(0), OPEN)], Fine),
		("one of an edge", &[(BIDI, &subscribe(0), OPEN)], Reset(NOT_SUPPORTED)),
		("a setup", &[(UNI, SETUP, OPEN)], Reset(NOT_SUPPORTED)),
		("claims", &[(UNI, &[0x23], OPEN)], Reset(NOT_SUPPORTED)),
		("a token", &[(BIDI, &[0x27], OPEN)], Reset(NOT_SUPPORTED)),
	];
	for (name, streams, expected) in cases {
		assert_eq!(node(side, streams), *expected, "{name}");
	}
}

/// What a tap that subscribed makes of its answer, and of a group's stream.
fn answered(side: Side, answer: &[u8], group: &[u8]) -> (Fate, Vec<Note>) {
	let mut tap = Tap::new(side);
	let what = Do::Subscribe {
		source: 7,
		path: "cam".into(),
		track: "video".into(),
		start: None,
		priority: 0,
		max_delay: None,
		timing: false,
	};
	let Did::Done(stream) = tap.take(what) else { panic!("refused") };
	tap.out();
	tap.take(Do::Hear(In::Bytes { stream, bytes: answer.to_vec(), is_last: false }));
	let mut outs = tap.out();
	if !group.is_empty() {
		let stream = 101;
		tap.take(Do::Hear(In::Open { stream, is_bidi: false }));
		tap.take(Do::Hear(In::Bytes { stream, bytes: group.to_vec(), is_last: true }));
		outs.extend(tap.out());
	}
	let notes = tap.notes();
	assert!(tap.close(), "it leaked");
	(fate(&outs), notes)
}

const OK: &[u8] = &[0, 9, 128, 0, 131, 232, 0, 0, 0, 2, 0];

/// Only the order of groups is worth a session. Whatever else is wrong with a group ends its stream alone.
#[test]
fn groups() {
	let cases: &[(&str, &[u8], Fate)] = &[
		("a group", &[0, 5, 0, 1, 0, 0, 0, 3, 9, 0], Fine),
		("one that comes after itself", &[0, 6, 0, 2, 2, 2, 0, 0], Closed(PROTOCOL_VIOLATION)),
		("one that comes after a later one", &[0, 6, 0, 2, 2, 3, 0, 0], Closed(PROTOCOL_VIOLATION)),
	];
	for (name, bytes, expected) in cases {
		let (fate, notes) = answered(Side::Client, OK, bytes);
		let first = notes.iter().any(|it| matches!(it, Note::Open { .. }));
		assert_eq!((fate, first), (*expected, *expected == Fine), "{name}");
	}
	let broken: &[(&str, &[u8])] = &[
		("an unknown flag", &[0, 5, 0, 1, 0, 0, 0x80]),
		("a header with more than its fields", &[0, 6, 0, 1, 0, 0, 0, 0]),
		("a frame that is too large", &[0, 5, 0, 1, 0, 0, 0, 0xf4, 0, 0, 0, 0]),
	];
	for (name, bytes) in broken {
		let (fate, notes) = answered(Side::Client, OK, bytes);
		assert!(matches!(fate, Reset(_)), "{name}: {fate:?}");
		assert!(!notes.iter().any(|it| matches!(it, Note::Failed { .. } | Note::Frame { .. })), "{name}");
	}
}

/// The path that a stream took ends in who sent it, and has nobody twice.
#[test]
fn paths() {
	let side = Side::Mesh { me: 1, peer: Some(5) };
	let path = |relays: &[u8]| message(Some(6), &[&[relays.len() as u8][..], relays].concat());
	let many: Vec<u8> = (10..42).collect();
	let cases: &[(&str, Vec<u8>, Fate)] = &[
		("a path", path(&[7, 5]), Fine),
		("one of another relay", path(&[5, 7]), Closed(PROTOCOL_VIOLATION)),
		("one without a relay", path(&[]), Closed(PROTOCOL_VIOLATION)),
		("one through here", path(&[1, 7, 5]), Reset(CANCELLED)),
		("one that is too long already", path(&[&many[..31], &[5]].concat()), Reset(CANCELLED)),
		("one that is longer than any", path(&[&many[..], &[5]].concat()), Closed(PROTOCOL_VIOLATION)),
	];
	for (name, bytes, expected) in cases {
		let (fate, notes) = answered(side, bytes, &[]);
		assert_eq!(fate, *expected, "{name}");
		let is_loop = notes.iter().any(|it| matches!(it, Note::Failed { source: 7, code: 0x36 }));
		assert_eq!(is_loop, *expected == Reset(CANCELLED), "{name}");
	}
}

/// A grant that isn't one of prefixes.
#[test]
fn grants() {
	for (prefix, expected) in [("", Fine), ("cam", Fine), ("**", Closed(PROTOCOL_VIOLATION)), ("a//b", Closed(PROTOCOL_VIOLATION))] {
		let mut tap = Tap::new(Side::Server);
		tap.take(Do::Start);
		let mut client = Tap::new(Side::Client);
		client.take(Do::Start);
		client.take(Do::Decide {
			verdict: Verdict::Grant { publish: vec![prefix.into()], subscribe: vec![] },
			is_decided: true,
		});
		for out in client.out() {
			match out {
				Out::Open { stream, is_bidi, .. } => {
					tap.take(Do::Hear(In::Open { stream: stream ^ 1, is_bidi }));
				}
				Out::Write { stream, bytes } => {
					tap.take(Do::Hear(In::Bytes { stream: stream ^ 1, bytes, is_last: false }));
				}
				_ => {}
			}
		}
		assert_eq!(fate(&tap.out()), expected, "{prefix:?}");
		assert!(tap.close() && client.close());
	}
}

/// Nothing comes after the end of a track, whether all of its groups came or not.
#[test]
fn nothing_follows_the_end() {
	const END: &[u8] = &[1, 2, 2, 0];
	const EMPTY: &[u8] = &[1, 2, 0, 0];
	for (name, more, expected) in [
		("nothing", &[][..], Fine),
		("a drop", &[2, 2, 1, 2], Closed(PROTOCOL_VIOLATION)),
		("another end", EMPTY, Closed(PROTOCOL_VIOLATION)),
		("half a message", &[2], Closed(PROTOCOL_VIOLATION)),
	] {
		for end in [END, EMPTY] {
			let (fate, notes) = answered(Side::Client, &[OK, end, more].concat(), &[]);
			assert_eq!(fate, expected, "{name}");
			assert!(notes.iter().any(|it| matches!(it, Note::Finish { source: 7, .. })), "{name}");
		}
	}
	let side = Side::Mesh { me: 1, peer: Some(5) };
	let (fate, _) = answered(side, &[OK, EMPTY, &[6, 3, 2, 7, 5]].concat(), &[]);
	assert_eq!(fate, Closed(PROTOCOL_VIOLATION), "a path");
}

/// An answer that ends within a message isn't all of it, unlike one that ends between two.
#[test]
fn answers_that_are_cut() {
	const FETCH_OK: &[u8] = &[2, 11, 128, 0, 131, 232, 0, 0, 0, 2, 3, 0, 0];
	const SYNCED: &[u8] = &[4, 0];
	let cases: [(&[u8], &[u8], bool); 7] = [
		(FETCH_OK, &[], false),
		(FETCH_OK, &[1, 3, 1, 2, 1], false),
		(FETCH_OK, &[1, 3, 1], true),
		(FETCH_OK, &[0], true),
		// A group's header without its frames.
		(FETCH_OK, &[0, 3, 1, 0, 0], true),
		(SYNCED, &[], false),
		(SYNCED, &[5], true),
	];
	for (answer, more, is_cut) in cases {
		let mut tap = Tap::new(Side::Client);
		let is_fetch = answer == FETCH_OK;
		let span = Span { from: Start::Key(1), end: End::Latest, order: Order::Ascending };
		let (path, track) = ("cam".to_string(), "video".to_string());
		let Did::Done(stream) = tap.take(if is_fetch {
			Do::Fetch { fetch: 7, path, track, span, is_probe: false, timing: false }
		} else {
			Do::Tracks { list: 7, path }
		}) else {
			panic!("refused")
		};
		tap.take(Do::Hear(In::Bytes { stream, bytes: [answer, more].concat(), is_last: true }));
		let last = tap.notes().pop();
		let expected = match last {
			Some(Note::Fetched { fetch: 7, is_failed }) if is_fetch => is_failed,
			Some(Note::ListOver { list: 7, code }) if !is_fetch => code.is_some(),
			_ => panic!("it isn't over: {answer:?} {more:?} {:?}", fate(&tap.out())),
		};
		assert_eq!(expected, is_cut, "{answer:?} and {more:?}");
		assert!(tap.close(), "it leaked");
	}
}

/// A peer may ask for more groups than an answer can wait for. Whatever becomes of each key of the span that it is told is said.
#[test]
#[cfg_attr(miri, ignore = "hundreds of groups, which take Miri more than half an hour")]
fn a_long_limit_loses_nothing() {
	for (is_ascending, from) in [(true, 1), (false, 1), (true, 0), (false, 0)] {
		let mut node = Node::new(1, 1 << 20, true);
		node.take(Op::Publish(Track { max_age: None, deflate: false, ext: None }));
		// Between any two groups there is a hole that has to be named.
		for at in 0..400u64 {
			let key = 3 * at + 1;
			node.take(Op::Group { key });
			node.take(Op::Frame { key, piece: Piece { ts: key, bytes: vec![1], inflated: None, ext: None } });
			node.take(Op::End { key, state: State::Complete { end_ts: None } });
			node.take(Op::Skip { key: key + 1 });
		}
		node.take(Op::Connect { link: 5, side: Side::Server });
		node.take(Op::Allow { link: 5, is_allowed: true });
		node.out(5);
		// From key 1 or the oldest group on, 300 of them.
		let start: &[u8] = if from == 1 { &[1, 1] } else { &[0] };
		let body = [b"\x03cam\x03one\x00\x05video\x00", &[is_ascending as u8, 0][..], start, &[0, 0x81, 0x2d]].concat();
		let mut tap = Tap::new(Side::Client);
		let span = Span { from: Start::Key(0), end: End::Latest, order: Order::Ascending };
		let ask = Do::Fetch { fetch: 7, path: "cam".into(), track: "video".into(), span, is_probe: false, timing: false };
		let Did::Done(stream) = tap.take(ask) else { panic!("refused") };
		node.take(Op::Hear { link: 5, what: In::Open { stream: 1, is_bidi: true } });
		node.take(Op::Hear { link: 5, what: In::Bytes { stream: 1, bytes: on(3, message(None, &body)), is_last: true } });
		let mut left = Vec::new();
		let mut is_last = false;
		while !is_last {
			let outs = node.out(5).0;
			assert!(!outs.is_empty(), "it is stuck");
			for out in outs {
				match out {
					Out::Write { stream: 1, bytes } => left.extend(bytes),
					Out::End { stream: 1, code } => {
						assert_eq!(code, None);
						is_last = true;
					}
					_ => {}
				}
			}
			let Did::Done(took) = tap.take(Do::Hear(In::Bytes { stream, bytes: left.clone(), is_last })) else { panic!() };
			left.drain(..took as usize);
			node.take(Op::Advance(0));
		}
		let (mut span, mut known) = ((0, 0), std::collections::BTreeSet::new());
		for note in tap.notes() {
			match note {
				Note::Resolved { start: Some(start), end: Some(end), .. } => span = (start, end),
				Note::Group { key, prev, .. } => {
					// What is between the two of them is known to be empty.
					let floor = match prev {
						Prev::Group(before) => before + 1,
						_ => 0,
					};
					known.extend(floor..=key);
				}
				Note::Missing { start, end, .. } => known.extend(start..end),
				Note::Fetched { is_failed, .. } => assert!(!is_failed),
				_ => {}
			}
		}
		assert!(span.1 - span.0 > 300, "{span:?}");
		let lost: Vec<_> = (span.0..span.1).filter(|key| !known.contains(key)).collect();
		assert!(lost.is_empty(), "{lost:?} of {span:?}, {is_ascending} from {from}");
		assert!(tap.close() && node.close());
	}
}
