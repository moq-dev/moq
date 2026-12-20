use super::*;
#[test]
fn inflated_size_is_admitted_before_any_inflate() {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast
		.create_track(
			"data",
			crate::track::Info::default().with_compression(crate::track::Compression::Deflate),
		)
		.unwrap();
	let group = track.append_next().unwrap();
	let header = crate::frame::Header {
		info: crate::frame::Info {
			size: 1,
			timestamp: crate::Timestamp::unscaled(group.start),
		},
		fields: None,
		inflated: inflated(Some(crate::group::MAX_CACHE_BYTES + 1), true).unwrap(),
	};
	assert!(matches!(
		group.create_object(header),
		Err(Error::Stream(crate::StreamError::FrameTooLarge))
	));
}

fn property(id: u64, value: u64) -> Property {
	Property {
		id,
		value: Value::Int(value),
	}
}
#[test]
fn sizes_are_known_and_unknown_properties_survive() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let unknown = property(0x8800, 7);
		let wire = compression(serialize([&unknown], version).unwrap(), version, Some(123)).unwrap();
		let decoded = read(&wire.into(), version).unwrap();
		assert_eq!(decoded.inflated, Some(123));
		assert_eq!(listed(&decoded.properties, version), [unknown]);
		assert_eq!(inflated(Some(0), true).unwrap(), Some(0));
		assert!(inflated(None, true).is_err());
		assert!(inflated(Some(0), false).is_err());
	}
}
#[test]
fn a_status_cannot_declare_an_inflated_size() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let size = property(super::super::flate::INFLATED, 0);
		for value in [
			size.clone(),
			Property {
				id: 0x0b,
				value: Value::Bytes(serialize([&size], version).unwrap().into()),
			},
		] {
			let wire = serialize([&value], version).unwrap();
			assert!(matches!(unframed(&wire.into(), version), Err(Error::MalformedTrack)));
		}
	}
}

#[test]
fn sealed_sizes_are_forwarded_or_refused_without_rewriting() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let sealed = Property {
			id: 0x0b,
			value: Value::Bytes(
				serialize([&property(super::super::flate::INFLATED, 23)], version)
					.unwrap()
					.into(),
			),
		};
		let wire = serialize([&sealed], version).unwrap();
		let decoded = read(&wire.clone().into(), version).unwrap();
		assert_eq!(decoded.inflated, Some(23));
		assert!(super::super::flate::egress_object(&decoded.properties, Some(version), true).is_ok());
		assert!(matches!(
			super::super::flate::egress_object(&decoded.properties, Some(version), false),
			Err(Error::Stream(crate::StreamError::NotSupported))
		));
		assert_eq!(compression(wire.clone(), version, Some(23)).unwrap(), wire);
		assert!(matches!(
			compression(wire.clone(), version, None),
			Err(Error::Stream(crate::StreamError::NotSupported))
		));
		assert!(matches!(
			compression(wire.clone(), version, Some(24)),
			Err(Error::Stream(crate::StreamError::NotSupported))
		));
		let repeated = serialize([&sealed, &property(super::super::flate::INFLATED, 23)], version).unwrap();
		assert!(read(&repeated.into(), version).is_err());
	}
}

/// `timestamp_object_id` encodes monotonic, tied, and backwards DTS values into strictly
/// increasing Object IDs with an optional `TIMESTAMP_TIE (0x40B72)` property.
#[test]
fn timestamp_object_id_and_tie_roundtrip() {
	let group = 1000u64;

	// Monotonic: oid = dts - group, tie = 0.
	let mut prior = None;
	let mono: Vec<_> = [1000u64, 1033, 1066]
		.into_iter()
		.map(|dts| {
			let pair = timestamp_object_id(group, prior, dts);
			prior = Some(pair.0);
			pair
		})
		.collect();
	assert_eq!(mono, [(0, 0), (33, 0), (66, 0)]);

	// Consecutive ties: oid increments by 1, tie tracks offset.
	let mut prior = None;
	let tied: Vec<_> = [1000u64, 1000, 1000]
		.into_iter()
		.map(|dts| {
			let pair = timestamp_object_id(group, prior, dts);
			prior = Some(pair.0);
			pair
		})
		.collect();
	assert_eq!(tied, [(0, 0), (1, 1), (2, 2)]);

	// Backwards DTS bridging: oid increments by 1, tie absorbs the delta.
	let mut prior = None;
	let backwards: Vec<_> = [1000u64, 1100, 1033]
		.into_iter()
		.map(|dts| {
			let pair = timestamp_object_id(group, prior, dts);
			prior = Some(pair.0);
			pair
		})
		.collect();
	assert_eq!(backwards, [(0, 0), (100, 0), (101, 68)]);

	// Roundtrip TIMESTAMP_TIE alone, with PRIOR_GROUP_ID_GAP, inside Immutable Properties,
	// and reject duplicates.
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		assert!(own_properties(None, Some(0), version).unwrap().is_empty());
		let tie_only = Bytes::from(own_properties(None, Some(7), version).unwrap());
		let decoded = read(&tie_only, version).unwrap();
		assert_eq!(decoded.group_gap, None, "{version}");
		assert_eq!(decoded.tie, Some(7), "{version}");

		let both = Bytes::from(own_properties(Some(3), Some(12), version).unwrap());
		let decoded = read(&both, version).unwrap();
		assert_eq!(decoded.group_gap, Some(3), "{version}");
		assert_eq!(decoded.tie, Some(12), "{version}");

		let sealed = Property {
			id: 0x0b,
			value: Value::Bytes(serialize([&property(TIMESTAMP_TIE, 9)], version).unwrap().into()),
		};
		let wire = serialize([&sealed], version).unwrap();
		assert_eq!(read(&wire.into(), version).unwrap().tie, Some(9), "{version}");

		let repeated = serialize([&sealed, &property(TIMESTAMP_TIE, 2)], version).unwrap();
		assert!(matches!(read(&repeated.into(), version), Err(Error::MalformedTrack)));
	}
}
