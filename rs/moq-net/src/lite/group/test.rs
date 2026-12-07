use super::*;

/// A partial group is self-describing: the stream says which frame it starts at.
#[test]
fn frame_start_roundtrips() {
	let msg = Group {
		subscribe: 1,
		key: 7,
		frame_start: 4,
	};
	for version in [Version::Lite06, Version::Lite07] {
		let mut buf = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
			.unwrap();
		let got = crate::coding::decode_buf(&mut buf.as_slice(), version, |r, v| Group::decode_msg(r, v)).unwrap();
		assert_eq!((got.key, got.frame_start), (7, 4), "{version:?}");
	}
}

/// An older peer would number the frames from 0 and silently misalign the group.
#[test]
fn frame_start_rejected_before_lite06() {
	let msg = Group {
		subscribe: 1,
		key: 7,
		frame_start: 4,
	};
	let mut buf = Vec::new();
	assert!(
		msg.encode_msg(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
			.is_err()
	);

	let whole = Group { frame_start: 0, ..msg };
	let mut buf = Vec::new();
	whole
		.encode_msg(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	let got = crate::coding::decode_buf(&mut buf.as_slice(), Version::Lite05, |r, v| Group::decode_msg(r, v)).unwrap();
	assert_eq!(got.frame_start, 0);
}

/// The size cap admits the longest header every version can carry: each field at its
/// form's largest value, whose minimal encoding is already that form's longest. Lite-07
/// fills the cap exactly, and one byte more is refused at the length prefix.
#[test]
fn the_longest_header_reads_back_under_the_cap() {
	let versions = [
		Version::Lite01,
		Version::Lite02,
		Version::Lite03,
		Version::Lite04,
		Version::Lite05,
		Version::Lite06,
		Version::Lite07,
	];
	for version in versions {
		let (max, longest) = match Form::from(version) {
			Form::Quic => (crate::coding::varint::MAX_QUIC, 8),
			Form::LeadingOnes => (u64::MAX, crate::coding::varint::MAX_LEN),
		};
		let fields = 2 + usize::from(version.has_frame_bounds());
		let msg = Group {
			subscribe: max,
			key: max,
			frame_start: if version.has_frame_bounds() { max } else { 0 },
		};

		let mut body = Vec::new();
		msg.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
			.unwrap();
		assert_eq!(body.len(), fields * longest, "{version:?}");
		assert!(body.len() <= <Group as Message>::MAX_SIZE, "{version:?}");

		let mut wire = Vec::new();
		msg.encode(&mut Encoder::new(&mut wire, version.into()), version)
			.unwrap();
		let (got, used) = Group::decode_slice(&wire, version).unwrap();
		assert_eq!(used, wire.len(), "{version:?}");
		assert_eq!(
			(got.subscribe, got.key, got.frame_start),
			(msg.subscribe, msg.key, msg.frame_start),
			"{version:?}"
		);
	}

	assert_eq!(<Group as Message>::MAX_SIZE, 27);
	let over = <Group as Message>::MAX_SIZE + 1;
	let mut wire = vec![over as u8];
	wire.resize(1 + over, 0);
	assert!(matches!(
		Group::decode_slice(&wire, Version::Lite07),
		Err(DecodeError::MessageTooLarge { size: 28, max: 27 })
	));
}
