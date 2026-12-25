//! Where a connection is in its life, which only ever moves forward

use bytes::Bytes;

use crate::frame::Close;

/// A connection's [`Phase`], read freely but moved only by the transitions here
///
/// Each one does nothing from a later phase, so no caller has to check before moving, and nothing
/// follows [`Phase::Drained`].
#[derive(Clone)]
pub(super) struct State(Phase);

/// The phases of a connection, in the order it goes through them, skipping any but the first and last
#[derive(Clone)]
pub(super) enum Phase {
	Handshake(Handshake),
	Established,
	/// This end closed, and answers what the peer still sends with its close
	Closed {
		reason: Close,
		/// A packet with a CONNECTION_CLOSE is due: set on closing, and again by each packet the
		/// peer sends on the current path meanwhile
		send_close: bool,
	},
	/// The peer closed, and nothing it sends is read
	Draining {
		/// A packet with a CONNECTION_CLOSE is due
		send_close: bool,
	},
	/// Waiting for application to call close so we can dispose of the resources
	Drained,
}

#[derive(Clone)]
pub(super) struct Handshake {
	/// Whether the remote CID has been set by the peer yet
	///
	/// Always set for servers
	pub(super) rem_cid_set: bool,
	/// Stateless retry token received in the first Initial by a server.
	///
	/// Must be present in every Initial. Always empty for clients.
	pub(super) expected_token: Bytes,
	/// First cryptographic message
	///
	/// Only set for clients
	pub(super) client_hello: Option<Bytes>,
	/// The peer acknowledged a Handshake packet carrying our ACK, so it knows we validated its
	/// address and which of its Handshake packets we lack
	pub(super) ack_heard: bool,
}

impl State {
	pub(super) fn new(handshake: Handshake) -> Self {
		Self(Phase::Handshake(handshake))
	}

	#[inline(always)]
	pub(super) fn phase(&self) -> &Phase {
		&self.0
	}

	/// The handshake's progress, while it lasts
	pub(super) fn handshake_mut(&mut self) -> Option<&mut Handshake> {
		match &mut self.0 {
			Phase::Handshake(handshake) => Some(handshake),
			_ => None,
		}
	}

	/// The handshake completed
	pub(super) fn establish(&mut self) {
		if self.is_handshake() {
			self.0 = Phase::Established;
		}
	}

	/// Close for `reason`, which a connection closed already keeps its own over
	pub(super) fn close(&mut self, reason: impl Into<Close>, send_close: bool) {
		if !self.is_closed() {
			self.0 = Phase::Closed {
				reason: reason.into(),
				send_close,
			};
		}
	}

	/// Stop reading what the peer sends
	pub(super) fn start_draining(&mut self, send_close: bool) {
		if !self.is_draining() {
			self.0 = Phase::Draining { send_close };
		}
	}

	/// Finish, returning whether this call is the one that did
	///
	/// Only `Conn::drain` calls this, which tells the endpoint.
	#[must_use]
	pub(super) fn drain(&mut self) -> bool {
		let first = !self.is_drained();
		self.0 = Phase::Drained;
		first
	}

	/// Owe the close again if `due`, for the packet the peer just sent
	///
	/// A close still owed stays so whatever arrives: only [`Self::close_sent`] settles it.
	pub(super) fn answer(&mut self, due: bool) {
		if let Phase::Closed { send_close, .. } = &mut self.0 {
			*send_close |= due;
		}
	}

	/// A CONNECTION_CLOSE went out, so none is due until another packet asks for one
	pub(super) fn close_sent(&mut self) {
		match &mut self.0 {
			Phase::Closed { send_close, .. } | Phase::Draining { send_close } => *send_close = false,
			Phase::Handshake(_) | Phase::Established | Phase::Drained => {}
		}
	}

	pub(super) fn is_handshake(&self) -> bool {
		matches!(self.0, Phase::Handshake(_))
	}

	pub(super) fn is_established(&self) -> bool {
		matches!(self.0, Phase::Established)
	}

	/// Closed or any phase after it
	pub(super) fn is_closed(&self) -> bool {
		matches!(self.0, Phase::Closed { .. } | Phase::Draining { .. } | Phase::Drained)
	}

	/// Draining or drained
	pub(super) fn is_draining(&self) -> bool {
		matches!(self.0, Phase::Draining { .. } | Phase::Drained)
	}

	pub(super) fn is_drained(&self) -> bool {
		matches!(self.0, Phase::Drained)
	}

	pub(super) fn owes_close(&self) -> bool {
		match self.0 {
			Phase::Closed { send_close, .. } | Phase::Draining { send_close } => send_close,
			Phase::Handshake(_) | Phase::Established | Phase::Drained => false,
		}
	}
}

#[cfg(test)]
mod test;
