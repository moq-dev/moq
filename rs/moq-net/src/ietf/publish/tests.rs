use super::*;

/// Draft-22 moved the subscription parameters into PUBLISH. We refuse the request
/// itself, but the message still has to parse: an unlisted parameter fails the whole
/// decode, which kills the session instead of letting the peer get its refusal.
#[test]
fn publish_accepts_the_relocated_subscription_parameters() -> Result<(), EncodeError> {
	let version = Version::Draft22;
	let mut body = Vec::new();
	let w = &mut Encoder::new(&mut body, version.into());
	RequestId(1).encode(w, version)?;
	super::super::namespace::encode_track(w, &crate::Path::from_static("broadcast"), "video")?;
	w.varint(1u64)?; // track alias

	// SUBSCRIBER_PRIORITY then LOCATION_FILTER, delta encoded from 0.
	encode_params!(w, version,
		0x20 => 128u8,
		0x21 => Filter::NextObject,
	);
	Properties::default().encode(w, version)?;

	Publish::decode_msg(&mut Decoder::new(&body, version.into()), version)
		.expect("draft-22 PUBLISH parameters must parse");
	Ok(())
}

/// Draft-23 (section 9.8) lets a PUBLISH carry FILL_PARAMETERS and SUBSCRIBE_TRACKS_ID.
/// Like the draft-22 ones they have to parse for the request to reach its refusal; on
/// draft-22 they are still unlisted, which closes the session.
#[test]
fn publish_accepts_fill_parameters_and_subscribe_tracks_id_at_draft23() -> Result<(), EncodeError> {
	let body = |version: Version| -> Result<Vec<u8>, EncodeError> {
		let mut body = Vec::new();
		let w = &mut Encoder::new(&mut body, version.into());
		RequestId(1).encode(w, version)?;
		super::super::namespace::encode_track(w, &crate::Path::from_static("broadcast"), "video")?;
		w.varint(1u64)?; // track alias

		// FILL_PARAMETERS (0x23) holding a Location Filter, then SUBSCRIBE_TRACKS_ID
		// (0x36) = 4, delta encoded.
		w.varint(2u64)?;
		w.varint(0x23u64)?;
		crate::ietf::Param::param_encode(
			&super::super::Fill {
				filter: Some(Filter::NextObject),
				..Default::default()
			},
			w,
			Version::Draft23,
		)?;
		w.varint(0x13u64)?;
		w.varint(4u64)?;
		Properties::default().encode(w, version)?;
		Ok(body)
	};

	let version = Version::Draft23;
	let bytes = body(version)?;
	Publish::decode_msg(&mut Decoder::new(&bytes, version.into()), version)
		.expect("draft-23 PUBLISH parameters must parse");

	let version = Version::Draft22;
	let bytes = body(version)?;
	assert!(matches!(
		Publish::decode_msg(&mut Decoder::new(&bytes, version.into()), version),
		Err(DecodeError::InvalidValue)
	));
	Ok(())
}

/// They arrived in draft-22, so an earlier peer sending one is still a violation.
#[test]
fn older_drafts_reject_the_relocated_parameters() -> Result<(), EncodeError> {
	let version = Version::Draft18;
	let mut body = Vec::new();
	let w = &mut Encoder::new(&mut body, version.into());
	RequestId(1).encode(w, version)?;
	super::super::namespace::encode_track(w, &crate::Path::from_static("broadcast"), "video")?;
	w.varint(1u64)?;
	encode_params!(w, version, 0x20 => 128u8);
	Properties::default().encode(w, version)?;

	assert!(Publish::decode_msg(&mut Decoder::new(&body, version.into()), version).is_err());
	Ok(())
}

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

fn publish_with_param(version: Version, key: u64, value: u64) -> Vec<u8> {
	let mut buf = Vec::new();
	let w = &mut Encoder::new(&mut buf, version.into());
	RequestId(1).encode(w, version).unwrap();
	encode_track(w, &Path::from_static("t"), "v").unwrap();
	w.varint(1).unwrap();
	w.varint(1).unwrap();
	w.varint(key).unwrap();
	w.varint(value).unwrap();
	buf
}

fn publish_ok_with_param(version: Version, key: u64, value: u64) -> Vec<u8> {
	let mut buf = Vec::new();
	let w = &mut Encoder::new(&mut buf, version.into());
	w.varint(1).unwrap();
	w.varint(key).unwrap();
	w.varint(value).unwrap();
	buf
}

/// SUBSCRIBER_PRIORITY is not defined for PUBLISH until draft-22. OBJECT_DELIVERY_TIMEOUT
/// is legal on PUBLISH again from draft-22.
#[test]
fn publish_parameters_follow_the_draft() {
	assert!(decode_message::<Publish>(&publish_with_param(Version::Draft18, 0x20, 1), Version::Draft18).is_err());
	decode_message::<Publish>(&publish_with_param(Version::Draft22, 0x02, 1), Version::Draft22)
		.expect("draft-22 accepts OBJECT_DELIVERY_TIMEOUT");
}

/// PUBLISH_OK carries the delivery timeout and NEW_GROUP_REQUEST through draft-18.
/// Draft-22 no longer carries FORWARD.
#[test]
fn publish_ok_parameters_follow_the_draft() {
	decode_message::<PublishOk>(&publish_ok_with_param(Version::Draft18, 0x02, 1), Version::Draft18)
		.expect("draft-18 accepts DELIVERY_TIMEOUT");
	decode_message::<PublishOk>(&publish_ok_with_param(Version::Draft18, 0x32, 1), Version::Draft18)
		.expect("draft-18 accepts NEW_GROUP_REQUEST");
	assert!(decode_message::<PublishOk>(&publish_ok_with_param(Version::Draft22, 0x10, 0), Version::Draft22).is_err());
}

#[test]
fn test_publish_done_registered_statuses_all_versions() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for (status, expected) in [
			(PublishDoneStatus::InternalError, 0x0),
			(PublishDoneStatus::TrackEnded, 0x2),
			(PublishDoneStatus::MalformedTrack, 0x12),
		] {
			assert_eq!(status.code(), expected);

			let msg = PublishDone {
				status_code: status.code(),
				stream_count: 5,
				reason_phrase: "done".into(),
			};
			let encoded = encode_message(&msg, version);
			let decoded: PublishDone = decode_message(&encoded, version).unwrap();

			assert_eq!(decoded.status_code, expected);
			assert_eq!(decoded.stream_count, 5);
			assert_eq!(decoded.reason_phrase, "done");
		}
	}
}

/// An expired token ends a subscription with EXPIRED_AUTH_TOKEN (0x7) on draft-23, which
/// registers it (section 12.4). Earlier drafts have no such status, so they say
/// UNAUTHORIZED.
#[test]
fn publish_done_names_an_expired_token_from_draft23() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		assert_eq!(PublishDoneStatus::token_expired(version).code(), 0x1, "{version:?}");
	}
	assert_eq!(PublishDoneStatus::token_expired(Version::Draft23).code(), 0x7);
}

/// A subscriber ends the track the way the publisher said it ended: cleanly for a
/// finished track or a reached filter end, with the publisher's code otherwise.
#[test]
fn publish_done_end_follows_the_status() {
	let done = |status_code| PublishDone {
		status_code,
		stream_count: 0,
		reason_phrase: "".into(),
	};

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		assert!(done(0x2).end(version).is_ok(), "{version:?}");
		assert!(
			matches!(
				done(0x1).end(version),
				Err(crate::Error::Stream(crate::StreamError::Unauthorized))
			),
			"{version:?}"
		);
		assert!(
			matches!(done(0x0).end(version), Err(crate::Error::Remote(0x0))),
			"{version:?}"
		);
		assert!(
			matches!(
				done(0x12).end(version),
				Err(crate::Error::Stream(crate::StreamError::MalformedTrack))
			),
			"{version:?}"
		);
		// EXPIRED_AUTH_TOKEN is registered from draft-23, and reads as the UNAUTHORIZED an
		// earlier publisher sends when a token expires. Before that 0x7 is unassigned.
		match version {
			Version::Draft18 | Version::Draft20 | Version::Draft22 => assert!(
				matches!(done(0x7).end(version), Err(crate::Error::Remote(0x7))),
				"{version:?}"
			),
			Version::Draft23 => assert!(
				matches!(
					done(0x7).end(version),
					Err(crate::Error::Stream(crate::StreamError::Unauthorized))
				),
				"{version:?}"
			),
		}
	}

	// SUBSCRIPTION_ENDED is clean until draft-22 unassigned it.
	assert!(done(0x3).end(Version::Draft18).is_ok());
	assert!(matches!(
		done(0x3).end(Version::Draft22),
		Err(crate::Error::Remote(0x3))
	));
}

/// Draft-23 announces a paused PUBLISH with PAUSED = 1 and a forwarding one with
/// PAUSED = 0 (section 9.19.18).
#[test]
fn draft23_publish_carries_paused() {
	let version = Version::Draft23;
	for forward in [true, false] {
		let msg = Publish {
			authorization_token: None,
			request_id: RequestId(1),
			track_namespace: Path::from_static("test/ns"),
			track_name: "video".into(),
			track_alias: 42,
			largest_location: None,
			forward,
			properties: Properties::default(),
			subscriber_priority: None,
			group_order: None,
			filter: None,
		};
		let wire = encode_message(&msg, version);
		let decoded: Publish = decode_message(&wire, version).unwrap();
		assert_eq!(decoded.forward, forward);
		// The same bytes mean nothing to draft-22, which knows no parameter 0x11.
		assert!(decode_message::<Publish>(&wire, Version::Draft22).is_err());
	}
}

#[test]
fn test_publish_v18_round_trip() {
	let msg = Publish {
		authorization_token: None,
		request_id: RequestId(1),
		track_namespace: Path::from_static("test/ns"),
		track_name: "video".into(),
		track_alias: 42,
		largest_location: Some(Location { group: 10, object: 5 }),
		forward: true,
		properties: Properties {
			group_order: Some(GroupOrder::Descending),
			..Default::default()
		},
		subscriber_priority: None,
		group_order: None,
		filter: None,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: Publish = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.request_id, RequestId(1));
	assert_eq!(decoded.track_namespace.as_str(), "test/ns");
	assert_eq!(decoded.track_name, "video");
	assert_eq!(decoded.track_alias, 42);
	assert_eq!(decoded.largest_location, Some(Location { group: 10, object: 5 }));
	assert!(decoded.forward);
}

#[test]
fn publish_priority_property_bytes_on_every_draft() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut msg = Publish {
			authorization_token: None,
			request_id: RequestId(1),
			track_namespace: Path::from_static("ns"),
			track_name: "video".into(),
			track_alias: 42,
			largest_location: None,
			forward: true,
			properties: Properties::default(),
			subscriber_priority: None,
			group_order: None,
			filter: None,
		};
		let baseline = encode_message(&msg, version);
		msg.properties.priority = Some(37);
		let encoded = encode_message(&msg, version);
		assert_eq!(encoded, [baseline, vec![0x0e, 37]].concat(), "{version}");
		assert_eq!(
			decode_message::<Publish>(&encoded, version)
				.unwrap()
				.properties
				.priority,
			Some(37)
		);
	}
}

/// GROUP_ORDER (0x22) is not a legal PUBLISH *message parameter*; a peer closes the
/// session with PROTOCOL_VIOLATION when it sees one. The publisher's preference
/// belongs in the DEFAULT_PUBLISHER_GROUP_ORDER track property,
/// which shares the number 0x22 in the separate property registry.
#[test]
fn test_publish_v18_group_order_is_a_property() {
	let msg = Publish {
		authorization_token: None,
		request_id: RequestId(1),
		track_namespace: Path::from_static("ns"),
		track_name: "video".into(),
		track_alias: 42,
		largest_location: None,
		forward: true,
		properties: Properties {
			unknown: Default::default(),
			dynamic_groups: false,
			compress: false,
			max_cache_duration: None,
			timescale: None,
			priority: None,
			group_order: Some(GroupOrder::Descending),
		},
		subscriber_priority: None,
		group_order: None,
		filter: None,
	};

	#[rustfmt::skip]
		let expected = vec![
			1,                            // request id
			1,                            // namespace tuple count
			2, b'n', b's',                // "ns"
			5, b'v', b'i', b'd', b'e', b'o', // "video"
			42,                           // track alias
			1,                            // one message parameter
			0x10, 0x01,                   // FORWARD = true
			0x22, 0x02,                   // DEFAULT_PUBLISHER_GROUP_ORDER = descending
		];
	assert_eq!(encode_message(&msg, Version::Draft18), expected);

	let decoded: Publish = decode_message(&expected, Version::Draft18).unwrap();
	assert_eq!(decoded.properties.group_order, Some(GroupOrder::Descending));
}

/// Draft-18 lets PUBLISH_OK carry EXPIRES; it is ignored rather than rejected.
#[test]
fn test_publish_ok_ignores_expires() {
	let bytes = [0x01, 0x08, 0x05];

	let decoded: PublishOk = decode_message(&bytes, Version::Draft18).unwrap();
	assert!(decoded.forward);
}

/// An absent parameter stays absent, so the subscription keeps the one it had: draft-22
/// has no GROUP_ORDER on PUBLISH_OK at all.
#[test]
fn test_publish_ok_absent_parameters_stay_absent() {
	// No parameters.
	let decoded: PublishOk = decode_message(&[0x00], Version::Draft18).unwrap();
	assert!(decoded.forward);
	assert_eq!(decoded.subscriber_priority, None);
	assert_eq!(decoded.group_order, None);
	assert_eq!(decoded.filter, None);
	assert_eq!(decoded.new_group, None);
}

/// NEW_GROUP_REQUEST is kept on the drafts that allow it on PUBLISH_OK.
#[test]
fn test_publish_ok_carries_new_group_request() {
	let version = Version::Draft18;
	let msg = PublishOk {
		forward: true,
		subscriber_priority: None,
		group_order: None,
		filter: None,
		new_group: Some(9),
	};
	let wire = encode_message(&msg, version);

	let decoded: PublishOk = decode_message(&wire, version).unwrap();
	assert_eq!(decoded.new_group, Some(9), "{version}");
}

#[test]
fn test_publish_done_preserves_unknown_status() {
	const UNKNOWN: u64 = 0xface;
	let msg = PublishDone {
		status_code: UNKNOWN,
		stream_count: 5,
		reason_phrase: "extension".into(),
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: PublishDone = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.status_code, UNKNOWN);
}
