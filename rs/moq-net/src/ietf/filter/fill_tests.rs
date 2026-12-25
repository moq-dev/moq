use super::*;

const NEW: Version = Version::Draft22;

#[test]
fn fill_rejects_invalid_group_order() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let fill = Fill {
			group_order: Some(super::super::GroupOrder::Any),
			filter: None,
			range_filters: false,
		};
		let mut bytes = Vec::new();
		assert!(matches!(
			fill.param_encode(&mut Encoder::new(&mut bytes, version.into()), version),
			Err(EncodeError::Unsupported)
		));
	}
	let version = Version::Draft22;
	for value in [0, 3, 255] {
		let bytes = [3, 1, 0x22, value];
		let mut r = Decoder::new(&bytes, version.into());
		assert!(matches!(
			Fill::param_decode(&mut r, version),
			Err(DecodeError::InvalidValue)
		));
	}
	for value in [1, 2] {
		let bytes = [3, 1, 0x22, value];
		let mut r = Decoder::new(&bytes, version.into());
		assert_eq!(
			Fill::param_decode(&mut r, version).unwrap().group_order,
			Some(match value {
				1 => super::super::GroupOrder::Ascending,
				_ => super::super::GroupOrder::Descending,
			})
		);
	}
}

fn round_trip(fill: Fill, version: Version) -> Fill {
	let mut buf = Vec::new();
	fill.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
		.expect("encode");
	let mut bytes = bytes::Bytes::from(buf);
	let decoded = crate::coding::decode_buf(&mut bytes, version, Fill::param_decode).expect("decode");
	assert!(bytes.is_empty());
	decoded
}

/// The scope's value, without the length prefix FILL_PARAMETERS carries.
fn value(filter: Filter, version: Version) -> Vec<u8> {
	let fill = Fill {
		group_order: None,
		filter: Some(filter),
		range_filters: false,
	};
	let mut buf = Vec::new();
	fill.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
		.expect("encode");
	let mut bytes = bytes::Bytes::from(buf);
	crate::coding::decode_buf(&mut bytes, version, |r, _| Ok(r.bytes()?.to_vec())).expect("length prefix")
}

#[test]
fn round_trips() {
	for version in [Version::Draft20, NEW, Version::Draft23] {
		round_trips_on(version);
	}
}

/// Draft-23 (section 9.19.15) drops the length: the value is the Number of Parameters
/// and the Parameters, so whatever follows the last one belongs to the message.
#[test]
fn draft23_fill_is_counted_not_length_prefixed() {
	let fill = Fill {
		filter: Some(Filter::Relative(1)),
		group_order: None,
		range_filters: false,
	};
	let encode = |version: Version| {
		let mut buf = Vec::new();
		fill.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
			.expect("encode");
		buf
	};
	// count=1, type=0x21, Relative Start, StartGroup=1
	assert_eq!(encode(NEW), [0x04, 0x01, 0x21, 0x01, 0x01]);
	assert_eq!(encode(Version::Draft23), [0x01, 0x21, 0x01, 0x01]);

	let version = Version::Draft23;
	let wire = [0x01, 0x21, 0x01, 0x01, 0xEE];
	let mut r = Decoder::new(&wire, version.into());
	assert_eq!(Fill::param_decode(&mut r, version).unwrap(), fill);
	assert_eq!(r.rest(), [0xEE]);

	// The draft-22 spelling is not accepted in its place: 0x04 reads as four Parameters.
	let wire = [0x04, 0x01, 0x21, 0x01, 0x01];
	let mut r = Decoder::new(&wire, version.into());
	assert!(Fill::param_decode(&mut r, version).is_err());
}

fn round_trips_on(version: Version) {
	for filter in [
		// An omitted filter (inherit the subscription's) and an explicit zero-length
		// one (the whole track) are distinct spellings and must stay distinct.
		None,
		Some(Filter::Unfiltered),
		Some(Filter::Relative(1)),
		Some(Filter::Relative(3)),
		Some(Filter::Absolute {
			start: Location { group: 4, object: 0 },
			end: Some(EndLocation { group: 9, object: None }),
		}),
	] {
		for group_order in [
			None,
			Some(super::super::GroupOrder::Ascending),
			Some(super::super::GroupOrder::Descending),
		] {
			let fill = Fill {
				filter,
				group_order,
				range_filters: false,
			};
			assert_eq!(round_trip(fill, version), fill, "{version} {filter:?} {group_order:?}");
		}
	}
}

/// The canonical current-group join: an empty subscription filter paired with a fill
/// that starts one group back.
#[test]
fn current_group_join() {
	// count=1, type=0x21, Relative Start, StartGroup=1
	assert_eq!(value(Filter::Relative(1), NEW), vec![0x01, 0x21, 0x01, 0x01]);
}

/// Draft-20's nested LOCATION_FILTER is a Length and its field list.
#[test]
fn draft20_nested_filter_counts_its_fields() {
	let range = Filter::Absolute {
		start: Location { group: 128, object: 0 },
		end: Some(EndLocation {
			group: 130,
			object: None,
		}),
	};
	let version = Version::Draft20;
	assert_eq!(value(Filter::Relative(1), version), vec![0x01, 0x21, 0x01, 0x01]);
	assert_eq!(value(range, version), vec![0x01, 0x21, 0x04, 0x80, 0x80, 0x00, 0x02]);
	assert_eq!(value(Filter::Unfiltered, version), vec![0x01, 0x21, 0x00]);
}

/// The nested LOCATION_FILTER carries its type instead of a Length, and the
/// whole-track form the spec calls zero-length is type 0x00.
#[test]
fn draft22_nested_filter_carries_its_type() {
	let range = Filter::Absolute {
		start: Location { group: 128, object: 0 },
		end: Some(EndLocation {
			group: 130,
			object: None,
		}),
	};
	assert_eq!(value(range, NEW), vec![0x01, 0x21, 0x03, 0x80, 0x80, 0x00, 0x02]);
	assert_eq!(value(Filter::NextObject, NEW), vec![0x01, 0x21, 0x05]);
	assert_eq!(value(Filter::Unfiltered, NEW), vec![0x01, 0x21, 0x00]);
}

/// A parameter the draft does not allow inside the scope is a violation, not something
/// to skip past.
#[test]
fn rejects_a_disallowed_parameter() {
	let mut value = Vec::new();
	Encoder::new(&mut value, NEW.into()).varint(1u64).unwrap();
	Encoder::new(&mut value, NEW.into()).varint(0x10u64).unwrap(); // FORWARD, not allowed in a fill
	Encoder::new(&mut value, NEW.into()).varint(0).unwrap();

	let mut buf = Vec::new();
	Encoder::new(&mut buf, NEW.into()).bytes(&value).unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	assert!(crate::coding::decode_buf(&mut bytes, NEW, Fill::param_decode).is_err());
}

/// A uint8 parameter is one raw byte, so a priority of 128 or more would be read as a
/// multi-byte varint prefix and swallow the parameter after it.
#[test]
fn skips_a_uint8_whose_value_has_a_leading_one() {
	let mut value = Vec::new();
	Encoder::new(&mut value, NEW.into()).varint(2u64).unwrap();
	Encoder::new(&mut value, NEW.into()).varint(0x20u64).unwrap(); // SUBSCRIBER_PRIORITY
	Encoder::new(&mut value, NEW.into()).u8(0x80u8); // a raw byte, not a varint
	Encoder::new(&mut value, NEW.into()).varint(1u64).unwrap(); // delta to 0x21
	Filter::Relative(1)
		.param_encode(&mut Encoder::new(&mut value, NEW.into()), NEW)
		.unwrap();

	let mut buf = Vec::new();
	Encoder::new(&mut buf, NEW.into()).bytes(&value).unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	let fill = crate::coding::decode_buf(&mut bytes, NEW, Fill::param_decode).expect("decode");
	assert_eq!(fill.filter, Some(Filter::Relative(1)));
}

/// An allowed parameter we ignore still has to be consumed, or the keys after it
/// desync. Its own definition decides how many bytes that is.
/// OBJECTID_FILTER has an even id but is written with an explicit Length, so parity
/// would read its length byte as the whole value and desync everything after it.
#[test]
fn skips_a_length_prefixed_range_filter() {
	let mut value = Vec::new();
	Encoder::new(&mut value, NEW.into()).varint(2u64).unwrap();
	Encoder::new(&mut value, NEW.into()).varint(0x26u64).unwrap(); // OBJECTID_FILTER, length prefixed
	Encoder::new(&mut value, NEW.into())
		.bytes(&[0xAAu8, 0xBB, 0xCC])
		.unwrap();
	Encoder::new(&mut value, NEW.into()).varint(1u64).unwrap(); // delta to 0x27
	Encoder::new(&mut value, NEW.into()).bytes(&[0xDDu8]).unwrap(); // PRIORITY_FILTER

	let mut buf = Vec::new();
	Encoder::new(&mut buf, NEW.into()).bytes(&value).unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	let fill = crate::coding::decode_buf(&mut bytes, NEW, Fill::param_decode).expect("decode");
	assert_eq!(fill.filter, None, "no Location Filter in the scope means inherit");
	assert!(fill.range_filters, "a Range Filter's presence must be recorded");
}

#[test]
fn skips_allowed_parameters_it_ignores() {
	let mut value = Vec::new();
	Encoder::new(&mut value, NEW.into()).varint(2u64).unwrap();
	Encoder::new(&mut value, NEW.into()).varint(0x20u64).unwrap(); // SUBSCRIBER_PRIORITY, even: one varint
	Encoder::new(&mut value, NEW.into()).varint(42u64).unwrap();
	Encoder::new(&mut value, NEW.into()).varint(1u64).unwrap(); // delta to 0x21
	Filter::Relative(2)
		.param_encode(&mut Encoder::new(&mut value, NEW.into()), NEW)
		.unwrap();

	let mut buf = Vec::new();
	Encoder::new(&mut buf, NEW.into()).bytes(&value).unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	let fill = crate::coding::decode_buf(&mut bytes, NEW, Fill::param_decode).expect("decode");
	assert_eq!(fill.filter, Some(Filter::Relative(2)));
}

/// Only the Range Filters may appear more than once in a scope.
#[test]
fn rejects_a_repeated_parameter() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// A zero-length or type 0x00 Location Filter spells the whole track, except on draft-18.
		let filter: &[u8] = match version {
			Version::Draft18 => &[1, 2],
			_ => &[0],
		};
		for (key, value, repeats) in [
			(0x0A, [5].as_slice(), false),
			(0x20, &[5], false),
			(0x21, filter, false),
			(0x22, &[1], false),
			(0x25, &[1, 0], true),
			(0x26, &[1, 0], true),
			(0x27, &[1, 0], true),
			(0x28, &[1, 0], true),
		] {
			let decode = |count: u8| {
				let mut body = vec![count];
				for i in 0..count {
					body.push(if i == 0 { key } else { 0 });
					body.extend_from_slice(value);
				}
				if !Fill::counted(version) {
					body.insert(0, body.len() as u8);
				}
				Fill::param_decode(&mut Decoder::new(&body, version.into()), version)
			};
			decode(1).unwrap_or_else(|err| panic!("{version} {key:#x}: {err}"));
			match repeats {
				true => assert!(decode(2).unwrap().range_filters, "{version} {key:#x}"),
				false => assert!(matches!(decode(2), Err(DecodeError::Duplicate)), "{version} {key:#x}"),
			}
		}
	}
}
