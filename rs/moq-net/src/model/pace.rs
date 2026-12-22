//! Fastest-reader pacing: how far a group's writer reads ahead of its furthest reader.
//!
//! Readers report the frames they take; a paced writer (a session's ingest) stops reading
//! its upstream stream while it is more than its window past the end of the last frame the
//! fastest reader took, so stream flow control pushes back to the publisher. Only the
//! fastest reader counts: a slower one is never waited on, and falls off the group's
//! front as the live tail sheds.
//!
//! Ingest's window is the stream receive credit its transport grants, capped at [`AHEAD`]
//! (see [`window`]), so a hop holds about what its upstream peer can have in flight on
//! that stream; twice that on a transport that shapes a paced stream's credit to the room
//! left, which then buffers in the group what the transport no longer does. A local
//! writer, which has no transport to keep fed, uses the smaller [`LOCAL`].
//!
//! Progress is in bytes on one scale per group copy: each frame entering the copy's log
//! ends where the frames before it, payload and slot, add up to. A frame larger than the
//! window never stalls its writer, since a reader that took every committed frame is
//! waiting on the writer.
//!
//! Every cursor also registers where it reads next, so a copy under memory pressure can
//! shed what all of its readers took (behind the slowest) before what only the fastest did.

use std::sync::{
	Arc, Mutex, OnceLock, PoisonError, Weak,
	atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence},
};
use std::task::Waker;

use super::cache;
use super::group::{ENTRY_HEAP, Entry, Log, MAX_CACHE_BYTES};
#[cfg(any(test, feature = "async"))]
use crate::transport::ReceiveWindow;
use crate::util::SendCell;

/// The furthest a paced writer runs ahead of its group's fastest reader: half the live
/// tail, so the other half stays behind the fastest reader for slower ones.
pub(crate) const AHEAD: u64 = MAX_CACHE_BYTES / 2;

/// The furthest a local writer runs ahead of its group's fastest reader. It has no stream
/// credit to keep filled, so it buffers only what smooths its own bursts; a single frame
/// larger than this still goes ahead once that reader is waiting on the writer.
pub(crate) const LOCAL: u64 = 2 * 1024 * 1024;

/// How far ingest reading a stream runs ahead of its group's fastest reader: the credit one
/// stream may hold under `receive`, the windows its transport grants, capped at [`AHEAD`].
///
/// A transport that reports no window never pauses a stream, so its window is moot.
#[cfg(any(test, feature = "async"))]
pub(crate) fn window(receive: Option<ReceiveWindow>) -> u64 {
	receive.map_or(AHEAD, |receive| {
		let stream = receive.stream.min(AHEAD);
		receive
			.connection
			.map_or(stream, |connection| stream.min(connection.get()))
	})
}

/// One group copy's reader progress, shared by its writer and every cursor.
pub(super) struct Pace {
	// The copy's committed frames, here so every cursor reads them without the group's lock
	// and a one-frame group allocates no storage of its own. The cell proves an entry `Send + Sync`
	// once here, so the session driver's proof stays within the default recursion limit.
	pub(super) log: SendCell<Log<Entry>>,
	// Where the last frame the fastest reader took ends.
	read: AtomicU64,
	// Where the last committed frame ends.
	written: AtomicU64,
	// Where the last frame shed from the copy's front ends: a reader short of it fell off.
	front: AtomicU64,
	// Set while the writer waits on `read`, so a read wakes it without locking otherwise.
	parked: AtomicBool,
	// The writer's waker: a group has one writer, so one slot, far smaller than a list.
	writer: Mutex<Option<Waker>>,
	// Told when the fastest reader takes a frame the copy still holds, for the session
	// live-edge budget and the pool's unread window. Installed late for a writer that only
	// turns out to pace.
	report: OnceLock<cache::Report>,
	// How many cursors the copy has.
	joined: AtomicUsize,
	// Where each cursor of the copy reads next, and the slowest as a shed last found it.
	readers: Mutex<Readers>,
	// Set when a cursor joins, moves, or leaves, so the next shed looks for the slowest again
	// rather than at every cursor on every write under pressure.
	moved: AtomicBool,
	// The window the writer last paced at: [`AHEAD`] until it paces, the most any writer
	// may run ahead of the fastest reader.
	window: AtomicU64,
	// Whether the writer ever paced: one that never did buffers whatever it is handed.
	paces: AtomicBool,
}

impl Default for Pace {
	fn default() -> Self {
		Self {
			log: SendCell::default(),
			read: AtomicU64::default(),
			written: AtomicU64::default(),
			front: AtomicU64::default(),
			parked: AtomicBool::default(),
			writer: Mutex::default(),
			report: OnceLock::new(),
			joined: AtomicUsize::default(),
			readers: Mutex::default(),
			moved: AtomicBool::default(),
			window: AtomicU64::new(AHEAD),
			paces: AtomicBool::default(),
		}
	}
}

/// One cursor's place, which its copy's [`Pace`] reads to find the slowest.
struct Cursor {
	// The frame it reads next.
	at: AtomicUsize,
	// Set as its cursor drops, before the registration does, so a look racing the drop
	// never counts it.
	gone: AtomicBool,
	// The cache tick its reads last stamped the group at, kept here only to share the
	// allocation: nothing but the cursor reads it.
	refreshed: AtomicU64,
}

/// A copy's cursors: weak, so a cursor dropping leaves nothing to deregister.
#[derive(Default)]
struct Readers {
	cursors: Vec<Weak<Cursor>>,
	// The frame the slowest reads next as the last shed found it, `None` with none left.
	slowest: Option<usize>,
}

/// Where one cursor reads next, registered with its copy's [`Pace`].
pub(super) struct Reading(Arc<Cursor>);

impl Reading {
	/// The cache tick the cursor's reads last stamped its group at.
	#[inline]
	pub fn refreshed(&self) -> u64 {
		self.0.refreshed.load(Ordering::Relaxed)
	}

	/// The cursor's reads stamped its group at `tick`.
	#[inline]
	pub fn refresh(&self, tick: u64) {
		self.0.refreshed.store(tick, Ordering::Relaxed);
	}
}

impl Pace {
	/// Register a cursor reading frame `index` next, its reads last stamped at `refreshed`.
	pub fn join(&self, index: usize, refreshed: u64) -> Reading {
		let reading = Arc::new(Cursor {
			at: AtomicUsize::new(index),
			gone: AtomicBool::new(false),
			refreshed: AtomicU64::new(refreshed),
		});
		let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
		let cursors = &mut readers.cursors;
		// Forget the cursors gone before growing, so churn never grows it past the live ones.
		if cursors.len() == cursors.capacity() {
			cursors.retain(|reader| reader.strong_count() > 0);
		}
		cursors.push(Arc::downgrade(&reading));
		self.moved.store(true, Ordering::Relaxed);
		self.joined.fetch_add(1, Ordering::Relaxed);
		self.recount();
		Reading(reading)
	}

	/// `reading` reads frame `index` next.
	#[inline]
	pub fn at(&self, reading: &Reading, index: usize) {
		if reading.0.at.load(Ordering::Relaxed) != index {
			reading.0.at.store(index, Ordering::Relaxed);
			self.moved();
		}
	}

	/// `reading`'s cursor leaves the copy: it never counts as the slowest again, even to a look
	/// already under way, which then leaves the next to look again.
	pub fn leave(&self, reading: &Reading) {
		reading.0.gone.store(true, Ordering::SeqCst);
		self.joined.fetch_sub(1, Ordering::Relaxed);
		self.recount();
		self.moved.store(true, Ordering::SeqCst);
	}

	/// Report the cursors there are after one joined or left.
	fn recount(&self) {
		// Pairs with `start`: either this finds its report, or its snapshot counts this cursor.
		fence(Ordering::SeqCst);
		self.flush_window();
	}

	/// Note that the slowest cursor may have changed. Writes only once after each shed looked,
	/// so cursors moving under no pressure share the flag's line unmodified.
	#[inline]
	fn moved(&self) {
		if !self.moved.load(Ordering::Relaxed) {
			self.moved.store(true, Ordering::Relaxed);
		}
	}

	/// The frame the slowest live cursor reads next, or `None` with no cursor left: looked for
	/// again only once a cursor joined, moved, or left since the last call, so a write under
	/// pressure while readers stall costs no scan of them.
	///
	/// A cursor moving while this looks may go unseen until the next move. A shed then keeps a
	/// frame it could take, or takes one a rewound reader boards a flight for.
	pub fn slowest(&self) -> Option<usize> {
		let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
		// Cleared before looking, so a move during the look leaves it set for the next.
		if !self.moved.swap(false, Ordering::SeqCst) {
			return readers.slowest;
		}
		let mut slowest = None;
		readers.cursors.retain(|reader| match reader.upgrade() {
			Some(reader) if !reader.gone.load(Ordering::SeqCst) => {
				let at = reader.at.load(Ordering::Relaxed);
				slowest = Some(slowest.map_or(at, |slowest: usize| slowest.min(at)));
				true
			}
			_ => false,
		});
		readers.slowest = slowest;
		slowest
	}

	/// A reader took the frame ending at `end`, and every frame before it.
	#[inline]
	pub fn took(&self, end: u64) {
		// The common case, a reader trailing the fastest one, writes nothing.
		let prior = self.read.load(Ordering::Relaxed);
		if prior >= end {
			return;
		}
		// SeqCst pairs with `park`: either this sees the writer parked, or it sees the read.
		self.read.fetch_max(end, Ordering::SeqCst);
		self.wake();
		if let Some(report) = self.report.get()
			&& end > self.front.load(Ordering::SeqCst)
		{
			if Self::sample(prior, end) {
				self.flush_window();
			}
			report.took();
		}
	}

	/// Install the copy's progress sink before any cursor can join.
	pub fn new(report: Option<cache::Report>) -> Self {
		Self {
			report: report.map(OnceLock::from).unwrap_or_default(),
			..Self::default()
		}
	}

	/// Report the taken frames the copy still holds again, as a frame read does: a shed that
	/// had to leave some now may take them.
	pub fn retake(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes: either that shed sees what made
		// the frames sheddable, or this sees the track unlisted.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get()
			&& self.read() > self.front.load(Ordering::SeqCst)
		{
			report.took();
		}
	}

	/// Report the taken frames the copy holds again, even when every slice they came from is shed:
	/// a shed that had to leave inflated ones now may take them.
	pub fn retake_inflated(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes, as [`Self::retake`] does.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get() {
			report.took();
		}
	}

	/// The inflated copy this group shares with its other copies decoded further, which may let
	/// the live edge shed more of its slices, even when this copy is not the edge: the edge's
	/// own reads cannot tell.
	pub fn decoded(&self) {
		// SeqCst pairs with the fence a reclaim's shed takes, as [`Self::retake`] does.
		std::sync::atomic::fence(Ordering::SeqCst);
		if let Some(report) = self.report.get() {
			report.decoded();
		}
	}

	/// Wake the writer, if parked, since what it waits on changed.
	fn wake(&self) {
		// A load first, so a writer not parked costs a read rather than a locked swap; still
		// SeqCst, to stay in the order `park` pairs with.
		if self.parked.load(Ordering::SeqCst) && self.parked.swap(false, Ordering::SeqCst) {
			let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner).take();
			// Through kio, so a wake made under a hold (a reclaim's) waits for it.
			if let Some(writer) = writer {
				kio::wake(writer);
			}
		}
	}

	/// A reader took every frame committed so far, such as by taking the open one.
	pub fn took_committed(&self) {
		self.took(self.written());
	}

	// Keep small groups exact. For longer runs, sample both ends together at the
	// pool's settlement cadence, bounding drift to one batch per copy.
	#[inline]
	fn sample(prior: u64, end: u64) -> bool {
		prior < cache::WRITE_CHARGE_THRESHOLD
			|| prior / cache::WRITE_CHARGE_THRESHOLD != end / cache::WRITE_CHARGE_THRESHOLD
	}

	fn snapshot(&self, window: &mut cache::Window) {
		window.readers = self.joined.load(Ordering::Relaxed);
		window.written = self.written();
		// The log's inline slot is already pinned in the entry overhead.
		window.front = self.read().max(self.front.load(Ordering::Acquire)).max(ENTRY_HEAP);
	}

	/// Flush any partial batch at the end of a copy.
	#[inline(never)]
	pub fn flush_window(&self) {
		if let Some(report) = self.report.get() {
			report.update(|window| self.snapshot(window));
		}
	}

	/// Count a committed frame costing `cost`, returning where it ends.
	///
	/// Called under the group's lock, so commits never race.
	pub fn commit(&self, cost: u64) -> u64 {
		let prior = self.written();
		let end = prior + cost;
		self.written.store(end, Ordering::Release);
		if self.report.get().is_some() && Self::sample(prior, end) {
			self.flush_window();
		}
		end
	}

	/// The copy shed every frame up to the one ending at `end`, which may leave the
	/// fastest reader fallen off, so the writer no longer waits on it.
	pub fn shed(&self, end: u64) {
		// SeqCst pairs with `park`, as a read does.
		self.front.fetch_max(end, Ordering::SeqCst);
		if end > self.read() {
			self.flush_window();
		}
		self.wake();
	}

	/// Where the last committed frame ends.
	pub fn written(&self) -> u64 {
		self.written.load(Ordering::Acquire)
	}

	/// Where the last frame the fastest reader took ends.
	pub fn read(&self) -> u64 {
		self.read.load(Ordering::Acquire)
	}

	/// Whether a writer `partial` bytes into an uncommitted frame is more than `window`
	/// bytes past the fastest reader, given it read up to `read`.
	///
	/// Never while that reader took every committed frame, since it is waiting on the
	/// writer, nor once the frames it has yet to take were shed, since it fell off.
	pub fn paced(&self, read: u64, partial: u64, window: u64) -> bool {
		let written = self.written();
		read < written && read >= self.front.load(Ordering::SeqCst) && written.saturating_add(partial) - read > window
	}

	/// Whether the writer is paced, as [`Self::paced`] judges it now.
	pub fn ahead(&self, partial: u64, window: u64) -> bool {
		self.paced(self.read.load(Ordering::SeqCst), partial, window)
	}

	/// The writer paces from now on, so the pool counts what its fastest reader has yet to
	/// take as pinned through `report`, unless the copy already has one.
	#[cold]
	pub fn start(&self, report: Option<cache::Report>) {
		if let Some(report) = report {
			self.report.get_or_init(|| report).open();
			// Pairs with `recount`.
			fence(Ordering::SeqCst);
			self.flush_window();
		}
		self.paces.store(true, Ordering::Relaxed);
	}

	pub fn pace_at(&self, window: u64) {
		if self.window.load(Ordering::Relaxed) != window {
			self.window.store(window, Ordering::Relaxed);
		}
	}

	/// Whether the writer waits for the fastest reader, which bounds what that reader has yet
	/// to take.
	pub fn paces(&self) -> bool {
		self.paces.load(Ordering::Relaxed)
	}

	/// How far the writer may run ahead of the fastest reader: the window it last paced at, or
	/// [`AHEAD`] until it paces.
	pub fn window(&self) -> u64 {
		self.window.load(Ordering::Relaxed)
	}

	/// How many more bytes a writer `partial` bytes into an uncommitted frame may take
	/// before it is more than `window` past the fastest reader, or `None` once nothing holds
	/// it back: that reader fell off, or the writer is past the window with no reader owed
	/// the group (`owed` false, asked only then), so it reads on and sheds.
	///
	/// Measured from where readers got even before one holds the group, since the first to
	/// arrive starts there.
	pub fn room(&self, partial: u64, window: u64, owed: impl FnOnce() -> bool) -> Option<u64> {
		let read = self.read.load(Ordering::SeqCst);
		if read < self.front.load(Ordering::SeqCst) {
			return None;
		}
		let lead = self.written().saturating_add(partial).saturating_sub(read);
		match window.checked_sub(lead) {
			Some(room) => Some(room),
			None => owed().then_some(0),
		}
	}

	/// Register `waiter` for the next read or shed, returning how far readers got, read
	/// after registering so a read in between is never missed; [`Self::paced`] reads the
	/// front after it too.
	pub fn park(&self, waiter: &kio::Waiter) -> u64 {
		let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
		match &mut *writer {
			Some(waker) => waker.clone_from(waiter.waker()),
			None => *writer = Some(waiter.waker().clone()),
		}
		drop(writer);
		self.parked.store(true, Ordering::SeqCst);
		self.read.load(Ordering::SeqCst)
	}
}

#[cfg(test)]
mod tests;

// Share the finite environment with kuic's lease model without a dependency cycle.
#[cfg(all(test, feature = "async"))]
#[path = "../../../kuic/src/connection/streams/lease/budget.rs"]
pub(crate) mod budget;
