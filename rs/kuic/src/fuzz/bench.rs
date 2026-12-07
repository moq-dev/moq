//! Hooks the benches call into codecs and state the crate keeps private.

use std::time::Duration;

use bytes::{Bytes, BytesMut};

use crate::{
	ConnectionId, Side, StreamId, TokenLog as _, UNIX_EPOCH,
	bloom_token_log::BloomTokenLog,
	crypto::{self, Keys},
	frame::{self, Frame},
	path,
	range_set::ArrayRangeSet,
};

/// The connection ID length of [`Protection::packet`]'s short header.
const CID_LEN: usize = 8;

/// Where the packet number starts in [`Protection::packet`]: the first byte, then the CID.
const PN_OFFSET: usize = 1 + CID_LEN;

/// [`Protection::packet`]'s header: the first byte, the CID, and a four-byte packet number.
const HEADER_LEN: usize = PN_OFFSET + 4;

/// One TLS 1.3 suite's packet and header protection, sealing and opening 1-RTT packets the way a
/// connection does.
pub struct Protection {
	name: String,
	/// The client's keys, which seal.
	client: Keys,
	/// The server's keys, which open what the client sealed.
	server: Keys,
}

impl Protection {
	/// One per QUIC suite of rind's rustls provider, the provider a relay runs.
	pub fn all() -> Vec<Self> {
		let provider = moq_crypto::provider::rind();
		let cid = ConnectionId::new(&[0x42; CID_LEN]);
		provider
			.cipher_suites
			.iter()
			.filter_map(|suite| {
				let quic = suite.tls13()?.quic_suite()?;
				let keys = |side| crypto::rustls::initial_keys(::rustls::quic::Version::V1, cid, side, &quic);
				Some(Self {
					name: format!("{:?}", suite.suite()),
					client: keys(Side::Client),
					server: keys(Side::Server),
				})
			})
			.collect()
	}

	/// The suite's TLS name.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// An unsealed short-header packet carrying `len` payload bytes, with room for the tag; its
	/// first byte and packet number are [`Self::seal`]'s to write.
	pub fn packet(&self, len: usize) -> BytesMut {
		let mut packet = BytesMut::zeroed(HEADER_LEN + len + self.client.packet.local.tag_len());
		packet[1..PN_OFFSET].fill(0x42);
		packet
	}

	/// Seal a [`Self::packet`] as packet number `number`: the payload, then the header. Rewrites
	/// the first byte that header protection masked, so a packet can be sealed again in place.
	pub fn seal(&self, number: u64, packet: &mut [u8]) {
		packet[0] = 0x43;
		packet[PN_OFFSET..HEADER_LEN].copy_from_slice(&(number as u32).to_be_bytes());
		self.client
			.packet
			.local
			.encrypt(path::Id::ZERO, number, packet, HEADER_LEN);
		self.client.header.local.encrypt(PN_OFFSET, packet);
	}

	/// Open what [`Self::seal`] sealed as packet number `number`, leaving `packet` its header
	/// and returning the payload, or `None` when it fails to authenticate.
	pub fn open(&self, number: u64, packet: &mut BytesMut) -> Option<BytesMut> {
		self.server.header.remote.decrypt(PN_OFFSET, packet);
		let mut payload = packet.split_off(HEADER_LEN);
		self.server
			.packet
			.remote
			.decrypt(path::Id::ZERO, number, packet, &mut payload)
			.ok()?;
		Some(payload)
	}
}

/// Append an ACK_RECEIVE_TIMESTAMPS frame acknowledging packets `0..packets`, each with an arrival
/// time, in up to `space` bytes of timestamps.
pub fn ack_receive_timestamps(buf: &mut Vec<u8>, packets: u64, space: usize) {
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(0..packets);
	frame::Ack::encode(0, &ranges, None, true, buf);
	let largest = packets - 1;
	frame::ReceiveTimestamps::encode(
		largest,
		(0..packets).rev().map(|packet| (packet, 1_000 + packet * 250)),
		space,
		buf,
	);
}

/// Append `count` STREAM frames of `len` bytes each, at consecutive offsets of one stream.
pub fn stream_frames(buf: &mut Vec<u8>, count: usize, len: usize) {
	let id = StreamId::new(Side::Client, crate::Dir::Uni, 0);
	let data = vec![0x73; len];
	for index in 0..count as u64 {
		let start = index * len as u64;
		frame::StreamMeta {
			id,
			offsets: start..start + len as u64,
			fin: false,
		}
		.encode(true, buf);
		buf.extend_from_slice(&data);
	}
}

/// Decode every frame of a packet payload, walking each ACK's ranges and receive timestamps, and
/// return how many there were.
///
/// # Panics
/// When a frame fails to decode.
pub fn decode_frames(payload: Bytes) -> usize {
	let mut count = 0;
	for frame in frame::Iter::new(payload, false).expect("a nonempty payload") {
		match frame.expect("a frame that decodes") {
			Frame::Ack(ack) => {
				std::hint::black_box(ack.iter().count());
				if let Some(timestamps) = ack.receive_timestamps() {
					std::hint::black_box(timestamps.count());
				}
			}
			frame => {
				std::hint::black_box(frame);
			}
		}
		count += 1;
	}
	count
}

/// A server's log of used address validation tokens, in which a reused token fails.
pub struct TokenLog(BloomTokenLog);

impl TokenLog {
	/// A log of about `max_bytes`, holding tokens in a set until it outgrows that and then in bloom
	/// filters sized for `expected_hits` tokens.
	pub fn new(max_bytes: usize, expected_hits: u64) -> Self {
		Self(BloomTokenLog::new_expected_items(max_bytes, expected_hits))
	}

	/// Record the token `nonce`, all issued at once for a lifetime that never turns the filters
	/// over, returning whether it was new.
	pub fn insert(&self, nonce: u128) -> bool {
		const LIFETIME: Duration = Duration::from_secs(14 * 24 * 60 * 60);
		self.0.check_and_insert(nonce, UNIX_EPOCH, LIFETIME).is_ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every suite opens what it sealed, and refuses it under another packet number or with a
	/// flipped bit, so the benches time real protection rather than a no-op.
	#[test]
	fn protection_round_trips() {
		let all = Protection::all();
		assert_eq!(all.len(), 3, "rind offers three TLS 1.3 suites");
		for protection in all {
			let mut packet = protection.packet(1200);
			packet[HEADER_LEN..HEADER_LEN + 1200].fill(0x70);
			let mut plain = packet.clone();
			plain[0] = 0x43; // Short header, fixed bit, four-byte packet number.
			plain[PN_OFFSET..HEADER_LEN].copy_from_slice(&7u32.to_be_bytes());
			protection.seal(7, &mut packet);
			assert_ne!(packet, plain, "{}", protection.name());

			let mut wrong = packet.clone();
			assert!(protection.open(8, &mut wrong).is_none(), "{}", protection.name());
			let mut flipped = packet.clone();
			*flipped.last_mut().unwrap() ^= 1;
			assert!(protection.open(7, &mut flipped).is_none(), "{}", protection.name());

			let payload = protection.open(7, &mut packet).expect("the packet opens");
			assert_eq!(packet[..], plain[..HEADER_LEN], "{}", protection.name());
			assert_eq!(
				payload[..],
				plain[HEADER_LEN..HEADER_LEN + 1200],
				"{}",
				protection.name()
			);
		}
	}

	/// The frames the benches decode are the ones they encoded, timestamps included.
	#[test]
	fn frames_decode() {
		let mut buf = Vec::new();
		ack_receive_timestamps(&mut buf, 64, 1024);
		stream_frames(&mut buf, 4, 300);
		assert_eq!(decode_frames(Bytes::from(buf.clone())), 5);

		let Some(Ok(Frame::Ack(ack))) = frame::Iter::new(Bytes::from(buf), false).unwrap().next() else {
			panic!("not an ACK");
		};
		assert_eq!(ack.receive_timestamps().expect("timestamps").count(), 64);
	}

	/// A reused token fails, past the set's conversion to bloom filters too.
	#[test]
	fn token_log_refuses_reuse() {
		// Each filter gets 2 KiB, which a set of 256 tokens outgrows, and 500 tokens fill to a
		// false positive rate near 1e-7.
		let log = TokenLog::new(4096, 500);
		for nonce in 0..500 {
			assert!(log.insert(nonce), "token {nonce} is new");
		}
		assert!(!log.insert(0));
		assert!(!log.insert(499));
	}
}
