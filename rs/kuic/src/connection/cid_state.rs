//! Maintain the state of local connection IDs
use std::collections::VecDeque;

use rustc_hash::FxHashSet;
use tracing::{debug, trace};

use crate::{Duration, Instant, TransportError, cid_queue::CidQueue, shared::IssuedCid};

/// One path's connection IDs, both ends'
pub(super) struct Cids {
	/// This end's, which the peer sends to
	pub(super) local: CidState,
	/// The peer's, once it issued one for this path
	pub(super) remote: Option<CidQueue>,
}

impl Cids {
	/// Path 0's queue of the peer's connection IDs, which starts with the one the peer chose during
	/// the handshake
	pub(super) fn remote(&self) -> &CidQueue {
		self.remote
			.as_ref()
			.expect("path 0 starts with the peer's handshake CID")
	}

	/// [`Self::remote`] to change
	pub(super) fn remote_mut(&mut self) -> &mut CidQueue {
		self.remote
			.as_mut()
			.expect("path 0 starts with the peer's handshake CID")
	}
}

/// Local connection ID management
pub(super) struct CidState {
	/// Timestamp when issued cids should be retired
	retire_timestamp: VecDeque<CidTimestamp>,
	/// Number of local connection IDs that have been issued in NEW_CONNECTION_ID frames.
	issued: u64,
	/// Sequence numbers of local connection IDs not yet retired by the peer
	active_seq: FxHashSet<u64>,
	/// Sequence number the peer has already retired all CIDs below at our request via `retire_prior_to`
	prev_retire_seq: u64,
	/// Sequence number to set in retire_prior_to field in NEW_CONNECTION_ID frame
	retire_seq: u64,
	/// Connection IDs asked of the endpoint and not issued yet, which take room under the peer's
	/// limit as issued ones do, so a retirement heard meanwhile asks for no more than is left
	///
	/// A `u32` beside the one-byte length, so both fit the eight bytes the length took alone and a
	/// connection stays its size
	requested: u32,
	/// cid length used to decode short packet, at most `MAX_CID_SIZE`
	cid_len: u8,
	//// cid lifetime
	cid_lifetime: Option<Duration>,
}

impl CidState {
	/// How long each connection ID it issues lives, if it retires them
	pub(crate) fn lifetime(&self) -> Option<Duration> {
		self.cid_lifetime
	}

	pub(crate) fn new(cid_len: usize, cid_lifetime: Option<Duration>, now: Instant, issued: u64) -> Self {
		let mut active_seq = FxHashSet::default();
		// Add sequence number of CIDs used in handshaking into tracking set
		for seq in 0..issued {
			active_seq.insert(seq);
		}
		let mut this = Self {
			retire_timestamp: VecDeque::new(),
			issued,
			active_seq,
			prev_retire_seq: 0,
			retire_seq: 0,
			requested: 0,
			cid_len: u8::try_from(cid_len).expect("a connection ID is at most 20 bytes"),
			cid_lifetime,
		};
		// Track lifetime of CIDs used in handshaking
		for seq in 0..issued {
			this.track_lifetime(seq, now);
		}
		this
	}

	/// Find the next timestamp when previously issued CID should be retired
	///
	/// `None` while the peer has yet to retire every CID the last Retire Prior To asked for, since
	/// no update may follow until it has; its retirements re-arm the timer.
	pub(crate) fn next_timeout(&mut self) -> Option<Instant> {
		if self.unretired() {
			return None;
		}
		self.retire_timestamp.front().map(|nc| {
			trace!("CID {} will expire at {:?}", nc.sequence, nc.timestamp);
			nc.timestamp
		})
	}

	/// Track the lifetime of issued cids in `retire_timestamp`
	fn track_lifetime(&mut self, new_cid_seq: u64, now: Instant) {
		let Some(lifetime) = self.cid_lifetime else {
			return;
		};

		let expire_timestamp = now.checked_add(lifetime);
		let Some(expire_at) = expire_timestamp else {
			return;
		};

		let last_record = self.retire_timestamp.back_mut();
		if let Some(last) = last_record {
			// Compare the timestamp with the last inserted record
			// Combine into a single batch if timestamp of current cid is same as the last record
			if expire_at == last.timestamp {
				debug_assert!(new_cid_seq > last.sequence);
				last.sequence = new_cid_seq;
				return;
			}
		}

		self.retire_timestamp.push_back(CidTimestamp {
			sequence: new_cid_seq,
			timestamp: expire_at,
		});
	}

	/// Update local CID state when previously issued CID is retired
	///
	/// Return whether a new CID needs to be pushed that notifies remote peer to respond `RETIRE_CONNECTION_ID`
	pub(crate) fn on_cid_timeout(&mut self) -> bool {
		let unretired_ids_found = self.unretired();
		let current_retire_prior_to = self.retire_seq;

		// According to RFC:
		// Endpoints SHOULD NOT issue updates of the Retire Prior To field
		// before receiving RETIRE_CONNECTION_ID frames that retire all
		// connection IDs indicated by the previous Retire Prior To value.
		// https://tools.ietf.org/html/draft-ietf-quic-transport-29#section-5.1.2
		if !unretired_ids_found {
			// All Cids are retired, `prev_retire_cid_seq` can be assigned to `retire_cid_seq`
			self.prev_retire_seq = self.retire_seq;
			// Advance `retire_seq` if next cid that needs to be retired exists. Otherwise the batch
			// stays queued for when the peer catches up.
			if let Some(next) = self.retire_timestamp.pop_front() {
				self.retire_seq = next.sequence + 1;
			}
		}

		// Check if retirement of all CIDs that reach their lifetime is still needed
		// According to RFC:
		// An endpoint MUST NOT
		// provide more connection IDs than the peer's limit.  An endpoint MAY
		// send connection IDs that temporarily exceed a peer's limit if the
		// NEW_CONNECTION_ID frame also requires the retirement of any excess,
		// by including a sufficiently large value in the Retire Prior To field.
		//
		// If yes (return true), a new CID must be pushed with updated `retire_prior_to` field to remote peer.
		// If no (return false), it means CIDs that reach the end of lifetime have been retired already. Do not push a new CID in order to avoid violating above RFC.
		let range = current_retire_prior_to..self.retire_seq;
		self.active_seq.iter().any(|seq| range.contains(seq))
	}

	/// Drop the expiry batch covering `sequence` once the peer retired all of its CIDs
	///
	/// Every batch then holds an active CID, so a peer withholding a retirement while it churns
	/// others cannot grow `retire_timestamp` past the active CID count.
	fn forget_retired(&mut self, sequence: u64) {
		let Some(idx) = self
			.retire_timestamp
			.iter()
			.position(|batch| batch.sequence >= sequence)
		else {
			return;
		};
		let start = match idx {
			0 => self.retire_seq,
			_ => self.retire_timestamp[idx - 1].sequence + 1,
		};
		let end = self.retire_timestamp[idx].sequence;
		// Pruned batches leave gaps of retired CIDs, so scan the bounded active set instead
		if !self.active_seq.iter().any(|seq| (start..=end).contains(seq)) {
			self.retire_timestamp.remove(idx);
		}
	}

	/// Whether the peer hasn't retired all the CIDs we asked it to yet
	fn unretired(&self) -> bool {
		let range = self.prev_retire_seq..self.retire_seq;
		self.active_seq.iter().any(|seq| range.contains(seq))
	}

	/// Note `n` more connection IDs asked of the endpoint
	pub(crate) fn request(&mut self, n: u64) {
		self.requested = self.requested.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
	}

	/// How many more connection IDs the peer's `limit` leaves room for, counting those asked for
	pub(crate) fn room(&self, limit: u64) -> u64 {
		limit.saturating_sub((self.active_seq.len() as u64).saturating_add(self.requested.into()))
	}

	/// Update cid state when `NewIdentifiers` event is received, answering `asked` of those
	/// requested
	pub(crate) fn new_cids(&mut self, asked: u64, ids: &[IssuedCid], now: Instant) {
		self.requested = self.requested.saturating_sub(u32::try_from(asked).unwrap_or(u32::MAX));
		// `ids` could be `None` once active_connection_id_limit is set to 1 by peer
		let Some(last_cid) = ids.last() else {
			return;
		};
		self.issued += ids.len() as u64;
		// Record the timestamp of CID with the largest seq number
		let sequence = last_cid.sequence;
		ids.iter().for_each(|frame| {
			self.active_seq.insert(frame.sequence);
		});
		self.track_lifetime(sequence, now);
	}

	/// Update CidState for receipt of a `RETIRE_CONNECTION_ID` frame
	///
	/// Returns whether a new CID can be issued in its place, or an error if the frame was illegal.
	pub(crate) fn on_cid_retirement(&mut self, sequence: u64, limit: u64) -> Result<bool, TransportError> {
		if self.cid_len == 0 {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"RETIRE_CONNECTION_ID when CIDs aren't in use",
			));
		}
		// `issued` counts CIDs, so valid sequences are `0..issued`. RFC 9000 section 19.16
		// requires PROTOCOL_VIOLATION when the sequence was never issued.
		if sequence >= self.issued {
			debug!(sequence, "got RETIRE_CONNECTION_ID for unissued sequence number");
			return Err(TransportError::PROTOCOL_VIOLATION(
				"RETIRE_CONNECTION_ID for unissued sequence number",
			));
		}
		let retired = self.active_seq.remove(&sequence);
		self.forget_retired(sequence);
		// Consider a scenario where peer A has active remote cid 0,1,2.
		// Peer B first send a NEW_CONNECTION_ID with cid 3 and retire_prior_to set to 1.
		// Peer A processes this NEW_CONNECTION_ID frame; update remote cid to 1,2,3
		// and meanwhile send a RETIRE_CONNECTION_ID to retire cid 0 to peer B.
		// If peer B doesn't check the cid limit here and send a new cid again, peer A will then face CONNECTION_ID_LIMIT_ERROR
		Ok(retired && self.room(limit) > 0)
	}

	/// Whether the peer has yet to retire the connection ID numbered `sequence`
	pub(crate) fn is_active(&self, sequence: u64) -> bool {
		self.active_seq.contains(&sequence)
	}

	/// How many connection IDs it issued, which is the sequence number of the next
	pub(crate) fn issued(&self) -> u64 {
		self.issued
	}

	/// How many of the connection IDs it issued the peer has not retired
	#[cfg(test)]
	pub(crate) fn active(&self) -> u64 {
		self.active_seq.len() as u64
	}

	/// Length of local Connection IDs
	pub(crate) fn cid_len(&self) -> usize {
		self.cid_len.into()
	}

	/// The value for `retire_prior_to` field in `NEW_CONNECTION_ID` frame
	pub(crate) fn retire_prior_to(&self) -> u64 {
		self.retire_seq
	}

	#[cfg(test)]
	pub(crate) fn active_seq(&self) -> (u64, u64) {
		let mut min = u64::MAX;
		let mut max = u64::MIN;
		for n in self.active_seq.iter() {
			if n < &min {
				min = *n;
			}
			if n > &max {
				max = *n;
			}
		}
		(min, max)
	}

	#[cfg(test)]
	pub(crate) fn assign_retire_seq(&mut self, v: u64) -> u64 {
		// Cannot retire more CIDs than what have been issued
		debug_assert!(v <= *self.active_seq.iter().max().unwrap() + 1);
		let n = v.checked_sub(self.retire_seq).unwrap();
		self.retire_seq = v;
		n
	}
}

/// Data structure that records when issued cids should be retired
#[derive(Copy, Clone, Eq, PartialEq)]
struct CidTimestamp {
	/// Highest cid sequence number created in a batch
	sequence: u64,
	/// Timestamp when cid needs to be retired
	timestamp: Instant,
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{ConnectionId, shared::IssuedCid};

	const LIMIT: u64 = 8;

	fn state(issued: u64) -> CidState {
		CidState::new(8, None, Instant::now(), issued)
	}

	/// A batch expiring while the peer still owes retirements waits for them instead of being lost
	#[test]
	fn expiry_waits_for_pending_retirement() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 2);
		let cid = |sequence| IssuedCid {
			path: crate::path::Id::ZERO,
			sequence,
			id: ConnectionId::new(&[sequence as u8]),
			reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
		};
		state.new_cids(1, &[cid(2)], start.saturating_add(Duration::from_secs(5)));

		assert_eq!(state.next_timeout(), Some(start.saturating_add(lifetime)));
		assert!(state.on_cid_timeout());
		assert_eq!(state.retire_prior_to(), 2);
		// No update until the peer retires 0 and 1, even when asked
		assert_eq!(state.next_timeout(), None);
		assert!(!state.on_cid_timeout());
		assert_eq!(state.retire_prior_to(), 2);

		state.on_cid_retirement(0, LIMIT).unwrap();
		assert_eq!(state.next_timeout(), None);
		state.on_cid_retirement(1, LIMIT).unwrap();
		assert_eq!(
			state.next_timeout(),
			Some(start.saturating_add(Duration::from_secs(15)))
		);
		assert!(state.on_cid_timeout());
		assert_eq!(state.retire_prior_to(), 3);
	}

	/// CIDs the peer retires and we replace while a retirement is outstanding leave no expiry
	/// batches behind
	#[test]
	fn expiry_batches_stay_bounded_while_waiting() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 2);
		assert!(state.on_cid_timeout());
		assert_eq!(state.next_timeout(), None);

		for sequence in 2..100 {
			let now = start.saturating_add(Duration::from_secs(sequence));
			state.new_cids(
				1,
				&[IssuedCid {
					path: crate::path::Id::ZERO,
					sequence,
					id: ConnectionId::new(&[sequence as u8]),
					reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
				}],
				now,
			);
			state.on_cid_retirement(sequence, LIMIT).unwrap();
		}
		assert!(state.retire_timestamp.is_empty());

		// The outstanding retirement still completes
		state.on_cid_retirement(0, LIMIT).unwrap();
		state.on_cid_retirement(1, LIMIT).unwrap();
		assert_eq!(state.next_timeout(), None);
	}

	#[test]
	fn retire_valid_and_already_retired_sequence() {
		let mut state = state(2);
		assert!(state.on_cid_retirement(0, LIMIT).is_ok());
		assert!(!state.active_seq.contains(&0));
		assert!(state.active_seq.contains(&1));
		// Retiring an issued sequence again is not a protocol violation.
		assert!(state.on_cid_retirement(0, LIMIT).is_ok());
		assert!(state.active_seq.contains(&1));
	}

	#[test]
	fn retire_first_unissued_sequence_before_and_after_new_cids() {
		let mut state = state(1);
		let unissued = TransportError::PROTOCOL_VIOLATION("RETIRE_CONNECTION_ID for unissued sequence number");
		// Sequence 1 has not been issued. `issued` is a count, not the last sequence.
		assert_eq!(state.on_cid_retirement(1, LIMIT), Err(unissued.clone()));
		assert!(state.active_seq.contains(&0));
		assert_eq!(state.on_cid_retirement(2, LIMIT), Err(unissued.clone()));

		state.new_cids(
			1,
			&[IssuedCid {
				path: crate::path::Id::ZERO,
				sequence: 1,
				id: ConnectionId::new(&[1]),
				reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
			}],
			Instant::now(),
		);
		assert!(state.on_cid_retirement(1, LIMIT).is_ok());
		assert!(!state.active_seq.contains(&1));
		assert_eq!(state.on_cid_retirement(2, LIMIT), Err(unissued));
		assert!(state.active_seq.contains(&0));
	}
}
