//! Indexed wakes for group expiry, cache arrivals, and groups held across a route switch.
//!
//! The budget is judged on two clocks (see `TrackState::drifted`): media time, which only a
//! frame write advances, and the wall clock, which the cache pool's driver advances.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::time::Duration;

use super::Timestamp;

/// A track's parked group reads, indexed by the events that can expire them, so a frame
/// write or a group insert wakes only the reads whose verdict it could change.
///
/// A parked read goes stale once the live edge reaches its deadline: the group's end or the lowest
/// known timestamp above it, plus its budget. The edge only ever takes a timestamp some frame
/// write presented, so the write that crosses a deadline wakes the reads behind it and
/// nobody else. A group gaining its first frame wakes the reads parked down to the nearest
/// stamped group below it, past any empty groups, and the successor's abort is watched per group.
///
/// A parked read also goes stale once the wall clock reaches its successor's arrival plus
/// its budget. Nothing written moves that clock, so those reads park by instant and the
/// pool's driver releases them; see `cache::Track::watch_wall`.
///
/// A group held across a route switch parks in the serving copy's index the same way,
/// although that copy need not hold it; see `track::Consumer::poll_stale`.
///
/// Waking every parked read on every track change instead costs a backlog of N parked
/// reads N wakes per append: an audio backlog of ~800 one-frame groups pins a runtime.
pub(super) struct Wakes {
	/// The earliest parked deadline in floored micros, or `u64::MAX`, so a write that
	/// crosses nothing skips the lock.
	///
	/// Relaxed: a read registers before resolving the edge, under the group locks a
	/// write takes before it presents, so a write the read missed sees its deadline.
	earliest: AtomicU64,
	/// Whether either landing index has entries. Insertion checks this after raising
	/// `newest`, and a landing read sets it before reading `newest`, each across a SeqCst
	/// fence: whichever goes second sees the other, so a read registering without the
	/// track lock is either woken or sees the group. Held reads register under the track
	/// read lock, which orders them against insertion too. First-frame reveal holds only
	/// a track read lock and must always take the parked lock instead.
	landing_waiters: AtomicBool,
	/// Whether `parked.arrivals` has any entries, so insertions and skips avoid locking `parked`
	/// when no arrival waiters are registered.
	arrival_waiters: AtomicBool,
	/// The highest key a servable group ever landed at, or 0, so a read with nothing
	/// above it skips the track lock. Nothing landing and group 0 landing put no group
	/// above any read, so 0 serves both. Never lowered: a group that later fails or leaves
	/// only sends the read the slow way.
	newest: AtomicU64,
	/// The highest key upstream reported as its largest group, or 0: an edge that may convict a
	/// read before any group lands above it. Kept apart from `newest` since nothing landed.
	reported: AtomicU64,
	parked: kio::Lock<Parked>,
}

#[derive(Default)]
struct Parked {
	/// Reads by deadline, in floored micros: never later than the exact deadline, so a
	/// write that crosses one is never skipped. A read that returns or is dropped leaves its
	/// deadline behind, and distinct budgets never share one, so it is swept.
	deadlines: Swept<u64>,
	/// Reads by their group's key, woken when a group lands above them.
	landings: BTreeMap<u64, kio::WaiterList>,
	/// `landings` for groups held from another copy, also woken by their own group
	/// landing here. Kept apart because this track may never have held them, so falling
	/// below its oldest group does not end them; their readers leaving does.
	held: Swept<u64>,
	/// Exact cache arrivals, independent of the live edge and neighbouring groups.
	arrivals: Swept<u64>,
	/// Reads by wall-clock deadline, released by the pool's driver.
	wall: Swept<crate::clock::Instant>,
	/// The earliest `wall` deadline the pool was asked to release, so arming a later one
	/// skips the pool's lock.
	wall_armed: Option<crate::clock::Instant>,
}

/// The smallest index size worth sweeping.
const HELD_SWEEP_MIN: usize = 16;

/// The size at which an index of `len` lists next sweeps out the ones every reader has left:
/// twice what it holds, so each sweep is paid for by the keys added before it.
fn sweep_at(len: usize) -> usize {
	(len * 2).max(HELD_SWEEP_MIN)
}

/// An index of parked reads whose readers may leave without waking it, so it sweeps out
/// the lists every reader has left once it doubles: parking N reads costs O(N), not O(N²).
/// Swept on registration rather than on wake, which every insert or write takes.
struct Swept<K> {
	lists: BTreeMap<K, kio::WaiterList>,
	/// The `lists` size that sweeps next.
	sweep: usize,
}

impl<K> Default for Swept<K> {
	fn default() -> Self {
		Self {
			lists: BTreeMap::new(),
			sweep: 0,
		}
	}
}

impl<K: Ord> Swept<K> {
	/// Park `waiter` under `key`, first sweeping the departed lists if the index doubled.
	fn register(&mut self, key: K, waiter: &kio::Waiter) {
		if self.lists.len() >= self.sweep {
			self.lists.retain(|_, list| !list.is_empty());
			self.sweep = sweep_at(self.lists.len());
		}
		self.lists.entry(key).or_default().register(waiter);
	}

	/// The index was drained: bring its next sweep down to match, so what it can hold of
	/// departed readers follows what it holds now rather than its peak. Only ever down: a
	/// drain that raised it could keep pace with the departed keys and never sweep them.
	fn drained(&mut self) {
		self.sweep = self.sweep.min(sweep_at(self.lists.len()));
	}
}

impl Default for Wakes {
	fn default() -> Self {
		Self {
			earliest: AtomicU64::new(u64::MAX),
			landing_waiters: AtomicBool::new(false),
			arrival_waiters: AtomicBool::new(false),
			newest: AtomicU64::new(0),
			reported: AtomicU64::new(0),
			parked: kio::Lock::default(),
		}
	}
}

impl Wakes {
	/// A frame write left its group presenting up to `latest`: wake the reads it expires.
	pub(super) fn presented(&self, latest: Timestamp) {
		// A group key presents nothing in time.
		let Some(at) = presented_micros(latest) else {
			return;
		};
		if at < self.earliest.load(Ordering::Relaxed) {
			return;
		}
		let mut woken = Vec::new();
		{
			let mut parked = self.parked.lock();
			while let Some(entry) = parked.deadlines.lists.first_entry()
				&& *entry.key() <= at
			{
				woken.push(entry.remove());
			}
			let earliest = parked.deadlines.lists.first_key_value().map_or(u64::MAX, |(at, _)| *at);
			self.earliest.store(earliest, Ordering::Relaxed);
			parked.deadlines.drained();
		}
		woken.iter_mut().for_each(kio::WaiterList::wake);
	}

	/// Park `waiter` until the edge reaches `reach` plus `budget`.
	pub(super) fn watch_deadline(&self, reach: Timestamp, budget: Duration, waiter: &kio::Waiter) {
		if let Some(deadline) = deadline(reach, budget) {
			self.watch_micros(deadline, waiter);
		}
	}

	/// Park `waiter` until the edge reaches `deadline`, as [`deadline`] floors it.
	pub(super) fn watch_micros(&self, deadline: u64, waiter: &kio::Waiter) {
		// A sweep may leave `earliest` below every deadline left, which only costs the next
		// write the lock: `presented` recomputes it.
		let mut parked = self.parked.lock();
		parked.deadlines.register(deadline, waiter);
		self.earliest.fetch_min(deadline, Ordering::Relaxed);
	}

	/// Park `waiter` until the wall clock reaches `at`. When `at` is earlier than any
	/// deadline the pool already releases for this track, so the caller asks it to, returns
	/// `Some` of the one it replaces.
	pub(super) fn watch_wall(
		&self,
		at: crate::clock::Instant,
		waiter: &kio::Waiter,
	) -> Option<Option<crate::clock::Instant>> {
		let mut parked = self.parked.lock();
		// A swept deadline may stay armed with the pool, which then releases nothing.
		parked.wall.register(at, waiter);
		if parked.wall_armed.is_some_and(|armed| armed <= at) {
			return None;
		}
		Some(parked.wall_armed.replace(at))
	}

	/// The wall-clock deadline the pool releases for this track next.
	pub(super) fn wall_armed(&self) -> Option<crate::clock::Instant> {
		self.parked.lock().wall_armed
	}

	/// The wall clock reached `now`: wake the reads due by then, returning the earliest
	/// deadline left for the pool to release next.
	pub(super) fn release_wall(&self, now: crate::clock::Instant) -> Option<crate::clock::Instant> {
		let mut woken = Vec::new();
		let next = {
			let mut parked = self.parked.lock();
			while let Some(entry) = parked.wall.lists.first_entry()
				&& *entry.key() <= now
			{
				woken.push(entry.remove());
			}
			parked.wall_armed = parked.wall.lists.first_key_value().map(|(at, _)| *at);
			parked.wall.drained();
			parked.wall_armed
		};
		woken.iter_mut().for_each(kio::WaiterList::wake);
		next
	}

	/// A servable group was inserted at `key`: returns whether a landing read may be
	/// parked for it to wake.
	pub(super) fn land(&self, key: u64) -> bool {
		self.newest.fetch_max(key, Ordering::Relaxed);
		// Pairs with the fence in `watch_landing`.
		fence(Ordering::SeqCst);
		self.landing_waiters.load(Ordering::Relaxed)
	}

	/// Upstream reported group `key` as its largest: wake the reads below it, whose verdict no
	/// longer waits on a group landing.
	pub(super) fn report_edge(&self, key: u64) {
		self.reported.fetch_max(key, Ordering::Relaxed);
		// Pairs with the fence in `watch_landing`.
		fence(Ordering::SeqCst);
		if !self.landing_waiters.load(Ordering::Relaxed) {
			return;
		}
		let mut woken = Vec::new();
		{
			let mut parked = self.parked.lock();
			let parked = &mut *parked;
			while let Some(entry) = parked.landings.first_entry()
				&& *entry.key() < key
			{
				woken.push(entry.remove());
			}
			while let Some(entry) = parked.held.lists.first_entry()
				&& *entry.key() <= key
			{
				woken.push(entry.remove());
			}
			parked.held.drained();
			self.landing_waiters.store(
				!parked.landings.is_empty() || !parked.held.lists.is_empty(),
				Ordering::Relaxed,
			);
		}
		woken.iter_mut().for_each(kio::WaiterList::wake);
	}

	/// Park `waiter` until a group lands above `key` or upstream reports one there, returning
	/// whether either already has. Needs no track lock: one coming after it either wakes
	/// `waiter` or is seen.
	///
	/// `false` means no servable group ever landed above `key` and upstream named none, so it
	/// has no successor and neither of the budget's clocks can convict it yet.
	pub(super) fn watch_landing(&self, key: u64, waiter: &kio::Waiter) -> bool {
		{
			let mut parked = self.parked.lock();
			parked.landings.entry(key).or_default().register(waiter);
			self.landing_waiters.store(true, Ordering::Relaxed);
		}
		// Pairs with the fences in `land` and `report_edge`.
		fence(Ordering::SeqCst);
		self.newest.load(Ordering::Relaxed) > key || self.reported.load(Ordering::Relaxed) > key
	}

	/// Park `waiter`, holding group `key` from another copy, until it or a group
	/// above it lands.
	pub(super) fn watch_held(&self, key: u64, waiter: &kio::Waiter) {
		let mut parked = self.parked.lock();
		parked.held.register(key, waiter);
		self.landing_waiters.store(true, Ordering::Relaxed);
	}

	/// Park until this exact group is cached, or a declared boundary excludes it.
	pub(super) fn watch_arrival(&self, key: u64, waiter: &kio::Waiter) {
		let mut parked = self.parked.lock();
		parked.arrivals.register(key, waiter);
		self.arrival_waiters.store(true, Ordering::Relaxed);
	}

	/// Wake only cache arrivals whose outcome this insertion or boundary changes.
	pub(super) fn arrived(&self, groups: impl std::ops::RangeBounds<u64>) {
		if !self.arrival_waiters.load(Ordering::Relaxed) {
			return;
		}
		let groups = (groups.start_bound().cloned(), groups.end_bound().cloned());
		let mut woken = Vec::new();
		{
			let mut parked = self.parked.lock();
			while let Some(at) = parked.arrivals.lists.range(groups).next().map(|(at, _)| *at) {
				woken.extend(parked.arrivals.lists.remove(&at));
			}
			parked.arrivals.drained();
			if parked.arrivals.lists.is_empty() {
				self.arrival_waiters.store(false, Ordering::Relaxed);
			}
		}
		woken.iter_mut().for_each(kio::WaiterList::wake);
	}

	/// A servable group landed at `key`, so it succeeds every read from `below`, the
	/// nearest servable group beneath it, up, and continues a held group of its own
	/// key. Reads below `oldest`, the first group still cached, can no longer expire
	/// and are forgotten; held groups are not.
	pub(super) fn landed(&self, below: Option<u64>, key: u64, oldest: u64) {
		let mut woken = Vec::new();
		{
			let mut parked = self.parked.lock();
			let parked = &mut *parked;
			while let Some(entry) = parked.landings.first_entry()
				&& *entry.key() < oldest
			{
				entry.remove();
			}
			let from = below.unwrap_or(0);
			while let Some(at) = parked.landings.range(from..key).next().map(|(at, _)| *at) {
				woken.extend(parked.landings.remove(&at));
			}
			while let Some(at) = parked.held.lists.range(from..=key).next().map(|(at, _)| *at) {
				woken.extend(parked.held.lists.remove(&at));
			}
			parked.held.drained();
			self.landing_waiters.store(
				!parked.landings.is_empty() || !parked.held.lists.is_empty(),
				Ordering::Relaxed,
			);
		}
		woken.iter_mut().for_each(kio::WaiterList::wake);
	}

	/// Wake every parked read, for a change that moves every budget at once.
	pub(super) fn wake_all(&self) {
		let parked = {
			let mut parked = self.parked.lock();
			self.earliest.store(u64::MAX, Ordering::Relaxed);
			self.landing_waiters.store(false, Ordering::Relaxed);
			std::mem::take(&mut *parked)
		};
		let lists = parked
			.deadlines
			.lists
			.into_values()
			.chain(parked.landings.into_values());
		let lists = lists
			.chain(parked.held.lists.into_values())
			.chain(parked.wall.lists.into_values())
			.chain(parked.arrivals.lists.into_values());
		for mut list in lists {
			list.wake();
		}
	}
}

/// Where the edge convicts a group reaching `reach` under `budget`, in floored micros: never
/// later than the exact deadline. `None` when no timestamp reaches it.
pub(super) fn deadline(reach: Timestamp, budget: Duration) -> Option<u64> {
	let reach = reach.as_micros().ok()?;
	let deadline = micros(reach).saturating_add(micros(budget.as_micros()));
	(deadline != u64::MAX).then_some(deadline)
}

/// `timestamp` in floored micros, as [`Wakes::presented`] compares it with each deadline.
pub(super) fn presented_micros(timestamp: Timestamp) -> Option<u64> {
	timestamp.as_micros().ok().map(micros)
}

/// Saturate a microsecond count into a deadline key.
fn micros(value: u128) -> u64 {
	value.try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
impl Wakes {
	/// How many media and wall-clock deadlines are indexed, live or not.
	pub(super) fn deadlines_indexed(&self) -> (usize, usize) {
		let parked = self.parked.lock();
		(parked.deadlines.lists.len(), parked.wall.lists.len())
	}
}

#[cfg(test)]
mod test;
