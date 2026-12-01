use tracing::{debug, trace};

use crate::Instant;
use crate::connection::spaces::{NumberSpaces, PacketSpace};
use crate::crypto::{KeyPair, PacketKey};
use crate::packet::{Packet, PartialDecode, SpaceId};
use crate::path::Id as PathId;
use crate::token::ResetToken;
use crate::{RESET_TOKEN_SIZE, TransportError};

/// Removes header protection of a packet, or returns `None` if the packet was dropped
// Inline, as before routes: out of line, each packet's result went through a copy
#[inline]
pub(super) fn unprotect_header(
	partial_decode: PartialDecode,
	spaces: &[PacketSpace; 3],
	stateless_reset_token: Option<ResetToken>,
) -> Option<UnprotectHeaderResult> {
	let header_crypto = if let Some(space) = partial_decode.space() {
		if let Some(crypto) = &spaces[space].crypto {
			Some(&*crypto.header.remote)
		} else {
			debug!(
				"discarding unexpected {:?} packet ({} bytes)",
				space,
				partial_decode.len(),
			);
			return None;
		}
	} else {
		// Unprotected packet
		None
	};

	let packet = partial_decode.data();
	let stateless_reset = packet.len() >= RESET_TOKEN_SIZE + 5
		&& stateless_reset_token.as_deref() == Some(&packet[packet.len() - RESET_TOKEN_SIZE..]);

	match partial_decode.finish(header_crypto) {
		Ok(packet) => Some(UnprotectHeaderResult {
			packet: Some(packet),
			stateless_reset,
		}),
		Err(_) if stateless_reset => Some(UnprotectHeaderResult {
			packet: None,
			stateless_reset: true,
		}),
		Err(e) => {
			trace!("unable to complete packet decoding: {}", e);
			None
		}
	}
}

pub(super) struct UnprotectHeaderResult {
	/// The packet with the now unprotected header (`None` in the case of stateless reset packets
	/// that fail to be decoded)
	pub(super) packet: Option<Packet>,
	/// Whether the packet was a stateless reset packet
	pub(super) stateless_reset: bool,
}

/// Decrypts a packet's body in-place, a packet that arrived on `path`, numbered in `numbers`
///
/// `phase_start` is the first packet number `path` received in the current key phase while the
/// previous phase's keys are kept, when it is not the path that ended that phase.
#[expect(
	clippy::too_many_arguments,
	reason = "private plumbing; a single-use argument struct would only rename the parameters"
)]
pub(super) fn decrypt_packet_body<P: Copy + Eq>(
	packet: &mut Packet,
	path: P,
	id: PathId,
	spaces: &[PacketSpace; 3],
	numbers: &impl NumberSpaces,
	conn_key_phase: bool,
	prev_crypto: Option<&PrevCrypto<P>>,
	next_crypto: Option<&KeyPair<Box<dyn PacketKey>>>,
	phase_start: Option<u64>,
) -> Result<Option<DecryptPacketResult>, Option<TransportError>> {
	if !packet.header.is_protected() {
		// Unprotected packets also don't have packet numbers
		return Ok(None);
	}
	let space = packet.header.space();
	// Only path 0 ran the handshake, so another path has no space for its packets to number in
	let Some(numbers) = numbers.get(space) else {
		trace!(?space, "discarding packet on a path without its space");
		return Err(None);
	};
	let rx_packet = numbers.rx_packet;
	let number = packet.header.number().ok_or(None)?.expand(rx_packet + 1);
	let packet_key_phase = packet.header.key_phase();

	let mut crypto_update = false;
	let current = packet_key_phase == conn_key_phase || space != SpaceId::Data;
	let crypto = if current {
		&spaces[space].crypto.as_ref().unwrap().packet.remote
	} else if let Some(prev) = prev_crypto.filter(|&crypto| match crypto.end_packet {
		None => true,
		Some((p, pn, _)) if p == path => number < pn,
		// Packet numbers order packets within a path alone: another path's take the old keys
		// below the first it carried in the current phase, or while it carried none, as they are
		// kept (RFC 10069 section 2.5)
		Some(_) => phase_start.is_none_or(|start| number < start),
	}) {
		&prev.crypto.remote
	} else {
		// We're in the Data space with a key phase mismatch and either there is no locally
		// initiated key update or the locally initiated key update was acknowledged by a
		// lower-numbered packet. The key phase mismatch must therefore represent a new
		// remotely-initiated key update.
		crypto_update = true;
		&next_crypto.unwrap().remote
	};

	// Only the 1-RTT nonce combines the path ID; the handshake ran on path 0 (RFC 10069 section 2.4)
	crypto
		.decrypt(id, number, &packet.header_data, &mut packet.payload)
		.map_err(|_| {
			trace!("decryption failed with packet number {}", number);
			None
		})?;

	if !packet.reserved_bits_valid() {
		return Err(Some(TransportError::PROTOCOL_VIOLATION("reserved bits set")));
	}

	let mut outgoing_key_update_acked = false;
	if let Some(prev) = prev_crypto
		&& prev.end_packet.is_none()
		&& packet_key_phase == conn_key_phase
	{
		outgoing_key_update_acked = true;
	}

	if crypto_update {
		// Validate incoming key update. A path that has received nothing yet, as one the peer just
		// opened, may well take its first packet in the new key phase.
		let received = numbers.dedup.any();
		if (received && number <= rx_packet) || prev_crypto.is_some_and(|x| x.update_unacked) {
			return Err(Some(TransportError::KEY_UPDATE_ERROR("")));
		}
	}

	Ok(Some(DecryptPacketResult {
		number,
		current: current && space == SpaceId::Data,
		outgoing_key_update_acked,
		incoming_key_update: crypto_update,
	}))
}

pub(super) struct DecryptPacketResult {
	/// The packet number
	pub(super) number: u64,
	/// Whether it is a 1-RTT packet in the current key phase
	pub(super) current: bool,
	/// Whether a locally initiated key update has been acknowledged by the peer
	pub(super) outgoing_key_update_acked: bool,
	/// Whether the peer has initiated a key update
	pub(super) incoming_key_update: bool,
}

/// The keys of the previous key phase, on a route that names its paths with `P`
pub(super) struct PrevCrypto<P> {
	/// The keys used for the previous key phase, temporarily retained to decrypt packets sent by
	/// the peer prior to its own key update.
	pub(super) crypto: KeyPair<Box<dyn PacketKey>>,
	/// The incoming packet that ends the interval for which these keys are applicable, by its
	/// path and number, and the time of its receipt.
	///
	/// Incoming packets should be decrypted using these keys iff this is `None` or their packet
	/// number is lower, or, on another path, lower than the first that path carried in the newer
	/// keys. `None` indicates that we have not yet received a packet using newer keys, which
	/// implies that the update was locally initiated.
	pub(super) end_packet: Option<(P, u64, Instant)>,
	/// Whether the following key phase is from a remotely initiated update that we haven't acked
	pub(super) update_unacked: bool,
}
