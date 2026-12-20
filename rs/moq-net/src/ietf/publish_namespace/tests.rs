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
fn test_announce_round_trip() {
	let msg = PublishNamespace {
		request_id: RequestId(1),
		track_namespace: Path::from_static("test/broadcast"),
		params: Default::default(),
		authorization_token: None,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: PublishNamespace = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.track_namespace.as_str(), "test/broadcast");
}

#[test]
fn test_publish_namespace_v18_round_trip() {
	let msg = PublishNamespace {
		request_id: RequestId(5),
		track_namespace: Path::from_static("v18/broadcast"),
		params: Default::default(),
		authorization_token: None,
	};

	let encoded = encode_message(&msg, Version::Draft18);
	let decoded: PublishNamespace = decode_message(&encoded, Version::Draft18).unwrap();

	assert_eq!(decoded.request_id, RequestId(5));
	assert_eq!(decoded.track_namespace.as_str(), "v18/broadcast");
}

fn hop_path(ids: &[u64]) -> cluster::HopPath {
	let hops: Vec<crate::Hop> = ids.iter().map(|&id| crate::Hop::new(id).unwrap()).collect();
	cluster::HopPath::new(crate::Hops::try_from(hops).unwrap())
}

/// An update carries only what changed, and a cost that dropped to 0 is an explicit 0:
/// REQUEST_UPDATE keeps an omitted parameter, so leaving it out would keep the old price.
#[test]
fn update_carries_only_the_change_and_an_explicit_zero() {
	let held = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 4,
	};
	let cheaper = cluster::Advert {
		cost: 0,
		..held.clone()
	};

	let msg = PublishNamespaceUpdate::between(RequestId(2), &held, &cheaper);
	assert_eq!(msg.hops, None, "an unchanged path is omitted");
	assert_eq!(msg.cost, Some(0), "a cost of 0 is sent explicitly");

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let encoded = encode_message(&msg, version);
		let decoded: PublishNamespaceUpdate = decode_message(&encoded, version).unwrap();
		assert_eq!(decoded, msg, "{version}");
		assert_eq!(decoded.apply(&held), cheaper, "{version}");
	}

	let rerouted = cluster::Advert {
		hops: hop_path(&[7, 11]),
		cost: 4,
	};
	let msg = PublishNamespaceUpdate::between(RequestId(4), &held, &rerouted);
	assert_eq!(msg.hops, Some(hop_path(&[7, 11])));
	assert_eq!(msg.cost, None, "an unchanged cost is omitted");
	let decoded: PublishNamespaceUpdate =
		decode_message(&encode_message(&msg, Version::Draft18), Version::Draft18).unwrap();
	assert_eq!(decoded.apply(&held), rerouted);
}

#[test]
fn test_announce_rejects_parameters() {
	#[rustfmt::skip]
		let invalid_bytes = vec![
			0x01, // namespace length
			0x04, 0x74, 0x65, 0x73, 0x74, // "test"
			0x01, // INVALID: num_params = 1
		];

	let result: Result<PublishNamespace, _> = decode_message(&invalid_bytes, Version::Draft18);
	assert!(result.is_err());
}
