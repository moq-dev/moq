use super::*;
use crate::ietf::GroupOrder;

fn encode_message<'m, M: Message<'m>>(msg: &M, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf.to_vec()
}

/// TRACK_STATUS_OK rejects a known parameter on a message that does not define it.
#[test]
fn track_status_ok_parameters_follow_the_draft() {
	// GROUP_ORDER = Ascending, then an empty properties block.
	assert!(decode_message::<TrackStatusOk>(&[0x01, 0x22, 0x01], Version::Draft18).is_err());
}

fn decode_message<'m, M: Message<'m>>(bytes: &'m [u8], version: Version) -> Result<M, DecodeError> {
	let mut buf = bytes;
	crate::coding::decode_from(&mut buf, version, |r, v| M::decode_msg(r, v))
}

#[test]
fn test_track_status_v18_round_trip() {
	let msg = TrackStatus {
		authorization_token: None,
		request_id: RequestId(1),
		track_namespace: Path::from_static("test/ns"),
		track_name: "video".into(),
		properties_wanted: true,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: TrackStatus = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.request_id, RequestId(1));
	assert_eq!(decoded.track_namespace.as_str(), "test/ns");
	assert_eq!(decoded.track_name, "video");
}

const ALL: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

/// INCLUDE_PROPERTIES only exists from draft-22, so the opt-out is dropped before it,
/// and the default (1) is never written.
#[test]
fn test_track_status_opts_out_of_properties_from_draft_22() {
	for version in ALL {
		for wanted in [true, false] {
			let msg = TrackStatus {
				authorization_token: None,
				request_id: RequestId(1),
				track_namespace: Path::from_static("ns"),
				track_name: "video".into(),
				properties_wanted: wanted,
			};
			let wire = encode_message(&msg, version);

			let decoded: TrackStatus = decode_message(&wire, version).unwrap_or_else(|e| panic!("{version}: {e}"));
			let expected = wanted || !Filter::is_draft20(version);
			assert_eq!(decoded.properties_wanted, expected, "{version} wanted={wanted}");
		}
	}
}

/// TRACK_STATUS_OK carries what SUBSCRIBE_OK would: a REQUEST_OK ending with the Track
/// Properties.
#[test]
fn test_track_status_ok_round_trip() {
	let largest = Some(Location { group: 5, object: 2 });

	for version in ALL {
		let properties = Properties {
			unknown: Default::default(),
			dynamic_groups: false,
			compress: false,
			max_cache_duration: Some(std::time::Duration::from_secs(30)),
			timescale: Some(crate::Timescale::MILLI),
			priority: Some(7),
			group_order: Some(GroupOrder::Descending),
		};
		let msg = TrackStatusOk {
			largest,
			properties: properties.clone(),
		};
		let decoded: TrackStatusOk =
			decode_message(&encode_message(&msg, version), version).unwrap_or_else(|e| panic!("{version}: {e}"));

		let expected = properties.clone();
		assert_eq!(decoded.largest, largest, "{version}");
		assert_eq!(decoded.properties, expected, "{version}");
	}
}

/// TRACK_STATUS is identical to SUBSCRIBE on every draft, so it carries whatever
/// fields and parameters a SUBSCRIBE can. A peer that sends them must still be
/// answered rather than having its session closed.
#[test]
fn test_track_status_carries_subscribe_fields() {
	// Request ID 1, Track Namespace ("live"), Track Name ("video").
	let head: &[u8] = &[
		0x01, 0x01, 0x04, b'l', b'i', b'v', b'e', 0x05, b'v', b'i', b'd', b'e', b'o',
	];

	#[rustfmt::skip]
		let cases: [(Version, &[u8]); 1] = [
			(Version::Draft22, &[
				0x02, // Number of Parameters
				0x03, 0x03, 0x03, 0x00, 0xAA, // AUTHORIZATION TOKEN
				0x32, 0x00, // INCLUDE_PROPERTIES (0x35) = 0
			]),
		];

	for (version, rest) in cases {
		let body = [head, rest].concat();
		let wire = body;
		let mut buf = Decoder::new(&wire, version.into());
		let msg = TrackStatus::decode_msg(&mut buf, version).unwrap_or_else(|e| panic!("{version}: {e}"));
		assert!(buf.is_empty(), "{version}: trailing bytes");
		assert_eq!(msg.track_name, "video", "{version}");
		assert_eq!(msg.properties_wanted, version != Version::Draft22, "{version}");
	}
}
