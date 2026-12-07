use super::*;

const OLD: Version = Version::Draft18;
const FIELDS: Version = Version::Draft20;
const TYPED: Version = Version::Draft22;

fn round_trip(filter: Filter, version: Version) -> Filter {
	let mut buf = Vec::new();
	filter
		.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
		.expect("encode");
	let mut bytes = bytes::Bytes::from(buf);
	let decoded = crate::coding::decode_buf(&mut bytes, version, Filter::param_decode).expect("decode");
	assert!(bytes.is_empty(), "parameter left trailing bytes");
	decoded
}

/// The value bytes, without the length prefix a parameter carries.
fn value(filter: Filter, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	filter
		.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
		.expect("encode");
	let mut bytes = bytes::Bytes::from(buf);
	crate::coding::decode_buf(&mut bytes, version, |r, _| Ok(r.bytes()?.to_vec())).expect("length prefix")
}

#[test]
fn draft20_field_counts() {
	// The number of fields present is what selects the meaning, so pin the bytes.
	assert_eq!(value(Filter::NextObject, FIELDS), vec![0x00, 0x00]);
	assert_eq!(value(Filter::Relative(0), FIELDS), vec![0x00]);
	assert_eq!(value(Filter::Relative(1), FIELDS), vec![0x01]);
	assert_eq!(
		value(
			Filter::Absolute {
				start: Location { group: 7, object: 3 },
				end: None
			},
			FIELDS
		),
		vec![0x07, 0x03]
	);
	// End is a delta from the start group, not an absolute group id.
	assert_eq!(
		value(
			Filter::Absolute {
				start: Location { group: 7, object: 3 },
				end: Some(EndLocation { group: 9, object: None })
			},
			FIELDS
		),
		vec![0x07, 0x03, 0x02]
	);
}

/// Draft-17 replaced QUIC's varint with a leading-1-bits one. They agree below 64, so a
/// wrong codec stays invisible until group or object ids grow past that.
#[test]
fn draft20_uses_leading_ones_varints_above_63() {
	// 128 is 0x80_80 with leading ones, and 0x40_80 with the QUIC form.
	assert_eq!(value(Filter::Relative(128), FIELDS), vec![0x80, 0x80]);
	assert_eq!(round_trip(Filter::Relative(128), FIELDS), Filter::Relative(128));

	let wide = Filter::Absolute {
		start: Location { group: 300, object: 64 },
		end: None,
	};
	assert_eq!(round_trip(wide, FIELDS), wide);
}

#[test]
fn draft20_round_trips() {
	for filter in [
		Filter::Unfiltered,
		Filter::NextObject,
		Filter::Relative(0),
		Filter::Relative(5),
		Filter::Absolute {
			start: Location { group: 12, object: 0 },
			end: None,
		},
		Filter::Absolute {
			start: Location { group: 12, object: 4 },
			end: Some(EndLocation {
				group: 20,
				object: None,
			}),
		},
	] {
		assert_eq!(round_trip(filter, FIELDS), filter, "{filter:?}");
	}
}

/// Absolute {0, 0} open ended is defined as equivalent to unfiltered, so it must not
/// collide with the two-zero-field spelling of NextObject.
#[test]
fn draft20_absolute_origin_is_unfiltered() {
	let origin = Filter::Absolute {
		start: Location::default(),
		end: None,
	};
	assert!(value(origin, FIELDS).is_empty());
	assert_eq!(round_trip(origin, FIELDS), Filter::Unfiltered);
	assert_ne!(value(origin, FIELDS), value(Filter::NextObject, FIELDS));
}

/// The fourth field bounds the last object in the end group. Dropping it on decode
/// would let a publisher deliver past the Location the subscriber asked for.
#[test]
fn draft20_keeps_the_end_object() {
	let bounded = Filter::Absolute {
		start: Location { group: 7, object: 3 },
		end: Some(EndLocation {
			group: 9,
			object: Some(4),
		}),
	};
	assert_eq!(value(bounded, FIELDS), vec![0x07, 0x03, 0x02, 0x04]);
	assert_eq!(round_trip(bounded, FIELDS), bounded);

	// Three fields leave the end group whole, which is a different filter.
	let whole = Filter::Absolute {
		start: Location { group: 7, object: 3 },
		end: Some(EndLocation { group: 9, object: None }),
	};
	assert_eq!(value(whole, FIELDS), vec![0x07, 0x03, 0x02]);
	assert_ne!(round_trip(bounded, FIELDS), whole);
}

#[test]
fn draft20_rejects_too_many_fields() {
	let mut buf = Vec::new();
	Encoder::new(&mut buf, FIELDS.into()).bytes(&[0u8; 5]).unwrap();
	let mut bytes = bytes::Bytes::from(buf);
	assert!(crate::coding::decode_buf(&mut bytes, FIELDS, Filter::param_decode).is_err());
}

#[test]
fn draft18_uses_tags() {
	assert_eq!(value(Filter::NextObject, OLD), vec![tag::LARGEST_OBJECT as u8]);
	assert_eq!(value(Filter::Relative(0), OLD), vec![tag::NEXT_GROUP as u8]);
	for filter in [
		Filter::NextObject,
		Filter::Relative(0),
		Filter::Absolute {
			start: Location { group: 12, object: 4 },
			end: None,
		},
		Filter::Absolute {
			start: Location { group: 12, object: 4 },
			end: Some(EndLocation {
				group: 20,
				object: None,
			}),
		},
	] {
		assert_eq!(round_trip(filter, OLD), filter, "{filter:?}");
	}
}

/// Draft-18's AbsoluteRange ends on a group, so an object bound cannot be expressed.
/// Widening the range silently would deliver objects the subscriber excluded.
#[test]
fn draft18_cannot_bound_the_end_object() {
	let mut buf = Vec::new();
	let bounded = Filter::Absolute {
		start: Location { group: 7, object: 0 },
		end: Some(EndLocation {
			group: 9,
			object: Some(4),
		}),
	};
	assert!(
		bounded
			.param_encode(&mut Encoder::new(&mut buf, OLD.into()), OLD)
			.is_err()
	);
}

/// Draft-18 has a tag per case and none of them mean "two groups back", so refuse
/// rather than silently sending a nearby filter the peer would honor.
#[test]
fn draft18_cannot_name_a_relative_group() {
	let mut buf = Vec::new();
	assert!(
		Filter::Relative(2)
			.param_encode(&mut Encoder::new(&mut buf, OLD.into()), OLD)
			.is_err()
	);
}

#[test]
fn rejects_a_backwards_range() {
	let backwards = Filter::Absolute {
		start: Location { group: 9, object: 0 },
		end: Some(EndLocation { group: 4, object: None }),
	};
	for version in [OLD, FIELDS, TYPED, Version::Draft23] {
		let mut buf = Vec::new();
		assert!(
			backwards
				.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
				.is_err(),
			"{version}"
		);
	}
}

/// The whole parameter value as it sits on the wire, which from draft-22 has no Length.
fn raw(filter: Filter, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	filter
		.param_encode(&mut Encoder::new(&mut buf, version.into()), version)
		.expect("encode");
	buf
}

fn decode_raw(bytes: &[u8], version: Version) -> Result<(Filter, usize), DecodeError> {
	let mut r = Decoder::new(bytes, version.into());
	let filter = Filter::param_decode(&mut r, version)?;
	Ok((filter, r.remaining()))
}

/// Draft-22 section 9.20.9: a Location Filter Type, then only the fields it names.
#[test]
fn draft22_carries_the_type() {
	let start = Location { group: 7, object: 3 };
	for (filter, bytes) in [
		(Filter::Unfiltered, vec![0x00]),
		(Filter::Relative(1), vec![0x01, 0x01]),
		(Filter::Absolute { start, end: None }, vec![0x02, 0x07, 0x03]),
		(
			Filter::Absolute {
				start,
				end: Some(EndLocation { group: 9, object: None }),
			},
			vec![0x03, 0x07, 0x03, 0x02],
		),
		(
			Filter::Absolute {
				start,
				end: Some(EndLocation {
					group: 9,
					object: Some(4),
				}),
			},
			vec![0x04, 0x07, 0x03, 0x02, 0x04],
		),
		(Filter::NextObject, vec![0x05]),
		// The type says absolute, so {0, 0} no longer has to borrow the unfiltered spelling.
		(
			Filter::Absolute {
				start: Location::default(),
				end: None,
			},
			vec![0x02, 0x00, 0x00],
		),
	] {
		assert_eq!(raw(filter, TYPED), bytes, "{filter:?}");
		assert_eq!(decode_raw(&bytes, TYPED).unwrap(), (filter, 0), "{filter:?}");
	}
}

/// With no Length, the type alone says where the value ends, so the parameter after it
/// must be left untouched.
#[test]
fn draft22_reads_only_the_named_fields() {
	assert_eq!(decode_raw(&[0x05, 0x22, 0x01], TYPED).unwrap(), (Filter::NextObject, 2));
	assert_eq!(
		decode_raw(&[0x01, 0x01, 0x22, 0x01], TYPED).unwrap(),
		(Filter::Relative(1), 2)
	);
}

/// Draft-17 replaced QUIC's varint with a leading-1-bits one. They agree below 64, so a
/// wrong codec stays invisible until group or object ids grow past that.
#[test]
fn draft22_uses_leading_ones_varints_above_63() {
	// 128 is 0x80_80 with leading ones, and 0x40_80 with the QUIC form.
	assert_eq!(raw(Filter::Relative(128), TYPED), vec![0x01, 0x80, 0x80]);
	assert_eq!(
		decode_raw(&[0x01, 0x80, 0x80], TYPED).unwrap(),
		(Filter::Relative(128), 0)
	);
}

#[test]
fn draft22_rejects_an_unknown_type() {
	for kind in [0x06u8, 0x3f] {
		assert!(matches!(
			decode_raw(&[kind, 0x00, 0x00], TYPED),
			Err(DecodeError::InvalidValue)
		));
	}
}
