use tracing::{debug, trace};

use crate::Instant;
use crate::connection::route::Route;
use crate::connection::spaces::{NumberSpaces, PacketSpace};
use crate::crypto::{CryptoError, KeyPair, PacketKey};
use crate::packet::{Packet, PartialDecode, SpaceId};
use crate::path::Id as PathId;
use crate::token::ResetToken;
use crate::{RESET_TOKEN_SIZE, TransportError};

/// Removes header protection of a packet, or returns `None` if the packet was dropped
// Forced inline for `wire_decode[frames_1/packets_64]`: a per-packet leaf the one-path
// route inlined as its only caller, which the many-path route's second call moves out of line
#[inline(always)]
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
		&& stateless_reset_token.is_some_and(|token| {
			rind::constant_time::verify(&token, &packet[packet.len() - RESET_TOKEN_SIZE..]).is_ok()
		});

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
pub(super) fn decrypt_packet_body<R: Route>(
	packet: &mut Packet,
	path: R::Path,
	spaces: &[PacketSpace; 3],
	numbers: &R::Spaces,
	conn_key_phase: bool,
	prev_crypto: Option<&PrevCrypto<R::Path>>,
	next_crypto: Option<&KeyPair<Box<dyn PacketKey>>>,
	phase_start: Option<u64>,
) -> Result<Option<DecryptPacketResult>, Option<TransportError>> {
	if !packet.header.is_protected() {
		// Unprotected packets also don't have packet numbers
		return Ok(None);
	}
	let space = packet.header.space();
	// A path without the handshake's spaces has nothing to number its packets in
	let numbers = numbers.get(space).ok_or(None)?;
	let rx_packet = numbers.rx_packet;
	let number = packet.header.number().ok_or(None)?.expand(rx_packet + 1);
	let packet_key_phase = packet.header.key_phase();

	let current = packet_key_phase == conn_key_phase || space != SpaceId::Data;
	let failed = |_| {
		trace!("decryption failed with packet number {}", number);
		None
	};
	let id = R::id(path);
	let crypto_update = match current {
		true => {
			let crypto = &spaces[space].crypto.as_ref().unwrap().packet.remote;
			crypto
				.decrypt(id, number, &packet.header_data, &mut packet.payload)
				.map_err(failed)?;
			false
		}
		false => open_other_phase(
			packet,
			id,
			number,
			other_phase(prev_crypto, path, number, phase_start),
			prev_crypto,
			next_crypto,
		)
		.map_err(failed)?,
	};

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

/// Which keys may open a 1-RTT packet whose key phase is not the current one
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OtherPhase {
	/// The previous phase's: the packet is older than the update
	Prev,
	/// The next phase's: the packet starts the peer's next update
	Next,
	/// The previous phase's, or failing that the next phase's: the packet came on a path that
	/// carried nothing in the current phase, so its number alone places it on neither side of an
	/// update, and the peer may already have updated again (RFC 10069 section 2.5)
	PrevThenNext,
}

/// Which keys may open a 1-RTT packet numbered `number` on `path` whose key phase is not the
/// current one, given the previous phase's keys if kept, and where `path` began the current phase
/// (`phase_start`) when another path ended the previous one
#[inline]
pub(super) fn other_phase<P: Copy + Eq>(
	prev_crypto: Option<&PrevCrypto<P>>,
	path: P,
	number: u64,
	phase_start: Option<u64>,
) -> OtherPhase {
	let Some(prev) = prev_crypto else {
		// No locally initiated update is outstanding, so the mismatch is the peer's update
		return OtherPhase::Next;
	};
	match prev.end_packet {
		// This end updated and the peer has not answered yet, so the peer cannot have updated
		None => OtherPhase::Prev,
		// Packet numbers order packets within a path alone
		Some((p, pn, _)) if p == path => match number < pn {
			true => OtherPhase::Prev,
			false => OtherPhase::Next,
		},
		Some(_) => match phase_start {
			Some(start) if number >= start => OtherPhase::Next,
			Some(_) => OtherPhase::Prev,
			None => OtherPhase::PrevThenNext,
		},
	}
}

/// Open `packet` with the keys `phase` names, returning whether it took the next phase's keys,
/// which makes it an incoming key update
///
/// Out of line: only a packet of the other key phase than the current one comes here.
#[inline(never)]
pub(super) fn open_other_phase<P>(
	packet: &mut Packet,
	id: PathId,
	number: u64,
	phase: OtherPhase,
	prev_crypto: Option<&PrevCrypto<P>>,
	next_crypto: Option<&KeyPair<Box<dyn PacketKey>>>,
) -> Result<bool, CryptoError> {
	let prev = || &prev_crypto.expect("previous keys kept").crypto.remote;
	let next = || &next_crypto.expect("next keys derived once 1-RTT keys are").remote;
	match phase {
		OtherPhase::Prev => prev()
			.decrypt(id, number, &packet.header_data, &mut packet.payload)
			.map(|()| false),
		OtherPhase::Next => next()
			.decrypt(id, number, &packet.header_data, &mut packet.payload)
			.map(|()| true),
		OtherPhase::PrevThenNext => {
			// A failed open leaves the payload unspecified, so the second keys get a copy
			let sealed = packet.payload.clone();
			if prev()
				.decrypt(id, number, &packet.header_data, &mut packet.payload)
				.is_ok()
			{
				return Ok(false);
			}
			packet.payload = sealed;
			next()
				.decrypt(id, number, &packet.header_data, &mut packet.payload)
				.map(|()| true)
		}
	}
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
