use super::*;

const DRAFTS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

#[test]
fn key_six_is_opaque_on_every_draft() {
	for version in DRAFTS {
		for bytes in [
			Bytes::from_static(&[0x06, 42]),
			Bytes::from_static(&[0x0b, 2, 0x06, 42]),
		] {
			let decoded = read(&bytes, version).unwrap();
			assert_eq!(
				write(&decoded.properties, Some(version), version).unwrap(),
				bytes,
				"{version}"
			);
		}
	}
}

#[test]
fn cached_bytes_do_not_retain_the_receive_buffer() {
	use std::sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	};
	struct Buffer {
		bytes: Vec<u8>,
		dropped: Arc<AtomicBool>,
	}
	impl AsRef<[u8]> for Buffer {
		fn as_ref(&self) -> &[u8] {
			&self.bytes
		}
	}
	impl Drop for Buffer {
		fn drop(&mut self) {
			self.dropped.store(true, Ordering::Relaxed);
		}
	}
	let dropped = Arc::new(AtomicBool::new(false));
	let mut bytes = vec![0; 65536];
	bytes[..3].copy_from_slice(&[5, 1, 42]);
	let received = Bytes::from_owner(Buffer {
		bytes,
		dropped: dropped.clone(),
	})
	.slice(..3);
	let decoded = read(&received, Version::Draft22).unwrap();
	drop(received);
	assert!(dropped.load(Ordering::Relaxed));
	assert_eq!(
		listed(&decoded.properties, Version::Draft22)[0].value,
		Value::Bytes(Bytes::from_static(&[42]))
	);
}

/// Nothing reads time from an object: a Timestamp, mutable or sealed, is a property
/// like any other, which passes between moq-transport peers byte for byte.
#[test]
fn a_timestamp_passes_through_untouched() {
	for version in DRAFTS {
		for bytes in [
			Bytes::from_static(&[0x10, 42, 0x20, 7]),
			Bytes::from_static(&[0x0b, 2, 0x10, 42, 0x10 - 0x0b, 50]),
		] {
			let decoded = read(&bytes, version).unwrap();
			assert_eq!(
				write(&decoded.properties, Some(version), version).unwrap(),
				bytes,
				"{version}"
			);
			let status = unframed(&bytes, version).unwrap();
			assert_eq!(write(&status, Some(version), version).unwrap(), bytes, "{version}");
			assert!(check(&bytes, version).is_ok());
		}
	}
}

/// The Prior Group ID Gap is read wherever it is, and stays in the block, which a relay
/// forwards unchanged. One object may name it once.
#[test]
fn the_prior_group_id_gap_is_read_and_kept() {
	for version in DRAFTS {
		let outer = Bytes::from(own_properties(Some(2), None, version).unwrap());
		let decoded = read(&outer, version).unwrap();
		assert_eq!(decoded.group_gap, Some(2), "{version}");
		assert_eq!(decoded.gap, None, "{version}");
		assert_eq!(write(&decoded.properties, Some(version), version).unwrap(), outer);

		let sealed = Bytes::from_static(&[0x0b, 2, 0x3c, 5]);
		assert_eq!(read(&sealed, version).unwrap().group_gap, Some(5), "{version}");

		for repeated in [&[0x3c, 1, 0, 1][..], &[0x0b, 2, 0x3c, 5, 0x3c - 0x0b, 5][..]] {
			assert!(matches!(
				read(&Bytes::copy_from_slice(repeated), version),
				Err(Error::MalformedTrack)
			));
		}
	}
}

/// Draft-22 assigns 0x06 to SUBGROUP_DELIVERY_TIMEOUT, so it cannot cross that boundary.
#[test]
fn key_six_follows_its_draft() {
	let bytes = Bytes::from_static(&[0x06, 42, 0x1a, 7]);
	let decoded = read(&bytes, Version::Draft22).unwrap();
	assert_eq!(
		write(&decoded.properties, Some(Version::Draft22), Version::Draft22).unwrap(),
		bytes
	);

	// Between draft-18 and draft-22 neither reading survives: a mutable one is dropped.
	let modern = Bytes::from_static(&[0x20, 7]);
	assert_eq!(
		write(&decoded.properties, Some(Version::Draft22), Version::Draft18).unwrap(),
		modern
	);
	let legacy = read(&bytes, Version::Draft18).unwrap();
	assert_eq!(
		write(&legacy.properties, Some(Version::Draft18), Version::Draft22).unwrap(),
		modern
	);

	// A sealed one is refused.
	let sealed = Bytes::from_static(&[0x0b, 2, 0x06, 42]);
	let decoded = read(&sealed, Version::Draft22).unwrap();
	assert_eq!(
		write(&decoded.properties, Some(Version::Draft22), Version::Draft22).unwrap(),
		sealed
	);
	assert!(matches!(
		write(&decoded.properties, Some(Version::Draft22), Version::Draft18),
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
	let legacy = read(&sealed, Version::Draft18).unwrap();
	assert!(matches!(
		write(&legacy.properties, Some(Version::Draft18), Version::Draft22),
		Err(Error::Stream(crate::StreamError::NotSupported))
	));
}

#[test]
fn immutable_lists_validate_nested_blocks_and_integer_forms() {
	for bytes in [&[0x0b, 2, 0x0b, 0][..], &[0x0b, 0, 0, 0][..], &[0x0b, 1, 2][..]] {
		assert!(read(&Bytes::copy_from_slice(bytes), Version::Draft22).is_err());
	}
	// Draft-18 permits this nonminimal seven-byte value.
	let bytes = Bytes::from_static(&[0x0b, 8, 2, 0xfc, 0, 0, 0, 0, 0, 1]);
	let decoded = read(&bytes, Version::Draft18).unwrap();
	assert_eq!(
		write(&decoded.properties, Some(Version::Draft18), Version::Draft22).unwrap(),
		bytes
	);
}
