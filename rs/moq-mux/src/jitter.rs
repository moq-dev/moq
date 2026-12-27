//! A jitter buffer that releases several tracks' frames in one decode order, each a fixed
//! delay after its decode time.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use kio::clock::{Instant, Sleep};
use moq_net::Timestamp;

/// Why the buffer refuses a frame.
#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum Error {
	/// The source's media runs further off our clock than the output may follow: a clock out of
	/// tolerance, or a feed past [`CLOCK`] that keeps falling behind or runs ahead.
	#[error("the source's media runs {ppm:+.1} ppm off our clock, past the {limit:.0} ppm the output may follow")]
	Drift { ppm: f64, limit: f64 },
	/// The source fell a delay behind in a way re-acquiring the clock cannot fix: again before the
	/// clock re-acquired on its last lag had steered, on some tracks while the others kept
	/// sending, further with every frame, or on a track whose frames missed every deadline for a
	/// [`RATE_WINDOW`].
	#[error("the source fell behind the delay in a way re-anchoring the clock cannot fix")]
	Lag,
	/// A publisher handed off from queued a frame after its handoff deadline.
	#[error("a retired publisher queued after its handoff deadline")]
	Retired,
}

/// What each track may hold before its reader is held back, as the container consumer's max
/// buffer: the most one group may cache.
pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;

/// How one publisher's clock relates to when its frames arrive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Playback {
	#[default]
	Live,
	Recording,
	/// Anchor on the first frame of a preloaded fixture, but still test live deadlines.
	#[cfg(test)]
	First,
}

impl Playback {
	/// Only an explicit fixture override carries across a switch to another publisher.
	pub fn replacement(self) -> Option<Self> {
		#[cfg(test)]
		if self == Self::First {
			return Some(self);
		}
		None
	}
}

/// One active publisher and at most one independently acquiring replacement.
/// Ordinary timeline jumps stay entirely inside each existing clock engine.
pub(crate) struct Buffer<K, T> {
	active: Engine<K, T>,
	handoff: Option<Box<Handoff<K, T>>>,
}

enum Handoff<K, T> {
	Pending(Pending<K, T>),
	Rejected,
	Committed(Committed<K, T>),
}

struct Pending<K, T> {
	keys: BTreeSet<K>,
	engine: Engine<K, T>,
	held: BTreeMap<K, Ready<K, T>>,
}

struct Committed<K, T> {
	keys: BTreeSet<K>,
	old: Engine<K, T>,
}

impl<K, T> std::ops::Deref for Buffer<K, T> {
	type Target = Engine<K, T>;
	fn deref(&self) -> &Self::Target {
		&self.active
	}
}
impl<K, T> std::ops::DerefMut for Buffer<K, T> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.active
	}
}

impl<K: Ord + Clone, T> Buffer<K, T> {
	pub fn new(delay: Duration) -> Self {
		Self {
			active: Engine::new(delay),
			handoff: None,
		}
	}

	/// An empty buffer like this one was built, at another `delay`.
	pub fn resized(&self, delay: Duration) -> Self {
		let mut resized = Self::new(delay);
		resized.active.set_playback(self.active.playback);
		resized.active.max_bytes = self.active.max_bytes;
		resized
	}

	/// [`Engine::merging`], for a buffer with no replacement started.
	pub fn merging(mut self) -> Self {
		self.active = self.active.merging();
		self
	}

	#[cfg(test)]
	pub fn replay(mut self) -> Self {
		self.active.set_playback(Playback::First);
		self
	}

	#[cfg(test)]
	pub fn with_max_bytes(mut self, bytes: usize) -> Self {
		self.active = self.active.with_max_bytes(bytes);
		self
	}

	fn pending(&self) -> Option<&Pending<K, T>> {
		match self.handoff.as_deref() {
			Some(Handoff::Pending(pending)) => Some(pending),
			_ => None,
		}
	}
	/// The engine a replacement's clock runs on: its own while it acquires, the active one once
	/// committed. `None` before a replacement starts.
	pub fn replacement_engine(&self) -> Option<&Engine<K, T>> {
		match self.handoff.as_deref()? {
			Handoff::Pending(pending) => Some(&pending.engine),
			Handoff::Committed(_) => Some(&self.active),
			Handoff::Rejected => None,
		}
	}

	/// The acquiring publisher's clock, before committing the handoff.
	pub fn pending_engine_mut(&mut self) -> Option<&mut Engine<K, T>> {
		match self.handoff.as_deref_mut()? {
			Handoff::Pending(pending) => Some(&mut pending.engine),
			_ => None,
		}
	}

	fn committed(&self) -> Option<&Committed<K, T>> {
		match self.handoff.as_deref() {
			Some(Handoff::Committed(committed)) => Some(committed),
			_ => None,
		}
	}

	/// Acquire another publisher without replacing the active publisher's clock.
	pub fn start(
		&mut self,
		keys: impl IntoIterator<Item = K>,
		expect: impl IntoIterator<Item = K>,
	) -> &mut Engine<K, T> {
		debug_assert!(self.handoff.is_none());
		let mut engine = Engine::new(self.active.delay);
		engine.set_playback(self.active.playback.replacement().unwrap_or_default());
		engine.max_bytes = self.active.max_bytes;
		engine.expect(expect);
		self.handoff = Some(Box::new(Handoff::Pending(Pending {
			keys: keys.into_iter().collect(),
			engine,
			held: BTreeMap::new(),
		})));
		self.pending_engine_mut().expect("just started")
	}

	/// [`Engine::await_held`] for the acquiring replacement's own engine, leaving the active
	/// engine's wait to the program still feeding it. Nothing once the replacement is committed
	/// (its engine is then the active one) or rejected.
	pub fn await_pending_held(&mut self, keys: Vec<K>, span: Duration) {
		if let Some(Handoff::Pending(pending)) = self.handoff.as_deref_mut() {
			pending.engine.await_held(keys, span);
		}
	}

	pub fn expect_pending(&mut self, keys: impl IntoIterator<Item = K>, expect: impl IntoIterator<Item = K>) {
		if let Some(Handoff::Pending(pending)) = self.handoff.as_deref_mut() {
			pending.keys = keys.into_iter().collect();
			pending.engine.expect(expect);
		} else if let Some(Handoff::Committed(committed)) = self.handoff.as_deref_mut() {
			committed.keys = keys.into_iter().collect();
			self.active.expect(expect);
		}
	}

	pub(crate) fn reading<Q: Ord + ?Sized>(&self, key: &Q) -> &Engine<K, T>
	where
		K: Borrow<Q>,
	{
		match self.handoff.as_deref() {
			Some(Handoff::Pending(pending)) if pending.keys.contains(key) => &pending.engine,
			_ => &self.active,
		}
	}
	fn writing<Q: Ord + ?Sized>(&mut self, key: &Q) -> &mut Engine<K, T>
	where
		K: Borrow<Q>,
	{
		match self.handoff.as_deref_mut() {
			Some(Handoff::Pending(pending)) if pending.keys.contains(key) => &mut pending.engine,
			_ => &mut self.active,
		}
	}

	pub fn push(&mut self, key: K, arrival: Arrival<T>) -> Result<Push, Error> {
		if let Some(Handoff::Committed(committed)) = self.handoff.as_deref()
			&& !committed.keys.contains(&key)
		{
			return Err(Error::Retired);
		}
		if let Some(handoff) = self.handoff.as_deref_mut()
			&& let Handoff::Pending(pending) = handoff
			&& pending.keys.contains(&key)
		{
			let result = pending.engine.push_replacement(key, arrival);
			if result.is_err() {
				*handoff = Handoff::Rejected;
			}
			return result;
		}
		self.active.push(key, arrival)
	}
	/// Whether the acquiring publisher's own clock refused a frame.
	pub fn pending_failed(&self) -> bool {
		matches!(self.handoff.as_deref(), Some(Handoff::Rejected))
	}
	pub fn full<Q: Ord + ?Sized>(&mut self, key: &Q, waiter: &kio::Waiter) -> bool
	where
		K: Borrow<Q>,
	{
		self.pending().is_some_and(|pending| pending.held.contains_key(key)) || self.writing(key).full(key, waiter)
	}
	pub fn holds<Q: Ord + ?Sized>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
	{
		self.pending().is_some_and(|pending| pending.held.contains_key(key)) || self.reading(key).holds(key)
	}
	pub fn peek<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&T>
	where
		K: Borrow<Q>,
	{
		self.pending()
			.and_then(|pending| pending.held.get(key))
			.map(|ready| &ready.item)
			.or_else(|| self.reading(key).peek(key))
	}
	pub fn lose<Q: Ord + ?Sized>(&mut self, key: &Q, ahead: bool)
	where
		K: Borrow<Q>,
	{
		self.writing(key).lose(key, ahead);
	}
	pub fn shed(&mut self, before: Instant) {
		if let Some(Handoff::Committed(committed)) = self.handoff.as_deref_mut() {
			committed.old.shed(before);
		}
		self.active.shed(before);
	}
	pub fn discard(&mut self, ready: &Ready<K, T>) {
		if let Some(Handoff::Committed(committed)) = self.handoff.as_deref_mut()
			&& !committed.keys.contains(&ready.track)
		{
			committed.old.discard(ready);
			if ready.first
				&& let Some(track) = self.active.tracks.get_mut(&ready.track)
			{
				track.started = false;
			}
			return;
		}
		self.writing(&ready.track).discard(ready);
	}
	pub fn forget<Q: Ord + ?Sized>(&mut self, key: &Q)
	where
		K: Borrow<Q>,
	{
		if let Some(Handoff::Committed(committed)) = self.handoff.as_deref_mut()
			&& !committed.keys.contains(key)
		{
			committed.old.forget(key);
		}
		self.writing(key).forget(key);
	}

	/// Preview only the new publisher, leaving the old publisher free to feed and play. Fails and
	/// rejects the handoff once its acquisition proves a lag [`Self::push`] would fail on, before
	/// any frame of it that is due, so a failing publisher is never committed.
	pub fn poll_pending(&mut self, waiter: &kio::Waiter) -> Poll<Result<Ready<K, T>, Error>> {
		let Some(handoff) = self.handoff.as_deref_mut() else {
			return Poll::Pending;
		};
		let Handoff::Pending(pending) = handoff else {
			return Poll::Pending;
		};
		let polled = pending.engine.poll_available(waiter, Some(&pending.held));
		if let Some(err) = pending.engine.failed.take() {
			*handoff = Handoff::Rejected;
			return Poll::Ready(Err(err));
		}
		polled.map(Ok)
	}

	/// One issued item per track, keeping that track backpressured until video is stable.
	pub fn hold_pending(&mut self, ready: Ready<K, T>) {
		let Some(Handoff::Pending(pending)) = self.handoff.as_deref_mut() else {
			unreachable!("an acquiring publisher");
		};
		pending.held.insert(ready.track.clone(), ready);
	}

	pub fn take_pending(&mut self) -> Vec<Ready<K, T>> {
		match self.handoff.as_deref_mut() {
			Some(Handoff::Pending(pending)) => std::mem::take(&mut pending.held).into_values().collect(),
			_ => Vec::new(),
		}
	}

	/// Reissue a preview held behind a gate that has since opened.
	pub fn resume_pending(&mut self) -> Option<Ready<K, T>> {
		let Some(Handoff::Pending(pending)) = self.handoff.as_deref_mut() else {
			return None;
		};
		let key = pending
			.held
			.values()
			.min_by_key(|ready| (std::cmp::Reverse(ready.generation), ready.decode))?
			.track
			.clone();
		pending.held.remove(&key)
	}

	/// The new program is emittable. The old program's queued tail is dropped: the switch
	/// already breaks the program, and draining the tail first would add it to the latency
	/// of every later frame. Old clocks are kept until adoption for what already went out.
	pub fn commit(&mut self, ready: Ready<K, T>) -> Result<(), moq_net::TimeOverflow> {
		// Nothing more of the old publisher is read, so a timeline restart it is still
		// acquiring is settled now, then dropped with the rest of its tail. A lag that proves
		// is the retired publisher's, and fails nothing a cancel resumes.
		self.active.acquired();
		self.active.failed = None;
		for track in self.active.tracks.values_mut() {
			let cut = std::mem::take(&mut track.queue).len() as u64;
			track.bytes = 0;
			// A cancel resumes the old publisher, whose next frames may reference the cut ones.
			if cut > 0 {
				track.admit = Admit::Waiting;
			}
			match track.started {
				true => self.active.dropped += cut,
				false => self.active.trimmed += cut,
			}
		}
		let Handoff::Pending(Pending {
			keys,
			mut engine,
			mut held,
		}) = *self.handoff.take().expect("an acquiring publisher")
		else {
			unreachable!("an acquiring publisher");
		};
		held.insert(ready.track.clone(), ready);
		for (_, ready) in held {
			let track = engine.tracks.get_mut(&ready.track).expect("the previewed track");
			// The issued start is owned by the caller even while it waits on the old tail.
			track.queue.push_front((
				ready.generation,
				ready.decode,
				ready.deadline,
				ready.item,
				ready.bytes,
				ready.place,
			));
			track.bytes += ready.bytes;
		}
		let first = engine
			.tracks
			.values()
			.flat_map(|track| &track.queue)
			.map(|(_, _, at, ..)| *at)
			.min();
		// Only what already went out bounds the new program, so output stays in order while
		// the new program keeps the delay its own clock acquired.
		let shift = self
			.active
			.released
			.zip(first)
			.map_or(Duration::ZERO, |(old, new)| old.saturating_duration_since(new));
		tracing::debug!(target: "moq_mux::container::ts::handoff", phase = "commit-clock", now = ?kio::clock::now(), old_released = ?self.active.released, new_first = ?first, ?shift, old_clock = ?self.active.clock.map(|clock| (clock.anchor, clock.base, clock.generation)), new_clock = ?engine.clock.map(|clock| (clock.anchor, clock.base, clock.generation)));
		let offset = self.active.clock.map_or(0, |clock| clock.generation + 1);
		let previous = engine.previous.as_mut().map(|previous| &mut previous.clock);
		for clock in engine.clock.as_mut().into_iter().chain(previous) {
			clock.anchor = clock.anchor.checked_add(shift).ok_or(moq_net::TimeOverflow)?;
			clock.generation += offset;
		}
		for track in engine.tracks.values_mut() {
			track.generation += offset;
			for (generation, _, at, ..) in &mut track.queue {
				*generation += offset;
				*at = at.checked_add(shift).ok_or(moq_net::TimeOverflow)?;
			}
		}
		if let Some(acquire) = &mut engine.acquire {
			acquire.generation += offset;
		}
		// Every deadline moved later by the shift, so every frame had that much more to spare.
		let later = shift.as_secs_f64();
		engine.margin = engine.margin.map(|(least, closing)| (least + later, closing + later));
		if let Some((_, spare)) = &mut engine.spare {
			*spare += later;
		}
		engine.horizon = engine
			.horizon
			.map(|horizon| horizon.checked_add(shift).ok_or(moq_net::TimeOverflow))
			.transpose()?
			.max(self.active.released);
		engine.tracks.append(&mut self.active.tracks);
		engine.rescan();
		let old = std::mem::replace(&mut self.active, engine);
		self.handoff = Some(Box::new(Handoff::Committed(Committed { keys, old })));
		Ok(())
	}

	pub fn is_committed(&self) -> bool {
		matches!(self.handoff.as_deref(), Some(Handoff::Committed(_)))
	}
	pub fn has_pending(&self) -> bool {
		self.pending().is_some()
	}
	pub fn pending_empty(&self) -> bool {
		self.pending()
			.is_none_or(|pending| pending.held.is_empty() && pending.engine.is_empty())
	}

	/// Return to the active publisher if a newer selection supersedes an unemitted one.
	pub fn cancel(&mut self) {
		if let Some(handoff) = self.handoff.take()
			&& let Handoff::Committed(Committed { keys, mut old }) = *handoff
		{
			old.tracks = self
				.active
				.tracks
				.extract_if(.., |key, _| !keys.contains(key))
				.collect();
			debug_assert!(old.is_empty(), "a retired track holds frames");
			old.rescan();
			self.active = old;
		}
	}

	pub fn adopted(&mut self) {
		if let Some(handoff) = self.handoff.take()
			&& let Handoff::Committed(committed) = *handoff
		{
			self.active.tracks.retain(|key, _| committed.keys.contains(key));
		}
	}

	/// Statistics describe the emitted program, including its tail before adoption.
	pub fn reporting(&self) -> &Engine<K, T> {
		self.committed().map_or(&self.active, |committed| &committed.old)
	}

	pub fn at(&self, generation: u64, decode: Decode) -> Option<Instant> {
		self.committed()
			.and_then(|committed| committed.old.at(generation, decode))
			.or_else(|| self.active.at(generation, decode))
	}

	/// Project a section's position on the current clock, including the first section of
	/// a sparse track. None while a clock is chosen; a hold a late frame opened keeps the clock
	/// it holds.
	pub(crate) fn placement(&self, key: &K, restart: u64, decode: Decode) -> Option<Instant> {
		let engine = self.reading(key);
		let clock = engine.clock?;
		if engine.choosing()
			|| engine
				.tracks
				.get(key)
				.is_some_and(|track| track.restart != restart || track.generation != clock.generation)
		{
			return None;
		}
		engine.deadline(&clock, decode)
	}

	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.active.len()
			+ self
				.pending()
				.map_or(0, |pending| pending.engine.len() + pending.held.len())
	}

	#[cfg(test)]
	pub fn next_deadline(&self) -> Option<Instant> {
		self.active
			.next_deadline()
			.into_iter()
			.chain(
				self.pending()
					.and_then(|pending| pending.engine.next_available_deadline(Some(&pending.held))),
			)
			.min()
	}
}

/// An authored decode instant in signed nanoseconds, including times before PTS zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Decode(i128);

impl Decode {
	pub(crate) fn from_nanos(nanos: i128) -> Self {
		Self(nanos)
	}

	/// The instant `ticks` of a 90 kHz clock, rounded down.
	pub(crate) fn from_ticks(ticks: i128) -> Self {
		Self((ticks * 1_000_000_000).div_euclid(90_000))
	}

	fn as_nanos(self) -> i128 {
		self.0
	}

	/// This instant moved by `ticks` of a 90 kHz clock, rounded down.
	pub(crate) fn add_ticks(self, ticks: i128) -> Self {
		Self(self.0 + Self::from_ticks(ticks).0)
	}
}

impl TryFrom<Timestamp> for Decode {
	type Error = moq_net::TimeOverflow;

	/// Refused for an [unscaled](Timestamp::unscaled) timestamp, which has no time to decode at.
	fn try_from(timestamp: Timestamp) -> Result<Self, Self::Error> {
		Ok(Self::from_nanos(timestamp.as_nanos()? as i128))
	}
}

/// A frame handed to [`Buffer::push`].
pub(crate) struct Arrival<T> {
	/// When the frame reached the reader: when it landed in the cache, or when the reader
	/// subscribed if that was later. Its deadline is judged on this, so a caller that reads late
	/// does not make it late, and a stall that holds the caller back too does not hide that it is.
	pub arrived: Instant,
	/// When it was read: the latest it could have arrived, which its freshness is judged on,
	/// so frames read together do not look fresher than they are.
	pub read: Instant,
	/// A run without a media rate keeps its own arrival budget and cannot steer the clock.
	pub deadline_floor: Option<Instant>,
	/// When the frame decodes, nondecreasing within a track.
	pub decode: Decode,
	/// How many times the source had restarted its timeline when the frame was read.
	pub restart: u64,
	/// Whether the frame decodes without the track's earlier frames.
	pub sync: bool,
	/// Whether it presents before the track's last sync frame, so it also references frames
	/// before that one: an open GOP's leading picture.
	pub leading: bool,
	/// Its payload's size, and what its key holds on the heap, as an acquisition keeps a key per
	/// frame. Against its track's byte budget ([`Engine::full`]) it is charged with the frame's
	/// own footprint, so empty frames cost something too.
	pub bytes: usize,
	/// What its upstream delivery said of it.
	pub delivered: Delivered,
	pub item: T,
}

/// What a frame's upstream delivery says of it, which tells a path's lag from a feed's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Delivered {
	/// It opens an upstream group, so the one before it has a successor: a relay may expire that
	/// one now, once the live media runs its max age past it.
	pub opens: bool,
	/// The upstream skipped media before it, as a relay expiring a group a path narrower than the
	/// media could not deliver within its max age: the path shed its backlog there, and what is
	/// left of it may drain ahead of the clock.
	pub gap: bool,
}

impl<T> Arrival<T> {
	/// What it holds against its track's byte budget: its payload and its own footprint.
	fn cost(&self) -> usize {
		self.bytes + std::mem::size_of::<Self>()
	}
}

/// A frame [`Buffer::poll_next`] let go.
pub(crate) struct Ready<K, T> {
	pub track: K,
	/// Counts up each time a restart moved the timeline, and the clock with it. Every
	/// frame of one generation goes out before any frame of the next.
	pub generation: u64,
	pub item: T,
	decode: Decode,
	/// When it was due, on the clock that follows the source's.
	pub deadline: Instant,
	/// Whether it is the first frame of its track to go out.
	pub first: bool,
	bytes: usize,
	place: Place,
}

/// What [`Buffer::push`] did with a frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Push {
	Queued,
	/// It missed its deadline and was dropped; the track resumes at its next sync frame.
	Late,
	/// It was dropped because the track is waiting for a sync frame, or leads the one it resumed at.
	Waiting,
}

/// Holds each track's frames until a fixed delay past their decode time, like an SRT
/// receiver's TSBPD, in decode order across tracks.
///
/// Every track runs on one clock. Under it the deadline order is the decode order, so two
/// buffers that saw the same frames arrive with different skew, each within its deadline,
/// emit them in the same order. A frame that arrives past its deadline would break that
/// order, so it is dropped and counted.
///
/// The clock is acquired before anything goes out: frames are held until every expected
/// track has delivered (two delays at most, or the longer of those and the span
/// [`Engine::await_held`] gives while a decode clock holds a track's first frame) and a track
/// starts a new group, or for a delay
/// at most once all have. Each track's freshest frame, the one that arrived least behind its
/// decode time, shows how far ahead of its decode time the source sends it; the clock is
/// anchored on the track sent latest, so its freshest frame is due a delay after it arrived
/// and every other track has at least the delay. A TS source sends video most of a second
/// ahead and audio just in time, and a clock anchored on the video would make every audio
/// frame late. A joiner is handed the group it joined at once, already partly old, and
/// anchoring on its first frame would carry that lag for the whole run. What the anchor
/// makes due before the acquisition ended is dropped instead.
///
/// A track starts on a sync frame. Until a frame of it has gone out, a frame dropped here
/// takes everything the track holds with it, and the track starts at its next sync frame.
/// The rest of a group its source cut short takes nothing: what the track holds of it
/// starts on its sync frame and decodes, and the hole after it is shed like any later one. A
/// path narrower than the media cuts every group, so waiting for a whole one could leave
/// the output dark for the whole run.
/// What goes before a track's first frame out is [`Buffer::trimmed`], not lost; what drops
/// after it is [`Buffer::dropped`].
///
/// A skipped group leaves the timeline where it was, so it keeps the clock. A late frame
/// that lags its track's last one by more than [`STEP`] of the delay is held while the
/// buffer tells a paused source from a stalled path: a backlog that catches up, a lag that
/// does not hold, or a track that kept arriving without lagging keeps the clock, and what
/// is late drops, while the lag is still judged from the frame before it, so the frames
/// after it are judged again rather than taken as the track's new phase; a lag every track
/// it reached keeps opens a new generation anchored on it, though a track sent far enough
/// ahead still made its deadline. A restart or step meanwhile settles it on what it holds
/// first, so no frame of the old timeline anchors the generation the move opens, and a frame
/// late while that one is acquired drops. A lag that holds again before that clock has
/// steered once fails [`Buffer::push`] with [`Error::Lag`]; a stall there drops what it made
/// late as any other. A source that restarts its timeline (a declared
/// marker) has moved it, so once frames have gone out the restart opens a new generation,
/// whose clock is acquired the same way, though never ahead of a deadline already given
/// out. So does a step with no marker at all, as a changeover between two encoders whose clocks
/// disagree, or skipped groups that held a marker the publisher shed, once the delay cannot
/// absorb it: read as drift it would fail [`Buffer::push`], and steering on it would let the
/// step's span of decode time slew the drift in one go. A smaller one is a move in latency.
/// How far ahead of its decode time the source sends each track belongs to its mux and
/// survives a restart, so the new clock does not wait to hear from a track the previous one
/// measured: it is anchored late enough that the track sent latest keeps the delay when it
/// gets there. A track that has not reached the restart stays on the previous generation
/// while its frames land there and go out before the new generation's first frame; one that
/// would follow it drops as late.
/// One crossing the same restart joins the new generation when the frame lands on its
/// clock, neither late nor held more than a delay past everything queued, and opens another
/// otherwise. Before anything has gone out there is nothing to keep in step with, so a
/// restart there keeps the clock when it moves the timeline forward. One that regresses behind
/// what its track already holds, queued or still acquiring, opens a generation all the same:
/// frames decoding out of order cannot share a clock. Generations go out in turn, so no two
/// tracks are ever on different clocks at once.
///
/// The clock follows the source's: a source clock running slower than ours would make
/// every frame late in the end, and a faster one would hold more and more. So the clock
/// measures the source's rate and runs its decode timeline at it, holding the freshest
/// frames of the track sent latest a delay. Each [`STEER`] of our time gives each track it
/// hears its most slack, which queueing and retransmission only ever lower, and a floor,
/// the least of those (a track not heard placed by its lead). Over [`RATE_WINDOW`] the
/// rate is the slope of one track's upper envelope, the track whose slack keeps closest to
/// it: a TS mux sends its video ahead by however full the encoder's buffer is, so the
/// video's slack wanders by hundreds of ms where the audio's keeps within a few. The slack
/// now is the floors' upper envelope at that slope, kept within the floors seen, so the
/// track sent latest keeps the delay, and a spell of queueing shorter than half the window
/// moves neither.
/// The backlog a network stall releases is read at once, so it gives one floor, its
/// freshest frame's: stepped on decode time it would give one per step of the media it
/// held, and early on, before the window fills, those would read as a source far slower
/// than ours. The decode timeline is the output's system clock, so it keeps to what ISO/IEC
/// 13818-1 2.4.2.1 allows one: within [`MAX_DRIFT`] of ours, changing by at most
/// [`MAX_SLEW`]. A source past that is counted, and up to [`CLOCK`], once it has cost half the
/// delay [`Buffer::push`] fails. What anchoring on frames that reached us late or early left is
/// not charged to it, while the clock pulls it shut. A step in latency is not a rate: from
/// a frame that lags its track's last one by more than [`STEP`] of the delay, the rate holds
/// until each lagging track has caught up or lagged for half the window, when that track's
/// floors so far are shifted by its step, and the fit goes on from the new latency. So a move in
/// latency the delay absorbs never fails, early or late, and a source past the limit still
/// does.
/// A rate past [`CLOCK`] is no clock's: a path narrower than the media, drained oldest first,
/// lags every frame further than the one before it as smoothly as an importer starved of CPU
/// does. So what it costs is latency, absorbed as anchoring's is. Once it leaves the frames
/// the delay behind, the lag holds as a pause's does: the clock re-acquires a delay behind
/// them, in a new generation, once for the timeline. A path's relay expires a group the delay
/// past its end once a newer one exists, so the path's lag stops within a group of that, and
/// its backlog drains ahead of the re-acquired clock once the path widens, where a starved
/// importer resumes at best at real time. So falling the delay behind that clock again once the
/// track furthest behind opened an upstream group since ([`Delivered::opens`]) fails
/// [`Buffer::push`], a relay expiring each track's groups alone; a lag growing through holds
/// fails as [`Error::Lag`] only across such a boundary on a growing track too. A group may never
/// end, as video refreshed without keyframes, so a started track whose frames have missed every
/// deadline for a [`RATE_WINDOW`] fails as [`Error::Lag`] all the same, the window starting over
/// when its timeline moves. A pause's re-acquire leaves the
/// timeline where it was, so it renews no re-acquire behind a feed. A feed running the
/// delay ahead of where it ever lagged fails as well, unless the upstream skipped media within
/// the rate window ([`Delivered::gap`]), each skip renewing that: the backlog a relay trimmed
/// drains further ahead than the frames it expired ever reached us. A
/// replacement still pending fails a feed the delay behind at once, keeping the program that
/// plays.
///
/// A zero delay holds nothing and drops nothing: each frame goes out as soon as it is
/// read, ordered only among the frames read together, unless the caller holds it behind a
/// track whose decode times are not yet known ([`Engine::hold_behind`]) or merges the tracks
/// ([`Engine::merging`]).
///
/// A caller reads a track only while it is not [`Buffer::full`], so a backlog stays in the
/// source and goes out as it falls due, rather than being queued here whole first.
pub(crate) struct Engine<K, T> {
	delay: Duration,
	playback: Playback,
	/// The clock every frame is pushed under.
	clock: Option<Clock>,
	/// The generation before it, for a track the restart has not reached yet, until the
	/// current generation's first frame goes out.
	previous: Option<Previous<K>>,
	/// The next generation's frames, held while its clock is acquired.
	acquire: Option<Acquire<K, T>>,
	tracks: BTreeMap<K, Track<T>>,
	/// What each track may hold, queued or acquiring, before its reader is held back.
	max_bytes: usize,
	/// The latest deadline given out.
	horizon: Option<Instant>,
	/// The tracks an acquisition waits to hear from, bounded, so that it anchors on whichever
	/// of them is sent latest against its decode time.
	expect: BTreeSet<K>,
	/// The latest deadline of a frame gone out.
	released: Option<Instant>,
	/// Everything due before it was shed ([`Self::shed`]), so a frame due before it is late however
	/// early it reached us.
	shed: Option<Instant>,
	/// What the clock is steered on, since it last started.
	steer: Steer<K>,
	/// How much more slack each track had than the track sent latest, in seconds, in the last
	/// [`LEADS`] steering steps that heard it; [`Buffer::lead`] is their median. How far ahead
	/// of its decode time a source sends each track belongs to its mux, not to one generation,
	/// so a new generation keeps the track sent latest at the delay even before that track
	/// reaches it, and a step that does not hear that track still measures against it.
	leads: BTreeMap<K, Leads>,
	timer: Option<Pin<Box<Sleep>>>,
	/// Wakes [`Self::poll_starved`] once a track that ended has been empty for its grace.
	starve_timer: Option<Pin<Box<Sleep>>>,
	dropped: u64,
	trimmed: u64,
	/// Steps at which the source's clock ran further off ours than the clock may follow, though
	/// within [`CLOCK`].
	out_of_tolerance: u64,
	/// What the clock knows of a feed past [`CLOCK`] on its timeline.
	fed: Fed,
	/// When each track's last frame opening an upstream group ([`Delivered::opens`]) was read.
	opened: BTreeMap<K, Instant>,
	/// The least time any frame arrived before its deadline in the last whole [`MARGIN`], in
	/// seconds (negative for a frame that missed it), and what the frame read a whole [`MARGIN`]
	/// on, which closed it, had to spare.
	margin: Option<(f64, f64)>,
	margin_epoch: u64,
	/// The [`MARGIN`] under way: when its first frame was read, and the least time to spare so far.
	spare: Option<(Instant, f64)>,
	/// Why the next [`Self::push`] fails, once an acquisition found a lag the clock's last
	/// re-acquisition did not fix.
	failed: Option<Error>,
	/// The tracks every other frame waits behind ([`Self::hold_behind`]).
	hold: Option<Hold<K>>,
	/// The tracks an acquisition waits for past two delays, up to their span ([`Self::await_held`]).
	awaited: Option<Hold<K>>,
	/// Whether the tracks are merged by decode time alone ([`Self::merging`]).
	merge: Merge,
}

/// Whether an [`Engine`] merges its tracks by decode time, however far apart they are read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Merge {
	/// Frames go out on the clock, or as they are read without a delay.
	Off,
	/// The earliest frame queued goes out.
	Flowing,
	/// A track with nothing queued may still read an earlier frame, so none goes out while the
	/// others read on within their budget.
	Held,
}

/// Tracks whose next frames may decode before what the others queued after their last
/// ([`Engine::hold_behind`]).
struct Hold<K> {
	keys: Vec<K>,
	/// How far a track's queue spans past a held front before that front goes out anyway.
	span: Duration,
}

/// What the clock knows of a feed past [`CLOCK`], until its timeline moves.
#[derive(Default)]
struct Fed {
	/// Where, in seconds of the source, its upstream last skipped media ([`Delivered::gap`]).
	/// Each new gap renews a fast feed's exemption for the rate window.
	gap: Option<f64>,
	/// Where the clock re-acquired behind it. Once is all a path needs: the backlog it left
	/// drains ahead again, so a later lag must first take that back.
	behind: Option<Behind>,
}

/// Where the clock re-acquired behind a feed.
struct Behind {
	/// When, in our time: a track that opened an upstream group ([`Delivered::opens`]) since has a
	/// successor to the group it lagged in then, so a path's relay could have expired that one.
	since: Instant,
	/// How far behind, in seconds: the feed's backlog may drain that far ahead of the clock.
	lagged: f64,
}

/// A track's last [`LEADS`] leads and their median, which is read several times a frame but
/// moves only as a steering step adds a lead.
struct Leads {
	recent: VecDeque<f64>,
	median: f64,
}

impl Leads {
	fn new(lead: f64) -> Self {
		Self {
			recent: VecDeque::from([lead]),
			median: lead,
		}
	}

	fn push(&mut self, lead: f64) {
		self.recent.push_back(lead);
		if self.recent.len() > LEADS {
			self.recent.pop_front();
		}
		let mut sorted: Vec<f64> = self.recent.iter().copied().collect();
		let middle = sorted.len() / 2;
		self.median = *sorted.select_nth_unstable_by(middle, f64::total_cmp).1;
	}
}

/// How long a lag must keep growing through one hold after another, at the least, before
/// [`Buffer::push`] fails with [`Error::Lag`]: twice the delay, so a source falling behind
/// without end fails a few holds in, but no less than two steering steps, so a burst of
/// congestion lasting seconds at a small delay drops what it made late and recovers. It must
/// also have grown past a frame opening an upstream group on the track, since a path's lag
/// grows within a group until the relay can expire it.
fn growth(delay: Duration) -> Duration {
	(2 * delay).max(2 * STEER)
}

/// How often the clock is steered, in our time: long enough that the floor covers a
/// group's worth of frames sent ahead by different amounts.
const STEER: Duration = Duration::from_secs(2);
/// How long [`Buffer::margin`] takes the least of, in our time: a report's interval.
const MARGIN: Duration = Duration::from_secs(1);
/// How far back the floors are kept, in decode time: a spell of queueing shorter than half
/// of it moves neither the rate nor the slack.
const RATE_WINDOW: f64 = 600.0;
/// How many steering steps a track's lead is the median of: a window's worth, so a spell of
/// queueing shorter than half of it does not move the lead either.
const LEADS: usize = (RATE_WINDOW / STEER.as_secs_f64()) as usize;
/// How quickly the clock pulls the slack back to the delay: it closes the gap over this
/// many seconds, or slower where the slew limit could not stop it in time.
const RESPONSE: f64 = 600.0;
/// The furthest the clock runs off ours: 810 Hz of the 27 MHz system clock (ISO/IEC 13818-1
/// 2.4.2.1).
pub(crate) const MAX_DRIFT: f64 = 810.0 / 27e6;
/// How fast that may change, per second: 0.075 Hz/s of 27 MHz (ISO/IEC 13818-1 2.4.2.1).
const MAX_SLEW: f64 = 0.075 / 27e6;
/// The furthest off ours a source's rate is read as its clock's: 0.1 %, a crystal's worst many
/// times over. Further off, the source is a feed not keeping up with its media, as an importer
/// starved of CPU, or the path to it is narrower than the media and drains its backlog oldest
/// first; the arrivals look the same.
const CLOCK: f64 = 1e-3;
/// How close two tracks' depths under their envelopes are to fit them equally, in seconds: a
/// nanosecond, the resolution of the times they are measured from.
const FIT: f64 = 1e-9;
/// How much of the delay a frame may lag its track's last frame by, past what their decode
/// times account for, as jitter: more is a suspected step in the source's phase. A step under
/// it that the fit reads as drift costs less than the half of the delay that fails
/// [`Buffer::push`].
const STEP: f64 = 0.25;
/// How far off the pace of their decode times a track's frames may arrive behind a pause, as a
/// share of it: a source flowing again sends at its media's pace, give or take its jitter.
const PACE: f64 = 0.05;

/// The decode timeline's mapping onto ours: where a frame decoding at `base` is due, less the
/// delay, and how much longer than the decode timeline ours runs.
#[derive(Clone, Copy)]
struct Clock {
	generation: u64,
	anchor: Instant,
	base: Decode,
	/// As a fraction of the decode timeline.
	drift: f64,
	/// It was re-acquired on a lag past the delay and has not steered since: a lag that
	/// outlasts the delay again on it is one the re-acquisition did not fix.
	resynced: bool,
}

/// The clock the current generation replaced, kept until that generation's first frame goes out,
/// so none it queued has gone out yet.
struct Previous<K> {
	clock: Clock,
	/// The last continuous recording frame when the next timeline opened.
	through: Decode,
	/// The deadlines queued on the current generation.
	queued: Earliest<K>,
}

/// The earliest deadline each track has queued on one generation, and the earliest of them all.
struct Earliest<K> {
	tracks: BTreeMap<K, Instant>,
	order: BTreeSet<(Instant, K)>,
}

impl<K: Ord + Clone> Earliest<K> {
	fn new() -> Self {
		Self {
			tracks: BTreeMap::new(),
			order: BTreeSet::new(),
		}
	}

	/// `key` queued a frame due at `deadline`.
	fn insert(&mut self, key: K, deadline: Instant) {
		if self.tracks.get(&key).is_some_and(|earliest| *earliest <= deadline) {
			return;
		}
		self.remove(&key);
		self.tracks.insert(key.clone(), deadline);
		self.order.insert((deadline, key));
	}

	/// `key` dropped everything it had queued.
	fn remove(&mut self, key: &K) {
		if let Some((key, deadline)) = self.tracks.remove_entry(key) {
			self.order.remove(&(deadline, key));
		}
	}

	fn first(&self) -> Option<Instant> {
		self.order.first().map(|(deadline, _)| *deadline)
	}
}

/// What opened an acquisition, which decides how it ends.
enum Opened<K> {
	/// The first frames, before any clock.
	Start,
	/// A restart or an unmarked step moved the timeline, so it opens a generation.
	Move,
	/// A frame missed its deadline on the clock behind a step in its arrival
	/// ([`Engine::late`]). It ends back on that clock unless the lag holds as a pause's does.
	/// Each track it holds keeps the frame its lag is judged from.
	Lag(BTreeMap<K, Before>),
}

/// How a late frame's hold judged the lag its frames show.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
	/// It holds as a pause's does: the source flows again at its media's pace.
	Pause,
	/// It does not: a backlog a stall released draining, or a frame that stalled alone.
	Stall,
	/// It grows as the frames arrive, slower than their media.
	Growth,
}

/// A track's frame before the step its frames lag.
#[derive(Clone, Copy)]
struct Before {
	arrived: Instant,
	decode: Decode,
	/// When the track's last frame decodes, which is later than `decode` while a step is
	/// suspected on it: the hold measures the track's cadence from it.
	last: Decode,
}

/// A generation whose clock is being acquired.
struct Acquire<K, T> {
	generation: u64,
	/// When its first frame was read; it ends a delay later at the latest.
	since: Instant,
	/// Its frames, in arrival order.
	frames: Vec<(K, Arrival<T>)>,
	/// Its tracks, and what each holds of its frames.
	tracks: BTreeMap<K, Held>,
	/// A track crossed a group boundary while these frames were being read.
	grouped: bool,
	opened: Opened<K>,
}

/// What one track holds of an acquisition.
struct Held {
	/// Whether it is partway through a group, so its next sync frame starts the next one.
	mid: bool,
	/// What its frames hold against the byte budget.
	bytes: usize,
	/// The source's restart counter at its last frame, and when that frame decodes.
	restart: u64,
	decode: Decode,
}

impl<K: Ord, T> Acquire<K, T> {
	/// The frame to anchor on: each track's freshest frame (the one read least behind its
	/// decode time) is that track's slack less its queueing, and of those, the one with the least
	/// slack, so the track sent latest against its decode time still has the delay.
	fn fresh(&self) -> (&K, &Arrival<T>) {
		self.freshest()
			.into_iter()
			.max_by_key(|(_, frame)| since(self.since, frame.read) - frame.decode.as_nanos())
			.expect("an acquisition holds a frame")
	}

	fn freshest(&self) -> BTreeMap<&K, &Arrival<T>> {
		let behind = |frame: &Arrival<T>| since(self.since, frame.read) - frame.decode.as_nanos();
		let mut freshest: BTreeMap<&K, &Arrival<T>> = BTreeMap::new();
		for (key, frame) in &self.frames {
			let best = freshest.entry(key).or_insert(frame);
			if behind(frame) < behind(best) {
				*best = frame;
			}
		}
		freshest
	}

	/// Whether its frames lag as a source flowing again behind a pause does, judged at `now`:
	/// each track it holds delivered `step` of its media (its share of it, for one that joined
	/// the hold late, by the part of the hold it was held for), or sends its frames further apart
	/// than that and is not a `step` past when its next was due; and each track's least queued
	/// frame in the last quarter of what it holds is as far behind its decode time as in the
	/// first, within a quarter of `step` as jitter and [`PACE`] of the decode time between them;
	/// and on the steadiest track, within [`PACE`] and a sixteenth of `step` even counting
	/// a rise and drain together. A backlog a stall released arrives faster than the media, a
	/// path narrower than it slower, or in fewer frames than the time it held them, and a frame
	/// that stalled alone has none behind it. The least of each quarter passes over a keyframe's
	/// burst, and the jitter over a send-ahead that wanders a little; a drain moves every track,
	/// so the steadiest shows it however short the hold. A track whose frames, held with the
	/// queued bytes of its own, filled `max_bytes` is judged over the span it kept, since
	/// reading stopped there. A lag that moved further behind is [`Verdict::Growth`].
	fn judge(&self, step: Duration, now: Instant, tracks: &BTreeMap<K, Track<T>>, max_bytes: usize) -> Verdict {
		let step = step.as_nanos() as i128;
		let behind = |frame: &&Arrival<T>| since(self.since, frame.arrived) - frame.decode.as_nanos();
		let moving = |late: i128, early: i128| match late > early {
			true => Verdict::Growth,
			false => Verdict::Stall,
		};
		// The steadiest track's move past its pace, and the verdict were that too much.
		let mut steadiest: Option<(f64, Verdict)> = None;
		for (key, held) in &self.tracks {
			let frames: Vec<&Arrival<T>> = (self.frames.iter())
				.filter(|(held, _)| held == key)
				.map(|(_, frame)| frame)
				.collect();
			let Some(last) = frames.last() else {
				continue;
			};
			let decodes = frames.iter().map(|frame| frame.decode.as_nanos());
			let span = decodes.clone().max().unwrap_or(0) - decodes.min().unwrap_or(0);
			if frames.len() >= 2 {
				let quarter = (frames.len() / 4).max(1);
				let least = |frames: &[&Arrival<T>]| {
					let frame = *frames.iter().min_by_key(|frame| behind(frame)).expect("a frame");
					(behind(&frame), frame.decode.as_nanos())
				};
				let (early, early_at) = least(&frames[..quarter]);
				let (late, late_at) = least(&frames[frames.len() - quarter..]);
				let moved = (late - early).abs();
				if (moved - step / 4) as f64 > span as f64 * PACE {
					return moving(late, early);
				}
				let mut off = moved as f64 - (late_at - early_at).abs() as f64 * PACE;
				let mut verdict = moving(late, early);
				let jitter = step / 16;
				if frames.len() >= 4 && off <= jitter as f64 {
					// Matching ends can hide a queue that grew and drained within the hold.
					// Allow each leg its pace, but share the hold's jitter allowance.
					let mid = frames.len() / 2;
					let (second, second_at) = least(&frames[quarter..mid]);
					let (third, third_at) = least(&frames[mid..frames.len() - quarter]);
					let rise = (second - early) as f64 - (second_at - early_at).abs() as f64 * PACE;
					let drain = (third - late) as f64 - (late_at - third_at).abs() as f64 * PACE;
					// A repeating encoder cadence can show the same peak every hold.
					// If the previous hold ended at this lag too, the queue made no progress.
					let repeating = tracks.get(key).is_some_and(|track| {
						let previous = since(self.since, track.arrived) - track.decode.as_nanos();
						(late - previous).abs() <= jitter
					});
					if !repeating && rise > 0.0 && drain > 0.0 && rise + drain > jitter as f64 {
						off = rise + drain;
						verdict = Verdict::Stall;
					}
				}
				if steadiest.as_ref().is_none_or(|(steadiest, _)| off < *steadiest) {
					steadiest = Some((off, verdict));
				}
			}
			let previous = match (&frames[..], &self.opened) {
				([.., previous, _], _) => Some(previous.decode),
				(_, Opened::Lag(from)) => from.get(key).map(|before| before.last),
				_ => None,
			};
			let interval = previous.map_or(0, |previous| last.decode.as_nanos() - previous.as_nanos());
			let sparse = interval > step && since(last.read, now) < interval + step;
			// A track that joined the hold late, as one sent behind the track that opened it, has
			// had less time to deliver: it owes its share of the hold's `step`.
			let owed = match since(self.since, now) {
				hold if hold > 0 => step * since(frames[0].read, now).clamp(0, hold) / hold,
				_ => step,
			};
			if span < owed && !sparse && held.bytes + tracks.get(key).map_or(0, |track| track.bytes) < max_bytes {
				return Verdict::Stall;
			}
		}
		match steadiest {
			Some((off, verdict)) if off > (step / 16) as f64 => verdict,
			_ => Verdict::Pause,
		}
	}

	/// When it ends: once a frame that could still go out on time falls due on the freshest
	/// frame's clock, since waiting longer would drop it, and a delay after it began at the
	/// latest.
	fn end(&self, delay: Duration) -> Instant {
		let (_, fresh) = self.fresh();
		let due = |frame: &Arrival<T>| {
			let ahead = frame.decode.as_nanos() - fresh.decode.as_nanos();
			offset(fresh.read.saturating_add(delay), ahead)
		};
		self.frames
			.iter()
			.filter_map(|(_, frame)| due(frame).filter(|due| *due >= frame.read))
			.chain([self.since.saturating_add(delay)])
			.min()
			.expect("a bound")
	}
}

/// What the clock is steered on.
struct Steer<K> {
	/// This step's floor.
	floor: Option<Floor<K>>,
	/// Each step's floor, as its decode time and phase in seconds, over the last
	/// [`RATE_WINDOW`].
	phase: VecDeque<(f64, f64)>,
	/// Each track's own phase at each step that heard it, over the same window. The slope of
	/// the steadiest's envelope is how much faster the source's clock runs than ours.
	tracks: BTreeMap<K, VecDeque<(f64, f64)>>,
	/// How far the drift has moved the deadlines, in seconds.
	steered: f64,
	/// The source's clock rate off ours, as last measured: positive runs fast.
	source: Option<f64>,
	/// How far the slack of the track sent latest sat off the delay, in seconds, as last
	/// measured: the gap the clock pulls shut.
	offset: Option<f64>,
	/// What is left of the gap between the slack and the delay that the rate's first
	/// measurement found, in seconds: what anchoring on frames that reached us late or early
	/// left, which the rate did not cost.
	startup: Option<f64>,
	/// The tracks whose frames lag a suspected step behind their last frame before it.
	suspect: BTreeMap<K, Suspect>,
	/// How far each track's floors moved for a step it lagged while others were still
	/// suspected, in seconds: the floors' own series moves once none is.
	shifted: BTreeMap<K, f64>,
	/// How far each track's phase has been rebased since the clock was acquired, in seconds: a
	/// lag on top of it is judged as the lag the source has fallen behind in all.
	absorbed: BTreeMap<K, f64>,
}

/// A track lagging a suspected step in the source's phase, while the step is judged.
struct Suspect {
	/// Its last frame before the step: when it arrived and when it decodes.
	arrived: Instant,
	decode: Decode,
	/// When its first frame behind the step decodes, in seconds.
	since: f64,
	/// When its latest frame behind the step decodes, in seconds.
	latest: f64,
	/// How far its latest frame lagged the one before the step, in seconds.
	lag: f64,
	/// When its unbroken run of holds that each found the lag growing ([`Verdict::Growth`])
	/// began, while the last hold did. Growth unbroken for [`growth`] is
	/// a source falling further behind without end, which no clock fixes; a shorter run is a
	/// burst of congestion the track recovers from. Whatever ends the suspicion ends this with
	/// it, and another track's steering clears nothing.
	growing: Option<Instant>,
}

impl<K> Default for Steer<K> {
	fn default() -> Self {
		Self {
			floor: None,
			phase: VecDeque::new(),
			tracks: BTreeMap::new(),
			steered: 0.0,
			source: None,
			offset: None,
			startup: None,
			suspect: BTreeMap::new(),
			shifted: BTreeMap::new(),
			absorbed: BTreeMap::new(),
		}
	}
}

impl<K: Ord + Clone> Steer<K> {
	/// Move the floors a track measured before a step its own frames have lagged for half the
	/// [`RATE_WINDOW`] down by it, so its fit runs on from the source's new phase, and stop
	/// suspecting it; a track whose lag clears sooner keeps its floors. Once no track is
	/// suspected, the floors' own series moves as their least did, and the startup gap with
	/// it, so the step is not charged to the rate.
	fn rebase(&mut self) {
		let due: Vec<K> = (self.suspect.iter())
			.filter(|(_, suspect)| suspect.latest - suspect.since >= RATE_WINDOW / 2.0)
			.map(|(key, _)| key.clone())
			.collect();
		for key in due {
			let lag = self.suspect.remove(&key).map_or(0.0, |suspect| suspect.lag);
			if let Some(series) = self.tracks.get_mut(&key) {
				series.iter_mut().for_each(|(_, phase)| *phase -= lag);
			}
			*self.absorbed.entry(key.clone()).or_insert(0.0) += lag;
			*self.shifted.entry(key).or_insert(0.0) += lag;
		}
		if !self.suspect.is_empty() || self.shifted.is_empty() {
			return;
		}
		let shifted = std::mem::take(&mut self.shifted);
		let (mut before, mut after) = (f64::INFINITY, f64::INFINITY);
		for (key, series) in &self.tracks {
			if let Some(&(_, phase)) = series.back() {
				before = before.min(phase + shifted.get(key).copied().unwrap_or(0.0));
				after = after.min(phase);
			}
		}
		let least = before - after;
		if least.is_finite() {
			self.phase.iter_mut().for_each(|(_, phase)| *phase -= least);
			if let Some(startup) = &mut self.startup {
				*startup -= least;
			}
		}
	}

	/// The source's rate and the floor's phase now. The rate is the slope of the envelope of
	/// whichever track in `heard`, of those heard in at least half the floors, lies closest
	/// under its own at the median, so a spell of queueing on it shorter than half the window
	/// does not hand the rate to another; the phase is the floors' envelope at that slope.
	///
	/// Of tracks that fit their envelopes equally, as any with only two floors does, the one
	/// measuring the least drift is taken: a track whose send-ahead wanders fits as well as one
	/// that holds steady, and only the source's clock moves every track.
	fn measure<'a>(&self, heard: impl Iterator<Item = &'a K>, now: f64) -> Option<(f64, f64)>
	where
		K: 'a,
	{
		let fits: Vec<_> = heard
			.filter_map(|key| self.tracks.get(key))
			.filter(|series| 2 * series.len() >= self.phase.len())
			.filter_map(|series| {
				let (slope, at) = envelope(series, now)?;
				Some((series, slope, at))
			})
			.collect();
		// A depth only chooses between tracks, and sorting for it is most of a step's work.
		let steadiest = match fits[..] {
			[(_, slope, _)] => Some(slope),
			_ => {
				let depths: Vec<(f64, f64)> = (fits.iter())
					.map(|&(series, slope, at)| (depth(series, slope, at, now), slope))
					.collect();
				let best = depths.iter().map(|&(depth, _)| depth).fold(f64::INFINITY, f64::min);
				(depths.iter())
					.filter(|&&(depth, _)| depth - best <= FIT)
					.map(|&(_, slope)| slope)
					.min_by(|a, b| a.abs().total_cmp(&b.abs()))
			}
		};
		let rate = match steadiest {
			Some(rate) => rate,
			None => envelope(&self.phase, now)?.0,
		};
		let at = self.phase.iter().map(|&(x, y)| y + rate * (now - x)).reduce(f64::max)?;
		Some((rate, at))
	}
}

/// Each track's frame with the most slack in a step: the one queued least on its way. The
/// step's floor is the track with the least of those, the one sent latest against its decode time.
struct Floor<K> {
	/// Per track, its slack past the delay, less how far the drift has moved its deadline, and
	/// when it decodes, in seconds.
	tracks: BTreeMap<K, (f64, f64)>,
	/// When the step's first frame was read.
	began: Instant,
}

/// Where a queued frame sits in its group, so a shed can resume the track as [`Admit`] would.
#[derive(Clone, Copy)]
struct Place {
	sync: bool,
	leading: bool,
	/// A frame of its track dropped after one had gone out, and this is the first queued since.
	after_loss: bool,
}

/// Which frames a track admits to its queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Admit {
	/// Every frame that makes its deadline.
	Flowing,
	/// None until the next sync frame.
	Waiting,
	/// It resumed at its last sync frame after waiting, whose leading frames are dropped too:
	/// they reference the frames dropped while waiting.
	Resumed,
}

struct Track<T> {
	/// Frames in arrival order, each with its generation, decode time, deadline, bytes, and
	/// place in its group.
	queue: VecDeque<(u64, Decode, Instant, T, usize, Place)>,
	/// Wake the reader when its future tail enters the admission window.
	read_timer: Option<Pin<Box<Sleep>>>,
	/// What its queued frames hold against the byte budget.
	bytes: usize,
	/// The source's restart counter at the last frame, when it decodes, and when it arrived.
	restart: u64,
	decode: Decode,
	arrived: Instant,
	/// The generation of the last frame.
	generation: u64,
	admit: Admit,
	/// Whether a frame of it has gone out. Until one has, a loss takes everything it holds.
	started: bool,
	/// A frame dropped since it started, so the next it queues follows a loss.
	lost: bool,
	/// When its unbroken run of frames missing their deadline began, while the last one did, since
	/// its timeline last moved.
	late: Option<Instant>,
	/// What it dropped for its deadline, while no frame of it has gone out.
	starved: Option<Starved>,
}

/// What a track dropped before any frame of it went out ([`Engine::poll_starved`]).
#[derive(Clone, Copy)]
struct Starved {
	/// When the first and the last of it were read.
	since: Instant,
	last: Instant,
	/// How many of them were sync frames, each one a start the track missed.
	syncs: u32,
}

impl Starved {
	/// Count a dropped frame read at `read`.
	fn count(starved: &mut Option<Self>, read: Instant, sync: bool) {
		let starved = starved.get_or_insert(Self {
			since: read,
			last: read,
			syncs: 0,
		});
		starved.last = starved.last.max(read);
		starved.syncs = starved.syncs.saturating_add(u32::from(sync));
	}

	/// Whether the track keeps missing its start under `delay` rather than riding out its join or
	/// a stall: it missed [`STARTS`] over the time a lag may grow ([`growth`]), or everything for a
	/// [`RATE_WINDOW`], as video refreshed without keyframes, which gets no other start.
	fn sustained(&self, delay: Duration) -> bool {
		let span = self.last.saturating_duration_since(self.since);
		(self.syncs >= STARTS && span >= growth(delay)) || span >= Duration::from_secs_f64(RATE_WINDOW)
	}
}

/// How many sync frames a track misses before it counts as [starved](Starved::sustained): the one a
/// joiner is handed already old, one a stall may cost, and one neither explains.
const STARTS: u32 = 3;

impl<K: Ord + Clone, T> Engine<K, T> {
	pub fn new(delay: Duration) -> Self {
		Self {
			delay,
			playback: Playback::Live,
			clock: None,
			previous: None,
			acquire: None,
			tracks: BTreeMap::new(),
			max_bytes: MAX_BYTES,
			horizon: None,
			expect: BTreeSet::new(),
			released: None,
			shed: None,
			steer: Steer::default(),
			leads: BTreeMap::new(),
			timer: None,
			starve_timer: None,
			dropped: 0,
			trimmed: 0,
			out_of_tolerance: 0,
			fed: Fed::default(),
			opened: BTreeMap::new(),
			margin: None,
			margin_epoch: 0,
			spare: None,
			failed: None,
			hold: None,
			awaited: None,
			merge: Merge::Off,
		}
	}

	/// Merge the tracks by decode time without a delay, for media read faster or slower than it
	/// plays: every frame shares one timeline, whenever it was read, and none is dropped. The
	/// caller says when a track still owes an earlier frame ([`Self::hold_merge`]).
	pub fn merging(mut self) -> Self {
		debug_assert!(self.delay.is_zero(), "a merge runs on no clock");
		self.merge = Merge::Flowing;
		self
	}

	/// Whether the tracks are merged ([`Self::merging`]).
	pub fn merges(&self) -> bool {
		self.merge != Merge::Off
	}

	/// While merging, hold every frame back when a track with nothing queued may still read one
	/// that decodes `earlier`, until a track fills its byte budget. Returns whether that changed,
	/// after which [`Self::full`] answers anew: a held track reads on.
	pub fn hold_merge(&mut self, earlier: bool) -> bool {
		let merge = match (self.merge, earlier) {
			(Merge::Off, _) => return false,
			(_, true) => Merge::Held,
			(_, false) => Merge::Flowing,
		};
		std::mem::replace(&mut self.merge, merge) != merge
	}

	/// Whether the merge keeps every frame back: held, with no track at its byte budget.
	fn merge_held(&self) -> bool {
		self.merge == Merge::Held && self.tracks.values().all(|track| track.bytes < self.max_bytes)
	}

	/// How long past its decode time each frame is held.
	pub fn delay(&self) -> Duration {
		self.delay
	}

	/// Hold every track's frames that decode after the last frame of any other track in `keys`,
	/// tracks whose next frames may decode before them, until those push frames decoding no earlier; all of
	/// a generation they have yet to push to. Held frames wait while their track reads on
	/// within its budget ([`Self::full`]). Once
	/// any track's queue spans more than `span` of decode time, every front goes anyway, in decode
	/// order across the tracks, so one that stalls holds the others back only so far while they
	/// keep reading, and none passes an earlier frame queued on a sparser track. The bound is in media
	/// time, not wall time: a shorter queue waits for the held track however long it pauses. Without `keys`, frames go out in order.
	pub fn hold_behind(&mut self, keys: Vec<K>, span: Duration) {
		self.hold = (!keys.is_empty()).then_some(Hold { keys, span });
	}

	/// Tracks whose decode clock still holds their first frame, so they may be the latest sent by
	/// as long as the clock holds it: while one is unheard, an acquisition waits the longer of two
	/// delays and `span` after it began, rather than anchoring on the other tracks and judging the
	/// held frame late once its clock releases it. Without `keys`, it waits two delays. Set it
	/// after each read, before polling, so it names what the clocks hold as the engine judges.
	pub fn await_held(&mut self, keys: Vec<K>, span: Duration) {
		self.awaited = (!keys.is_empty()).then_some(Hold { keys, span });
	}

	/// Whether the hold keeps back a frame of `key` on `generation` decoding at `decode`.
	fn held_back(&self, key: &K, generation: u64, decode: Decode) -> bool {
		let Some(hold) = &self.hold else {
			return false;
		};
		// A held track waits behind the others too, never itself, so clocks settling at different
		// depths go out in decode order. Each waits only on a track whose last frame decodes before
		// its front, which can't be mutual.
		hold.keys.iter().filter(|behind| *behind != key).any(|behind| {
			self.tracks.get(behind).is_none_or(|last| {
				last.generation < generation || (last.generation == generation && last.decode < decode)
			})
		})
	}

	/// Whether the hold keeps back the front of `key`'s queue: it decodes past what the hold lets
	/// through, and no queue has outlasted the hold ([`Self::escaped`]).
	fn front_held(&self, key: &K, track: &Track<T>) -> bool {
		let Some((generation, front, ..)) = track.queue.front() else {
			return false;
		};
		!self.escaped() && self.held_back(key, *generation, *front)
	}

	/// Whether some track's queue spans more than the hold's span of decode time, so the hold lets
	/// every front go: in decode order across the tracks, so a track still within the span is not
	/// passed by later frames of the one that outlasted it.
	fn escaped(&self) -> bool {
		let Some(hold) = &self.hold else {
			return false;
		};
		self.tracks
			.values()
			.any(|track| match (track.queue.front(), track.queue.back()) {
				(Some((_, front, ..)), Some((_, back, ..))) => {
					back.as_nanos() - front.as_nanos() > hold.span.as_nanos() as i128
				}
				_ => false,
			})
	}

	/// The tracks an acquisition waits to hear from, two delays at most, before it anchors: any
	/// of them may be the one sent latest against its decode time.
	pub fn expect(&mut self, keys: impl IntoIterator<Item = K>) {
		self.expect = keys.into_iter().collect();
	}

	/// Select the clock before reading a publisher's first frame.
	pub fn set_playback(&mut self, playback: Playback) {
		self.playback = playback;
		self.merge = match playback == Playback::Recording && self.delay.is_zero() {
			true => Merge::Flowing,
			false => Merge::Off,
		};
	}

	/// Hold back each track's reader once it holds `bytes`.
	#[cfg(test)]
	pub fn with_max_bytes(mut self, bytes: usize) -> Self {
		self.max_bytes = bytes;
		self
	}

	/// Whether each clock anchors on its first frame.
	pub fn replaying(&self) -> bool {
		self.playback != Playback::Live
	}

	pub fn recording(&self) -> bool {
		self.playback == Playback::Recording
	}

	/// Queue a frame, or drop it if it cannot make its deadline. Fails once the source's clock
	/// runs further off ours than the clock may follow, or once the source falls the delay
	/// behind again on a clock re-acquired for its last lag before that clock has steered. A
	/// feed past [`CLOCK`] fails once it falls the delay behind again past a group boundary on
	/// the clock re-acquired behind it, or at once in a replacement still pending, and once it
	/// runs the delay ahead of where it ever lagged with no upstream gap in the rate window. A
	/// started track fails once its frames have missed every deadline for the rate window.
	pub fn push(&mut self, key: K, arrival: Arrival<T>) -> Result<Push, Error> {
		let push = self.admit(key, arrival, false)?;
		self.failed.take().map_or(Ok(push), Err)
	}

	/// [`Self::push`] for a replacement still pending, which fails a feed the delay behind at once
	/// rather than re-acquire behind it: keeping the program that plays costs no latency.
	fn push_replacement(&mut self, key: K, arrival: Arrival<T>) -> Result<Push, Error> {
		let push = self.admit(key, arrival, true)?;
		self.failed.take().map_or(Ok(push), Err)
	}

	fn admit(&mut self, key: K, arrival: Arrival<T>, replacing: bool) -> Result<Push, Error> {
		if arrival.delivered.opens {
			self.opened.insert(key.clone(), arrival.read);
		}
		let held = self.acquire.as_ref().and_then(|acquire| acquire.tracks.get(&key));
		// A restart behind what the track already holds cannot decode in order on the clock the
		// acquisition would anchor, so the acquisition ends at it and the frame opens the next.
		// So does any restart in an acquisition a late frame opened: it holds the old timeline.
		if held
			.is_some_and(|held| held.restart != arrival.restart && (arrival.decode < held.decode || self.provisional()))
		{
			self.acquired();
		}
		let held = self
			.acquire
			.as_ref()
			.is_some_and(|acquire| acquire.tracks.contains_key(&key));
		let provisional = self.provisional();
		let jumps = (!held || provisional) && self.jumps(&key, &arrival);
		// A step, on a track it holds or another, ends an acquisition a late frame opened on
		// what it holds, so no frame of the old timeline anchors the generation the step opens.
		// The frame stepped from its track's last, whatever clock that settles on.
		if jumps && provisional {
			self.acquired();
		}
		let held = self
			.acquire
			.as_ref()
			.is_some_and(|acquire| acquire.tracks.contains_key(&key));
		// While a move is acquired, a late frame is the old timeline's, and drops there.
		let moving = (self.acquire.as_ref()).is_some_and(|acquire| matches!(acquire.opened, Opened::Move));
		let late = !held && !jumps && !moving && self.late(&key, &arrival);
		let Some(clock) = self.clock.filter(|_| !held && !jumps && !late) else {
			self.hold(key, arrival, jumps);
			return Ok(Push::Queued);
		};
		if let Some(previous) = self.lagging(&key, &arrival) {
			let deadline = self.deadline(&previous, arrival.decode).max(arrival.deadline_floor);
			return Ok(self.queue(key, arrival, previous.generation, deadline, false));
		}
		let deadline = self.deadline(&clock, arrival.decode).max(arrival.deadline_floor);
		// A track still on an earlier generation, crossing no restart, that the previous clock
		// refused and the current one does not land is on the old timeline: it is late, and
		// says nothing about the current clock.
		let behind = self
			.tracks
			.get(&key)
			.filter(|track| track.generation != clock.generation && track.restart == arrival.restart);
		if let Some(track) = behind
			&& self.playback != Playback::Recording
			&& !self.delay.is_zero()
			&& !self.lands(&key, deadline, arrival.arrived)
		{
			let generation = track.generation;
			return Ok(self.queue(key, arrival, generation, None, false));
		}
		let shed = deadline.zip(self.shed).is_some_and(|(deadline, shed)| deadline < shed);
		if self.playback != Playback::Recording
			&& self.released.is_some()
			&& !self.delay.is_zero()
			&& !shed && arrival.deadline_floor.is_none()
		{
			self.steer(&key, deadline, &arrival, replacing)?;
		}
		Ok(self.queue(key, arrival, clock.generation, deadline, false))
	}

	/// Only continuous tracks set the pace of a recording. A sparse track can
	/// already have a cue for much later queued when the media clock restarts.
	fn sparse(&self, key: &K) -> bool {
		self.recording() && !self.expect.is_empty() && !self.expect.contains(key)
	}

	/// A cue can be stamped at the new PCR, before the first new picture decodes.
	/// Keep only cues covered by the old media on the previous clock. A cue in
	/// the gap must never make the recording play out that gap.
	fn crosses(&self, decode: Decode) -> bool {
		self.previous.as_ref().is_some_and(|previous| decode > previous.through)
			|| self.clock.is_some_and(|clock| decode >= clock.base)
	}

	/// The previous generation's clock, for a frame of a track the restart that opened the
	/// current one has not reached yet: still on the previous generation, crossing no restart,
	/// on that clock. Live frames must fit before the current generation's first frame.
	/// A recording can move the restart later to make room for the previous tail.
	fn lagging(&self, key: &K, arrival: &Arrival<T>) -> Option<Clock> {
		let previous = self.previous.as_ref()?.clock;
		if self.sparse(key) && self.crosses(arrival.decode) {
			return None;
		}
		let track = self.tracks.get(key)?;
		let deadline = self.deadline(&previous, arrival.decode);
		let lags = track.generation == previous.generation
			&& track.restart == arrival.restart
			&& (self.recording()
				|| (self.lands(key, deadline, arrival.arrived)
					&& deadline.is_some_and(|deadline| self.opened().is_none_or(|first| deadline <= first))));
		lags.then_some(previous)
	}

	/// The earliest deadline queued on the current generation, while the previous clock is kept.
	fn opened(&self) -> Option<Instant> {
		let first = self.previous.as_ref()?.queued.first();
		debug_assert_eq!(first, self.current().map(|(_, deadline)| deadline).min());
		first
	}

	/// The track and deadline of every frame queued on the current generation.
	fn current(&self) -> impl Iterator<Item = (&K, Instant)> {
		let generation = self.clock.map(|clock| clock.generation);
		self.tracks.iter().flat_map(move |(key, track)| {
			(track.queue.iter())
				.filter(move |(queued, ..)| Some(*queued) == generation)
				.map(move |(_, _, deadline, ..)| (key, *deadline))
		})
	}

	/// Recompute [`Self::opened`] from the queues, after frames left them or moved some way other
	/// than [`Self::queue`].
	fn rescan(&mut self) {
		if self.previous.is_none() {
			return;
		}
		let mut queued = Earliest::new();
		for (key, deadline) in self.current() {
			queued.insert(key.clone(), deadline);
		}
		if let Some(previous) = &mut self.previous {
			previous.queued = queued;
		}
	}

	/// Open the next generation on `clock`, keeping the one it replaces.
	fn replace(&mut self, clock: Clock) {
		self.previous = self.clock.replace(clock).map(|clock| {
			let through = if self.recording() {
				self.tracks
					.iter()
					.filter(|(key, track)| track.generation == clock.generation && !self.sparse(key))
					.map(|(_, track)| track.decode)
					.max()
					.unwrap_or(clock.base)
			} else {
				clock.base
			};
			Previous {
				clock,
				through,
				queued: Earliest::new(),
			}
		});
	}

	/// Whether a frame moves its track off the clock: a restart, unless the track is crossing
	/// one another track already opened a generation for and the frame lands on its clock, or
	/// a step in its timeline with no marker that the delay cannot absorb. A track reaching the
	/// new timeline without a marker of its own makes such a step, and so does one whose skipped
	/// groups held a marker the publisher shed: either belongs to a new generation, not far
	/// ahead on the old clock.
	///
	/// An unmarked step is told apart from drift and queueing by size, not by a skip: after a
	/// stall drains the queue, a frame that is merely less queued than the one the clock
	/// anchored on is held past [`Self::bound`] too, and a new generation for it would cost the
	/// output a discontinuity. Forward, a frame is held
	/// past [`Self::bound`] and reached us more than a delay earlier against its decode time
	/// than its track's last: no clock within [`MAX_DRIFT`] moves it that far in the time
	/// between them, and frames reach us in the order they are sent, so neither a backlog
	/// draining nor a track whose frames are sparse does. Back, a frame decodes before its
	/// track's last and is late: a stall only delays what comes next. It is a step on the
	/// clock's own generation, since a track still on an earlier one is on that timeline.
	/// Held for the next generation, the frame never steers the old clock. A marker before the
	/// first release keeps the clock unless it regresses behind frames already queued; one that
	/// regresses behind frames still acquiring ends that acquisition first ([`Self::push`]). Without
	/// a delay nothing is held or late, so an unmarked step costs nothing there.
	fn jumps(&self, key: &K, arrival: &Arrival<T>) -> bool {
		// A merge has one timeline, on which a restart is only a later decode time.
		if self.merges() && !self.recording() {
			return false;
		}
		let (Some(clock), Some(track)) = (self.clock, self.tracks.get(key)) else {
			return false;
		};
		// Every marked recording restart crosses once. Its other tracks may
		// still be finishing the previous timeline, however far away it was.
		if self.recording() {
			return !self.sparse(key) && track.generation == clock.generation && track.restart != arrival.restart;
		}
		let deadline = self.deadline(&clock, arrival.decode);
		let restarted = track.restart != arrival.restart
			&& (self.released.is_some() || arrival.decode < track.decode)
			&& (track.generation == clock.generation || !self.lands(key, deadline, arrival.arrived));
		let held = deadline.is_some_and(|deadline| deadline > self.bound(key, arrival.arrived));
		let unmarked = self.released.is_some() && !self.delay.is_zero() && track.generation == clock.generation;
		// A track a late frame's acquisition holds steps from the last frame held of it.
		let (decode, arrived) = (self.acquire.as_ref())
			.filter(|_| self.provisional())
			.and_then(|acquire| acquire.frames.iter().rev().find(|(held, _)| held == key))
			.map_or((track.decode, track.arrived), |(_, frame)| {
				(frame.decode, frame.arrived)
			});
		let elapsed = arrival.decode.as_nanos() - decode.as_nanos();
		let ahead = elapsed - since(arrived, arrival.arrived);
		let drift = (elapsed.abs() as f64 * MAX_DRIFT) as i128;
		let forward = held && ahead > self.delay.as_nanos() as i128 + drift;
		let back = elapsed < 0 && deadline.is_none_or(|deadline| deadline < arrival.arrived);
		restarted || (unmarked && (forward || back))
	}

	/// Whether the acquisition under way was opened by a late frame on the clock: no move
	/// opened it, and a clock was already running.
	fn provisional(&self) -> bool {
		(self.acquire.as_ref()).is_some_and(|acquire| matches!(acquire.opened, Opened::Lag(_)))
	}

	/// Whether a clock is being chosen: an acquisition is under way that a late frame did not
	/// open, so which clock its frames land on is not known yet.
	fn choosing(&self) -> bool {
		self.acquire.is_some() && !self.provisional()
	}

	/// The frame a frame of `key` is judged lagging from: its track's last before the step
	/// suspected on it, or its last.
	fn before(&self, key: &K) -> Option<Before> {
		let track = self.tracks.get(key)?;
		let (arrived, decode) = match self.steer.suspect.get(key) {
			Some(suspect) => (suspect.arrived, suspect.decode),
			None => (track.arrived, track.decode),
		};
		Some(Before {
			arrived,
			decode,
			last: track.decode,
		})
	}

	/// How far a frame may lag its track's last, past their decode times, as jitter.
	fn step(&self) -> Duration {
		Duration::from_secs_f64(self.delay.as_secs_f64() * STEP)
	}

	/// Whether a frame of a track on the clock's generation, crossing no restart, misses its
	/// deadline there behind a step in its arrival, once frames have gone out. It may lag a
	/// pause in its source, which the clock should re-acquire a delay behind, or lead a backlog
	/// a stall released, whose fresher frames still make the clock: it is held to tell which
	/// ([`Opened::Lag`]). A frame late with no step behind it is drift, which
	/// [`Self::steer`] judges, and is dropped. Replaying, each clock is anchored on its first
	/// frame, so a frame read with its backlog is never told apart from one the source sent
	/// late, and is dropped too.
	fn late(&self, key: &K, arrival: &Arrival<T>) -> bool {
		let (Some(clock), Some(track), Some(before)) = (self.clock, self.tracks.get(key), self.before(key)) else {
			return false;
		};
		let deadline = self.deadline(&clock, arrival.decode).max(arrival.deadline_floor);
		let shed = deadline.zip(self.shed).is_some_and(|(deadline, shed)| deadline < shed);
		let step = self.step().as_nanos() as i128;
		let absorbed = (self.steer.absorbed.get(key).copied().unwrap_or(0.0) * 1e9) as i128;
		let lag =
			since(before.arrived, arrival.arrived) - (arrival.decode.as_nanos() - before.decode.as_nanos()) + absorbed;
		self.released.is_some()
			&& !self.delay.is_zero()
			&& !self.replaying()
			&& !shed && track.generation == clock.generation
			&& track.restart == arrival.restart
			&& deadline.is_none_or(|deadline| deadline < arrival.arrived)
			&& lag > step
	}

	/// Hold a frame for the generation being acquired, starting one if none is, and anchor it
	/// when output is polled after a track starts a new group. Without a delay, or replaying,
	/// it anchors at once. A frame that `moved` the timeline makes the acquisition open a
	/// generation.
	fn hold(&mut self, key: K, arrival: Arrival<T>, moved: bool) {
		let generation = self.clock.map_or(0, |clock| clock.generation + 1);
		let before = self.before(&key);
		let opened = match self.clock {
			None => Opened::Start,
			Some(_) if moved => Opened::Move,
			Some(_) => Opened::Lag(BTreeMap::new()),
		};
		// A move ends an acquisition a late frame opened before it opens its own ([`Self::push`]).
		let acquire = self.acquire.get_or_insert_with(|| Acquire {
			generation,
			since: arrival.read,
			frames: Vec::new(),
			tracks: BTreeMap::new(),
			grouped: false,
			opened,
		});
		if let (Opened::Lag(from), Some(before)) = (&mut acquire.opened, before) {
			from.entry(key.clone()).or_insert(before);
		}
		let held = acquire.tracks.entry(key.clone()).or_insert(Held {
			mid: false,
			bytes: 0,
			restart: arrival.restart,
			decode: arrival.decode,
		});
		acquire.grouped |= arrival.sync && held.mid;
		held.mid |= !arrival.sync;
		held.bytes += arrival.cost();
		held.restart = arrival.restart;
		held.decode = arrival.decode;
		acquire.frames.push((key, arrival));
		// A live fill must read every track's available frames before choosing the clock.
		// Otherwise the first track crossing a group boundary anchors on a partial backlog.
		if self.replaying() || self.delay.is_zero() {
			self.acquired();
		}
	}

	/// Anchor the acquired generation's clock on its freshest frame (its first, replaying or
	/// without a delay), and queue what it held, dropping what that made due before it was
	/// read: what a joiner is handed of its group that is older than the delay.
	fn acquired(&mut self) {
		let Some(acquire) = self.acquire.take() else {
			return;
		};
		let acquiring = !self.replaying() && !self.delay.is_zero();
		let (key, fresh) = match acquiring {
			true => acquire.fresh(),
			false => {
				let (key, frame) = acquire.frames.first().expect("an acquisition holds a frame");
				(key, frame)
			}
		};
		// Opened on a late frame, but the frame it would anchor on makes the clock, as the
		// backlog a stall released does once it catches up; or the lag did not hold as a
		// pause's does. Its frames go back on the clock, and those it made late drop there. So
		// do they, though the export then fails, once the lag held as a pause's does where a
		// re-acquisition cannot fix it: a track it does not hold was heard meanwhile without
		// lagging the step, so the source kept sending and only the tracks it holds fell
		// behind; or the clock has not steered since it was re-acquired for the last lag. A lag
		// that grows through a hold on a track whose last hold it grew through too, the track not
		// having caught up between them, fails too once that growth has gone on for
		// [`growth`]: the source falls further behind without end, and each hold would drop it
		// all.
		if let (Opened::Lag(_), Some(clock)) = (&acquire.opened, self.clock) {
			let fresh_on_time = (self.deadline(&clock, fresh.decode).max(fresh.deadline_floor))
				.is_some_and(|deadline| deadline >= fresh.arrived);
			let kept_sending = self.tracks.iter().any(|(key, track)| {
				!acquire.tracks.contains_key(key)
					&& !self.steer.suspect.contains_key(key)
					&& track.generation == clock.generation
					&& track.arrived >= acquire.since
			});
			let verdict = match fresh_on_time {
				true => Verdict::Stall,
				false => acquire.judge(self.step(), kio::clock::now(), &self.tracks, self.max_bytes),
			};
			if verdict != Verdict::Pause || kept_sending || clock.resynced {
				let grew = verdict == Verdict::Growth;
				let floor = growth(self.delay);
				// Only across a group boundary on the track: within a group, a path's lag grows until
				// the group has a successor its relay can expire it for.
				let sustained = grew
					&& (acquire.tracks.keys()).any(|key| {
						(self.steer.suspect.get(key).and_then(|suspect| suspect.growing)).is_some_and(|began| {
							kio::clock::now().saturating_duration_since(began) >= floor
								&& self.opened.get(key).is_some_and(|opened| *opened > began)
						})
					});
				if verdict == Verdict::Pause || sustained {
					self.failed = Some(Error::Lag);
				}
				self.settle(acquire, clock, grew);
				return;
			}
		}
		// Otherwise the lag outlasted the delay: a pause in the source, which the new clock
		// follows.
		let mut clock = Clock {
			generation: acquire.generation,
			anchor: match acquiring {
				true => fresh.read.saturating_add(self.unheard_lag(&acquire, key)),
				false => fresh.arrived,
			},
			base: fresh.decode,
			drift: self
				.clock
				.filter(|_| !self.recording())
				.map_or(0.0, |clock| clock.drift),
			resynced: matches!(acquire.opened, Opened::Lag(_)),
		};
		// Never ahead of a deadline already given out.
		let kept = acquire
			.frames
			.iter()
			.filter_map(|(_, frame)| match self.judge(&clock, frame, acquiring) {
				(deadline, false) => deadline,
				(_, true) => None,
			})
			.min();
		if let (Some(horizon), Some(kept)) = (self.horizon, kept)
			&& kept < horizon
		{
			clock.anchor = clock.anchor.saturating_add(horizon - kept);
		}
		// Admission needs each track's lead before the first steering window completes.
		for (key, frame) in acquire.freshest() {
			if let Some(deadline) = self.deadline(&clock, frame.decode) {
				let lead = since(frame.read, deadline) as f64 / 1e9 - self.delay.as_secs_f64();
				self.leads.entry(key.clone()).or_insert_with(|| Leads::new(lead));
			}
		}
		// A moved timeline starts afresh, and a skip heard while acquiring it is on it, so is heard as
		// its frames are queued. A pause leaves the timeline where it was, so it renews no
		// re-acquire behind a feed.
		if matches!(acquire.opened, Opened::Move) {
			self.fed = Fed::default();
			for track in self.tracks.values_mut() {
				track.late = None;
			}
		}
		self.replace(clock);
		if self.recording() && self.previous.is_some() {
			// Sparse data may have no marker of its own. Its lookahead goes
			// with the media at that decode time, across as many breaks as needed.
			let mut tracks = std::mem::take(&mut self.tracks);
			for (key, track) in &mut tracks {
				if !self.sparse(key) {
					continue;
				}
				for (generation, decode, deadline, ..) in &mut track.queue {
					if self.crosses(*decode) {
						// Keep a leading cue ahead of the first new picture in
						// decode order, but no earlier than the previous tail.
						let Some(at) = self.deadline(&clock, *decode).max(self.horizon) else {
							self.failed = Some(Error::Lag);
							continue;
						};
						*generation = clock.generation;
						*deadline = at;
						track.generation = clock.generation;
					}
				}
			}
			self.tracks = tracks;
			self.rescan();
		}
		self.steer = Steer::default();
		for (key, frame) in acquire.frames {
			let (deadline, stale) = self.judge(&clock, &frame, acquiring);
			self.queue(key, frame, clock.generation, deadline, stale);
		}
	}

	/// Queue what a late frame's acquisition held back on the `clock` it was opened on, dropping
	/// what is late there. A track whose last frame held still lags the step stays suspected
	/// from its frame before it, so its next frames are judged against that again and kept out
	/// of the fit, rather than taken as the track's new phase, and keeps when its unbroken run
	/// of growing holds began, or ends it when this hold did not grow.
	fn settle(&mut self, acquire: Acquire<K, T>, clock: Clock, grew: bool) {
		let Opened::Lag(from) = acquire.opened else {
			unreachable!("only a late frame's acquisition settles back on its clock");
		};
		let step = self.step().as_secs_f64();
		let dropped = self.dropped;
		let mut lagging: BTreeMap<K, (f64, f64)> = BTreeMap::new();
		for (key, frame) in acquire.frames {
			if let Some(before) = from.get(&key) {
				let lag = since(before.arrived, frame.arrived) - (frame.decode.as_nanos() - before.decode.as_nanos());
				lagging.insert(key.clone(), (lag as f64 / 1e9, frame.decode.as_nanos() as f64 / 1e9));
			}
			let deadline = self.deadline(&clock, frame.decode).max(frame.deadline_floor);
			self.queue(key, frame, clock.generation, deadline, false);
		}
		if self.dropped > dropped {
			tracing::warn!(
				lagged = self.dropped - dropped,
				dropped = self.dropped,
				"frames a lag held missed their deadline; dropped"
			);
		}
		for (key, (lag, latest)) in lagging {
			if lag <= step {
				self.steer.suspect.remove(&key);
				continue;
			}
			let before = from[&key];
			let suspect = self.steer.suspect.entry(key).or_insert(Suspect {
				arrived: before.arrived,
				decode: before.decode,
				since: latest,
				latest,
				lag,
				growing: None,
			});
			suspect.latest = latest;
			suspect.lag = lag;
			suspect.growing = grew.then(|| suspect.growing.unwrap_or(acquire.since));
		}
	}

	/// A held frame's deadline on `clock`, and whether it was due before it was read, when
	/// `acquiring`.
	fn judge(&self, clock: &Clock, frame: &Arrival<T>, acquiring: bool) -> (Option<Instant>, bool) {
		let deadline = self.deadline(clock, frame.decode).max(frame.deadline_floor);
		(
			deadline,
			acquiring && deadline.is_none_or(|deadline| deadline < frame.read),
		)
	}

	/// Pause the recording for a fetch or reader stall. Move the whole generation together,
	/// including frames already waiting on other tracks, so the next interval is still 1x.
	fn pause(&mut self, generation: u64, by: Duration) {
		for clock in self
			.clock
			.iter_mut()
			.chain(self.previous.iter_mut().map(|p| &mut p.clock))
		{
			if clock.generation == generation {
				clock.anchor = clock.anchor.saturating_add(by);
			}
		}
		for (key, track) in &mut self.tracks {
			for (queued, _, at, ..) in &mut track.queue {
				if *queued == generation {
					*at = at.saturating_add(by);
					if self.expect.is_empty() || self.expect.contains(key) {
						self.horizon = self.horizon.max(Some(*at));
					}
				}
			}
		}
		self.rescan();
	}

	/// Queue a frame on `generation` due at `deadline`, unless it is `stale` or cannot make it.
	///
	/// Until a frame of the track has gone out, a frame dropped here takes everything the track
	/// holds with it, so its output starts at its next sync frame rather than ahead of a hole.
	fn queue(&mut self, key: K, arrival: Arrival<T>, generation: u64, deadline: Option<Instant>, stale: bool) -> Push {
		let now = arrival.arrived.max(arrival.read);
		let sparse = self.sparse(&key);
		let deadline = if self.playback == Playback::Recording
			&& !self.delay.is_zero()
			&& let Some(due) = deadline
			&& now > due
		{
			// Resume at the first overdue frame, even when the one that
			// unblocked playback decodes later than the head of another track.
			let first = self
				.tracks
				.values()
				.flat_map(|track| &track.queue)
				.filter(|(queued, ..)| *queued == generation)
				.map(|(_, _, at, ..)| *at)
				.fold(due, Instant::min);
			let by = now - first;
			self.pause(generation, by);
			Some(due.saturating_add(by))
		} else {
			deadline
		};
		// A track still finishing the previous timeline may extend it. Move the
		// restart with it, without comparing timestamps across that break.
		if self.recording()
			&& !sparse
			&& !self.delay.is_zero()
			&& let (Some(clock), Some(due)) = (self.clock, deadline)
			&& generation != clock.generation
			&& let Some(first) = self.opened()
			&& due > first
		{
			self.pause(clock.generation, due - first);
		}
		if let Some(deadline) = deadline.filter(|_| !stale && !self.delay.is_zero()) {
			self.spare(arrival.read, since(arrival.arrived, deadline) as f64 / 1e9);
		}
		let current = self.clock.is_some_and(|clock| clock.generation == generation);
		let mut opening = (self.previous.as_mut()).map(|previous| (&mut previous.queued, key.clone()));
		let track = self.tracks.entry(key).or_insert_with(|| Track {
			queue: VecDeque::new(),
			read_timer: None,
			bytes: 0,
			restart: arrival.restart,
			decode: arrival.decode,
			arrived: arrival.arrived,
			generation,
			admit: Admit::Flowing,
			started: false,
			lost: false,
			late: None,
			starved: None,
		});
		track.restart = arrival.restart;
		track.decode = arrival.decode;
		track.arrived = arrival.arrived;
		track.generation = generation;
		// A skip renews a fast feed's exemption only on the timeline it is on: queued on an earlier
		// generation, it may be an old timeline's, whose decode times mean nothing on this one.
		if arrival.delivered.gap && current {
			self.fed.gap = Some(arrival.decode.as_nanos() as f64 / 1e9);
		}
		let missed = !self.delay.is_zero() && deadline.is_none_or(|deadline| deadline < arrival.arrived);
		track.late = missed.then(|| track.late.unwrap_or(arrival.read));
		let lagged = (track.late)
			.is_some_and(|began| arrival.read.saturating_duration_since(began) >= Duration::from_secs_f64(RATE_WINDOW));
		let push = match deadline {
			_ if stale => {
				track.admit = Admit::Waiting;
				Push::Waiting
			}
			_ if track.admit == Admit::Waiting && !arrival.sync => Push::Waiting,
			_ if track.admit == Admit::Resumed && arrival.leading => Push::Waiting,
			Some(deadline)
				if (arrival.arrived <= deadline && self.shed.is_none_or(|shed| deadline >= shed))
					|| self.delay.is_zero() =>
			{
				// A frame past the checks above while waiting is a sync frame.
				if arrival.sync {
					track.admit = match track.admit {
						Admit::Waiting => Admit::Resumed,
						Admit::Flowing | Admit::Resumed => Admit::Flowing,
					};
				}
				let cost = arrival.cost();
				track.bytes += cost;
				track.queue.push_back((
					generation,
					arrival.decode,
					deadline,
					arrival.item,
					cost,
					Place {
						sync: arrival.sync,
						leading: arrival.leading,
						after_loss: std::mem::take(&mut track.lost),
					},
				));
				if !sparse {
					self.horizon = self.horizon.max(Some(deadline));
				}
				if let Some((queued, key)) = opening.take_if(|_| current) {
					queued.insert(key, deadline);
				}
				Push::Queued
			}
			// Past the deadline, or so far off the clock that no instant holds it.
			_ => {
				track.admit = Admit::Waiting;
				Push::Late
			}
		};
		match push {
			Push::Queued => {}
			_ if track.started => {
				self.dropped += 1;
				track.lost = true;
				// Missing every deadline for a whole rate window, it lags in a way no clock fixes, even
				// in a group that never ends, as video refreshed without keyframes, whose lag no relay
				// expiry ever bounds.
				if lagged {
					self.failed = Some(Error::Lag);
				}
			}
			// A leading frame of the sync frame the track starts at, which stays queued.
			_ if track.admit != Admit::Waiting => self.trimmed += 1,
			_ => {
				self.trimmed += 1 + track.queue.len() as u64;
				Starved::count(&mut track.starved, arrival.read, arrival.sync);
				track.queue.clear();
				track.bytes = 0;
				if let Some((queued, key)) = opening {
					queued.remove(&key);
				}
			}
		}
		push
	}

	/// Account for a frame read at `read` that arrived `spare` seconds before its deadline.
	fn spare(&mut self, read: Instant, spare: f64) {
		match &mut self.spare {
			Some((start, least)) if read.saturating_duration_since(*start) >= MARGIN => {
				self.margin = Some((*least, spare));
				self.margin_epoch += 1;
				self.spare = None;
			}
			Some((_, least)) => *least = least.min(spare),
			None => self.spare = Some((read, spare)),
		}
	}

	/// Whether a frame of `key` arriving at `arrived` and due at `deadline` is on the clock: not
	/// late, and held no more than [`Self::bound`] allows.
	fn lands(&self, key: &K, deadline: Option<Instant>, arrived: Instant) -> bool {
		deadline.is_some_and(|deadline| arrived <= deadline && deadline <= self.bound(key, arrived))
	}

	/// The latest a frame of `key` arriving at `arrived` may be due and still be on the clock: a
	/// delay past both its arrival and everything already queued, and its track's lead further.
	/// A track sent ahead of the others is held that much longer, so once a stall of its own
	/// leaves only theirs queued, its next frame is not taken for a leap.
	fn bound(&self, key: &K, arrived: Instant) -> Instant {
		let lead = Duration::from_secs_f64(self.lead(key).unwrap_or(0.0).max(0.0));
		arrived
			.max(self.horizon.unwrap_or(arrived))
			.saturating_add(self.delay)
			.saturating_add(lead)
	}

	/// Account for the slack a frame arrived with, and every [`STEER`] of our time step the
	/// clock's drift toward the source's rate plus a pull back to the delay, as far as
	/// [`MAX_SLEW`] allows.
	fn steer(
		&mut self,
		key: &K,
		deadline: Option<Instant>,
		arrival: &Arrival<T>,
		replacing: bool,
	) -> Result<(), Error> {
		let (Some(clock), Some(deadline)) = (self.clock, deadline) else {
			return Ok(());
		};
		let delay = self.delay.as_secs_f64();
		let now = arrival.decode.as_nanos() as f64 / 1e9;
		let elapsed = now - clock.base.as_nanos() as f64 / 1e9;
		// The source's phase at this frame: its slack past the delay, less how far the drift
		// has moved its deadline.
		let slack = since(arrival.read, deadline) as f64 / 1e9;
		let phase = slack - delay - (self.steer.steered + elapsed * clock.drift);
		// A frame lagging a suspected step says nothing of the phase until the step is judged.
		let suspected = self.suspected(key, arrival, now, clock.generation);
		if !self.steer.suspect.contains_key(key) {
			let floor = self.steer.floor.get_or_insert_with(|| Floor {
				tracks: BTreeMap::new(),
				began: arrival.read,
			});
			let best = floor.tracks.entry(key.clone()).or_insert((phase, now));
			if phase > best.0 {
				*best = (phase, now);
			}
		}
		let due = (self.steer.floor.as_ref())
			.is_some_and(|floor| arrival.read.saturating_duration_since(floor.began) >= STEER);
		if !due {
			return Ok(());
		}
		// A floor falling due while a step is suspected would span it, with the phase
		// extrapolated past the floors seen, so it is discarded; a spike in arrival cleared by
		// then does not. One suspected for less than a delay of its track's media may be such a
		// spike still clearing, as the head of a burst a source sends each group in (fMP4 with a
		// fragment per group) lags the burst before it until the rest of the burst catches up, so
		// the floor waits for it: a floor always due on a burst's head would never be fitted.
		if suspected {
			// The resync is behind once a floor falls due on its clock, whether or not it is fitted.
			self.clock = Some(Clock {
				resynced: false,
				..clock
			});
			let young = (self.steer.suspect.values()).all(|suspect| suspect.latest - suspect.since <= delay);
			if !young {
				self.steer.floor = None;
			}
			return Ok(());
		}
		// Re-anchor where this frame decodes, so the new drift starts from there.
		let Some(anchor) = deadline.checked_sub(self.delay) else {
			return Ok(());
		};
		let floor = self.steer.floor.take().expect("a floor");
		let clock = Clock {
			resynced: false,
			..clock
		};
		let (lagging, &(mut phase, mut at)) = floor
			.tracks
			.iter()
			.min_by(|a, b| a.1.0.total_cmp(&b.1.0))
			.expect("a floor holds a track");
		let lagging = lagging.clone();
		// A track not heard this step, as audio that ended before its video, may be sent later
		// than every track heard: its lead places it below the heard track sent least ahead of
		// it. Without that the floor would leap when it stopped, which reads as a source far
		// faster than ours.
		let lead = |key: &K| self.lead(key).unwrap_or(0.0);
		let unheard = self
			.leads
			.keys()
			.filter(|key| !floor.tracks.contains_key(*key))
			.map(lead)
			.reduce(f64::min);
		let (heard, &(heard_phase, heard_at)) = floor
			.tracks
			.iter()
			.min_by(|a, b| lead(a.0).total_cmp(&lead(b.0)))
			.expect("a floor holds a track");
		// Where the floor sits among the leads.
		let mut base = 0.0;
		if let Some(unheard) = unheard
			&& unheard < lead(heard)
		{
			let placed = heard_phase - (lead(heard) - unheard);
			if placed < phase {
				(phase, at) = (placed, heard_at);
			}
			base = unheard + (phase - placed);
		}
		for (key, (track, _)) in &floor.tracks {
			let lead = track - phase + base;
			self.leads
				.entry(key.clone())
				.and_modify(|leads| leads.push(lead))
				.or_insert_with(|| Leads::new(lead));
		}
		self.steer.steered += elapsed * clock.drift;
		let window = |series: &mut VecDeque<(f64, f64)>| {
			while series.front().is_some_and(|&(at, _)| now - at > RATE_WINDOW) {
				series.pop_front();
			}
		};
		sample(&mut self.steer.phase, (at, phase));
		window(&mut self.steer.phase);
		for (key, &(track, decode)) in &floor.tracks {
			sample(self.steer.tracks.entry(key.clone()).or_default(), (decode, track));
		}
		self.steer.tracks.values_mut().for_each(window);
		self.steer.tracks.retain(|_, series| !series.is_empty());
		let Some((rate, at)) = self.steer.measure(floor.tracks.keys(), now) else {
			self.clock = Some(Clock {
				anchor,
				base: arrival.decode,
				..clock
			});
			return Ok(());
		};
		// The phase rises as the source's clock runs fast, so frames arrive ever earlier.
		let slow = -rate;
		// Within the floors seen: past them the envelope is a guess at the rate, not slack any
		// frame had. Once a move in latency stops, the edge it moved along runs on past the
		// floors that hold after it, and would charge the rate for slack no frame lost or gained.
		let (low, high) = self
			.steer
			.phase
			.iter()
			.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &(_, y)| {
				(low.min(y), high.max(y))
			});
		let gap = at.clamp(low, high) + self.steer.steered;
		self.steer.source = Some(rate);
		self.steer.offset = Some(gap);
		// No clock runs this far off ours: what it costs is latency, absorbed as anchoring's is.
		let feed = slow.abs() > CLOCK;
		// The clock pulls the startup gap shut, so it shrinks with the gap and never reopens.
		let startup = self.steer.startup.get_or_insert(gap);
		*startup = match feed {
			true => gap,
			false => startup.clamp(gap.min(0.0), gap.max(0.0)),
		};
		let lost = gap - *startup;

		// Pull the gap shut over [`RESPONSE`], no faster than the slew limit can stop on it.
		let pull = (gap.abs() / RESPONSE).min((2.0 * MAX_SLEW * gap.abs()).sqrt());
		let target = slow - pull.copysign(gap);
		// Tracks interleave a little off decode order, so a step may decode before the last.
		let step = MAX_SLEW * elapsed.max(0.0);
		let drift = (clock.drift + (target - clock.drift).clamp(-step, step)).clamp(-MAX_DRIFT, MAX_DRIFT);
		self.clock = Some(Clock {
			anchor,
			base: arrival.decode,
			drift,
			..clock
		});

		// To a hundredth of a ppm, so a source right at the limit is not out by rounding.
		let out = (slow.abs() * 1e8).round() > (MAX_DRIFT * 1e8).round();
		// How far the frames sit behind (or, for a fast source, ahead of) the delay.
		let behind = -gap * slow.signum();
		// A feed is no clock, so only a clock the output cannot follow is counted.
		if out && !feed {
			self.out_of_tolerance += 1;
		}
		let lags = out && feed && slow > 0.0 && behind > delay;
		let failed = match (out, feed) {
			(false, _) => false,
			// The clock can never catch up, so fail once the rate has cost half the delay.
			(true, false) => lost * slow.signum() < -delay / 2.0,
			// A feed fallen the delay behind again on the clock re-acquired behind it, past a group
			// boundary on the track furthest behind, keeps falling behind: a path's relay would have
			// expired the group that track lagged in, and its next would have reached us sooner.
			// Another track's boundary says nothing of it, as a relay expires each track's groups
			// alone. A replacement still pending fails at once: keeping the program that plays costs
			// no latency.
			(true, true) if slow > 0.0 => {
				let crossed = |behind: &Behind| self.opened.get(&lagging).is_some_and(|opened| *opened > behind.since);
				lags && (replacing || self.fed.behind.as_ref().is_some_and(crossed))
			}
			// One the delay ahead of where it ever lagged runs ahead of its media, unless the
			// upstream skipped some within the rate window: a backlog a relay trimmed drains
			// further ahead than the frames it expired ever reached us.
			(true, true) => {
				let lagged = self.fed.behind.as_ref().map_or(0.0, |behind| behind.lagged);
				behind > delay + lagged && self.fed.gap.is_none_or(|gap| gap < now - RATE_WINDOW)
			}
		};
		if failed {
			return Err(Error::Drift {
				ppm: rate * 1e6,
				limit: MAX_DRIFT * 1e6,
			});
		}
		// Otherwise a lag holds as a pause's does: the clock re-acquires a delay behind this frame,
		// in a generation of its own. Not merely as far again as the rate says, which reads a
		// feed that only began falling behind as slower than it is. Once per timeline, and only
		// once the previous clock retired, as the current generation began going out, so no
		// frame still due on it loses it. A track silent since, as a cue's, keeps no clock.
		let settled = self.acquire.is_none() && self.previous.is_none();
		if lags && self.fed.behind.is_none() && settled {
			let lagged = Clock {
				generation: clock.generation + 1,
				anchor: anchor.saturating_add(Duration::from_secs_f64(behind)).max(arrival.read),
				base: arrival.decode,
				drift,
				resynced: false,
			};
			self.fed.behind = Some(Behind {
				since: arrival.read,
				lagged: since(anchor, lagged.anchor) as f64 / 1e9,
			});
			self.replace(lagged);
			self.steer = Steer::default();
		}
		Ok(())
	}

	/// Whether a suspected step in the source's phase is being judged as a frame decoding at
	/// `now` seconds arrives, which holds the drift fit: a pause in the source that the delay
	/// absorbs moves the phase, not the rate, and fitting the tracks that did not lag alone
	/// would hand the rate to one whose send-ahead wanders. A frame lagging its track's last by
	/// more than [`STEP`] of the delay starts one; the track's frames are then judged against
	/// its last frame before the step, and clear it once they catch up within that, as a
	/// stall's backlog does, or once the track falls silent for a [`STEER`] with no hold holding
	/// it. One that holds for half the [`RATE_WINDOW`], longer than any spell of queueing the
	/// envelope passes over, is the source's new phase, and that track's fit is rebased onto it.
	fn suspected(&mut self, key: &K, arrival: &Arrival<T>, now: f64, generation: u64) -> bool {
		let step = self.delay.as_secs_f64() * STEP;
		let tracks = &self.tracks;
		// A track the hold under way holds is not silent: its frames are held, not queued.
		let held =
			|suspected: &K| (self.acquire.as_ref()).is_some_and(|acquire| acquire.tracks.contains_key(suspected));
		self.steer.suspect.retain(|suspected, _| {
			suspected == key
				|| held(suspected)
				|| tracks
					.get(suspected)
					.is_some_and(|track| arrival.arrived.saturating_duration_since(track.arrived) < STEER)
		});
		let lag = |arrived: Instant, decode: Decode| {
			(since(arrived, arrival.arrived) - (arrival.decode.as_nanos() - decode.as_nanos())) as f64 / 1e9
		};
		match self.steer.suspect.get_mut(key) {
			Some(suspect) => {
				suspect.lag = lag(suspect.arrived, suspect.decode);
				suspect.latest = now;
				if suspect.lag <= step {
					self.steer.suspect.remove(key);
				}
			}
			None => {
				// A frame after a restart or a generation's start lags nothing of its own timeline.
				if let Some(track) = self.tracks.get(key)
					&& track.generation == generation
					&& track.restart == arrival.restart
					&& lag(track.arrived, track.decode) > step
				{
					let suspect = Suspect {
						arrived: track.arrived,
						decode: track.decode,
						since: now,
						latest: now,
						lag: lag(track.arrived, track.decode),
						growing: None,
					};
					self.steer.suspect.insert(key.clone(), suspect);
				}
			}
		}
		self.steer.rebase();
		!self.steer.suspect.is_empty()
	}

	/// When a frame of `generation` decoding at `decode` goes out: on the current clock, or on the
	/// previous one while that generation's tail is still going out.
	pub fn at(&self, generation: u64, decode: Decode) -> Option<Instant> {
		let clock = [self.clock, self.previous.as_ref().map(|previous| previous.clock)]
			.into_iter()
			.flatten()
			.find(|clock| clock.generation == generation)?;
		self.deadline(&clock, decode)
	}

	/// Project a deadline without admitting the frame or steering the clock. None while a
	/// clock is chosen; a hold a late frame opened keeps the clock it holds.
	pub(crate) fn projected(&self, key: &K, restart: u64, decode: Decode) -> Option<Instant> {
		let track = self.tracks.get(key)?;
		if self.choosing() || track.restart != restart {
			return None;
		}
		self.at(track.generation, decode)
	}

	/// When a frame decoding at `decode` goes out on `clock`, if any instant holds it.
	fn deadline(&self, clock: &Clock, decode: Decode) -> Option<Instant> {
		// Signed, since a frame can decode before the one that anchored the clock.
		let since = decode.as_nanos() - clock.base.as_nanos();
		// Nothing is due at any instant in a merge, whose media may start before any we can name.
		if self.merges() {
			return Some(clock.anchor);
		}
		offset(
			clock.anchor,
			since + (since as f64 * clock.drift) as i128 + self.delay.as_nanos() as i128,
		)
	}

	/// The deadline and track of the frame that goes out next: generation by generation, then
	/// in decode order, ties by track. Not in deadline order: two frames of one decode time
	/// queued either side of a steering step can be due nanoseconds apart, which would make
	/// the order depend on when each was read rather than on the media.
	fn front_available(&self, held: Option<&BTreeMap<K, Ready<K, T>>>) -> Option<(Instant, &K)> {
		self.tracks
			.iter()
			.filter(|(key, _)| held.is_none_or(|held| !held.contains_key(*key)))
			.filter(|(key, track)| !self.front_held(key, track))
			.filter_map(|(key, track)| {
				let (generation, decode, deadline, ..) = track.queue.front()?;
				Some(((*generation, decode.as_nanos(), key), *deadline))
			})
			.min_by(|a, b| a.0.cmp(&b.0))
			.map(|((_, _, key), deadline)| (deadline, key))
	}

	/// When the acquisition under way ends, unless a track starts a new group first.
	fn acquired_by(&self) -> Option<Instant> {
		self.acquire.as_ref().map(|acquire| {
			if acquire.grouped && !matches!(acquire.opened, Opened::Lag(_)) && self.heard(acquire) {
				acquire.since
			} else {
				self.ends(acquire)
			}
		})
	}

	/// Whether every track it expects has delivered a frame to `acquire`, or, once a clock has
	/// run, has a lead from it that says how much later than the others it is sent.
	fn heard(&self, acquire: &Acquire<K, T>) -> bool {
		let known = |key: &K| self.clock.is_some() && self.leads.contains_key(key);
		let awaited = self.awaited.iter().flat_map(|awaited| &awaited.keys);
		self.expect
			.iter()
			.chain(awaited)
			.all(|key| acquire.tracks.contains_key(key) || known(key))
	}

	/// How much later than `fresh`'s track the latest-sent expected track that `acquire` has
	/// not heard from is sent, by the leads the previous generation measured: anchoring that
	/// much later keeps that track at the delay when it reaches the new generation.
	fn unheard_lag(&self, acquire: &Acquire<K, T>, fresh: &K) -> Duration {
		let Some(lead) = self.lead(fresh) else {
			return Duration::ZERO;
		};
		let lag = self
			.expect
			.iter()
			.filter(|key| !acquire.tracks.contains_key(key))
			.filter_map(|key| self.lead(key))
			.map(|other| lead - other)
			.fold(0.0, f64::max);
		Duration::from_secs_f64(lag)
	}

	/// How much more slack a track has than the track sent latest, in seconds: the median of
	/// its last [`LEADS`], so a spell of queueing does not move it.
	fn lead(&self, key: &K) -> Option<f64> {
		Some(self.leads.get(key)?.median)
	}

	/// When `acquire` ends: a track not yet heard from may be the one sent latest, so until
	/// every expected track has delivered it waits, two delays at most, or the longer of those
	/// and the awaited span while a track whose clock holds its first frame is unheard
	/// ([`Self::await_held`]).
	///
	/// One opened on a late frame waits for the backlog a stall would release behind it, whose
	/// fresher frames land back on the clock: it ends as the first frame it holds that is on
	/// time there falls due, so none is held past its deadline, and a delay after it began at
	/// the latest, which a pause in the source outlasts. Ending as a held frame fell due on the
	/// freshest frame's clock would judge a backlog read in pieces on its stalest part.
	fn ends(&self, acquire: &Acquire<K, T>) -> Instant {
		if let (Opened::Lag(_), Some(clock)) = (&acquire.opened, self.clock) {
			return (acquire.frames.iter())
				.filter_map(|(_, frame)| {
					(self.deadline(&clock, frame.decode).max(frame.deadline_floor)).filter(|due| *due >= frame.arrived)
				})
				.chain([acquire.since.saturating_add(self.delay)])
				.min()
				.expect("an end");
		}
		if self.heard(acquire) {
			return acquire.end(self.delay);
		}
		let unheard = |key: &K| !acquire.tracks.contains_key(key);
		let wait = match &self.awaited {
			Some(awaited) if awaited.keys.iter().any(unheard) => awaited.span.max(2 * self.delay),
			_ => 2 * self.delay,
		};
		acquire.since.saturating_add(wait)
	}

	/// The next frame whose deadline has come, in [`Self::front`] order. With none due, fails
	/// once an acquisition's judgement proves a lag [`Self::push`] would fail on, since the
	/// source may push nothing more.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Ready<K, T>, Error>> {
		if let Poll::Ready(ready) = self.poll_available(waiter, None) {
			return Poll::Ready(Ok(ready));
		}
		self.failed.take().map_or(Poll::Pending, |err| Poll::Ready(Err(err)))
	}

	fn poll_available(&mut self, waiter: &kio::Waiter, held: Option<&BTreeMap<K, Ready<K, T>>>) -> Poll<Ready<K, T>> {
		loop {
			let now = kio::clock::now();
			let acquired = self.acquired_by();
			if acquired.is_some_and(|end| now >= end) {
				self.acquired();
				continue;
			}
			let front = self
				.front_available(held)
				.map(|(deadline, key)| (deadline, key.clone()));
			if self.merge_held() {
				return Poll::Pending;
			}
			if let Some((deadline, key)) = &front
				&& (self.delay.is_zero() || now >= *deadline)
			{
				let track = self.tracks.get_mut(key).expect("the front's track");
				let (generation, decode, deadline, item, bytes, place) =
					track.queue.pop_front().expect("the front frame");
				track.bytes -= bytes;
				let first = !std::mem::replace(&mut track.started, true);
				self.released = self.released.max(Some(deadline));
				// A previous-generation frame queued now would go out after this one.
				if self.clock.is_some_and(|clock| clock.generation == generation) {
					self.previous = None;
				}
				return Poll::Ready(Ready {
					track: key.clone(),
					generation,
					item,
					decode,
					deadline,
					first,
					bytes,
					place,
				});
			}
			let Some(wake) = front.map(|(deadline, _)| deadline).into_iter().chain(acquired).min() else {
				self.timer = None;
				return Poll::Pending;
			};
			let timer = self
				.timer
				.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(wake)));
			if timer.deadline() != wake {
				timer.as_mut().reset(wake);
			}
			if waiter.poll_future(timer.as_mut()).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// Count a frame the caller dropped after [`Self::poll_next`] released it. The first of its
	/// track is trimmed and leaves the track not started; a later one is a loss.
	pub fn discard(&mut self, ready: &Ready<K, T>) {
		if !ready.first {
			self.dropped += 1;
			return;
		}
		self.trimmed += 1;
		if let Some(track) = self.tracks.get_mut(&ready.track) {
			track.started = false;
		}
	}

	/// Count a frame of `key` the caller dropped before queuing it: a loss once the track
	/// started or when the caller queued frames `ahead` of it, else trimmed.
	pub fn lose<Q: Ord + ?Sized>(&mut self, key: &Q, ahead: bool)
	where
		K: Borrow<Q>,
	{
		match ahead || self.tracks.get(key).is_some_and(|track| track.started) {
			true => self.dropped += 1,
			false => self.trimmed += 1,
		}
	}

	/// Drop every frame due before `before`, which an output that fell that far behind can no
	/// longer send in time, and any read later that is. A track that loses a frame resumes at its
	/// next sync frame, queued or still to come, as if the frames had dropped as late.
	pub fn shed(&mut self, before: Instant) {
		self.shed = self.shed.max(Some(before));
		for track in self.tracks.values_mut() {
			let mut lost = 0;
			let mut admit = Admit::Flowing;
			let bytes = &mut track.bytes;
			track.queue.retain(|(_, _, deadline, _, cost, place)| {
				let keep = match admit {
					_ if *deadline < before => {
						admit = Admit::Waiting;
						false
					}
					Admit::Waiting if !place.sync => false,
					Admit::Resumed if place.leading => false,
					_ => {
						if place.sync {
							admit = match admit {
								Admit::Waiting => Admit::Resumed,
								Admit::Flowing | Admit::Resumed => Admit::Flowing,
							};
						}
						true
					}
				};
				if !keep {
					lost += 1;
					*bytes -= *cost;
				}
				keep
			});
			if lost == 0 {
				continue;
			}
			match track.started {
				true => self.dropped += lost,
				false => {
					self.trimmed += lost;
					Starved::count(&mut track.starved, kio::clock::now(), false);
				}
			}
			track.admit = admit;
		}
		self.rescan();
	}

	/// Whether every frame of `key` dropped for its deadline so far, with none waiting to go out.
	pub fn starved<Q: Ord + ?Sized>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
	{
		let starved = |track: &Track<T>| !track.started && track.starved.is_some();
		self.tracks.get(key).is_some_and(starved) && !self.holds(key)
	}

	/// The first track to write nothing for good: every start it was given missed its deadline for
	/// longer than a join or a stall explains ([`Starved::sustained`]), or it ended and nothing
	/// continued it within [`growth`]. `ended` says whether a track ended, or `None` for one that
	/// may stay empty.
	pub fn poll_starved(&mut self, waiter: &kio::Waiter, ended: impl Fn(&K) -> Option<bool>) -> Poll<K> {
		loop {
			let now = kio::clock::now();
			let mut wake: Option<Instant> = None;
			for (key, track) in &self.tracks {
				let Some(starved) = track.starved.filter(|_| self.starved(key)) else {
					continue;
				};
				let Some(ended) = ended(key) else {
					continue;
				};
				let end = starved.last.saturating_add(growth(self.delay));
				if starved.sustained(self.delay) || (ended && now >= end) {
					return Poll::Ready(key.clone());
				}
				if ended {
					wake = Some(wake.map_or(end, |wake| wake.min(end)));
				}
			}
			let Some(wake) = wake else {
				self.starve_timer = None;
				return Poll::Pending;
			};
			let timer = self
				.starve_timer
				.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(wake)));
			if timer.deadline() != wake {
				timer.as_mut().reset(wake);
			}
			if waiter.poll_future(timer.as_mut()).is_pending() {
				return Poll::Pending;
			}
		}
	}

	/// The frame `key` releases next, if it has one queued.
	pub fn peek<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&T>
	where
		K: Borrow<Q>,
	{
		let (_, _, _, item, ..) = self.tracks.get(key)?.queue.front()?;
		Some(item)
	}

	/// Every frame of `key` held, in arrival order: those queued, then those a clock is still
	/// being acquired for.
	pub fn held<'a, Q: Ord + ?Sized>(&'a self, key: &'a Q) -> impl Iterator<Item = &'a T>
	where
		K: Borrow<Q>,
	{
		let queued = self.tracks.get(key).into_iter().flat_map(|track| &track.queue);
		let acquiring = self.acquire.iter().flat_map(|acquire| &acquire.frames);
		queued.map(|(_, _, _, item, ..)| item).chain(
			acquiring
				.filter(move |(held, _)| held.borrow() == key)
				.map(|(_, arrival)| &arrival.item),
		)
	}

	/// Whether the next frame queued of `key` follows one this buffer dropped after the track
	/// started, such as what a lag's hold made late.
	pub fn follows_loss<Q: Ord + ?Sized>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
	{
		(self.tracks.get(key))
			.and_then(|track| track.queue.front())
			.is_some_and(|(.., place)| place.after_loss)
	}

	/// Whether `key` has a frame waiting, queued or held for a clock still being acquired.
	pub fn holds<Q: Ord + ?Sized>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
	{
		self.peek(key).is_some()
			|| self
				.acquire
				.as_ref()
				.is_some_and(|acquire| acquire.tracks.contains_key(key))
	}

	/// Forget `key`, which holds nothing and will push nothing more, so what it kept to stay in
	/// step goes with it.
	pub fn forget<Q: Ord + ?Sized>(&mut self, key: &Q)
	where
		K: Borrow<Q>,
	{
		debug_assert!(!self.holds(key), "forgot a track that holds frames");
		self.tracks.remove(key);
		self.expect.remove(key);
		self.opened.remove(key);
		self.leads.remove(key);
		self.steer.tracks.remove(key);
		self.steer.suspect.remove(key);
		self.steer.shifted.remove(key);
		self.steer.absorbed.remove(key);
	}

	/// When the frame that goes out next is due, if one is queued.
	pub fn front_deadline(&self) -> Option<Instant> {
		self.front_available(None).map(|(deadline, _)| deadline)
	}

	/// When the next queued frame is due, or the acquisition under way ends.
	#[cfg(test)]
	pub fn next_deadline(&self) -> Option<Instant> {
		self.next_available_deadline(None)
	}

	#[cfg(test)]
	fn next_available_deadline(&self, held: Option<&BTreeMap<K, Ready<K, T>>>) -> Option<Instant> {
		self.front_available(held)
			.map(|(deadline, _)| deadline)
			.into_iter()
			.chain(self.acquired_by())
			.min()
	}

	/// Whether `key` has output due, holds its byte budget, or its newest queued frame is
	/// beyond the delay and its measured lead, so reading more would move future backlog out of
	/// the source. Frames held for a clock still being acquired count against the budget too:
	/// there is no clock yet to judge them by time.
	pub fn full<Q: Ord + ?Sized>(&mut self, key: &Q, waiter: &kio::Waiter) -> bool
	where
		K: Borrow<Q>,
	{
		let acquiring = self
			.acquire
			.as_ref()
			.and_then(|acquire| acquire.tracks.get(key))
			.map_or(0, |held| held.bytes);
		if acquiring >= self.max_bytes {
			return true;
		}
		let Some((stored, track)) = self.tracks.get_key_value(key) else {
			return false;
		};
		let Some((_, _, first, ..)) = track.queue.front() else {
			return false;
		};
		// Nothing of it is due while the hold keeps its front back, so it reads ahead within its
		// budget until the hold's span releases that front.
		if self.front_held(stored, track) {
			return acquiring + track.bytes >= self.max_bytes;
		}
		// So does a track whose merge is held, for the track it waits on.
		if self.merge == Merge::Held {
			return track.bytes >= self.max_bytes;
		}
		let now = kio::clock::now();
		if self.delay.is_zero() || *first <= now || acquiring + track.bytes >= self.max_bytes {
			return true;
		}
		let lead = Duration::from_secs_f64(self.lead(stored).unwrap_or(0.0).max(0.0));
		let (_, _, last, ..) = track.queue.back().expect("the first frame is queued");
		let reopen = last.checked_sub(self.delay + lead).unwrap_or(now);
		let track = self.tracks.get_mut(key).expect("the queued track");
		if reopen <= now {
			track.read_timer = None;
			return false;
		}
		let timer = track
			.read_timer
			.get_or_insert_with(|| Box::pin(kio::clock::sleep_until(reopen)));
		if timer.deadline() != reopen {
			timer.as_mut().reset(reopen);
		}
		waiter.poll_future(timer.as_mut()).is_pending()
	}

	/// How many frames are waiting.
	#[cfg(test)]
	pub fn len(&self) -> usize {
		let held = self.acquire.as_ref().map_or(0, |acquire| acquire.frames.len());
		held + self.tracks.values().map(|track| track.queue.len()).sum::<usize>()
	}

	/// Whether no frame is waiting.
	pub fn is_empty(&self) -> bool {
		self.acquire.is_none() && self.tracks.values().all(|track| track.queue.is_empty())
	}

	/// How many frames were dropped after their track's first went out: late, due before a new
	/// generation's acquisition ended, or lost with one of those, waiting for a sync frame after
	/// it or leading the sync frame the track resumed at.
	pub fn dropped(&self) -> u64 {
		self.dropped
	}

	/// How many frames were dropped before their track's first went out, so it starts on a sync
	/// frame: what a joiner is handed older than the delay, and what it held with them.
	pub fn trimmed(&self) -> u64 {
		self.trimmed
	}

	/// The source's clock rate off ours, as last measured, as a fraction: positive runs fast.
	pub fn drift(&self) -> Option<f64> {
		self.steer.source
	}

	/// Whether the clock heard of an upstream gap ([`Delivered::gap`]) on its timeline.
	#[cfg(test)]
	pub fn gapped(&self) -> bool {
		self.fed.gap.is_some()
	}

	/// How many times the source's clock was measured further off ours than the clock may
	/// follow.
	pub fn out_of_tolerance(&self) -> u64 {
		self.out_of_tolerance
	}

	/// The least time any frame arrived before its deadline in the last whole second of ours,
	/// in seconds: negative for a frame that missed it. `None` until a second has passed with
	/// a delay.
	pub fn margin(&self) -> Option<f64> {
		self.margin.map(|(least, closing)| least.min(closing))
	}

	/// Number of completed margin windows, independent of the reported value.
	pub fn margin_epoch(&self) -> u64 {
		self.margin_epoch
	}

	/// The least time to spare that lasted, in seconds: the greater of the least over the last
	/// whole second and the least since, the frame that closed it counted with the frames after
	/// it, so frames late for a moment within either stretch, such as the burst that ends one
	/// spell of queueing, do not count. Until a frame follows the one that closed the second,
	/// the least over the second alone, so one frame never outweighs a second's shortfall.
	/// `None` until a second has passed, as [`Self::margin`].
	pub fn lasting_margin(&self) -> Option<f64> {
		let (least, closing) = self.margin?;
		Some(match self.spare {
			Some((_, spare)) => least.max(closing.min(spare)),
			None => least,
		})
	}

	/// The least time a frame arrived before its deadline, in seconds: [`Self::margin`], or before
	/// a second has passed, so far. `None` until a frame has a deadline, so while the clock is
	/// still acquired, which anchors it on whatever the frames hold by then.
	pub fn spare_seen(&self) -> Option<f64> {
		self.margin().or(self.spare.map(|(_, spare)| spare))
	}

	/// How far the clock sits off the source's plus the delay, in seconds, as last measured:
	/// positive holds the track sent latest longer than the delay, negative shorter. The
	/// clock pulls it shut over [`RESPONSE`]. `None` until the clock has measured the source's
	/// rate, as [`Self::drift`].
	pub fn offset(&self) -> Option<f64> {
		self.steer.offset
	}
}

/// `nanos` after `at`, or before it if negative, if an instant holds it.
fn offset(at: Instant, nanos: i128) -> Option<Instant> {
	let span = Duration::from_nanos(u64::try_from(nanos.unsigned_abs()).ok()?);
	match nanos >= 0 {
		true => at.checked_add(span),
		false => at.checked_sub(span),
	}
}

/// How long after `from` the instant `to` is, in nanoseconds, negative if before.
fn since(from: Instant, to: Instant) -> i128 {
	match to >= from {
		true => (to - from).as_nanos() as i128,
		false => -((from - to).as_nanos() as i128),
	}
}

/// Keep the window in decode order for expiry and the hull. A change in which track sets
/// the floor can put its next sample before the previous one.
fn sample(series: &mut VecDeque<(f64, f64)>, point: (f64, f64)) {
	if series.back().is_none_or(|&(x, _)| x <= point.0) {
		series.push_back(point);
	} else {
		let index = series.partition_point(|&(x, _)| x <= point.0);
		series.insert(index, point);
	}
}

/// The upper envelope of the decode-ordered samples: the slope of its edge over their mean
/// time, and where that edge's line is at `now`. A point below the envelope, as queueing
/// leaves the floor, moves neither unless it lasts past the mean.
fn envelope(points: &VecDeque<(f64, f64)>, now: f64) -> Option<(f64, f64)> {
	let mut hull = Vec::with_capacity(points.len());
	for &(x, y) in points {
		if let Some(&(last, height)) = hull.last()
			&& x == last
		{
			if y <= height {
				continue;
			}
			hull.pop();
		}
		while let [.., (x1, y1), (x2, y2)] = hull[..]
			&& (y2 - y1) * (x - x1) <= (y - y1) * (x2 - x1)
		{
			hull.pop();
		}
		hull.push((x, y));
	}
	let mean = points.iter().map(|(x, _)| x).sum::<f64>() / points.len() as f64;
	let ((x1, y1), (x2, y2)) = hull
		.windows(2)
		.map(|edge| (edge[0], edge[1]))
		.find(|((x1, _), (x2, _))| *x1 <= mean && mean <= *x2 && x2 > x1)?;
	let slope = (y2 - y1) / (x2 - x1);
	Some((slope, y1 + slope * (now - x1)))
}

/// How far below the line of `slope` that is at `at` at `now` the median of `points` lies.
fn depth(points: &VecDeque<(f64, f64)>, slope: f64, at: f64, now: f64) -> f64 {
	let mut below: Vec<f64> = points.iter().map(|&(x, y)| at - slope * (now - x) - y).collect();
	below.sort_by(f64::total_cmp);
	below[below.len() / 2]
}

#[cfg(test)]
#[path = "jitter/turnaround.rs"]
mod turnaround;

#[cfg(test)]
#[path = "jitter/backlog.rs"]
mod backlog;

#[cfg(test)]
#[path = "jitter/leads.rs"]
mod leads;

#[cfg(test)]
#[path = "jitter/opened.rs"]
mod opened;

#[cfg(test)]
#[path = "jitter/test.rs"]
mod test;
