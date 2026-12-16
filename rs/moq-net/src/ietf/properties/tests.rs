use super::*;

#[test]
fn test_skip_empty_properties() {
	let mut buf = bytes::Bytes::new();
	assert_eq!(
		crate::coding::decode_buf(&mut buf, Version::Draft18, Properties::decode).unwrap(),
		Properties::default()
	);
}

#[test]
fn test_skip_varint_property() {
	// Even type (0x02 = DELIVERY_TIMEOUT), varint value
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x02u64).unwrap(); // delta type
	Encoder::new(&mut buf, Version::Draft18.into()).varint(5000u64).unwrap(); // value
	let mut bytes = bytes::Bytes::from(buf);
	crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).unwrap();
	assert!(bytes.is_empty());
}

#[test]
fn test_skip_bytes_property() {
	// Odd type (0x0B = IMMUTABLE_PROPERTIES), length-prefixed
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x0Bu64).unwrap(); // delta type
	Encoder::new(&mut buf, Version::Draft18.into()).varint(3u64).unwrap(); // length
	buf.extend_from_slice(&[0x03, 0x01, 0x2A]); // sealed type 0x03, one byte
	let mut bytes = bytes::Bytes::from(buf);
	crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).unwrap();
	assert!(bytes.is_empty());
}

#[test]
fn test_skip_multiple_properties() {
	let mut buf = Vec::new();
	// First: type 0x02 (even), varint value
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x02u64).unwrap();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(1000u64).unwrap();
	// Second: delta = 0x02 → abs type 0x04 (even), varint value
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x02u64).unwrap();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(2000u64).unwrap();
	// Third: delta = 0x07 → abs type 0x0B (odd), length-prefixed
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x07u64).unwrap();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(2u64).unwrap();
	buf.extend_from_slice(&[0x02, 0x2A]); // sealed type 0x02 = 42

	let mut bytes = bytes::Bytes::from(buf);
	crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).unwrap();
	assert!(bytes.is_empty());
}

#[test]
fn test_round_trip() {
	let properties = Properties {
		unknown: Default::default(),
		max_cache_duration: None,
		timescale: Some(Timescale::MICRO),
		priority: Some(37),
		group_order: Some(GroupOrder::Descending),
		dynamic_groups: true,
		compress: false,
	};

	let mut buf = Vec::new();
	properties
		.encode(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();

	let mut bytes = bytes::Bytes::from(buf);
	assert_eq!(
		crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).unwrap(),
		properties
	);
	assert!(bytes.is_empty());
}

#[test]
fn publisher_priority_is_bounded_to_a_byte() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut buf = Vec::new();
		Encoder::new(&mut buf, version.into()).varint(0x0eu64).unwrap();
		Encoder::new(&mut buf, version.into()).varint(256u64).unwrap();
		assert!(matches!(
			crate::coding::decode_buf(&mut bytes::Bytes::from(buf), version, Properties::decode),
			Err(DecodeError::InvalidValue)
		));
	}
}

/// Only Ascending and Descending are defined, so 0x0 is a malformed message rather than
/// a "publisher decides".
#[test]
fn test_rejects_zero_group_order() {
	let mut buf = Vec::new();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0x22u64).unwrap();
	Encoder::new(&mut buf, Version::Draft18.into()).varint(0).unwrap();

	let mut bytes = bytes::Bytes::from(buf);
	assert!(crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).is_err());
}

/// The group order property is delta-encoded against the timescale that precedes it,
/// so it has to survive the timescale being absent.
#[test]
fn test_round_trip_group_order_only() {
	let properties = Properties {
		unknown: Default::default(),
		dynamic_groups: false,
		compress: false,
		max_cache_duration: None,
		timescale: None,
		priority: None,
		group_order: Some(GroupOrder::Descending),
	};

	let mut buf = Vec::new();
	properties
		.encode(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
		.unwrap();

	let mut bytes = bytes::Bytes::from(buf);
	assert_eq!(
		crate::coding::decode_buf(&mut bytes, Version::Draft18, Properties::decode).unwrap(),
		properties
	);
	assert!(bytes.is_empty());
}

fn decode_draft22(pairs: &[u8]) -> Result<Properties, DecodeError> {
	crate::coding::decode_buf(
		&mut bytes::Bytes::from(pairs.to_vec()),
		Version::Draft22,
		Properties::decode,
	)
}

/// DYNAMIC_GROUPS holds 0 or 1, and the draft closes the session over anything else.
#[test]
fn dynamic_groups_is_a_boolean() {
	assert!(decode_draft22(&[0x30, 0x01]).unwrap().dynamic_groups);
	assert!(!decode_draft22(&[0x30, 0x00]).unwrap().dynamic_groups);
	assert!(!decode_draft22(&[]).unwrap().dynamic_groups);
	assert!(matches!(decode_draft22(&[0x30, 0x02]), Err(DecodeError::InvalidValue)));
}

/// A processor searches Immutable Properties too, with the same validation.
#[test]
fn dynamic_groups_inside_immutable_properties() {
	// 0x0b, length 2: { 0x30 = 1 }
	assert!(decode_draft22(&[0x0b, 0x02, 0x30, 0x01]).unwrap().dynamic_groups);
	assert!(matches!(
		decode_draft22(&[0x0b, 0x02, 0x30, 0x02]),
		Err(DecodeError::InvalidValue)
	));
	// Immutable Properties nested inside Immutable Properties is malformed.
	assert!(decode_draft22(&[0x0b, 0x02, 0x0b, 0x00]).is_err());
	// One value: the property cannot appear both mutable and sealed.
	assert!(decode_draft22(&[0x0b, 0x02, 0x30, 0x01, 0x25, 0x01]).is_err());
}

/// Only support is written: an absent property already means 0.
#[test]
fn dynamic_groups_is_written_only_when_supported() {
	let mut buf = Vec::new();
	Properties {
		dynamic_groups: true,
		compress: false,
		..Default::default()
	}
	.encode(&mut Encoder::new(&mut buf, Version::Draft22.into()), Version::Draft22)
	.unwrap();
	assert_eq!(buf, [0x30, 0x01]);

	let mut buf = Vec::new();
	Properties::default()
		.encode(&mut Encoder::new(&mut buf, Version::Draft22.into()), Version::Draft22)
		.unwrap();
	assert!(buf.is_empty());
}

/// Every draft declares the timescale as ID_TIMESCALE (0x40B70), and LOC's TIMESCALE
/// (0x08) stays an opaque property that times nothing.
#[test]
fn id_timescale_on_every_draft() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut loc = Vec::new();
		let w = &mut Encoder::new(&mut loc, version.into());
		w.varint(0x08u64).unwrap();
		w.varint(48_000u64).unwrap();
		let mut block = loc.clone();
		let w = &mut Encoder::new(&mut block, version.into());
		w.varint(TIMESCALE - 0x08).unwrap();
		w.varint(1000u64).unwrap();

		let (properties, written) = round_trip(version, &block);
		assert_eq!(properties.timescale, Some(Timescale::MILLI), "{version}");
		assert_eq!(
			properties.unknown,
			vec![Property {
				id: 0x08,
				value: Value::Int(48_000),
			}],
			"{version}"
		);
		assert_eq!(written, block, "{version}");

		// 0x08 alone leaves the track untimed.
		let (properties, _) = round_trip(version, &loc);
		assert_eq!(properties.timescale, None, "{version}");
	}
}

fn round_trip(version: Version, block: &[u8]) -> (Properties, Vec<u8>) {
	let properties = crate::coding::decode_buf(&mut Bytes::copy_from_slice(block), version, |r, v| {
		Properties::decode(r, v)
	})
	.unwrap_or_else(|err| panic!("{version}: {err}"));
	let mut buf = Vec::new();
	properties
		.encode(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	(properties, buf)
}

/// Unknown properties, Immutable Properties among them, are written back as they arrived,
/// in order among the ones we write ourselves.
#[test]
fn unknown_properties_round_trip() {
	let version = Version::Draft22;
	// 0x02 = 5000, 0x0b = { 0x02 = 42 }, 0x3801 = "hi"
	let mut block = Vec::new();
	let mut w = Encoder::new(&mut block, version.into());
	w.varint(0x02).unwrap();
	w.varint(5000).unwrap();
	w.varint(0x09).unwrap();
	w.bytes(&[0x02, 42]).unwrap();
	w.varint(0x3801 - 0x0b).unwrap();
	w.bytes(b"hi").unwrap();

	let (properties, written) = round_trip(version, &block);
	assert_eq!(written, block, "{version}");
	assert_eq!(properties.unknown.len(), 3, "{version}");
	let track = forwarded(&properties, version);
	assert!(track.sealed().eq([0x02]), "{version}");
	assert!(!track.mandatory(), "{version}");

	// Ours interleave by type.
	let mut ours = properties.clone();
	ours.dynamic_groups = true;
	let mut buf = Vec::new();
	ours.encode(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	let decoded = crate::coding::decode_buf(&mut Bytes::from(buf), version, Properties::decode).unwrap();
	assert_eq!(decoded, ours, "{version}");
}

/// A property sealed inside Immutable Properties is not restated in the mutable list.
#[test]
fn sealed_properties_are_not_restated() {
	let block = [0x0b, 0x02, 0x30, 0x01];
	let (properties, written) = round_trip(Version::Draft22, &block);
	assert!(properties.dynamic_groups);
	assert_eq!(written, block);
}

/// A sealed property we understand is applied, and stating it in both lists is malformed:
/// we would act on one value and forward the other.
#[test]
fn sealed_known_properties_are_applied_once() {
	let mut sealed = Vec::new();
	let mut w = Encoder::new(&mut sealed, Version::Draft22.into());
	w.varint(TIMESCALE).unwrap();
	w.varint(1000).unwrap();
	let mut block = Vec::new();
	let mut w = Encoder::new(&mut block, Version::Draft22.into());
	w.varint(IMMUTABLE).unwrap();
	w.bytes(&sealed).unwrap();

	let (properties, written) = round_trip(Version::Draft22, &block);
	assert_eq!(properties.timescale, Some(Timescale::MILLI));
	assert_eq!(written, block);

	let mut both = Vec::new();
	let mut w = Encoder::new(&mut both, Version::Draft22.into());
	w.varint(IMMUTABLE).unwrap();
	w.bytes(&sealed).unwrap();
	w.varint(TIMESCALE - IMMUTABLE).unwrap();
	w.varint(90_000).unwrap();
	assert!(matches!(decode_draft22(&both), Err(DecodeError::InvalidValue)));
}

/// The sealed list is unambiguous only with one Immutable Properties.
#[test]
fn a_second_immutable_block_is_malformed() {
	assert!(matches!(
		decode_draft22(&[0x0b, 0x00, 0x00, 0x00]),
		Err(DecodeError::InvalidValue)
	));
}

/// What a relay keeps of `properties`, which arrived on `version`.
fn forwarded(properties: &Properties, version: Version) -> TrackProperties {
	TrackProperties {
		version,
		values: properties.unknown.clone(),
	}
}

/// A relay forwards only as many properties as leave room for every one it restates, so
/// what it sends always decodes. One more is refused at ingress.
#[test]
fn forwarded_properties_leave_room_for_the_restated() {
	let unknown = |count: usize| TrackProperties {
		version: Version::Draft22,
		values: (0..count as u64)
			.map(|i| Property {
				id: 0x40 + 2 * i,
				value: Value::Int(1),
			})
			.collect(),
	};
	let properties = Properties {
		max_cache_duration: Some(Duration::from_secs(1)),
		timescale: Some(Timescale::MILLI),
		priority: Some(1),
		group_order: Some(GroupOrder::Descending),
		dynamic_groups: true,
		compress: false,
		unknown: unknown(MAX_FORWARDED).values,
	};
	assert!(
		forwarded(&properties, Version::Draft22)
			.refused(&crate::track::Info::default())
			.is_none()
	);
	let mut buf = Vec::new();
	properties
		.encode(&mut Encoder::new(&mut buf, Version::Draft22.into()), Version::Draft22)
		.unwrap();
	assert_eq!(decode_draft22(&buf).unwrap(), properties);

	assert!(matches!(
		unknown(MAX_FORWARDED + 1).refused(&crate::track::Info::default()),
		Some(Refused::Unsupported)
	));
}

/// Why a track whose publisher sealed `value` as the understood property `id` is
/// refused beside an info that restates 7s, 1000 Hz, priority 9, Descending, and
/// DYNAMIC_GROUPS.
fn seal(id: u64, value: u64) -> Option<Refused> {
	let version = Version::Draft22;
	let mut block = Vec::new();
	let w = &mut Encoder::new(&mut block, version.into());
	w.varint(id).unwrap();
	w.varint(value).unwrap();
	let unknown = TrackProperties {
		version,
		values: vec![Property {
			id: IMMUTABLE,
			value: Value::Bytes(block.into()),
		}],
	};
	let info = crate::track::Info::default()
		.with_max_age(Duration::from_secs(7))
		.with_timescale(Timescale::MILLI)
		.with_priority(9)
		.with_refresh(crate::track::Refresh::default().with_ratio(0));
	unknown.refused(&info)
}

/// A sealed MAX_CACHE_DURATION is advisory, forwarded as sent rather than compared.
#[test]
fn a_sealed_max_cache_duration_is_forwarded() {
	for value in [0, 7000, 7001] {
		assert!(seal(MAX_CACHE_DURATION, value).is_none(), "{value}");
	}

	// Egress forwards the sealed block unchanged and restates no mutable duration beside it.
	let version = Version::Draft22;
	let mut sealed = Vec::new();
	let w = &mut Encoder::new(&mut sealed, version.into());
	w.varint(MAX_CACHE_DURATION).unwrap();
	w.varint(7000).unwrap();
	let unknown = vec![Property {
		id: IMMUTABLE,
		value: Value::Bytes(sealed.into()),
	}];
	let info = crate::track::Info::default().with_max_age(Duration::from_secs(7));
	let egress = Properties {
		unknown: unknown.clone(),
		..Properties::restated(&info)
	};
	let mut buf = Vec::new();
	egress
		.encode(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	let decoded = decode_draft22(&buf).unwrap();
	assert_eq!(decoded.max_cache_duration, Some(Duration::from_millis(7000)));
	assert_eq!(decoded.unknown, unknown);
}

/// A track's max age never reaches the wire, since MAX_CACHE_DURATION would expire
/// its newest group too.
#[test]
fn the_max_age_is_not_restated() {
	let info = crate::track::Info::default().with_max_age(Duration::from_secs(7));
	let mut buf = Vec::new();
	Properties::restated(&info)
		.encode(&mut Encoder::new(&mut buf, Version::Draft22.into()), Version::Draft22)
		.unwrap();
	assert_eq!(decode_draft22(&buf).unwrap().max_cache_duration, None);
}

#[test]
fn a_sealed_timescale_matches_the_track() {
	assert!(seal(TIMESCALE, 1000).is_none());
	assert!(matches!(seal(TIMESCALE, 900), Some(Refused::Unsupported)));
	// Zero declares no timeline, which contradicts one.
	assert!(matches!(seal(TIMESCALE, 0), Some(Refused::Unsupported)));
}

#[test]
fn a_sealed_priority_matches_the_track() {
	let wire = u64::from(super::super::priority::to_wire(9));
	assert!(seal(DEFAULT_PUBLISHER_PRIORITY, wire).is_none());
	assert!(matches!(
		seal(DEFAULT_PUBLISHER_PRIORITY, wire + 1),
		Some(Refused::Unsupported)
	));
}

#[test]
fn a_sealed_group_order_is_advisory() {
	// The relay serves the newest group first, but forwards the publisher's preference.
	for order in [1, 2] {
		assert!(seal(DEFAULT_PUBLISHER_GROUP_ORDER, order).is_none(), "{order}");
	}

	// Egress forwards the sealed block unchanged and restates no mutable order beside it.
	let version = Version::Draft22;
	let mut sealed = Vec::new();
	let w = &mut Encoder::new(&mut sealed, version.into());
	w.varint(DEFAULT_PUBLISHER_GROUP_ORDER).unwrap();
	w.varint(1).unwrap();
	let unknown = vec![Property {
		id: IMMUTABLE,
		value: Value::Bytes(sealed.clone().into()),
	}];
	let egress = Properties {
		unknown: unknown.clone(),
		..Properties::restated(&crate::track::Info::default())
	};
	let mut buf = Vec::new();
	egress
		.encode(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	let decoded = decode_draft22(&buf).unwrap();
	assert_eq!(decoded.group_order, Some(GroupOrder::Ascending));
	assert_eq!(decoded.unknown, unknown);
}

#[test]
fn sealed_dynamic_groups_match_the_track() {
	assert!(seal(DYNAMIC_GROUPS, 1).is_none());
	assert!(matches!(seal(DYNAMIC_GROUPS, 0), Some(Refused::Unsupported)));
}

/// Every property the relay restates has a sealed check above.
#[test]
fn every_understood_property_is_checked_when_sealed() {
	assert_eq!(
		UNDERSTOOD,
		[
			MAX_CACHE_DURATION,
			TIMESCALE,
			DEFAULT_PUBLISHER_PRIORITY,
			DEFAULT_PUBLISHER_GROUP_ORDER,
			DYNAMIC_GROUPS,
			super::super::flate::COMPRESSION
		]
	);
}

/// 0x4000-0x7FFF are Mandatory Track Properties, mutable or sealed.
#[test]
fn mandatory_properties_are_found() {
	let mut mandatory = Vec::new();
	let mut w = Encoder::new(&mut mandatory, Version::Draft22.into());
	w.varint(0x4000).unwrap();
	w.varint(1).unwrap();
	let mandatory_in = |list: &[u8]| forwarded(&decode_draft22(list).unwrap(), Version::Draft22).mandatory();
	assert!(mandatory_in(&mandatory));

	let mut sealed = vec![0x0b, mandatory.len() as u8];
	sealed.extend(&mandatory);
	assert!(mandatory_in(&sealed));

	let mut below = Vec::new();
	let mut w = Encoder::new(&mut below, Version::Draft22.into());
	w.varint(0x3ffe).unwrap();
	w.varint(1).unwrap();
	assert!(!mandatory_in(&below));
}

#[test]
fn forwarded_bytes_leave_room_for_both_replies() {
	use crate::coding::Encode;
	use crate::ietf::{Location, SubscribeOk, TrackStatusOk};

	let info = crate::track::Info::timed()
		.with_priority(i8::MIN)
		.with_refresh(crate::track::Refresh::default().with_ratio(1))
		.with_compression(crate::track::Compression::Deflate);
	let largest = Some(Location {
		group: u64::MAX,
		object: u64::MAX,
	});
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let list = |size| TrackProperties {
			version,
			values: vec![Property {
				id: 0x41,
				// One byte for the key and three for the length.
				value: Value::Bytes(vec![0; size - 4].into()),
			}],
		};
		assert_eq!(list(MAX_FORWARDED_BYTES + 1).refused(&info), Some(Refused::Unsupported));
		let forwarded = list(MAX_FORWARDED_BYTES);
		assert_eq!(forwarded.refused(&info), None);
		let properties = Properties {
			unknown: forwarded.values,
			..Properties::restated(&info)
		};
		SubscribeOk {
			track_alias: u64::MAX,
			largest,
			properties: properties.clone(),
		}
		.encode_bytes(version)
		.unwrap();
		TrackStatusOk { largest, properties }.encode_bytes(version).unwrap();
	}
}
