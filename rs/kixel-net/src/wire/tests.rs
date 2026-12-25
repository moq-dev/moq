use std::time::Duration;

use bytes::Bytes;

use super::*;
use crate::{
	NodeId, Prefix, Prefixes, Rate,
	link::Service,
	route::{
		NodeName,
		node::{Attr, Claim},
		relay::{Hop, Offer},
	},
	stream::{Metadata, RefuseCode},
};

/// Decode the one message `bytes` hold.
fn decode<M: Message>(bytes: &[u8]) -> Result<M, DecodeError> {
	let mut buf = Decoder::new(bytes);
	let (typ, len) = frame::<M>(&mut buf)?;
	assert_eq!(buf.remaining(), len, "the test framed it wrong");
	M::decode(typ, buf)
}

/// Encode `msg` as `bytes`, and back.
#[track_caller]
fn golden<M: Message + PartialEq + std::fmt::Debug>(msg: M, bytes: &[u8]) {
	assert_eq!(msg.to_vec().unwrap(), bytes);
	assert_eq!(decode::<M>(bytes).unwrap(), msg);
}

/// `body` framed as the message of type `typ`.
fn typed(typ: u8, body: &[u8]) -> Vec<u8> {
	let mut out = vec![typ];
	let mut len = Encoder::default();
	len.varint(body.len() as u64);
	out.extend(len.into_inner());
	out.extend(body);
	out
}

fn node(id: u64) -> NodeId {
	NodeId::new(id).unwrap()
}

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

fn claim() -> Claim {
	Claim {
		item: Attr { epoch: 5, above: 1 },
		cost: 7,
		priority: -1,
		draining: true,
		unavailable: false,
		chain: vec![node(3)],
		marked: true,
	}
}

#[test]
fn varints_round_trip_at_every_length() {
	for shift in 0..64 {
		for value in [(1u64 << shift) - 1, 1 << shift, u64::MAX >> shift] {
			let mut out = Encoder::default();
			out.varint(value);
			let bytes = out.into_inner();
			assert_eq!(bytes.len(), varint_size(value), "{value:#x}");
			assert_eq!(Decoder::new(&bytes).varint(), Ok(value));
			for short in 0..bytes.len() {
				assert_eq!(Decoder::new(&bytes[..short]).varint(), Err(DecodeError::Short));
			}
		}
	}
	// A longer form than a value needs still reads as the value.
	assert_eq!(Decoder::new(&[0x80, 0x05]).varint(), Ok(5));
	assert_eq!(Decoder::new(&[0xff, 0, 0, 0, 0, 0, 0, 0, 9]).varint(), Ok(9));
}

#[test]
fn setup_layout() {
	golden(Setup::default(), &[1, 0]);
	let setup = Setup {
		node: Some(node(9)),
		path: Some("/a?b".to_owned()),
		cost: 3,
		priority: -128,
		credential: Some(Bytes::from_static(b"xyz")),
		services: [Service::Moq, Service::Stream].into(),
		probe: ProbeLevel::Increase,
		implementation: Some("a/1 é/2".to_owned()),
	};
	let bytes = [
		&[38, 8][..],
		&[1, 1, 9],
		&[2, 4, b'/', b'a', b'?', b'b'],
		&[3, 1, 3],
		&[4, 1, 0],
		&[5, 3, b'x', b'y', b'z'],
		&[6, 2, 0x10, 0x20],
		&[7, 1, 2],
		&[8, 8, b'a', b'/', b'1', b' ', 0xc3, 0xa9, b'/', b'2'],
	]
	.concat();
	golden(setup, &bytes);
}

/// How the protocol grows: whatever this build has never heard of reads as absent.
#[test]
fn setup_ignores_what_it_does_not_know() {
	let known = [&[1, 1, 9][..], &[6, 3, 0x10, 0x12, 0x20]].concat();
	let body = [&[4][..], &[0x60, 2, 1, 2], &known, &[0x7f, 0]].concat();
	let setup = Setup {
		node: Some(node(9)),
		services: [Service::Moq, Service::Stream].into(),
		..Setup::default()
	};
	let mut bytes = vec![body.len() as u8];
	bytes.extend(body);
	assert_eq!(decode::<Setup>(&bytes), Ok(setup));
}

/// An Implementation takes 1 to 1,024 bytes of UTF-8.
#[test]
fn setup_bounds_its_implementation() {
	let setup = |value: &[u8]| {
		let mut body = Encoder::default();
		body.varint(1);
		body.varint(8);
		body.blob(value);
		let body = body.into_inner();
		let mut out = Encoder::default();
		out.blob(&body);
		decode::<Setup>(&out.into_inner())
	};
	for len in [1, 1024] {
		let implementation = "x".repeat(len);
		assert_eq!(
			setup(implementation.as_bytes()).unwrap().implementation,
			Some(implementation)
		);
	}
	for refused in [&b""[..], &[b'x'; 1025], &[b'a', 0xff], &[0xc3]] {
		assert!(matches!(setup(refused), Err(DecodeError::Invalid(_))), "{refused:?}");
	}
}

#[test]
fn setup_refuses_nonsense() {
	let refused: [&[u8]; 14] = [
		// No body, a count past the end, and a tail.
		&[],
		&[2, 1, 1],
		&[0, 0],
		// The same parameter twice, known or not.
		&[2, 1, 1, 1, 1, 1, 1],
		&[2, 0x60, 0, 0x60, 0],
		// Node ID 0, a value cut short, and one with a tail.
		&[1, 1, 1, 0],
		&[1, 1, 0],
		&[1, 1, 2, 1, 1],
		// A relative path, one with a space, and one cut in an escape.
		&[1, 2, 1, b'a'],
		&[1, 2, 2, b'/', b' '],
		&[1, 2, 2, b'/', b'%'],
		// A zero cost, a priority of no bytes, an empty credential.
		&[1, 3, 1, 0],
		&[1, 4, 0],
		&[1, 5, 0],
	];
	for body in refused {
		let mut bytes = vec![body.len() as u8];
		bytes.extend(body);
		assert!(decode::<Setup>(&bytes).is_err(), "{body:?}");
	}
}

#[test]
fn auth_layout() {
	golden(Auth { credential: None }, &[0]);
	golden(
		Auth {
			credential: Some(Bytes::from_static(b"xy")),
		},
		&[2, b'x', b'y'],
	);
	let a = Prefixes::from("a".parse::<Prefix>().unwrap());
	let b = Prefixes::from("b".parse::<Prefix>().unwrap());
	let everything = Prefixes::from("".parse::<Prefix>().unwrap());
	golden(
		AuthReply::Ok {
			publish: a,
			subscribe: Prefixes::default(),
			dial: everything,
			accept: Prefixes::default(),
			push: b,
			listen: Prefixes::default(),
			expires: Some(1000),
		},
		&[0, 13, 1, 1, b'a', 0, 1, 0, 0, 1, 1, b'b', 0, 0x83, 0xe8],
	);
	golden(
		AuthReply::Error {
			code: 2,
			reason: "no".to_owned(),
		},
		&[1, 4, 2, 2, b'n', b'o'],
	);
}

#[test]
fn auth_replies_refuse_nonsense() {
	// An unknown type, too many prefixes, a tail, an Expires past 2^53, and a code past 32 bits.
	assert!(decode::<AuthReply>(&typed(2, &[])).is_err());
	assert!(decode::<AuthReply>(&typed(0, &[9, 0])).is_err());
	assert!(decode::<AuthReply>(&typed(0, &[0, 0, 0, 0, 0, 0, 0, 0])).is_err());
	assert!(decode::<AuthReply>(&typed(0, &[0, 0, 0, 0, 0, 0, 0xff, 1, 0, 0, 0, 0, 0, 0, 0])).is_err());
	assert!(decode::<AuthReply>(&typed(1, &[0xf1, 0, 0, 0, 0, 0])).is_err());
}

#[test]
fn control_layout() {
	golden(
		Goaway {
			uri: "u".to_owned(),
			timeout: Some(Duration::from_millis(4)),
		},
		&[3, 1, b'u', 5],
	);
	golden(
		Goaway {
			uri: String::new(),
			timeout: None,
		},
		&[2, 0, 0],
	);
	golden(Probe::default(), &[2, 0, 0]);
	let probe = Probe {
		bitrate: Some(Rate::from_bps(100)),
		rtt: Some(Duration::from_millis(20)),
	};
	golden(probe, &[2, 100, 20]);
}

#[test]
fn route_layout() {
	let claims = [5, 7, 1, 0b110, 127, 1, 3];
	let start = Route::Start {
		path: path("a/b"),
		identity: "i".parse().unwrap(),
		claim: claim(),
	};
	golden(
		start,
		&typed(0, &[&[3, b'a', b'/', b'b', 1, b'i', 0][..], &claims].concat()),
	);
	golden(Route::End { id: 4, lost: true }, &typed(1, &[4, 1]));
	golden(
		Route::Update { id: 4, claim: claim() },
		&typed(2, &[&[4][..], &claims].concat()),
	);
	golden(Route::Floor { route: 1, revision: 8 }, &typed(3, &[1, 8]));
	golden(Route::Synced { prefix: 2 }, &typed(4, &[2]));
	let request = Route::Request {
		remove: vec![0, 3],
		add: vec![(path("a"), true), (path(""), false)],
	};
	golden(request, &typed(5, &[2, 0, 3, 2, 1, b'a', 1, 0, 0]));
	golden(Route::Ok, &typed(6, &[]));
	let hop = |id, marked, session| Hop {
		node: NodeName {
			relay: node(id),
			marked,
		},
		session,
	};
	let offer = Offer {
		path: [hop(1, true, 6), hop(2, false, 7)].into_iter().collect(),
		draining: true,
		priority: 0,
		cost: 9,
		marked: false,
	};
	golden(Route::Offer(offer), &typed(7, &[2, 1, 1, 6, 2, 0, 7, 0b10, 128, 9]));
	golden(Route::OfferEnd { id: 5 }, &typed(8, &[5]));
	let dead = Route::Dead {
		hop: hop(1, false, 6),
		far: NodeName::new(node(2)),
	};
	golden(dead, &typed(9, &[1, 0, 6, 2, 0]));
}

#[test]
fn route_messages_refuse_nonsense() {
	let refused: [(u8, &[u8]); 15] = [
		// Unknown types, the first of them the DRAIN of `moq-lite-07`, well-formed there.
		(0x0a, &[2, 0]),
		(0x0b, &[]),
		// A tail, a flag of 2, and a field cut short.
		(6, &[0]),
		(1, &[4, 2]),
		(3, &[1]),
		// Counts past the end.
		(5, &[9, 0]),
		(5, &[0, 9, 0, 0]),
		// A route of no hops, of 33, through a marked relay, and with an unknown flag.
		(7, &[0, 0, 128, 1]),
		(7, &[33]),
		(7, &[2, 1, 0, 6, 2, 1, 7, 0, 128, 9]),
		(7, &[1, 1, 0, 6, 0b100, 128, 9]),
		// A claim with an unknown flag, of a path not normal, above the root, and by node 0.
		(2, &[0, 0, 0, 0, 0b1000, 128, 0]),
		(0, &[1, b'/', 1, b'i', 0, 0, 0, 0, 0, 128, 0]),
		(0, &[1, b'a', 1, b'i', 0, 0, 0, 2, 0, 128, 0]),
		(2, &[0, 0, 0, 0, 0, 128, 1, 0]),
	];
	for (typ, body) in refused {
		assert!(decode::<Route>(&typed(typ, body)).is_err(), "{typ:#x} {body:?}");
	}
}

#[test]
fn a_message_past_its_limit_is_refused_by_its_length_alone() {
	let mut head = Encoder::default();
	head.varint(MAX_MESSAGE as u64 + 1);
	let err = frame::<Setup>(&mut Decoder::new(&head.into_inner()));
	assert!(matches!(err, Err(DecodeError::Invalid(_))));
	let setup = Setup {
		credential: Some(vec![0; MAX_MESSAGE].into()),
		..Setup::default()
	};
	assert_eq!(setup.to_vec(), Err(EncodeError));
}

/// The largest watch a link takes, all of it replaced at once, fits one message.
#[test]
fn a_full_request_fits() {
	let segment = "x".repeat(MAX_PREFIX_BYTES / MAX_PREFIXES - 3 - 5);
	let add: Vec<_> = (0..MAX_PREFIXES)
		.map(|at| (path(&format!("{segment}{at:04}")), true))
		.collect();
	let bytes: usize = add.iter().map(|(path, _)| prefix_size(path)).sum();
	assert!(bytes <= MAX_PREFIX_BYTES && bytes > MAX_PREFIX_BYTES / 2);
	// IDs so far along that each takes the most bytes a varint does.
	let remove = (0..MAX_PREFIXES as u64).map(|at| u64::MAX - at).collect();
	Route::Request { remove, add }.to_vec().unwrap();
}

#[test]
fn a_header_names_a_service() {
	for (bytes, header) in [
		([0x20, 1], Some((Service::Moq, true))),
		([0x10, 0], Some((Service::Stream, false))),
		([0x30, 1], Some((Service::MoqPush, true))),
		([0x12, 0], None),
		([0x31, 0], None),
	] {
		let header = header.map(|(service, routing)| Header { service, routing });
		assert_eq!(Header::decode(&mut Decoder::new(&bytes)), Ok(header));
		if let Some(header) = header {
			let mut out = Encoder::default();
			header.encode(&mut out);
			assert_eq!(out.into_inner(), bytes);
		}
	}
	assert!(Header::decode(&mut Decoder::new(&[0x20, 2])).is_err());
}

/// AUTH_OK carries no prefix its reader would refuse, in any of its sets.
#[test]
fn a_grant_prefix_past_a_path_does_not_encode() {
	let prefix = |len: usize| crate::Prefixes::from("a".repeat(len).parse::<crate::Prefix>().unwrap());
	let reply = |len: usize, at: usize| {
		let [publish, subscribe, dial, accept, push, listen] =
			std::array::from_fn(|set| prefix(if set == at { len } else { 1 }));
		AuthReply::Ok {
			publish,
			subscribe,
			dial,
			accept,
			push,
			listen,
			expires: None,
		}
	};
	for at in 0..6 {
		assert!(reply(Path::MAX_BYTES, at).to_vec().is_ok());
		assert!(reply(Path::MAX_BYTES + 1, at).to_vec().is_err());
	}
}

/// `body` framed as a message without a type.
fn untyped(body: &[u8]) -> Vec<u8> {
	typed(0, body).split_off(1)
}

fn dial() -> Dial {
	Dial {
		path: path("a/b"),
		identity: None,
		node: None,
		protocol: String::new(),
		metadata: Ok(None),
	}
}

#[test]
fn dial_layout() {
	golden(dial(), &untyped(&[3, b'a', b'/', b'b', 0, 0, 0, 0, 0]));
	let full = Dial {
		identity: Some("i".parse().unwrap()),
		node: Some(NodeName {
			relay: node(7),
			marked: true,
		}),
		protocol: "ssh".to_owned(),
		metadata: Metadata::new([("user", "al"), ("org", "")]).map(Some),
		..dial()
	};
	let entries = [3, 3, b'o', b'r', b'g', 0, 4, b'u', b's', b'e', b'r', 2, b'a', b'l'];
	golden(
		full,
		&untyped(
			&[
				&[3, b'a', b'/', b'b', 1, b'i', 0, 7, 1, 3, b's', b's', b'h'][..],
				&entries,
			]
			.concat(),
		),
	);
	// Nobody known, which is not the same as nothing said.
	let nobody = Dial {
		metadata: Ok(Some(Metadata::default())),
		..dial()
	};
	golden(nobody, &untyped(&[3, b'a', b'/', b'b', 0, 0, 0, 0, 1]));

	golden(Verdict::Accept, &typed(0, &[]));
	golden(Verdict::Refuse(RefuseCode::NO_CAPACITY), &typed(1, &[3]));
	golden(
		Verdict::Refuse(RefuseCode(u32::MAX)),
		&typed(1, &[0xf0, 0xff, 0xff, 0xff, 0xff]),
	);
}

#[test]
fn dials_refuse_nonsense() {
	let protocol = [&[0, 0, 0, 0, 0x81, 1][..], &[b'x'; 257], &[0]].concat();
	let identity = [&[0, 0x81, 1][..], &[b'x'; 257], &[0, 0, 0, 0]].concat();
	let refused: [&[u8]; 8] = [
		&[],
		// A path not normal, an Identity minted of nothing, a flag of 2, a node flag of 2, and a
		// field cut short.
		&[1, b'/', 0, 0, 0, 0, 0],
		&[0, 0, 1, 0, 0, 0],
		&[0, 1, b'i', 2, 0, 0, 0],
		&[0, 0, 0, 7, 2, 0, 0],
		&[0, 0, 0, 7],
		// Past what an Identity and a protocol hold.
		&identity,
		&protocol,
	];
	for body in refused {
		assert!(decode::<Dial>(&untyped(body)).is_err(), "{body:?}");
	}
	for (typ, body) in [
		(0, &[0][..]),
		(1, &[]),
		(1, &[0xf1, 0, 0, 0, 0]),
		(1, &[0, 0]),
		(2, &[]),
	] {
		assert!(decode::<Verdict>(&typed(typ, body)).is_err(), "{typ} {body:?}");
	}
	let long = Dial {
		protocol: "x".repeat(MAX_PROTOCOL + 1),
		..dial()
	};
	assert_eq!(long.to_vec(), Err(EncodeError));
}

#[test]
fn datagram_dial_layout() {
	let datagram = DialDatagram {
		flow: 300,
		max: 1200,
		dial: dial(),
	};
	let body = [0x81, 0x2c, 0x84, 0xb0, 3, b'a', b'/', b'b', 0, 0, 0, 0, 0];
	golden(datagram, &untyped(&body));
	golden(DatagramVerdict::Accept(3), &typed(0, &[3]));
	golden(DatagramVerdict::Accept(MAX_DATAGRAM), &typed(0, &[0xc0, 0xff, 0xff]));
	golden(DatagramVerdict::Refuse(RefuseCode::NO_CAPACITY), &typed(1, &[3]));

	// A size past what any transport carries, one missing, and one with more after it.
	let long: &[u8] = &[0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0];
	for body in [long, &[0], &[]] {
		assert!(decode::<DialDatagram>(&untyped(body)).is_err(), "{body:?}");
	}
	for (typ, body) in [(0, &long[1..4]), (0, &[]), (0, &[3, 0]), (1, &[]), (2, &[3])] {
		assert!(decode::<DatagramVerdict>(&typed(typ, body)).is_err(), "{typ} {body:?}");
	}
}

/// Metadata that breaks a rule spoils its own dial, which still decodes, and never the link.
#[test]
fn bad_metadata_spoils_one_dial() {
	let string = |bytes: &[u8]| {
		let mut out = Encoder::default();
		out.blob(bytes);
		out.into_inner()
	};
	let entry = |key: &[u8], value: &[u8]| [string(key), string(value)].concat();
	let many = |count: u8| {
		(0..count).fold(vec![count + 1], |mut out, at| {
			out.extend(entry(&[b'a' + at / 26, b'a' + at % 26], b""));
			out
		})
	};
	let big = |len: usize| [vec![2], entry(b"k", &vec![b'v'; len])].concat();
	let decoded = |entries: &[u8]| {
		let bytes = untyped(&[&[0, 0, 0, 0, 0][..], entries].concat());
		decode::<Dial>(&bytes).unwrap().metadata
	};
	for good in [many(64), big(4095)] {
		assert!(matches!(decoded(&good), Ok(Some(_))));
	}
	let bad = [
		// No count, one past the end, one past the limit, a value cut short, and a tail.
		vec![],
		vec![3, 1, b'k', 0],
		many(65),
		vec![2, 1, b'k', 2, b'v'],
		vec![1, 0],
		vec![0, 0],
		// A byte past the limit, the same key twice, none, a control character, and not UTF-8.
		big(4096),
		[vec![3], entry(b"k", b"1"), entry(b"k", b"2")].concat(),
		[vec![2], entry(b"", b"v")].concat(),
		[vec![2], entry(b"k", b"a\nb")].concat(),
		[vec![2], entry(b"k", &[0xff])].concat(),
	];
	for bad in bad {
		assert!(decoded(&bad).is_err(), "{bad:?}");
	}
}
