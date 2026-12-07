use super::*;

fn decode(buf: &[u8], version: Version) -> Result<ObjectDatagram, DecodeError> {
	let (datagram, used) = ObjectDatagram::decode_slice(buf, version)?;
	assert_eq!(used, buf.len(), "a datagram runs to its end");
	Ok(datagram)
}

const ALL: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

fn single(priority: Option<u8>) -> ObjectDatagram {
	ObjectDatagram {
		track_alias: 3,
		group_id: 42,
		object_id: None,
		publisher_priority: priority,
		end_of_group: true,
		properties: Some(vec![0x10, 0x05]),
		body: DatagramBody::Payload(Bytes::from_static(b"hello")),
	}
}

#[test]
fn roundtrip_every_draft() {
	for version in ALL {
		let datagram = single(Some(7));
		let buf = datagram.encode_bytes(version).unwrap();
		assert_eq!(buf[0], 0x07, "{version}: properties, end of group, object 0");
		assert_eq!(decode(&buf, version).unwrap(), datagram, "{version}");
	}
}

#[test]
fn explicit_object_id_and_status() {
	let datagram = ObjectDatagram {
		track_alias: 1,
		group_id: 2,
		object_id: Some(0),
		publisher_priority: Some(128),
		end_of_group: false,
		properties: None,
		body: DatagramBody::Status(0),
	};
	for version in ALL {
		let buf = datagram.encode_bytes(version).unwrap();
		assert_eq!(buf[0], 0x20, "{version}");
		assert_eq!(decode(&buf, version).unwrap(), datagram);
	}
}

#[test]
fn rejects_invalid_types() {
	for version in ALL {
		// A status that ends the group, the reserved bit, and a bit past the defined ones.
		for kind in [0x22u64, 0x10, 0x40] {
			let mut bytes = Vec::new();
			let mut w = Encoder::new(&mut bytes, version.into());
			w.varint(kind).unwrap();
			w.slice(&[0x01, 0x02, 0x03, 0x04]);
			assert!(
				ObjectDatagram::decode_slice(&bytes, version).is_err(),
				"{version}: {kind:#x}"
			);
		}
	}
}

#[test]
fn status_with_properties_needs_normal() {
	let datagram = ObjectDatagram {
		track_alias: 1,
		group_id: 2,
		object_id: Some(0),
		publisher_priority: Some(0),
		end_of_group: false,
		properties: Some(vec![0x10, 0x05]),
		body: DatagramBody::Status(3),
	};
	for version in ALL {
		let err = datagram.encode_bytes(version).unwrap_err();
		assert!(matches!(err, EncodeError::InvalidState), "{version}");
	}
}

#[test]
fn rejects_empty_properties() {
	// PROPERTIES and ZERO_OBJECT_ID, alias 1, group 2, priority 0, empty block.
	let bytes = [0x05, 0x01, 0x02, 0x00, 0x00, b'x'];
	assert!(matches!(
		ObjectDatagram::decode_slice(&bytes, Version::Draft18),
		Err(DecodeError::InvalidValue)
	));
}
