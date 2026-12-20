use super::*;

fn encode<'m, M: Message<'m>>(msg: &M, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf
}

fn decode<'m, M: Message<'m>>(bytes: &'m [u8], version: Version) -> Result<M, DecodeError> {
	let mut buf = bytes;
	crate::coding::decode_from(&mut buf, version, |r, v| M::decode_msg(r, v))
}

fn paused() -> SubscribeTracks {
	SubscribeTracks {
		request_id: RequestId(4),
		prefix: Path::from_static("room"),
		forward: false,
		group_order: None,
		properties_wanted: true,
		authorization_token: None,
	}
}

/// Draft-23 spells a paused listing PAUSED = 1 (section 9.19.18), and an omitted
/// parameter still means unpaused.
#[test]
fn draft23_listing_carries_paused() {
	let version = Version::Draft23;
	// Request ID 4, prefix "room", then the parameters.
	let head = [0x04, 0x01, 0x04, b'r', b'o', b'o', b'm'];
	assert_eq!(encode(&paused(), version), [&head[..], &[0x01, 0x11, 0x01]].concat());

	let wire = [&head[..], &[0x00]].concat();
	let decoded: SubscribeTracks = decode(&wire, version).unwrap();
	assert!(decoded.forward);
	let wire = [&head[..], &[0x01, 0x10, 0x00]].concat();
	assert!(decode::<SubscribeTracks>(&wire, version).is_err());
}

#[test]
fn a_paused_listing_round_trips() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let decoded: SubscribeTracks = decode(&encode(&paused(), version), version).unwrap();
		assert_eq!(decoded.request_id, RequestId(4), "{version}");
		assert_eq!(decoded.prefix.as_str(), "room", "{version}");
		assert!(!decoded.forward, "{version}");
	}
}

/// FORWARD defaults to 1, so a listing that omits it asks for every track's objects.
#[test]
fn an_omitted_forward_means_one() {
	// Request ID 4, prefix "room", no parameters.
	let bytes = [0x04, 0x01, 0x04, b'r', b'o', b'o', b'm', 0x00];
	let decoded: SubscribeTracks = decode(&bytes, Version::Draft22).unwrap();
	assert!(decoded.forward);
}

/// TRACK_PROPERTY_FILTER (draft-22) is legal, so it is read.
#[test]
fn a_track_property_filter_is_read() {
	// Request ID 4, prefix "room", one parameter: 0x29 with a two-byte opaque value.
	let bytes = [0x04, 0x01, 0x04, b'r', b'o', b'o', b'm', 0x01, 0x29, 0x02, 0xaa, 0xbb];
	assert!(decode::<SubscribeTracks>(&bytes, Version::Draft22).is_ok());
	// Draft-18 has no such parameter, and an unknown even type is malformed there.
	assert!(decode::<SubscribeTracks>(&bytes, Version::Draft18).is_err());
}

/// Draft-18 carries no subscription parameters on SUBSCRIBE_TRACKS: one is not sent,
/// and one received is malformed.
#[test]
fn draft_18_carries_no_subscription_parameters() {
	let listing = SubscribeTracks {
		group_order: Some(GroupOrder::Ascending),
		..paused()
	};
	assert_eq!(encode(&listing, Version::Draft18), encode(&paused(), Version::Draft18));
	// Request ID 4, prefix "room", one parameter: SUBSCRIBER_PRIORITY 7.
	let bytes = [0x04, 0x01, 0x04, b'r', b'o', b'o', b'm', 0x01, 0x20, 0x07];
	assert!(decode::<SubscribeTracks>(&bytes, Version::Draft18).is_err());
}

/// From draft-20 GROUP_ORDER is sent, and any subscription parameter received is read.
#[test]
fn later_drafts_send_their_group_order() {
	let ordered = SubscribeTracks {
		group_order: Some(GroupOrder::Ascending),
		..paused()
	};
	for version in [Version::Draft20, Version::Draft22, Version::Draft23] {
		assert_ne!(encode(&ordered, version), encode(&paused(), version), "{version}");
		let decoded: SubscribeTracks = decode(&encode(&ordered, version), version).unwrap();
		assert_eq!(decoded.group_order, Some(GroupOrder::Ascending), "{version}");
		// Request ID 4, prefix "room", one parameter: SUBSCRIBER_PRIORITY 7.
		let bytes = [0x04, 0x01, 0x04, b'r', b'o', b'o', b'm', 0x01, 0x20, 0x07];
		assert!(decode::<SubscribeTracks>(&bytes, version).is_ok(), "{version}");
	}
}

#[test]
fn publish_skipped_round_trips() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let msg = PublishSkipped {
			suffix: Path::from_static("cam"),
			track_name: "video".into(),
		};
		let wire = encode(&msg, version);
		let decoded: PublishSkipped = decode(&wire, version).unwrap();
		assert_eq!(decoded.suffix.as_str(), "cam", "{version}");
		assert_eq!(decoded.track_name, "video", "{version}");
	}
}
