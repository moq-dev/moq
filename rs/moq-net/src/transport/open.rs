//! The one entry point every stream a session opens goes through.
//!
//! A peer grants a bounded number of concurrent streams in each direction. Once that credit
//! runs out, every open waits for the peer to grant more, and the transport hands whatever it
//! grants to whichever waiting open polls first. Here the opens of one session queue instead,
//! ranked exactly as the transport will send their streams, and only the first in line asks
//! the transport for credit, so returning credit goes to the most important open.
//!
//! A transport's open waits only for the peer's credit, writing anything it puts in front of a
//! stream, such as a WebTransport header, as the stream's first data. So a pending head of the
//! line means the peer's credit has run out.
//!
//! The session also lists the group streams it has open. A unidirectional open waiting for the
//! peer's credit resets the lowest-ranked one it preempts to make room: one in a lower-priority
//! group, or an older one of its own group, never a tied group's. At most one reset is in flight
//! per waiting open, since each frees credit only once the peer's MAX_STREAMS arrives.
//!
//! Every poll that stays pending looks for such a reset, so the lookup never walks the open
//! streams or the waiting opens: the line keeps both ordered as they change. See [`Line`].
//!
//! Each line counts the opens it admits, so an open that must not wait on credit the peer
//! never returns can tell a slow return from none: see [`Stall`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

mod cursor;
pub(crate) use cursor::{Admit, Cursor};

#[cfg(test)]
mod model;
#[cfg(test)]
mod walk;

use super::boxed;
use super::poll::SendOptions;

/// Which streams a session opens: one-way, or both ways.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dir {
	/// Unidirectional streams.
	Uni,
	/// Bidirectional streams.
	Bi,
}

/// Where an open or an open stream ranks: the order the transport sends its stream in.
///
/// Mirrors the transport's send scheduling: streams outside every group go before all of
/// them, then a higher group priority, then a higher priority within the group. Groups of
/// equal priority take turns, as the transport's round robin shares bytes between them: the
/// one that took credit longest ago goes first. A group's stream priority orders only its own
/// streams, so a subscription whose groups are numbered higher, say from a clock, never
/// starves another of the same priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Rank {
	Grouped {
		group: i64,
		turn: Reverse<u64>,
		stream: i64,
	},
	Ungrouped {
		stream: i64,
	},
}

impl Rank {
	/// The rank of a stream at `stream` priority, in a group at this priority and turn if any.
	pub(super) fn new(group: Option<(i64, u64)>, stream: i64) -> Self {
		match group {
			Some((group, turn)) => Self::Grouped {
				group,
				turn: Reverse(turn),
				stream,
			},
			None => Self::Ungrouped { stream },
		}
	}

	/// Whether an open at this rank may reset a stream at `other` to make room: one outside
	/// every group or in a higher-priority group, or an older stream of its own group. A tied
	/// group's stream is only behind in turn, so resetting it would just hand the turn back.
	fn preempts(self, other: Self) -> bool {
		match (self, other) {
			(Self::Ungrouped { stream }, Self::Ungrouped { stream: other }) => stream > other,
			(Self::Ungrouped { .. }, Self::Grouped { .. }) => true,
			(Self::Grouped { .. }, Self::Ungrouped { .. }) => false,
			(
				Self::Grouped { group, turn, stream },
				Self::Grouped {
					group: other_group,
					turn: other_turn,
					stream: other,
				},
			) => group > other_group || (group == other_group && turn == other_turn && stream > other),
		}
	}

	fn of(options: &SendOptions<'_, super::boxed::Group>) -> Self {
		Self::new(options.group.map(super::boxed::Group::rank), options.priority)
	}

	fn split(self) -> (Class, i64) {
		match self {
			Self::Grouped { group, turn, stream } => (Class::Group { group, turn }, stream),
			Self::Ungrouped { stream } => (Class::Ungrouped, stream),
		}
	}
}

/// A send group's place among the session's others, or the streams outside every group: the
/// part of a [`Rank`] shared by streams that may always reset one another.
///
/// Every group's turn is its own, so no two groups share a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Class {
	Group { group: i64, turn: Reverse<u64> },
	Ungrouped,
}

impl Class {
	fn new(group: Option<(i64, u64)>) -> Self {
		Rank::new(group, 0).split().0
	}

	fn rank(self, stream: i64) -> Rank {
		match self {
			Self::Group { group, turn } => Rank::Grouped { group, turn, stream },
			Self::Ungrouped => Rank::Ungrouped { stream },
		}
	}
}

/// A place in line: the highest rank first, then the earliest arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
	rank: Reverse<Rank>,
	arrival: u64,
}

impl Key {
	/// Before every place in line of an open in `class`.
	fn first(class: Class) -> Self {
		Self {
			rank: Reverse(class.rank(i64::MAX)),
			arrival: 0,
		}
	}

	fn split(&self) -> (Class, i64) {
		self.rank.0.split()
	}
}

/// The opens waiting for credit in one direction, ordered independently of their waiters, and
/// the open streams they may reset to make room.
///
/// The line is sorted by rank, so only the first open not yet owed a reset can outrank the
/// lowest stream of another class, and the opens of one class stand together. Every other open
/// can only reset an older stream of its own class, which `newer` finds without walking them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Line {
	/// The front of the line: the opens already owed credit from a reset.
	owed: BTreeSet<Key>,
	/// The rest of the line, all behind `owed`.
	waiting: BTreeSet<Key>,
	arrivals: u64,
	/// The open group streams by class, each its priority and listing key. None is empty, and
	/// moving a group moves one entry however many streams it has open.
	open: BTreeMap<Class, BTreeSet<(i64, u64)>>,
	/// The classes whose first open in `waiting` outranks their own lowest open stream, in line
	/// order.
	newer: BTreeSet<Reverse<Class>>,
}

/// An open group stream: its rank, and the key it is listed under.
type Stream = (Rank, u64);

impl Line {
	fn len(&self) -> usize {
		self.owed.len() + self.waiting.len()
	}

	fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// The open that asks the transport for credit.
	fn head(&self) -> Option<Key> {
		self.owed.first().or_else(|| self.waiting.first()).copied()
	}

	fn join(&mut self, rank: Rank) -> Key {
		let key = Key {
			rank: Reverse(rank),
			arrival: self.arrivals,
		};
		self.arrivals += 1;
		self.insert(key);
		key
	}

	/// Take a place in line, leaving as many opens owed as before.
	fn insert(&mut self, key: Key) {
		let last = self.owed.last().copied();
		if last.is_some_and(|last| key < last) {
			self.owed.insert(key);
			self.owe(self.owed.len() - 1);
		} else {
			self.waiting.insert(key);
			self.index(key.split().0);
		}
	}

	/// Give up a place in line. The next open is owed in its stead, if any is left.
	fn remove(&mut self, key: Key) {
		let owed = self.owed.len();
		if self.owed.remove(&key) {
			self.owe(owed);
		} else {
			let removed = self.waiting.remove(&key);
			debug_assert!(removed);
			self.index(key.split().0);
		}
	}

	/// Move a place to `rank`, leaving as many opens owed as before.
	fn rerank(&mut self, key: Key, rank: Rank) -> Key {
		let owed = self.owed.len();
		let moved = Key {
			rank: Reverse(rank),
			..key
		};
		self.remove(key);
		self.insert(moved);
		self.owe(owed);
		moved
	}

	/// Owe the first `count` opens credit, or all of them if fewer wait. The count moves by at
	/// most one at a time, so this never walks the line.
	fn owe(&mut self, count: usize) {
		while self.owed.len() > count {
			let key = self.owed.pop_last().expect("more than count");
			self.waiting.insert(key);
			self.index(key.split().0);
		}
		while self.owed.len() < count {
			let Some(key) = self.waiting.pop_first() else { return };
			self.owed.insert(key);
			self.index(key.split().0);
		}
	}

	/// Leaving and moving back both pass responsibility for polling the transport to the new head.
	fn wake_head(&self, was_head: bool) -> Option<Key> {
		self.head().filter(|_| was_head)
	}

	fn leave(&mut self, key: Key) -> Option<Key> {
		let was_head = self.head() == Some(key);
		self.remove(key);
		self.wake_head(was_head)
	}

	/// List an open stream.
	fn list(&mut self, (rank, key): Stream) {
		let (class, stream) = rank.split();
		self.open.entry(class).or_default().insert((stream, key));
		self.index(class);
	}

	/// Remove a listed stream.
	fn unlist(&mut self, (rank, key): Stream) {
		let (class, stream) = rank.split();
		let Some(streams) = self.open.get_mut(&class) else {
			debug_assert!(false, "unlisted twice");
			return;
		};
		let removed = streams.remove(&(stream, key));
		debug_assert!(removed);
		if streams.is_empty() {
			self.open.remove(&class);
		}
		self.index(class);
	}

	/// Move a group's open streams with it. Its waiting opens move as each is next polled.
	fn regroup(&mut self, from: Class, to: Class) {
		if from == to {
			return;
		}
		if let Some(streams) = self.open.remove(&from) {
			let shared = self.open.insert(to, streams);
			debug_assert!(shared.is_none(), "every group's turn is its own");
			self.index(from);
			self.index(to);
		}
	}

	/// Bring `newer` up to date after a change to a class's waiting opens or open streams.
	fn index(&mut self, class: Class) {
		let newer = self
			.oldest(class)
			.is_some_and(|(oldest, _)| self.first(class).is_some_and(|key| key.rank.0.preempts(oldest)));
		if newer {
			self.newer.insert(Reverse(class));
		} else {
			self.newer.remove(&Reverse(class));
		}
	}

	/// The first open of `class` not yet owed credit.
	fn first(&self, class: Class) -> Option<Key> {
		let key = self.waiting.range(Key::first(class)..).next()?;
		(key.split().0 == class).then_some(*key)
	}

	/// The lowest-ranked open stream of `class`.
	fn oldest(&self, class: Class) -> Option<Stream> {
		let (stream, key) = self.open.get(&class)?.first()?;
		Some((class.rank(*stream), *key))
	}

	/// The lowest-ranked open stream.
	fn lowest(&self) -> Option<Stream> {
		self.oldest(*self.open.first_key_value()?.0)
	}

	/// The open streams, the lowest ranked first.
	fn streams(&self) -> impl Iterator<Item = Stream> {
		self.open
			.iter()
			.flat_map(|(class, streams)| streams.iter().map(|(stream, key)| (class.rank(*stream), *key)))
	}

	/// The next open after `last` that may reset a stream, and the lowest one it preempts.
	///
	/// A pass resets one stream per open: [`Self::reset`] it and continue after that open, or
	/// [`Self::unlist`] a stream that already ended and ask again.
	fn victim(&self, last: Option<Key>) -> Option<(Key, Stream)> {
		let after = last.map_or(Bound::Unbounded, Bound::Excluded);
		let next = *self.waiting.range((after, Bound::Unbounded)).next()?;
		let (class, _) = next.split();
		let preempts = |stream: &Stream| next.rank.0.preempts(stream.0);
		if let Some(stream) = self
			.lowest()
			.filter(preempts)
			.or_else(|| self.oldest(class).filter(preempts))
		{
			return Some((next, stream));
		}
		// The rest of its class ranks no higher, and no later class outranks the lowest stream.
		let later = (Bound::Excluded(Reverse(class)), Bound::Unbounded);
		let Reverse(class) = *self.newer.range(later).next()?;
		Some((self.first(class)?, self.oldest(class)?))
	}

	/// Take a stream reset to make room off the list, owing one more open its credit.
	fn reset(&mut self, stream: Stream) {
		self.unlist(stream);
		self.owe(self.owed.len() + 1);
	}
}

/// Pure credit decisions for one direction. An uncontended open never allocates a place.
/// Only a successful transport result consumes a reset and advances the stall clock.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct StateMachine {
	line: Line,
	admitted: u64,
}

enum Request {
	Ask(Option<Key>),
	Wait { key: Key, wake: Option<Key> },
}

impl StateMachine {
	fn request(&mut self, place: Option<Key>, rank: Rank) -> Request {
		let line = &mut self.line;
		let mut displaced = false;
		let key = match place {
			None if line.is_empty() => return Request::Ask(None),
			None => line.join(rank),
			Some(key) if key.rank.0 != rank => {
				displaced = line.head() == Some(key);
				line.rerank(key, rank)
			}
			Some(key) => key,
		};
		if line.head() == Some(key) {
			Request::Ask(Some(key))
		} else {
			Request::Wait {
				key,
				wake: line.wake_head(displaced),
			}
		}
	}

	/// Complete, fail or cancel. Return the next open to wake, if any.
	fn leave(&mut self, place: Option<Key>, opened: bool) -> Option<Key> {
		if opened {
			self.admitted += 1;
			self.line.owe(self.line.owed.len().saturating_sub(1));
		}
		place.and_then(|key| self.line.leave(key))
	}
}

/// The driver holds the direction lock from request through the transport poll and all
/// effects, including publishing a newly opened group stream before a competing poll.
/// The transport registers its own credit wake on Pending and must not reenter the line.
/// A place keeps its waiter list across rank changes and loses it on every exit path.
/// Queue wakes under the lock. Deliver them after release so wakers can poll inline.
#[derive(Default)]
pub(super) struct Driver {
	state: StateMachine,
	waiters: HashMap<u64, kio::WaiterList>,
	/// The open group streams, by listing key. Only the one-way line has any.
	streams: HashMap<u64, Listed>,
	/// The next listing key.
	next: u64,
}

/// An open group stream and what it ranks by, which moves only with its entry in the line.
struct Listed {
	stream: Weak<boxed::Listed>,
	/// The rank of the send group the stream is in, shared with the group's handles.
	group: Option<Arc<boxed::GroupRank>>,
	priority: i64,
}

impl Listed {
	fn rank(&self) -> Rank {
		Rank::new(self.group.as_ref().map(|group| group.read()), self.priority)
	}
}

impl Driver {
	fn wake(&mut self, wake: Option<Key>) {
		if let Some(key) = wake {
			self.waiters.get_mut(&key.arrival).expect("queued head").wake();
		}
	}

	fn leave(&mut self, place: Option<Key>, opened: bool) {
		let wake = self.state.leave(place, opened);
		if let Some(key) = place {
			self.waiters.remove(&key.arrival);
			self.wake(wake);
			if self.waiters.is_empty() {
				tracing::debug!("no opens waiting in line");
			}
		}
	}

	/// List an open group stream, returning the key it leaves with.
	pub(super) fn list(
		&mut self,
		stream: &Arc<boxed::Listed>,
		group: Option<Arc<boxed::GroupRank>>,
		priority: i64,
	) -> u64 {
		let key = self.next;
		self.next += 1;
		let listed = Listed {
			stream: Arc::downgrade(stream),
			group,
			priority,
		};
		self.state.line.list((listed.rank(), key));
		self.streams.insert(key, listed);
		key
	}

	/// Remove the group stream listed under `key`, unless a reset already did.
	fn unlist(&mut self, key: u64) {
		if let Some(listed) = self.streams.remove(&key) {
			self.state.line.unlist((listed.rank(), key));
		}
	}

	/// Change what the group stream listed under `key` ranks by.
	fn relist(&mut self, key: u64, change: impl FnOnce(&mut Listed)) {
		if let Some(listed) = self.streams.get_mut(&key) {
			let from = listed.rank();
			change(listed);
			let to = listed.rank();
			if from != to {
				self.state.line.unlist((from, key));
				self.state.line.list((to, key));
			}
		}
	}

	/// Change a send group's priority or turn, moving its open streams with it.
	fn regroup(&mut self, group: &boxed::GroupRank, change: impl FnOnce(&boxed::GroupRank)) {
		let from = Class::new(Some(group.read()));
		change(group);
		self.state.line.regroup(from, Class::new(Some(group.read())));
	}

	/// Reset the lowest-ranked open group stream each waiting open not yet owed a reset preempts.
	fn make_room(&mut self) {
		let line = &mut self.state.line;
		let mut last = None;
		while let Some((open, stream)) = line.victim(last) {
			let (lowest, key) = stream;
			let listed = self.streams.remove(&key).and_then(|listed| listed.stream.upgrade());
			if listed.is_some_and(|listed| listed.preempt()) {
				tracing::debug!(?lowest, waiting = ?open.rank.0, "reset a lower-ranked stream to make room");
				line.reset(stream);
				last = Some(open);
			} else {
				// It ended, and its owner is about to remove it.
				line.unlist(stream);
			}
		}
	}

	/// The session's open group streams, the lowest ranked first.
	///
	/// A stream is open from when it opens until it is finished, reset, or dropped.
	fn open_streams(&self) -> Vec<(Rank, Arc<boxed::Listed>)> {
		let streams = self.state.line.streams();
		streams
			.filter_map(|(rank, key)| Some((rank, self.streams.get(&key)?.stream.upgrade()?)))
			.collect()
	}

	/// Say that the line starts waiting for the peer's stream credit, and what the session's open
	/// group streams could make room with.
	fn start(&self) {
		if !tracing::enabled!(tracing::Level::DEBUG) {
			return;
		}
		let open = self.open_streams();
		let open_streams = open.len();
		let acknowledged = open.iter().filter(|(_, stream)| stream.acknowledged()).count();
		let lowest = open.first().map(|(rank, _)| *rank);
		tracing::debug!(
			open_streams,
			acknowledged,
			?lowest,
			"out of the peer's stream credit: opens wait in priority order"
		);
	}
}

/// The lines of one session's opens, and the group streams it has open, shared by every task
/// opening on it.
#[derive(Default)]
pub(crate) struct Lines {
	uni: Mutex<Driver>,
	/// Never locked by the holder of `uni`, which a grouped open here locks to move its group.
	bi: Mutex<Driver>,
	/// The last turn handed to a send group, so every group's turn is its own.
	turns: AtomicU64,
}

impl Lines {
	/// A turn after every one handed out before.
	pub(super) fn next_turn(&self) -> u64 {
		self.turns.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// Remove the group stream listed under `key`.
	pub(super) fn unlist(&self, key: u64) {
		self.line(Dir::Uni).unlist(key);
	}

	/// Move the group stream listed under `key` to `priority`.
	pub(super) fn set_priority(&self, key: u64, priority: i64) {
		self.line(Dir::Uni).relist(key, |listed| listed.priority = priority);
	}

	/// Move the group stream listed under `key` to `group`.
	pub(super) fn set_group(&self, key: u64, group: &Arc<boxed::GroupRank>) {
		self.line(Dir::Uni)
			.relist(key, |listed| listed.group = Some(group.clone()));
	}

	/// Change a send group's priority or turn, moving its open streams with it.
	pub(super) fn regroup(&self, group: &boxed::GroupRank, change: impl FnOnce(&boxed::GroupRank)) {
		self.line(Dir::Uni).regroup(group, change);
	}

	/// The session's open group streams, the lowest ranked first.
	#[cfg(test)]
	pub(super) fn open_streams(&self) -> Vec<(Rank, Arc<boxed::Listed>)> {
		self.line(Dir::Uni).open_streams()
	}

	fn line(&self, dir: Dir) -> std::sync::MutexGuard<'_, Driver> {
		let line = match dir {
			Dir::Uni => &self.uni,
			Dir::Bi => &self.bi,
		};
		line.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}
}

/// One open's place in its session's line for stream credit.
///
/// Keep it across the polls of one open: dropping it gives up the place, and the next open in
/// line asks for credit instead.
#[derive(Default)]
pub(crate) struct Open {
	place: Option<(Arc<Lines>, Dir, Key)>,
}

impl Open {
	/// Poll `open` once this is the most important open waiting for credit in `dir`, ranked by
	/// `options` as of this poll.
	pub(super) fn poll<T, E>(
		&mut self,
		lines: &Arc<Lines>,
		dir: Dir,
		waiter: &kio::Waiter,
		options: &SendOptions<'_, super::boxed::Group>,
		open: impl FnOnce(&kio::Waiter) -> Poll<Result<T, E>>,
	) -> Poll<Result<T, E>> {
		self.poll_listed(lines, dir, waiter, options, |waiter, _| open(waiter))
	}

	/// Like [`Self::poll`], for an `open` that [lists](Driver::list) the stream it opens before
	/// another open can look for one to reset.
	pub(super) fn poll_listed<T, E>(
		&mut self,
		lines: &Arc<Lines>,
		dir: Dir,
		waiter: &kio::Waiter,
		options: &SendOptions<'_, super::boxed::Group>,
		open: impl FnOnce(&kio::Waiter, &mut Driver) -> Poll<Result<T, E>>,
	) -> Poll<Result<T, E>> {
		let _hold = kio::hold();
		let mut driver = lines.line(dir);
		let rank = Rank::of(options);
		let place = self.place.take().map(|(owner, direction, key)| {
			debug_assert!(Arc::ptr_eq(&owner, lines) && direction == dir);
			key
		});
		let request = driver.state.request(place, rank);
		let mut register = |driver: &mut Driver, key: Key| {
			self.place = Some((lines.clone(), dir, key));
			driver.waiters.entry(key.arrival).or_default().register(waiter);
		};
		match request {
			Request::Ask(place) => {
				// A transport can unwind. Give Drop ownership before calling it so a
				// cancelled task cannot strand an unowned head in the shared queue.
				if let Some(key) = place {
					register(&mut driver, key);
				}
				if let Poll::Ready(result) = open(waiter, &mut driver) {
					self.place = None;
					driver.leave(place, result.is_ok());
					if let (Ok(_), Some(group)) = (&result, options.group) {
						let turn = lines.next_turn();
						match dir {
							Dir::Uni => driver.regroup(group.shared(), |rank| rank.take_turn(turn)),
							Dir::Bi => lines.regroup(group.shared(), |rank| rank.take_turn(turn)),
						}
					}
					return Poll::Ready(result);
				}
				if place.is_none() {
					driver.start();
					let key = driver.state.line.join(rank);
					register(&mut driver, key);
				}
			}
			Request::Wait { key, wake } => {
				register(&mut driver, key);
				driver.wake(wake);
			}
		}
		if dir == Dir::Uni {
			driver.make_room();
		}
		Poll::Pending
	}
}

impl Drop for Open {
	fn drop(&mut self) {
		if let Some((lines, dir, key)) = self.place.take() {
			let _hold = kio::hold();
			lines.line(dir).leave(Some(key), false);
		}
	}
}

/// How long an open waits while its line admits nothing before [`Stall`] takes the peer's
/// credit as held for good rather than slow to return.
///
/// Credit returns about a round trip after a stream ends, and a burst of setups gets it back
/// in waves as their temporary streams retire, so this spans many round trips.
pub(crate) const STALL: Duration = Duration::from_secs(5);

/// Watches an open for a peer whose stream credit stopped returning: its line admitted no
/// open for [`STALL`] while it waited.
///
/// The line is checked when the deadline fires, so it gives up between one and two [`STALL`]s
/// after the line's last admission.
#[derive(Default)]
pub(crate) struct Stall {
	/// The line's admissions when the deadline was last armed, while the open waits.
	armed: Option<(u64, crate::clock::Deadline)>,
}

impl Stall {
	/// Ready once `open`, polled first, has waited in a line that admitted nothing for at least
	/// [`STALL`], as the deadline checks it.
	pub(crate) fn poll(&mut self, open: &Open, clock: &crate::clock::Deadlines, waiter: &kio::Waiter) -> Poll<()> {
		let Some((lines, dir, _)) = open.place.as_ref() else {
			self.armed = None;
			return Poll::Pending;
		};
		let admitted = || lines.line(*dir).state.admitted;
		let (seen, deadline) = match &mut self.armed {
			Some(armed) => armed,
			None => self
				.armed
				.insert((admitted(), crate::clock::Deadline::after(clock, STALL))),
		};
		// Read the line only once the deadline fires: other opens' admissions wake only the
		// open at the head, so watching them on every poll would hang on polls nothing woke.
		ready!(deadline.poll(waiter));
		let admitted = admitted();
		if *seen == admitted {
			return Poll::Ready(());
		}
		*seen = admitted;
		deadline.set(clock.now().checked_add(STALL));
		deadline.poll(waiter)
	}
}

#[cfg(test)]
mod tests;
