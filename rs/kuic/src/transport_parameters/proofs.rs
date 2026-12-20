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

#[kani::proof]
#[kani::unwind(3)]
fn arbitrary_parameters() {
	let bytes: [u8; 3] = kani::any();
	let mut input = match kani::any::<u8>() % 4 {
		0 => &bytes[..0],
		1 => &bytes[..1],
		2 => &bytes[..2],
		_ => &bytes[..],
	};
	let side = if kani::any() { Side::Client } else { Side::Server };
	if let Ok(params) = TransportParameters::read(side, &mut input) {
		assert!(input.is_empty());
		assert!(params.initial_max_streams_bidi.into_inner() <= MAX_STREAM_COUNT);
		assert!(params.initial_max_streams_uni.into_inner() <= MAX_STREAM_COUNT);
		assert!(!side.is_server() || params.original_dst_cid.is_none());
	}
}

#[kani::proof]
#[kani::unwind(3)]
fn duplicate_parameters_are_rejected() {
	let id = if kani::any() { 1 } else { 4 };
	let value = kani::any::<u8>() & 63;
	let bytes = [id, 1, value, id, 1, value];
	let side = if kani::any() { Side::Client } else { Side::Server };
	assert!(TransportParameters::read(side, &mut bytes.as_slice()).is_err());
}

#[kani::proof]
#[kani::unwind(32)]
fn parameters_round_trip() {
	let value = kani::any::<u8>() % 63 + 1;
	let params = TransportParameters {
		initial_max_data: value.into(),
		disable_active_migration: true,
		..TransportParameters::default()
	};
	let mut wire = [0; 5];
	let mut out = wire.as_mut_slice();
	params.write(&mut out);
	assert!(out.is_empty());
	let mut input = wire.as_slice();
	let decoded = TransportParameters::read(Side::Client, &mut input).unwrap();
	assert_eq!(decoded.initial_max_data, params.initial_max_data);
	assert!(decoded.disable_active_migration);
	assert!(input.is_empty());
}
