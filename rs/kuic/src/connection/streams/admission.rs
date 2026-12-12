//! Who may take the connection's send credit: the peer's `MAX_DATA` and the local send window.
//!
//! A write takes credit the moment it is queued, and the [`Schedule`](super::schedule::Schedule)
//! only orders bytes already admitted, so priority has to hold here too. Two rules do it:
//!
//! - **Headroom.** A grouped writer leaves part of the send window free for whatever might
//!   outrank it, so a newly ready higher-priority stream is admitted at once instead of waiting
//!   for lower-priority data to be acknowledged. Ungrouped streams, which the schedule sends
//!   before every group, leave none. The peer's `MAX_DATA` keeps no headroom: a receiver may
//!   release credit only once a whole unit (a frame, a group) arrived, so credit held back from
//!   a writer whose unit needs the whole window would never come back. There only the order of
//!   grants holds, and a higher-priority writer takes the next credit the peer gives.
//! - **Ordered grants.** Writers that found no credit wait here in rank order. Credit that frees
//!   up is granted top-down, each writer up to what it tried to write, and only the writers
//!   granted something are woken. A grant is the writer's alone until it next polls, its stream
//!   ends, or a second credit event passes without it polling, so a slow-to-run writer keeps its
//!   place while one that gave up stops holding credit forever.

use std::{cmp::Reverse, collections::BTreeMap};

use rustc_hash::FxHashMap;

use crate::StreamId;

/// Divides the send window into the headroom kept above a grouped writer with a single tier
/// above it.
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

/// The headroom base for a send window.
pub(super) fn headroom_base(send_window: u64) -> u64 {
	send_window / HEADROOM_SHARE
}

/// Waiting writers' places in line: rank, then oldest first among equals.
type Place = (Rank, Reverse<u64>);

/// Whether a stream's writer waits for connection credit, kept on the stream so a poll of one
/// that does not costs no lookup.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Blocked {
	#[default]
	No,
	/// Its last poll found no credit but registered no waiter, so nothing could wake it: it is
	/// counted as waiting but keeps no place in line.
	Polled,
	/// In line.
	Waiting,
}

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
pub(super) struct Admission {
	line: Option<Box<Line>>,
	/// Writers blocked plus grants held. While none are, every write may take what it likes
	/// short of its headroom: counted beside the line so the write path reads one word.
	busy: usize,
}

#[derive(Debug, Default)]
struct Line {
	/// Highest rank last.
	queue: BTreeMap<Place, Waiting>,
	places: FxHashMap<StreamId, Place>,
	/// Writers [`Blocked::Polled`].
	polled: usize,
	/// Only the writers woken and yet to poll, so a handful.
	grants: Vec<Grant>,
	/// The sum of `grants`.
	granted: u64,
	/// Increases with every wait, so equal ranks go oldest first.
	seq: u64,
}

/// The credit a write could take: all of it, and what the send window has, which is all the
/// headroom applies to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Room {
	pub(super) total: u64,
	pub(super) window: u64,
}

/// What a polling writer may take: its own grant, and in all, and whether it was waiting in
/// line before the poll ended its wait.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Admitted {
	pub(super) own: u64,
	pub(super) limit: u64,
	pub(super) was_waiting: bool,
}

impl Admission {
	/// What of `room` the writer of `id` may take now for `demand` bytes.
	///
	/// The poll ends the writer's grant and its wait. It takes credit from its grant first, then
	/// from what nobody else holds, short of the send window's headroom above it. No waiter that outranks it
	/// needs checking: credit is granted down the line whenever it frees up, so what is left
	/// over is what the first waiter's headroom keeps, which a lower writer's headroom covers
	/// too.
	pub(super) fn admit(
		&mut self,
		id: StreamId,
		blocked: &mut Blocked,
		room: Room,
		demand: u64,
		max_headroom: u64,
		headroom: impl FnOnce() -> u64,
	) -> Admitted {
		let (own, shared, window) = match &mut self.line {
			None => (0, room.total, room.window),
			Some(line) => {
				let unblocked = line.unblock(id, blocked);
				let own = line.take_grant(id);
				self.busy -= usize::from(unblocked) + usize::from(own.is_some());
				let free = room.total.saturating_sub(line.granted);
				let own = own.unwrap_or(0).min(free);
				(own, free - own, room.window.saturating_sub(line.granted + own))
			}
		};
		let shared = match shared {
			0 => 0,
			// Skip counting tiers when no headroom could reach the bytes this write takes.
			shared if window >= demand.min(shared).saturating_add(max_headroom) => shared,
			shared => shared.min(window.saturating_sub(headroom())),
		};
		Admitted {
			own,
			limit: own + shared,
			was_waiting: false,
		}
	}

	/// Cut the grant of `id` to the `need` bytes its write can take, returning whether credit
	/// was freed, which passes on before the write rather than after.
	pub(super) fn trim(&mut self, id: StreamId, need: u64) -> bool {
		let Some(line) = &mut self.line else {
			return false;
		};
		let Some(grant) = line.grants.iter_mut().find(|grant| grant.id == id) else {
			return false;
		};
		let excess = grant.bytes.saturating_sub(need);
		grant.bytes -= excess;
		line.granted -= excess;
		excess > 0
	}

	/// Wait in line for credit to write `demand` bytes, behind every writer of a higher rank.
	pub(super) fn wait(&mut self, id: StreamId, blocked: &mut Blocked, rank: Rank, demand: u64) {
		let line = self.line.get_or_insert_default();
		if !line.unblock(id, blocked) {
			self.busy += 1;
		}
		line.seq += 1;
		let place = (rank, Reverse(line.seq));
		line.queue.insert(place, Waiting { id, demand });
		line.places.insert(id, place);
		*blocked = Blocked::Waiting;
	}

	/// Count a writer that found no credit but that nothing could wake, so it takes no place in
	/// line. It is not [`Blocked`] yet: admission ended any earlier wait.
	pub(super) fn polled(&mut self, blocked: &mut Blocked) {
		debug_assert_eq!(*blocked, Blocked::No);
		self.line.get_or_insert_default().polled += 1;
		self.busy += 1;
		*blocked = Blocked::Polled;
	}

	/// Forget a writer whose stream can no longer write, returning whether it held a grant,
	/// whose credit now passes on.
	pub(super) fn remove(&mut self, id: StreamId, blocked: &mut Blocked) -> bool {
		let Some(line) = &mut self.line else {
			return false;
		};
		let unblocked = line.unblock(id, blocked);
		let granted = line.take_grant(id).is_some();
		self.busy -= usize::from(unblocked) + usize::from(granted);
		granted
	}

	/// The rank of the first writer in line.
	pub(super) fn top(&self) -> Option<Rank> {
		let line = self.line.as_ref()?;
		line.queue.last_key_value().map(|(&(rank, _), _)| rank)
	}

	/// Take the first writer in line and the bytes it asked for. The caller marks it no longer
	/// [`Blocked`].
	pub(super) fn pop(&mut self) -> Option<(StreamId, u64)> {
		let line = self.line.as_mut()?;
		let (_, waiting) = line.queue.pop_last()?;
		line.places.remove(&waiting.id);
		self.busy -= 1;
		Some((waiting.id, waiting.demand))
	}

	/// Hold `bytes` of credit for the woken writer of `id`.
	pub(super) fn grant(&mut self, id: StreamId, bytes: u64) {
		let line = self.line.get_or_insert_default();
		line.granted += bytes;
		// A writer granted credit can wait again before it polls, when its stream credit rises.
		match line.grants.iter_mut().find(|grant| grant.id == id) {
			Some(grant) => {
				grant.bytes += bytes;
				grant.aged = false;
			}
			None => {
				line.grants.push(Grant { id, bytes, aged: false });
				self.busy += 1;
			}
		}
	}

	/// Mark a credit event: grants from before the last one are revoked.
	pub(super) fn age(&mut self) {
		let Some(line) = &mut self.line else {
			return;
		};
		let before = line.grants.len();
		let granted = &mut line.granted;
		line.grants.retain_mut(|grant| {
			if grant.aged {
				*granted -= grant.bytes;
			}
			!std::mem::replace(&mut grant.aged, true)
		});
		self.busy -= before - line.grants.len();
	}

	/// Whether no writer is blocked and none holds a grant.
	#[inline]
	pub(super) fn is_idle(&self) -> bool {
		self.busy == 0
	}

	/// Credit held for woken writers.
	pub(super) fn granted(&self) -> u64 {
		self.line.as_ref().map_or(0, |line| line.granted)
	}

	/// Whether no writer waits in line.
	#[inline]
	pub(super) fn is_empty(&self) -> bool {
		self.line.as_ref().is_none_or(|line| line.queue.is_empty())
	}

	/// Whether some writer waits, in line or not.
	pub(super) fn any_blocked(&self) -> bool {
		self.line
			.as_ref()
			.is_some_and(|line| !line.queue.is_empty() || line.polled > 0)
	}

	/// Contract the place table after a burst of writers came and went.
	pub(super) fn shrink(&mut self) {
		if let Some(line) = &mut self.line
			&& line.places.capacity() > line.places.len().saturating_mul(4)
		{
			line.places.shrink_to_fit();
		}
	}

	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.line.as_ref().map_or(0, |line| line.queue.len() + line.polled)
	}

	#[cfg(test)]
	pub(super) fn holds_grant(&self, id: StreamId) -> bool {
		self.line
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

	/// End a writer's wait, returning whether it was waiting.
	fn unblock(&mut self, id: StreamId, blocked: &mut Blocked) -> bool {
		match std::mem::take(blocked) {
			Blocked::No => return false,
			Blocked::Polled => self.polled -= 1,
			Blocked::Waiting => {
				let place = self.places.remove(&id).expect("a waiting writer has a place");
				self.queue.remove(&place);
			}
		}
		true
	}
}

#[cfg(test)]
mod test;
