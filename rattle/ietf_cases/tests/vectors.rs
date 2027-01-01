//! Bytes that the tests of `rs/moq-net/src/ietf` name, so the two agree on what is on the wire.

mod air;

use air::{DRAFTS, few};
use ietf_cases::{What, again, fault};

const SUBSCRIBE: u8 = 0x03;
const SUBSCRIBE_OK: u8 = 0x04;
const REQUEST_ERROR: u8 = 0x05;
const REQUEST_OK: u8 = 0x07;
const TRACK_STATUS: u8 = 0x0d;
const FETCH: u8 = 0x16;
const FETCH_OK: u8 = 0x18;
const SUBSCRIBE_NAMESPACE: u8 = 0x50;

const PROTOCOL_VIOLATION: u64 = 0x3;
const KEY_VALUE_FORMATTING_ERROR: u64 = 0x6;
const AUTH_TOKEN_CACHE_OVERFLOW: u64 = 0x13;
const UNKNOWN_AUTH_TOKEN_ALIAS: u64 = 0x17;

/// The request 1 for `live` and `video`, up to its parameters.
const LIVE: &[u8] = b"\x01\x01\x04live\x05video";

fn message(draft: u64, kind: u8, body: &[u8]) -> Vec<u8> {
	let len = body.len() as u16;
	let len = match len {
		_ if draft < 23 => len.to_be_bytes().to_vec(),
		0..0x80 => vec![len as u8],
		_ => (len | 0x8000).to_be_bytes().to_vec(),
	};
	[&[kind], &len[..], body].concat()
}

/// Reads a message and writes the same again.
#[track_caller]
fn same(draft: u64, kind: u8, body: &[u8]) {
	let bytes = message(draft, kind, body);
	assert_eq!(fault(&bytes, draft), None, "draft {draft}: {body:x?}");
	assert_eq!(again(What::Message, &bytes, draft, draft), Some(bytes), "draft {draft}");
}

#[track_caller]
fn reads(draft: u64, kind: u8, body: &[u8]) {
	assert_eq!(
		fault(&message(draft, kind, body), draft),
		None,
		"draft {draft}: {body:x?}"
	);
}

#[track_caller]
fn closes(draft: u64, kind: u8, body: &[u8], code: u64) {
	assert_eq!(
		fault(&message(draft, kind, body), draft),
		Some((true, code)),
		"draft {draft}: {body:x?}"
	);
}

/// `subscribe/tests.rs`: LARGEST_OBJECT is a bare location, with a group of any size, and GROUP_ORDER is a property and no
/// parameter.
#[test]
fn subscribe_ok() {
	for draft in few(DRAFTS) {
		same(draft, SUBSCRIBE_OK, &[42, 1, 0x09, 0x09, 0x03]);
		same(draft, SUBSCRIBE_OK, &[0x04, 1, 0x09, 0x05, 0x00]);
		same(draft, SUBSCRIBE_OK, &[0x04, 1, 0x09, 0x81, 0xab, 0x00]);
		same(draft, SUBSCRIBE_OK, &[42, 0, 0x22, 0x02]);
		same(draft, SUBSCRIBE_OK, &[42, 0, 0x0e, 37]);
		closes(draft, SUBSCRIBE_OK, &[42, 1, 0x22, 0x02], PROTOCOL_VIOLATION);
	}
}

/// `subscribe/tests.rs`, `filter/tests.rs` and `filter/fill_tests.rs`: how each draft spells which objects.
#[test]
fn filters() {
	let subscribe = |params: &[u8]| [LIVE, params].concat();
	// Draft 18 has a length and a tag.
	same(18, SUBSCRIBE, &subscribe(&[1, 0x21, 1, 0x02]));
	same(18, SUBSCRIBE, &subscribe(&[1, 0x21, 1, 0x01]));
	same(18, SUBSCRIBE, &subscribe(&[1, 0x21, 3, 0x03, 12, 4]));
	same(18, SUBSCRIBE, &subscribe(&[1, 0x21, 4, 0x04, 12, 4, 8]));
	closes(18, SUBSCRIBE, &subscribe(&[1, 0x21, 2, 0x80, 0xfa]), PROTOCOL_VIOLATION);
	// Draft 20 counts bytes, and how many fields there are says which one it is.
	for value in [
		&[0u8, 0][..],
		&[0],
		&[1],
		&[7, 3],
		&[7, 3, 2],
		&[7, 3, 2, 4],
		&[0x80, 0x80],
	] {
		same(
			20,
			SUBSCRIBE,
			&subscribe(&[&[1, 0x21, value.len() as u8][..], value].concat()),
		);
	}
	closes(
		20,
		SUBSCRIBE,
		&subscribe(&[1, 0x21, 5, 0, 0, 0, 0, 0]),
		PROTOCOL_VIOLATION,
	);
	// Since draft 22 it has a type, and no length.
	for draft in [22, 23] {
		for value in [
			&[0x05][..],
			&[0x01, 0x01],
			&[0x01, 0x80, 0x80],
			&[0x02, 7, 3],
			&[0x02, 0, 0],
			&[0x03, 7, 3, 2],
			&[0x04, 7, 3, 2, 4],
		] {
			same(draft, SUBSCRIBE, &subscribe(&[&[1, 0x21][..], value].concat()));
		}
		for kind in [0x06, 0x3f] {
			closes(draft, SUBSCRIBE, &subscribe(&[1, 0x21, kind, 0, 0]), PROTOCOL_VIOLATION);
		}
	}
	// The parameters of a fill are in it, counted, and up to draft 22 with their length before that.
	let fill = |value: &[u8]| subscribe(&[&[1, 0x23][..], value].concat());
	same(20, SUBSCRIBE, &fill(&[4, 1, 0x21, 1, 1]));
	same(22, SUBSCRIBE, &fill(&[4, 1, 0x21, 1, 1]));
	same(22, SUBSCRIBE, &fill(&[7, 1, 0x21, 3, 0x80, 0x80, 0, 2]));
	same(23, SUBSCRIBE, &fill(&[1, 0x21, 1, 1]));
	closes(18, SUBSCRIBE, &fill(&[4, 1, 0x21, 1, 1]), PROTOCOL_VIOLATION);
	closes(23, SUBSCRIBE, &fill(&[4, 1, 0x21, 1, 1]), PROTOCOL_VIOLATION);
	// FORWARD isn't one of them, and no order is 3.
	closes(22, SUBSCRIBE, &fill(&[3, 1, 0x10, 1]), PROTOCOL_VIOLATION);
	for order in [0, 3] {
		closes(22, SUBSCRIBE, &fill(&[3, 1, 0x22, order]), PROTOCOL_VIOLATION);
	}
}

/// `fetch/tests.rs`.
#[test]
fn fetches() {
	let fetch = |params: &[u8]| [LIVE, params].concat();
	#[rustfmt::skip]
	let every = [
		0x07, // Number of Parameters
		0x03, 0x03, 0x03, 0x00, 0xaa, // AUTHORIZATION TOKEN
		0x07, 0x64, // FILL_TIMEOUT
		0x16, 0x40, // SUBSCRIBER_PRIORITY
		0x01, 0x03, 0x80, 0x80, 0x00, 0x02, // LOCATION_FILTER
		0x01, 0x01, // GROUP_ORDER
		0x04, 0x02, 0x00, 0x05, // OBJECTID_FILTER
		0x0f, 0x00, // INCLUDE_PROPERTIES
	];
	reads(22, FETCH, &fetch(&every));
	same(22, FETCH, &fetch(&[2, 0x20, 0x80, 0x02, 0x02]));
	same(22, FETCH, &fetch(&[3, 0x20, 0x80, 0x02, 0x02, 0x13, 0x00]));
	// Draft 18 names a subscription instead, and has no filters.
	let joining = |params: &[u8]| [&[1, 2, 3, 0], params].concat();
	same(18, FETCH, &joining(&[0]));
	same(18, FETCH, &joining(&[1, 3, 3, 3, 0, 0xaa]));
	reads(18, FETCH, &joining(&[1, 0x0a, 0x20]));
	closes(18, FETCH, &joining(&[1, 0x25, 0]), PROTOCOL_VIOLATION);
	// The answer is one of its own up to draft 22.
	for draft in [18, 20, 22] {
		same(draft, FETCH_OK, &[0, 5, 3, 0]);
	}
	same(23, REQUEST_OK, &[1, 0x09, 5, 3]);
	reads(23, REQUEST_OK, &[2, 0x08, 5, 0x01, 7, 0]);
	closes(23, REQUEST_OK, &[1, 0x22, 1], PROTOCOL_VIOLATION);
}

/// `request/tests.rs`, `track/tests.rs` and `subscribe_namespace/tests.rs`.
#[test]
fn other_messages() {
	for draft in few(DRAFTS) {
		reads(draft, REQUEST_OK, &[1, 0x08, 5]);
		same(draft, REQUEST_OK, &[1, 0x09, 5, 3]);
		same(draft, REQUEST_ERROR, &[0x10, 0, 2, b'n', b'o']);
		same(draft, SUBSCRIBE_NAMESPACE, &[0, 0, 0]);
	}
	let details = [
		0x10, 0, 2, b'n', b'o', 0x01, 0x03, 0, 0, 0, // REDIRECT
		0x01, 0x07, 0x00, 0x09, // UNSUPPORTED_PROPERTY, twice
	];
	reads(23, REQUEST_ERROR, &details);
	closes(23, REQUEST_ERROR, &details[..7], PROTOCOL_VIOLATION);
	closes(22, REQUEST_ERROR, &details, PROTOCOL_VIOLATION);
	let status = [LIVE, &[2, 3, 3, 3, 0, 0xaa, 0x32, 0]].concat();
	same(22, TRACK_STATUS, &status);
	// INCLUDE_PROPERTIES is newer than draft 18.
	closes(18, TRACK_STATUS, &status, PROTOCOL_VIOLATION);
}

/// `token/tests.rs`: a credential has to be there by value.
#[test]
fn tokens() {
	for draft in few(DRAFTS) {
		let subscribe = |token: &[u8]| [LIVE, &[1, 3, token.len() as u8], token].concat();
		same(draft, SUBSCRIBE, &subscribe(&[3, 0x81, 0x2c, 0x00, 0xff]));
		same(draft, SUBSCRIBE, &subscribe(&[3, 0]));
		closes(draft, SUBSCRIBE, &subscribe(&[1, 7, 0, 1]), AUTH_TOKEN_CACHE_OVERFLOW);
		for alias in [0, 2] {
			closes(draft, SUBSCRIBE, &subscribe(&[alias, 7]), UNKNOWN_AUTH_TOKEN_ALIAS);
		}
		for bad in [&[][..], &[3], &[1], &[1, 7], &[0], &[2], &[2, 7, 0], &[4, 0]] {
			closes(draft, SUBSCRIBE, &subscribe(bad), KEY_VALUE_FORMATTING_ERROR);
		}
	}
}

/// `datagram/tests.rs`.
#[test]
fn datagrams() {
	for draft in few(DRAFTS) {
		let read = |bytes: &[u8]| again(What::Datagram, bytes, draft, draft);
		let whole = b"\x07\x03\x2a\x07\x02\x10\x05hello";
		assert!(read(whole).is_some(), "draft {draft}");
		let status = [0x20, 1, 2, 0, 128, 0];
		assert!(read(&status).is_some(), "draft {draft}");
		for bad in [
			&[0x22, 1, 2, 3, 4][..],
			&[0x10, 1, 2, 3, 4],
			&[0x40, 1, 2, 3, 4],
			&[0x05, 1, 2, 0, 0, b'x'],
			&[0x21, 1, 2, 0, 0, 2, 0x10, 5, 3],
		] {
			assert_eq!(read(bad), None, "draft {draft}: {bad:x?}");
		}
	}
}

/// `fetch/object_tests.rs`.
#[test]
fn fetched_objects() {
	let read = |draft: u64, rest: &[u8]| {
		let bytes = [&[5, 1], rest].concat();
		again(What::Fetch, &bytes, draft, draft)
	};
	for draft in few(DRAFTS) {
		// All is spelled out, and then all but the properties is as it was.
		let first = [0x3c, 4, 0, 0, 2, 0x02, 0x40, 1, b'a'];
		assert!(read(draft, &first).is_some(), "draft {draft}");
		assert!(
			read(draft, &[&first[..], &[0x20, 0, 1, b'b']].concat()).is_some(),
			"draft {draft}"
		);
		// End of Range, and what no draft has.
		for (flags, first, is_there) in [
			([0x80, 0x8c], 18, true),
			([0x81, 0x0c], 18, true),
			([0x82, 0x0c], 20, true),
			([0x84, 0x0c], 23, true),
			([0x80, 0x8d], 18, false),
			([0x80, 0x82], 18, false),
		] {
			let bytes = [flags[0], flags[1], 3, 7];
			assert_eq!(
				read(draft, &bytes).is_some(),
				is_there && draft >= first,
				"draft {draft}: {flags:x?}"
			);
		}
		// The marks for the end of a group and of the track are new in draft 23, and end something.
		assert_eq!(
			read(draft, &[&first[..], &[0x80, 0x80]].concat()).is_some(),
			draft == 23
		);
		assert_eq!(read(draft, &[0x80, 0x80]), None);
		// The first object says its priority, even after a range.
		let late = [
			0x81,
			0x0c,
			3,
			7,
			0x1c,
			if draft == 23 { 0 } else { 4 },
			0,
			0x80,
			1,
			b'a',
		];
		let as_is = [&[5, 1], &late[..]].concat();
		assert_eq!(read(draft, &late), Some(as_is), "draft {draft}");
	}
}

/// `properties/tests.rs`.
#[test]
fn properties() {
	for draft in few(DRAFTS) {
		let read = |bytes: &[u8]| again(What::Track, bytes, draft, draft);
		let as_is = |bytes: &[u8]| assert_eq!(read(bytes).as_deref(), Some(bytes), "draft {draft}: {bytes:x?}");
		as_is(&[]);
		as_is(&[0x30, 0x01]);
		assert_eq!(read(&[0x30, 0x00]), Some(vec![]));
		// What is sealed stays as it is.
		as_is(&[0x0b, 0x02, 0x30, 0x01]);
		// LOC's TIMESCALE of 48000 and the ID_TIMESCALE of 1000.
		as_is(&[0x08, 0xc0, 0xbb, 0x80, 0xc4, 0x0b, 0x68, 0x83, 0xe8]);
		as_is(&[0x08, 0xc0, 0xbb, 0x80]);
		// 0x0b and 0x3801 have a meaning for others.
		as_is(&[0x0b, 0x02, 0x02, 42, 0xb7, 0xf6, 2, b'h', b'i']);
		for bad in [
			&[0x30, 0x02][..],
			&[0x0b, 0x02, 0x30, 0x02],
			&[0x0b, 0x02, 0x0b, 0x00],
			&[0x0b, 0x02, 0x30, 0x01, 0x25, 0x01],
			&[0x22, 0x00],
			// A priority is a byte.
			&[0x0e, 0x81, 0x00],
		] {
			assert_eq!(read(bad), None, "draft {draft}: {bad:x?}");
		}
	}
}

/// `message/tests.rs`: the length has two bytes, and is an integer of any size since draft 23.
#[test]
fn lengths() {
	let long = [LIVE, &[1, 3, 0x81, 0x00, 3, 0], &[7; 254]].concat();
	for draft in few(DRAFTS) {
		same(draft, SUBSCRIBE, &long);
	}
	// More than a message may have, which is wrong before the rest of it is here.
	assert_eq!(
		fault(&[SUBSCRIBE, 0xc1, 0x00, 0x00], 23),
		Some((true, PROTOCOL_VIOLATION))
	);
	assert_eq!(fault(&[SUBSCRIBE, 0xc0, 0xff, 0xff], 23), None);
}

/// The numbers of the messages that both implementations share.
#[test]
fn registry() {
	let known = rattle_test_support::fixture!("vectors/protocol/ietf.json");
	let kinds = [
		"SUBSCRIBE",
		"SUBSCRIBE",
		"TRACK_STATUS",
		"FETCH",
		"FETCH",
		"PUBLISH_NAMESPACE",
		"SUBSCRIBE_NAMESPACE",
		"PUBLISH",
		"REQUEST_UPDATE",
	];
	for draft in few(DRAFTS) {
		for (kind, name) in kinds.iter().enumerate() {
			let first = ietf_cases::request(kind as u8, 2, draft)[0];
			assert!(known.contains(&format!("\"{name}\": {first}")), "draft {draft}: {name}");
		}
	}
}

/// What a relay says of a track is what holds for its own copy of that.
#[test]
fn restated_properties() {
	for draft in few(DRAFTS) {
		let read = |bytes: &[u8]| again(What::Facts, bytes, draft, draft);
		// It sends the newest group first.
		assert_eq!(read(&[]), Some(vec![0x22, 2]), "draft {draft}");
		assert_eq!(read(&[0x22, 1]), Some(vec![0x22, 2]), "draft {draft}");
		// MAX_CACHE_DURATION goes for the newest group too, and nobody here passes on a NEW_GROUP_REQUEST.
		assert_eq!(read(&[0x04, 0, 0x2c, 1]), Some(vec![0x22, 2]), "draft {draft}");
		assert_eq!(read(&[0x0e, 7]), Some(vec![0x0e, 7, 0x14, 2]), "draft {draft}");
		// Nor may anybody take that out of what the publisher sealed.
		assert_eq!(read(&[0x0b, 2, 0x30, 1]), None, "draft {draft}");
		let sealed = read(&[0x0b, 2, 0x30, 0]);
		assert_eq!(sealed, Some(vec![0x0b, 2, 0x30, 0, 0x17, 2]), "draft {draft}");
	}
}

/// `subscribe_tracks/tests.rs`, and the PUBLISH that answers.
#[test]
fn track_lists() {
	const PUBLISH: &[u8] = b"\x01\x01\x03cam\x05video\x09";
	for draft in few(DRAFTS) {
		let still = if draft == 23 { [0x11, 1] } else { [0x10, 0] };
		same(draft, 0x51, &[b"\x00\x01\x03cam\x01", &still[..]].concat());
		same(draft, 0x0f, b"\x01\x01a\x05video");
		same(draft, 0x1d, &[PUBLISH, &[1], &still, &[0x30, 1]].concat());
		same(draft, 0x1d, &[PUBLISH, &[1, 0x09, 4, 2]].concat());
		// Only draft 23 says to which list it belongs.
		let of = message(draft, 0x1d, &[PUBLISH, &[1, 0x36, 7]].concat());
		let violation = Some((true, 0x3));
		assert_eq!(
			fault(&of, draft),
			if draft == 23 { None } else { violation },
			"draft {draft}"
		);
		// Draft 18 has the subscription's parameters elsewhere.
		let wish = message(draft, 0x1d, &[PUBLISH, &[1, 0x20, 7]].concat());
		assert_eq!(
			fault(&wish, draft),
			if draft == 18 { violation } else { None },
			"draft {draft}"
		);
	}
}
