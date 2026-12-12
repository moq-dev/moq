use crate::{Error, SessionError, ietf::RequestId};

struct ControlState {
	request_id_next: RequestId,
	/// One past the highest ID the peer has used, of its parity.
	///
	/// Request streams can arrive out of order, so any lower ID is still accepted, and a
	/// reused one too: each request owns its stream, so a reuse only confuses the reusing
	/// peer's own joining FETCHes, and remembering every skipped ID would cost memory the
	/// peer chooses.
	peer_next: u64,
	/// A GOAWAY has frozen admission at `peer_next`.
	going_away: bool,
}

#[derive(Clone)]
pub(super) struct Control {
	state: kio::Shared<ControlState>,
}

impl Control {
	pub fn new(client: bool) -> Self {
		Self {
			state: kio::Shared::new(ControlState {
				request_id_next: if client { RequestId(0) } else { RequestId(1) },
				// The peer takes the other parity: a client's IDs are even, a server's odd.
				peer_next: u64::from(client),
				going_away: false,
			}),
		}
	}

	/// Freeze admission and name the first peer ID past every one it has used.
	///
	/// A lower ID still in flight on a reordered stream is processed as the cutoff promises.
	pub fn goaway(&self) -> Result<RequestId, Error> {
		let mut state = self.state.lock();
		if state.peer_next >= 1 << 62 {
			return Err(SessionError::Internal.into());
		}
		state.going_away = true;
		Ok(RequestId(state.peer_next))
	}

	/// Admit a request the peer opened.
	///
	/// A wrong-parity ID closes with INVALID_REQUEST_ID, and once GOAWAY froze admission, an
	/// ID at or past its cutoff is refused with [`Error::GoingAway`].
	pub fn accept(&self, id: RequestId) -> Result<(), Error> {
		let mut state = self.state.lock();
		// No peer reaches 2^62 requests, and refusing the IDs past it keeps `peer_next` from
		// overflowing on a varint that can carry a full 64 bits.
		if id.0 >= 1 << 62 || id.0 % 2 != state.peer_next % 2 {
			return Err(crate::ietf::error::session::INVALID_REQUEST_ID.into());
		}
		if id.0 < state.peer_next {
			return Ok(());
		}
		if state.going_away {
			return Err(Error::GoingAway);
		}
		state.peer_next = id.0 + 2;
		Ok(())
	}

	/// Allocate the next request ID.
	pub fn next_request_id(&self) -> RequestId {
		self.state.lock().request_id_next.increment()
	}
}

#[cfg(test)]
mod tests;
