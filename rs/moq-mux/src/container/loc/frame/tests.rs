use super::*;

/// Test helper: write a u64 as a QUIC varint into `buf`.
fn write_varint(buf: &mut BytesMut, value: u64) {
	varint::encode_quic(value, buf).unwrap();
}

fn frame(timestamp: u64, timescale: Option<u64>, payload: &'static [u8]) -> Frame {
	Frame {
		timestamp,
		timescale: timescale.map(|scale| Timescale::new(scale).unwrap()),
		payload: Bytes::from_static(payload),
	}
}

#[test]
fn roundtrip() {
	for timescale in [None, Some(1), Some(48_000), Some(90_000)] {
		let input = frame(12345, timescale, b"hello world");
		let decoded = decode(encode(&input).unwrap()).unwrap();
		assert_eq!(decoded.timestamp, input.timestamp);
		assert_eq!(decoded.timescale, input.timescale);
		assert_eq!(decoded.payload, input.payload);
	}
}

/// The widest properties still fit, and a value past the varint range is refused.
#[test]
fn roundtrip_widest_properties() {
	let max = (1 << 62) - 1;
	let input = frame(max, Some(max), b"payload");
	let decoded = decode(encode(&input).unwrap()).unwrap();
	assert_eq!(decoded.timestamp, input.timestamp);
	assert_eq!(decoded.timescale, input.timescale);
	assert_eq!(decoded.payload, input.payload);
	assert!(matches!(
		encode(&frame(max + 1, None, b"payload")),
		Err(Error::OutOfRange(_))
	));
}

#[test]
fn encode_timescale_before_timestamp() {
	// 0x08 then a delta of 8 to reach 0x10, matching the hand-built frame below.
	let encoded = encode(&frame(96_000, Some(48_000), b"payload")).unwrap();

	let mut props = BytesMut::new();
	write_varint(&mut props, PROP_TIMESCALE);
	write_varint(&mut props, 48_000);
	write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE);
	write_varint(&mut props, 96_000);
	let mut expected = BytesMut::new();
	write_varint(&mut expected, props.len() as u64);
	expected.extend_from_slice(&props);
	expected.extend_from_slice(b"payload");

	assert_eq!(encoded, expected.freeze());
}

#[test]
fn decode_per_frame_timescale() {
	// Manually craft: properties = [delta=0x08 timescale=48000, delta=0x08 (abs=0x10) timestamp=96000]
	let mut props = BytesMut::new();
	write_varint(&mut props, PROP_TIMESCALE);
	write_varint(&mut props, 48_000);
	write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE); // delta = 8
	write_varint(&mut props, 96_000);

	let mut frame = BytesMut::new();
	write_varint(&mut frame, props.len() as u64);
	frame.extend_from_slice(&props);
	frame.extend_from_slice(b"payload");

	let decoded = decode(frame.freeze()).unwrap();
	assert_eq!(decoded.timestamp, 96_000);
	assert_eq!(decoded.timescale, Some(Timescale::new(48_000).unwrap()));
	assert_eq!(decoded.payload, Bytes::from_static(b"payload"));
}

#[test]
fn decode_skips_video_config() {
	// properties = [delta=0x0d (video config) bytes=[1,2,3], delta=0x03 (abs=0x10) timestamp=10]
	let mut props = BytesMut::new();
	write_varint(&mut props, 0x0d);
	write_varint(&mut props, 3); // length
	props.extend_from_slice(&[0x01, 0x02, 0x03]);
	write_varint(&mut props, PROP_TIMESTAMP - 0x0d); // delta = 3
	write_varint(&mut props, 10);

	let mut frame = BytesMut::new();
	write_varint(&mut frame, props.len() as u64);
	frame.extend_from_slice(&props);
	frame.extend_from_slice(b"data");

	let decoded = decode(frame.freeze()).unwrap();
	assert_eq!(decoded.timestamp, 10);
	assert_eq!(decoded.timescale, None);
	assert_eq!(decoded.payload, Bytes::from_static(b"data"));
}

#[test]
fn decode_missing_timestamp_errors() {
	// properties = [delta=0x08 timescale=1000], no timestamp
	let mut props = BytesMut::new();
	write_varint(&mut props, PROP_TIMESCALE);
	write_varint(&mut props, 1000);

	let mut frame = BytesMut::new();
	write_varint(&mut frame, props.len() as u64);
	frame.extend_from_slice(&props);
	frame.extend_from_slice(b"x");

	assert!(matches!(decode(frame.freeze()), Err(Error::MissingTimestamp)));
}

#[test]
fn decode_empty_properties_errors() {
	let mut frame = BytesMut::new();
	write_varint(&mut frame, 0);
	frame.extend_from_slice(b"payload");

	assert!(matches!(decode(frame.freeze()), Err(Error::MissingTimestamp)));
}

#[test]
fn decode_rejects_zero_timescale() {
	// Per-frame 0x08 timescale of 0 is invalid (would divide by zero).
	let mut props = BytesMut::new();
	write_varint(&mut props, PROP_TIMESCALE);
	write_varint(&mut props, 0);
	write_varint(&mut props, PROP_TIMESTAMP - PROP_TIMESCALE);
	write_varint(&mut props, 10);

	let mut frame = BytesMut::new();
	write_varint(&mut frame, props.len() as u64);
	frame.extend_from_slice(&props);
	frame.extend_from_slice(b"x");

	assert!(matches!(decode(frame.freeze()), Err(Error::MalformedProperties)));
}

#[test]
fn decode_overflowing_properties_length_errors() {
	let mut frame = BytesMut::new();
	write_varint(&mut frame, 100); // claims 100 bytes of properties
	frame.extend_from_slice(&[0x10]); // only 1 byte follows

	assert!(matches!(decode(frame.freeze()), Err(Error::MalformedProperties)));
}

#[test]
fn decode_accepts_draft03_timestamp() {
	// A draft-03 peer wrote the Timestamp at 0x06 instead of 0x10.
	let mut props = BytesMut::new();
	write_varint(&mut props, PROP_TIMESTAMP_DRAFT03);
	write_varint(&mut props, 4242);

	let mut frame = BytesMut::new();
	write_varint(&mut frame, props.len() as u64);
	frame.extend_from_slice(&props);
	frame.extend_from_slice(b"payload");

	let decoded = decode(frame.freeze()).unwrap();
	assert_eq!(decoded.timestamp, 4242);
	assert_eq!(decoded.payload, Bytes::from_static(b"payload"));
}

#[test]
fn encode_uses_draft04_timestamp() {
	// The encoder emits 0x10, never the draft-03 id: the compat is decode-only.
	let encoded = encode(&frame(7, None, b"x")).unwrap();
	let props_len = encoded[0] as usize;
	assert_eq!(encoded[1..=props_len][0], PROP_TIMESTAMP as u8);
}

/// Each timing property appears once, and the draft-03 and draft-04 Timestamps are the same one.
#[test]
fn decode_rejects_repeated_timing() {
	let decode_props = |ids: &[u64]| {
		let mut props = BytesMut::new();
		let mut prev = 0;
		for id in ids {
			write_varint(&mut props, id - prev);
			write_varint(&mut props, 1000);
			prev = *id;
		}
		let mut frame = BytesMut::new();
		write_varint(&mut frame, props.len() as u64);
		frame.extend_from_slice(&props);
		decode(frame.freeze())
	};
	for ids in [
		[PROP_TIMESCALE, PROP_TIMESCALE, PROP_TIMESTAMP].as_slice(),
		&[PROP_TIMESTAMP, PROP_TIMESTAMP],
		&[PROP_TIMESTAMP_DRAFT03, PROP_TIMESTAMP_DRAFT03],
		&[PROP_TIMESTAMP_DRAFT03, PROP_TIMESTAMP],
	] {
		assert!(
			matches!(decode_props(ids), Err(Error::MalformedProperties)),
			"{ids:#x?}"
		);
	}
	// A repeated property we don't read is still skipped.
	assert_eq!(decode_props(&[0x02, 0x02, PROP_TIMESTAMP]).unwrap().timestamp, 1000);
}
