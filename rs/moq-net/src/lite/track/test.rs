use super::*;

fn info_sample() -> TrackInfo {
	TrackInfo {
		refresh: crate::track::Refresh::default(),
		priority: 7,
		max_age: Some(Duration::from_millis(2000)),
		timescale: Some(Timescale::MICRO),
		compression: Compression::None,
	}
}

fn info_roundtrip(version: Version, info: &TrackInfo) -> TrackInfo {
	let mut buf = Vec::new();
	info.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	let mut slice = buf.as_slice();
	crate::coding::decode_buf(&mut slice, version, |r, v| TrackInfo::decode_msg(r, v)).unwrap()
}

#[test]
fn refresh_is_lite07_only() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for ratio in [None, Some(0), Some(1), Some(u32::MAX)] {
			for interval in [None, Some(Duration::ZERO), Some(Duration::from_millis(1500))] {
				let refresh = crate::track::Refresh::default()
					.with_ratio(ratio)
					.with_interval(interval);
				let info = TrackInfo {
					refresh,
					..info_sample()
				};
				let expected = match version.has_refresh() {
					true => refresh,
					false => crate::track::Refresh::default(),
				};
				assert_eq!(info_roundtrip(version, &info).refresh, expected);
			}
		}
	}
}

#[test]
fn optional_max_age_roundtrips() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for max_age in [None, Some(Duration::ZERO), Some(Duration::from_secs(30))] {
			let info = TrackInfo {
				max_age,
				..info_sample()
			};
			assert_eq!(info_roundtrip(version, &info).max_age, max_age);
		}
	}
}

#[test]
fn lite07_reserves_zero_for_none_and_offsets_finite_ages() {
	for (age, encoded) in [
		(None, 0),
		(Some(Duration::ZERO), 1),
		(Some(Duration::from_millis(10)), 11),
	] {
		let mut buf = Vec::new();
		TrackInfo {
			max_age: age,
			..info_sample()
		}
		.encode_msg(&mut Encoder::new(&mut buf, Version::Lite07.into()), Version::Lite07)
		.unwrap();
		assert_eq!(buf[1], encoded);
	}
}

#[test]
fn legacy_unlimited_range_stays_safe_for_old_readers() {
	for version in [Version::Lite05, Version::Lite06] {
		for millis in [LEGACY_UNLIMITED - 1, LEGACY_UNLIMITED, 1 << 53, 1 << 60, (1 << 62) - 1] {
			let mut raw = Vec::new();
			let w = &mut Encoder::new(&mut raw, version.into());
			w.u8(0);
			super::super::subscribe::pad_group_order(w, version).unwrap();
			w.varint(millis).unwrap();
			w.varint(1000u64).unwrap();
			let decoded = TrackInfo::decode_msg(&mut Decoder::new(&raw, version.into()), version).unwrap();
			assert_eq!(
				decoded.max_age,
				(millis < LEGACY_UNLIMITED).then(|| Duration::from_millis(millis))
			);
			let info = TrackInfo {
				max_age: Some(Duration::from_millis(millis)),
				..info_sample()
			};
			let mut encoded = Vec::new();
			info.encode_msg(&mut Encoder::new(&mut encoded, version.into()), version)
				.unwrap();
			let old_reader = &mut Decoder::new(&encoded, version.into());
			old_reader.u8().unwrap();
			super::super::subscribe::skip_group_order(old_reader, version).unwrap();
			assert_eq!(old_reader.varint().unwrap(), millis.min(LEGACY_UNLIMITED));
		}
	}
}

#[test]
fn track_info_roundtrips_on_lite05() {
	let got = info_roundtrip(Version::Lite05, &info_sample());
	assert_eq!(got.priority, 7);
	assert_eq!(got.max_age, Some(Duration::from_millis(2000)));
	assert_eq!(got.timescale, None, "lite-05 frame timestamps are not media time");
	assert_eq!(
		info_roundtrip(Version::Lite07, &info_sample()).timescale,
		Some(Timescale::MICRO)
	);
}

/// A TRACK_INFO without a max age is a track with no publisher limit, never the zero an
/// authored track defaults to.
#[test]
fn a_received_track_without_a_max_age_has_no_limit() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let sent = TrackInfo {
			max_age: None,
			..info_sample()
		};
		let info = crate::track::Info::from(info_roundtrip(version, &sent));
		assert_eq!(info.max_age, None, "{version}");
	}
}

#[test]
fn track_info_defaults_match_cross_language_wire_bytes() {
	// The default authored track is untimed, which lite-05 declares as milliseconds, and
	// advertises the default zero max age.
	let info = TrackInfo::serve(&crate::track::Info::default(), Version::Lite05);
	let mut buf = Vec::new();
	info.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();

	assert_eq!(buf, [0x05, 0x80, 0x00, 0x00, 0x43, 0xe8]);
}

#[test]
fn lite07_encodes_an_untimed_track_as_zero() {
	let info = TrackInfo {
		timescale: None,
		..info_sample()
	};
	let buf = info.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(buf.last(), Some(&0));
	assert_eq!(info_roundtrip(Version::Lite07, &info).timescale, None);
}

#[test]
fn lite06_declares_every_track_in_milliseconds_and_reads_none_back() {
	for version in [Version::Lite05, Version::Lite06] {
		let info = TrackInfo {
			timescale: None,
			..info_sample()
		};
		assert_eq!(info_roundtrip(version, &info).timescale, None);
	}
}

#[test]
fn lite06_rejects_a_zero_timescale() {
	for version in [Version::Lite05, Version::Lite06] {
		let mut raw = Vec::new();
		let w = &mut Encoder::new(&mut raw, version.into());
		w.u8(0);
		super::super::subscribe::pad_group_order(w, version).unwrap();
		w.varint(0u64).unwrap();
		w.varint(0u64).unwrap();
		assert!(matches!(
			TrackInfo::decode_msg(&mut Decoder::new(&raw, version.into()), version),
			Err(DecodeError::InvalidValue)
		));
	}
}

#[test]
fn lite07_carries_the_compression_codec() {
	for compression in [Compression::None, Compression::Deflate] {
		let info = TrackInfo {
			compression,
			..info_sample()
		};
		let buf = info.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(buf.last(), Some(&(compression as u8)));
		assert_eq!(info_roundtrip(Version::Lite07, &info).compression, compression);
	}

	// The message body, without its length prefix, ends in the codec id.
	let mut buf = Vec::new();
	TrackInfo {
		compression: Compression::Deflate,
		..info_sample()
	}
	.encode_msg(&mut Encoder::new(&mut buf, Version::Lite07.into()), Version::Lite07)
	.unwrap();
	// An unknown codec id, still a one-byte varint.
	*buf.last_mut().unwrap() = 2;
	let mut slice = buf.as_slice();
	assert!(matches!(
		crate::coding::decode_buf(&mut slice, Version::Lite07, |r, v| TrackInfo::decode_msg(r, v)),
		Err(DecodeError::InvalidValue)
	));
}

/// An older peer cannot be told, so a compressed track is never described to one.
#[test]
fn compression_needs_lite07() {
	let info = TrackInfo {
		compression: Compression::Deflate,
		..info_sample()
	};
	for version in [Version::Lite05, Version::Lite06] {
		assert!(
			matches!(info.encode_bytes(version), Err(EncodeError::Version)),
			"{version}"
		);
		let plain = TrackInfo {
			compression: Compression::None,
			..info_sample()
		};
		assert_eq!(info_roundtrip(version, &plain).compression, Compression::None);
	}
}

#[test]
fn track_info_errors_before_lite05() {
	let mut buf = Vec::new();
	assert!(
		info_sample()
			.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
			.is_err()
	);
}

#[test]
fn track_info_roundtrips_varint_and_priority_bounds() {
	let info = TrackInfo {
		refresh: crate::track::Refresh::default(),
		priority: i8::MIN,
		max_age: None,
		timescale: Some(Timescale::new((1u64 << 62) - 1).unwrap()),
		compression: Compression::None,
	};
	let got = info_roundtrip(Version::Lite05, &info);
	assert_eq!(got.priority, i8::MIN);
	let info = TrackInfo {
		priority: i8::MAX,
		..info
	};
	assert_eq!(info_roundtrip(Version::Lite05, &info).priority, i8::MAX);
	assert_eq!(got.max_age, info.max_age);
	assert_eq!(
		got.timescale, None,
		"lite-05 timestamps are dropped, whatever scale they declare"
	);
	assert_eq!(info_roundtrip(Version::Lite07, &info).timescale, info.timescale);
}

#[test]
fn track_info_rounds_sub_millisecond_max_age_up() {
	let info = TrackInfo {
		refresh: crate::track::Refresh::default(),
		priority: 0,
		max_age: Some(Duration::from_nanos(999_999)),
		timescale: Some(Timescale::MILLI),
		compression: Compression::None,
	};
	for version in [Version::Lite05, Version::Lite07] {
		let got = info_roundtrip(version, &info);
		assert_eq!(got.max_age, Some(Duration::from_millis(1)), "{version:?}");
	}
}

#[test]
fn track_info_encode_rejects_max_age_past_varint() {
	// Lite-07 varints carry the whole u64, and the age goes on the wire plus one.
	let info = TrackInfo {
		refresh: crate::track::Refresh::default(),
		priority: 7,
		max_age: Some(Duration::from_millis(u64::MAX)),
		timescale: Some(Timescale::MILLI),
		compression: Compression::None,
	};
	// The partial bytes are the Writer's to drop; see `a_failed_encode_leaves_no_partial_bytes`.
	assert!(matches!(
		info.encode_bytes(Version::Lite07),
		Err(EncodeError::BoundsExceeded)
	));
}

/// Lite-07 names the node right after the identity; older versions carry none, so
/// the publisher always selects.
#[test]
fn track_request_names_its_node_on_lite07_only() {
	let msg = Track {
		identity: None,
		node: Some(crate::route::NodeName {
			relay: crate::NodeId::new(5).unwrap(),
			marked: false,
		}),
		broadcast: Path::from_static("room"),
		track: Cow::Borrowed("v"),
	};
	let buf = msg.encode_bytes(Version::Lite07).unwrap();
	// Length, the path, an empty unminted identity, the node with its Marked, then the
	// track name.
	assert_eq!(&buf[..], [11, 4, b'r', b'o', b'o', b'm', 0, 0, 5, 0, 1, b'v']);
	assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, msg.node);

	// A request may name a node's marked identity, and a Marked past 1 is refused.
	let marked = Track {
		node: msg.node.map(|node| crate::route::NodeName { marked: true, ..node }),
		..msg.clone()
	};
	let buf = marked.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(buf[9], 1);
	assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, marked.node);
	let mut bad = buf.to_vec();
	bad[9] = 2;
	assert!(Track::decode_slice(&bad, Version::Lite07).is_err());

	// No node is a Node ID of 0, which nothing follows.
	let unnamed = Track {
		node: None,
		..msg.clone()
	};
	let buf = unnamed.encode_bytes(Version::Lite07).unwrap();
	assert_eq!(&buf[..], [10, 4, b'r', b'o', b'o', b'm', 0, 0, 0, 1, b'v']);
	assert_eq!(Track::decode_slice(&buf, Version::Lite07).unwrap().0.node, None);

	let buf = msg.encode_bytes(Version::Lite06).unwrap();
	assert_eq!(&buf[..], [7, 4, b'r', b'o', b'o', b'm', 1, b'v']);
	assert_eq!(Track::decode_slice(&buf, Version::Lite06).unwrap().0.node, None);
}

#[test]
fn track_request_roundtrips_on_lite05() {
	let msg = Track {
		identity: None,
		node: None,
		broadcast: Path::from_static("room"),
		track: Cow::Borrowed("video"),
	};
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	let mut slice = buf.as_slice();
	let got = crate::coding::decode_from(&mut slice, Version::Lite05, Track::decode_msg).unwrap();
	assert_eq!(got.broadcast, Path::from_static("room"));
	assert_eq!(got.track, "video");
}

#[test]
fn track_request_errors_before_lite05() {
	let msg = Track {
		identity: None,
		node: None,
		broadcast: Path::from_static("room"),
		track: Cow::Borrowed("video"),
	};
	let mut buf = Vec::new();
	assert!(
		msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
			.is_err()
	);
}
