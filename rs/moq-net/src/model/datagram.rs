//! Datagram tracks: live, unreliable payloads addressed by their timestamp.
//!
//! A datagram track is fixed as one when it is created, independent of any stream track of
//! the same name. Each datagram is one self-contained payload carried in a single QUIC
//! datagram: best-effort, unordered, and never retransmitted, cached, or fetched. Its
//! [`Timestamp`] is its one key, as a group's start is, and it has no group.
//!
//! A broadcast creates a [`Producer`] with
//! [`broadcast::Producer::create_datagrams`](crate::broadcast::Producer::create_datagrams),
//! and a reader asks for a [`Consumer`] with
//! [`broadcast::Consumer::datagrams`](crate::broadcast::Consumer::datagrams). A consumer
//! is live from when it is created: it never receives a datagram written before it. A
//! created track is in the broadcast's [listing](crate::broadcast::Tracks) until it ends.
//!
//! Delivery is best-effort per hop: a session drops (with a debug log) any datagram whose
//! encoded body exceeds the transport's datagram size, and sessions that can't carry
//! datagrams at all (moq-lite before 05, or stream-only transports like WebSocket) never
//! deliver them. Moq-transport maps a datagram track onto SUBSCRIBE and OBJECT_DATAGRAM,
//! with the timestamp's value as the group ID and object ID 0.
//!
//! Moq-lite 07 asks for a datagram track on a request of its own. Moq-lite 05 and 06 carry a
//! name's groups and datagrams on one subscription, as moq-transport does: a session serves
//! an old subscription with both of the name's tracks, and a subscriber keeps only the kind
//! it asked for, sharing one subscription with any reader of the other kind. Two limits
//! follow on those versions:
//!
//! - A subscription carries the datagram track that exists when it starts, so create a
//!   name's datagram track before, or with, its stream track.
//! - The wire never says a name has no datagram track, so a datagram reader of a name with
//!   only a stream track receives nothing until that track ends.
//! - The wire never says which kind a subscription asks for, so a publisher serves it from
//!   the stream track when one is published, and otherwise from whichever kind answers
//!   first: a local datagram track answers without waiting for a stream request handler,
//!   which need not answer a name it doesn't serve.

use std::{
	cell::RefCell,
	collections::VecDeque,
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};

use bytes::Bytes;

use crate::{Error, Result, Timescale, Timestamp, broadcast, clock::Instant, stats};

/// Hard ceiling on a datagram payload, matching the QUIC DATAGRAM frame limit.
///
/// This only bounds buffering; the real limit is per hop. Each session drops a datagram whose
/// encoded body exceeds the transport's current datagram size (roughly the path MTU minus QUIC
/// and MoQ header overhead), so callers should keep payloads well below the minimum path MTU
/// of 1200 bytes (e.g. a single audio frame).
pub(crate) const MAX_PAYLOAD: usize = u16::MAX as usize;

/// How many bytes, by [`Stored::cost`], a track holds for consumers that have not read them
/// yet, beyond which it drops the oldest, though never the newest. A consumer that fell
/// further behind skips to the oldest one still held.
///
/// The buffer only carries datagrams across the hop from a writer to the session that
/// flushes them to the transport, so it holds a burst no larger than a UDP socket would
/// take at once: Linux's default send buffer (`net.core.wmem_default`).
const MAX_BUFFERED_BYTES: usize = 212_992;

/// How long a track holds a datagram after it was written. Long enough for the session's
/// sender to be scheduled, short enough that a reader that stalled resumes live rather
/// than queuing stale datagrams ahead of fresh ones. A track stamps and ages its datagrams on
/// the one clock it captured when created, read live, so a writer and a reader on different
/// workers or runtimes agree on a datagram's age.
const MAX_AGE: Duration = Duration::from_millis(20);

/// What each held datagram costs beyond its payload, so empty payloads are bounded too.
const ENTRY_COST: usize = 64;

/// The default subscriber priority of a [`Consumer`].
const DEFAULT_PRIORITY: i8 = 0;

/// A single unreliable payload: its timestamp and the bytes.
///
/// The timestamp is the datagram's key, as a group's start is: the same key always carries the
/// same payload, and new content takes a fresh key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
	/// The datagram's key: its presentation time in the track's timescale, or on a scale-less
	/// track a bare [`Timestamp::unscaled`] key.
	pub timestamp: Timestamp,
	/// The datagram payload.
	pub payload: Bytes,
}

impl Datagram {
	/// A datagram keyed by `timestamp`.
	pub fn new<B: crate::IntoBytes>(timestamp: Timestamp, payload: B) -> Self {
		Self {
			timestamp,
			payload: payload.into_bytes(),
		}
	}
}

/// A buffered datagram with the key it arrived under on a hop that can't derive it.
struct Stored {
	datagram: Datagram,
	/// The key the datagram carried on a legacy hop: a moq-lite 05/06 sequence, or a
	/// moq-transport Group ID. A hop to the same kind of peer sends it again verbatim, since
	/// two payloads at one timestamp stay distinct under it. `None` from a producer.
	wire: Option<u64>,
	/// How many consumers have yet to read it: those live when it was written, plus clones
	/// since of one that had not read it.
	unread: usize,
	/// When it was written, which [`MAX_AGE`] counts from.
	written: Instant,
}

impl Stored {
	/// What holding it costs against [`MAX_BUFFERED_BYTES`].
	fn cost(&self) -> usize {
		self.datagram.payload.len() + ENTRY_COST
	}

	/// Whether it is older than [`MAX_AGE`] at `now`.
	fn expired(&self, now: Instant) -> bool {
		now.saturating_duration_since(self.written) > MAX_AGE
	}
}

/// Publisher-side properties of a datagram track, fixed when it is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Info {
	/// Units per second of each datagram's timestamp, or `None` for a track without one.
	///
	/// A track is all timed or all untimed: a write that doesn't match is refused with
	/// [`StreamError::TimestampMismatch`](crate::StreamError::TimestampMismatch).
	pub timescale: Option<Timescale>,
	/// The publisher's priority for this track, higher first, defaulting to 0. It breaks
	/// ties between subscriptions of equal subscriber priority.
	pub priority: i8,
}

impl Info {
	/// Set the timestamp scale, or `None` for an untimed track, returning `self` for chaining.
	pub fn with_timescale(mut self, timescale: impl Into<Option<Timescale>>) -> Self {
		self.timescale = timescale.into();
		self
	}

	/// Set the publisher's priority, returning `self` for chaining.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}

	/// `timestamp` at this track's [`timescale`](Self::timescale).
	///
	/// A track is all timed or all scale-less: a timestamp that doesn't match it, or one the
	/// track's scale can't hold, is [`StreamError::TimestampMismatch`](crate::StreamError::TimestampMismatch). A writer that changes
	/// state before its datagram reaches the track, such as encrypting it, rescales first so
	/// a refused timestamp changes nothing.
	pub fn rescale(&self, timestamp: Timestamp) -> Result<Timestamp> {
		match (timestamp.scale(), self.timescale) {
			(Some(_), Some(timescale)) => timestamp
				.convert(timescale)
				.map_err(|_| Error::Stream(crate::StreamError::TimestampMismatch)),
			(None, None) => Ok(timestamp),
			_ => Err(Error::Stream(crate::StreamError::TimestampMismatch)),
		}
	}

	/// Produce a standalone datagram track with this info, outside any broadcast.
	#[cfg(test)]
	pub(crate) fn produce(self, name: impl Into<Arc<str>>) -> Producer {
		Producer::new(name.into(), Some(self))
	}
}

struct State {
	// `None` while a request waits for a handler to accept it.
	info: Option<Info>,
	// What [`MAX_AGE`] is measured on, for every handle wherever it runs.
	clock: super::clock::Captured,
	// Behind a `RefCell` under the state's lock, so a read can count down and drop what
	// nobody has left to read without marking the state modified, which would wake every
	// parked consumer: dropping held datagrams never gives one something to read.
	held: RefCell<Held>,
	// Set once the track ends: `Ok` for a finish.
	end: Option<Result<()>>,
	// Live producer-side handles: producers and an unanswered request.
	producers: usize,
	// Each live consumer's priority, or None for passive forwarding over an existing stream.
	priorities: super::slots::Slots<Option<i8>>,
	// The broadcast's listing of a track its producer created, withdrawn once the track ends.
	listed: Option<broadcast::Unlist>,
}

/// The datagrams some consumer has yet to read.
#[derive(Default)]
struct Held {
	buffer: VecDeque<Stored>,
	// What `buffer` holds, by [`Stored::cost`].
	bytes: usize,
	// The absolute index of `buffer[0]`, so consumers keep a cursor past what was dropped.
	offset: u64,
}

impl Held {
	/// The absolute index one past the newest held datagram.
	fn end(&self) -> u64 {
		self.offset + self.buffer.len() as u64
	}

	/// Drop the oldest datagrams every consumer has read or that expired, then the oldest
	/// over the budget, though never the newest.
	fn trim(&mut self, now: Instant) {
		while let Some(oldest) = self.buffer.front() {
			let gone = oldest.unread == 0 || oldest.expired(now);
			if !gone && (self.bytes <= MAX_BUFFERED_BYTES || self.buffer.len() == 1) {
				break;
			}
			let dropped = self.buffer.pop_front().expect("not empty");
			self.bytes -= dropped.cost();
			self.offset += 1;
		}
	}

	/// Count a consumer at `cursor` in (`add`) or out of the held datagrams it has yet to read.
	fn count_unread(&mut self, cursor: u64, add: bool) {
		let start = cursor.saturating_sub(self.offset) as usize;
		for stored in self.buffer.iter_mut().skip(start) {
			match add {
				true => stored.unread += 1,
				false => stored.unread -= 1,
			}
		}
	}

	/// Drop what is buffered: nobody can read it any more. A consumer joining later starts
	/// past it, so this holds for an ended track once its last consumer leaves.
	fn release(&mut self) {
		self.offset = self.end();
		self.buffer.clear();
		self.bytes = 0;
	}

	/// Whether a consumer at `cursor` has a datagram to read at `now`: past what was dropped,
	/// it reads the oldest one still held that has not expired. Datagrams are held in write
	/// order, so the newest is the last to expire.
	fn has_next(&self, cursor: u64, now: Instant) -> bool {
		self.end() > cursor && self.buffer.back().is_some_and(|newest| !newest.expired(now))
	}
}

impl State {
	fn has_next(&self, cursor: u64, now: Instant) -> bool {
		self.held.borrow().has_next(cursor, now)
	}

	fn closed(&self) -> Result<()> {
		match &self.end {
			None => Ok(()),
			Some(Ok(())) => Err(Error::Closed),
			Some(Err(err)) => Err(err.clone()),
		}
	}

	/// Hold `datagram` for the live consumers. With none there is nobody to hold it for: a
	/// consumer joining later starts past it.
	fn push(&mut self, datagram: Datagram, wire: Option<u64>) {
		let readers = self.priorities.len();
		if readers == 0 {
			return;
		}
		// Read under the lock, so the buffer stays in stamp order and the newest is the last to expire.
		let now = self.clock.now();
		let stored = Stored {
			datagram,
			wire,
			unread: readers,
			written: now,
		};
		let held = self.held.get_mut();
		held.bytes += stored.cost();
		held.buffer.push_back(stored);
		held.trim(now);
	}

	/// End the track, returning its listing to withdraw once this lock is released, since
	/// the broadcast's lock is taken first.
	#[must_use = "drop the listing after releasing the lock"]
	fn end(&mut self, end: Result<()>) -> Option<broadcast::Unlist> {
		if self.end.is_some() {
			return None;
		}
		let finished = end.is_ok();
		// A finish leaves what is buffered for the consumers already reading; an error
		// ends the track at once, so nobody reads what is left.
		let unread = end.is_err() || self.priorities.is_empty();
		self.end = Some(end);
		if unread {
			self.held.get_mut().release();
		}
		self.listed.take().map(|listed| listed.finished(finished))
	}

	fn priority(&self) -> Option<i8> {
		self.priorities.values().filter_map(|priority| *priority).max()
	}
}

/// The broadcast's handle on a datagram track, which keeps nothing alive.
#[derive(Clone)]
pub(super) struct Weak {
	name: Arc<str>,
	state: kio::Shared<State>,
}

impl Weak {
	/// Join the track as a new consumer, unless it already ended.
	pub(super) fn try_consume(&self, stats: stats::Scope) -> Option<Consumer> {
		Consumer::join(self.name.clone(), &self.state, stats, Some(DEFAULT_PRIORITY))
	}

	/// Observe a live track without adding demand; its stream subscription already holds that.
	pub(super) fn observe(&self, stats: stats::Scope) -> Option<Consumer> {
		Consumer::join(self.name.clone(), &self.state, stats, None)
	}
}

impl super::WeakEntry for Weak {
	fn is_closed(&self) -> bool {
		self.state.read().end.is_some()
	}

	fn same_channel(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// Writes datagrams to a datagram track.
///
/// Clones share the track. The track ends on [`Self::finish`], or the last producer dropping,
/// which consumers see as [`Error::Dropped`], or [`StreamError::Unroutable`](crate::StreamError::Unroutable) once its broadcast
/// closed.
pub struct Producer {
	name: Arc<str>,
	info: Info,
	state: kio::Shared<State>,
	stats: stats::Scope,
	// The value `poll_priority_changed` last returned, or `None` before it returned any.
	prev: Option<Option<i8>>,
	// The broadcast the track was created or requested in, whose closing ends a track still
	// read when its last producer drops with `Unroutable`.
	home: Option<broadcast::Home>,
}

impl Producer {
	pub(super) fn new(name: Arc<str>, info: Option<Info>) -> Self {
		let state = State {
			info,
			clock: super::clock::Captured::current(),
			held: Default::default(),
			end: None,
			producers: 1,
			priorities: Default::default(),
			listed: None,
		};
		Self {
			name,
			info: info.unwrap_or_default(),
			state: kio::Shared::new(state),
			stats: stats::Scope::default(),
			prev: None,
			home: None,
		}
	}

	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// Tie the track to `home`, the broadcast it was created in.
	pub(super) fn homed(mut self, home: broadcast::Home) -> Self {
		self.home = Some(home);
		self
	}

	/// Keep the track in its broadcast's listing until it ends. Called under the broadcast's lock.
	pub(super) fn listed(self, unlist: broadcast::Unlist) -> Self {
		self.state.lock().listed = Some(unlist);
		self
	}

	pub(super) fn weak(&self) -> Weak {
		Weak {
			name: self.name.clone(),
			state: self.state.clone(),
		}
	}

	/// The track's name within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The track's properties.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// Write a datagram, keyed by its timestamp.
	///
	/// The same timestamp must always carry the same payload, and new content takes a fresh
	/// one, as a group's start does; the track doesn't check, and delivers a repeat or an older
	/// key, since datagrams are unordered. A timestamp that doesn't match the track's
	/// [`timescale`](Info::timescale) is [`StreamError::TimestampMismatch`](crate::StreamError::TimestampMismatch). Keep payloads well under
	/// the 1200-byte minimum path MTU: a hop drops a datagram that does not fit.
	pub fn write(&mut self, datagram: Datagram) -> Result<()> {
		self.push(datagram, None)
	}

	/// [`Self::write`] a datagram a legacy hop delivered under `wire`, so a hop to the same
	/// kind of peer can send that key again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn write_wire(&mut self, datagram: Datagram, wire: u64) -> Result<()> {
		self.push(datagram, Some(wire))
	}

	fn push(&mut self, mut datagram: Datagram, wire: Option<u64>) -> Result<()> {
		if datagram.payload.len() > MAX_PAYLOAD {
			return Err(Error::Stream(crate::StreamError::FrameTooLarge));
		}
		let mut state = self.state.lock();
		state.closed()?;
		datagram.timestamp = self.info.rescale(datagram.timestamp)?;
		self.stats.meter().datagram(datagram.payload.len() as u64);
		state.push(datagram, wire);
		Ok(())
	}

	/// A new consumer of the track, starting with the next datagram written.
	pub fn consume(&self) -> Consumer {
		Consumer::join(
			self.name.clone(),
			&self.state,
			stats::Scope::default(),
			Some(DEFAULT_PRIORITY),
		)
		.unwrap_or_else(|| Consumer::ended(self.name.clone(), &self.state))
	}

	/// End the track cleanly: consumers read `None` once they have read what is buffered.
	pub fn finish(self) {
		let unlist = self.state.lock().end(Ok(()));
		drop(unlist);
	}

	/// End the track with an error, for a session or relay resetting it on the wire.
	///
	/// Publishers stop a track by dropping it instead, which carries no error.
	pub(crate) fn abort(self, err: Error) {
		let unlist = self.state.lock().end(Err(err));
		drop(unlist);
	}

	/// The highest subscriber priority among the track's consumers, or `None` when it has none.
	pub fn priority(&self) -> Option<i8> {
		self.state.read().priority()
	}

	/// [`priority`](Self::priority) once it differs from what this handle last returned:
	/// immediately on the first call, then on each change.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_priority_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<i8>> {
		let priority = match self.prev {
			None => self.priority(),
			Some(last) => ready!(self.poll_priority(waiter, last)),
		};
		self.prev = Some(priority);
		Poll::Ready(priority)
	}

	/// Resolves to [`Self::priority`] once it differs from `last`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_priority(&self, waiter: &kio::Waiter, last: Option<i8>) -> Poll<Option<i8>> {
		let state = ready!(self.state.poll(waiter, |state| match state.priority() == last {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}));
		Poll::Ready(state.priority())
	}

	/// Ready once the track has no consumer; see [`Self::close_unused`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_unused(&self, waiter: &kio::Waiter) -> Poll<()> {
		let _state = ready!(self.state.poll(waiter, |state| match state.priorities.is_empty() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(())
	}

	/// End the track with `Error::Stream(StreamError::Cancel)` if it has no consumer, returning whether it ended.
	///
	/// Atomic with a consumer joining, so a session letting an unread track go never strands
	/// a reader that arrived meanwhile: that reader either keeps the track or finds it ended
	/// and asks for it again.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn close_unused(&self) -> bool {
		let mut state = self.state.lock();
		if !state.priorities.is_empty() {
			return false;
		}
		let unlist = state.end(Err(Error::Stream(crate::StreamError::Cancel)));
		drop(state);
		drop(unlist);
		true
	}

	/// Whether this is the same track as `other`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

impl Clone for Producer {
	fn clone(&self) -> Self {
		self.state.lock().producers += 1;
		Self {
			name: self.name.clone(),
			info: self.info,
			state: self.state.clone(),
			stats: self.stats.clone(),
			prev: None,
			home: self.home.clone(),
		}
	}
}

impl Drop for Producer {
	fn drop(&mut self) {
		// Read before the track's lock, which the broadcast's precedes. A broadcast that went
		// offline sends a reader to another route rather than leaving it on a dropped producer.
		let err = match self.home.as_ref().is_some_and(|home| home.closing()) {
			true => Error::Stream(crate::StreamError::Unroutable),
			false => Error::Dropped,
		};
		let mut state = self.state.lock();
		state.producers -= 1;
		if state.producers == 0 {
			let unlist = state.end(Err(err));
			drop(state);
			drop(unlist);
		}
	}
}

/// A datagram track a consumer asked for that a handler has yet to serve.
///
/// Yielded by [`broadcast::DatagramRequests::poll_requested`](crate::broadcast::DatagramRequests::poll_requested).
/// [`Self::accept`] it with the track's [`Info`] to start producing, or [`Self::reject`] it.
/// Dropping it rejects it with [`Error::Dropped`].
pub struct Request {
	producer: Producer,
	// Handed to the producer once accepted: a request is dropped under its broadcast's lock,
	// where its producer must not read the broadcast.
	home: Option<broadcast::Home>,
}

impl Request {
	pub(super) fn new(name: Arc<str>) -> Self {
		Self {
			producer: Producer::new(name, None),
			home: None,
		}
	}

	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.producer = self.producer.with_stats(scope);
		self
	}

	/// Tie the track to `home`, the broadcast it was requested in, once accepted.
	pub(super) fn homed(mut self, home: broadcast::Home) -> Self {
		self.home = Some(home);
		self
	}

	pub(super) fn weak(&self) -> Weak {
		self.producer.weak()
	}

	/// The requested track's name.
	pub fn name(&self) -> &str {
		self.producer.name()
	}

	/// Whether the request ended, such as by its last waiting consumer leaving.
	pub(super) fn is_closed(&self) -> bool {
		self.producer.state.read().end.is_some()
	}

	/// The highest subscriber priority among the consumers waiting, or `None` once they all left.
	pub fn priority(&self) -> Option<i8> {
		self.producer.priority()
	}

	/// [`Producer::poll_unused`] for a request.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn poll_unused(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.producer.poll_unused(waiter)
	}

	/// [`Producer::close_unused`] for a request nobody waits for any more.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn close_unused(&self) -> bool {
		self.producer.close_unused()
	}

	/// Serve the track with `info`, returning its producer.
	pub fn accept(self, info: Info) -> Producer {
		let mut producer = self.producer;
		producer.state.lock().info = Some(info);
		producer.info = info;
		producer.home = self.home;
		producer
	}

	/// Refuse the track: its consumers read `err`.
	pub fn reject(self, err: Error) {
		self.producer.abort(err);
	}
}

/// Reads a datagram track's datagrams, in arrival order, from when it was created.
///
/// Each consumer holds a subscriber priority that the track's publisher sees aggregated as
/// the highest among its consumers. A clone keeps the original's priority and position.
pub struct Consumer {
	name: Arc<str>,
	state: kio::Shared<State>,
	// This consumer's entry in `State::priorities`, or `None` for one created on an ended track.
	slot: Option<u64>,
	// The absolute index of the next datagram to read.
	cursor: u64,
	stats: stats::Scope,
	// A wire publisher counts each datagram once the transport takes it, see [`Self::delegate`].
	delegated: bool,
}

/// A datagram with the key a legacy hop delivered it under, if one did.
type Delivered = (Datagram, Option<u64>);

impl Consumer {
	/// Join a live track, or `None` once it ended.
	fn join(name: Arc<str>, state: &kio::Shared<State>, stats: stats::Scope, priority: Option<i8>) -> Option<Self> {
		let mut guard = state.lock();
		if guard.end.is_some() {
			return None;
		}
		let slot = guard.priorities.insert(priority);
		let cursor = guard.held.get_mut().end();
		drop(guard);
		Some(Self {
			name,
			state: state.clone(),
			slot: Some(slot),
			cursor,
			stats,
			delegated: false,
		})
	}

	fn ended(name: Arc<str>, state: &kio::Shared<State>) -> Self {
		// Past what a finish left buffered, which is for the consumers already reading.
		let cursor = state.read().held.borrow().end();
		Self {
			name,
			state: state.clone(),
			slot: None,
			cursor,
			stats: stats::Scope::default(),
			delegated: false,
		}
	}

	/// Stop counting datagrams as they are read, and return the scope a wire publisher
	/// counts each one under once the transport takes it.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn delegate(&mut self) -> stats::Scope {
		self.delegated = true;
		self.stats.clone()
	}

	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// The track's name within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The track's properties, once its publisher accepted it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_info(&self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		let state = ready!(
			self.state
				.poll(waiter, |state| match state.info.is_some() || state.end.is_some() {
					true => Poll::Ready(()),
					false => Poll::Pending,
				})
		);
		match (state.info, &state.end) {
			(Some(info), _) => Poll::Ready(Ok(info)),
			(None, Some(Err(err))) => Poll::Ready(Err(err.clone())),
			(None, _) => Poll::Ready(Err(Error::Closed)),
		}
	}

	/// The next datagram, or `None` once the track finished and this consumer read what it
	/// buffered. An aborted track errors at once.
	///
	/// A consumer that fell behind skips the datagrams the track no longer holds.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Datagram>>> {
		let next = ready!(self.poll_recv_wire(waiter))?;
		Poll::Ready(Ok(next.map(|(datagram, _)| datagram)))
	}

	/// [`Self::poll_recv`] with the key a legacy hop delivered the datagram under, if one did.
	pub(crate) fn poll_recv_wire(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Delivered>>> {
		let cursor = self.cursor;
		let counted = self.slot.is_some();
		let mut now = None;
		let state = ready!(self.state.poll(waiter, |state| {
			let at = *now.insert(state.clock.now());
			let next = state.has_next(cursor, at);
			// With nothing fresh to read, still drop what expired, so an idle track doesn't hold
			// a stale burst until its next write. Through the shared borrow, which wakes nobody.
			if !next && counted {
				state.held.borrow_mut().trim(at);
			}
			match state.end.is_some() || next {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		let now = now.expect("judged under the lock");
		// Buffered datagrams first: a finished track still delivers them.
		if !state.has_next(cursor, now) {
			let end = state.end.clone().expect("ready only once ended or buffered");
			return Poll::Ready(end.map(|()| None));
		}
		// Skip what expired; one remains, since the newest has not. Only a consumer with a slot
		// counts in, and counts out of each datagram it passes, dropping what nobody has left
		// to read through the shared borrow, which wakes nobody.
		let mut held = state.held.borrow_mut();
		let mut index = self.cursor.max(held.offset);
		let (datagram, wire) = loop {
			let offset = held.offset;
			let stored = &mut held.buffer[(index - offset) as usize];
			if self.slot.is_some() {
				stored.unread -= 1;
			}
			if !stored.expired(now) {
				break (stored.datagram.clone(), stored.wire);
			}
			index += 1;
		};
		if self.slot.is_some() {
			held.trim(now);
		}
		drop(held);
		drop(state);
		self.cursor = index + 1;
		if !self.delegated {
			self.stats.meter().datagram(datagram.payload.len() as u64);
		}
		Poll::Ready(Ok(Some((datagram, wire))))
	}

	/// This consumer's subscriber priority.
	pub fn priority(&self) -> i8 {
		self.slot
			.and_then(|slot| self.state.read().priorities.get(slot).copied().flatten())
			.unwrap_or(DEFAULT_PRIORITY)
	}

	/// Set this consumer's subscriber priority, higher first.
	pub fn set_priority(&mut self, priority: i8) {
		if let Some(slot) = self.slot {
			self.state.lock().priorities[slot] = Some(priority);
		}
	}

	/// Another consumer at the same position that adds no demand, until its priority is set.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn observe(&self) -> Self {
		let slot = self.slot.map(|_| {
			let mut state = self.state.lock();
			state.held.get_mut().count_unread(self.cursor, true);
			state.priorities.insert(None)
		});
		Self {
			name: self.name.clone(),
			state: self.state.clone(),
			slot,
			cursor: self.cursor,
			stats: self.stats.clone(),
			delegated: false,
		}
	}

	/// Whether this reads the same track as `other`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

impl Clone for Consumer {
	fn clone(&self) -> Self {
		let slot = self.slot.map(|slot| {
			let mut state = self.state.lock();
			state.held.get_mut().count_unread(self.cursor, true);
			let priority = state.priorities[slot];
			state.priorities.insert(priority)
		});
		Self {
			name: self.name.clone(),
			state: self.state.clone(),
			slot,
			cursor: self.cursor,
			stats: self.stats.clone(),
			delegated: self.delegated,
		}
	}
}

impl Drop for Consumer {
	fn drop(&mut self) {
		if let Some(slot) = self.slot {
			let mut state = self.state.lock();
			state.priorities.remove(slot);
			let now = state.clock.now();
			let held = state.held.get_mut();
			held.count_unread(self.cursor, false);
			held.trim(now);
			// Nobody waits for a request no handler accepted yet: withdraw it, so a handler
			// that stops polling never holds requests nobody reads.
			if state.priorities.is_empty() && state.info.is_none() {
				let unlisted = state.end(Err(Error::Stream(crate::StreamError::Cancel)));
				debug_assert!(
					unlisted.is_none(),
					"only a created track is listed, and it has its info"
				);
			}
			// The last reader of a finished track leaves what it never read.
			if state.priorities.is_empty() && state.end.is_some() {
				state.held.get_mut().release();
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn recv(consumer: &mut Consumer) -> Poll<Result<Option<Datagram>>> {
		consumer.poll_recv(&kio::Waiter::noop())
	}

	/// A scale-less datagram's timestamp: its sequence.
	fn seq(sequence: u64) -> Timestamp {
		Timestamp::unscaled(sequence)
	}

	fn ms(millis: u64) -> Timestamp {
		Timestamp::from_millis(millis).unwrap()
	}

	fn sequence(consumer: &mut Consumer) -> u64 {
		match recv(consumer) {
			Poll::Ready(Ok(Some(datagram))) => datagram.timestamp.value(),
			other => panic!("expected a datagram, got {other:?}"),
		}
	}

	#[test]
	fn passive_forwarding_keeps_the_tail_without_adding_demand() {
		let mut producer = Info::default().produce("audio");
		let mut observer = producer.weak().observe(stats::Scope::default()).unwrap();
		let mut copy = observer.clone();
		assert_eq!(producer.priority(), None);
		let mut reader = producer.consume();
		reader.set_priority(-7);
		assert_eq!(producer.priority(), Some(-7));
		drop(reader);
		assert_eq!(producer.priority(), None);
		producer.write(Datagram::new(seq(0), &b"tail"[..])).unwrap();
		producer.finish();
		for consumer in [&mut observer, &mut copy] {
			let Poll::Ready(Ok(Some(datagram))) = consumer.poll_recv(&kio::Waiter::noop()) else {
				panic!("tail lost");
			};
			assert_eq!(datagram.payload.as_ref(), b"tail");
			assert!(matches!(
				consumer.poll_recv(&kio::Waiter::noop()),
				Poll::Ready(Ok(None))
			));
		}
	}

	#[test]
	fn datagrams_are_delivered_in_arrival_order_whatever_their_key() {
		let mut producer = Info::default().with_timescale(Timescale::MILLI).produce("dg");
		let mut consumer = producer.consume();
		for millis in [0, 10, 3, 11] {
			producer.write(Datagram::new(ms(millis), "x")).unwrap();
		}
		let got: Vec<u64> = (0..4).map(|_| sequence(&mut consumer)).collect();
		assert_eq!(got, [0, 10, 3, 11]);
		assert!(recv(&mut consumer).is_pending());
	}

	#[test]
	fn a_legacy_key_rides_beside_the_datagram() {
		let mut producer = Info::default().with_timescale(Timescale::MILLI).produce("dg");
		let mut consumer = producer.consume();
		producer.write_wire(Datagram::new(ms(5), "a"), 42).unwrap();
		producer.write(Datagram::new(ms(5), "b")).unwrap();
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some((first, wire)))) = consumer.poll_recv_wire(&waiter) else {
			panic!("expected a datagram");
		};
		assert_eq!((first.payload.as_ref(), wire), (&b"a"[..], Some(42)));
		let Poll::Ready(Ok(Some((_, wire)))) = consumer.poll_recv_wire(&waiter) else {
			panic!("expected a datagram");
		};
		assert_eq!(wire, None);
	}

	#[test]
	fn a_consumer_starts_live() {
		let mut producer = Info::default().produce("dg");
		producer.write(Datagram::new(seq(0), "old")).unwrap();
		let mut consumer = producer.consume();
		assert!(recv(&mut consumer).is_pending());
		producer.write(Datagram::new(seq(1), "new")).unwrap();
		assert_eq!(sequence(&mut consumer), 1);
	}

	#[test]
	fn a_keyframe_burst_is_held_whole() {
		let mut producer = Info::default().produce("dg");
		let mut consumer = producer.consume();
		// A 180 KB keyframe in path-sized datagrams, written before the reader runs.
		for sequence in 0..150 {
			producer.write(Datagram::new(seq(sequence), vec![0; 1200])).unwrap();
		}
		for expected in 0..150 {
			assert_eq!(sequence(&mut consumer), expected);
		}
	}

	/// A reader that stalls past [`MAX_AGE`] resumes live: what expired is skipped and
	/// dropped, never queued ahead of fresh datagrams.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_stalled_consumer_resumes_live() {
		let mut producer = Info::default().produce("dg");
		let mut stalled = producer.consume();
		let mut fresh = producer.consume();
		for sequence in 0..3 {
			producer.write(Datagram::new(seq(sequence), "old")).unwrap();
		}
		assert_eq!(sequence(&mut fresh), 0);
		kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
		// Nothing fresh is held, so both wait.
		assert!(recv(&mut stalled).is_pending());
		assert!(recv(&mut fresh).is_pending());
		producer.write(Datagram::new(seq(3), "new")).unwrap();
		assert_eq!(
			producer.state.read().held.borrow().buffer.len(),
			1,
			"the expired ones went"
		);
		assert_eq!(sequence(&mut stalled), 3);
		assert_eq!(sequence(&mut fresh), 3);
		// Within the age, a write survives the wait.
		producer.write(Datagram::new(seq(4), "x")).unwrap();
		kio::clock::sleep(MAX_AGE).await;
		assert_eq!(sequence(&mut stalled), 4);
	}

	/// A writer on a worker whose ambient clock is a stale `Deadlines` sample still stamps a
	/// fresh datagram: the track stamps and ages on the clock it captured, read live.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_stale_worker_clock_never_ages_a_fresh_datagram() {
		let mut producer = Info::default().produce("dg");
		let mut consumer = producer.consume();
		let live = kio::clock::Clock::current();
		let worker = kio::clock::Deadlines::new(kio::clock::now());
		kio::clock::sleep(MAX_AGE * 2).await;
		{
			let _entered = worker.enter();
			assert!(
				live.now().duration_since(kio::clock::now()) > MAX_AGE,
				"the worker's clock is stale"
			);
			producer.write(Datagram::new(seq(0), "fresh")).unwrap();
		}
		assert_eq!(sequence(&mut consumer), 0);
	}

	/// A read that finds nothing fresh still drops an expired burst, so an idle track with
	/// readers doesn't hold it until its next write, and wakes no parked reader doing so.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_read_finding_nothing_fresh_drops_the_expired_burst() {
		struct Count(std::sync::atomic::AtomicUsize);
		impl std::task::Wake for Count {
			fn wake(self: Arc<Self>) {
				self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			}
		}
		let held = |producer: &Producer| producer.state.read().held.borrow().buffer.len();

		let mut producer = Info::default().produce("dg");
		let mut idle = producer.consume();
		let mut parked = producer.consume();
		for sequence in 0..3 {
			producer.write(Datagram::new(seq(sequence), "x")).unwrap();
		}
		for expected in 0..3 {
			assert_eq!(sequence(&mut parked), expected);
		}
		let count = Arc::new(Count(Default::default()));
		let waiter = kio::Waiter::new(std::task::Waker::from(count.clone()));
		assert!(parked.poll_recv(&waiter).is_pending());

		kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
		assert_eq!(held(&producer), 3, "nothing trims on its own");
		assert!(recv(&mut idle).is_pending());
		assert_eq!(held(&producer), 0, "the pending read dropped the expired burst");
		assert_eq!(count.0.load(std::sync::atomic::Ordering::SeqCst), 0, "nobody was woken");

		// Likewise on a finished track, where the read ends instead.
		for sequence in 3..6 {
			producer.write(Datagram::new(seq(sequence), "x")).unwrap();
		}
		for expected in 3..6 {
			assert_eq!(sequence(&mut parked), expected);
		}
		producer.clone().finish();
		kio::clock::sleep(MAX_AGE + Duration::from_millis(1)).await;
		assert_eq!(held(&producer), 3);
		assert!(matches!(recv(&mut idle), Poll::Ready(Ok(None))));
		assert_eq!(held(&producer), 0, "the final read dropped the expired burst");
	}

	#[test]
	fn a_stalled_consumer_holds_a_bounded_number_of_bytes() {
		for (size, written) in [(MAX_PAYLOAD, 40), (0, MAX_BUFFERED_BYTES / ENTRY_COST + 5)] {
			let mut producer = Info::default().produce("dg");
			let mut consumer = producer.consume();
			for sequence in 0..written as u64 {
				producer.write(Datagram::new(seq(sequence), vec![0; size])).unwrap();
			}
			// The newest that fit stayed; the stalled reader skips to the oldest of them.
			let held = MAX_BUFFERED_BYTES / (size + ENTRY_COST);
			assert_eq!(sequence(&mut consumer), (written - held) as u64, "{size}-byte payloads");
		}
	}

	#[test]
	fn a_track_holds_only_what_a_consumer_has_yet_to_read() {
		let held = |producer: &Producer| producer.state.read().held.borrow().buffer.len();

		// Nobody to read it.
		let mut producer = Info::default().produce("dg");
		producer.write(Datagram::new(seq(0), "x")).unwrap();
		assert_eq!(held(&producer), 0);

		// Read by every consumer, it goes with the next write.
		let mut fast = producer.consume();
		let mut slow = producer.consume();
		for sequence in 0..3 {
			producer.write(Datagram::new(seq(sequence), "x")).unwrap();
		}
		for _ in 0..3 {
			sequence(&mut fast);
		}
		producer.write(Datagram::new(seq(3), "x")).unwrap();
		assert_eq!(held(&producer), 4, "the slow reader has read none");
		for expected in 0..4 {
			assert_eq!(sequence(&mut slow), expected);
		}
		sequence(&mut fast);
		producer.write(Datagram::new(seq(4), "x")).unwrap();
		assert_eq!(held(&producer), 1);

		// A clone counts in from its original's position, and leaving counts it out.
		let mut copy = slow.clone();
		let observer = slow.observe();
		assert_eq!(sequence(&mut slow), 4);
		assert_eq!(sequence(&mut fast), 4);
		assert_eq!(held(&producer), 1, "the copy and the observer have yet to read it");
		assert_eq!(sequence(&mut copy), 4);
		drop(observer);
		assert_eq!(held(&producer), 0);
	}

	#[test]
	fn timestamps_must_match_the_track() {
		let mut timed = Info::default().with_timescale(Timescale::MILLI).produce("dg");
		let mut consumer = timed.consume();
		assert!(matches!(
			timed.write(Datagram::new(seq(0), "x")),
			Err(Error::Stream(crate::StreamError::TimestampMismatch))
		));
		timed
			.write(Datagram::new(Timestamp::from_secs(1).unwrap(), "x"))
			.unwrap();
		let Poll::Ready(Ok(Some(datagram))) = recv(&mut consumer) else {
			panic!("expected a datagram");
		};
		// Converted into the track's scale.
		assert_eq!(datagram.timestamp, Timestamp::from_millis(1000).unwrap());
		let mut untimed = Info::default().produce("dg");
		assert!(matches!(
			untimed.write(Datagram::new(Timestamp::from_secs(1).unwrap(), "x")),
			Err(Error::Stream(crate::StreamError::TimestampMismatch))
		));
		untimed.write(Datagram::new(seq(4), "x")).unwrap();
	}

	#[test]
	fn the_end_reaches_consumers() {
		let mut producer = Info::default().produce("dg");
		let mut finished = producer.consume();
		producer.clone().finish();
		assert!(matches!(recv(&mut finished), Poll::Ready(Ok(None))));
		assert!(matches!(producer.write(Datagram::new(seq(0), "x")), Err(Error::Closed)));

		let producer = Info::default().produce("dg");
		let mut dropped = producer.consume();
		drop(producer);
		assert!(matches!(recv(&mut dropped), Poll::Ready(Err(Error::Dropped))));
	}

	#[test]
	fn a_finish_delivers_what_is_buffered() {
		let mut producer = Info::default().produce("dg");
		let mut consumer = producer.consume();
		producer.write(Datagram::new(seq(0), "a")).unwrap();
		producer.write(Datagram::new(seq(1), "b")).unwrap();
		producer.finish();
		assert_eq!(sequence(&mut consumer), 0);
		assert_eq!(sequence(&mut consumer), 1);
		assert!(matches!(recv(&mut consumer), Poll::Ready(Ok(None))));

		// A consumer arriving after the finish never reads them.
		let mut producer = Info::default().produce("dg");
		let _reading = producer.consume();
		producer.write(Datagram::new(seq(0), "a")).unwrap();
		producer.clone().finish();
		let mut late = producer.consume();
		assert!(matches!(recv(&mut late), Poll::Ready(Ok(None))));

		// Nobody left to read them, they go: on a finish with no consumer, or with the last
		// consumer of a finished track.
		let mut producer = Info::default().produce("dg");
		producer.write(Datagram::new(seq(0), "a")).unwrap();
		producer.clone().finish();
		assert!(producer.state.read().held.borrow().buffer.is_empty());
		let mut producer = Info::default().produce("dg");
		let reading = producer.consume();
		producer.write(Datagram::new(seq(0), "a")).unwrap();
		producer.clone().finish();
		assert_eq!(producer.state.read().held.borrow().buffer.len(), 1);
		drop(reading);
		assert!(producer.state.read().held.borrow().buffer.is_empty());
		assert_eq!(producer.state.read().held.borrow().bytes, 0);

		// An abort drops them.
		let mut producer = Info::default().produce("dg");
		let mut consumer = producer.consume();
		producer.write(Datagram::new(seq(0), "a")).unwrap();
		producer.abort(Error::Stream(crate::StreamError::Cancel));
		assert!(matches!(
			recv(&mut consumer),
			Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
		));
	}

	#[test]
	fn the_publisher_sees_the_highest_priority() {
		let producer = Info::default().produce("dg");
		assert_eq!(producer.priority(), None);
		let mut low = producer.consume();
		let mut high = low.clone();
		high.set_priority(5);
		low.set_priority(-3);
		assert_eq!(producer.priority(), Some(5));
		assert!(producer.poll_priority(&kio::Waiter::noop(), Some(5)).is_pending());
		drop(high);
		assert_eq!(
			producer.poll_priority(&kio::Waiter::noop(), Some(5)),
			Poll::Ready(Some(-3))
		);
		assert!(!producer.close_unused());
		drop(low);
		assert!(producer.close_unused());
	}

	#[test]
	fn priority_changed_reports_the_current_value_then_each_change() {
		let waiter = kio::Waiter::noop();
		let mut producer = Info::default().produce("dg");
		assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(None));
		assert!(producer.poll_priority_changed(&waiter).is_pending());
		let mut consumer = producer.consume();
		consumer.set_priority(4);
		assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(Some(4)));
		assert!(producer.poll_priority_changed(&waiter).is_pending());
		// A clone watches on its own, starting from the current value.
		let mut clone = producer.clone();
		assert_eq!(clone.poll_priority_changed(&waiter), Poll::Ready(Some(4)));
		drop(consumer);
		assert_eq!(producer.poll_priority_changed(&waiter), Poll::Ready(None));
	}

	#[test]
	fn a_request_resolves_its_consumers() {
		let request = Request::new("dg".into());
		let consumer = request.weak().try_consume(stats::Scope::default()).unwrap();
		assert!(consumer.poll_info(&kio::Waiter::noop()).is_pending());
		let info = Info::default().with_priority(3);
		let _producer = request.accept(info);
		assert!(matches!(consumer.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));

		let request = Request::new("dg".into());
		let mut consumer = request.weak().try_consume(stats::Scope::default()).unwrap();
		request.reject(Error::Stream(crate::StreamError::NotFound));
		assert!(matches!(
			recv(&mut consumer),
			Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
		));
		assert!(matches!(
			consumer.poll_info(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
		));
	}
}
