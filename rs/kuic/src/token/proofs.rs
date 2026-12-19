use super::*;

#[kani::proof]
#[kani::unwind(24)]
fn post_decrypt_helpers_are_bounded() {
	let bytes: [u8; 32] = kani::any();
	let len: usize = kani::any_where(|&len| len <= bytes.len());
	let mut input = &bytes[..len];
	let _ = decode_ip(&mut input);
	let mut input = &bytes[..len];
	let _ = decode_addr(&mut input);
	let mut input = &bytes[..len];
	let _ = decode_unix_secs(&mut input);
}

#[kani::proof]
#[kani::unwind(32)]
fn ip_helpers_round_trip() {
	let octets: [u8; 16] = kani::any();
	let ipv4 = IpAddr::V4([octets[0], octets[1], octets[2], octets[3]].into());
	let ipv6 = IpAddr::V6(octets.into());
	for ip in [ipv4, ipv6] {
		let mut encoded = Vec::new();
		encode_ip(&mut encoded, ip);
		assert_eq!(decode_ip(&mut encoded.as_slice()), Some(ip));
	}
}
