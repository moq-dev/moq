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
//! The session also lists the group streams it has open, each with its rank and whether the
//! peer has acknowledged everything written to it. A unidirectional open waiting for the peer's
//! credit resets the lowest-ranked one it preempts to make room: one in a lower-priority group,
//! or an older one of its own group, never a tied group's. At most one reset is in flight per
//! waiting open, since each frees credit only once the peer's MAX_STREAMS arrives.
//!
//! Each line counts the opens it admits, so an open that must not wait on credit the peer
//! never returns can tell a slow return from none: see [`Stall`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::Duration;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
	rank: Reverse<Rank>,
	arrival: u64,
}

/// The opens waiting for credit in one direction.
#[derive(Default)]
struct Line {
	waiting: BTreeMap<Key, kio::WaiterList>,
	arrivals: u64,
	/// Streams reset to make room whose credit has yet to reach an open, never more than the
	/// opens waiting: the first this many in line are owed one.
	resets: usize,
	/// The opens admitted so far: the peer's credit returning.
	admitted: u64,
}

impl Line {
	fn head(&self) -> Option<Key> {
		self.waiting.keys().next().copied()
	}

	/// Say that the line starts waiting for the peer's stream credit, and what the session's open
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
			"out of the peer's stream credit: opens wait in priority order"
		);
	}

	fn join(&mut self, rank: Rank) -> Key {
		let key = Key {
			rank: Reverse(rank),
			arrival: self.arrivals,
		};
		self.arrivals += 1;
		self.waiting.insert(key, kio::WaiterList::default());
		key
	}

	/// Leave the line, waking whoever is now first so it asks the transport for credit.
	fn leave(&mut self, key: Key) {
		let was_head = self.head() == Some(key);
		self.waiting.remove(&key);
		// Never more resets owed than opens left to owe them to.
		self.resets = self.resets.min(self.waiting.len());
		if was_head {
			self.wake_head();
		}
		if self.waiting.is_empty() {
			tracing::debug!("no opens waiting in line");
		}
	}

	fn wake_head(&mut self) {
		if let Some(waiters) = self.waiting.values_mut().next() {
			waiters.wake();
		}
	}
}

/// The lines of one session's opens, and the group streams it has open, shared by every task
/// opening on it.
#[derive(Default)]
pub(crate) struct Lines {
	uni: Mutex<Line>,
	bi: Mutex<Line>,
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

	/// Reset the lowest-ranked open group stream each waiting open not yet owed a reset preempts.
	fn make_room(&self, line: &mut Line) {
		let owed: Vec<Rank> = line.waiting.keys().skip(line.resets).map(|key| key.rank.0).collect();
		if owed.is_empty() {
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
		for rank in owed {
			loop {
				// An open that cannot preempt the lowest stream finds no lower-priority group open,
				// which would rank lower, so only its own group's oldest stream is left to check.
				let candidate = match (open.first_key_value(), rank) {
					(Some((&(lowest, key), _)), _) if rank.preempts(lowest) => (lowest, key),
					(Some(_), Rank::Grouped { group, turn, .. }) => {
						let first = Rank::Grouped {
							group,
							turn,
							stream: i64::MIN,
						};
						match open.range((first, 0)..).next() {
							Some((&(oldest, key), _)) if rank.preempts(oldest) => (oldest, key),
							_ => break,
						}
					}
					_ => break,
				};
				let ((lowest, key), stream) = open.remove_entry(&candidate).expect("just found");
				tracing::debug!(?lowest, waiting = ?rank, "reset a lower-ranked stream to make room");
				if stream.preempt() {
					self.unlist(key);
					line.resets += 1;
					break;
				}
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

	fn line(&self, dir: Dir) -> std::sync::MutexGuard<'_, Line> {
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
	/// While the last poll left this waiting in line, how many opens its line has admitted.
	fn admitted(&self) -> Option<u64> {
		let (lines, dir, _) = self.place.as_ref()?;
		Some(lines.line(*dir).admitted)
	}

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
		let rank = Rank::of(options);
		let mut line = lines.line(dir);
		// Asked at most once a poll: an open that found no credit before joining waits its turn.
		let mut open = Some(open);
		let key = match self.place.take() {
			None => {
				// Nobody is waiting: take credit if there is any, and join the line only without it.
				if line.waiting.is_empty()
					&& let Some(open) = open.take()
				{
					if let Poll::Ready(res) = open(waiter) {
						if res.is_ok() {
							line.admitted += 1;
						}
						return Poll::Ready(took_turn(res, lines, options));
					}
					Line::start(lines);
				}
				line.join(rank)
			}
			// A rank that moved while waiting moves the open's place, keeping its arrival.
			Some((_, _, key)) if key.rank.0 != rank => {
				let was_head = line.head() == Some(key);
				let waiters = line.waiting.remove(&key).expect("an open's place stays in line");
				let moved = Key {
					rank: Reverse(rank),
					arrival: key.arrival,
				};
				line.waiting.insert(moved, waiters);
				if was_head && line.head() != Some(moved) {
					line.wake_head();
				}
				moved
			}
			Some((_, _, key)) => key,
		};
		self.place = Some((lines.clone(), dir, key));

		line.waiting
			.get_mut(&key)
			.expect("an open's place stays in line")
			.register(waiter);
		let res = match open {
			Some(open) if line.head() == Some(key) => open(waiter),
			_ => Poll::Pending,
		};
		let Poll::Ready(res) = res else {
			if dir == Dir::Uni {
				lines.make_room(&mut line);
			}
			return Poll::Pending;
		};
		self.place = None;
		// Whichever open the credit reaches, a reset's credit may be the one it took.
		if res.is_ok() {
			line.resets = line.resets.saturating_sub(1);
			line.admitted += 1;
		}
		// Whoever is next may find credit left over, or the same failure.
		line.leave(key);
		Poll::Ready(took_turn(res, lines, options))
	}
}

/// Move an opened stream's group to the back of its priority's turns.
fn took_turn<T, E>(res: Result<T, E>, lines: &Lines, options: &SendOptions<'_, super::boxed::Group>) -> Result<T, E> {
	if let (Ok(_), Some(group)) = (&res, options.group) {
		group.take_turn(lines.next_turn());
	}
	res
}

impl Drop for Open {
	fn drop(&mut self) {
		if let Some((lines, dir, key)) = self.place.take() {
			lines.line(dir).leave(key);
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
	/// The line's admissions as of the deadline, while the open waits.
	armed: Option<(u64, crate::clock::Deadline)>,
}

impl Stall {
	/// Ready once `open`, polled first, has waited [`STALL`] in a line that admitted nothing.
	pub(crate) fn poll(&mut self, open: &Open, clock: &crate::clock::Deadlines, waiter: &kio::Waiter) -> Poll<()> {
		let Some(admitted) = open.admitted() else {
			self.armed = None;
			return Poll::Pending;
		};
		let (seen, deadline) =
			(self.armed).get_or_insert_with(|| (admitted, crate::clock::Deadline::after(clock, STALL)));
		if *seen != admitted {
			*seen = admitted;
			deadline.set(clock.now().checked_add(STALL));
		}
		deadline.poll(waiter)
	}
}

#[cfg(test)]
mod tests;
