//! A limit on the memory producers hold, shared between them.
//!
//! A [`Budget`] has one total for every producer using it. Each [`Group`] the caller names gets a
//! share of that total, and each producer in the group gets a share of the group's. A producer
//! waits for room in all three, so one that is at its share never uses up another's.
//!
//! ```
//! use moq_archive::producer::{Config, budget::{Budget, Limits}};
//!
//! # fn example() -> moq_archive::Result<()> {
//! const MIB: u64 = 1024 * 1024;
//! let limits = Limits::new(1024 * MIB).with_group(256 * MIB).with_producer(64 * MIB);
//! let budget = Budget::new(limits)?;
//!
//! // Every producer recording for "studio" shares its 256 MiB.
//! let config = Config::default().with_budget(budget.group("studio"));
//! # let _ = config;
//! # Ok(())
//! # }
//! # example().unwrap();
//! ```
//!
//! # What is charged
//!
//! A frame is charged before its payload is read, and stays charged until the PUT of the object
//! holding it settles. So are the table slots allocated for it and for frames yet to come. An object read back from the store, to refresh or resume it, is charged
//! before its GET until it is stored again or dropped. Groups the source skipped are charged
//! while they wait to be stored.
//!
//! A track that finds no room first stores the object it is building, and waits only once it holds
//! nothing, so tracks never wait on each other's half-built objects. Waiting is first come, first
//! served within each share. What a waiting track has yet to read stays in the source's cache,
//! which may evict it, and the recording then has a gap there. A track holds an unfinished object
//! for up to [`Config::flush`](super::Config::flush), so that also bounds how long others wait for it.
//!
//! The few small fields each track keeps, such as its keys and `.info`, are not charged. Nor is the
//! copy made while an object is encoded, which exists only within one poll.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::task::Poll;

use super::track::CEILING;
use crate::{Error, Result};

/// The smallest share: one object at its largest, a little over 32 MiB, which also fits the largest
/// frame MoQ carries. A smaller share could never admit it.
pub const MIN: u64 = CEILING as u64;

/// How many bytes each share of a [`Budget`] holds.
///
/// Every one must be at least [`MIN`]. The shares may add up to more than the total, which then
/// makes producers wait on each other once enough of them are busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Every producer using the budget, together.
	pub total: u64,
	/// The producers of each [`Group`], together.
	pub group: u64,
	/// Each producer.
	pub producer: u64,
}

impl Limits {
	/// Hold at most `total` bytes, in any group and producer.
	pub fn new(total: u64) -> Self {
		Self {
			total,
			group: total,
			producer: total,
		}
	}

	/// Set [`group`](Self::group).
	pub fn with_group(mut self, group: u64) -> Self {
		self.group = group;
		self
	}

	/// Set [`producer`](Self::producer).
	pub fn with_producer(mut self, producer: u64) -> Self {
		self.producer = producer;
		self
	}
}

/// A limit on the bytes every [`Producer`](super::Producer) using it holds; see the [module docs](self).
///
/// Clones share the same limit.
#[derive(Clone, Debug)]
pub struct Budget {
	shared: Arc<Shared>,
}

/// A named group's share of a [`Budget`], for [`Config::with_budget`](super::Config::with_budget).
///
/// Each producer given one takes its own share of the group's.
#[derive(Clone, Debug)]
pub struct Group {
	level: Arc<Level>,
}

impl Budget {
	/// A budget holding at most `limits`. Fails with [`Error::Budget`] when one is below [`MIN`].
	pub fn new(limits: Limits) -> Result<Self> {
		let Limits { total, group, producer } = limits;
		for share in [total, group, producer] {
			if share < MIN {
				return Err(Error::Budget(share));
			}
		}
		let mut ledger = Ledger::default();
		ledger.open(TOTAL, None, total);
		Ok(Self {
			shared: Arc::new(Shared {
				limits,
				state: kio::Mutex::new(State {
					ledger,
					next: TOTAL + 1,
					waiting: HashMap::new(),
					groups: HashMap::new(),
				}),
			}),
		})
	}

	/// The share of the group called `name`: the same one for every call while a [`Group`] or a
	/// producer of it is left.
	pub fn group(&self, name: impl Into<String>) -> Group {
		let name = name.into();
		let mut state = self.shared.state.lock();
		// One whose last handle is being dropped no longer upgrades, and is replaced.
		if let Some(level) = state.groups.get(&name).and_then(std::sync::Weak::upgrade) {
			drop(state);
			return Group { level };
		}
		let id = state.open(TOTAL, self.shared.limits.group);
		let level = Arc::new(Level {
			id,
			name: Some(name.clone()),
			shared: self.shared.clone(),
			_parent: None,
		});
		state.groups.insert(name, Arc::downgrade(&level));
		drop(state);
		Group { level }
	}

	/// The bytes charged now to every producer together, never more than [`Limits::total`].
	pub fn used(&self) -> u64 {
		self.shared.state.lock().ledger.used(TOTAL)
	}
}

/// The level of the whole budget, which every group is a child of.
const TOTAL: u64 = 0;

#[derive(Debug)]
struct Shared {
	limits: Limits,
	state: kio::Mutex<State>,
}

#[derive(Debug)]
struct State {
	ledger: Ledger,
	/// The next level or ticket.
	next: u64,
	/// The task behind each ticket still waiting.
	waiting: HashMap<u64, kio::WaiterList>,
	groups: HashMap<String, std::sync::Weak<Level>>,
}

impl State {
	fn id(&mut self) -> u64 {
		let id = self.next;
		self.next += 1;
		id
	}

	fn open(&mut self, parent: u64, limit: u64) -> u64 {
		let id = self.id();
		self.ledger.open(id, Some(parent), limit);
		id
	}
}

impl Shared {
	/// Run `update` on the ledger, then wake every ticket it admitted, once unlocked.
	fn update<T>(&self, update: impl FnOnce(&mut State, &mut Vec<u64>) -> T) -> T {
		let mut admitted = Vec::new();
		let mut wakes = Vec::new();
		let mut state = self.state.lock();
		let res = update(&mut state, &mut admitted);
		for ticket in admitted {
			wakes.extend(state.waiting.remove(&ticket));
		}
		drop(state);
		for mut waiters in wakes {
			waiters.wake();
		}
		res
	}
}

/// An open group or producer share, closed with its last handle.
#[derive(Debug)]
struct Level {
	id: u64,
	/// A group's name.
	name: Option<String>,
	shared: Arc<Shared>,
	/// The group a producer's share is part of, which outlives it.
	_parent: Option<Arc<Level>>,
}

impl Drop for Level {
	fn drop(&mut self) {
		let mut state = self.shared.state.lock();
		state.ledger.close(self.id);
		// A group of the same name may have been opened since.
		if let Some(name) = &self.name
			&& state.groups.get(name).is_some_and(|level| level.strong_count() == 0)
		{
			state.groups.remove(name);
		}
	}
}

/// One producer's share, or no limit at all.
#[derive(Clone, Debug, Default)]
pub(super) struct Share {
	level: Option<Arc<Level>>,
}

impl Share {
	/// A share for one producer of `group`, without a limit when `None`.
	pub(super) fn new(group: Option<&Group>) -> Self {
		let level = group.map(|group| {
			let shared = group.level.shared.clone();
			let id = shared.state.lock().open(group.level.id, shared.limits.producer);
			Arc::new(Level {
				id,
				name: None,
				shared,
				_parent: Some(group.level.clone()),
			})
		});
		Self { level }
	}

	/// Charge `bytes` if there is room and nobody waits for it. All a track holding anything may
	/// do: one that waited would keep what it holds from the tracks ahead of it.
	pub(super) fn try_charge(&self, bytes: usize) -> Option<Charge> {
		let mut charge = Charge::new(self.clone());
		charge.try_grow(bytes).then_some(charge)
	}

	/// Wait in line for `bytes`. The caller must hold no [`Charge`] until it is done waiting.
	pub(super) fn claim(&self, bytes: usize) -> Claim {
		debug_assert!(bytes as u64 <= MIN, "no share admits {bytes} bytes");
		let ticket = self.level.as_ref().and_then(|level| {
			level.shared.update(|state, admitted| {
				let ticket = state.id();
				state.waiting.insert(ticket, kio::WaiterList::new());
				state.ledger.claim(ticket, level.id, bytes as u64, admitted);
				Some(ticket)
			})
		});
		Claim {
			share: self.clone(),
			bytes,
			ticket,
		}
	}
}

/// A place in line for room, given up when dropped.
#[derive(Debug)]
pub(super) struct Claim {
	share: Share,
	bytes: usize,
	/// Its ticket, `None` once it became a charge or without a limit.
	ticket: Option<u64>,
}

impl Claim {
	/// Keep a frame's place until its size changes. A ticket can already own its
	/// bytes before the next poll, so release it before requesting another.
	pub(super) fn for_frame(slot: &mut Option<Self>, bytes: usize, request: impl FnOnce(usize) -> Self) -> &mut Self {
		if slot.as_ref().is_some_and(|claim| claim.bytes != bytes) {
			*slot = None;
		}
		slot.get_or_insert_with(|| request(bytes))
	}

	/// The charge, once it is admitted. A claim admitted but not polled since holds its bytes.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Charge> {
		if let (Some(level), Some(ticket)) = (&self.share.level, self.ticket) {
			let mut state = level.shared.state.lock();
			if let Some(waiting) = state.waiting.get_mut(&ticket) {
				waiter.register(waiting);
				return Poll::Pending;
			}
			self.ticket = None;
		}
		Poll::Ready(Charge {
			share: self.share.clone(),
			bytes: std::mem::take(&mut self.bytes),
		})
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		let (Some(level), Some(ticket)) = (&self.share.level, self.ticket) else {
			return;
		};
		level
			.shared
			.update(|state, admitted| match state.waiting.remove(&ticket) {
				Some(_) => state.ledger.cancel(ticket, admitted),
				None => state.ledger.release(level.id, self.bytes as u64, admitted),
			});
	}
}

/// Bytes charged to a producer's share, released when dropped.
#[derive(Debug)]
pub(super) struct Charge {
	share: Share,
	bytes: usize,
}

impl Charge {
	/// Nothing charged to `share` yet.
	pub(super) fn new(share: Share) -> Self {
		Self { share, bytes: 0 }
	}

	pub(super) fn bytes(&self) -> usize {
		self.bytes
	}

	/// Charge `bytes` more if there is room and nobody waits for it.
	pub(super) fn try_grow(&mut self, bytes: usize) -> bool {
		if let Some(level) = &self.share.level {
			let mut state = level.shared.state.lock();
			if !state.ledger.try_charge(level.id, bytes as u64) {
				return false;
			}
		}
		self.bytes += bytes;
		true
	}

	/// Release all but `bytes`, if it holds more.
	pub(super) fn shrink_to(&mut self, bytes: usize) {
		drop(self.split(self.bytes.saturating_sub(bytes)));
	}

	/// Move up to `bytes` of it to a charge of their own.
	pub(super) fn split(&mut self, bytes: usize) -> Self {
		let bytes = bytes.min(self.bytes);
		self.bytes -= bytes;
		Self {
			share: self.share.clone(),
			bytes,
		}
	}

	/// Take over what `other` holds in the same share.
	pub(super) fn join(&mut self, mut other: Self) {
		self.bytes += std::mem::take(&mut other.bytes);
	}
}

impl Drop for Charge {
	fn drop(&mut self) {
		if self.bytes > 0
			&& let Some(level) = &self.share.level
		{
			level
				.shared
				.update(|state, admitted| state.ledger.release(level.id, self.bytes as u64, admitted));
		}
	}
}

/// The accounting itself, free of locks and wakers so the [model] checks this very code.
///
/// Levels form a tree, and bytes charged to one are charged to each of its parents. A ticket
/// queues at its own level, then at each parent in turn, holding its bytes in every level it has
/// passed. Each level admits its queue in order, and nothing else while anyone is queued, so the
/// ticket at the front gets in once enough of the level's charges are released. Those are held by
/// work that waits for nothing, or by tickets queued further up, of which the same is true.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Ledger {
	levels: BTreeMap<u64, Account>,
	tickets: BTreeMap<u64, Ticket>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Account {
	parent: Option<u64>,
	limit: u64,
	used: u64,
	/// Tickets waiting for room, oldest first.
	queue: VecDeque<u64>,
}

impl Account {
	fn fits(&self, bytes: u64) -> bool {
		bytes <= self.limit - self.used
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Ticket {
	bytes: u64,
	/// The level it was claimed at.
	from: u64,
	/// The level it is queued at.
	at: u64,
}

impl Ledger {
	fn open(&mut self, id: u64, parent: Option<u64>, limit: u64) {
		let account = Account {
			parent,
			limit,
			used: 0,
			queue: VecDeque::new(),
		};
		let replaced = self.levels.insert(id, account);
		debug_assert!(replaced.is_none(), "level {id} opened twice");
	}

	/// Forget level `id`, which nothing is charged to or queued at.
	fn close(&mut self, id: u64) {
		let closed = self.levels.remove(&id).expect("an open level");
		debug_assert!(closed.used == 0 && closed.queue.is_empty(), "closed in use: {closed:?}");
	}

	fn level(&mut self, id: u64) -> &mut Account {
		self.levels.get_mut(&id).expect("an open level")
	}

	fn used(&self, id: u64) -> u64 {
		self.levels[&id].used
	}

	/// `id`, then each of its parents.
	fn path(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
		std::iter::successors(Some(id), |id| self.levels[id].parent)
	}

	/// Charge `bytes` to `id` now, unless they don't fit or someone waits at any level.
	fn try_charge(&mut self, id: u64, bytes: u64) -> bool {
		if bytes == 0 {
			return true;
		}
		let free = |id| {
			let account = &self.levels[&id];
			account.queue.is_empty() && account.fits(bytes)
		};
		if !self.path(id).all(free) {
			return false;
		}
		let mut next = Some(id);
		while let Some(id) = next {
			let account = self.level(id);
			account.used += bytes;
			next = account.parent;
		}
		true
	}

	/// Queue `ticket` for `bytes` at `id`, adding it to `admitted` if there is room at once.
	fn claim(&mut self, ticket: u64, id: u64, bytes: u64, admitted: &mut Vec<u64>) {
		let claim = Ticket {
			bytes,
			from: id,
			at: id,
		};
		self.tickets.insert(ticket, claim);
		self.level(id).queue.push_back(ticket);
		self.admit(id, admitted);
	}

	/// Give up `ticket`, which is still queued.
	fn cancel(&mut self, ticket: u64, admitted: &mut Vec<u64>) {
		let Ticket { bytes, from, at } = self.tickets.remove(&ticket).expect("a waiting ticket");
		self.level(at).queue.retain(|queued| *queued != ticket);
		let mut id = from;
		while id != at {
			let account = self.level(id);
			account.used -= bytes;
			let parent = account.parent.expect("queued at a parent");
			self.admit(id, admitted);
			id = parent;
		}
		// The next in line may fit where this one did not.
		self.admit(at, admitted);
	}

	/// Return `bytes` charged to `id`.
	fn release(&mut self, id: u64, bytes: u64, admitted: &mut Vec<u64>) {
		let mut next = Some(id);
		while let Some(id) = next {
			let account = self.level(id);
			account.used -= bytes;
			next = account.parent;
			self.admit(id, admitted);
		}
	}

	/// Move every ticket that now fits at `id`, in order, to its parent's queue, or to `admitted`
	/// past the last.
	fn admit(&mut self, mut id: u64, admitted: &mut Vec<u64>) {
		loop {
			let Self { levels, tickets } = self;
			let account = levels.get_mut(&id).expect("an open level");
			let mut parent_queue = Vec::new();
			while let Some(&ticket) = account.queue.front() {
				let claim = tickets.get_mut(&ticket).expect("a queued ticket");
				if !account.fits(claim.bytes) {
					break;
				}
				account.queue.pop_front();
				account.used += claim.bytes;
				match account.parent {
					Some(parent) => {
						claim.at = parent;
						parent_queue.push(ticket);
					}
					None => {
						tickets.remove(&ticket);
						admitted.push(ticket);
					}
				}
			}
			let Some(parent) = account.parent.filter(|_| !parent_queue.is_empty()) else {
				return;
			};
			self.level(parent).queue.extend(parent_queue);
			id = parent;
		}
	}
}

#[cfg(test)]
mod model;
#[cfg(test)]
mod test;
