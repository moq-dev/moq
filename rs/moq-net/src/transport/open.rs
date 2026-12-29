//! The one entry point every stream a session opens goes through.
//!
//! A peer grants a bounded number of concurrent streams in each direction. Once that credit
//! runs out, every open waits for the peer to grant more, and the transport hands whatever it
//! grants to whichever waiting open polls first. Here the opens of one session queue instead,
//! ranked exactly as the transport will send their streams, and only the first in line asks
//! the transport for credit, so returning credit goes to the most important open.
//!
//! A transport's open waits only for that credit or for its own stream limit, writing anything
//! it puts in front of a stream, such as a WebTransport header, as the stream's first data. So a
//! pending head of the line means one of the two has run out, and ending a stream refills both.
//!
//! The session also lists the group streams it has open, each with its rank and whether the
//! peer has acknowledged everything written to it. A unidirectional open waiting for the peer's
//! credit resets the lowest-ranked one it preempts to make room: one in a lower-priority group,
//! or an older one of its own group, never a tied group's. At most one reset is in flight per
//! waiting open, since each frees credit only once the peer answers it.
//!
//! Each line counts the opens it admits, so an open that must not wait on credit the peer
//! never returns can tell a slow return from none: see [`Stall`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

mod cursor;
pub(crate) use cursor::{Admit, Cursor};

#[cfg(test)]
mod model;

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
}

/// The group streams a session has open, keyed so each can leave.
#[derive(Default)]
struct Listing {
	streams: HashMap<u64, Weak<boxed::Listed>>,
	next: u64,
}

/// A place in line: the highest rank first, then the earliest arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Key {
	rank: Reverse<Rank>,
	arrival: u64,
}

/// The opens waiting for credit in one direction, ordered independently of their waiters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Line {
	waiting: BTreeSet<Key>,
	arrivals: u64,
	/// The first this many opens are already owed credit from a reset.
	resets: usize,
}

impl Line {
	fn join(&mut self, rank: Rank) -> Key {
		let key = Key {
			rank: Reverse(rank),
			arrival: self.arrivals,
		};
		self.arrivals += 1;
		self.waiting.insert(key);
		key
	}

	/// Leaving and moving back both pass responsibility for polling the transport to the new head.
	fn wake_head(&self, was_head: bool) -> Option<Key> {
		self.waiting.first().copied().filter(|_| was_head)
	}

	fn leave(&mut self, key: Key) -> Option<Key> {
		let was_head = self.waiting.first() == Some(&key);
		let removed = self.waiting.remove(&key);
		debug_assert!(removed);
		self.resets = self.resets.min(self.waiting.len());
		self.wake_head(was_head)
	}

	/// Freeze the owed prefix for this pass. An unsuccessful reset (a concurrent finish)
	/// discards only that candidate, leaving the same open at the front of the pass.
	fn room(&mut self) -> Room<'_> {
		Room {
			owed: self.waiting.iter().skip(self.resets).peekable(),
			resets: &mut self.resets,
		}
	}
}

struct Room<'a> {
	owed: std::iter::Peekable<std::iter::Skip<std::collections::btree_set::Iter<'a, Key>>>,
	resets: &'a mut usize,
}

impl Room<'_> {
	/// The lowest preemptible listing and the open it would make room for.
	fn next<T>(&mut self, open: &BTreeMap<(Rank, u64), T>) -> Option<((Rank, u64), Rank)> {
		let (&lowest, _) = open.first_key_value()?;
		while let Some(key) = self.owed.peek() {
			let rank = key.rank.0;
			if rank.preempts(lowest.0) {
				return Some((lowest, rank));
			}
			// No lower priority remains. A tied group's turn cannot make it a victim,
			// but the opening group's own oldest stream may still qualify.
			if let Rank::Grouped { group, turn, .. } = rank {
				let first = Rank::Grouped {
					group,
					turn,
					stream: i64::MIN,
				};
				if let Some((&oldest, _)) = open.range((first, 0)..).next()
					&& rank.preempts(oldest.0)
				{
					return Some((oldest, rank));
				}
			}
			self.owed.next();
		}
		None
	}

	fn confirmed(&mut self) {
		self.owed.next();
		*self.resets += 1;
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
			None if line.waiting.is_empty() => return Request::Ask(None),
			None => line.join(rank),
			Some(key) if key.rank.0 != rank => {
				displaced = line.waiting.first() == Some(&key);
				let removed = line.waiting.remove(&key);
				debug_assert!(removed);
				let moved = Key {
					rank: Reverse(rank),
					..key
				};
				line.waiting.insert(moved);
				moved
			}
			Some(key) => key,
		};
		if line.waiting.first() == Some(&key) {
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
			self.line.resets = self.line.resets.saturating_sub(1);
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
struct Driver {
	state: StateMachine,
	waiters: HashMap<u64, kio::WaiterList>,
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

	/// Say that the line starts waiting for stream credit, and what the session's open
	/// group streams could make room with.
	fn start(lines: &Lines) {
		if !tracing::enabled!(tracing::Level::DEBUG) {
			return;
		}
		let open = lines.open_streams();
		let open_streams = open.len();
		let acknowledged = open.iter().filter(|(_, stream)| stream.acknowledged()).count();
		let lowest = open.first().map(|(rank, _)| *rank);
		tracing::debug!(
			open_streams,
			acknowledged,
			?lowest,
			"out of stream credit: opens wait in priority order"
		);
	}
}

/// The lines of one session's opens, and the group streams it has open, shared by every task
/// opening on it.
#[derive(Default)]
pub(crate) struct Lines {
	uni: Mutex<Driver>,
	bi: Mutex<Driver>,
	listing: Mutex<Listing>,
	/// The last turn handed to a send group, so every group's turn is its own.
	turns: AtomicU64,
}

impl Lines {
	/// A turn after every one handed out before.
	pub(super) fn next_turn(&self) -> u64 {
		self.turns.fetch_add(1, Ordering::Relaxed) + 1
	}

	/// List an open group stream, returning the key it leaves with.
	pub(super) fn list(&self, stream: &Arc<boxed::Listed>) -> u64 {
		let mut listing = self.listing();
		let key = listing.next;
		listing.next += 1;
		listing.streams.insert(key, Arc::downgrade(stream));
		key
	}

	/// Remove the group stream listed under `key`.
	pub(super) fn unlist(&self, key: u64) {
		self.listing().streams.remove(&key);
	}

	/// Have the head of the line make room again after a listed stream's rank fell or its group
	/// changed, since nothing else polls the opens already waiting for that.
	///
	/// Waking it rather than resetting here ranks the open anew first, as its own group may have
	/// moved too, and lets one update move many streams before a single pass picks among them.
	/// Only unidirectional streams are listed.
	pub(super) fn lowered(&self) {
		let _hold = kio::hold();
		let mut driver = self.line(Dir::Uni);
		let head = driver.state.line.wake_head(true);
		driver.wake(head);
	}

	/// Reset the lowest-ranked open group stream each waiting open not yet owed a reset preempts.
	fn make_room(&self, line: &mut Line) {
		if line.waiting.len() == line.resets {
			return;
		}
		// Read each stream outside the listing's lock, which its owner takes to leave.
		let listed: Vec<_> = self
			.listing()
			.streams
			.iter()
			.filter_map(|(key, stream)| Some((*key, stream.upgrade()?)))
			.collect();
		let mut open: BTreeMap<(Rank, u64), _> = listed
			.into_iter()
			.map(|(key, stream)| ((stream.rank(), key), stream))
			.collect();
		let mut room = line.room();
		while let Some((candidate, rank)) = room.next(&open) {
			let ((lowest, key), stream) = open.remove_entry(&candidate).expect("just found");
			tracing::debug!(?lowest, waiting = ?rank, "reset a lower-ranked stream to make room");
			if stream.preempt() {
				self.unlist(key);
				room.confirmed();
			}
		}
	}

	/// The session's open group streams, the lowest ranked first.
	///
	/// A stream is open from when it opens until it is finished, reset, or dropped.
	pub(super) fn open_streams(&self) -> Vec<(Rank, Arc<boxed::Listed>)> {
		// Read each stream outside the listing's lock, which its owner takes to leave.
		let streams: Vec<_> = self.listing().streams.values().filter_map(Weak::upgrade).collect();
		let mut open: Vec<_> = streams.into_iter().map(|stream| (stream.rank(), stream)).collect();
		open.sort_by_key(|(rank, _)| *rank);
		open
	}

	fn listing(&self) -> std::sync::MutexGuard<'_, Listing> {
		self.listing.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
				if let Poll::Ready(result) = open(waiter) {
					self.place = None;
					driver.leave(place, result.is_ok());
					if let (Ok(_), Some(group)) = (&result, options.group) {
						group.take_turn(lines.next_turn());
					}
					return Poll::Ready(result);
				}
				if place.is_none() {
					Driver::start(lines);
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
			lines.make_room(&mut driver.state.line);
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

/// Watches an open for stream credit, the peer's or our own, that stopped returning: its line admitted no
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
