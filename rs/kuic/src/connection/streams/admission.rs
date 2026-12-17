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
//!   granted something are woken. Equal-priority groups take turns even on partial grants.
//!   Within a group, a writer granted less than it asked for keeps its place ahead of those
//!   below. A grant is the writer's alone until it next polls, its stream ends, or its local scheduling
//!   deadline passes. A batch of ACKs or MAX_DATA frames can all precede the writer's next poll.

use std::{
	cmp::Reverse,
	collections::{BTreeMap, hash_map},
};

use rustc_hash::FxHashMap;

use crate::{Duration, Instant, StreamId};

/// Allow a local executor turn even under batched I/O. This bounds scheduling delay, not RTT.
const GRANT_TTL: Duration = Duration::from_millis(50);

/// Divides the send window into the headroom kept above a grouped writer with a single tier
/// above it.
const HEADROOM_SHARE: u64 = 16;

/// Tiers past which a lower writer keeps no more headroom: each tier adds half the last one's,
/// so the total stays under twice the first.
const MAX_DEPTH: usize = 8;

/// Stream priority is local to a group. Ungrouped streams share a queue above every group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rank {
	group: Option<(i64, usize)>,
	stream: i64,
}

impl Rank {
	pub(super) fn new(group: Option<(i64, usize)>, stream: i64) -> Self {
		Self { group, stream }
	}

	/// The headroom a writer of this rank leaves free for writers above it.
	///
	/// `base` is the headroom for one tier, and `above` counts the member group levels above
	/// this one's group, up to `cap`.
	pub(super) fn headroom(self, base: u64, above: impl FnOnce(i64, usize) -> usize) -> u64 {
		let Some((priority, _)) = self.group else { return 0 };
		if base == 0 {
			return 0;
		}
		// The ungrouped streams count as one tier above every group.
		let depth = 1 + above(priority, MAX_DEPTH - 1);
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

/// Ungrouped first, then descending group priority, then the oldest turn.
type Turn = (Option<Reverse<i64>>, u64);
/// Descending stream priority and FIFO within a group.
type Place = (Reverse<i64>, u64);

#[derive(Debug)]
struct Group {
	turn: Turn,
	writers: BTreeMap<Place, Waiting>,
}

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
	bytes: u64,
	/// Dated on the next drive with a fresh clock reading, including grants made by the application.
	deadline: Option<Instant>,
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
	/// One turn per nonempty group, regardless of how many streams it has waiting.
	turns: BTreeMap<Turn, Option<usize>>,
	groups: FxHashMap<Option<usize>, Group>,
	places: FxHashMap<StreamId, (Option<usize>, Place)>,
	/// Writers [`Blocked::Polled`].
	polled: usize,
	/// The writers woken and yet to poll.
	grants: FxHashMap<StreamId, Grant>,
	/// The sum of `grants`.
	granted: u64,
	/// Earliest expiry, or due immediately until a drive dates new grants. Taking a grant may
	/// leave an earlier check armed, so the write path never has to scan the remaining grants.
	check: Option<Instant>,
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
	pub(super) prior_turn: Option<u64>,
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
			prior_turn: None,
		}
	}

	/// Cut the grant of `id` to the `need` bytes its write can take, returning whether credit
	/// was freed, which passes on before the write rather than after.
	pub(super) fn trim(&mut self, id: StreamId, need: u64) -> bool {
		let Some(line) = &mut self.line else {
			return false;
		};
		let Some(grant) = line.grants.get_mut(&id) else {
			return false;
		};
		let excess = grant.bytes.saturating_sub(need);
		grant.bytes -= excess;
		line.granted -= excess;
		excess > 0
	}

	/// Wait in line for credit to write `demand` bytes, behind every writer of a higher rank.
	pub(super) fn wait(
		&mut self,
		id: StreamId,
		blocked: &mut Blocked,
		rank: Rank,
		demand: u64,
		prior_turn: Option<u64>,
	) {
		let line = self.line.get_or_insert_default();
		// A stream credit update may refresh an existing wait without a write poll.
		let prior_turn = prior_turn.or_else(|| line.turn(id, *blocked));
		if !line.unblock(id, blocked) {
			self.busy += 1;
		}
		line.seq += 1;
		line.insert(rank, line.seq, Waiting { id, demand }, prior_turn);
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

	/// The rank and stream of the first writer in line.
	pub(super) fn top(&self) -> Option<(Rank, StreamId)> {
		let line = self.line.as_ref()?;
		let (&(priority, _), &group) = line.turns.first_key_value()?;
		let (&(Reverse(stream), _), waiting) = line.groups[&group].writers.first_key_value()?;
		Some((
			Rank::new(priority.zip(group).map(|(p, index)| (p.0, index)), stream),
			waiting.id,
		))
	}

	/// Find the live waiter reserving the most headroom, skipping abandoned waits.
	pub(super) fn lowest_waiting(&self, mut live: impl FnMut(StreamId) -> bool) -> Option<Rank> {
		let line = self.line.as_ref()?;
		for (&(priority, _), &index) in line.turns.iter().rev() {
			let group = (priority?.0, index?);
			for (&(Reverse(stream), _), writer) in &line.groups[&index].writers {
				if live(writer.id) {
					return Some(Rank::new(Some(group), stream));
				}
			}
		}
		None
	}

	/// Grant the first writer in line, of `id`, up to `bytes` of what it asked for. It leaves the
	/// line only once that is met, so credit freed later tops it up before any writer below.
	pub(super) fn grant_top(&mut self, id: StreamId, blocked: &mut Blocked, bytes: u64) {
		let line = self.line.as_mut().expect("a writer is waiting");
		let (turn, index) = line.turns.pop_first().expect("a group is waiting");
		let group = line.groups.get_mut(&index).expect("a group is waiting");
		let mut top = group.writers.first_entry().expect("a writer is waiting");
		debug_assert_eq!(top.get().id, id);
		let bytes = bytes.min(top.get().demand);
		top.get_mut().demand -= bytes;
		if top.get().demand == 0 {
			top.remove();
			line.places.remove(&id);
			*blocked = Blocked::No;
			self.busy -= 1;
		}
		if group.writers.is_empty() {
			line.groups.remove(&index);
		} else {
			line.seq += 1;
			group.turn = (turn.0, line.seq);
			line.turns.insert(group.turn, index);
		}
		line.granted += bytes;
		// A writer granted credit can wait again before it polls, when its stream credit rises.
		match line.grants.entry(id) {
			// A top-up keeps the grant's age, so a writer that never polls still loses it
			hash_map::Entry::Occupied(mut grant) => grant.get_mut().bytes += bytes,
			hash_map::Entry::Vacant(grant) => {
				grant.insert(Grant { bytes, deadline: None });
				line.check = None;
				self.busy += 1;
			}
		}
	}

	/// Move the waiting writer of `id` to `rank`, keeping its age among equals.
	pub(super) fn rerank(&mut self, id: StreamId, rank: Rank) {
		let Some(line) = &mut self.line else {
			return;
		};
		let Some(&(index, place)) = line.places.get(&id) else {
			return;
		};
		if index == rank.group.map(|g| g.1) {
			let group = line.groups.get_mut(&index).unwrap();
			let waiting = group.writers.remove(&place).unwrap();
			let new = (Reverse(rank.stream), place.1);
			group.writers.insert(new, waiting);
			line.places.insert(id, (index, new));
		} else {
			let waiting = line.remove_writer(id);
			line.insert(rank, place.1, waiting, None);
		}
	}

	/// Move all writers together without changing their order within the group.
	pub(super) fn set_group_priority(&mut self, index: usize, priority: i64) {
		let Some(line) = &mut self.line else { return };
		let Some(group) = line.groups.get_mut(&Some(index)) else {
			return;
		};
		line.turns.remove(&group.turn);
		group.turn.0 = Some(Reverse(priority));
		line.turns.insert(group.turn, Some(index));
	}

	/// A partial grant keeps its own place in line. Only another writer needs a timer.
	pub(super) fn deadline(&self) -> Option<Instant> {
		let line = self.line.as_ref()?;
		if line.grants.is_empty() || line.places.is_empty() {
			return None;
		}
		if line.grants.len() == 1 && line.places.len() == 1 && line.grants.contains_key(&self.top()?.1) {
			return None;
		}
		// With no timestamp yet, ask the driver to run at the earliest possible instant.
		Some(line.check.unwrap_or(Instant::ZERO))
	}

	/// Date new grants and return expired credit. Top-ups never renew a grant.
	pub(super) fn settle(&mut self, now: Instant) -> bool {
		let Some(line) = &mut self.line else { return false };
		if line.grants.is_empty() || line.check.is_some_and(|at| at > now) {
			return false;
		}
		let before = line.grants.len();
		line.check = None;
		line.grants.retain(|_, grant| {
			let at = *grant.deadline.get_or_insert_with(|| now.saturating_add(GRANT_TTL));
			if at <= now {
				line.granted -= grant.bytes;
				return false;
			}
			line.check = Some(line.check.map_or(at, |next| next.min(at)));
			true
		});
		self.busy -= before - line.grants.len();
		before != line.grants.len()
	}

	/// End the wait of the writer of `id`, as its poll does.
	pub(super) fn end_wait(&mut self, id: StreamId, blocked: &mut Blocked) -> Option<u64> {
		let line = self.line.as_mut()?;
		let turn = line.turn(id, *blocked);
		if line.unblock(id, blocked) {
			self.busy -= 1;
		}
		turn
	}

	/// Woken writers retain their demand until the next poll, even after a full grant.
	pub(super) fn grantees(&self) -> impl Iterator<Item = StreamId> + '_ {
		self.line.iter().flat_map(|line| line.grants.keys().copied())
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
		self.line.as_ref().is_none_or(|line| line.turns.is_empty())
	}

	/// Whether some writer waits, in line or not.
	pub(super) fn any_blocked(&self) -> bool {
		self.line
			.as_ref()
			.is_some_and(|line| !line.turns.is_empty() || line.polled > 0)
	}

	/// Contract the place table after a burst of writers came and went.
	pub(super) fn shrink(&mut self) {
		if let Some(line) = &mut self.line {
			if line.groups.capacity() > line.groups.len().saturating_mul(4) {
				line.groups.shrink_to_fit();
			}
			if line.places.capacity() > line.places.len().saturating_mul(4) {
				line.places.shrink_to_fit();
			}
			if line.grants.capacity() > line.grants.len().saturating_mul(4) {
				line.grants.shrink_to_fit();
			}
		}
	}

	#[cfg(test)]
	pub(super) fn len(&self) -> usize {
		self.line.as_ref().map_or(0, |line| line.places.len() + line.polled)
	}

	/// Whether the writer of `id` holds a grant it has yet to poll for.
	pub(super) fn holds_grant(&self, id: StreamId) -> bool {
		self.line.as_ref().is_some_and(|line| line.grants.contains_key(&id))
	}
}

impl Line {
	fn turn(&self, id: StreamId, blocked: Blocked) -> Option<u64> {
		(blocked == Blocked::Waiting).then(|| self.groups[&self.places[&id].0].turn.1)
	}

	fn insert(&mut self, rank: Rank, age: u64, waiting: Waiting, prior_turn: Option<u64>) {
		let index = rank.group.map(|g| g.1);
		let group = self.groups.entry(index).or_insert_with(|| {
			self.seq += 1;
			let turn = (rank.group.map(|g| Reverse(g.0)), prior_turn.unwrap_or(self.seq));
			self.turns.insert(turn, index);
			Group {
				turn,
				writers: BTreeMap::new(),
			}
		});
		debug_assert_eq!(group.turn.0, rank.group.map(|g| Reverse(g.0)));
		let place = (Reverse(rank.stream), age);
		self.places.insert(waiting.id, (index, place));
		group.writers.insert(place, waiting);
	}

	fn remove_writer(&mut self, id: StreamId) -> Waiting {
		let (index, place) = self.places.remove(&id).expect("a waiting writer has a place");
		let group = self.groups.get_mut(&index).unwrap();
		let waiting = group.writers.remove(&place).unwrap();
		if group.writers.is_empty() {
			self.turns.remove(&group.turn);
			self.groups.remove(&index);
		}
		waiting
	}

	fn take_grant(&mut self, id: StreamId) -> Option<u64> {
		let grant = self.grants.remove(&id)?;
		self.granted -= grant.bytes;
		Some(grant.bytes)
	}

	/// End a writer's wait, returning whether it was waiting.
	fn unblock(&mut self, id: StreamId, blocked: &mut Blocked) -> bool {
		match std::mem::take(blocked) {
			Blocked::No => return false,
			Blocked::Polled => self.polled -= 1,
			Blocked::Waiting => {
				self.remove_writer(id);
			}
		}
		true
	}
}

#[cfg(test)]
mod test;
