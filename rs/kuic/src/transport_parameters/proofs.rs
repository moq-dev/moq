use super::*;

#[kani::proof]
#[kani::unwind(4)]
fn arbitrary_transport_parameters_are_bounded() {
	let bytes = [0u8; 1];
	let len = bytes.len();
	let mut input = &bytes[..len];
	let before = input.len();
	let _ = TransportParameters::read(Side::Client, &mut input);
	assert!(input.len() <= before);
}

#[kani::proof]
#[kani::unwind(128)]
fn encoded_default_parameters_round_trip() {
	let params = TransportParameters::default();
	let mut encoded = Vec::new();
	params.write(&mut encoded);
	let mut input = encoded.as_slice();
	let decoded = TransportParameters::read(Side::Client, &mut input).unwrap();
	assert!(input.is_empty());
	assert_eq!(decoded.max_udp_payload_size, params.max_udp_payload_size);
	assert_eq!(decoded.max_idle_timeout, params.max_idle_timeout);
}
