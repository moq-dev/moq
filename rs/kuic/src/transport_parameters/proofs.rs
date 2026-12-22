use super::*;

// Split encoding and decoding at the wire representation. Unrolling the
// writer's parameter table would otherwise also unroll every read that far.
#[kani::proof]
#[kani::unwind(32)]
fn encode_idle_timeout() {
	let value: u8 = kani::any_where(|&n| n > 0 && n < 64);
	let params = TransportParameters {
		max_idle_timeout: value.into(),
		..TransportParameters::default()
	};
	let mut encoded = [0; 3];
	let mut out = encoded.as_mut_slice();
	params.write(&mut out);
	assert!(out.is_empty());
	assert_eq!(encoded, [1, 1, value]);
}

#[kani::proof]
#[kani::unwind(3)]
fn decode_idle_timeout() {
	let len: u8 = kani::any();
	let value: u8 = kani::any();
	let mut input = &[1, len, value][..];
	let side = if kani::any() { Side::Client } else { Side::Server };
	let decoded = TransportParameters::read(side, &mut input);
	// Only one byte remains after a minimally encoded length. A longer
	// length encoding leaves no room for even a one-byte value.
	assert_eq!(decoded.is_ok(), len == 1 && value < 64);
	if let Ok(params) = decoded {
		assert!(input.is_empty());
		assert_eq!(params.max_idle_timeout, VarInt::from(value));
	}
}

#[kani::proof]
#[kani::unwind(4)]
fn preferred_address_consumes_its_wire_size() {
	let bytes: [u8; 64] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut input = &bytes[..len];
	if let Ok(address) = PreferredAddress::read(&mut input) {
		assert_eq!(len - input.len(), usize::from(address.wire_size()));
	}
}
