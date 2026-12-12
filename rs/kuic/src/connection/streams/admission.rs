//! Who may take the connection's send credit: the peer's `MAX_DATA` and the local send window.
//!
//! A write takes credit the moment it is queued, and the [`Schedule`](super::schedule::Schedule)
//! only orders bytes already admitted, so priority has to hold here too. Two rules do it:
//!
//! - **Headroom.** A grouped writer leaves part of the credit free for whatever might outrank
//!   it, so a newly ready higher-priority stream is admitted at once instead of waiting for
//!   lower-priority data to be acknowledged. Ungrouped streams, which the schedule sends before
//!   every group, leave none.
//! - **Ordered grants.** Writers that found no credit wait here in rank order. Credit that frees
//!   up is granted top-down, each writer up to what it tried to write, and only the writers
//!   granted something are woken. A grant is the writer's alone until it next polls, its stream
//!   ends, or a second credit event passes without it polling, so a slow-to-run writer keeps its
//!   place while one that gave up stops holding credit forever.

use std::{cmp::Reverse, collections::BTreeMap};

use crate::StreamId;

/// Divides the smaller of the send window and the peer's initial connection window into the
/// headroom kept above a grouped writer with a single tier above it.
const HEADROOM_SHARE: u64 = 16;

/// Tiers past which a lower writer keeps no more headroom: each tier adds half the last one's,
/// so the total stays under twice the first.
const MAX_DEPTH: usize = 8;

/// The order writers are admitted in: ungrouped streams first, then send groups by priority,
/// then streams by priority, higher values first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Rank {
	ungrouped: bool,
	group: i64,
	stream: i64,
}

impl Rank {
	/// The rank of a stream in a group of priority `group`, or ungrouped with `None`.
	pub(super) fn new(group: Option<i64>, stream: i64) -> Self {
		Self {
			ungrouped: group.is_none(),
			group: group.unwrap_or_default(),
			stream,
		}
	}

	/// The headroom a writer of this rank leaves free for writers above it.
	///
	/// `base` is the headroom for one tier, and `above` counts the member group levels above
	/// this one's group, up to `cap`.
	pub(super) fn headroom(self, base: u64, above: impl FnOnce(i64, usize) -> usize) -> u64 {
		if self.ungrouped || base == 0 {
			return 0;
		}
		// The ungrouped streams count as one tier above every group.
		let depth = 1 + above(self.group, MAX_DEPTH - 1);
		2 * base - (base >> (depth - 1))
	}

	/// The most headroom any rank keeps for `base`, which bounds [`Self::headroom`].
	pub(super) fn max_headroom(base: u64) -> u64 {
		2 * base
	}
}

/// The headroom base for a send window and peer connection window.
pub(super) fn headroom_base(send_window: u64, peer_window: u64) -> u64 {
	send_window.min(peer_window) / HEADROOM_SHARE
}

/// A waiting writer's place in line: its rank, then oldest first among equals. Kept on its
/// stream, so a poll of a stream that is not waiting costs no lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place(Rank, Reverse<u64>);

#[derive(Debug)]
struct Waiting {
	id: StreamId,
	/// Bytes the writer tried to write when it blocked, which caps what it is granted.
	demand: u64,
}

#[derive(Debug)]
struct Grant {
	id: StreamId,
	bytes: u64,
	/// A credit event passed since the grant, so the next one revokes it.
	aged: bool,
}

/// Writers waiting for connection credit, and credit granted to woken writers.
///
/// Allocated the first time a writer waits, so a connection that never runs out of credit
/// carries one pointer for it.
#[derive(Debug, Default)]
pub(super) struct Admission(Option<Box<Line>>);

#[derive(Debug, Default)]
struct Line {
	/// Highest rank last.
	queue: BTreeMap<Place, Waiting>,
	/// Only the writers woken and yet to poll, so a handful.
	grants: Vec<Grant>,
	/// The sum of `grants`.
	granted: u64,
	/// Increases with every wait, so equal ranks go oldest first.
	seq: u64,
}

/// What a polling writer may take: its own grant, and in all.
#[derive(Debug, Clone, Copy)]
pub(super) struct Admitted {
	pub(super) own: u64,
	pub(super) limit: u64,
}

impl Admission {
	/// Whether no writer waits or holds a grant, so a writer may take any credit short of its
	/// headroom.
	#[inline]
	pub(super) fn is_idle(&self) -> bool {
		self.0
			.as_ref()
			.is_none_or(|line| line.queue.is_empty() && line.grants.is_empty())
	}

	/// What of `room` the writer of `id`, at `place` in line if waiting, may take now for
	/// `demand` bytes.
	///
	/// The poll ends the writer's grant and its place in line. It takes credit from its grant
	/// first, then from what nobody else holds, short of the headroom above it. No waiter that
	/// outranks it needs checking: credit is granted down the line whenever it frees up, so
	/// what is left over is what the first waiter's headroom keeps, which a lower writer's
	/// headroom covers too.
	pub(super) fn admit(
		&mut self,
		id: StreamId,
		place: &mut Option<Place>,
		room: u64,
		demand: u64,
		max_headroom: u64,
		headroom: impl FnOnce() -> u64,
	) -> Admitted {
		let (own, shared) = match &mut self.0 {
			None => (0, room),
			Some(line) => {
				line.unqueue(place);
				let own = line.take_grant(id).unwrap_or(0);
				let free = room.saturating_sub(line.granted);
				let own = own.min(free);
				(own, free - own)
			}
		};
		let shared = match shared {
			0 => 0,
			// Skip counting tiers when no headroom could reach the bytes asked for.
			shared if shared >= demand.saturating_add(max_headroom) => shared,
			shared => shared.saturating_sub(headroom()),
		};
		Admitted {
			own,
			limit: own + shared,
		}
	}

	/// Wait in line for credit to write `demand` bytes, behind every writer of a higher rank.
	pub(super) fn wait(&mut self, id: StreamId, place: &mut Option<Place>, rank: Rank, demand: u64) {
		let line = self.0.get_or_insert_default();
		line.unqueue(place);
		line.seq += 1;
		let key = Place(rank, Reverse(line.seq));
		line.queue.insert(key, Waiting { id, demand });
		*place = Some(key);
	}

	/// Forget a writer whose stream can no longer write, returning whether it held a grant,
	/// whose credit now passes on.
	pub(super) fn remove(&mut self, id: StreamId, place: &mut Option<Place>) -> bool {
		let Some(line) = &mut self.0 else {
			return false;
		};
		line.unqueue(place);
		line.take_grant(id).is_some()
	}

	/// The rank of the first writer in line.
	pub(super) fn top(&self) -> Option<Rank> {
		let line = self.0.as_ref()?;
		line.queue.last_key_value().map(|(place, _)| place.0)
	}

	/// Take the first writer in line and the bytes it asked for. The caller clears its place.
	pub(super) fn pop(&mut self) -> Option<(StreamId, u64)> {
		let (_, waiting) = self.0.as_mut()?.queue.pop_last()?;
		Some((waiting.id, waiting.demand))
	}

	/// Hold `bytes` of credit for the woken writer of `id`.
	pub(super) fn grant(&mut self, id: StreamId, bytes: u64) {
		let line = self.0.get_or_insert_default();
		line.granted += bytes;
		line.grants.push(Grant { id, bytes, aged: false });
	}

	/// Mark a credit event: grants from before the last one are revoked.
	pub(super) fn age(&mut self) {
		let Some(line) = &mut self.0 else {
			return;
		};
		let granted = &mut line.granted;
		line.grants.retain_mut(|grant| {
			if grant.aged {
				*granted -= grant.bytes;
			}
			!std::mem::replace(&mut grant.aged, true)
		});
	}

	/// Credit held for woken writers.
	pub(super) fn granted(&self) -> u64 {
		self.0.as_ref().map_or(0, |line| line.granted)
	}

	/// Whether no writer waits in line.
	#[inline]
	pub(super) fn is_empty(&self) -> bool {
		self.0.as_ref().is_none_or(|line| line.queue.is_empty())
	}

	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.0.as_ref().map_or(0, |line| line.queue.len())
	}

	#[cfg(test)]
	pub(super) fn holds_grant(&self, id: StreamId) -> bool {
		self.0
			.as_ref()
			.is_some_and(|line| line.grants.iter().any(|grant| grant.id == id))
	}
}

impl Line {
	fn take_grant(&mut self, id: StreamId) -> Option<u64> {
		let index = self.grants.iter().position(|grant| grant.id == id)?;
		let grant = self.grants.swap_remove(index);
		self.granted -= grant.bytes;
		Some(grant.bytes)
	}

	fn unqueue(&mut self, place: &mut Option<Place>) {
		if let Some(key) = place.take() {
			self.queue.remove(&key);
		}
	}
}

#[cfg(test)]
mod test;
