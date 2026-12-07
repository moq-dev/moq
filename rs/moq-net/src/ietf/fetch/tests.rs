use super::*;

fn encode_message<'m, M: Message<'m>>(msg: &M, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf.to_vec()
}

fn decode_message<'m, M: Message<'m>>(bytes: &'m [u8], version: Version) -> Result<M, DecodeError> {
	let mut buf = bytes;
	crate::coding::decode_from(&mut buf, version, |r, v| M::decode_msg(r, v))
}

#[test]
fn test_fetch_v18_round_trip() {
	let msg = Fetch {
		authorization_token: None,
		request_id: RequestId(1),
		subscriber_priority: 128,
		group_order: GroupOrder::Descending,
		fetch_type: FetchType::Standalone {
			namespace: Path::from_static("test"),
			track: "video".into(),
			start: Location { group: 0, object: 0 },
			end: Location { group: 10, object: 5 },
		},
		range_filters: false,
		fill_timeout: false,
		properties_wanted: true,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: Fetch = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.request_id, RequestId(1));
	assert_eq!(decoded.subscriber_priority, 128);
}

/// Draft-23 answers a FETCH with REQUEST_OK, a reply other requests share, so its
/// stats class is the shared one rather than FETCH's, on the way out and in.
#[test]
fn a_draft23_fetch_answer_counts_as_a_shared_reply() {
	let msg = FetchOk {
		end_of_track: false,
		end_location: Location { group: 0, object: 0 },
		largest: None,
		properties: Default::default(),
	};
	for (version, class) in [
		(Version::Draft22, crate::stats::Message::Fetch),
		(Version::Draft23, crate::stats::Message::Other),
	] {
		let mut buf = Vec::new();
		let mut w = Encoder::new(&mut buf, version.into());
		crate::coding::Encode::encode(&msg, &mut w, version).unwrap();
		assert_eq!(w.control, Some(class), "{version}");
	}
}

/// GROUP_ORDER (0x22) is not a legal FETCH_OK parameter; a peer closes the session with
/// PROTOCOL_VIOLATION when it sees one, so the response carries no parameters at all.
#[test]
fn test_fetch_ok_v18_omits_group_order() {
	let msg = FetchOk {
		end_of_track: false,
		end_location: Location { group: 5, object: 3 },
		largest: None,
		properties: Default::default(),
	};

	#[rustfmt::skip]
		let expected = vec![
			0, // end of track
			5, // end group
			3, // end object
			0, // zero message parameters
		];
	assert_eq!(encode_message(&msg, Version::Draft18), expected);
}

/// Draft-23 (section 9.3) answers a FETCH with REQUEST_OK: the parameters, then the Track
/// Properties, with no End Of Track or End Location. Drafts 18 to 22 keep FETCH_OK, and
/// never write the Largest Object.
#[test]
fn fetch_ok_is_a_request_ok_at_draft23() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		assert_eq!(FetchOk::id(version), 0x18, "{version:?}");
	}
	assert_eq!(FetchOk::id(Version::Draft23), 0x07);

	let msg = FetchOk {
		end_of_track: false,
		end_location: Location { group: 5, object: 3 },
		largest: Some(Location { group: 5, object: 3 }),
		properties: Default::default(),
	};
	#[rustfmt::skip]
		let expected = vec![
			1, // one message parameter
			0x09, 5, 3, // LARGEST_OBJECT = 5/3
		];
	assert_eq!(encode_message(&msg, Version::Draft23), expected);
	let decoded: FetchOk = decode_message(&expected, Version::Draft23).unwrap();
	assert_eq!(decoded, msg);

	// Draft-22 writes its own fields, and nothing of the Largest Object.
	assert_eq!(encode_message(&msg, Version::Draft22), vec![0, 5, 3, 0]);

	// An answer that ends at the requested End Location names no Largest Object.
	let bounded = FetchOk { largest: None, ..msg };
	assert_eq!(encode_message(&bounded, Version::Draft23), vec![0]);
	let decoded: FetchOk = decode_message(&[0], Version::Draft23).unwrap();
	assert_eq!(decoded.largest, None);
	assert!(!decoded.end_of_track);
}

/// A draft-23 answer may carry EXPIRES, which is read and dropped; any parameter the
/// draft does not list for it is refused, since none can be skipped (section 9.19).
#[test]
fn fetch_ok_reads_expires_and_refuses_the_rest_at_draft23() {
	#[rustfmt::skip]
		let body = [
			2, // two message parameters
			0x08, 5, // EXPIRES = 5
			0x01, 7, 0, // LARGEST_OBJECT (0x09) = 7/0
		];
	let decoded: FetchOk = decode_message(&body, Version::Draft23).unwrap();
	assert_eq!(decoded.largest, Some(Location { group: 7, object: 0 }));

	// GROUP_ORDER (0x22) is not a FETCH_OK parameter.
	assert!(matches!(
		decode_message::<FetchOk>(&[1, 0x22, 1], Version::Draft23),
		Err(DecodeError::InvalidValue)
	));
}

/// Within a group, draft-23 (section 11.4.1) reads an Object ID Delta as the prior Object
/// ID plus the delta plus two; drafts 18 to 22 add the delta alone.
#[test]
fn object_id_delta_reaches_two_further_at_draft23() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		assert_eq!(FetchObject::object_delta_bias(version), 0, "{version:?}");
	}
	assert_eq!(FetchObject::object_delta_bias(Version::Draft23), 2);
}

fn encode_object(object: &FetchObject, version: Version) -> Result<Vec<u8>, EncodeError> {
	let mut buf = Vec::new();
	object.encode(&mut Encoder::new(&mut buf, version.into()), version)?;
	Ok(buf)
}

fn decode_object(bytes: &[u8], version: Version) -> Result<FetchObject, DecodeError> {
	FetchObject::decode(&mut Decoder::new(bytes, version.into()), version)
}

/// Draft-23 (section 11.4.1) adds End of Group, End of Track and End of Gone Range to the
/// named Serialization Flags. Drafts 18 to 22 neither write them nor read them.
#[test]
fn fetch_stream_indicators_are_draft23_only() {
	let end_of_group = FetchObject::EndOfGroup { track: false };
	let end_of_track = FetchObject::EndOfGroup { track: true };
	let gone = FetchObject::EndOfRange {
		reason: 0x40C,
		group: 1,
		object: 2,
	};

	let version = Version::Draft23;
	for object in [&end_of_group, &end_of_track, &gone] {
		let bytes = encode_object(object, version).unwrap();
		assert_eq!(&decode_object(&bytes, version).unwrap(), object);
	}
	// No field follows End of Group or End of Track, so each is the flags alone.
	let mut flags = Vec::new();
	Encoder::new(&mut flags, version.into()).varint(0x80).unwrap();
	assert_eq!(encode_object(&end_of_group, version).unwrap(), flags);

	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		for object in [&end_of_group, &end_of_track, &gone] {
			assert!(encode_object(object, version).is_err(), "{version:?} wrote {object:?}");
			let bytes = encode_object(object, Version::Draft23).unwrap();
			assert!(
				matches!(decode_object(&bytes, version), Err(DecodeError::InvalidValue)),
				"{version:?} read {object:?}"
			);
		}
	}

	// The three earlier End of Range markers read on every draft, and any other value
	// from 128 up on none.
	for version in [Version::Draft22, Version::Draft23] {
		let unknown = FetchObject::EndOfRange {
			reason: 0x10C,
			group: 3,
			object: 4,
		};
		let bytes = encode_object(&unknown, version).unwrap();
		assert_eq!(decode_object(&bytes, version).unwrap(), unknown);

		let mut other = Vec::new();
		Encoder::new(&mut other, version.into()).varint(0x82).unwrap();
		assert!(matches!(decode_object(&other, version), Err(DecodeError::InvalidValue)));
	}
}

/// The head of a draft-22 FETCH up to its Number of Parameters: Request ID 1, Track
/// Namespace ("live"), Track Name ("video"). There is no Fetch Type.
const FETCH_HEAD: &[u8] = &[
	0x01, 0x01, 0x04, b'l', b'i', b'v', b'e', 0x05, b'v', b'i', b'd', b'e', b'o',
];

/// A draft-22 FETCH names the track up front and carries its range in LOCATION_FILTER.
/// Reading a Fetch Type there instead takes the namespace's field count for one.
#[test]
fn test_fetch_v22_decodes_every_parameter() {
	// Groups 128 through 130, where the two-byte group would misframe every parameter
	// after it if the Location Filter Type (0x03) were read as a Length.
	#[rustfmt::skip]
		let body = [FETCH_HEAD, &[
			0x07, // Number of Parameters
			0x03, 0x03, 0x03, 0x00, 0xAA, // AUTHORIZATION TOKEN
			0x07, 0x64, // FILL_TIMEOUT (0x0A) = 100, a varint
			0x16, 0x40, // SUBSCRIBER_PRIORITY (0x20) = 64
			0x01, 0x03, 0x80, 0x80, 0x00, 0x02, // LOCATION_FILTER (0x21)
			0x01, 0x01, // GROUP_ORDER (0x22) = Ascending
			0x04, 0x02, 0x00, 0x05, // OBJECTID_FILTER (0x26): SetID 0, from 5
			0x0F, 0x00, // INCLUDE_PROPERTIES (0x35) = 0
		]].concat();

	let fetch: Fetch = decode_message(&body, Version::Draft22).unwrap();
	assert_eq!(fetch.request_id, RequestId(1));
	assert_eq!(fetch.subscriber_priority, 64);
	assert_eq!(fetch.group_order, GroupOrder::Ascending);
	assert!(fetch.range_filters);
	assert!(fetch.fill_timeout);
	assert!(!fetch.properties_wanted);
	assert_eq!(
		fetch.fetch_type,
		FetchType::Filtered {
			namespace: Path::from_static("live"),
			track: "video".into(),
			filter: Filter::Absolute {
				start: Location { group: 128, object: 0 },
				end: Some(crate::ietf::EndLocation {
					group: 130,
					object: None,
				}),
			},
		}
	);
}

/// With no LOCATION_FILTER a draft-22 FETCH is the whole track, and that is what we
/// write back: the parameter is omitted rather than sent empty.
#[test]
fn test_fetch_v22_wire() {
	let fetch = Fetch {
		authorization_token: None,
		request_id: RequestId(1),
		subscriber_priority: 128,
		group_order: GroupOrder::Descending,
		fetch_type: FetchType::Filtered {
			namespace: Path::from_static("live"),
			track: "video".into(),
			filter: Filter::Unfiltered,
		},
		range_filters: false,
		fill_timeout: false,
		properties_wanted: true,
	};

	#[rustfmt::skip]
		let expected = [FETCH_HEAD, &[
			0x02, // Number of Parameters
			0x20, 0x80, // SUBSCRIBER_PRIORITY = 128
			0x02, 0x02, // GROUP_ORDER (0x22) = Descending
		]].concat();
	assert_eq!(encode_message(&fetch, Version::Draft22), expected);
	assert_eq!(decode_message::<Fetch>(&expected, Version::Draft22).unwrap(), fetch);

	// Only the opt-out is written, as a uint8 with no Length.
	let opted_out = Fetch {
		properties_wanted: false,
		..fetch.clone()
	};
	#[rustfmt::skip]
		let expected = [FETCH_HEAD, &[
			0x03, // Number of Parameters
			0x20, 0x80, // SUBSCRIBER_PRIORITY = 128
			0x02, 0x02, // GROUP_ORDER (0x22) = Descending
			0x13, 0x00, // INCLUDE_PROPERTIES (0x35) = 0
		]].concat();
	assert_eq!(encode_message(&opted_out, Version::Draft22), expected);
	assert_eq!(decode_message::<Fetch>(&expected, Version::Draft22).unwrap(), opted_out);

	// The tagged forms have no spelling on draft-22, and this one none on draft-18.
	let mut buf = Vec::new();
	assert!(
		fetch
			.encode_msg(&mut Encoder::new(&mut buf, Version::Draft18.into()), Version::Draft18)
			.is_err()
	);
}

/// The Range Filters arrived in draft-22, so they are still unknown parameters on draft 18.
#[test]
fn test_fetch_parameters_follow_their_draft() {
	#[rustfmt::skip]
		let joining = |params: &[u8]| [&[
			0x01, // Request ID
			0x02, 0x03, 0x00, // Relative Joining: subscription 3, offset 0
		][..], params].concat();

	let token = joining(&[0x01, 0x03, 0x03, 0x03, 0x00, 0xAA]);
	let fill_timeout = joining(&[0x01, 0x0A, 0x20]);
	let range_filter = joining(&[0x01, 0x25, 0x00]);

	for (version, body, ok) in [
		(Version::Draft18, &token, true),
		(Version::Draft18, &fill_timeout, true),
		(Version::Draft18, &range_filter, false),
	] {
		let decoded = decode_message::<Fetch>(body, version);
		assert_eq!(decoded.is_ok(), ok, "{version}: {body:x?}");
		if let Ok(fetch) = decoded {
			assert_eq!(fetch.range_filters, body == &range_filter, "{version}");
			assert_eq!(fetch.fill_timeout, body == &fill_timeout, "{version}");
		}
	}
}

/// An omitted SUBSCRIBER_PRIORITY is the drafts' 128, not this stack's unset 127.
#[test]
fn test_fetch_omitted_priority_is_128() {
	#[rustfmt::skip]
		let body = [
			0x01, // Request ID
			0x02, 0x03, 0x00, // Relative Joining: subscription 3, offset 0
			0x00, // no parameters
		];
	let fetch = decode_message::<Fetch>(&body, Version::Draft18).unwrap();
	assert_eq!(fetch.subscriber_priority, 128);
}
