use super::*;

/// A short read must leave the decoder where it was, or a retry with more bytes
/// would start mid-value.
#[test]
fn short_consumes_nothing() {
	let mut r = Decoder::new(&[0x05, b'a', b'b'], Form::Quic);
	assert!(matches!(r.bytes(), Err(DecodeError::Short)));
	assert_eq!(r.remaining(), 3);

	let mut r = Decoder::new(&[0x40], Form::Quic);
	assert!(matches!(r.varint(), Err(DecodeError::Short)));
	assert_eq!(r.remaining(), 1);
}

/// A short read reports how much it needed from the start, so a reader can wait for
/// all of it rather than retry once per byte.
#[test]
fn short_reports_what_it_needed() {
	let mut r = Decoder::new(&[0x01, 0x05, b'a', b'b'], Form::Quic);
	assert_eq!(r.varint().unwrap(), 1);
	assert!(matches!(r.bytes(), Err(DecodeError::Short)));
	assert_eq!(r.need(), 7, "a 5 byte body after two prefix bytes");

	let mut r = Decoder::new(&[0x40], Form::Quic);
	assert!(matches!(r.varint(), Err(DecodeError::Short)));
	assert_eq!(r.need(), 2);
}
