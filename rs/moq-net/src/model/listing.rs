//! A broadcast's track listing: the tracks it lists, reported to each reader in order.
//!
//! A track is listed while it is in the broadcast's inventory: created by its
//! [`Producer`](super::Producer) (a track of groups until it leaves the track table, a
//! datagram track until it ends), or answered by a handler through a [`Lister`], as a
//! relay's copy lists its upstream's tracks. A track served only on request is never
//! listed, and listing never requests one.
//!
//! The two [`Kind`]s are namespaces apart, so a name is listed at most once per kind.
//!
//! Each [`Tracks`] reader keeps its own queue, keyed by kind and name in insertion order, so
//! a stalled reader holds at most one pending change per listed track: an add and a removal
//! it has not reached cancel, and a removal and re-add of a track it saw collapse in place.
//! Its state is bounded by the tracks it saw plus the live set, however long it stalls.

use std::{
	sync::Arc,
	task::{Poll, ready},
};

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Consumer, SharedBroadcast};
use crate::model::{ordered::Ordered, slots::Slots};
use crate::{Error, datagram, track};

/// Which of a broadcast's two namespaces a listed track is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Kind {
	/// A track of groups, read through [`Consumer::track`].
	Track,
	/// A datagram track, read through [`Consumer::datagrams`].
	Datagrams,
}

/// A listed track's fixed properties, whose variant is its [`Kind`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Listed {
	/// A track of groups, with the properties its TRACK_INFO carries.
	Track(track::Info),
	/// A datagram track, with the properties its DATAGRAMS_INFO carries.
	Datagrams(datagram::Info),
}

impl Listed {
	/// The namespace the track is in.
	pub fn kind(&self) -> Kind {
		match self {
			Self::Track(_) => Kind::Track,
			Self::Datagrams(_) => Kind::Datagrams,
		}
	}
}

impl From<track::Info> for Listed {
	fn from(info: track::Info) -> Self {
		Self::Track(info)
	}
}

impl From<datagram::Info> for Listed {
	fn from(info: datagram::Info) -> Self {
		Self::Datagrams(info)
	}
}

/// A listed track's identity: a name is unique within its kind.
type Key = (Kind, Arc<str>);

/// What a [`Tracks`] listing reports, in order.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum TracksEvent {
	/// The listing became incomplete. An opted-in reader receives this before the next
	/// [`Self::Synced`] after recovery.
	Incomplete,
	/// A track the broadcast lists, with its kind and fixed properties.
	#[non_exhaustive]
	Added {
		/// The track's name, unique among the broadcast's listed tracks of its kind.
		name: Arc<str>,
		/// The track's kind and properties.
		info: Listed,
	},
	/// Every track this hop listed once its listing was complete, and still lists, has been
	/// reported: at once without a [`Lister`], else once it [`synced`](Lister::synced), as a
	/// relay's copy does on its moq-lite upstream's SYNCED. A copy of a moq-transport upstream
	/// syncs at once with the tracks this hop already knows, since that upstream never signals a
	/// complete list. Sent once by [`Tracks::poll_next`], and again after each
	/// by the internal recovery reader after an incomplete listing.
	Synced,
	/// A track is no longer listed, unfinished: its producer dropped or aborted before
	/// declaring its end, or the route or handler that listed it withdrew. A handler may still
	/// serve its name on request.
	#[non_exhaustive]
	Removed {
		/// The kind an earlier [`Self::Added`] reported.
		kind: Kind,
		/// The name an earlier [`Self::Added`] reported.
		name: Arc<str>,
	},
	/// A track is no longer listed because it finished: its producer declared its end. A
	/// track of groups stays readable while the cache retains its groups.
	#[non_exhaustive]
	Finished {
		/// The kind an earlier [`Self::Added`] reported.
		kind: Kind,
		/// The name an earlier [`Self::Added`] reported.
		name: Arc<str>,
	},
}

/// One listed track and who lists it.
struct Entry {
	info: Listed,
	/// The producer's listing, numbered so a stale unlist never removes a later track
	/// of the name.
	own: Option<u64>,
	/// Whether a handler's answer lists it.
	answered: bool,
}

/// Who holds a listing, such as a session serving a peer: at most one listing of each
/// broadcast at a time. A newer listing by the same owner ends the older with
/// `Error::Stream(StreamError::Cancel)`, so an owner's listings cost one queue per broadcast however many
/// paths or requests reach it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
pub(crate) struct Owner(u64);

impl Owner {
	// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn new() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(0);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// The listing half of a broadcast's state, guarded by the broadcast's lock.
#[derive(Default)]
pub(super) struct ListingState {
	/// Every listed track, in the order it was listed.
	live: Ordered<Key, Entry>,
	/// The queue of every reader of the current answer.
	readers: Slots<kio::Shared<Queue>>,
	/// Each owner's reader, by its key in `readers`.
	owners: HashMap<Owner, u64>,
	/// Whether a [`Lister`] exists. While one does, readers wait for its answer to sync.
	lister: bool,
	/// Whether the handler's answer has synced.
	answered: bool,
	next_token: u64,
}

impl ListingState {
	fn synced(&self) -> bool {
		!self.lister || self.answered
	}

	fn each(&self, mut f: impl FnMut(&mut Queue)) {
		for queue in self.readers.values() {
			f(&mut queue.lock());
		}
	}

	/// Start a reader with every listed track queued, ending `owner`'s older one.
	fn read(&mut self, owner: Option<Owner>) -> (kio::Shared<Queue>, u64) {
		let mut queue = Queue {
			pending: Ordered::with_capacity(self.live.len()),
			..Default::default()
		};
		for (key, entry) in self.live.iter() {
			queue.pending.insert(key.clone(), Pending::Add(entry.info.clone()));
		}
		if self.synced() {
			queue.sync();
		}
		let queue = kio::Shared::new(queue);
		let key = self.readers.insert(queue.clone());
		if let Some(older) = owner.and_then(|owner| self.owners.insert(owner, key))
			&& let Some(older) = self.readers.remove(older)
		{
			older.lock().end = Some(Err(Error::Stream(crate::StreamError::Cancel)));
		}
		(queue, key)
	}

	fn release(&mut self, key: u64, owner: Option<Owner>, queue: &kio::Shared<Queue>) {
		// A replaced or ended reader already left.
		if !self.readers.get(key).is_some_and(|current| current.is_clone(queue)) {
			return;
		}
		self.readers.remove(key);
		if let Some(owner) = owner {
			self.owners.remove(&owner);
		}
	}

	/// Re-evaluate whether the listing has synced, telling readers when it changed.
	fn resync(&mut self, was: bool) {
		match (was, self.synced()) {
			(false, true) => self.each(Queue::sync),
			(true, false) => self.each(Queue::unsync),
			_ => {}
		}
	}

	fn insert(&mut self, key: Key, entry: Entry) {
		let info = entry.info.clone();
		self.live.insert(key.clone(), entry);
		self.each(|queue| queue.add(key.clone(), info.clone()));
	}

	/// Unlist `key`, telling readers whether it `finished`.
	fn remove(&mut self, key: &Key, finished: bool) {
		if let Some((key, _)) = self.live.remove_entry(key) {
			self.each(|queue| queue.remove(&key, finished));
		}
	}

	/// List a track the producer created, returning the token that unlists it.
	pub(super) fn list_own(&mut self, name: Arc<str>, info: Listed) -> u64 {
		let token = self.next_token;
		self.next_token += 1;
		let key = (info.kind(), name);
		match self.live.get_mut(&key) {
			// The earlier track of the name has not unlisted yet, but it left the table
			// for this one to be created: readers see it go and the new one arrive.
			Some(entry) if entry.own.is_some() && !entry.answered => {
				self.remove(&key, false);
				let own = Some(token);
				self.insert(
					key,
					Entry {
						info,
						own,
						answered: false,
					},
				);
			}
			// Listed already, by the handler if not by the producer, and it never stopped
			// being listed: only the token moves.
			Some(entry) => entry.own = Some(token),
			None => {
				let own = Some(token);
				self.insert(
					key,
					Entry {
						info,
						own,
						answered: false,
					},
				);
			}
		}
		token
	}

	/// Unlist a track the producer created, unless a later one took its name.
	pub(super) fn unlist_own(&mut self, key: &Key, token: u64, finished: bool) {
		let Some(entry) = self.live.get_mut(key) else {
			return;
		};
		if entry.own != Some(token) {
			return;
		}
		entry.own = None;
		if !entry.answered {
			self.remove(key, finished);
		}
	}

	fn answer_add(&mut self, name: Arc<str>, info: Listed) -> Result<(), Error> {
		let key = (info.kind(), name);
		match self.live.get_mut(&key) {
			Some(entry) if entry.answered => Err(Error::Duplicate),
			Some(entry) => {
				entry.answered = true;
				Ok(())
			}
			None => {
				self.insert(
					key,
					Entry {
						info,
						own: None,
						answered: true,
					},
				);
				Ok(())
			}
		}
	}

	fn answer_remove(&mut self, key: &Key, finished: bool) -> Result<(), Error> {
		let Some(entry) = self.live.get_mut(key).filter(|entry| entry.answered) else {
			return Err(Error::Stream(crate::StreamError::NotFound));
		};
		entry.answered = false;
		if entry.own.is_none() {
			self.remove(key, finished);
		}
		Ok(())
	}

	/// Drop the handler's answer: every track it listed, and its sync.
	fn answer_clear(&mut self) {
		let was = self.synced();
		// A reader can wake on any withdrawal and drain its queue independently.
		self.answered = false;
		self.resync(was);
		self.unanswer();
	}

	/// Unlist every track the handler's answer listed.
	fn unanswer(&mut self) {
		let answered: Vec<Key> = self
			.live
			.iter()
			.filter(|(_, entry)| entry.answered)
			.map(|(key, _)| key.clone())
			.collect();
		for key in answered {
			let _ = self.answer_remove(&key, false);
		}
	}

	/// End every reader with `end` and detach them.
	fn detach(&mut self, end: Result<(), Error>) {
		self.each(|queue| queue.end = Some(end.clone()));
		self.readers.clear();
		self.owners.clear();
	}

	/// The broadcast ended: so does every listing of it, first unlisting each track of groups
	/// its producer created that `finished`, as its holder dropping later would have. A
	/// handler's answer of the same name does not keep it live, since the producer's track is
	/// what served it. A datagram track that finished already left the listing as it did.
	pub(super) fn close(&mut self, finished: impl Fn(&str) -> bool) {
		let done: Vec<Key> = self
			.live
			.iter()
			.filter(|((kind, name), entry)| *kind == Kind::Track && entry.own.is_some() && finished(name))
			.map(|(key, _)| key.clone())
			.collect();
		for key in done {
			self.remove(&key, true);
		}
		self.detach(Ok(()));
	}
}

/// Unlists a track the producer created once it leaves the track table. Held by the
/// track's teardown guard, so it drops with the last producer, or when the track aborts;
/// by a datagram track until it ends.
pub(in crate::model) struct Unlist {
	state: SharedBroadcast,
	key: Key,
	token: u64,
	/// Whether the track declared its end, so readers see it finish rather than vanish.
	finished: bool,
}

impl Unlist {
	/// List `name` now, from inside the broadcast's lock.
	pub(super) fn list(state: &SharedBroadcast, listing: &mut ListingState, name: Arc<str>, info: Listed) -> Self {
		let kind = info.kind();
		let token = listing.list_own(name.clone(), info);
		Self {
			state: state.clone(),
			key: (kind, name),
			token,
			finished: false,
		}
	}

	/// Unlist now, as a track that `finished` or left unfinished.
	pub(in crate::model) fn unlist(self, finished: bool) {
		drop(self.finished(finished));
	}

	/// Unlist once dropped, as a track that `finished` or left unfinished: for a caller
	/// holding a lock taken under the broadcast's, which must release it first.
	pub(in crate::model) fn finished(mut self, finished: bool) -> Self {
		self.finished = finished;
		self
	}
}

impl Drop for Unlist {
	fn drop(&mut self) {
		// As listing, unlisting wakes readers who may look the broadcast up again inline.
		let _hold = kio::hold();
		self.state
			.lock()
			.listing
			.unlist_own(&self.key, self.token, self.finished);
	}
}

/// Lists a reserved track once it is accepted with its info.
pub(in crate::model) struct ListOnAccept {
	pub(super) state: SharedBroadcast,
	pub(super) name: Arc<str>,
}

impl ListOnAccept {
	/// List the track with the info it was accepted with. Called outside the broadcast's lock.
	pub(in crate::model) fn list(self, info: &track::Info) -> Unlist {
		// Listing wakes the broadcast's listing readers, who may be polled inline and look the
		// broadcast up again: hold the wakes until the lock drops.
		let _hold = kio::hold();
		let mut state = self.state.lock();
		Unlist::list(
			&self.state,
			&mut state.listing,
			self.name.clone(),
			Listed::Track(info.clone()),
		)
	}
}

/// A change a reader has yet to read.
enum Pending {
	Add(Listed),
	/// The track left, having finished or not.
	Remove {
		finished: bool,
	},
	/// A removal of a track the reader saw, then a track of the same kind and name listed again.
	Readd {
		finished: bool,
		info: Listed,
	},
}

/// One reader's pending changes, keyed by kind and name in the order they happened.
#[derive(Default)]
pub(super) struct Queue {
	pending: Ordered<Key, Pending>,
	sync: SyncPhase,
	/// How the listing ended for this reader, once it did: its broadcast ended, or a newer
	/// reader of the same owner replaced it.
	end: Option<Result<(), Error>>,
}

/// Where one reader's SYNCED stands.
#[derive(Default)]
enum SyncPhase {
	/// The listing has not synced.
	#[default]
	Waiting,
	/// The listing synced: SYNCED goes out once the reader has read these changes, which were
	/// queued when it synced and so lead the queue. A change queued later joins none of them,
	/// so it never postpones SYNCED.
	Owed(HashSet<Key>),
	/// SYNCED went out.
	Sent,
	/// Report the loss before any changes, even if recovery is already owed.
	Incomplete(Option<HashSet<Key>>),
}

impl Queue {
	fn add(&mut self, key: Key, info: Listed) {
		match self.pending.get_mut(&key) {
			Some(pending) => match *pending {
				Pending::Remove { finished } => *pending = Pending::Readd { finished, info },
				// A name is listed once at a time, so only its removal can be pending.
				_ => debug_assert!(false, "a listed track was listed again"),
			},
			None => {
				self.pending.insert(key, Pending::Add(info));
			}
		}
	}

	fn remove(&mut self, key: &Key, finished: bool) {
		match self.pending.get_mut(key) {
			// Never read: the two cancel.
			Some(Pending::Add(_)) => {
				self.pending.remove(key);
				self.dequeued(key);
			}
			Some(pending) => *pending = Pending::Remove { finished },
			None => {
				self.pending.insert(key.clone(), Pending::Remove { finished });
			}
		}
	}

	/// The change queued under `key` left the queue, so SYNCED no longer waits on it.
	fn dequeued(&mut self, key: &Key) {
		if let SyncPhase::Owed(owed) | SyncPhase::Incomplete(Some(owed)) = &mut self.sync {
			owed.remove(key);
		}
	}

	/// The listing synced: SYNCED goes out once what is queued now has been read.
	fn sync(&mut self) {
		let owed = || self.pending.keys().cloned().collect();
		match &mut self.sync {
			SyncPhase::Waiting => self.sync = SyncPhase::Owed(owed()),
			SyncPhase::Incomplete(recovery @ None) => *recovery = Some(owed()),
			_ => {}
		}
	}

	/// Cancel an undelivered sync. A reader that saw it needs one loss,
	/// however often the listing recovers and fails while the reader stalls.
	fn unsync(&mut self) {
		self.sync = match self.sync {
			SyncPhase::Sent | SyncPhase::Incomplete(_) => SyncPhase::Incomplete(None),
			SyncPhase::Waiting | SyncPhase::Owed(_) => SyncPhase::Waiting,
		};
	}

	fn is_ready(&self) -> bool {
		self.end.is_some()
			|| !self.pending.is_empty()
			|| matches!(self.sync, SyncPhase::Owed(_) | SyncPhase::Incomplete(_))
	}

	fn next(&mut self) -> Result<Option<TracksEvent>, Error> {
		match &self.end {
			Some(Err(err)) => return Err(err.clone()),
			// A clean end still reports each track that left before it, and how; an add the
			// reader never read is dropped.
			Some(Ok(())) => {
				while let Some((key, pending)) = self.pending.pop_front() {
					match pending {
						Pending::Add(_) => {}
						Pending::Remove { finished } | Pending::Readd { finished, .. } => {
							return Ok(Some(removal(key, finished)));
						}
					}
				}
				return Ok(None);
			}
			None => {}
		}
		if let SyncPhase::Incomplete(recovery) = &mut self.sync {
			self.sync = recovery.take().map_or(SyncPhase::Waiting, SyncPhase::Owed);
			return Ok(Some(TracksEvent::Incomplete));
		}
		if let SyncPhase::Owed(owed) = &self.sync
			&& owed.is_empty()
		{
			self.sync = SyncPhase::Sent;
			return Ok(Some(TracksEvent::Synced));
		}
		let (key, pending) = self.pending.pop_front().expect("a ready queue has a pending change");
		Ok(Some(match pending {
			// Its add stays queued in place, so SYNCED still waits on it if it did.
			Pending::Readd { finished, info } => {
				self.pending.insert_front(key.clone(), Pending::Add(info));
				removal(key, finished)
			}
			Pending::Add(info) => {
				self.dequeued(&key);
				TracksEvent::Added { name: key.1, info }
			}
			Pending::Remove { finished } => {
				self.dequeued(&key);
				removal(key, finished)
			}
		}))
	}
}

/// The event for `key` leaving the listing.
fn removal((kind, name): Key, finished: bool) -> TracksEvent {
	match finished {
		true => TracksEvent::Finished { kind, name },
		false => TracksEvent::Removed { kind, name },
	}
}

/// The tracks a broadcast lists, from [`Consumer::tracks`].
///
/// Reports every track listed once the listing is complete, then [`TracksEvent::Synced`], then
/// each change as it happens, until the broadcast ends: a clean end comes after each
/// track that left before it, and a track still listed then ends unfinished. Listing a broadcast never
/// requests a track: subscribe to each listed one through [`Consumer::track`].
pub struct Tracks {
	broadcast: Consumer,
	queue: kio::Shared<Queue>,
	key: u64,
	owner: Option<Owner>,
	synced_once: bool,
	resync: bool,
}

/// Options for creating a track-listing cursor.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct TracksOptions {
	/// Report loss and recovery of listing completeness.
	pub resync: bool,
}

impl Tracks {
	/// The next event: `None` once the broadcast ended, or the error that ended
	/// the listing, such as an upstream refusing it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<TracksEvent>, Error>> {
		loop {
			let synced = self.synced_once;
			match ready!(self.poll_next_update(waiter))? {
				Some(TracksEvent::Incomplete) if self.resync => return Poll::Ready(Ok(Some(TracksEvent::Incomplete))),
				Some(TracksEvent::Incomplete) => continue,
				Some(TracksEvent::Synced) if synced && !self.resync => continue,
				Some(event) => return Poll::Ready(Ok(Some(event))),
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// Like [`Self::poll_next`], including loss and recovery of completeness.
	///
	/// This is an internal recovery reader. Public readers use [`Self::poll_next`].
	/// Only hops negotiating track resync can report a loss upstream of them.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub(crate) fn poll_next_update(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<TracksEvent>, Error>> {
		let mut queue = ready!(self.queue.poll(waiter, |queue| match queue.is_ready() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		let event = queue.next()?;
		self.synced_once |= matches!(event, Some(TracksEvent::Synced));
		Poll::Ready(Ok(event))
	}

	/// The broadcast being listed.
	pub fn broadcast(&self) -> &Consumer {
		&self.broadcast
	}
}

impl Drop for Tracks {
	fn drop(&mut self) {
		let mut state = self.broadcast.state.lock();
		state.listing.release(self.key, self.owner, &self.queue);
	}
}

impl Consumer {
	/// List the broadcast's tracks: each one with its info, then
	/// [`TracksEvent::Synced`], then changes as they happen.
	///
	/// Lists the tracks the producer created and any a session answers with, such as a
	/// relay's copy listing its upstream's. A track served only on
	/// request is never listed, and listing never requests one. Fails with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable) once the broadcast has ended.
	pub fn tracks(&self) -> Result<Tracks, Error> {
		self.tracks_with(TracksOptions::default())
	}

	/// List the broadcast's tracks with explicit cursor options.
	pub fn tracks_with(&self, options: TracksOptions) -> Result<Tracks, Error> {
		self.list(None, options)
	}

	/// [`Self::tracks`] for `owner`, ending its older listing of this broadcast with
	/// `Error::Stream(StreamError::Cancel)`.
	// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn tracks_as(&self, owner: Owner) -> Result<Tracks, Error> {
		self.list(Some(owner), TracksOptions::default())
	}

	fn list(&self, owner: Option<Owner>, options: TracksOptions) -> Result<Tracks, Error> {
		let mut state = self.state.lock();
		if state.closing {
			return Err(Error::Stream(crate::StreamError::Unroutable));
		}
		let (queue, key) = state.listing.read(owner);
		drop(state);
		Ok(Tracks {
			broadcast: self.clone(),
			queue,
			key,
			owner,
			synced_once: false,
			resync: options.resync,
		})
	}
}

/// A handler's answer to the broadcast's listings, from [`Requests::lister`](super::Requests::lister).
///
/// A broadcast has at most one. While it exists, readers wait for it to
/// [`sync`](Self::synced) before reporting [`TracksEvent::Synced`]. Answer while [`poll_wanted`](Self::poll_wanted): list what the
/// publisher behind the handler holds and keep it current, then [`clear`](Self::clear)
/// once [`poll_unwanted`](Self::poll_unwanted). Dropping it clears what it listed.
pub struct Lister {
	state: SharedBroadcast,
}

impl Lister {
	/// Fails with [`Error::Duplicate`] while the broadcast has another.
	pub(super) fn new(state: SharedBroadcast) -> Result<Self, Error> {
		{
			let mut state = state.lock();
			if state.listing.lister {
				return Err(Error::Duplicate);
			}
			let was = state.listing.synced();
			state.listing.lister = true;
			state.listing.resync(was);
		}
		Ok(Self { state })
	}

	fn poll_readers(&self, waiter: &kio::Waiter, wanted: bool) -> Poll<Result<(), Error>> {
		let state = ready!(self.state.poll(waiter, |state| {
			match state.closing || state.listing.readers.is_empty() != wanted {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		Poll::Ready(match state.closing {
			true => Err(Error::Closed),
			false => Ok(()),
		})
	}

	/// Ready once anyone lists the broadcast; [`Error::Closed`] once it ended.
	pub fn poll_wanted(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.poll_readers(waiter, true)
	}

	/// Ready once nobody lists the broadcast; [`Error::Closed`] once it ended.
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.poll_readers(waiter, false)
	}

	/// List a track of the kind `info` is: a [`track::Info`] or a [`datagram::Info`]. Fails
	/// with [`Error::Duplicate`] if this answer already lists that kind and name.
	pub fn add(&self, name: impl Into<Arc<str>>, info: impl Into<Listed>) -> Result<(), Error> {
		let mut state = self.state.lock();
		if state.closing {
			return Err(Error::Closed);
		}
		state.listing.answer_add(name.into(), info.into())
	}

	/// Stop listing a track that left unfinished, reported as [`TracksEvent::Removed`].
	/// Fails with `Error::Stream(StreamError::NotFound)` if this answer does not list that kind and name.
	pub fn remove(&self, kind: Kind, name: impl Into<Arc<str>>) -> Result<(), Error> {
		self.unlist((kind, name.into()), false)
	}

	/// Stop listing a track that finished, reported as [`TracksEvent::Finished`]. Fails with
	/// `Error::Stream(StreamError::NotFound)` if this answer does not list that kind and name.
	pub fn finish(&self, kind: Kind, name: impl Into<Arc<str>>) -> Result<(), Error> {
		self.unlist((kind, name.into()), true)
	}

	fn unlist(&self, key: Key, finished: bool) -> Result<(), Error> {
		let mut state = self.state.lock();
		if state.closing {
			return Err(Error::Closed);
		}
		state.listing.answer_remove(&key, finished)
	}

	/// The answer holds everything this hop knows now; later changes are live.
	pub fn synced(&self) {
		let mut state = self.state.lock();
		let was = state.listing.synced();
		state.listing.answered = true;
		state.listing.resync(was);
	}

	/// Keep the inventory while a new answer is pending.
	pub(crate) fn unsync(&self) {
		let mut state = self.state.lock();
		let was = state.listing.synced();
		state.listing.answered = false;
		state.listing.resync(was);
	}

	/// Withdraw the answer: every track it listed, and its sync.
	pub fn clear(&self) {
		self.state.lock().listing.answer_clear();
	}

	/// End every current reader as if the broadcast ended, and withdraw the answer, as
	/// when the publisher behind the handler ends its broadcast first. A later reader
	/// asks again. An origin's front reading this broadcast keeps its own readers on the
	/// last answer until the broadcast closes, so end it too.
	pub fn end(&self) {
		self.detach(Ok(()));
	}

	/// Fail every current reader with `err` and withdraw the answer. A later reader
	/// asks again.
	pub fn abort(&self, err: Error) {
		self.detach(Err(err));
	}

	fn detach(&self, end: Result<(), Error>) {
		let mut state = self.state.lock();
		state.listing.detach(end);
		state.listing.answer_clear();
	}
}

impl Drop for Lister {
	fn drop(&mut self) {
		let mut state = self.state.lock();
		let was = state.listing.synced();
		state.listing.lister = false;
		state.listing.answered = false;
		// Synced from here on, with only the producer's tracks.
		state.listing.unanswer();
		state.listing.resync(was);
	}
}

#[cfg(test)]
#[path = "listing/tests.rs"]
mod tests;
