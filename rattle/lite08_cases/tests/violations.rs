//! What a session does with bytes that no honest peer sends: which close it, and which end one stream.

use lite08_cases::{
	Did, Do, End, In, Mode, Node, Note, Op, Order, Out, Piece, Prev, Reply, Side, Start, State, Tap, Track, Verdict,
};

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

/// Unified SUBSCRIBE: ID, target, track, priority(0), order(0=Asc), mode(0=Payload), start(4=Latest), end(0=None), max_delay(0).
fn subscribe(id: u8) -> Vec<u8> {
	on(2, message(None, &[&[id][..], b"\x03cam\x03one\x00\x05video", &[0, 0, 0, 4, 0, 0]].concat()))
}

fn subscribe_raw(tail: &[u8]) -> Vec<u8> {
	on(2, message(None, &[&[0u8][..], b"\x03cam\x03one\x00\x05video", tail].concat()))
}

const SETUP: &[u8] = &[1, 1, 0];

#[test]
fn a_server_and_requests() {
	let long = [b"\x02\xc1\x00\x00".to_vec(), vec![0; 100]].concat();
	let extra = subscribe_raw(&[0, 0, 0, 4, 0, 0, 0]);
	let short = on(2, message(None, b"\x00\x03cam\x03one\x00\x05vid"));
	let bad_path = on(2, message(None, &[&[0][..], b"\x04cam/\x03one\x00\x05video", &[0, 0, 0, 4, 0, 0]].concat()));
	let any = on(2, message(None, &[&[0][..], b"\x03cam\x00\x00\x05video", &[0, 0, 0, 4, 0, 0]].concat()));
	let unsaid = on(2, message(None, &[&[0][..], b"\x03cam\x00\x01\x05video", &[0, 0, 0, 4, 0, 0]].concat()));
	let not_utf8 = on(2, message(None, &[&[0][..], b"\x03c\xffm\x03one\x00\x05video", &[0, 0, 0, 4, 0, 0]].concat()));
	// Max representable varint is 2^62 - 1 (not >= 2^64 - 2), wait: in moq-lite-08 FORM is QUIC varint (62-bit) or 64-bit?
	// Let's test invalid mode, invalid start kind, invalid end kind, and u64::MAX-1 / u64::MAX encoded as 9-byte 64-bit varint (0xff ...)
	let bad_mode = subscribe_raw(&[0, 0, 3, 4, 0, 0]);
	let bad_start = subscribe_raw(&[0, 0, 0, 6, 0, 0]);
	let bad_end = subscribe_raw(&[0, 0, 0, 4, 6, 0]);
	// 64-bit varint prefix 0xff followed by 8 big-endian bytes: u64::MAX - 1 and u64::MAX.
	let end_key_overflow = subscribe_raw(&[0, 0, 0, 0, 3, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0]);
	let end_time_overflow = subscribe_raw(&[0, 0, 0, 0, 5, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0]);
	let end_before_overflow = subscribe_raw(&[0, 0, 0, 0, 4, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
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
		("unknown mode", &[(BIDI, &bad_mode, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("unknown start kind", &[(BIDI, &bad_start, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("unknown end kind", &[(BIDI, &bad_end, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("End::Key >= 2^64 - 2", &[(BIDI, &end_key_overflow, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("End::Time >= 2^64 - 2", &[(BIDI, &end_time_overflow, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("End::BeforeKey == 2^64 - 1", &[(BIDI, &end_before_overflow, OPEN)], Closed(PROTOCOL_VIOLATION)),
		("half a subscription", &[(BIDI, &subscribe(0)[..9], ENDS)], Reset(CANCELLED)),
		("an unknown stream", &[(UNI, &[0x3f, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("an unknown request", &[(BIDI, &[0x3f, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("deleted FETCH stream 0x3", &[(BIDI, &[3, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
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

/// A Kixel link has streams of its own for all that isn't content, and rejects deleted 0x23 FETCH.
#[test]
fn a_mesh() {
	let side = Side::Mesh { me: 1, peer: Some(5) };
	let ask = |id| [vec![0x22], subscribe(id)[1..].to_vec()].concat();
	let cases: &[(&str, &[Stream], Fate)] = &[
		("a subscription", &[(BIDI, &ask(0), OPEN)], Fine),
		("one of an edge", &[(BIDI, &subscribe(0), OPEN)], Reset(NOT_SUPPORTED)),
		("a setup", &[(UNI, SETUP, OPEN)], Reset(NOT_SUPPORTED)),
		("deleted mesh FETCH 0x23", &[(BIDI, &[0x23, 1, 2], OPEN)], Reset(NOT_SUPPORTED)),
		("claims", &[(UNI, &[0x23], OPEN)], Reset(NOT_SUPPORTED)),
		("a token", &[(BIDI, &[0x27], OPEN)], Reset(NOT_SUPPORTED)),
	];
	for (name, streams, expected) in cases {
		assert_eq!(node(side, streams), *expected, "{name}");
	}
}

/// What a tap that subscribed makes of its answer, and of a group's stream.
fn answered_with(
	side: Side,
	start: Start,
	end: End,
	mode: Mode,
	answer: &[u8],
	is_last: bool,
	group: &[u8],
) -> (Fate, Vec<Note>) {
	let mut tap = Tap::new(side);
	let what = Do::Subscribe {
		source: 7,
		path: "cam".into(),
		track: "video".into(),
		start,
		end,
		mode,
		order: Order::Ascending,
		priority: 0,
		max_delay: None,
	};
	let Did::Done(stream) = tap.take(what) else { panic!("refused") };
	tap.out();
	tap.take(Do::Hear(In::Bytes { stream, bytes: answer.to_vec(), is_last }));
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

fn answered(side: Side, answer: &[u8], group: &[u8]) -> (Fate, Vec<Note>) {
	answered_with(side, Start::Latest, End::None, Mode::Payload, answer, false, group)
}

/// Unified SUBSCRIBE_OK: type=0, len=11, info(prio=128, max_age=0, scale=1000(0x83,0xe8), ratio=0, interval=0, flags=0),
/// resolved_start=opt(2 -> 3), resolved_end=None(0), track_end=None(0), largest=opt(2 -> 3).
const OK: &[u8] = &[0, 11, 128, 0, 131, 232, 0, 0, 0, 3, 0, 0, 3];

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

/// Validates SUBSCRIBE_OK Resolved End matching, SUBSCRIBE_DROP Reason/span rules, deleted SUBSCRIBE_SKIP (0x3),
/// and bare FIN rejection on open-ended non-Info subscriptions.
#[test]
fn subscribe_answer_rules() {
	// SUBSCRIBE_OK with Resolved End = Some(6) (wire opt = 7)
	let ok_end_6: &[u8] = &[0, 11, 128, 0, 131, 232, 0, 0, 0, 3, 7, 0, 3];
	// SUBSCRIBE_OK with Resolved End = Some(7) (wire opt = 8)
	let ok_end_7: &[u8] = &[0, 11, 128, 0, 131, 232, 0, 0, 0, 3, 8, 0, 3];

	// Present Resolved End when End::None was requested -> PROTOCOL_VIOLATION
	let (f, _) = answered_with(Side::Client, Start::Latest, End::None, Mode::Payload, ok_end_6, false, &[]);
	assert_eq!(f, Closed(PROTOCOL_VIOLATION), "Resolved End on End::None");

	// Missing Resolved End when End::Key(5) (expects 6) was requested -> PROTOCOL_VIOLATION
	let (f, _) = answered_with(Side::Client, Start::Key(1), End::Key(5), Mode::Payload, OK, false, &[]);
	assert_eq!(f, Closed(PROTOCOL_VIOLATION), "Missing Resolved End on End::Key");

	// Mismatched Resolved End when End::Key(5) (expects 6, gets 7) -> PROTOCOL_VIOLATION
	let (f, _) = answered_with(Side::Client, Start::Key(1), End::Key(5), Mode::Payload, ok_end_7, false, &[]);
	assert_eq!(f, Closed(PROTOCOL_VIOLATION), "Mismatched Resolved End on End::Key");

	// Matching Resolved End = 6 for End::Key(5), End::BeforeKey(6), End::Time(5) -> Fine
	for end in [End::Key(5), End::BeforeKey(6), End::Time(5)] {
		let (f, _) = answered_with(Side::Client, Start::Key(1), end, Mode::Payload, ok_end_6, false, &[]);
		assert_eq!(f, Fine, "Matching Resolved End for {end:?}");
	}

	// Deleted SUBSCRIBE_SKIP (Type = 0x3) -> PROTOCOL_VIOLATION
	let (f, _) = answered(Side::Client, &[OK, &[3, 2, 1, 0]].concat(), &[]);
	assert_eq!(f, Closed(PROTOCOL_VIOLATION), "deleted SUBSCRIBE_SKIP 0x3");

	// SUBSCRIBE_DROP with End == Start, End < Start, and unknown Reason 0x2 -> PROTOCOL_VIOLATION
	let bad_drops: &[(&str, &[u8])] = &[
		("End == Start", &[2, 3, 5, 5, 0]),
		("End < Start", &[2, 3, 5, 4, 0]),
		("unknown Reason 0x2", &[2, 3, 4, 5, 2]),
	];
	for (name, drop_msg) in bad_drops {
		let (f, _) = answered(Side::Client, &[OK, drop_msg].concat(), &[]);
		assert_eq!(f, Closed(PROTOCOL_VIOLATION), "SUBSCRIBE_DROP {name}");
	}

	// Valid SUBSCRIBE_DROP Permanent (0) and Retryable (1) -> Fine
	let (f, notes) = answered(Side::Client, &[OK, &[2, 3, 4, 5, 0], &[2, 3, 6, 8, 1]].concat(), &[]);
	assert_eq!(f, Fine);
	assert!(notes.iter().any(|it| matches!(it, Note::Drop { source: 7, start: 4, end: 5, permanent: true })));
	assert!(notes.iter().any(|it| matches!(it, Note::Drop { source: 7, start: 6, end: 8, permanent: false })));

	// Bare FIN before SUBSCRIBE_END on open-ended non-Info subscription -> PROTOCOL_VIOLATION
	for mode in [Mode::Payload, Mode::Timing] {
		let (f, _) = answered_with(Side::Client, Start::Latest, End::None, mode, OK, true, &[]);
		assert_eq!(f, Closed(PROTOCOL_VIOLATION), "bare FIN on open-ended {mode:?}");
	}

	// Bare FIN on Mode::Info and bounded Payload -> Fine
	let (f, notes) = answered_with(Side::Client, Start::Latest, End::None, Mode::Info, OK, true, &[]);
	assert_eq!(f, Fine, "bare FIN on Mode::Info");
	assert!(notes.iter().any(|it| matches!(it, Note::Finish { source: 7, is_track_end: false, .. })));

	let (f, _) = answered_with(Side::Client, Start::Key(2), End::BeforeKey(6), Mode::Payload, ok_end_6, true, &[]);
	assert_eq!(f, Fine, "bare FIN on bounded Payload");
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
		("a drop", &[2, 3, 1, 2, 0], Closed(PROTOCOL_VIOLATION)),
		("another end", EMPTY, Closed(PROTOCOL_VIOLATION)),
		("half a message", &[2], Closed(PROTOCOL_VIOLATION)),
	] {
		for end in [END, EMPTY] {
			let (fate, notes) = answered(Side::Client, &[OK, end, more].concat(), &[]);
			assert_eq!(fate, expected, "{name}");
			assert!(notes.iter().any(|it| matches!(it, Note::Finish { source: 7, is_track_end: true, .. })), "{name}");
		}
	}
	let side = Side::Mesh { me: 1, peer: Some(5) };
	let (fate, _) = answered(side, &[OK, EMPTY, &[6, 3, 2, 7, 5]].concat(), &[]);
	assert_eq!(fate, Closed(PROTOCOL_VIOLATION), "a path");
}

/// An answer that ends within a message isn't all of it, unlike one that ends between two.
#[test]
fn answers_that_are_cut() {
	// SUBSCRIBE_OK with resolved_start=Some(1 -> 2), resolved_end=Some(2 -> 3), track_end=None, largest=Some(1 -> 2)
	const SUB_OK: &[u8] = &[0, 11, 128, 0, 131, 232, 0, 0, 0, 2, 3, 0, 2];
	const SYNCED: &[u8] = &[4, 0];
	let cases: [(&[u8], &[u8], bool); 5] = [
		(SUB_OK, &[2, 3, 1, 2, 0], false),
		(SUB_OK, &[2, 3, 1], true),
		(SUB_OK, &[2], true),
		(SYNCED, &[], false),
		(SYNCED, &[5], true),
	];
	for (answer, more, is_cut) in cases {
		let mut tap = Tap::new(Side::Client);
		let is_sub = answer == SUB_OK;
		let (path, track) = ("cam".to_string(), "video".to_string());
		let Did::Done(stream) = tap.take(if is_sub {
			Do::Subscribe {
				source: 7,
				path,
				track,
				start: Start::Key(1),
				end: End::BeforeKey(2),
				mode: Mode::Payload,
				order: Order::Ascending,
				priority: 0,
				max_delay: None,
			}
		} else {
			Do::Tracks { list: 7, path }
		}) else {
			panic!("refused")
		};
		tap.take(Do::Hear(In::Bytes { stream, bytes: [answer, more].concat(), is_last: true }));
		let last = tap.notes().pop();
		let expected = match last {
			Some(Note::Finish { source: 7, .. }) if is_sub => false,
			Some(Note::Failed { source: 7, .. }) if is_sub => true,
			Some(Note::ListOver { list: 7, code }) if !is_sub => code.is_some(),
			_ => panic!("it isn't over: {answer:?} {more:?} {:?}", fate(&tap.out())),
		};
		assert_eq!(expected, is_cut, "{answer:?} and {more:?}");
		assert!(tap.close(), "it leaked");
	}
}

/// A peer may ask for more groups than `MAX_SENDING` (256) at once over unified streaming SUBSCRIBE.
/// Every key in `[start, end)` is accounted for by uni GROUP streams + Prev + SUBSCRIBE_DROP.
#[test]
#[cfg_attr(miri, ignore = "hundreds of groups, which take Miri more than half an hour")]
fn a_long_limit_loses_nothing() {
	for (order, start) in [
		(Order::Ascending, Start::Key(1)),
		(Order::Descending, Start::Key(1)),
		(Order::Ascending, Start::Oldest),
		(Order::Descending, Start::Oldest),
	] {
		let mut node = Node::new(1, 1 << 20, true);
		node.take(Op::Publish(Track { max_age: None, deflate: false, ext: None }));
		for at in 0..320u64 {
			let key = 3 * at + 1;
			node.take(Op::Group { key });
			node.take(Op::Frame { key, piece: Piece { ts: key, bytes: vec![1], inflated: None, ext: None } });
			node.take(Op::End { key, state: State::Complete { end_ts: None } });
			node.take(Op::Skip { key: key + 1 });
		}
		node.take(Op::Connect { link: 5, side: Side::Server });
		node.take(Op::Allow { link: 5, is_allowed: true });
		node.out(5);
		let mut tap = Tap::new(Side::Client);
		let ask = Do::Subscribe {
			source: 7,
			path: "cam".into(),
			track: "video".into(),
			start,
			end: End::Latest,
			mode: Mode::Payload,
			order,
			priority: 0,
			max_delay: None,
		};
		assert!(matches!(tap.take(ask), Did::Done(_)));
		// Pump the two ends until bounded SUBSCRIBE finishes.
		let mut notes = Vec::new();
		for _ in 0..10_000 {
			let mut progressed = false;
			for out in tap.out() {
				progressed = true;
				match out {
					Out::Open { stream, is_bidi, .. } => {
						node.take(Op::Hear { link: 5, what: In::Open { stream: stream ^ 1, is_bidi } });
					}
					Out::Write { stream, bytes } => {
						node.take(Op::Hear { link: 5, what: In::Bytes { stream: stream ^ 1, bytes, is_last: false } });
					}
					Out::End { stream, code: None } => {
						node.take(Op::Hear { link: 5, what: In::Bytes { stream: stream ^ 1, bytes: vec![], is_last: true } });
					}
					_ => {}
				}
			}
			for out in node.out(5).0 {
				progressed = true;
				match out {
					Out::Open { stream, is_bidi, .. } => {
						tap.take(Do::Hear(In::Open { stream: stream ^ 1, is_bidi }));
					}
					Out::Write { stream, bytes } => {
						tap.take(Do::Hear(In::Bytes { stream: stream ^ 1, bytes, is_last: false }));
					}
					Out::End { stream, code: None } => {
						tap.take(Do::Hear(In::Bytes { stream: stream ^ 1, bytes: vec![], is_last: true }));
						node.take(Op::Acked { link: 5, stream });
					}
					Out::End { stream, code: Some(code) } => {
						tap.take(Do::Hear(In::Reset { stream: stream ^ 1, code }));
					}
					_ => {}
				}
			}
			notes.extend(tap.notes());
			if notes.iter().any(|it| matches!(it, Note::Finish { source: 7, .. })) {
				break;
			}
			if !progressed {
				node.take(Op::Advance(0));
			}
		}
		let (mut span, mut known, mut finished) = ((0, 0), std::collections::BTreeSet::new(), false);
		for note in notes {
			match note {
				Note::Opened { start: Some(s), end: Some(e), .. } => span = (s, e),
				Note::Open { key, prev, .. } => {
					let floor = match prev {
						Prev::Group(before) => before + 1,
						_ => 0,
					};
					known.extend(floor..=key);
				}
				Note::Drop { start, end, .. } => known.extend(start..end),
				Note::Finish { source: 7, .. } => finished = true,
				Note::Failed { source: 7, code } => panic!("failed with {code}"),
				_ => {}
			}
		}
		assert!(finished, "bounded SUBSCRIBE never finished ({order:?} from {start:?})");
		assert!(span.1 - span.0 > 300, "{span:?}");
		let lost: Vec<_> = (span.0..span.1).filter(|key| !known.contains(key)).collect();
		assert!(lost.is_empty(), "{lost:?} of {span:?}, {order:?} from {start:?}");
		assert!(tap.close() && node.close());
	}
}
