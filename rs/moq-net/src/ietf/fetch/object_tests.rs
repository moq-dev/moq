use super::*;
use bytes::Buf as _;

const VERSION: Version = Version::Draft22;

fn round_trip(object: &FetchObject) -> (Vec<u8>, FetchObject) {
	let mut buf = Vec::new();
	object
		.encode(&mut Encoder::new(&mut buf, VERSION.into()), VERSION)
		.expect("encode");

	let mut bytes = bytes::Bytes::from(buf.to_vec());
	let decoded = crate::coding::decode_buf(&mut bytes, VERSION, |r, v| FetchObject::decode(r, v)).expect("decode");
	assert!(!bytes.has_remaining(), "the object header is fully consumed");

	(buf.to_vec(), decoded)
}

/// A fetch stream is read until a whole object header has arrived, so a properties
/// length the peer declares is refused at its prefix rather than buffered.
#[test]
fn oversized_properties_are_refused_at_the_prefix() {
	let mut wire = Vec::new();
	Encoder::new(&mut wire, VERSION.into())
		.varint(flag::PROPERTIES)
		.unwrap();
	Encoder::new(&mut wire, VERSION.into())
		.varint((super::super::group::MAX_OBJECT_EXTENSIONS + 1) as u64)
		.unwrap();

	let err = FetchObject::decode_slice(&wire, VERSION).unwrap_err();
	assert!(matches!(err, DecodeError::MessageTooLarge { .. }), "{err:?}");
}

/// The first Object carries absolute IDs and a priority, because "same as the prior
/// Object" has no prior to refer to. Byte-pinned: the flags declare exactly the fields
/// that follow, in wire order.
#[test]
fn the_first_object_spells_everything_out() {
	let object = FetchObject::Object {
		subgroup: FetchSubgroup::Zero,
		group: Some(4),
		object: Some(0),
		priority: Some(0),
		properties: Some(vec![0x02, 0x40]),
	};

	let (encoded, decoded) = round_trip(&object);
	assert_eq!(decoded, object);

	#[rustfmt::skip]
		let expected = vec![
			0x3C, // GROUP_ID | OBJECT_ID | PRIORITY | PROPERTIES, subgroup zero
			0x04, // group 4
			0x00, // object 0
			0x00, // priority
			0x02, 0x02, 0x40, // 2 bytes of properties
		];
	assert_eq!(encoded, expected);
}

/// Every later Object inherits the group, subgroup and priority, and its ID is the prior
/// one plus one, so only the properties go on the wire.
#[test]
fn a_later_object_inherits() {
	let object = FetchObject::Object {
		subgroup: FetchSubgroup::Zero,
		group: None,
		object: None,
		priority: None,
		properties: Some(vec![]),
	};

	let (encoded, decoded) = round_trip(&object);
	assert_eq!(decoded, object);
	assert_eq!(encoded, vec![0x20, 0x00]);
}

/// The two low bits spell the Subgroup ID rather than a presence bit, and the datagram
/// flag says there is none at all.
#[test]
fn the_subgroup_is_spelled_by_the_low_bits() {
	for subgroup in [
		FetchSubgroup::Zero,
		FetchSubgroup::Prior,
		FetchSubgroup::PriorPlusOne,
		FetchSubgroup::Explicit(9),
		FetchSubgroup::Datagram,
	] {
		let object = FetchObject::Object {
			subgroup,
			group: None,
			object: None,
			priority: None,
			properties: None,
		};
		assert_eq!(round_trip(&object).1, object, "{subgroup:?}");
	}
}

/// An End of Range is a named value rather than a set of flags, and its two IDs are
/// always present.
#[test]
fn an_end_of_range_carries_its_location() {
	for reason in [0x8C, 0x10C, 0x20C] {
		let object = FetchObject::EndOfRange {
			reason,
			group: 3,
			object: 7,
		};
		assert_eq!(round_trip(&object).1, object, "{reason:#x}");
	}
}

/// Every other value at or above 128 is undefined, and reading one as flags would
/// desync the rest of the stream.
#[test]
fn an_undefined_value_is_refused() {
	// 0x8D, one past End of Non-Existent Range, in the leading-ones form.
	let mut bytes = bytes::Bytes::from_static(&[0x80, 0x8D, 0x00, 0x00]);
	assert!(crate::coding::decode_buf(&mut bytes, VERSION, |r, v| FetchObject::decode(r, v)).is_err());
}

/// Each draft names its own End of Range markers, and refuses a later draft's both ways.
#[test]
fn an_end_of_range_is_gated_by_draft() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (reason, defined) in [
			(0x8C, true),
			(0x10C, true),
			(0x20C, version != Version::Draft18),
			(0x40C, version == Version::Draft23),
		] {
			let object = FetchObject::EndOfRange {
				reason,
				group: 3,
				object: 7,
			};
			let mut wire = Vec::new();
			let mut w = Encoder::new(&mut wire, version.into());
			for value in [reason, 3, 7] {
				w.varint(value).unwrap();
			}
			let mut encoded = Vec::new();
			let encode = object.encode(&mut Encoder::new(&mut encoded, version.into()), version);
			let decode = FetchObject::decode(&mut Decoder::new(&wire, version.into()), version);
			if defined {
				encode.unwrap();
				assert_eq!(encoded, wire, "{version} {reason:#x}");
				assert_eq!(decode.unwrap(), object, "{version} {reason:#x}");
			} else {
				assert!(
					matches!(encode, Err(EncodeError::InvalidState)),
					"{version} {reason:#x}"
				);
				assert!(
					matches!(decode, Err(DecodeError::InvalidValue)),
					"{version} {reason:#x}"
				);
			}
		}
	}
}
