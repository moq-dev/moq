//! A peer's answers to ICE checks, including FFmpeg's, which leave out XOR-MAPPED-ADDRESS.
//!
//! An answer is rebuilt before str0m sees it ([`Answer::complete`]), carrying the local candidate
//! it reached as the mapped address, for two reasons:
//!
//! - FFmpeg's WHIP muxer (through 9.0) answers a check with only MESSAGE-INTEGRITY and
//!   FINGERPRINT. A binding success response must carry XOR-MAPPED-ADDRESS (RFC 8489
//!   §14.2), and str0m refuses one without it, so it never sees a check succeed and ICE
//!   never connects. [`Unmapped`] finds such an answer and rebuilds it with the address
//!   str0m needs, once the peer's own signature proves it genuine.
//! - str0m's local candidates stay the ones the gateway offered. It would learn a peer-reflexive
//!   one from any other address (`is`'s `stun_client_handle_response`), but never use it, so
//!   nothing is lost.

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

/// An answer to a check, successful or not.
pub(crate) enum Answer<'a> {
	Response(Box<StunMessage<'a>>),
	Unmapped(Unmapped<'a>),
}

impl<'a> Answer<'a> {
	/// Find one in a STUN datagram.
	pub fn parse(data: &'a [u8]) -> Option<Self> {
		match StunMessage::parse(data) {
			Ok(message) => (message.is_successful_binding_response() || message.is_failed_binding_response())
				.then(|| Self::Response(Box::new(message))),
			Err(_) => Unmapped::parse(data).map(Self::Unmapped),
		}
	}

	/// The transaction ID of the check it answers.
	pub fn id(&self) -> TransId {
		match self {
			Self::Response(message) => message.trans_id(),
			Self::Unmapped(answer) => answer.trans_id(),
		}
	}

	/// Whether the check succeeded at the peer whose ICE password is `password`.
	pub fn succeeded(&self, password: &str, hmac: &dyn Sha1HmacProvider) -> bool {
		match self {
			Self::Response(message) => {
				message.is_successful_binding_response()
					&& message.verify(password.as_bytes(), |key, payloads| hmac.sha1_hmac(key, payloads))
			}
			Self::Unmapped(answer) => answer.verify(password, hmac),
		}
	}

	/// The same answer to the same check, rebuilt to carry `mapped` and signed with `password`.
	pub fn complete(&self, mapped: SocketAddr, password: &str, hmac: &dyn Sha1HmacProvider) -> Vec<u8> {
		rebuilt(self.id(), mapped, password, hmac)
	}
}

/// A signed binding success response without XOR-MAPPED-ADDRESS.
pub(crate) struct Unmapped<'a> {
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

/// A binding success response for `trans_id` carrying `mapped`, signed with `password`.
pub(super) fn rebuilt(trans_id: TransId, mapped: SocketAddr, password: &str, hmac: &dyn Sha1HmacProvider) -> Vec<u8> {
	let mut buf = [0; 128];
	let len = StunMessage::binding_reply(trans_id, mapped)
		.to_bytes(Some(password.as_bytes()), &mut buf, |key, payloads| {
			hmac.sha1_hmac(key, payloads)
		})
		.expect("a binding reply fits");
	buf[..len].to_vec()
}

/// The answer FFmpeg's `ice_create_response` builds to check `id`: the header, MESSAGE-INTEGRITY
/// over it signed with `password`, then FINGERPRINT.
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) fn ffmpeg_reply(id: TransId, password: &str) -> Vec<u8> {
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	// str0m keeps an ID's bytes to itself, so take them from a message that carries it.
	let mut buf = [0; 128];
	StunMessage::binding_role_conflict_reply(id)
		.to_bytes(None, &mut buf, |key, payloads| hmac.sha1_hmac(key, payloads))
		.expect("a reply serializes");
	let mut data = SUCCESS.to_vec();
	data.extend_from_slice(&24u16.to_be_bytes());
	data.extend_from_slice(&MAGIC);
	data.extend_from_slice(&buf[8..HEADER]);
	let signature = hmac.sha1_hmac(password.as_bytes(), &[&data]);
	data.extend_from_slice(&MESSAGE_INTEGRITY.to_be_bytes());
	data.extend_from_slice(&20u16.to_be_bytes());
	data.extend_from_slice(&signature);
	data[3] = 32;
	// FINGERPRINT goes unchecked, by str0m too.
	data.extend_from_slice(&[0x80, 0x28, 0, 4, 0, 0, 0, 0]);
	data
}

#[cfg(test)]
mod test {
	use str0m::ice::StunMessageBuilder;

	use super::*;

	const PASSWORD: &str = "ffmpeg-ice-password";

	fn hmac() -> &'static dyn Sha1HmacProvider {
		rind_str0m::default_provider().sha1_hmac_provider
	}

	#[test]
	fn ffmpegs_answer_is_completed() {
		let id = TransId::new();
		let data = ffmpeg_reply(id, PASSWORD);
		assert_eq!(data.len(), 52, "the size FFmpeg sends");
		assert!(StunMessage::parse(&data).is_err(), "str0m refuses it as is");

		let answer = Answer::parse(&data).unwrap();
		assert!(answer.succeeded(PASSWORD, hmac()));
		let mapped = "192.0.2.1:4000".parse().unwrap();
		let completed = answer.complete(mapped, PASSWORD, hmac());
		let message = StunMessage::parse(&completed).unwrap();
		assert!(message.is_successful_binding_response());
		assert_eq!(message.trans_id(), id, "the same transaction");
		assert_eq!(message.mapped_address(), Some(mapped));
		assert!(message.verify(PASSWORD.as_bytes(), |key, payloads| hmac().sha1_hmac(key, payloads)));
	}

	/// Both kinds of answer name their check, and succeed only for the password that signed them.
	#[test]
	fn an_answer_succeeds_for_its_signer() {
		let id = TransId::new();
		let mut buf = [0; 128];
		let mut response = |message: StunMessage<'_>| {
			let len = message
				.to_bytes(Some(PASSWORD.as_bytes()), &mut buf, |key, payloads| {
					hmac().sha1_hmac(key, payloads)
				})
				.unwrap();
			buf[..len].to_vec()
		};
		let mapped = response(StunMessage::binding_reply(id, "192.0.2.1:4000".parse().unwrap()));
		let conflict = response(StunMessage::binding_role_conflict_reply(id));
		let indication = response(StunMessageBuilder::new().binding().indication().build(id));
		for (data, succeeds) in [(mapped, true), (ffmpeg_reply(id, PASSWORD), true), (conflict, false)] {
			let answer = Answer::parse(&data).unwrap();
			assert_eq!(answer.id(), id);
			assert_eq!(answer.succeeded(PASSWORD, hmac()), succeeds);
			assert!(!answer.succeeded("someone-else", hmac()));
		}
		assert!(Answer::parse(&indication).is_none(), "a keepalive answers nothing");
	}

	#[test]
	fn another_password_fails() {
		let data = ffmpeg_reply(TransId::new(), "someone-else");
		assert!(!Unmapped::parse(&data).unwrap().verify(PASSWORD, hmac()));
	}

	#[test]
	fn a_tampered_answer_fails() {
		let mut data = ffmpeg_reply(TransId::new(), PASSWORD);
		data[19] ^= 1;
		assert!(!Unmapped::parse(&data).unwrap().verify(PASSWORD, hmac()));
	}

	#[test]
	fn other_datagrams_pass_through() {
		let id = TransId::new();
		let mapped = "192.0.2.1:4000".parse().unwrap();
		let mut buf = [0; 128];
		let len = StunMessage::binding_reply(TransId::new(), mapped)
			.to_bytes(Some(PASSWORD.as_bytes()), &mut buf, |key, payloads| {
				hmac().sha1_hmac(key, payloads)
			})
			.unwrap();
		assert!(Unmapped::parse(&buf[..len]).is_none(), "already mapped");

		let mut request = ffmpeg_reply(id, PASSWORD);
		request[1] = 0x01;
		request[0] = 0x00;
		assert!(Unmapped::parse(&request).is_none(), "a request");

		let unsigned = &ffmpeg_reply(id, PASSWORD)[..HEADER];
		let mut unsigned = unsigned.to_vec();
		unsigned[3] = 0;
		assert!(Unmapped::parse(&unsigned).is_none(), "no MESSAGE-INTEGRITY");

		let truncated = ffmpeg_reply(id, PASSWORD);
		assert!(Unmapped::parse(&truncated[..40]).is_none(), "cut short");
		assert!(Unmapped::parse(&[0x80; 52]).is_none(), "RTP");
	}
}
