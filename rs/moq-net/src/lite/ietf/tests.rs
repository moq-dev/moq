use super::*;
use crate::Timescale;
use crate::ietf::Version as Draft;

const V: Version = Version::Lite07;

/// A track in `timescale` that a `version` moq-transport publisher published.
fn from(version: Draft, timescale: Option<Timescale>) -> super::super::Framing {
	super::super::Framing {
		timescale,
		ietf: Some(version),
		compressed: false,
		length_first: false,
	}
}

/// The moq-transport version code TRACK_PROPERTIES carries for `version`.
fn code(version: Draft) -> u64 {
	crate::Version::ietf(version).code()
}

#[test]
fn object_codes_round_trip() {
	for (prior, id, end) in [
		(None, 0, false),
		(None, 7, true),
		(Some(3), 4, false),
		(Some(3), 9, true),
	] {
		let code = encode_object(prior, id, end).unwrap();
		assert_eq!(decode_object(prior, code).unwrap(), (id, end));
	}
	// A plain frame after its predecessor costs one byte.
	assert_eq!(encode_object(Some(4), 5, false).unwrap(), 0);
	assert!(matches!(encode_object(Some(4), 4, false), Err(Error::MalformedTrack)));
	assert!(matches!(decode_object(Some(u64::MAX), 0), Err(Error::MalformedTrack)));
}

#[test]
fn group_state_round_trips() {
	let wire = group::Wire {
		sparse: true,
		first_object: true,
		first_id: 9,
		extensions: true,
		has_end: true,
		hole: Some(0),
		last: Some(12),
	};
	let state = encode_state(Some(&wire), true, false);
	let decoded = decode_state(state, 2).unwrap().unwrap();
	assert!(decoded.first_object && decoded.extensions && decoded.has_end);
	assert_eq!(decoded.first_id, 2);
	assert!(decoded.fetchable() && !decoded.sparse);

	let partial = decode_state(encode_state(Some(&wire), false, true), 0)
		.unwrap()
		.unwrap();
	assert!(!partial.first_object && !partial.has_end);

	assert_eq!(encode_state(None, true, false), 0);
	assert!(decode_state(0, 0).unwrap().is_none());
	assert!(decode_state(FIRST_OBJECT, 0).is_err(), "state without RELAYED");
	assert!(decode_state(RELAYED | 0x10, 0).is_err(), "unknown bit");
}

#[test]
fn properties_round_trip() {
	// An immutable block holding a timestamp and a gap of 2 (0x3e).
	let mut sealed = Vec::new();
	let e = &mut Encoder::new(&mut sealed, Draft::Draft18.into());
	for value in [0x10u64, 77, 0x3e - 0x10, 2] {
		e.varint(value).unwrap();
	}
	let values = [
		Property {
			id: 0x06,
			value: Value::Int(5),
		},
		Property {
			id: IMMUTABLE,
			value: Value::Bytes(sealed.into()),
		},
	];
	let properties = Properties {
		block: crate::ietf::object::block(&values, Draft::Draft18).unwrap(),
	};
	let body = encode_properties(&properties);
	let decoded = decode_properties(body, from(Draft::Draft18, Some(Timescale::MILLI))).unwrap();
	assert_eq!(decoded.properties, properties);
	assert_eq!(decoded.gap, Some(2));

	// None at all is an empty body.
	assert!(encode_properties(&Properties::default()).is_empty());
	let empty = decode_properties(&[], from(Draft::Draft18, Some(Timescale::MILLI))).unwrap();
	assert_eq!(empty.properties, Properties::default());

	// A mutable Timestamp is a property like any other, on any track.
	let timestamp = [0x10, 7];
	for timescale in [Some(Timescale::MILLI), None] {
		let decoded = decode_properties(&timestamp, from(Draft::Draft18, timescale)).unwrap();
		assert_eq!(encode_properties(&decoded.properties), timestamp);
	}
}

/// Only the canonical form decodes, so whatever decodes re-encodes to the same bytes.
#[test]
fn properties_refuse_what_is_not_canonical() {
	let timed = from(Draft::Draft18, Some(Timescale::MILLI));
	assert!(
		decode_properties(&[0x0b, 2, 0x0b, 0], timed).is_err(),
		"accepted a nested Immutable Properties"
	);
	// A track published over moq-lite has no moq-transport properties.
	let lite = super::super::Framing { ietf: None, ..timed };
	assert!(decode_properties(&[0x20, 1], lite).is_err());
}

/// The worst case for re-encoding, a full moq-transport list of zero-delta properties
/// after a large first ID, crosses the hop byte for byte and is held at its wire size.
#[test]
fn a_full_block_crosses_at_its_wire_size() {
	for version in [Draft::Draft22] {
		let mut list = Vec::new();
		let e = &mut Encoder::new(&mut list, version.into());
		// A Timestamp, then IDs from 2^40 on, each repeated as a two-byte zero delta.
		for value in [0x10, 77, (1 << 40) - 0x10, 1] {
			e.varint(value).unwrap();
		}
		// The largest block an object may carry.
		while list.len() + 2 <= crate::ietf::object::MAX_BLOCK {
			list.extend([0, 1]);
		}
		let list = Bytes::from(list);
		let properties = crate::ietf::object::read(&list, version).unwrap().properties;
		let block = properties.block.as_ref().unwrap();
		assert_eq!(block.bytes, list, "{version}");
		assert_eq!(properties.heap(), block.bytes.len() as u64, "{version}");

		let body = encode_properties(&properties);
		assert!(body.len() <= MAX_PROPERTIES, "{version}: {} bytes", body.len());
		let received = decode_properties(body, from(version, Some(Timescale::MILLI))).unwrap();
		assert_eq!(received.properties, properties, "{version}");
		let written = crate::ietf::object::write(&received.properties, Some(version), version).unwrap();
		assert_eq!(written, list, "{version}: the hop changed the list");
	}
}

fn round_trip(msg: &TrackProperties) -> Result<TrackProperties, DecodeError> {
	let buf = crate::coding::Encode::encode_bytes(msg, V).unwrap();
	<TrackProperties as crate::coding::Decode<Version>>::decode(&mut Decoder::new(&buf, V.into()), V)
}

/// A moq-transport track carries its publisher's draft once, with or without
/// properties, and a moq-lite track carries none.
#[test]
fn track_properties_round_trip() {
	let properties = crate::model::object::TrackProperties {
		version: Draft::Draft18,
		values: vec![
			Property {
				id: IMMUTABLE,
				value: Value::Bytes(Bytes::from_static(&[0x02, 0x01])),
			},
			Property {
				id: 0x41,
				value: Value::Bytes(Bytes::from_static(b"opaque")),
			},
		],
	};
	let decoded = round_trip(&TrackProperties(Some(Arc::new(properties.clone())))).unwrap();
	assert_eq!(decoded.0.as_deref(), Some(&properties));

	// An empty list still names its draft.
	let bare = crate::model::object::TrackProperties {
		version: Draft::Draft22,
		values: Vec::new(),
	};
	let decoded = round_trip(&TrackProperties(Some(Arc::new(bare.clone())))).unwrap();
	assert_eq!(decoded.0.as_deref(), Some(&bare));

	let none = crate::coding::Encode::encode_bytes(&TrackProperties(None), V).unwrap();
	assert_eq!(&none[1..], [0], "a moq-lite track is a lone 0");
	assert!(round_trip(&TrackProperties(None)).unwrap().0.is_none());
}

/// A peer cannot make a relay hold or forward more than moq-transport ingress would,
/// restate what TRACK_INFO carries, claim a draft it could not have come from, or
/// claim sealed keys its block does not hold.
#[test]
fn track_properties_refuse_what_ingress_would_not_keep() {
	let wire = |values: &[Property], code: u64| {
		let mut buf = Vec::new();
		let w = &mut Encoder::new(&mut buf, V.into());
		w.varint(code).unwrap();
		let list = encode_list(&crate::model::object::TrackProperties {
			version: Draft::Draft18,
			values: values.to_vec(),
		})
		.unwrap();
		w.slice(&list);
		buf
	};
	let decode = |buf: &[u8]| TrackProperties::decode_msg(&mut Decoder::new(buf, V.into()), V);
	let opaque = |id| Property {
		id,
		value: Value::Int(1),
	};
	let draft18 = code(Draft::Draft18);

	let max = crate::ietf::properties::MAX_PROPERTIES;
	let list: Vec<_> = (0..=max).map(|i| opaque(0x40 + 2 * i)).collect();
	assert!(decode(&wire(&list[..max as usize], draft18)).is_ok());
	assert!(decode(&wire(&list, draft18)).is_err(), "more than ingress keeps");
	// ID_TIMESCALE belongs to TRACK_INFO.
	assert!(
		decode(&wire(&[opaque(0x40B70)], draft18)).is_err(),
		"an understood property"
	);
	// LOC's TIMESCALE (0x08) is opaque from every draft.
	for draft in [Draft::Draft18, Draft::Draft20, Draft::Draft22, Draft::Draft23] {
		assert!(
			decode(&wire(&[opaque(0x08)], code(draft))).is_ok(),
			"an opaque 0x08 on {draft}"
		);
	}
	assert!(
		decode(&wire(&[opaque(0x40)], 0)).is_err(),
		"properties on a moq-lite track"
	);
	for code in [1, 0xff000099, crate::Version::lite(V).code()] {
		assert!(decode(&wire(&[], code)).is_err(), "{code:#x} is no moq-transport draft");
	}

	// The sealed keys come from the block, never the sender.
	let sealed = Property {
		id: IMMUTABLE,
		value: Value::Bytes(Bytes::from_static(&[0x20, 0x01, 0x04, 0x05])),
	};
	let decoded = decode(&wire(std::slice::from_ref(&sealed), draft18))
		.unwrap()
		.0
		.unwrap();
	assert!(decoded.sealed().eq([0x20, 0x24]));
	assert!(
		decode(&wire(&[sealed.clone(), sealed], draft18)).is_err(),
		"a second block leaves the sealed keys ambiguous"
	);
}

/// Sealed keys are read from the Immutable Properties block, never held beside it as a
/// list that could cost several times the block.
#[test]
fn track_properties_hold_sealed_keys_in_their_block() {
	// Nearly as many two-byte keys as a lite message holds: 0x20 = 1, then zero deltas.
	let count = 32_000;
	let mut sealed = vec![0x20, 1];
	sealed.extend([0, 1].repeat(count - 1));
	let msg = TrackProperties(Some(Arc::new(crate::model::object::TrackProperties {
		version: Draft::Draft18,
		values: vec![Property {
			id: IMMUTABLE,
			value: Value::Bytes(sealed.into()),
		}],
	})));
	let decoded = round_trip(&msg).unwrap().0.unwrap();
	assert_eq!(decoded.values.len(), 1);
	assert_eq!(decoded.sealed().count(), count);
	assert!(decoded.sealed().all(|id| id == 0x20));
}

/// Track Properties cross in the delta encoding moq-transport sent, where a repeated ID
/// is a one-byte zero. Written with absolute IDs, a list that filled its moq-transport
/// message would no longer fit a lite one.
#[test]
fn track_properties_cross_at_their_wire_size() {
	for version in [Draft::Draft22] {
		// As many repeats of an ID from 2^60 as moq-transport forwards, then one value
		// that fills the rest of a lite message beside its Version.
		let id = (1 << 60) + 1;
		let repeats = crate::ietf::properties::MAX_FORWARDED - 1;
		let mut list = Vec::new();
		let e = &mut Encoder::new(&mut list, version.into());
		e.varint(id).unwrap();
		e.bytes(&[]).unwrap();
		for _ in 1..repeats {
			e.varint(0).unwrap();
			e.bytes(&[]).unwrap();
		}
		let prefix = crate::coding::varint::size(code(version), V.into()).unwrap();
		let room = super::super::message::MAX_MESSAGE_SIZE - prefix;
		let rest = room - list.len() - 1;
		let fill = (1..=8)
			.map(|prefix| rest - prefix)
			.find(|fill| {
				crate::coding::varint::size(*fill as u64, version.into()).is_ok_and(|size| size == rest - fill)
			})
			.unwrap();
		let e = &mut Encoder::new(&mut list, version.into());
		e.varint(0).unwrap();
		e.bytes(&vec![0; fill]).unwrap();
		assert_eq!(list.len(), room, "{version}");

		let ingress = crate::ietf::Properties::decode(&mut Decoder::new(&list, version.into()), version).unwrap();
		assert_eq!(ingress.unknown.len(), repeats + 1, "{version}");
		let forwarded = crate::model::object::TrackProperties {
			version,
			values: ingress.unknown.clone(),
		};
		// It fits the lite envelope, but cannot also carry the restated IETF reply fields.
		assert_eq!(
			forwarded.refused(&crate::track::Info::default()),
			Some(crate::ietf::properties::Refused::Unsupported)
		);

		let decoded = round_trip(&TrackProperties(Some(Arc::new(forwarded.clone())))).unwrap();
		assert_eq!(decoded.0.as_deref(), Some(&forwarded), "{version}");

		let mut written = Vec::new();
		let egress = crate::ietf::Properties {
			unknown: decoded.0.unwrap().values.clone(),
			..Default::default()
		};
		egress
			.encode(&mut Encoder::new(&mut written, version.into()), version)
			.unwrap();
		assert_eq!(written, list, "{version}: the hop changed the list");

		// A byte more would not fit beside the Version.
		let mut wider = forwarded;
		let Value::Bytes(last) = &mut wider.values.last_mut().unwrap().value else {
			unreachable!()
		};
		*last = vec![0; fill + 1].into();
		assert!(crate::coding::Encode::encode_bytes(&TrackProperties(Some(Arc::new(wider))), V).is_err());
	}
}

/// Drafts 18 and 22 serialize a block alike, so only the track's draft says whether 0x06
/// is SUBGROUP_DELIVERY_TIMEOUT: a draft-18 one is dropped on its way to draft-22.
#[test]
fn a_block_means_what_its_tracks_draft_says() {
	for (version, kept) in [(Draft::Draft18, false), (Draft::Draft22, true)] {
		let decoded = decode_properties(&[0x06, 42], from(version, None)).unwrap();
		let written = crate::ietf::object::write(&decoded.properties, Some(version), Draft::Draft22).unwrap();
		assert_eq!(!written.is_empty(), kept, "{version}");
	}
}

/// A status object carries no properties, so the END_OF_GROUP record has no block.
#[cfg(feature = "async")]
#[test]
fn an_end_record_has_no_block() {
	let framing = from(Draft::Draft22, None);
	assert!(decode_end(&[0x20, 1], framing).is_err());
	assert!(decode_end(&[], framing).is_ok());
}
