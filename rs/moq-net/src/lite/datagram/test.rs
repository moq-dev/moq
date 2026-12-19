use super::*;

#[test]
fn invalid_types_never_reach_a_subscription() {
	// 0x0 is the only type.
	for body in [
		&[][..],
		&[0x80][..],
		&[1, 1, 2, 3][..],
		&[2, 1, 2, 3][..],
		&[0xff; 9][..],
	] {
		assert!(Datagram::decode(Bytes::copy_from_slice(body), Version::Lite07).is_err());
	}
}

#[test]
fn roundtrip() {
	let original = Datagram {
		subscribe: 1,
		sequence: Some(42),
		timestamp: 1_000,
		payload: Bytes::from_static(b"hello"),
	};
	for version in [Version::Lite05, Version::Lite06] {
		let buf = original.encode_bytes(version).unwrap();
		let decoded = Datagram::decode(buf, version).unwrap();
		assert_eq!(decoded, original);
	}
	// Lite-07 has no sequence.
	let buf = original.encode_bytes(Version::Lite07).unwrap();
	let decoded = Datagram::decode(buf, Version::Lite07).unwrap();
	assert_eq!(
		decoded,
		Datagram {
			sequence: None,
			..original
		}
	);
}

#[test]
fn a_legacy_datagram_needs_its_sequence() {
	let dg = Datagram {
		subscribe: 1,
		sequence: None,
		timestamp: 3,
		payload: Bytes::from_static(b"x"),
	};
	assert!(dg.encode_bytes(Version::Lite06).is_err());
}

#[test]
fn no_inner_length_prefix() {
	// The payload is boundary-delimited, so the encoding is exactly the three
	// varints followed by the raw bytes (5 here) with nothing in between.
	let dg = Datagram {
		subscribe: 1,
		sequence: Some(2),
		timestamp: 3,
		payload: Bytes::from_static(b"world"),
	};
	let buf = dg.encode_bytes(Version::Lite05).unwrap();
	assert_eq!(buf.len(), 8);
	assert_eq!(&buf[3..], b"world");
}

#[test]
fn a_scale_less_lite07_datagram_carries_its_bare_timestamp() {
	// A scale-less track's timestamp is the producer's bare value, its only key.
	let dg = Datagram {
		subscribe: 1,
		sequence: None,
		timestamp: 2,
		payload: Bytes::from_static(b"world"),
	};
	let buf = dg.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(&buf[..], b"\x00\x01\x02world");
	assert_eq!(Datagram::decode(buf, Version::Lite07).unwrap(), dg);
}

#[test]
fn rejects_old_versions() {
	let dg = Datagram {
		subscribe: 1,
		sequence: Some(2),
		timestamp: 3,
		payload: Bytes::from_static(b"x"),
	};
	assert!(matches!(dg.encode_bytes(Version::Lite04), Err(EncodeError::Version)));
	assert!(matches!(
		Datagram::decode(Bytes::from_static(b"\x01\x02\x03x"), Version::Lite04),
		Err(DecodeError::Version)
	));
}

#[test]
fn the_request_roundtrips_on_lite07_only() {
	let request = Datagrams {
		id: 7,
		broadcast: Path::from_static("room/alice"),
		identity: None,
		node: Some(crate::route::NodeName {
			relay: crate::NodeId::new(0x7a3f).unwrap(),
			marked: false,
		}),
		track: "audio".into(),
		priority: -3,
	};
	let buf = request.encode_bytes(Version::Lite07).unwrap();
	let (decoded, _) = Datagrams::decode_slice(&buf, Version::Lite07).unwrap();
	assert_eq!(decoded.id, 7);
	assert_eq!(decoded.broadcast, request.broadcast);
	assert_eq!(
		decoded.node,
		Some(crate::route::NodeName {
			relay: crate::NodeId::new(0x7a3f).unwrap(),
			marked: false,
		})
	);
	assert_eq!(decoded.track, "audio");
	assert_eq!(decoded.priority, -3);
	assert!(matches!(
		request.encode_bytes(Version::Lite06),
		Err(EncodeError::Version)
	));

	let update = DatagramsUpdate { priority: 9 };
	let buf = update.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(DatagramsUpdate::decode_slice(&buf, Version::Lite07).unwrap().0, update);

	for timescale in [None, Some(Timescale::MILLI)] {
		let info = DatagramsInfo { priority: 2, timescale };
		let buf = info.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(DatagramsInfo::decode_slice(&buf, Version::Lite07).unwrap().0, info);
	}
}
