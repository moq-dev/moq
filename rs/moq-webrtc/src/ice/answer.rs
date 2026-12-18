//! A peer's answer to an ICE check that leaves out XOR-MAPPED-ADDRESS.
//!
//! FFmpeg's WHIP muxer (through 9.0) answers a check with only MESSAGE-INTEGRITY and
//! FINGERPRINT. A binding success response must carry XOR-MAPPED-ADDRESS (RFC 8489
//! §14.2), and str0m refuses one without it, so it never sees a check succeed and ICE
//! never connects. [`Unmapped`] finds such an answer and rebuilds it with the address
//! str0m needs, once the peer's own signature proves it genuine.

use std::net::SocketAddr;

use str0m::crypto::Sha1HmacProvider;
use str0m::ice::{StunMessage, TransId};

/// RFC 8489 §5: a header is the type, the attributes' length, the magic cookie, and
/// a transaction ID.
const HEADER: usize = 20;
const MAGIC: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
/// A Binding success response.
const SUCCESS: [u8; 2] = [0x01, 0x01];
const MESSAGE_INTEGRITY: u16 = 0x0008;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// A signed binding success response without XOR-MAPPED-ADDRESS.
pub(super) struct Unmapped<'a> {
	data: &'a [u8],
	/// Where MESSAGE-INTEGRITY starts.
	integrity: usize,
}

impl<'a> Unmapped<'a> {
	/// Find one in a datagram, which is any other datagram untouched.
	pub fn parse(data: &'a [u8]) -> Option<Self> {
		let header = data.get(..HEADER)?;
		let len = u16::from_be_bytes([header[2], header[3]]) as usize;
		if header[..2] != SUCCESS || header[4..8] != MAGIC || len != data.len() - HEADER {
			return None;
		}
		let mut at = HEADER;
		// RFC 8489 §14.5: attributes after MESSAGE-INTEGRITY, save FINGERPRINT, are ignored.
		loop {
			let attribute = data.get(at..at + 4)?;
			let kind = u16::from_be_bytes([attribute[0], attribute[1]]);
			let len = u16::from_be_bytes([attribute[2], attribute[3]]) as usize;
			match kind {
				XOR_MAPPED_ADDRESS => return None,
				MESSAGE_INTEGRITY if len == 20 && data.len() >= at + 24 => return Some(Self { data, integrity: at }),
				MESSAGE_INTEGRITY => return None,
				// Each value is padded to four bytes.
				_ => at += 4 + len.next_multiple_of(4),
			}
		}
	}

	/// Whether the peer signed it with `password`.
	pub fn verify(&self, password: &str, hmac: &dyn Sha1HmacProvider) -> bool {
		// RFC 8489 §14.5: the length covers the message up to and including
		// MESSAGE-INTEGRITY, whatever follows.
		let len = (self.integrity + 24 - HEADER) as u16;
		let expected = hmac.sha1_hmac(
			password.as_bytes(),
			&[&self.data[..2], &len.to_be_bytes(), &self.data[4..self.integrity]],
		);
		let signature = &self.data[self.integrity + 4..self.integrity + 24];
		// Constant time, as str0m compares.
		expected.iter().zip(signature).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
	}

	/// The same answer to the same check, carrying `mapped` and signed with `password`.
	pub fn complete(&self, mapped: SocketAddr, password: &str, hmac: &dyn Sha1HmacProvider) -> Vec<u8> {
		let mut buf = [0; 128];
		let len = StunMessage::binding_reply(self.trans_id(), mapped)
			.to_bytes(Some(password.as_bytes()), &mut buf, |key, payloads| {
				hmac.sha1_hmac(key, payloads)
			})
			.expect("a binding reply fits");
		buf[..len].to_vec()
	}

	/// str0m builds no transaction ID from bytes, but parses a Binding indication with no
	/// attributes, so this reads the answer's ID through one with the same header.
	fn trans_id(&self) -> TransId {
		let mut indication = [0; HEADER];
		indication.copy_from_slice(&self.data[..HEADER]);
		indication[..4].copy_from_slice(&[0x00, 0x11, 0, 0]);
		StunMessage::parse(&indication)
			.expect("a bare Binding indication parses")
			.trans_id()
	}
}

#[cfg(test)]
mod test {
	use super::*;

	const PASSWORD: &str = "ffmpeg-ice-password";

	fn hmac() -> &'static dyn Sha1HmacProvider {
		rind_str0m::default_provider().sha1_hmac_provider
	}

	/// The answer FFmpeg's `ice_create_response` builds: the header, MESSAGE-INTEGRITY
	/// over it, then FINGERPRINT.
	fn ffmpeg(id: [u8; 12], password: &str) -> Vec<u8> {
		let mut data = SUCCESS.to_vec();
		data.extend_from_slice(&24u16.to_be_bytes());
		data.extend_from_slice(&MAGIC);
		data.extend_from_slice(&id);
		let signature = hmac().sha1_hmac(password.as_bytes(), &[&data]);
		data.extend_from_slice(&MESSAGE_INTEGRITY.to_be_bytes());
		data.extend_from_slice(&20u16.to_be_bytes());
		data.extend_from_slice(&signature);
		data[3] = 32;
		// FINGERPRINT goes unchecked, by str0m too.
		data.extend_from_slice(&[0x80, 0x28, 0, 4, 0, 0, 0, 0]);
		data
	}

	#[test]
	fn ffmpegs_answer_is_completed() {
		let id = [7; 12];
		let data = ffmpeg(id, PASSWORD);
		assert_eq!(data.len(), 52, "the size FFmpeg sends");
		assert!(StunMessage::parse(&data).is_err(), "str0m refuses it as is");

		let answer = Unmapped::parse(&data).unwrap();
		assert!(answer.verify(PASSWORD, hmac()));
		let mapped = "192.0.2.1:4000".parse().unwrap();
		let completed = answer.complete(mapped, PASSWORD, hmac());
		let message = StunMessage::parse(&completed).unwrap();
		assert!(message.is_successful_binding_response());
		assert_eq!(completed[8..HEADER], id, "the same transaction");
		assert_eq!(message.mapped_address(), Some(mapped));
		assert!(message.verify(PASSWORD.as_bytes(), |key, payloads| hmac().sha1_hmac(key, payloads)));
	}

	#[test]
	fn another_password_fails() {
		let data = ffmpeg([7; 12], "someone-else");
		assert!(!Unmapped::parse(&data).unwrap().verify(PASSWORD, hmac()));
	}

	#[test]
	fn a_tampered_answer_fails() {
		let mut data = ffmpeg([7; 12], PASSWORD);
		data[19] ^= 1;
		assert!(!Unmapped::parse(&data).unwrap().verify(PASSWORD, hmac()));
	}

	#[test]
	fn other_datagrams_pass_through() {
		let id = [7; 12];
		let mapped = "192.0.2.1:4000".parse().unwrap();
		let mut buf = [0; 128];
		let len = StunMessage::binding_reply(TransId::new(), mapped)
			.to_bytes(Some(PASSWORD.as_bytes()), &mut buf, |key, payloads| {
				hmac().sha1_hmac(key, payloads)
			})
			.unwrap();
		assert!(Unmapped::parse(&buf[..len]).is_none(), "already mapped");

		let mut request = ffmpeg(id, PASSWORD);
		request[1] = 0x01;
		request[0] = 0x00;
		assert!(Unmapped::parse(&request).is_none(), "a request");

		let unsigned = &ffmpeg(id, PASSWORD)[..HEADER];
		let mut unsigned = unsigned.to_vec();
		unsigned[3] = 0;
		assert!(Unmapped::parse(&unsigned).is_none(), "no MESSAGE-INTEGRITY");

		let truncated = ffmpeg(id, PASSWORD);
		assert!(Unmapped::parse(&truncated[..40]).is_none(), "cut short");
		assert!(Unmapped::parse(&[0x80; 52]).is_none(), "RTP");
	}
}
