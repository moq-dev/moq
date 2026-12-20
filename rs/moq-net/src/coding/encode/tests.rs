use super::*;

/// The prefix lands before the body, sized to it, even when it outgrows the one byte
/// reserved for it.
#[test]
fn prefix_varint_sizes_the_body() {
	for size in [0usize, 63, 64, 20_000] {
		let mut buf = vec![0xaa];
		let mut w = Encoder::new(&mut buf, Form::Quic);
		let prefix = w.prefix_varint();
		w.slice(&vec![0x55; size]);
		w.fill(prefix).unwrap();
		w.u8(0xbb);

		let mut r = super::super::Decoder::new(&buf[1..], Form::Quic);
		assert_eq!(buf[0], 0xaa);
		assert_eq!(r.varint().unwrap(), size as u64);
		assert_eq!(r.slice(size).unwrap(), vec![0x55; size]);
		assert_eq!(r.rest(), [0xbb]);
	}
}

#[test]
fn prefix_u16_sizes_the_body() {
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, Form::Quic);
	let prefix = w.prefix_u16();
	w.slice(&[0x55; 300]);
	w.fill(prefix).unwrap();
	assert_eq!(buf[..2], 300u16.to_be_bytes());
	assert_eq!(buf.len(), 302);

	let mut w = Encoder::new(&mut buf, Form::Quic);
	let prefix = w.prefix_u16();
	w.slice(&vec![0; 1 << 16]);
	assert!(matches!(w.fill(prefix), Err(EncodeError::TooLarge)));
}
