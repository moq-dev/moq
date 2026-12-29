//! What a publisher says of a track and of each object, which nodes in between carry without knowing what it is. A viewer of the
//! same draft gets all of it as it was, and one of another draft only what means the same there.

mod air;

use air::{Air, CHAT, DRAFTS, How, Join, Piece, VIDEO, few, piece, untimed};

const VIDEO_FRAME_MARKING: u64 = 0x09;
const IMMUTABLE: u64 = 0x0b;
const AUDIO_LEVEL: u64 = 0x0c;
const VIDEO_CONFIG: u64 = 0x0d;
/// Nobody ever gave these a meaning. An even one has a number and an odd one bytes.
const NUMBER: u64 = 0x9998;
const BYTES: u64 = 0x9999;

/// An integer as these drafts write it: as many bytes follow the first one as that has leading ones.
fn varint(value: u64) -> Vec<u8> {
	let Some(len) = (1..=8).find(|len| value < 1 << (7 * len)) else {
		return [&[0xff], &value.to_be_bytes()[..]].concat();
	};
	let mut bytes = value.to_be_bytes()[8 - len..].to_vec();
	bytes[0] |= (0xff00u16 >> (len - 1)) as u8;
	bytes
}

#[derive(Clone)]
enum Value {
	Number(u64),
	Bytes(Vec<u8>),
}

fn list(pairs: &[(u64, Value)]) -> Vec<u8> {
	let mut bytes = Vec::new();
	let mut last = 0;
	for (key, value) in pairs {
		bytes.extend(varint(key - last));
		last = *key;
		match value {
			Value::Number(value) => bytes.extend(varint(*value)),
			Value::Bytes(value) => {
				bytes.extend(varint(value.len() as u64));
				bytes.extend(value);
			}
		}
	}
	bytes
}

fn number(key: u64, value: u64) -> (u64, Value) {
	(key, Value::Number(value))
}

fn bytes(key: u64, value: &[u8]) -> (u64, Value) {
	(key, Value::Bytes(value.to_vec()))
}

/// The `ext` of a track in this draft.
fn track(draft: u64, pairs: &[(u64, Value)]) -> Vec<u8> {
	[varint(0xff00_0000 + draft), list(pairs)].concat()
}

/// A track, its objects, and what another draft gets of each.
struct Sample {
	track: Vec<(u64, Value)>,
	track_left: Vec<(u64, Value)>,
	/// Properties, and those that are left.
	objects: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

fn sample() -> Sample {
	let known = [bytes(VIDEO_FRAME_MARKING, &[7, 8]), number(AUDIO_LEVEL, 200)];
	let sealed = bytes(IMMUTABLE, &list(&[number(AUDIO_LEVEL, 3)]));
	// A part of it can't go, or its seal breaks.
	let secret = bytes(IMMUTABLE, &list(&[number(AUDIO_LEVEL, 3), bytes(BYTES, b"x")]));
	let custom = [number(NUMBER, 1 << 40), bytes(BYTES, b"anything")];
	let some = |pairs: Vec<(u64, Value)>| list(&pairs);
	Sample {
		track: [vec![secret.clone(), bytes(VIDEO_CONFIG, b"avcC")], custom.to_vec()].concat(),
		track_left: vec![bytes(VIDEO_CONFIG, b"avcC")],
		objects: vec![
			(some(known.to_vec()), Some(some(known.to_vec()))),
			(
				some(vec![
					known[0].clone(),
					sealed.clone(),
					known[1].clone(),
					custom[1].clone(),
				]),
				Some(some(vec![known[0].clone(), sealed, known[1].clone()])),
			),
			(
				some(vec![secret.clone(), known[1].clone()]),
				Some(some(vec![known[1].clone()])),
			),
			(some(custom.to_vec()), None),
			(some(vec![secret]), None),
		],
	}
}

#[test]
fn integers_are_as_in_the_drafts() {
	assert_eq!(varint(0x7f), [0x7f]);
	assert_eq!(varint(200), [0x80, 200]);
	assert_eq!(varint(0x40b5a), [0xc4, 0x0b, 0x5a]);
	assert_eq!(varint(0xff00_0012), [0xf0, 0xff, 0, 0, 0x12]);
	assert_eq!(varint(1 << 62), [0xff, 0x40, 0, 0, 0, 0, 0, 0, 0]);
	assert_eq!(varint(1 << 50), [0xfe, 4, 0, 0, 0, 0, 0, 0]);
}

fn pieces(sample: &Sample, is_same: bool) -> Vec<Piece> {
	let mut pieces = Vec::new();
	for (at, (all, left)) in sample.objects.iter().enumerate() {
		let ext = if is_same { Some(all) } else { left.as_ref() };
		pieces.push(piece(at as u64, &[at as u8; 3], ext.map(Vec::as_slice)));
	}
	pieces.push(piece(9, b"none", None));
	pieces
}

/// Every draft on one side and every draft on the other, with relays that speak other protocols in between.
fn routes() -> impl Iterator<Item = (u64, u64, u64, Vec<How>)> {
	let ends = few(DRAFTS).flat_map(|from| few(DRAFTS).map(move |to| (from, to)));
	ends.flat_map(|(from, to)| {
		let (a, b) = (How::Draft(from), How::Draft(to));
		[
			vec![a, b],
			vec![a, How::Native, b],
			vec![How::Native, a, How::Native, b],
		]
		.into_iter()
		.enumerate()
		.map(move |(at, hops)| (from * 100 + to * 10 + at as u64, from, to, hops))
	})
}

#[test]
fn groups_keep_their_properties() {
	let sample = sample();
	for (dice, from, to, hops) in routes() {
		let name = format!("{hops:?}, dice {dice}");
		let is_same = from == to;
		let last = hops.len() as u64;
		let mut air = Air::row(dice, &hops);
		let mut shape = untimed();
		shape.ext = Some(track(from, &sample.track));
		air.make(VIDEO, shape);
		air.publish();
		let sent: Vec<Piece> = pieces(&sample, true)
			.into_iter()
			.map(|it| Piece { ts: 0, ..it })
			.collect();
		let expected: Vec<Piece> = pieces(&sample, is_same)
			.into_iter()
			.map(|it| Piece { ts: 0, ..it })
			.collect();
		// One that a viewer fetches, one that it joins in, and one that comes live.
		let at = |pieces: &[Piece], key: u64| -> Vec<Piece> {
			pieces.iter().map(|it| Piece { ts: key, ..it.clone() }).collect()
		};
		air.group(0, &at(&sent, 0));
		air.open(1);
		for frame in &at(&sent, 1)[..3] {
			air.write(1, frame.clone());
		}
		let reader = air.read(last, Join::Oldest, None);
		air.run();
		for frame in &at(&sent, 1)[3..] {
			air.write(1, frame.clone());
		}
		air.end(1, air::Finish::Whole { end_ts: None });
		air.group(2, &at(&sent, 2));
		air.finish();
		air.run();
		air.is_fine();
		let body = air.got(reader);
		assert_eq!(body.keys(), [0, 1, 2], "{name}");
		for key in 0..3 {
			assert_eq!(body.groups[&key].frames, at(&expected, key), "{name}");
		}
		let left = if is_same {
			track(from, &sample.track)
		} else {
			track(to, &sample.track_left)
		};
		assert_eq!(air.shape(last, VIDEO).unwrap().ext, Some(left), "{name}");
		air.close();
	}
}

#[test]
fn datagrams_keep_their_properties() {
	let sample = sample();
	for (dice, from, to, hops) in routes() {
		let name = format!("{hops:?}, dice {dice}");
		let is_same = from == to;
		let last = hops.len() as u64;
		let mut air = Air::row(dice, &hops);
		let mut shape = untimed();
		shape.ext = Some(track(from, &sample.track));
		air.make(CHAT, shape);
		air.publish();
		let reader = air.listen(last);
		air.run();
		for datagram in pieces(&sample, true) {
			air.send(datagram);
			air.run();
		}
		air.is_fine();
		assert_eq!(air.got(reader).datagrams, pieces(&sample, is_same), "{name}");
		let left = if is_same {
			track(from, &sample.track)
		} else {
			track(to, &sample.track_left)
		};
		assert_eq!(air.shape(last, CHAT).unwrap().ext, Some(left), "{name}");
		air.close();
	}
}

/// What some other protocol put there means nothing to moq-transport, and isn't taken for something else.
#[test]
fn a_foreign_ext_stays_out() {
	for draft in few(DRAFTS) {
		let mut air = Air::row(draft, &[How::Native, How::Draft(draft)]);
		let mut shape = untimed();
		shape.ext = Some(vec![0xff; 9]);
		air.make(VIDEO, shape);
		air.publish();
		air.group(0, &[piece(0, b"a", Some(&[0x0c, 1]))]);
		let reader = air.read(2, Join::Oldest, None);
		air.run();
		air.is_fine();
		assert_eq!(air.got(reader).groups[&0].frames, [piece(0, b"a", None)]);
		assert_eq!(air.shape(2, VIDEO).unwrap().ext, Some(track(draft, &[])));
		air.close();
	}
}

/// There is room for 4 KiB of what a track says of itself. One with more isn't carried, rather than cut short.
#[test]
fn a_track_has_only_so_much_to_say() {
	for draft in few(DRAFTS) {
		for (len, fits) in [(4000, true), (4096, false)] {
			let pairs = [bytes(BYTES, &vec![5; len])];
			let ext = ietf_cases::track_ext(&list(&pairs), draft);
			assert_eq!(ext, fits.then(|| track(draft, &pairs)), "draft {draft}, {len}");
		}
	}
}
