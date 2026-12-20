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

// Model the plaintext returned after authentication. Keep the nonce split,
// payload decoder and trailing-byte check in Token::decode.
struct Plaintext;

impl HandshakeTokenKey for Plaintext {
	fn aead_from_hkdf(&self, _: &[u8]) -> Box<dyn crate::crypto::AeadKey> {
		Box::new(Self)
	}
}

impl crate::crypto::AeadKey for Plaintext {
	fn seal(&self, _: &mut Vec<u8>, _: &[u8]) -> Result<(), crate::crypto::CryptoError> {
		Ok(())
	}

	fn open<'a>(&self, data: &'a mut [u8], _: &[u8]) -> Result<&'a mut [u8], crate::crypto::CryptoError> {
		Ok(data)
	}
}

#[kani::proof]
#[kani::unwind(3)]
fn plaintext_token_consumes_exactly_its_payload() {
	// Retry with IPv6, port, longest CID, time, nonce, and one trailing byte.
	let bytes: [u8; 1 + 17 + 2 + 1 + crate::MAX_CID_SIZE + 8 + 16 + 1] = kani::any();
	let len: usize = kani::any_where(|&n| n <= bytes.len());
	if let Some(token) = Token::decode(&Plaintext, &bytes[..len]) {
		let ip_len = |ip: IpAddr| if ip.is_ipv4() { 5 } else { 17 };
		let fields = match token.payload {
			TokenPayload::Retry {
				address, orig_dst_cid, ..
			} => ip_len(address.ip()) + 2 + 1 + orig_dst_cid.len(),
			TokenPayload::Validation { ip, .. } => ip_len(ip),
		};
		assert_eq!(len, 1 + fields + 8 + 16);
		let i = kani::any::<usize>() % 16;
		assert_eq!(token.nonce.to_le_bytes()[i], bytes[len - 16 + i]);
	}
}
