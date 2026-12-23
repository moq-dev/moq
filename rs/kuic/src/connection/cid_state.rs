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
	/// Where the rotation of the oldest expired CIDs stands
	rotation: Rotation,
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
			rotation: Rotation::Idle,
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
	/// no update may follow until it has, and while a rotation waits on the endpoint for a CID to
	/// carry it; its retirements re-arm the timer.
	pub(crate) fn next_timeout(&mut self) -> Option<Instant> {
		if self.unretired() || self.rotation != Rotation::Idle {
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

	/// Start rotating out the oldest expired batch of CIDs
	///
	/// Returns whether a new CID must be asked for to carry the new Retire Prior To, which takes
	/// effect only once one is issued, since only a `NEW_CONNECTION_ID` frame carries it.
	pub(crate) fn on_cid_timeout(&mut self) -> bool {
		// According to RFC:
		// Endpoints SHOULD NOT issue updates of the Retire Prior To field
		// before receiving RETIRE_CONNECTION_ID frames that retire all
		// connection IDs indicated by the previous Retire Prior To value.
		// https://tools.ietf.org/html/draft-ietf-quic-transport-29#section-5.1.2
		if self.unretired() || self.rotation != Rotation::Idle {
			return false;
		}
		// Otherwise the batch stays queued for when the peer catches up
		let Some(next) = self.retire_timestamp.front() else {
			return false;
		};
		let retire_prior_to = next.sequence + 1;
		// According to RFC:
		// An endpoint MUST NOT
		// provide more connection IDs than the peer's limit.  An endpoint MAY
		// send connection IDs that temporarily exceed a peer's limit if the
		// NEW_CONNECTION_ID frame also requires the retirement of any excess,
		// by including a sufficiently large value in the Retire Prior To field.
		//
		// A batch the peer already retired needs no new CID, which would exceed its limit.
		let range = self.retire_seq..retire_prior_to;
		if self.active_seq.iter().any(|seq| range.contains(seq)) {
			self.rotation = Rotation::Asked;
			return true;
		}
		self.advance();
		false
	}

	/// Ask the peer to retire every CID of the oldest expiry batch, dropping it
	fn advance(&mut self) {
		if let Some(batch) = self.retire_timestamp.pop_front() {
			self.prev_retire_seq = self.retire_seq;
			self.retire_seq = batch.sequence + 1;
		}
		self.rotation = Rotation::Idle;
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
			// The peer retired the whole batch a rotation waits on, which needs none now
			if idx == 0 {
				self.rotation = Rotation::Idle;
			}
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
		// `ids` could be `None` once active_connection_id_limit is set to 1 by peer, or once the
		// endpoint's CID space is full
		let Some(last_cid) = ids.last() else {
			// The rotation's own answer, when no other may still bring a CID to carry it, waits
			// for the peer to retire one and so free a CID
			if self.rotation == Rotation::Asked && self.requested == 0 {
				self.rotation = Rotation::Deferred;
			}
			return;
		};
		// Any CID carries a pending rotation, whichever request it answers. The batch it waits on
		// is still the oldest, as only `forget_retired` drops it otherwise, ending the rotation.
		if self.rotation != Rotation::Idle {
			self.advance();
		}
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
	/// Returns what it did, or an error if the frame was illegal.
	pub(crate) fn on_cid_retirement(&mut self, sequence: u64, limit: u64) -> Result<Retirement, TransportError> {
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
		if !self.active_seq.remove(&sequence) {
			return Ok(Retirement::Repeat);
		}
		self.forget_retired(sequence);
		let replace = self.room(limit) > 0;
		// The endpoint frees the retired CID. A replacement asked for takes it and carries a
		// rotation the endpoint had none for; without one, the rotation asks again itself.
		if !replace && self.rotation == Rotation::Deferred {
			self.rotation = Rotation::Idle;
		}
		// Consider a scenario where peer A has active remote cid 0,1,2.
		// Peer B first send a NEW_CONNECTION_ID with cid 3 and retire_prior_to set to 1.
		// Peer A processes this NEW_CONNECTION_ID frame; update remote cid to 1,2,3
		// and meanwhile send a RETIRE_CONNECTION_ID to retire cid 0 to peer B.
		// If peer B doesn't check the cid limit here and send a new cid again, peer A will then face CONNECTION_ID_LIMIT_ERROR
		Ok(Retirement::Retired { replace })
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

/// What a `RETIRE_CONNECTION_ID` frame did
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Retirement {
	/// Nothing, as the peer retired this CID before
	Repeat,
	/// Retired an active CID, which the endpoint has yet to hear of
	Retired {
		/// Whether the peer's limit leaves room for a new CID in its place
		replace: bool,
	},
}

/// Where the rotation of the oldest expired CIDs stands
#[derive(Copy, Clone, Eq, PartialEq)]
enum Rotation {
	/// None waits on the endpoint
	Idle,
	/// A CID was asked for to carry the oldest expiry batch's Retire Prior To to the peer
	Asked,
	/// The endpoint had no CID to give, so it waits for the peer to retire one
	Deferred,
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
		state.new_cids(0, &[cid(3)], start.saturating_add(lifetime));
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
		state.new_cids(0, &[cid(4)], start.saturating_add(Duration::from_secs(15)));
		assert_eq!(state.retire_prior_to(), 3);
	}

	/// An expiry the endpoint has no CID to carry is kept rather than advanced unseen, and asked
	/// again once the peer retires a CID
	#[test]
	fn expiry_without_a_cid_retries_after_a_retirement() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 2);
		let cid = |sequence| IssuedCid {
			path: crate::path::Id::ZERO,
			sequence,
			id: ConnectionId::new(&[sequence as u8]),
			reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
		};
		state.request(1);
		state.new_cids(1, &[cid(2)], start.saturating_add(Duration::from_secs(5)));

		let expiry = start.saturating_add(lifetime);
		assert_eq!(state.next_timeout(), Some(expiry));
		assert!(state.on_cid_timeout());
		state.request(1);
		// The endpoint's space is full: no CID carries the new Retire Prior To, so it stays put
		state.new_cids(1, &[], expiry);
		assert_eq!(state.retire_prior_to(), 0);
		// Nor does the timer spin on the expiry it cannot act on
		assert_eq!(state.next_timeout(), None);

		// A retirement frees a CID, whose replacement carries the rotation
		assert_eq!(
			state.on_cid_retirement(2, LIMIT),
			Ok(Retirement::Retired { replace: true })
		);
		assert_eq!(state.next_timeout(), None);
		state.request(1);
		state.new_cids(1, &[cid(3)], expiry);
		assert_eq!(state.retire_prior_to(), 2);
	}

	/// A retirement that asks for no replacement lets a deferred expiry ask again itself
	#[test]
	fn deferred_expiry_asks_again_without_a_replacement() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 3);
		let cid = |sequence| IssuedCid {
			path: crate::path::Id::ZERO,
			sequence,
			id: ConnectionId::new(&[sequence as u8]),
			reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
		};
		state.request(1);
		state.new_cids(1, &[cid(3)], start.saturating_add(Duration::from_secs(5)));
		let expiry = start.saturating_add(lifetime);
		assert!(state.on_cid_timeout());
		state.request(1);
		state.new_cids(1, &[], expiry);
		assert_eq!(state.next_timeout(), None);

		// A repeated retirement frees nothing
		assert_eq!(
			state.on_cid_retirement(3, 1),
			Ok(Retirement::Retired { replace: false })
		);
		assert_eq!(state.on_cid_retirement(3, 1), Ok(Retirement::Repeat));
		// Neither did the first: the peer's limit leaves no room for a replacement, so the
		// rotation asks again
		assert_eq!(state.next_timeout(), Some(expiry));
		assert!(state.on_cid_timeout());
		state.request(1);
		state.new_cids(1, &[cid(4)], expiry);
		assert_eq!(state.retire_prior_to(), 3);
	}

	/// A peer retiring the whole batch a rotation waits on ends the rotation
	#[test]
	fn batch_retired_while_rotating_ends_the_rotation() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 2);
		assert!(state.on_cid_timeout());
		state.request(1);
		state.new_cids(1, &[], start.saturating_add(lifetime));
		state.on_cid_retirement(0, LIMIT).unwrap();
		assert_eq!(state.next_timeout(), None);
		state.on_cid_retirement(1, LIMIT).unwrap();
		assert_eq!(state.retire_prior_to(), 0);
		assert!(state.retire_timestamp.is_empty());
		assert!(!state.on_cid_timeout());
	}

	/// A CID answering an earlier request carries an expiry still waiting on its own
	#[test]
	fn expiry_rides_any_issued_cid() {
		let lifetime = Duration::from_secs(10);
		let start = Instant::now();
		let mut state = CidState::new(8, Some(lifetime), start, 2);
		let cid = |sequence| IssuedCid {
			path: crate::path::Id::ZERO,
			sequence,
			id: ConnectionId::new(&[sequence as u8]),
			reset_token: [0xab; crate::RESET_TOKEN_SIZE].into(),
		};
		let expiry = start.saturating_add(lifetime);
		// A replacement asked before the expiry, and the rotation's own CID asked after
		state.request(1);
		assert!(state.on_cid_timeout());
		state.request(1);
		state.new_cids(1, &[cid(2)], expiry);
		assert_eq!(state.retire_prior_to(), 2);
		// The rotation's own answer, empty, changes nothing
		state.new_cids(1, &[], expiry);
		assert_eq!(state.retire_prior_to(), 2);

		state.on_cid_retirement(0, LIMIT).unwrap();
		state.on_cid_retirement(1, LIMIT).unwrap();
		assert_eq!(state.next_timeout(), Some(expiry.saturating_add(lifetime)));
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
		assert_eq!(
			state.on_cid_retirement(0, LIMIT),
			Ok(Retirement::Retired { replace: true })
		);
		assert!(!state.active_seq.contains(&0));
		assert!(state.active_seq.contains(&1));
		// Retiring an issued sequence again is not a protocol violation.
		assert_eq!(state.on_cid_retirement(0, LIMIT), Ok(Retirement::Repeat));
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

#[cfg(test)]
mod model;
