use proptest::prelude::*;

use super::*;
use crate::{coding::varint::Form, track::Order};

fn encode<T: Encode<Version>>(msg: &T) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode(&mut Encoder::new(&mut buf, Form::Quic), Version::Kixel)
		.unwrap();
	buf
}

fn decode<T: for<'a> Decode<'a, Version>>(bytes: &[u8]) -> Result<T, DecodeError> {
	let mut r = Decoder::new(bytes, Form::Quic);
	let msg = T::decode(&mut r, Version::Kixel)?;
	assert!(r.is_empty(), "bytes left over");
	Ok(msg)
}

fn publish() -> Publish {
	Publish {
		path: Path::new("a/b").unwrap(),
		track: "t".to_owned(),
		identity: "me".parse().unwrap(),
		epoch: 5,
		listener: None,
		node: None,
		priority: 0,
		max_age: None,
		timescale: None,
		id: 9,
		metadata: Ok(None),
	}
}

/// The layouts the draft gives, byte by byte.
#[test]
fn messages_are_laid_out_as_the_draft_says() {
	let named = Metadata::new([("user", "al")]).unwrap();
	for (metadata, tail) in [
		(None, &b"\x00"[..]),
		(Some(Metadata::default()), b"\x01"),
		(Some(named), b"\x02\x04user\x02al"),
	] {
		let body = [&b"\x03a/b\x01t\x02me\x00\x05\x00\x00\x00\x80\x00\x00\x09"[..], tail].concat();
		let sent = Publish {
			metadata: Ok(metadata),
			..publish()
		};
		assert_eq!(encode(&sent), [&[body.len() as u8][..], &body].concat());
	}

	let tune = Tune::default()
		.with_priority(1)
		.with_max_delay(Duration::from_millis(5));
	assert_eq!(encode(&tune), [3, 0x81, encode(&tune)[2], 6]);
	assert_eq!(encode(&Answer::Ok(tune)), [&[0][..], &encode(&tune)].concat());
	assert_eq!(encode(&Answer::Refuse(RefuseCode::UNINTERESTED)), [1, 1, 5]);
	assert_eq!(encode(&Report::End(7)), [0, 1, 7]);
	assert_eq!(encode(&Report::Drop(9)), [1, 1, 9]);
}

/// Entries that break a rule spoil what is said of the publisher, and nothing else of the message.
#[test]
fn bad_metadata_spoils_one_publish() {
	let whole = encode(&publish());
	// All but the length ahead of it, and the count that ends it.
	let head = &whole[1..whole.len() - 1];
	for tail in [
		&[][..],
		&[0, 0],
		&[2],
		&[2, 1, b'k'],
		&[2, 0, 1, b'v'],
		&[3, 1, b'k', 0, 1, b'k', 0],
		&[2, 1, b'k', 1, 0xff],
		&[2, 1, b'k', 1, b'\n'],
		&[0xff; 9],
	] {
		let bytes = [&[(head.len() + tail.len()) as u8][..], head, tail].concat();
		let got = decode::<Publish>(&bytes).unwrap();
		assert!(got.metadata.is_err(), "{tail:?}");
		let rest = Publish {
			metadata: Ok(None),
			..got
		};
		assert_eq!(rest, publish(), "{tail:?}");
	}
}

#[test]
fn an_unknown_answer_or_report_is_malformed() {
	assert!(decode::<Answer>(&[2, 1, 0]).is_err());
	// A code past 32 bits.
	let mut wide = Vec::new();
	Encoder::new(&mut wide, Form::Quic).varint(1 << 32).unwrap();
	let refuse = [&[1, wide.len() as u8][..], &wide].concat();
	assert!(decode::<Answer>(&refuse).is_err());
	assert!(decode::<Report>(&[2, 1, 0]).is_err());
	assert!(
		decode::<Report>(&[0, 2, 1, 0]).is_err(),
		"a message longer than its number"
	);
}

fn millis() -> impl Strategy<Value = Option<Duration>> {
	proptest::option::of((0..1u64 << 40).prop_map(Duration::from_millis))
}

proptest! {
	#[test]
	fn a_publish_survives_the_wire(
		(epoch, id) in (0..1u64 << 60, 0..1u64 << 60),
		minted in any::<bool>(),
		listener in proptest::option::of(("[a-z]{1,9}", any::<bool>())),
		node in proptest::option::of((1..1u64 << 50, any::<bool>())),
		priority in any::<i8>(),
		max_age in millis(),
		scale in proptest::option::of(1..1u64 << 30),
		metadata in proptest::option::of(proptest::collection::btree_map("[a-zé]{1,99}", "[a-zé]{0,99}", 0..9)),
	) {
		let sent = Publish {
			identity: crate::identity::decoded("who", minted).unwrap(),
			epoch,
			listener: listener.map(|(name, minted)| crate::identity::decoded(&name, minted).unwrap()),
			node: node.map(|(relay, marked)| NodeName { relay: crate::NodeId::new(relay).unwrap(), marked }),
			priority,
			max_age,
			timescale: scale.map(|scale| Timescale::new(scale).unwrap()),
			id,
			metadata: Ok(metadata.map(|entries| Metadata::new(entries).unwrap())),
			..publish()
		};
		prop_assert_eq!(decode::<Publish>(&encode(&sent)).unwrap(), sent);
	}

	#[test]
	fn an_answer_survives_the_wire(priority in any::<i8>(), ascending in any::<bool>(), max_delay in millis(), code in any::<u32>()) {
		let order = if ascending { Order::Ascending } else { Order::Descending };
		let tune = Tune { priority, order, max_delay };
		for sent in [Answer::Ok(tune), Answer::Refuse(RefuseCode(code))] {
			prop_assert_eq!(decode::<Answer>(&encode(&sent)).unwrap(), sent);
		}
	}

	#[test]
	fn a_report_survives_the_wire(number in 0..1u64 << 62) {
		for sent in [Report::End(number), Report::Drop(number)] {
			prop_assert_eq!(decode::<Report>(&encode(&sent)).unwrap(), sent);
		}
	}

	/// No bytes at all make it panic.
	#[test]
	fn garbage_is_refused_politely(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
		let _ = Publish::decode(&mut Decoder::new(&bytes, Form::Quic), Version::Kixel);
		let _ = Answer::decode(&mut Decoder::new(&bytes, Form::Quic), Version::Kixel);
		let _ = Report::decode(&mut Decoder::new(&bytes, Form::Quic), Version::Kixel);
		let _ = Tune::decode(&mut Decoder::new(&bytes, Form::Quic), Version::Kixel);
	}
}
