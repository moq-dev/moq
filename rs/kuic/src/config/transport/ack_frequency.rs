//! Controlling the peer's acknowledgement frequency

use crate::{Duration, VarInt};

/// Test override for the adaptive sender's acknowledgement policy
///
/// With 1-RTT keys and peer support, this pins the ack-eliciting threshold even while
/// the controller needs dense ACKs. The effective delay and reordering threshold still follow
/// the path. A reordering change or a delay change of more than 25% triggers another request.
///
/// The implementation follows
/// [draft-ietf-quic-ack-frequency-14](https://www.ietf.org/archive/id/draft-ietf-quic-ack-frequency-14.html),
/// whose codepoints date from draft-07. The defaults produce behavior slightly different than the
/// behavior without this extension, because they change the way reordered packets are handled
/// (see [`reordering_threshold`](Self::reordering_threshold) for details).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// The ack-eliciting threshold we will request the peer to use
	///
	/// This threshold represents the number of ack-eliciting packets an endpoint may receive
	/// without immediately sending an ACK.
	///
	/// The remote peer should send at least one ACK frame when more than this number of
	/// ack-eliciting packets have been received. A value of 0 results in a receiver immediately
	/// acknowledging every ack-eliciting packet.
	///
	/// Defaults to 1, which sends ACK frames for every other ack-eliciting packet. A peer
	/// following draft-00, or quicly's packet tolerance, acknowledges once this many have arrived
	/// instead, so it reads 1 as every packet.
	pub ack_eliciting_threshold: VarInt,

	/// The `max_ack_delay` we will request the peer to use
	///
	/// This parameter represents the maximum amount of time that an endpoint waits before sending
	/// an ACK when the ack-eliciting threshold hasn't been reached.
	///
	/// The effective `max_ack_delay` will be clamped to be at least the peer's `min_ack_delay`
	/// transport parameter, at most the greater of the current path RTT or 25ms, and below the
	/// protocol limit of 2^14 ms.
	///
	/// Defaults to `None`, in which case the peer's original `max_ack_delay` will be used, as
	/// obtained from its transport parameters.
	pub max_ack_delay: Option<Duration>,

	/// The reordering threshold we will request the peer to use
	///
	/// This threshold represents the amount of out-of-order packets that will trigger an endpoint
	/// to send an ACK, without waiting for `ack_eliciting_threshold` to be exceeded or for
	/// `max_ack_delay` to be elapsed.
	///
	/// A value of 0 indicates out-of-order packets do not elicit an immediate ACK. A nonzero value
	/// sets a lower bound on the threshold requested of the peer.
	///
	/// It is recommended to set this value to the initial loss detection packet threshold of 3,
	/// so the ACK a gap elicits lets us declare the missing packet lost; a smaller value elicits it
	/// a packet too early. Since the default packet threshold is 3, this value defaults to 3. A
	/// nonzero value rises with the path's packet threshold after a spurious loss, so the peer
	/// never acknowledges a gap before we would declare it lost.
	pub reordering_threshold: VarInt,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			ack_eliciting_threshold: VarInt(1),
			max_ack_delay: None,
			reordering_threshold: VarInt(3),
		}
	}
}
