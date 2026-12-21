use std::{
	cmp::Ordering,
	collections::BTreeSet,
	task::{Poll, Waker},
};

use slab::Slab;

use crate::track::Order;

// Hybrid priority queue that provides strict priority ordering for the top 255 items.
//
// Design:
// - Top 255 items are stored in a sorted Vec where index maps directly to priority (0 = highest)
// - Items beyond 255 go into a BTreeSet overflow and all report u8::MAX
// - On insert: binary search into Vec if room, else check if higher priority than lowest in Vec
// - On remove from Vec: pop highest priority item from overflow to backfill
// - On remove from overflow: remove its priority-and-id key in O(log n)
//
// Priority ordering: higher track value = higher priority, then the publisher's priority,
// then subscription, then group key in that subscription's own direction.

/// A group stream's rank: its subscription's track priority, the publisher's priority for
/// the track, the subscription it belongs to, its group key in that subscription's
/// [`Order`], and the first object it carries.
///
/// Higher `track` always wins, and a higher `publisher` breaks a tie between two
/// subscriptions at the same `track`, so hang audio goes ahead of video when a subscriber
/// asks for both at one priority. `group` breaks ties only *within* one `subscribe`:
/// newest first by default, so a congested track sheds its backlog rather than its live
/// edge, or oldest first for an ascending subscription draining one.
///
/// Scoping the tie-break to a subscription is what keeps group key from deciding
/// between tracks. The draft gives that job to `Priority` alone, so a session carrying
/// two tracks at equal priority interleaves them rather than draining one first.
///
/// `start` only splits two streams of one group: the one starting earlier goes first,
/// since the rest of a group is undecodable without its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Priority {
	track: i8,
	publisher: i8,
	subscribe: u64,
	order: Order,
	group: u64,
	start: u64,
}

impl Priority {
	/// Rank a group for transmission: the newest group of a track transmits first.
	pub fn new(track: i8, subscribe: u64, group: u64) -> Self {
		Self {
			track,
			publisher: 0,
			subscribe,
			order: Order::Descending,
			group,
			start: 0,
		}
	}

	/// Break a tie between subscriptions at the same track priority by the publisher's.
	pub fn with_publisher(mut self, publisher: i8) -> Self {
		self.publisher = publisher;
		self
	}

	/// Rank groups of the same subscription in `order` instead.
	pub fn with_order(mut self, order: Order) -> Self {
		self.order = order;
		self
	}

	/// Rank a stream that starts at object `start` of its group, behind any earlier start.
	pub fn with_start(mut self, start: u64) -> Self {
		self.start = start;
		self
	}
}

impl Ord for Priority {
	fn cmp(&self, other: &Self) -> Ordering {
		// Reverse ordering so highest priority sorts first (index 0)
		other
			.track
			.cmp(&self.track)
			.then(other.publisher.cmp(&self.publisher))
			// Which subscription wins a priority tie is arbitrary, but it has to be
			// stable and independent of either one's direction. The older (lower id)
			// subscription goes first.
			.then(self.subscribe.cmp(&other.subscribe))
			// Only an update in flight leaves one subscription's groups in two orders, and
			// keeping the two apart keeps the comparison total meanwhile.
			.then((self.order == Order::Ascending).cmp(&(other.order == Order::Ascending)))
			// The subscription's own direction: newest first sheds a congested backlog
			// rather than the live edge, oldest first drains it.
			.then(match self.order {
				Order::Descending => other.group.cmp(&self.group),
				Order::Ascending => self.group.cmp(&other.group),
			})
			// Two streams of one group, such as a joining prefix beside the live rest: the
			// earlier objects first, whatever the order.
			.then(self.start.cmp(&other.start))
	}
}

impl PartialOrd for Priority {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// A stream's send order within its subscription's send group, where higher goes first.
///
/// The [`Priority`] ranking minus the parts the group itself carries: the group key in
/// the subscription's `order`, then a group's first stream ahead of a later `start` in the
/// same group. The low bit only splits a stream from the start of its group (`start == 0`)
/// from the rest, which is the joining prefix beside the live stream; any other two streams
/// of one group share. Keys are wire varints below 2^62, so doubling one fits.
pub fn in_group(group: u64, start: u64, order: Order) -> i64 {
	let group = i64::try_from(group).unwrap_or(i64::MAX).saturating_mul(2);
	let group = match order {
		Order::Descending => group,
		Order::Ascending => -group,
	};
	group.saturating_add(i64::from(start == 0))
}

/// A subscription's send group priority: its subscriber priority, then the publisher's.
///
/// Packed so the subscriber's always dominates, exactly as [`Priority`] ranks them.
pub fn group(subscriber: i8, publisher: i8) -> i64 {
	i64::from(subscriber) * 256 + i64::from(publisher)
}

#[derive(Debug, Clone)]
struct PriorityItem {
	id: usize,
	priority: Priority,
}

impl PartialEq for PriorityItem {
	fn eq(&self, other: &Self) -> bool {
		self.priority == other.priority && self.id == other.id
	}
}

impl Eq for PriorityItem {}

impl PartialOrd for PriorityItem {
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for PriorityItem {
	fn cmp(&self, other: &Self) -> Ordering {
		self.priority.cmp(&other.priority).then(self.id.cmp(&other.id))
	}
}

// One lock for the whole queue, and the wakes are the entries' own business, so this
// is `kio::Lock` rather than a watch channel: there is no single "the state changed"
// event to publish. A reorder shifts a run of entries but changes the rank of only
// some of them, and each entry wakes its own group when its rank actually moves.
#[derive(Clone)]
pub struct PriorityQueue {
	state: kio::Lock<PriorityState>,
}

impl Default for PriorityQueue {
	fn default() -> Self {
		Self {
			state: kio::Lock::new(PriorityState::default()),
		}
	}
}

impl PriorityQueue {
	// TODO Implement some sort of round robin between tracks with the same priority.
	pub fn insert(&self, priority: Priority) -> PriorityHandle {
		self.lock().insert(priority, self.clone())
	}

	/// Lock the queue for a mutation, waking whatever it reranked once the lock is back
	/// open. Every caller goes through this, so a rerank can't leave a group parked.
	fn lock(&self) -> Guard<'_> {
		Guard {
			lock: &self.state,
			state: Some(self.state.lock()),
		}
	}
}

/// A locked queue whose drop wakes the groups the mutation reranked.
///
/// The wake has to happen with the lock open. A [`Waker`] is allowed to poll its task
/// inline, and that task's first move is [`PriorityHandle::poll_next`], which takes this
/// same non-reentrant lock. kio's own channels drain before waking for the same reason.
struct Guard<'a> {
	lock: &'a kio::Lock<PriorityState>,
	// An Option so the lock can be released before the wakers run.
	state: Option<kio::LockGuard<'a, PriorityState>>,
}

impl Drop for Guard<'_> {
	fn drop(&mut self) {
		let mut state = self.state.take().expect("guard already dropped");
		if state.pending.is_empty() {
			return;
		}

		let mut pending = std::mem::take(&mut state.pending);
		drop(state);

		for waker in pending.drain(..) {
			waker.wake();
		}

		// Hand the buffer back so the next reorder reuses its capacity.
		self.lock.lock().pending = pending;
	}
}

impl std::ops::Deref for Guard<'_> {
	type Target = PriorityState;

	fn deref(&self) -> &Self::Target {
		self.state.as_ref().expect("guard already dropped")
	}
}

impl std::ops::DerefMut for Guard<'_> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.state.as_mut().expect("guard already dropped")
	}
}

const MAX_VEC_SIZE: usize = 255;

enum Location {
	Vec(usize), // Index in the sorted vec
	Overflow,   // In the overflow set
}

struct PriorityEntry {
	location: Location,
	priority: Priority,
	/// The rank this entry last published, so a reorder that shifts an entry without
	/// changing its rank wakes nobody.
	rank: u8,
	/// The group serving this entry, parked until its rank moves. One waker rather than
	/// a `kio::WaiterList`, because exactly one `GroupServe` ever polls an entry, and a
	/// `kio::Producer` per queued group would be an allocation and a second mutex each.
	waker: Option<Waker>,
}

#[derive(Default)]
struct PriorityState {
	// Sorted vec for top 255 items (index 0 = highest priority)
	vec: Vec<PriorityItem>,
	// Sorted overflow items, so arbitrary removal and promoting the highest-ranked
	// item are both O(log n).
	overflow: BTreeSet<PriorityItem>,
	// Track location and priority for each reusable ID.
	entries: Slab<PriorityEntry>,
	// Wakers the mutation in progress pulled out, woken by `Guard::drop` once the lock
	// is open. Kept here so its capacity survives across reorders.
	pending: Vec<Waker>,
}

impl PriorityState {
	pub fn insert(&mut self, priority: Priority, myself: PriorityQueue) -> PriorityHandle {
		let id = self.entries.insert(PriorityEntry {
			location: Location::Overflow,
			priority,
			rank: u8::MAX,
			waker: None,
		});
		self.place(PriorityItem { id, priority });

		PriorityHandle {
			id,
			track: priority.track,
			order: priority.order,
			seen: u8::MAX,
			queue: myself,
		}
	}

	fn update_indices_from(&mut self, start: usize) {
		for (idx, item) in self.vec.iter().enumerate().skip(start) {
			Self::update_location(&mut self.entries, &mut self.pending, item.id, Location::Vec(idx));
		}
	}

	/// Move an entry, queueing its group for a wake if that changed the rank it reports.
	///
	/// Takes the fields rather than `&mut self` so a shift can walk `vec` while writing
	/// through `entries`. A reorder moves a run of entries and only queues the ones whose
	/// rank lands somewhere new, which is what keeps a shift from re-polling the session's
	/// every stream machine.
	fn update_location(entries: &mut Slab<PriorityEntry>, pending: &mut Vec<Waker>, id: usize, location: Location) {
		let entry = entries.get_mut(id).expect("item not in entries");
		entry.location = location;

		let rank = Self::rank_of(&entry.location);
		if entry.rank != rank {
			entry.rank = rank;
			pending.extend(entry.waker.take());
		}
	}

	fn rank_of(location: &Location) -> u8 {
		match location {
			Location::Vec(idx) => (*idx).try_into().unwrap_or(u8::MAX),
			Location::Overflow => u8::MAX,
		}
	}

	fn rank(&self, id: usize) -> u8 {
		Self::rank_of(&self.entries.get(id).expect("item not in entries").location)
	}

	// Place an item into vec or overflow based on its priority, updating the entry
	// location and waking whatever that reranked. The item's id must already be present
	// in `self.entries`; the entry's location is overwritten here.
	fn place(&mut self, item: PriorityItem) {
		let id = item.id;
		self.entries[id].priority = item.priority;

		if self.vec.len() < MAX_VEC_SIZE {
			// Note: Ord is reversed (higher priority = "less than"), so `top < item`
			// means `top` has higher priority. If an overflow item outranks the one
			// we're placing, swap them so the higher-priority item lands in vec.
			// This case only arises via a re-rank: a fresh insert can't reach
			// here with non-empty overflow because the invariant "every overflow
			// item has lower priority than every vec item" is maintained on insert.
			if let Some(top) = self.overflow.first()
				&& *top < item
			{
				let promoted = self.overflow.pop_first().unwrap();
				assert!(self.overflow.insert(item));
				Self::update_location(&mut self.entries, &mut self.pending, id, Location::Overflow);

				let insert_pos = self.vec.binary_search(&promoted).unwrap_or_else(|pos| pos);
				let promoted_id = promoted.id;
				self.vec.insert(insert_pos, promoted);
				Self::update_location(
					&mut self.entries,
					&mut self.pending,
					promoted_id,
					Location::Vec(insert_pos),
				);
				self.update_indices_from(insert_pos + 1);
				return;
			}

			let insert_pos = self.vec.binary_search(&item).unwrap_or_else(|pos| pos);
			self.vec.insert(insert_pos, item);
			Self::update_location(&mut self.entries, &mut self.pending, id, Location::Vec(insert_pos));
			self.update_indices_from(insert_pos + 1);
			return;
		}

		// Note: Ord is reversed for sorting (higher priority = "less than"),
		// so item > lowest_in_vec means item has lower priority than the tail.
		let lowest_in_vec = self.vec.last().unwrap();
		if item > *lowest_in_vec {
			assert!(self.overflow.insert(item));
			Self::update_location(&mut self.entries, &mut self.pending, id, Location::Overflow);
			return;
		}

		// Higher priority than the tail of vec: demote the tail into overflow.
		let removed = self.vec.pop().unwrap();
		let removed_id = removed.id;
		assert!(self.overflow.insert(removed));
		Self::update_location(&mut self.entries, &mut self.pending, removed_id, Location::Overflow);

		let insert_pos = self.vec.binary_search(&item).unwrap_or_else(|pos| pos);
		self.vec.insert(insert_pos, item);
		Self::update_location(&mut self.entries, &mut self.pending, id, Location::Vec(insert_pos));
		self.update_indices_from(insert_pos + 1);
	}

	// Pull an item out of vec/overflow, returning it. The slab entry is left in place;
	// callers must either drop it (true removal) or call `place` again (reinsertion).
	fn extract(&mut self, id: usize) -> PriorityItem {
		let location = &self.entries.get(id).expect("item not in entries").location;

		match location {
			Location::Vec(idx) => {
				let idx = *idx;
				let item = self.vec.remove(idx);
				self.update_indices_from(idx);
				item
			}
			Location::Overflow => {
				let priority = self.entries[id].priority;
				self.overflow
					.take(&PriorityItem { id, priority })
					.expect("item not found in overflow set")
			}
		}
	}

	/// Change one item's track priority and order, leaving the rest of its rank alone.
	fn steer(&mut self, id: usize, track: i8, order: Order) {
		let mut item = self.extract(id);
		item.priority.track = track;
		item.priority.order = order;
		self.place(item);
	}

	fn remove(&mut self, id: usize) {
		let was_in_vec = matches!(
			self.entries.get(id).map(|entry| &entry.location),
			Some(Location::Vec(_))
		);
		self.extract(id);
		self.entries.remove(id);

		// If we removed from vec, promote the highest-priority overflow item to backfill.
		// The overflow item still has lower priority than every existing vec entry, so it
		// belongs at the tail and the vec stays sorted.
		if was_in_vec && let Some(overflow_item) = self.overflow.pop_first() {
			let overflow_id = overflow_item.id;
			self.vec.push(overflow_item);
			let tail = self.vec.len() - 1;
			Self::update_location(&mut self.entries, &mut self.pending, overflow_id, Location::Vec(tail));
		}
	}
}

pub struct PriorityHandle {
	id: usize,
	/// This item's track priority and order, the only parts of its rank a handle owns;
	/// the rest is fixed when the item is queued.
	track: i8,
	order: Order,
	/// Last value observed via [`current`](Self::current)/[`next`](Self::next), so
	/// `next` fires only on a real change.
	seen: u8,
	queue: PriorityQueue,
}

impl Drop for PriorityHandle {
	fn drop(&mut self) {
		self.queue.lock().remove(self.id);
	}
}

impl PriorityHandle {
	pub fn current(&mut self) -> u8 {
		let rank = self.queue.state.lock().rank(self.id);
		self.seen = rank;
		rank
	}

	/// A queue rank as a transport send order, where HIGHER values are transmitted
	/// first (the W3C `sendOrder` / quinn convention, and the model's
	/// `Range::priority` semantics). The queue rank is the opposite
	/// (0 = most urgent), so this is the one place the two conventions meet; every
	/// other rank this handle hands out stays in the queue's own direction.
	pub fn send_order_of(rank: u8) -> u8 {
		u8::MAX - rank
	}

	/// This item's current rank as a send order.
	pub fn send_order(&mut self) -> u8 {
		Self::send_order_of(self.current())
	}

	/// Observe the rank and wake on its next change, including while waiting for stream credit.
	pub fn watch(&mut self, waiter: &kio::Waiter) -> u8 {
		// A plain read lock: parking stores a waker, which is not a rerank, so nothing
		// here can queue a wake and the `Guard` would have nothing to do.
		let mut state = self.queue.state.lock();
		let entry = state.entries.get_mut(self.id).expect("item not in entries");

		let waker = waiter.waker();
		if !entry.waker.as_ref().is_some_and(|parked| parked.will_wake(waker)) {
			entry.waker = Some(waker.clone());
		}
		self.seen = entry.rank;
		entry.rank
	}

	/// Poll for a rank change since the last observed value.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<u8> {
		let last = self.seen;
		match self.watch(waiter) {
			rank if rank != last => Poll::Ready(rank),
			_ => Poll::Pending,
		}
	}

	#[cfg(test)]
	pub async fn next(&mut self) -> u8 {
		kio::wait(|waiter| self.poll_next(waiter)).await
	}

	/// Change this item's track priority and order and re-sort the queue, returning its
	/// new rank. No-op if neither changed.
	pub fn steer(&mut self, track: i8, order: Order) -> u8 {
		if self.track == track && self.order == order {
			return self.current();
		}
		self.track = track;
		self.order = order;

		let rank = {
			let mut state = self.queue.lock();
			state.steer(self.id, track, order);
			state.rank(self.id)
		};

		self.seen = rank;
		rank
	}
}

/// The receive priority of a control stream, kept over every other stream when the
/// receive window fills: nothing downstream proceeds without it, and it is small.
pub const RECV_CONTROL: i64 = i64::MAX;

/// The receive priority of a stream not yet identified, the transport's default, kept until
/// a group stream's header is read: above every group stream, since it holds at most a
/// header's bytes, and stopping it before then hides which group it carried.
#[allow(
	dead_code,
	reason = "transport default receive priority documented alongside RECV_CONTROL and RECV_PARKED"
)]
pub const RECV_UNIDENTIFIED: i64 = 0;

/// The receive priority of a group stream held unread until a control message says how to
/// read it, such as its subscription's TRACK_INFO: below every other stream, so a full
/// receive window stops it first and the control message it waits on still gets credit.
pub const RECV_PARKED: i64 = i64::MIN;

/// The receive priority of a group stream: always below a control stream or an
/// unidentified one, ranked by its subscription's `priority` and then its `order`, like the
/// sender ranks it. A [`Order::Descending`] subscription gives up its oldest group first,
/// since a live track that falls behind skips to its newest anyway; an [`Order::Ascending`]
/// one drains a backlog in key, so its newest group goes first.
pub fn recv_group(priority: i8, key: u64, order: Order) -> i64 {
	// Keys are starts, which pass 2^48 on a fine timescale (nanoseconds since an epoch), so
	// only their low 48 bits rank, keeping the band negative: groups in flight together
	// start close together, so they keep their order except across one wrap every 2^48
	// units, where saturating would tie every later group instead.
	const KEY: u32 = 48;
	const MAX: i64 = (1 << KEY) - 1;
	let key = (key & MAX as u64) as i64;
	let kept = match order {
		Order::Descending => key,
		Order::Ascending => MAX - key,
	};
	i64::MIN / 2 + (i64::from(priority) << KEY) + kept
}

#[cfg(test)]
#[path = "priority/tests.rs"]
mod tests;
