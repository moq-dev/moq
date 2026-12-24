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
		resized.active.replay = self.active.replay;
		resized.active.max_bytes = self.active.max_bytes;
		resized
	}

	#[cfg(test)]
	pub fn replay(mut self) -> Self {
		self.active = self.active.replay();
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

	fn committed(&self) -> Option<&Committed<K, T>> {
		match self.handoff.as_deref() {
			Some(Handoff::Committed(committed)) => Some(committed),
			_ => None,
		}
	}

	/// Acquire another publisher without replacing the active publisher's clock.
	pub fn start(&mut self, keys: impl IntoIterator<Item = K>, expect: impl IntoIterator<Item = K>) {
		debug_assert!(self.handoff.is_none());
		let mut engine = Engine::new(self.active.delay);
		engine.replay = self.active.replay;
		engine.max_bytes = self.active.max_bytes;
		engine.expect(expect);
		self.handoff = Some(Box::new(Handoff::Pending(Pending {
			keys: keys.into_iter().collect(),
			engine,
			held: BTreeMap::new(),
		})));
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

	fn reading<Q: Ord + ?Sized>(&self, key: &Q) -> &Engine<K, T>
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
/// track whose decode times are not yet known ([`Engine::hold_behind`]).
///
/// A caller reads a track only while it is not [`Buffer::full`], so a backlog stays in the
/// source and goes out as it falls due, rather than being queued here whole first.
pub(crate) struct Engine<K, T> {
	delay: Duration,
	/// Anchor each clock on the first frame rather than acquire it: a test exporting a
	/// broadcast it wrote whole, every frame of which arrives at once.
	replay: bool,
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
			replay: false,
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
		}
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

	/// Anchor each clock on its first frame instead of acquiring it, for a test that writes a
	/// broadcast whole before exporting it.
	#[cfg(test)]
	pub fn replay(mut self) -> Self {
		self.replay = true;
		self
	}

	/// Hold back each track's reader once it holds `bytes`.
	#[cfg(test)]
	pub fn with_max_bytes(mut self, bytes: usize) -> Self {
		self.max_bytes = bytes;
		self
	}

	/// Whether each clock anchors on its first frame ([`Self::replay`]).
	pub fn replaying(&self) -> bool {
		self.replay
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
			&& !self.delay.is_zero()
			&& !self.lands(&key, deadline, arrival.arrived)
		{
			let generation = track.generation;
			return Ok(self.queue(key, arrival, generation, None, false));
		}
		let shed = deadline.zip(self.shed).is_some_and(|(deadline, shed)| deadline < shed);
		if self.released.is_some() && !self.delay.is_zero() && !shed && arrival.deadline_floor.is_none() {
			self.steer(&key, deadline, &arrival, replacing)?;
		}
		Ok(self.queue(key, arrival, clock.generation, deadline, false))
	}

	/// The previous generation's clock, for a frame of a track the restart that opened the
	/// current one has not reached yet: still on the previous generation, crossing no restart,
	/// on that clock, and due no later than the current generation's first frame, so the
	/// generations still go out in turn.
	fn lagging(&self, key: &K, arrival: &Arrival<T>) -> Option<Clock> {
		let previous = self.previous.as_ref()?.clock;
		let track = self.tracks.get(key)?;
		let deadline = self.deadline(&previous, arrival.decode);
		let lags = track.generation == previous.generation
			&& track.restart == arrival.restart
			&& self.lands(key, deadline, arrival.arrived)
			&& deadline.is_some_and(|deadline| self.opened().is_none_or(|first| deadline <= first));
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
		self.previous = self.clock.replace(clock).map(|clock| Previous {
			clock,
			queued: Earliest::new(),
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
		let (Some(clock), Some(track)) = (self.clock, self.tracks.get(key)) else {
			return false;
		};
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
			&& !self.replay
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
		if self.replay || self.delay.is_zero() {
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
		let acquiring = !self.replay && !self.delay.is_zero();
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
			drift: self.clock.map_or(0.0, |clock| clock.drift),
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

	/// Queue a frame on `generation` due at `deadline`, unless it is `stale` or cannot make it.
	///
	/// Until a frame of the track has gone out, a frame dropped here takes everything the track
	/// holds with it, so its output starts at its next sync frame rather than ahead of a hole.
	fn queue(&mut self, key: K, arrival: Arrival<T>, generation: u64, deadline: Option<Instant>, stale: bool) -> Push {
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
				self.horizon = self.horizon.max(Some(deadline));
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
mod tests {
	use super::*;

	const DELAY: Duration = Duration::from_millis(100);

	#[test]
	fn envelope_keeps_the_upper_floor_when_sample_times_cross() {
		let mut points = VecDeque::new();
		for point in [(0.0, 0.0), (3.0, 3.0), (1.0, 2.0), (1.0, -1.0)] {
			sample(&mut points, point);
		}
		assert_eq!(envelope(&points, 3.0), Some((0.5, 3.0)));
	}

	/// A pending publisher cannot clobber active expected tracks or automatic clock jumps.
	#[kio::test]
	async fn pending_keys_and_active_timeline_jumps_use_independent_clocks() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay();
		buffer.expect([0u16]);
		buffer.push(0, arrival(start, 0, "A0")).unwrap();
		buffer.start([1], [1]);
		buffer.push(1, arrival(start, 10_000, "B1")).unwrap();
		buffer.expect([0, 2]);
		buffer.expect_pending([1, 3], [1, 3]);
		buffer.push(2, arrival(start, 0, "A2")).unwrap();
		buffer.push(3, arrival(start, 10_000, "B3")).unwrap();
		kio::clock::sleep(delay).await;
		assert_eq!(due(&mut buffer), ["A0", "A2"]);
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B ready");
		};
		assert_eq!((first.item, first.generation), ("B1", 0));
		buffer.hold_pending(first);
		assert!(buffer.full(&1, &kio::Waiter::noop()));
		let Poll::Ready(Ok(next)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B3 ready");
		};
		assert_eq!((next.item, next.generation), ("B3", 0));
		buffer
			.push(
				0,
				Arrival {
					restart: 1,
					..arrival(kio::clock::now(), 0, "A restart")
				},
			)
			.unwrap();
		buffer.push(3, arrival(kio::clock::now(), 10_020, "B next")).unwrap();
		kio::clock::sleep(Duration::from_millis(20)).await;
		let Poll::Ready(Ok(next)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B clock kept its deadline");
		};
		assert_eq!((next.item, next.generation), ("B next", 0));
		kio::clock::sleep(delay - Duration::from_millis(20)).await;
		let Poll::Ready(Ok(next)) = buffer.poll_next(&kio::Waiter::noop()) else {
			panic!("A restart ready");
		};
		assert_eq!((next.item, next.generation), ("A restart", 1));
	}

	#[kio::test]
	async fn a_drifting_pending_clock_can_be_discarded_independently() {
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let mut buffer = Buffer::new(Duration::from_millis(500));
		buffer.start([1], [1]);
		for frame in 0..3600 {
			let decode = frame * 500;
			let at = start.saturating_add(Duration::from_micros(decode * 1001));
			clock.advance(at);
			if buffer.push(1, arrival(at, decode, "replacement")).is_err() {
				break;
			}
			while buffer.poll_pending(&kio::Waiter::noop()).is_ready() {}
		}
		assert!(buffer.pending_failed());
		assert!(buffer.poll_pending(&kio::Waiter::noop()).is_pending());
		buffer.cancel();
		assert!(!buffer.pending_failed());
		buffer.push(0, arrival(clock.now(), 0, "active")).unwrap();
		clock.advance(clock.now().saturating_add(Duration::from_millis(500)));
		assert_eq!(due(&mut buffer), ["active"]);
	}

	/// A caller can hold B's first issued item, cancel before adoption, and resume A on its clock.
	#[kio::test]
	async fn cancelling_an_issued_replacement_keeps_the_active_clock() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay();
		buffer.push(0u16, arrival(start, 0, "A0")).unwrap();
		buffer.push(0, arrival(start, 100, "A tail")).unwrap();
		buffer.lose(&0, true);
		buffer.start([1], [1]);
		buffer.push(1, arrival(start, 10_000, "B")).unwrap();
		buffer.lose(&1, true);
		buffer.lose(&1, true);
		kio::clock::sleep(delay).await;
		assert_eq!(due(&mut buffer), ["A0"]);
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B ready");
		};
		buffer.commit(first).unwrap();
		// The commit drops A's tail.
		assert_eq!(buffer.reporting().dropped(), 2);
		kio::clock::sleep(Duration::from_millis(100)).await;
		let Poll::Ready(Ok(held)) = buffer.poll_next(&kio::Waiter::noop()) else {
			panic!("B issued");
		};
		assert_eq!(held.item, "B");
		buffer.cancel();
		assert_eq!(buffer.reporting().dropped(), 2);
		assert_eq!(
			buffer.at(0, ms(200).try_into().unwrap()),
			Some(start.saturating_add(delay).saturating_add(Duration::from_millis(200)))
		);
		buffer.push(0, arrival(kio::clock::now(), 200, "A resumed")).unwrap();
		buffer.start([2], [2]);
		buffer.push(2, arrival(kio::clock::now(), 20_000, "C")).unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert_eq!(due(&mut buffer), ["A resumed"]);
		kio::clock::sleep(Duration::from_millis(400)).await;
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("C ready");
		};
		buffer.commit(first).unwrap();
		let Poll::Ready(Ok(next)) = buffer.poll_next(&kio::Waiter::noop()) else {
			panic!("C retained");
		};
		assert_eq!((next.item, next.generation), ("C", 1));
		buffer.adopted();
		assert_eq!(buffer.reporting().dropped(), 0);
	}

	/// A commit that moves the replacement's deadlines later to keep the output in order moves
	/// what its frames had to spare with them: the margin of a whole second, and before one has
	/// passed, the least so far.
	#[kio::test]
	async fn a_commit_shift_moves_the_spare_with_the_deadlines() {
		for whole in [false, true] {
			let start = kio::clock::now();
			let delay = Duration::from_millis(500);
			let mut buffer = Buffer::new(delay).replay();
			buffer.push(0u16, arrival(start, 0, "A0")).unwrap();
			buffer.push(0, arrival(start, 100, "A1")).unwrap();
			buffer.start([1], [1]);
			buffer.push(1, arrival(start, 10_000, "B")).unwrap();
			kio::clock::sleep(delay + Duration::from_millis(100)).await;
			assert_eq!(due(&mut buffer), ["A0", "A1"]);
			if whole {
				// A second after B's first, the next completes B's window.
				kio::clock::sleep(Duration::from_millis(400)).await;
				buffer.push(1, arrival(kio::clock::now(), 11_000, "B1")).unwrap();
			}
			let engine = buffer.replacement_engine().unwrap();
			assert_eq!(engine.margin().is_some(), whole);
			let before = engine.spare_seen().unwrap();
			assert!((before - 0.5).abs() < 1e-6, "B arrived a delay ahead: {before} s");
			let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
				panic!("B ready");
			};
			// A1 went out 100 ms after B's first deadline, so the commit shifts B 100 ms later.
			buffer.commit(first).unwrap();
			let after = buffer.replacement_engine().unwrap().spare_seen().unwrap();
			assert!(
				(after - 0.6).abs() < 1e-6,
				"whole {whole}: shifted with the deadlines: {after} s"
			);
		}
	}

	/// A cancel after commit resumes the old publisher at its next sync frame, since the frames
	/// after its cut tail may reference it.
	#[kio::test]
	async fn a_cancelled_commit_resumes_the_old_publisher_at_a_sync_frame() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay();
		buffer.push(0u16, arrival(start, 0, "A0")).unwrap();
		buffer.push(0, arrival(start, 100, "A tail")).unwrap();
		buffer.start([1], [1]);
		buffer.push(1, arrival(start, 10_000, "B")).unwrap();
		kio::clock::sleep(delay).await;
		assert_eq!(due(&mut buffer), ["A0"]);
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B ready");
		};
		buffer.commit(first).unwrap();
		buffer.cancel();
		assert_eq!(buffer.reporting().dropped(), 1);
		let delta = Arrival {
			sync: false,
			..arrival(kio::clock::now(), 200, "A delta")
		};
		assert_eq!(buffer.push(0, delta).unwrap(), Push::Waiting);
		assert_eq!(buffer.reporting().dropped(), 2);
		let key = arrival(kio::clock::now(), 300, "A key");
		assert_eq!(buffer.push(0, key).unwrap(), Push::Queued);
		kio::clock::sleep(delay).await;
		assert_eq!(due(&mut buffer), ["A key"]);
	}

	/// A restart the old publisher is still acquiring at commit is dropped with the old tail.
	#[kio::test]
	async fn a_commit_drops_the_old_publishers_acquiring_restart() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay);
		buffer.push(0u16, arrival(start, 0, "A0")).unwrap();
		kio::clock::sleep(delay).await;
		assert_eq!(released(&mut buffer), [("A0", 0)]);
		buffer.start([1], [1]);
		buffer.push(1, arrival(kio::clock::now(), 10_000, "B")).unwrap();
		kio::clock::sleep(Duration::from_millis(10)).await;
		buffer
			.push(0, after(1, arrival(kio::clock::now(), 5_000, "A restart")))
			.unwrap();
		kio::clock::sleep(delay - Duration::from_millis(10)).await;
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B ready");
		};
		// A's acquisition has 10 ms left to run, so only the commit can settle it.
		buffer.commit(first).unwrap();
		assert_eq!(released(&mut buffer), [("B", 2)]);
		assert_eq!(buffer.reporting().dropped(), 1);
	}

	/// A replacement shifted behind what already went out fails past the clock's range.
	#[kio::test]
	async fn a_handoff_past_the_clock_range_returns_overflow() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		// A's clock runs a millisecond behind B's, so B shifts behind A's last frame out.
		buffer
			.push(0u16, arrival(start.saturating_add(Duration::from_millis(1)), 0, "A"))
			.unwrap();
		buffer.start([1], [1]);
		buffer.push(1, arrival(start, 0, "B first")).unwrap();
		let last = Instant::ZERO.checked_add(Duration::from_nanos(u64::MAX)).unwrap();
		let decode = Decode::from_nanos((last - start - DELAY).as_nanos() as i128);
		buffer
			.push(
				1,
				Arrival {
					decode,
					..arrival(start, 0, "B last")
				},
			)
			.unwrap();
		kio::clock::sleep(DELAY + Duration::from_millis(1)).await;
		assert_eq!(due(&mut buffer), ["A"]);
		let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) else {
			panic!("B ready");
		};
		assert_eq!(buffer.commit(first), Err(moq_net::TimeOverflow));
	}

	/// Each switch goes out at the delay its replacement's clock acquired, not after the old
	/// program's tail, so latency does not build up switch after switch, and every frame
	/// after a switch is the replacement's.
	#[kio::test]
	async fn repeated_switches_keep_the_delay() {
		const TICK: Duration = Duration::from_millis(100);
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::<u16, Instant>::new(delay).replay();
		// Publisher `key` stamps each frame `key * 100 s` past the time it sends it.
		let push = |buffer: &mut Buffer<u16, Instant>, key: u16| {
			let now = kio::clock::now();
			let frame = Arrival {
				arrived: now,
				read: now,
				deadline_floor: None,
				decode: ms(u64::from(key) * 100_000 + (now - start).as_millis() as u64)
					.try_into()
					.unwrap(),
				restart: 0,
				sync: true,
				leading: false,
				bytes: 0,
				delivered: Delivered::default(),
				item: now,
			};
			assert_eq!(buffer.push(key, frame).unwrap(), Push::Queued);
		};
		// Every frame due now goes out the delay after it arrived, in generation order, and
		// all from `key`.
		let drain = |buffer: &mut Buffer<u16, Instant>, key: u16, generation: &mut u64| {
			let mut count = 0;
			while let Poll::Ready(Ok(ready)) = buffer.poll_next(&kio::Waiter::noop()) {
				assert_eq!(ready.track, key, "an old frame after the switch");
				assert_eq!(kio::clock::now() - ready.item, delay);
				assert!(ready.generation >= *generation);
				*generation = ready.generation;
				count += 1;
			}
			count
		};
		let mut generation = 0;
		for _ in 0..20 {
			push(&mut buffer, 0);
			drain(&mut buffer, 0, &mut generation);
			kio::clock::sleep(TICK).await;
		}
		for key in 1..4u16 {
			buffer.start([key], [key]);
			let first = loop {
				push(&mut buffer, key - 1);
				push(&mut buffer, key);
				drain(&mut buffer, key - 1, &mut generation);
				if let Poll::Ready(Ok(first)) = buffer.poll_pending(&kio::Waiter::noop()) {
					break first;
				}
				kio::clock::sleep(TICK).await;
			};
			let dropped = buffer.reporting().dropped();
			buffer.commit(first).unwrap();
			// The old tail still queued, the delay's worth read since the frame due now, is cut.
			assert_eq!(buffer.reporting().dropped() - dropped, 5);
			assert_eq!(drain(&mut buffer, key, &mut generation), 1);
			buffer.adopted();
			for _ in 0..20 {
				kio::clock::sleep(TICK).await;
				push(&mut buffer, key);
				drain(&mut buffer, key, &mut generation);
			}
		}
		assert_eq!(generation, 3);
	}

	#[kio::test]
	async fn decode_before_zero_keeps_its_deadline_and_media_order() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(2, arrival(start, 0, "audio")).unwrap();
		let before_zero = Decode::from_nanos(-22_223);
		buffer
			.push(
				1,
				Arrival {
					decode: before_zero,
					..arrival(start, 0, "video")
				},
			)
			.unwrap();
		assert_eq!(
			buffer.at(0, before_zero),
			Some(start.saturating_add(DELAY).saturating_sub(Duration::from_nanos(22_223)))
		);
		assert_eq!(
			buffer.at(0, ms(0).try_into().unwrap()),
			Some(start.saturating_add(DELAY))
		);
		kio::clock::sleep(DELAY).await;
		assert_eq!(due(&mut buffer), ["video", "audio"]);
	}

	#[kio::test]
	async fn moving_media_zero_preserves_acquisition_and_deadlines() {
		let start = kio::clock::now();
		let mut negative = Buffer::new(DELAY);
		let mut positive = Buffer::new(DELAY);
		for buffer in [&mut negative, &mut positive] {
			buffer.expect([1, 2]);
		}
		for (key, nanos, item) in [(1, -22_223, "video"), (2, 0, "audio"), (1, -11_112, "next")] {
			for (buffer, offset) in [(&mut negative, 0), (&mut positive, 1_000_000_000)] {
				buffer
					.push(
						key,
						Arrival {
							decode: Decode::from_nanos(nanos + offset),
							..arrival(start, 0, item)
						},
					)
					.unwrap();
			}
		}
		kio::clock::sleep(DELAY).await;
		assert_eq!(due(&mut negative), due(&mut positive));
		for nanos in [-22_223, -11_112, 0, 11_111] {
			assert_eq!(
				negative.at(0, Decode::from_nanos(nanos)),
				positive.at(0, Decode::from_nanos(nanos + 1_000_000_000)),
			);
		}
	}

	/// Two floors from the recovery arm's exact audio clock and wandering video lead.
	/// Both envelopes interpolate their two samples, so rounding in their equal depths
	/// must not make the changing send-ahead look like source clock drift.
	#[test]
	fn equal_depths_do_not_turn_a_track_lead_into_clock_drift() {
		let audio = VecDeque::from([(97.0, 9.44999008545876e-10), (98.32, 4.143163449267329e-10)]);
		let video = VecDeque::from([(98.726666, 0.6206660009629188), (99.004, 0.5390000015665989)]);
		let steer = Steer {
			phase: audio.clone(),
			tracks: BTreeMap::from([(1, audio), (2, video)]),
			..Steer::default()
		};
		let (rate, _) = steer.measure([1, 2].iter(), 100.284).unwrap();
		assert!(rate.abs() < MAX_DRIFT, "an exact clock measured {rate} off real time");
	}

	fn ms(ms: u64) -> Timestamp {
		Timestamp::from_millis(ms).unwrap()
	}

	fn arrival(arrived: Instant, decode: u64, item: &'static str) -> Arrival<&'static str> {
		Arrival {
			arrived,
			read: arrived,
			deadline_floor: None,
			decode: ms(decode).try_into().unwrap(),
			restart: 0,
			sync: true,
			leading: false,
			bytes: 0,
			delivered: Delivered::default(),
			item,
		}
	}

	/// The same frame, read after its source restarted its timeline `restart` times.
	fn after(restart: u64, arrival: Arrival<&'static str>) -> Arrival<&'static str> {
		Arrival { restart, ..arrival }
	}

	/// Every frame due by now, in order, with its generation. Panics on a poll error.
	fn released(buffer: &mut Buffer<u16, &'static str>) -> Vec<(&'static str, u64)> {
		let waiter = kio::Waiter::noop();
		let mut out = Vec::new();
		while let Poll::Ready(next) = buffer.poll_next(&waiter) {
			let ready = next.expect("no poll error");
			out.push((ready.item, ready.generation));
		}
		out
	}

	/// Every frame due by now, in order.
	fn due(buffer: &mut Buffer<u16, &'static str>) -> Vec<&'static str> {
		released(buffer).into_iter().map(|(item, _)| item).collect()
	}

	/// Let go of every frame due by now. Panics on a poll error.
	fn drain(buffer: &mut Buffer<u16, &'static str>, waiter: &kio::Waiter) {
		while let Poll::Ready(next) = buffer.poll_next(waiter) {
			next.expect("no poll error");
		}
	}

	/// A fill reads each track's available backlog before acquisition selects a clock.
	#[tokio::test(start_paused = true)]
	async fn acquisition_observes_every_tracks_available_frames() {
		for order in [[1, 2], [2, 1]] {
			let start = kio::clock::now();
			let mut buffer = Buffer::new(Duration::from_millis(500));
			buffer.expect([1, 2]);
			// The held first frames reach the jitter buffer before the rest of the fill.
			for track in [1, 2] {
				buffer.push(track, arrival(start, 0, "first")).unwrap();
			}
			for track in order {
				// Video runs ahead of audio. Acquiring partway through either track
				// sees an incomplete backlog and can trim a different starting group.
				let end = if track == 1 { 1_200 } else { 800 };
				for decode in (40..=end).step_by(40) {
					assert!(
						!buffer.full(&track, &kio::Waiter::noop()),
						"the fill must observe the whole backlog: {order:?}"
					);
					buffer
						.push(
							track,
							Arrival {
								sync: decode % 600 == 0,
								..arrival(start, decode, "backlog")
							},
						)
						.unwrap();
				}
			}
			assert!(due(&mut buffer).is_empty());
			assert_eq!(
				buffer.at(0, ms(800).try_into().unwrap()),
				Some(start.saturating_add(Duration::from_millis(500)))
			);
			tokio::time::advance(Duration::from_millis(500)).await;
			let first = buffer.poll_next(&kio::Waiter::noop());
			assert!(
				matches!(first, Poll::Ready(Ok(Ready { track: 1, .. }))),
				"video begins on its 600 ms group"
			);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn releases_at_the_delay_in_decode_order() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		assert_eq!(buffer.push(1, arrival(start, 0, "v0")).unwrap(), Push::Queued);
		assert_eq!(buffer.push(1, arrival(start, 40, "v40")).unwrap(), Push::Queued);
		// Audio arrives later than the video, with an earlier decode time.
		assert_eq!(
			buffer
				.push(2, arrival(start.saturating_add(Duration::from_millis(30)), 20, "a20"))
				.unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer
				.push(2, arrival(start.saturating_add(Duration::from_millis(30)), 40, "a40"))
				.unwrap(),
			Push::Queued
		);

		assert!(due(&mut buffer).is_empty(), "nothing is due before the delay");
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0"]);
		tokio::time::advance(Duration::from_millis(20)).await;
		assert_eq!(due(&mut buffer), ["a20"]);
		tokio::time::advance(Duration::from_millis(20)).await;
		assert_eq!(due(&mut buffer), ["v40", "a40"], "a tie goes to the lower track");
		assert!(buffer.is_empty());
	}

	/// The margin is the least any frame had to spare over a whole second, a frame that missed
	/// its deadline included, and holds until the next second has passed. Before a second has
	/// passed, the spare seen is the least so far, and nothing while the clock is acquired. The
	/// lasting margin skips a late frame the frames since have not repeated, but not on the word
	/// of the closing frame alone.
	#[tokio::test(start_paused = true)]
	async fn the_margin_is_the_least_spare_over_a_second() {
		let start = Instant::now();
		let at = |ms: u64| start.saturating_add(Duration::from_millis(ms));
		let mut acquiring = Buffer::new(DELAY);
		assert_eq!(acquiring.push(1, arrival(at(0), 0, "v0")).unwrap(), Push::Queued);
		assert_eq!(acquiring.spare_seen(), None, "no frame has a deadline yet");

		let mut buffer = Buffer::new(DELAY).replay();
		assert_eq!(buffer.push(1, arrival(at(0), 0, "v0")).unwrap(), Push::Queued);
		assert_eq!(buffer.push(1, arrival(at(30), 40, "v40")).unwrap(), Push::Queued);
		// Due at 180 ms.
		assert_eq!(buffer.push(1, arrival(at(200), 80, "v80")).unwrap(), Push::Late);
		assert_eq!(buffer.margin(), None, "no second has passed");
		let seen = buffer.spare_seen().expect("frames have deadlines");
		assert!((seen + 0.020).abs() < 1e-6, "seen {seen} s");

		assert_eq!(
			buffer.push(1, arrival(at(1_000), 1_000, "v1000")).unwrap(),
			Push::Queued
		);
		let margin = buffer.margin().expect("a second has passed");
		assert!((margin + 0.020).abs() < 1e-6, "margin {margin} s");
		let lasting = buffer.lasting_margin().unwrap();
		assert!(
			(lasting + 0.020).abs() < 1e-6,
			"the frame that closed the second, alone since, outweighs none of it: {lasting} s"
		);
		assert_eq!(
			buffer.spare_seen(),
			Some(margin),
			"the margin, once a second has passed"
		);

		assert_eq!(
			buffer.push(1, arrival(at(1_500), 1_500, "v1500")).unwrap(),
			Push::Queued
		);
		assert!(buffer.margin().unwrap() < 0.0, "held until the next second has passed");
		let lasting = buffer.lasting_margin().unwrap();
		assert!(
			(lasting - 0.100).abs() < 1e-6,
			"the late frame did not last: {lasting} s"
		);
		assert_eq!(
			buffer.push(1, arrival(at(1_700), 1_600, "v1600")).unwrap(),
			Push::Queued
		);
		let lasting = buffer.lasting_margin().unwrap();
		assert!((lasting - 0.000).abs() < 1e-6, "short in both stretches: {lasting} s");
		assert_eq!(
			buffer.push(1, arrival(at(2_500), 2_500, "v2500")).unwrap(),
			Push::Queued
		);
		let margin = buffer.margin().unwrap();
		assert!(
			margin.abs() < 1e-6,
			"the next second held the frame read late: {margin} s"
		);
	}

	/// Two buffers fed the same frames with different arrival skew, every frame inside
	/// its deadline, emit the same order.
	#[tokio::test(start_paused = true)]
	async fn arrival_skew_does_not_change_the_order() {
		let start = kio::clock::now();
		let (mut early, mut late) = (Buffer::new(DELAY).replay(), Buffer::new(DELAY).replay());
		let frames = [
			(1, 0, "v0"),
			(1, 40, "v40"),
			(1, 80, "v80"),
			(2, 0, "a0"),
			(2, 20, "a20"),
			(2, 60, "a60"),
		];
		for (key, decode, item) in frames {
			// One sees audio lag by 90ms, the other sees every frame on time.
			let skew = if key == 2 { 90 } else { 0 };
			assert_eq!(
				early
					.push(
						key,
						arrival(start.saturating_add(Duration::from_millis(decode)), decode, item)
					)
					.unwrap(),
				Push::Queued
			);
			let arrived = start.saturating_add(Duration::from_millis(decode + skew));
			assert_eq!(late.push(key, arrival(arrived, decode, item)).unwrap(), Push::Queued);
		}
		tokio::time::advance(Duration::from_secs(1)).await;
		let order = due(&mut early);
		assert_eq!(order, ["v0", "a0", "a20", "v40", "a60", "v80"]);
		assert_eq!(due(&mut late), order);
	}

	/// A late frame is dropped and counted, and the rest keep their order. A track that
	/// dropped a frame waits for its next sync frame.
	#[tokio::test(start_paused = true)]
	async fn late_frames_are_dropped_until_a_sync_frame() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(2, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0", "a0"]);
		let late = start.saturating_add(Duration::from_millis(200));
		let video = |decode, sync, item| Arrival {
			sync,
			..arrival(late, decode, item)
		};
		assert_eq!(buffer.push(1, video(40, false, "v40")).unwrap(), Push::Late);
		assert_eq!(buffer.push(1, video(200, false, "v200")).unwrap(), Push::Waiting);
		assert_eq!(buffer.push(1, video(240, true, "v240")).unwrap(), Push::Queued);
		assert_eq!(buffer.push(2, arrival(late, 180, "a180")).unwrap(), Push::Queued);
		assert_eq!((buffer.dropped(), buffer.trimmed()), (2, 0));

		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(due(&mut buffer), ["a180", "v240"]);
	}

	/// The sync frame a track resumes at after a drop loses its leading frames too, since
	/// they reference the dropped ones. The next sync frame's leading frames are kept.
	/// The track has started, so both are losses ([`Buffer::dropped`]).
	#[tokio::test(start_paused = true)]
	async fn a_resumed_sync_frame_drops_its_leading_frames() {
		let start = Instant::now();
		let mut buffer = Buffer::new(DELAY).replay();
		let video = |arrived, decode, sync, leading, item| Arrival {
			sync,
			leading,
			..arrival(arrived, decode, item)
		};
		buffer.push(1, video(start, 0, true, false, "v0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0"]);
		let late = start.saturating_add(Duration::from_millis(200));
		assert_eq!(
			buffer.push(1, video(late, 40, false, false, "v40")).unwrap(),
			Push::Late
		);
		assert_eq!(
			buffer.push(1, video(late, 200, true, false, "v200")).unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer.push(1, video(late, 240, false, true, "v240")).unwrap(),
			Push::Waiting
		);
		assert_eq!(
			buffer.push(1, video(late, 280, false, false, "v280")).unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer.push(1, video(late, 320, true, false, "v320")).unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer.push(1, video(late, 360, false, true, "v360")).unwrap(),
			Push::Queued
		);
		assert_eq!(buffer.dropped(), 2, "the leading frame was lost with the late one");

		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(due(&mut buffer), ["v200", "v280", "v320", "v360"]);
	}

	/// A shed drops what is due before the cut and resumes the track at its next sync frame
	/// already queued, losing that frame's leading frames too, as a late frame would.
	#[tokio::test(start_paused = true)]
	async fn a_shed_resumes_at_the_next_queued_sync_frame() {
		let start = Instant::now();
		let mut buffer = Buffer::new(DELAY).replay();
		let video = |decode, sync, leading, item| Arrival {
			sync,
			leading,
			..arrival(start, decode, item)
		};
		buffer.push(1, video(0, true, false, "v0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0"]);
		for (decode, sync, leading, item) in [
			(40, false, false, "v40"),
			(80, false, false, "v80"),
			(120, true, false, "v120"),
			(160, false, true, "v160"),
			(200, false, false, "v200"),
			(240, true, false, "v240"),
			(280, false, true, "v280"),
		] {
			assert_eq!(
				buffer.push(1, video(decode, sync, leading, item)).unwrap(),
				Push::Queued
			);
		}

		buffer.shed(start.saturating_add(DELAY + Duration::from_millis(100)));
		assert_eq!(
			buffer.dropped(),
			3,
			"the stale frames and the resumed sync frame's leading frame"
		);
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(due(&mut buffer), ["v120", "v200", "v240", "v280"]);
	}

	/// A forward restart before anything went out keeps the clock, so the tracks stay on one.
	#[tokio::test(start_paused = true)]
	async fn a_skip_before_the_first_release_keeps_one_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		// The video's first group is stale and anchors the clock; the audio is live.
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(2, arrival(start, 900, "a900")).unwrap();
		// The video consumer skips to the live group.
		let skip = start.saturating_add(Duration::from_millis(5));
		assert_eq!(
			buffer.push(1, after(1, arrival(skip, 900, "v900"))).unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer.push(1, after(1, arrival(skip, 940, "v940"))).unwrap(),
			Push::Queued
		);
		assert_eq!(buffer.push(2, arrival(skip, 940, "a940")).unwrap(), Push::Queued);

		tokio::time::advance(Duration::from_secs(2)).await;
		assert_eq!(
			released(&mut buffer),
			[("v0", 0), ("v900", 0), ("a900", 0), ("v940", 0), ("a940", 0)]
		);
	}

	/// A marked regression is a new timeline even while every frame is still queued: the
	/// frames before and after it cannot decode in order on one clock.
	#[tokio::test(start_paused = true)]
	async fn a_marked_regression_before_the_first_release_opens_a_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(1, arrival(start, 80, "before")).unwrap();
		buffer.push(1, after(1, arrival(start, 40, "after"))).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("before", 0), ("after", 1)]);
	}

	/// So it is while the first clock is still being acquired: the frames before the regression
	/// anchor one clock and the frames after it the next, rather than share one.
	#[tokio::test(start_paused = true)]
	async fn a_marked_regression_while_acquiring_opens_a_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		assert_eq!(buffer.push(1, arrival(start, 80, "before")).unwrap(), Push::Queued);
		assert_eq!(
			buffer.push(1, after(1, arrival(start, 40, "after"))).unwrap(),
			Push::Queued
		);
		assert_eq!(
			buffer.push(1, after(1, arrival(start, 60, "next"))).unwrap(),
			Push::Queued
		);
		tokio::time::advance(4 * DELAY).await;
		assert_eq!(released(&mut buffer), [("before", 0), ("after", 1), ("next", 1)]);
		assert_eq!(buffer.dropped() + buffer.trimmed(), 0);
	}

	/// A forward restart while the first clock is acquired keeps it, as before a release.
	#[tokio::test(start_paused = true)]
	async fn a_forward_restart_while_acquiring_keeps_one_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(1, after(1, arrival(start, 40, "v40"))).unwrap();
		tokio::time::advance(4 * DELAY).await;
		assert_eq!(released(&mut buffer), [("v0", 0), ("v40", 0)]);
	}

	/// A regression while a later generation's clock is acquired opens the one after it, too.
	#[tokio::test(start_paused = true)]
	async fn a_marked_regression_while_reacquiring_opens_a_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		tokio::time::advance(4 * DELAY).await;
		assert_eq!(released(&mut buffer), [("v0", 0)]);
		let now = kio::clock::now();
		buffer.push(1, after(1, arrival(now, 5_000, "v5000"))).unwrap();
		buffer.push(1, after(2, arrival(now, 4_000, "v4000"))).unwrap();
		tokio::time::advance(4 * DELAY).await;
		assert_eq!(released(&mut buffer), [("v5000", 1), ("v4000", 2)]);
	}

	/// A restart after frames went out opens a new generation, and every track's next frame
	/// runs on it, whether or not that track saw the restart.
	#[tokio::test(start_paused = true)]
	async fn every_track_joins_a_new_generation_at_its_next_frame() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(2, arrival(start, 0, "a0")).unwrap();
		buffer.push(3, arrival(start, 0, "d0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0", "a0", "d0"]);

		// The publisher resumes a second later with its timeline five seconds on.
		let resume = start.saturating_add(Duration::from_secs(1));
		tokio::time::advance(resume - kio::clock::now()).await;
		assert_eq!(
			buffer.push(1, after(1, arrival(resume, 5_000, "v5000"))).unwrap(),
			Push::Queued
		);
		// The audio crosses no restart of its own; the data crosses the same one.
		let late = resume.saturating_add(Duration::from_millis(10));
		assert_eq!(buffer.push(2, arrival(late, 5_000, "a5000")).unwrap(), Push::Queued);
		assert_eq!(
			buffer.push(3, after(1, arrival(late, 5_000, "d5000"))).unwrap(),
			Push::Queued
		);
		assert_eq!(buffer.push(2, arrival(late, 5_020, "a5020")).unwrap(), Push::Queued);

		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("v5000", 1), ("a5000", 1), ("d5000", 1)]);
		tokio::time::advance(Duration::from_millis(20)).await;
		assert_eq!(released(&mut buffer), [("a5020", 1)]);
	}

	/// Not replaying, the same: a track that crosses no restart of its own, sent behind the
	/// one that did, joins the generation being acquired once its frame is ahead of the old
	/// clock, rather than queuing seconds ahead on it and holding every track back. The new
	/// clock anchors on it, the track sent latest, so it keeps the delay.
	#[tokio::test(start_paused = true)]
	async fn a_track_without_the_restart_joins_the_acquisition() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(2, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0", "a0"]);

		// The publisher resumes a second later with its timeline five seconds on, and sends
		// the audio further behind the video than the delay.
		let resume = start.saturating_add(Duration::from_secs(1));
		tokio::time::advance(resume - kio::clock::now()).await;
		assert_eq!(
			buffer.push(1, after(1, arrival(resume, 5_000, "v5000"))).unwrap(),
			Push::Queued
		);
		let lag = resume.saturating_add(DELAY).saturating_add(Duration::from_millis(50));
		tokio::time::advance(lag - kio::clock::now()).await;
		assert_eq!(buffer.push(2, arrival(lag, 5_000, "a5000")).unwrap(), Push::Queued);
		tokio::time::advance(Duration::from_millis(20)).await;
		let next = kio::clock::now();
		assert_eq!(buffer.push(2, arrival(next, 5_020, "a5020")).unwrap(), Push::Queued);

		tokio::time::advance(lag.saturating_add(DELAY) - kio::clock::now()).await;
		assert_eq!(released(&mut buffer), [("v5000", 1), ("a5000", 1)]);
		tokio::time::advance(Duration::from_millis(20)).await;
		assert_eq!(released(&mut buffer), [("a5020", 1)]);
		assert_eq!(buffer.dropped(), 0);
	}

	/// Once the old horizon has drained, a restart still preserves the lead of a track it
	/// has not heard yet, so that track keeps the delay when it crosses later.
	#[tokio::test(start_paused = true)]
	async fn a_restart_without_an_old_tail_keeps_an_unheard_tracks_delay() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		buffer.push(1, arrival(start, 300, "v300")).unwrap();
		buffer.push(2, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("a0", 0)]);
		tokio::time::advance(Duration::from_millis(300)).await;
		assert_eq!(released(&mut buffer), [("v300", 0)]);
		assert!(buffer.is_empty());

		let resume = start.saturating_add(Duration::from_secs(1));
		tokio::time::advance(resume - kio::clock::now()).await;
		buffer.push(1, after(1, arrival(resume, 5_000, "v5000"))).unwrap();
		tokio::time::advance(DELAY).await;
		assert!(due(&mut buffer).is_empty(), "video must wait for the later-sent audio");
		tokio::time::advance(Duration::from_millis(200)).await;
		let now = kio::clock::now();
		assert_eq!(
			buffer.push(2, after(1, arrival(now, 5_000, "a5000"))).unwrap(),
			Push::Queued
		);
		assert!(due(&mut buffer).is_empty());
		tokio::time::advance(DELAY - Duration::from_nanos(1)).await;
		assert!(due(&mut buffer).is_empty());
		tokio::time::advance(Duration::from_nanos(1)).await;
		assert_eq!(released(&mut buffer), [("v5000", 1), ("a5000", 1)]);
		assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 0));
	}

	/// Hearing every expected track removes the unheard lag, but the new clock must still
	/// follow deadlines already queued on the old generation, including its future tail.
	#[tokio::test(start_paused = true)]
	async fn a_restart_hearing_every_track_keeps_deadlines_after_the_old_tail() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		buffer.push(1, arrival(start, 300, "v300")).unwrap();
		buffer.push(2, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("a0", 0)]);
		let now = kio::clock::now();
		buffer.push(1, arrival(now, 400, "v400")).unwrap();
		assert!(
			!buffer.full(&1, &kio::Waiter::noop()),
			"the video's lead admits the restart"
		);
		for (track, item) in [(1, "v5000"), (2, "a5000")] {
			buffer.push(track, after(1, arrival(now, 5_000, item))).unwrap();
		}
		tokio::time::advance(DELAY).await;
		assert!(due(&mut buffer).is_empty());
		let tail = start.saturating_add(Duration::from_millis(500));
		assert_eq!(
			buffer.at(1, ms(5_000).try_into().unwrap()),
			Some(tail),
			"the export clock follows the queued tail"
		);
		tokio::time::advance(Duration::from_millis(200)).await;
		assert_eq!(released(&mut buffer), [("v300", 0)]);
		tokio::time::advance(DELAY - Duration::from_nanos(1)).await;
		assert!(due(&mut buffer).is_empty());
		tokio::time::advance(Duration::from_nanos(1)).await;
		let mut out = Vec::new();
		while let Poll::Ready(Ok(ready)) = buffer.poll_next(&kio::Waiter::noop()) {
			out.push((ready.item, ready.generation, ready.deadline));
		}
		assert_eq!(out, [("v400", 0, tail), ("v5000", 1, tail), ("a5000", 1, tail)]);
		assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 0));
	}

	/// Two tracks every 100 ms of decode time for `steps` frames, the audio sent more than two
	/// delays behind the video and running `tail` frames past it, then a restart onto a
	/// timeline 15 seconds on: each released frame's generation, and how many were dropped.
	async fn cross(steps: u64, tail: u64) -> (Vec<u64>, u64) {
		const LAG: u64 = 300;
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);

		// (read, track, restarts, decode)
		let mut frames = Vec::new();
		for step in 0..steps {
			frames.push((step * 100, 1, 0, 1_000 + step * 100));
		}
		for step in 0..LAG / 100 + steps + tail {
			frames.push((step * 100, 2, 0, 1_000 - LAG + step * 100));
		}
		let restart = steps * 100;
		for step in 0..20 {
			let decode = 20_000 + step * 100;
			frames.push((restart + step * 100, 1, 1, decode));
			frames.push((restart + step * 100 + LAG, 2, 1, decode));
		}
		frames.sort();

		let mut out = Vec::new();
		for (read, key, restart, decode) in frames {
			let at = start.saturating_add(Duration::from_millis(read));
			tokio::time::advance(at - kio::clock::now()).await;
			out.extend(released(&mut buffer).into_iter().map(|(_, generation)| generation));
			buffer.push(key, after(restart, arrival(at, decode, "frame"))).unwrap();
		}
		tokio::time::advance(Duration::from_secs(2)).await;
		out.extend(released(&mut buffer).into_iter().map(|(_, generation)| generation));
		(out, buffer.dropped())
	}

	/// A track sent further behind than the new generation's acquisition lasts crosses the
	/// restart after the new clock is set. Four seconds in, the leads are measured, so the new
	/// clock keeps the lead the previous generation measured for it, its frames land there,
	/// and the frames it sends before crossing stay on the previous generation: nothing is
	/// dropped and no third generation opens.
	#[tokio::test(start_paused = true)]
	async fn a_track_crossing_after_the_new_clock_keeps_its_lead() {
		let (out, dropped) = cross(40, 0).await;
		assert_eq!(dropped, 0);
		assert!(out.is_sorted(), "a generation went out after the next: {out:?}");
		assert_eq!(out.iter().filter(|&&generation| generation == 0).count(), 83);
		assert_eq!(out.iter().filter(|&&generation| generation == 1).count(), 40);
		assert_eq!(out.len(), 123, "a third generation opened, or a frame never went out");
	}

	/// The same restart before any steering step, with the audio's old timeline running a frame
	/// past the video's: no lead covers it, so that frame, read after the new generation's
	/// first went out, is dropped rather than sent out of turn.
	#[tokio::test(start_paused = true)]
	async fn a_track_crossing_before_any_lead_keeps_the_generations_in_turn() {
		let (out, _) = cross(10, 1).await;
		assert!(out.is_sorted(), "a generation went out after the next: {out:?}");
	}

	/// A restart from 10 s onto a timeline at `to`, then, once the new generation's first frame
	/// went out, a frame of the old timeline from a track that crossed no restart: it lands on
	/// neither clock, so it drops as late without steering, and the track's next frame on the
	/// new timeline still joins it. An upstream skip before the new timeline's first frame is
	/// heard on it, and one before the old frame is not.
	async fn stray(to: u64) {
		let skipped = |arrival: Arrival<&'static str>| Arrival {
			delivered: Delivered { opens: true, gap: true },
			..arrival
		};
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1]);
		buffer.push(1, arrival(start, 10_000, "v")).unwrap();
		buffer.push(2, arrival(start, 10_000, "d")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v", "d"]);

		let resume = start.saturating_add(Duration::from_secs(1));
		tokio::time::advance(resume - kio::clock::now()).await;
		buffer.push(1, skipped(after(1, arrival(resume, to, "v'")))).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("v'", 1)]);
		let skip = Some(to as f64 / 1e3);
		assert_eq!(buffer.fed.gap, skip, "the new timeline's skip");

		let now = kio::clock::now();
		assert_eq!(buffer.push(2, skipped(arrival(now, 10_040, "d"))).unwrap(), Push::Late);
		assert_eq!(buffer.fed.gap, skip, "the old timeline's skip was heard on the new one");
		assert!(buffer.is_empty(), "the old frame was queued on the new clock");
		assert!(buffer.steer.floor.is_none(), "the old frame was steered on");
		assert_eq!(buffer.push(2, arrival(now, to + 40, "d'")).unwrap(), Push::Queued);
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("d'", 1)]);
	}

	#[tokio::test(start_paused = true)]
	async fn an_old_frame_after_a_forward_restart_is_not_steered_on() {
		stray(20_000).await;
	}

	#[tokio::test(start_paused = true)]
	async fn an_old_frame_after_a_backward_restart_is_dropped() {
		stray(0).await;
	}

	/// A skipped group whose timeline carried on keeps the clock: the frame it made late is held
	/// until the backlog behind it shows the stall caught up, then dropped, and the next
	/// on-time frame goes out on the same generation, when it was due.
	#[tokio::test(start_paused = true)]
	async fn a_skip_keeps_the_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.push(1, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["a0"]);

		// Group 1 is skipped: frames from 100 ms on arrive after a 250 ms stall.
		let stalled = start.saturating_add(Duration::from_millis(350));
		tokio::time::advance(stalled - kio::clock::now()).await;
		assert_eq!(buffer.push(1, arrival(stalled, 200, "a200")).unwrap(), Push::Queued);
		assert_eq!(buffer.push(1, arrival(stalled, 300, "a300")).unwrap(), Push::Queued);
		assert_eq!(
			buffer.next_deadline(),
			Some(start.saturating_add(Duration::from_millis(400)))
		);
		tokio::time::advance(Duration::from_millis(50)).await;
		assert_eq!(released(&mut buffer), [("a300", 0)]);
		assert_eq!(buffer.dropped(), 1);
	}

	/// A skip after which a frame is due more than a delay further ahead of its arrival than
	/// its track's last followed a timeline that leapt ahead, as when the skipped groups held a
	/// marker the publisher shed, so it opens a generation.
	#[tokio::test(start_paused = true)]
	async fn a_skip_that_leaps_ahead_opens_a_generation() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.push(1, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["a0"]);

		let now = kio::clock::now();
		assert_eq!(buffer.push(1, arrival(now, 5_000, "a5000")).unwrap(), Push::Queued);
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("a5000", 1)]);
	}

	/// A skip after which a frame arrives a little fresher than the frame the clock anchored on,
	/// with nothing queued, keeps the clock: the timeline did not move, and a new generation
	/// would cost the output a discontinuity.
	#[tokio::test(start_paused = true)]
	async fn a_fresher_frame_after_a_skip_keeps_the_clock() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1]);
		buffer.push(1, arrival(start, 0, "a0")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(released(&mut buffer), [("a0", 0)]);

		// A second on, past a skipped group, the next frame is 20 ms less queued than the first.
		let resume = start.saturating_add(Duration::from_secs(1));
		tokio::time::advance(resume - kio::clock::now()).await;
		assert_eq!(buffer.push(1, arrival(resume, 1_020, "a1020")).unwrap(), Push::Queued);
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(released(&mut buffer), [("a1020", 0)]);
		assert_eq!(buffer.dropped(), 0);
	}

	/// A track sent ahead of the others is held its lead past the delay. Once a skip of its own
	/// leaves only theirs queued, its next frame is due that lead past them, and keeps the clock.
	#[tokio::test(start_paused = true)]
	async fn a_track_sent_ahead_resuming_after_a_skip_keeps_the_clock() {
		const LEAD: u64 = 300;
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		let mut out = Vec::new();
		for at in (0..12_000).step_by(40) {
			tokio::time::advance(start.saturating_add(Duration::from_millis(at)) - kio::clock::now()).await;
			let now = kio::clock::now();
			assert_eq!(buffer.push(1, arrival(now, at, "v")).unwrap(), Push::Queued);
			// Track 2 is sent LEAD ahead, and skips a second of its own.
			let decode = at + LEAD;
			if !(8_000..9_000).contains(&decode) {
				assert_eq!(
					buffer.push(2, arrival(now, decode, "a")).unwrap(),
					Push::Queued,
					"at {at} ms"
				);
			}
			out.extend(released(&mut buffer));
		}
		assert!(out.len() > 500, "too little went out: {}", out.len());
		assert!(
			out.iter().all(|&(_, generation)| generation == 0),
			"a generation opened"
		);
		assert_eq!(buffer.dropped(), 0);
	}

	/// Every frame of a generation goes out before the next generation's, even one the new
	/// clock puts earlier.
	#[tokio::test(start_paused = true)]
	async fn generations_go_out_in_turn() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(1, arrival(start, 40, "v40")).unwrap();
		buffer.push(2, arrival(start, 20, "a20")).unwrap();
		tokio::time::advance(DELAY).await;
		assert_eq!(due(&mut buffer), ["v0"]);

		// A backlog across a jump in the timeline, read in one go.
		let now = kio::clock::now();
		buffer.push(1, after(1, arrival(now, 5_000, "v5000"))).unwrap();
		buffer.push(2, arrival(now, 4_900, "a4900")).unwrap();
		buffer.push(2, arrival(now, 5_020, "a5020")).unwrap();
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(
			released(&mut buffer),
			[("a20", 0), ("v40", 0), ("a4900", 1), ("v5000", 1), ("a5020", 1)]
		);
	}

	/// What a run against a drifting source saw.
	struct Run {
		/// The error the run ended on, if it failed.
		err: Option<Error>,
		/// The largest gap between a frame's slack and the delay, in seconds, from `settled`
		/// hours on.
		worst: f64,
		/// The source's rate the buffer measured at the end, and before `step` began.
		drift: Option<f64>,
		before: Option<f64>,
		/// The clock's drift at the end, and before `step` began.
		clock: f64,
		clock_before: f64,
		out_of_tolerance: u64,
		/// How far off the delay the frame the run failed on would have been held, in seconds.
		off: f64,
		/// The buffer's margin and offset at the end.
		margin: Option<f64>,
		offset: Option<f64>,
	}

	/// Feed `hours` of 2 fps frames from a source whose clock runs `ppm` slower than ours
	/// through a 500 ms buffer, each frame queued `queueing(hour)` extra on its way, checking
	/// that no frame goes late and the clock stays within what 13818-1 allows, until a push
	/// fails.
	async fn drift(ppm: f64, hours: f64, settled: f64, queueing: impl Fn(f64) -> Duration) -> Run {
		let delay = Duration::from_millis(500);
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let mut buffer = Buffer::new(delay);
		let mut run = Run {
			err: None,
			worst: 0.0,
			drift: None,
			before: None,
			clock: 0.0,
			clock_before: 0.0,
			out_of_tolerance: 0,
			off: 0.0,
			margin: None,
			offset: None,
		};
		let mut last: Option<(f64, Decode)> = None;
		let mut stepped = false;
		let waiter = kio::Waiter::noop();
		for k in 0..(hours * 3_600.0 * 2.0) as u64 {
			let decode = Duration::from_millis(k * 500);
			let hour = decode.as_secs_f64() / 3_600.0;
			let queued = queueing(hour);
			stepped |= !queued.is_zero();
			if !stepped {
				run.before = buffer.drift();
				run.clock_before = buffer.clock.map_or(0.0, |clock| clock.drift);
			}
			let source = decode.as_secs_f64() * (1.0 + ppm * 1e-6);
			let arrived = start
				.saturating_add(Duration::from_secs_f64(source))
				.saturating_add(queued);
			clock.advance(arrived.max(clock.now()));
			let frame = Arrival {
				arrived,
				read: arrived,
				deadline_floor: None,
				decode: Timestamp::from_micros(decode.as_micros() as u64)
					.unwrap()
					.try_into()
					.unwrap(),
				restart: 0,
				sync: true,
				leading: false,
				bytes: 0,
				delivered: Delivered::default(),
				item: "v",
			};
			let held = buffer
				.at(0, frame.decode)
				.map(|deadline| since(arrived, deadline) as f64 / 1e9);
			match buffer.push(1, frame) {
				Ok(push) => assert_eq!(push, Push::Queued, "{ppm} ppm: frame {k} was late"),
				Err(err) => {
					run.off = held.expect("a clock") - delay.as_secs_f64();
					run.err = Some(err);
					break;
				}
			}
			if hour >= settled
				&& queued.is_zero()
				&& let Some(deadline) = buffer.at(
					0,
					Timestamp::from_micros(decode.as_micros() as u64)
						.unwrap()
						.try_into()
						.unwrap(),
				) {
				let slack = since(arrived, deadline) as f64 / 1e9;
				run.worst = run.worst.max((slack - delay.as_secs_f64()).abs());
			}
			drain(&mut buffer, &waiter);

			let Some(clock) = buffer.clock else {
				continue;
			};
			assert!(clock.drift.abs() <= MAX_DRIFT, "{ppm} ppm: drift {}", clock.drift);
			if let Some((drift, base)) = last {
				let elapsed = (clock.base.as_nanos() as f64 - base.as_nanos() as f64) / 1e9;
				assert!(
					(clock.drift - drift).abs() <= MAX_SLEW * elapsed.max(0.0) * (1.0 + 1e-9),
					"{ppm} ppm: drift slewed from {drift} to {} in {elapsed} s",
					clock.drift
				);
			}
			last = Some((clock.drift, clock.base));
		}
		assert_eq!(buffer.dropped(), 0, "{ppm} ppm: frames went late");
		run.drift = buffer.drift();
		run.clock = buffer.clock.map_or(0.0, |clock| clock.drift);
		run.out_of_tolerance = buffer.out_of_tolerance();
		run.margin = buffer.margin();
		run.offset = buffer.offset();
		run
	}

	/// A source whose clock runs off ours by up to the 30 ppm 13818-1 allows loses no frame
	/// over a day, and settles at its rate. Within it the freshest frames are held the delay to
	/// 10 ms once converged; at the limit the clock cannot run past the source's to win back
	/// what reaching its rate under the slew limit cost, 30 ppm squared over twice the slew
	/// (162 ms), so it holds there.
	async fn assert_clock_follows_drifting_source(ppm: f64, bound: f64) {
		let run = drift(ppm, 24.0, 16.0, |_| Duration::ZERO).await;
		assert!(run.err.is_none(), "{ppm} ppm: {:?}", run.err);
		assert!(run.worst <= bound, "{ppm} ppm: held {} s off the delay", run.worst);
		// One track queued nowhere: every frame's spare is its slack, the delay and the offset.
		let offset = run.offset.expect("an offset");
		assert!(offset.abs() <= bound, "{ppm} ppm: offset {offset} s");
		let margin = run.margin.expect("a margin");
		assert!(
			(margin - 0.5 - offset).abs() < 0.001,
			"{ppm} ppm: margin {margin} s, offset {offset} s"
		);
		let drift = run.drift.expect("a measurement") * 1e6;
		assert!((drift + ppm).abs() < 0.1, "{ppm} ppm: measured {drift} ppm");
		assert!(
			(run.clock * 1e6 - ppm).abs() < 0.5,
			"{ppm} ppm: the clock settled at {}",
			run.clock * 1e6
		);
		assert_eq!(run.out_of_tolerance, 0, "{ppm} ppm");
	}

	#[tokio::test(start_paused = true)]
	async fn the_clock_follows_a_drifting_source_for_a_day_plus_30() {
		assert_clock_follows_drifting_source(30.0, 0.170).await;
	}

	#[tokio::test(start_paused = true)]
	async fn the_clock_follows_a_drifting_source_for_a_day_minus_30() {
		assert_clock_follows_drifting_source(-30.0, 0.170).await;
	}

	#[tokio::test(start_paused = true)]
	async fn the_clock_follows_a_drifting_source_for_a_day_plus_25() {
		assert_clock_follows_drifting_source(25.0, 0.010).await;
	}

	#[tokio::test(start_paused = true)]
	async fn the_clock_follows_a_drifting_source_for_a_day_minus_25() {
		assert_clock_follows_drifting_source(-25.0, 0.010).await;
	}

	/// A spell of queueing lowers the floor only while it lasts, so four minutes of 200 ms
	/// more moves neither the measured rate nor the clock.
	#[tokio::test(start_paused = true)]
	async fn a_step_in_queueing_does_not_move_the_estimate() {
		let spell = 6.0..6.0 + 4.0 / 60.0;
		let run = drift(10.0, 6.5, 6.5, |hour| match spell.contains(&hour) {
			true => Duration::from_millis(200),
			false => Duration::ZERO,
		})
		.await;
		assert!(run.err.is_none(), "{:?}", run.err);
		let (before, after) = (run.before.unwrap() * 1e6, run.drift.unwrap() * 1e6);
		assert!(
			(after - before).abs() < 0.01,
			"the estimate moved from {before} to {after} ppm"
		);
		let (before, after) = (run.clock_before * 1e6, run.clock * 1e6);
		assert!(
			(after - before).abs() < 0.01,
			"the clock moved from {before} to {after} ppm"
		);
	}

	/// A source further off than the clock may follow is counted, and fails once it has used
	/// half the delay, before any frame goes late, though the clock has not reached its limit.
	#[tokio::test(start_paused = true)]
	async fn a_source_past_the_drift_limit_fails() {
		for ppm in [40.0, -40.0, 400.0, -400.0] {
			let run = drift(ppm, 6.0, 6.0, |_| Duration::ZERO).await;
			assert!(run.err.is_some(), "{ppm} ppm: no error");
			assert!(run.out_of_tolerance > 0, "{ppm} ppm: not counted");
			assert!(
				(0.25..0.26).contains(&run.off.abs()),
				"{ppm} ppm: failed {} s off the delay",
				run.off
			);
		}
	}

	/// What [`feed`] saw.
	struct Fed {
		/// The decode time a push failed at, in seconds, and its error.
		err: Option<(f64, Error)>,
		dropped: u64,
		/// What the last push did.
		last: Option<Push>,
		/// The source's rate the buffer measured at the end, and how often it was out of tolerance.
		drift: Option<f64>,
		out_of_tolerance: u64,
		/// The rate measured after each push, by decode time in seconds.
		rates: Vec<(f64, f64)>,
	}

	/// The buffer [`feed`] runs a source through: its delay and the tracks it carries.
	struct Shape {
		delay: Duration,
		tracks: &'static [u16],
	}

	/// Two tracks through a 500 ms buffer.
	const PAIR: Shape = Shape {
		delay: Duration::from_millis(500),
		tracks: &[1, 2],
	};

	/// `just test ts --full`'s export: a video and two audio tracks through a 900 ms buffer.
	const FULL: Shape = Shape {
		delay: Duration::from_millis(900),
		tracks: &[1, 2, 3],
	};

	/// Feed `secs` of 10 fps frames of `shape`'s tracks through its buffer from a source whose
	/// clock runs `ppm` slower than ours, the frame of `track` sent at `sent` seconds of our
	/// clock reaching us at `arrive(track, sent)`, or with the frame of its track before it if
	/// that is later, or never if `None`, in the order they reach us, until a push fails.
	async fn feed(shape: &Shape, ppm: f64, secs: f64, arrive: impl Fn(u16, f64) -> Option<f64>) -> Fed {
		let each = Delivered {
			opens: true,
			gap: false,
		};
		feed_marked(shape, ppm, secs, arrive, |_, _| (each, 0)).await
	}

	/// [`feed`], with `mark(track, decode)` saying what the upstream delivery said of the frame of
	/// `track` decoding at `decode` s, a frame opening a group being its sync frame, and how many
	/// times the source had restarted its timeline by then.
	async fn feed_marked(
		shape: &Shape,
		ppm: f64,
		secs: f64,
		arrive: impl Fn(u16, f64) -> Option<f64>,
		mark: impl Fn(u16, f64) -> (Delivered, u64),
	) -> Fed {
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let mut buffer = Buffer::new(shape.delay);
		let mut frames = Vec::new();
		for &track in shape.tracks {
			let mut last = 0.0f64;
			for k in 0..(secs * 10.0) as u64 {
				let decode = Duration::from_millis(k * 100);
				if let Some(sent) = arrive(track, decode.as_secs_f64() * (1.0 + ppm * 1e-6)) {
					last = sent.max(last);
					frames.push((last, track, decode));
				}
			}
		}
		frames.sort_by(|a, b| a.0.total_cmp(&b.0));
		buffer.expect(frames.iter().map(|(_, track, _)| *track));
		let mut fed = Fed {
			err: None,
			dropped: 0,
			last: None,
			drift: None,
			out_of_tolerance: 0,
			rates: Vec::new(),
		};
		let waiter = kio::Waiter::noop();
		for (sent, track, decode) in frames {
			let arrived = start.saturating_add(Duration::from_secs_f64(sent));
			clock.advance(arrived.max(clock.now()));
			let (delivered, restart) = mark(track, decode.as_secs_f64());
			let frame = Arrival {
				arrived,
				read: arrived,
				deadline_floor: None,
				decode: Timestamp::from_micros(decode.as_micros() as u64)
					.unwrap()
					.try_into()
					.unwrap(),
				restart,
				sync: delivered.opens,
				leading: false,
				bytes: 0,
				delivered,
				item: "v",
			};
			match buffer.push(track, frame) {
				Ok(push) => fed.last = Some(push),
				Err(err) => {
					fed.err = Some((decode.as_secs_f64(), err));
					break;
				}
			}
			if let Some(rate) = buffer.drift() {
				fed.rates.push((decode.as_secs_f64(), rate));
			}
			drain(&mut buffer, &waiter);
		}
		fed.dropped = buffer.dropped();
		fed.drift = buffer.drift();
		fed.out_of_tolerance = buffer.out_of_tolerance();
		fed
	}

	/// A source far slower than real time, as an importer starved of CPU, fails within a few
	/// seconds, naming its rate, rather than drop nearly every frame for hours.
	#[tokio::test(start_paused = true)]
	async fn a_source_far_off_real_time_fails_within_seconds() {
		let fed = feed(&PAIR, 220_000.0, 3_600.0, |track, sent| (track == 1).then_some(sent)).await;
		let (at, err) = fed.err.expect("no error");
		assert!(at < 10.0, "failed {at} s in");
		let err = err.to_string();
		assert!(err.contains("-220000.0 ppm"), "the error names the wrong rate: {err}");
	}

	/// A feed past [`CLOCK`] whose lag never stops growing fails, though its cost is read as
	/// latency rather than a clock's: one 3 % slow or fast from the start, one that falls to 82 %
	/// of real time after a minute on our clock, and one at a third of real time.
	#[tokio::test(start_paused = true)]
	async fn a_feed_that_keeps_falling_behind_fails() {
		for (case, ppm, after) in [
			("3 % slow", 30_000.0, 1.0),
			("3 % fast", -30_000.0, 1.0),
			("82 % of real time after a minute", 0.0, 1.22),
			// Each frame lags the last by 200 ms, under the 250 ms step a 1 s delay suspects.
			("a third of real time", 2_000_000.0, 1.0),
		] {
			let shape = Shape {
				delay: Duration::from_secs(1),
				..PAIR
			};
			let arrive = |sent: f64| {
				if sent < 60.0 {
					sent
				} else {
					60.0 + (sent - 60.0) * after
				}
			};
			let fed = feed(&shape, ppm, 600.0, |_, sent| Some(arrive(sent))).await;
			let (at, err) = fed
				.err
				.unwrap_or_else(|| panic!("{case}: no error, {} dropped", fed.dropped));
			assert!(matches!(err, Error::Drift { .. }), "{case}: {err}");
			// Within a minute and a half of falling behind, once the clock re-acquired behind it.
			assert!(at < 150.0, "{case}: failed {at} s in");
		}
	}

	/// A feed 3 % fast after its upstream skipped media runs ahead held, as a trimmed backlog
	/// draining may, until the skip leaves the rate window; then it fails as one running ahead of
	/// its media. A later timeline forgets the skip at once.
	#[tokio::test(start_paused = true)]
	async fn a_fast_feed_after_a_gap_fails_once_the_gap_is_old() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			..PAIR
		};
		for (case, restart, from, to) in [
			(
				"the gap ages out",
				f64::INFINITY,
				5.0 + RATE_WINDOW,
				5.0 + RATE_WINDOW + 60.0,
			),
			("a restart forgets the gap", 100.0, 100.0, 160.0),
		] {
			let mark = |_, decode: f64| {
				let gap = (5.0..5.1).contains(&decode);
				(Delivered { opens: true, gap }, u64::from(decode >= restart))
			};
			let fed = feed_marked(&shape, -30_000.0, 900.0, |_, sent| Some(sent), mark).await;
			let (at, err) = fed
				.err
				.unwrap_or_else(|| panic!("{case}: no error, {} dropped", fed.dropped));
			assert!(matches!(err, Error::Drift { .. }), "{case}: {err}");
			assert!((from..to).contains(&at), "{case}: failed {at} s in");
		}
	}

	/// A feed that slows for a few seconds now and then, never catching up between, fails on its
	/// second slowdown rather than add latency each time, though it stalled past the delay
	/// between them: the clock re-acquired after that pause, but the timeline did not move.
	#[tokio::test(start_paused = true)]
	async fn a_feed_that_slows_again_fails() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			..PAIR
		};
		let lost = 6.0 * 0.22;
		for (case, stall) in [("slowed twice", 0.0), ("slowed, stalled 3 s and slowed", 3.0)] {
			let arrive = |sent: f64| match sent {
				..60.0 => sent,
				..66.0 => 60.0 + (sent - 60.0) * 1.22,
				..130.0 => sent + lost,
				..200.0 => sent + lost + stall,
				..206.0 => 200.0 + lost + stall + (sent - 200.0) * 1.22,
				_ => sent + 2.0 * lost + stall,
			};
			let fed = feed(&shape, 0.0, 600.0, |_, sent| Some(arrive(sent))).await;
			let (at, err) = fed
				.err
				.unwrap_or_else(|| panic!("{case}: no error, {} dropped", fed.dropped));
			assert!(matches!(err, Error::Drift { .. }), "{case}: {err}");
			assert!(at > 200.0, "{case}: failed {at} s in, before the second slowdown");
		}
	}

	/// Video whose one group never ends, as HEVC refreshed without keyframes, falling further
	/// behind with every frame fails as [`Error::Lag`] once its frames have missed every deadline
	/// for a [`RATE_WINDOW`], though no group boundary comes that a relay could expire its lag at.
	/// The same video at real time plays on.
	#[tokio::test(start_paused = true)]
	async fn a_feed_lagging_in_a_group_that_never_ends_fails() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			tracks: &[1],
		};
		let endless = |_, decode: f64| {
			let opens = decode == 0.0;
			(Delivered { opens, gap: false }, 0)
		};
		for (case, after) in [("82 % of real time after a minute", 1.22), ("real time", 1.0)] {
			let arrive = |sent: f64| match sent {
				..60.0 => sent,
				_ => 60.0 + (sent - 60.0) * after,
			};
			let fed = feed_marked(&shape, 0.0, 900.0, |_, sent| Some(arrive(sent)), endless).await;
			match fed.err {
				Some((at, err)) => {
					assert!(after > 1.0, "{case}: {err} {at} s in");
					assert!(matches!(err, Error::Lag), "{case}: {err}");
					// A rate window of our time after its frames last made a deadline, on the clock
					// re-acquired behind it within a minute and a half of the slowdown.
					let ours = 60.0 + (at - 60.0) * after;
					assert!((660.0..750.0).contains(&ours), "{case}: failed {ours} s in");
				}
				None => {
					assert_eq!(after, 1.0, "{case}: no error, {} dropped", fed.dropped);
					assert_eq!(fed.last, Some(Push::Queued), "{case}: {} dropped", fed.dropped);
				}
			}
		}
	}

	/// A feed at 82 % of real time from a minute in, its video in 200 s groups and a cue sent
	/// ahead of it every second in a group of its own, fails only once the video, furthest
	/// behind, opens its next group: the cue's groups say nothing of the one the video lags in,
	/// which a relay expires only once that track has a successor.
	#[tokio::test(start_paused = true)]
	async fn another_tracks_group_does_not_cross_the_lagging_ones() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			tracks: &[1, 3],
		};
		let arrive = |sent: f64| match sent {
			..60.0 => sent,
			_ => 60.0 + (sent - 60.0) * 1.22,
		};
		let mark = |track, decode: f64| {
			let opens = track == 3 || decode % 200.0 == 0.0;
			(Delivered { opens, gap: false }, 0)
		};
		let fed = feed_marked(
			&shape,
			0.0,
			600.0,
			|track, sent| match track {
				3 => (sent.fract() < 0.05).then(|| arrive(sent) - 0.3),
				_ => Some(arrive(sent)),
			},
			mark,
		)
		.await;
		let (at, err) = fed.err.unwrap_or_else(|| panic!("no error, {} dropped", fed.dropped));
		assert!(matches!(err, Error::Drift { .. }), "{err}");
		assert!((200.0..260.0).contains(&at), "failed {at} s in");
	}

	/// A sparse track, as subtitles through a long silence, that sent once and then, ten minutes
	/// on, sends a burst a stall held, whose first frames are late and the rest on time, drops
	/// what is late and plays on: it never missed every deadline for a [`RATE_WINDOW`].
	#[tokio::test(start_paused = true)]
	async fn a_late_burst_after_a_long_silence_is_no_lag() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			tracks: &[1, 2, 3],
		};
		let fed = feed(&shape, 0.0, 720.0, |track, sent| match (track, sent) {
			(3, ..0.05) => Some(sent),
			(3, 700.0..700.55) => Some(701.2),
			(3, _) => None,
			_ => Some(sent),
		})
		.await;
		assert!(fed.err.is_none(), "{:?}", fed.err);
		assert!(fed.dropped > 0, "nothing of the burst was late");
	}

	/// A feed with a track that sent once, as a cue's, and has been silent since a pause the clock
	/// re-acquired after: its first slowdown still costs latency once, and its second fails.
	#[tokio::test(start_paused = true)]
	async fn a_silent_track_from_before_a_pause_holds_no_feed_back() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			tracks: &[1, 2, 3],
		};
		let lost = 6.0 * 0.22;
		// Paused 3 s at 30 s, then slowed to 82 % for 6 s at 60 s, at 200 s too if `twice`.
		let arrive = |twice: bool, sent: f64| match sent {
			..30.0 => sent,
			..60.0 => sent + 3.0,
			..66.0 => 63.0 + (sent - 60.0) * 1.22,
			..200.0 => sent + 3.0 + lost,
			..206.0 if twice => 203.0 + lost + (sent - 200.0) * 1.22,
			_ if twice => sent + 3.0 + 2.0 * lost,
			_ => sent + 3.0 + lost,
		};
		for twice in [false, true] {
			let fed = feed(&shape, 0.0, 600.0, |track, sent| match track {
				3 => (sent < 0.05).then_some(sent),
				_ => Some(arrive(twice, sent)),
			})
			.await;
			match twice {
				false => {
					assert!(fed.err.is_none(), "{:?}", fed.err);
					assert_eq!(fed.last, Some(Push::Queued), "{} dropped", fed.dropped);
				}
				true => {
					let (at, err) = fed.err.unwrap_or_else(|| panic!("no error, {} dropped", fed.dropped));
					assert!(matches!(err, Error::Drift { .. }), "{err}");
					assert!(at > 200.0, "failed {at} s in, on the first slowdown");
				}
			}
		}
	}

	/// A feed that slows for a few seconds and then carries on at real time, never catching up,
	/// costs latency once: the clock re-acquires behind it and its frames go out again.
	#[tokio::test(start_paused = true)]
	async fn a_feed_that_slowed_once_carries_on_behind() {
		let shape = Shape {
			delay: Duration::from_secs(1),
			..PAIR
		};
		let arrive = |sent: f64| match sent {
			..60.0 => sent,
			..66.0 => 60.0 + (sent - 60.0) * 1.22,
			_ => sent + 6.0 * 0.22,
		};
		let fed = feed(&shape, 0.0, 600.0, |_, sent| Some(arrive(sent))).await;
		assert!(fed.err.is_none(), "{:?}", fed.err);
		assert_eq!(fed.last, Some(Push::Queued), "{} dropped", fed.dropped);
	}

	/// A source on our clock whose latency moves by under half the delay while the export
	/// starts, queueing that builds or a backlog that drains over 5 to 20 s from the first
	/// frame on or once the first rates are measured, and then holds, never fails or drops a
	/// frame through `shape`'s buffer. Its first track (the video) is sent `lead(sent)` ahead
	/// and the rest as they decode.
	async fn start_up_latency_never_fails(shape: &Shape, lead: fn(f64) -> f64) {
		for draining in [false, true] {
			for depth in [0.3, 0.4] {
				for ramp in [5.0, 10.0, 20.0] {
					for from in [0.0, 3.0, 6.0] {
						let fed = feed(shape, 0.0, from + ramp + 120.0, |track, sent| {
							let built = depth * ((sent - from) / ramp).clamp(0.0, 1.0);
							let latency = if draining { depth - built } else { built };
							let lead = if track == 1 { lead(sent) } else { 0.0 };
							Some(sent + latency - lead)
						})
						.await;
						let case = match draining {
							true => format!("{depth} s draining over {ramp} s from {from} s"),
							false => format!("{depth} s building over {ramp} s from {from} s"),
						};
						assert!(fed.err.is_none(), "{case}: {:?}", fed.err);
						assert_eq!(fed.dropped, 0, "{case}");
					}
				}
			}
		}
	}

	/// Read at now, the envelope edge a move in latency ran along goes on past the floors that
	/// hold after it, and would charge the rate for slack no frame lost or gained.
	#[tokio::test(start_paused = true)]
	async fn start_up_latency_never_fails_one_track() {
		start_up_latency_never_fails(&Shape { tracks: &[1], ..FULL }, |_| 0.0).await;
	}

	/// The same on `just test ts --full`'s shape: video sent up to 0.65 s ahead, wandering
	/// with how full the encoder's buffer is, beside two audio tracks sent as they decode.
	#[tokio::test(start_paused = true)]
	async fn start_up_latency_never_fails_a_full_multiplex() {
		start_up_latency_never_fails(&FULL, |sent| 0.5 + 0.15 * (sent * std::f64::consts::TAU / 7.0).sin()).await;
	}

	/// A stall shorter than half [`RATE_WINDOW`] drops what it made late and recovers, even
	/// early, when only a few floors were measured before it.
	#[tokio::test(start_paused = true)]
	async fn a_stall_drops_late_frames_and_recovers() {
		for at in [5.0, 9.0, 1_200.0] {
			for length in [3.0, 10.0, 60.0, 290.0] {
				let stall = at..at + length;
				let fed = feed(&PAIR, 0.0, at + length + 30.0, |track, sent| {
					(track == 1).then_some(if stall.contains(&sent) { stall.end } else { sent })
				})
				.await;
				assert!(fed.err.is_none(), "{length} s stall at {at} s: {:?}", fed.err);
				assert!(fed.dropped > 0, "{length} s stall at {at} s: nothing dropped");
				assert_eq!(fed.last, Some(Push::Queued), "{length} s stall at {at} s");
			}
		}
	}

	/// What [`unmarked`] saw.
	struct Stepped {
		err: Option<Error>,
		dropped: u64,
		/// Each frame's generation, in the order they went out.
		out: Vec<u64>,
		/// The clock's drift just before the step, and at the end.
		before: f64,
		after: f64,
	}

	/// Feed `secs` of 10 fps frames of `shape`'s tracks through its buffer from a source on our
	/// clock, each sent as it decodes with a few ms of jitter that changes every steering step,
	/// whose timeline steps by `step` seconds at `at` s with no restart marker.
	async fn unmarked(shape: &Shape, at: f64, step: f64, secs: f64) -> Stepped {
		// Where the timeline starts, so a step back stays on it.
		const BASE: f64 = 20_000.0;
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let mut buffer = Buffer::new(shape.delay);
		buffer.expect(shape.tracks.iter().copied());
		let mut stepped = Stepped {
			err: None,
			dropped: 0,
			out: Vec::new(),
			before: 0.0,
			after: 0.0,
		};
		for k in 0..(secs * 10.0) as u64 {
			let sent = k as f64 / 10.0;
			let jitter = ((k / 20) * 3) % 5;
			let arrived = start.saturating_add(Duration::from_secs_f64(sent + jitter as f64 * 0.002));
			clock.advance(arrived.max(clock.now()));
			if sent < at {
				stepped.before = buffer.clock.map_or(0.0, |clock| clock.drift);
			}
			let decode = BASE + sent + if sent >= at { step } else { 0.0 };
			for &track in shape.tracks {
				let frame = Arrival {
					arrived,
					read: arrived,
					deadline_floor: None,
					decode: Timestamp::from_micros((decode * 1e6).round() as u64)
						.unwrap()
						.try_into()
						.unwrap(),
					restart: 0,
					sync: true,
					leading: false,
					bytes: 0,
					delivered: Delivered::default(),
					item: "v",
				};
				if let Err(err) = buffer.push(track, frame) {
					stepped.err = Some(err);
					return stepped;
				}
			}
			stepped
				.out
				.extend(released(&mut buffer).into_iter().map(|(_, generation)| generation));
		}
		stepped.dropped = buffer.dropped();
		stepped.after = buffer.clock.map_or(0.0, |clock| clock.drift);
		stepped
	}

	/// A timeline that steps with no marker, as a changeover between two encoders whose clocks
	/// started hours apart, by more than the delay absorbs, either way, before the rate window
	/// fills or once it has, re-acquires the clock instead of reading the step as drift: one
	/// new generation, nothing dropped, every frame out, and the step never swings the drift
	/// further than the slew limit allows over the time that passed.
	#[tokio::test(start_paused = true)]
	async fn an_unmarked_step_reacquires_the_clock() {
		for at in [30.0, 1_200.0] {
			for step in [16_844.5, -16_844.5, 2.0, -2.0] {
				let secs = at + 60.0;
				let run = unmarked(&PAIR, at, step, secs).await;
				let case = format!("{step:+} s step at {at} s");
				assert!(run.err.is_none(), "{case}: {:?}", run.err);
				assert_eq!(run.dropped, 0, "{case}");
				assert!(run.out.is_sorted(), "{case}: a generation went out after the next");
				assert_eq!(run.out.last(), Some(&1), "{case}: no single new generation");
				// What is still held at the end goes out within a delay.
				let held = (PAIR.delay.as_secs_f64() * 10.0).ceil() as usize + 1;
				let pushed = (secs * 10.0) as usize * PAIR.tracks.len();
				assert!(
					run.out.len() + held * PAIR.tracks.len() >= pushed,
					"{case}: {} of {pushed} went out",
					run.out.len()
				);
				let swing = (run.after - run.before).abs();
				assert!(
					swing <= MAX_SLEW * (secs - at) * (1.0 + 1e-9),
					"{case}: the drift swung {} ppm",
					swing * 1e6
				);
			}
		}
	}

	/// What [`lagged`] saw.
	pub(super) struct Lagged {
		err: Option<Error>,
		dropped: u64,
		/// The source's rate the buffer measured at the end.
		drift: Option<f64>,
		/// Each frame's generation, in the order they went out.
		out: Vec<u64>,
		pushed: usize,
		/// The source's rate the buffer measured as each frame arrived, in ppm, with when it
		/// arrived, in seconds.
		rates: Vec<(f64, f64)>,
		/// The frames that went out decoding before their track's last in its generation.
		backward: usize,
	}

	/// Let go of every frame due by now into `run`, `last` holding each track's last out.
	fn take(buffer: &mut Buffer<u16, &'static str>, run: &mut Lagged, last: &mut BTreeMap<u16, (u64, Decode)>) {
		let waiter = kio::Waiter::noop();
		while let Poll::Ready(next) = buffer.poll_next(&waiter) {
			let ready = match next {
				Ok(ready) => ready,
				Err(err) => {
					run.err = run.err.take().or(Some(err));
					return;
				}
			};
			let behind = (last.get(&ready.track))
				.is_some_and(|&(generation, decode)| generation == ready.generation && ready.decode < decode);
			run.backward += usize::from(behind);
			last.insert(ready.track, (ready.generation, ready.decode));
			run.out.push(ready.generation);
		}
	}

	/// The buffer [`lagged`] runs: a 2 s delay, as `moq export ts --passthrough --delay 2s`.
	const LAGGED: Duration = Duration::from_secs(2);

	/// Feed `secs` of 10 fps frames of two tracks through a [`LAGGED`] buffer from a source whose
	/// clock runs `ppm` slower than ours, each sent as it decodes with a few ms of jitter that
	/// changes every steering step and reaching us `lag(sent)` seconds later. Output is polled
	/// whenever a frame falls due or an acquisition ends, as the caller's timer would.
	async fn lagged(ppm: f64, secs: f64, lag: impl Fn(f64) -> f64) -> Lagged {
		stepped(ppm, secs, |_, sent| lag(sent), |_, _| 0.0).await
	}

	/// [`lagged`], with each track's frames reaching us `lag(track, sent)` seconds after they
	/// were sent and decoding `step(track, sent)` seconds past their slot, as a source that
	/// steps its timeline with no marker. A track's frames arrive in the order they were sent,
	/// a frame behind a lag no earlier than the one before it, and are read as they arrive.
	async fn stepped(ppm: f64, secs: f64, lag: impl Fn(u16, f64) -> f64, step: impl Fn(u16, f64) -> f64) -> Lagged {
		paced(LAGGED, 10.0, ppm, secs, lag, step).await
	}

	/// [`stepped`], through a buffer holding `delay`, with `fps` frames a second of each track.
	pub(super) async fn paced(
		delay: Duration,
		fps: f64,
		ppm: f64,
		secs: f64,
		lag: impl Fn(u16, f64) -> f64,
		step: impl Fn(u16, f64) -> f64,
	) -> Lagged {
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let mut buffer = Buffer::new(delay);
		buffer.expect([1, 2]);
		let mut run = Lagged {
			err: None,
			dropped: 0,
			drift: None,
			out: Vec::new(),
			pushed: 0,
			rates: Vec::new(),
			backward: 0,
		};
		let mut out = BTreeMap::new();
		let mut frames: Vec<(Instant, u16, Decode)> = Vec::new();
		let mut sent_last = [start; 2];
		for k in 0..(secs * fps) as u64 {
			let decode = k as f64 / fps;
			let sent = decode * (1.0 + ppm * 1e-6);
			let jitter = (((decode / 2.0) as u64) * 3) % 5;
			for (last, track) in sent_last.iter_mut().zip([1, 2]) {
				let at = sent + lag(track, sent) + jitter as f64 * 0.002;
				let arrived = start.saturating_add(Duration::from_secs_f64(at)).max(*last);
				*last = arrived;
				let decode = Decode::from_nanos(((decode + step(track, sent)) * 1e9).round() as i128);
				frames.push((arrived, track, decode));
			}
		}
		frames.sort_by_key(|(arrived, ..)| *arrived);
		for (arrived, track, decode) in frames {
			while let Some(due) = buffer.next_deadline().filter(|due| *due < arrived) {
				clock.advance(due.max(clock.now()));
				take(&mut buffer, &mut run, &mut out);
			}
			if run.err.is_some() {
				return run;
			}
			clock.advance(arrived.max(clock.now()));
			let frame = Arrival {
				arrived,
				read: arrived,
				decode,
				restart: 0,
				sync: true,
				leading: false,
				bytes: 0,
				deadline_floor: None,
				delivered: Delivered {
					opens: true,
					gap: false,
				},
				item: "v",
			};
			if let Err(err) = buffer.push(track, frame) {
				run.err = Some(err);
				return run;
			}
			run.pushed += 1;
			if let Some(rate) = buffer.drift() {
				run.rates.push((since(start, arrived) as f64 / 1e9, rate * 1e6));
			}
			take(&mut buffer, &mut run, &mut out);
		}
		// The source closes: the caller polls on until nothing is left to fall due.
		while let Some(due) = buffer.next_deadline()
			&& run.err.is_none()
		{
			clock.advance(due.max(clock.now()));
			take(&mut buffer, &mut run, &mut out);
		}
		run.dropped = buffer.dropped();
		run.drift = buffer.drift();
		run
	}

	/// Asserts `run` neither failed nor dropped a frame, went out in generations up to `last` in
	/// turn, and let go of everything but what is still within the delay at the end.
	fn assert_carried_on(run: &Lagged, last: u64, case: &str) {
		assert!(run.err.is_none(), "{case}: {:?}", run.err);
		assert_eq!(run.dropped, 0, "{case}");
		assert!(run.out.is_sorted(), "{case}: a generation went out after the next");
		assert_eq!(run.backward, 0, "{case}: frames went out of decode order");
		assert_eq!(run.out.last(), Some(&last), "{case}");
		let held = 2 * ((LAGGED.as_secs_f64() * 10.0).ceil() as usize + 1);
		assert!(
			run.out.len() + held >= run.pushed,
			"{case}: {} of {} went out",
			run.out.len(),
			run.pushed
		);
	}

	/// A source that pauses and resumes where it stopped, as a playout server or a stalled
	/// encoder does, has every later frame reach us the pause behind its slot. A pause the delay
	/// absorbs keeps the clock and the output unbroken; one past it re-acquires the clock once,
	/// a delay behind the frames after it, so the output pauses where the source did. Neither
	/// drops a frame nor reads the lag as drift, whether the export has run 7.5 s, with a few
	/// floors fitted, or 120 s, and with the source's clock on ours or 25 ppm either side.
	#[tokio::test(start_paused = true)]
	async fn a_paused_source_carries_on() {
		for at in [7.5, 120.0] {
			for (pause, last) in [(1.0, 0), (2.5, 1)] {
				for ppm in [0.0, 25.0, -25.0] {
					let secs = at + RATE_WINDOW / 2.0 + RATE_WINDOW;
					let run = lagged(ppm, secs, |sent| if sent >= at { pause } else { 0.0 }).await;
					let case = format!("{pause} s pause at {at} s, {ppm} ppm");
					assert_carried_on(&run, last, &case);
					let drift = run.drift.expect("a measurement") * 1e6;
					assert!((drift + ppm).abs() < 1.0, "{case}: measured {drift} ppm");
				}
			}
		}
	}

	/// A source that sends each group whole once it is encoded, as fMP4 with one fragment per
	/// GOP, has each group's first frame reach us a group behind the last one before it. That is
	/// its steady arrival, not a step: the clock still follows the source's rate, and nothing drops.
	#[tokio::test(start_paused = true)]
	async fn a_bursty_source_is_steered() {
		for gop in [1.0, 1.5] {
			for ppm in [25.0, -25.0] {
				// Each group goes out on the source's clock as the next one starts.
				let rate = 1.0 + ppm * 1e-6;
				let burst = |_, sent: f64| ((sent / rate / gop).floor() + 1.0) * gop * rate - sent;
				let run = stepped(ppm, RATE_WINDOW * 1.5, burst, |_, _| 0.0).await;
				let case = format!("a {gop} s group per burst, {ppm} ppm");
				let held = LAGGED + Duration::from_secs_f64(gop);
				assert_recovered(&run, held, 10.0, 0, 0, &case);
				let drift = run.drift.expect("a measurement") * 1e6;
				assert!((drift + ppm).abs() < 1.0, "{case}: measured {drift} ppm");
			}
		}
	}

	/// A 1.1 s stall that then drains 10 % faster than the media lags no frame past its
	/// deadline: the output goes out unbroken on the clock it had.
	#[tokio::test(start_paused = true)]
	async fn a_stall_that_drains_keeps_the_clock() {
		for at in [7.5, 120.0] {
			for ppm in [0.0, 25.0, -25.0] {
				let run = lagged(ppm, at + 400.0, |sent| match sent >= at {
					true => (1.1 - (sent - at) / 11.0).max(0.0),
					false => 0.0,
				})
				.await;
				assert_carried_on(&run, 0, &format!("stall at {at} s, {ppm} ppm"));
			}
		}
	}

	/// A source that falls a delay further behind again before the clock it was re-acquired on
	/// has steered once is not one a re-acquisition fixes: the push fails, so a supervisor
	/// restarts the export, rather than drop every frame.
	#[tokio::test(start_paused = true)]
	async fn a_lag_the_resync_does_not_fix_fails() {
		let run = lagged(0.0, 60.0, |sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if sent < 21.0 => 2.5,
			_ => 5.0,
		})
		.await;
		assert!(matches!(run.err, Some(Error::Lag)), "{:?}", run.err);
	}

	/// A feed stalled past the delay that resumes at 90 % of its media's pace falls further
	/// behind with every frame. No hold reads it as a pause, and settling each back on the clock
	/// would drop every frame without end: the export fails instead.
	#[tokio::test(start_paused = true)]
	async fn a_lag_that_keeps_growing_fails() {
		for ppm in [0.0, 25.0, -25.0] {
			let run = lagged(ppm, 120.0, |sent| match sent >= 20.0 {
				true => 2.5 + (sent - 20.0) / 9.0,
				false => 0.0,
			})
			.await;
			assert!(
				matches!(run.err, Some(Error::Lag)),
				"{ppm} ppm: {:?}, {} dropped",
				run.err,
				run.dropped
			);
		}
	}

	/// A stall past the delay whose backlog first comes through at 90 % of the media's pace for
	/// one hold, then all at once, falls behind through that hold only: it drops what it made
	/// late and carries on on its clock.
	#[tokio::test(start_paused = true)]
	async fn a_lag_that_grows_once_carries_on() {
		let run = lagged(0.0, 120.0, |sent| match sent {
			_ if (20.0..22.5).contains(&sent) => 2.5 + (sent - 20.0) / 9.0,
			_ => 0.0,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 0, 2 * 10 * 6, "a lag that grows once");
	}

	/// The same growing lag on one track while the other stays on time: the on-time track's
	/// steering does not clear the lagging track's growth, so the export still fails.
	#[tokio::test(start_paused = true)]
	async fn a_lag_that_keeps_growing_on_one_track_fails() {
		let delay = Duration::from_secs(3);
		let run = paced(
			delay,
			10.0,
			0.0,
			120.0,
			|track, sent| match track == 1 && sent >= 20.0 {
				true => 4.0 + (sent - 20.0) / 9.0,
				false => 0.0,
			},
			|_, _| 0.0,
		)
		.await;
		assert!(
			matches!(run.err, Some(Error::Lag)),
			"{:?}, {} dropped",
			run.err,
			run.dropped
		);
		// Within a few growing holds: before 30 s of media went in.
		assert!(run.pushed < 2 * 10 * 30, "failed only after {} frames", run.pushed);
	}

	/// A path congested for 2 s of every 20 behind a drop-tail queue holding two delays, as
	/// `ts-recovery`'s bottleneck: each burst's lag grows through several 500 ms holds in a
	/// row, then drains. That is congestion, not a source falling behind without end: each
	/// burst drops what it made late and the export carries on on its clock.
	#[tokio::test(start_paused = true)]
	async fn a_lag_growing_through_a_congestion_burst_carries_on() {
		let delay = Duration::from_millis(500);
		let run = paced(
			delay,
			10.0,
			0.0,
			120.0,
			|_, sent| {
				let into = sent % 20.0;
				match into {
					_ if !(17.0..21.0).contains(&into) => 0.0,
					// A keyframe's burst fills the queue past the delay at once, and then only
					// half the media's pace gets through.
					_ if into < 19.0 => 0.6 + (into - 17.0) * 0.5,
					// Then it drains at twice the media's pace.
					_ => (1.6 - (into - 19.0)).max(0.0),
				}
			},
			|_, _| 0.0,
		)
		.await;
		assert!(run.err.is_none(), "{:?}, {} dropped", run.err, run.dropped);
		assert!(run.dropped > 0, "the congestion dropped nothing");
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert!(run.out.is_sorted(), "a generation went out after the next");
		let held = 2 * ((delay.as_secs_f64() * 10.0).ceil() as usize + 1);
		assert!(run.out.len() + held + run.dropped as usize >= run.pushed);
	}

	/// A video track sent latest grows its lag through one hold, then a lone late frame opens
	/// another and the path goes silent for longer than the delay before its backlog drains,
	/// while audio, sent further ahead, keeps arriving behind a lag of its own yet on time. The
	/// lone frame shows the track's cadence from its last frame, not from the one before the
	/// suspected step, so the hold is a stall that drops what it made late, not a pause the
	/// clock re-acquires on.
	#[tokio::test(start_paused = true)]
	async fn a_lone_late_frame_behind_a_suspected_lag_stalls() {
		let run = paced(
			Duration::from_millis(500),
			25.0,
			0.0,
			30.0,
			|track, sent| match (track, sent) {
				(1, _) if sent < 20.0 => 0.3,
				// One hold sees the lag grow.
				(1, _) if sent < 20.34 => 0.9 + (sent - 20.0) * 0.5,
				// The lone frame, just after that hold ends, then nothing until the backlog
				// drains at 22.2 s.
				(1, _) if sent < 20.38 => 1.06,
				(1, _) => (22.2 - sent).max(0.3),
				(_, _) if (20.0..23.0).contains(&sent) => 0.3,
				_ => 0.0,
			},
			|_, _| 0.0,
		)
		.await;
		assert!(run.err.is_none(), "{:?}, {} dropped", run.err, run.dropped);
		assert!(run.dropped > 0, "the congestion dropped nothing");
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert!(
			run.out.iter().all(|&generation| generation == 0),
			"a stall re-acquired the clock"
		);
	}

	/// The same 500 ms delay under a feed that resumes at 90 % of its media's pace: its lag
	/// grows on past any congestion burst, and the export still fails.
	#[tokio::test(start_paused = true)]
	async fn a_lag_that_keeps_growing_fails_at_a_small_delay() {
		let run = paced(
			Duration::from_millis(500),
			10.0,
			0.0,
			120.0,
			|_, sent| match sent >= 20.0 {
				true => 0.75 + (sent - 20.0) / 9.0,
				false => 0.0,
			},
			|_, _| 0.0,
		)
		.await;
		assert!(
			matches!(run.err, Some(Error::Lag)),
			"{:?}, {} dropped",
			run.err,
			run.dropped
		);
		assert!(run.pushed < 2 * 10 * 30, "failed only after {} frames", run.pushed);
	}

	/// A lag that grows through one hold, then skips 1 s of media to come back within the
	/// delay, still lags 1.8 s. That lag lasts until it is rebased as the source's new phase,
	/// which ends the suspicion and the growth it saw with it. A growing stall long after that
	/// is the first in a row: it drops what it made late rather than fail.
	#[tokio::test(start_paused = true)]
	async fn a_rebased_lag_forgets_its_growth() {
		let run = stepped(
			0.0,
			341.5,
			|_, sent| match sent {
				_ if sent < 20.0 => 0.0,
				// Growing until the hold it opened ends, 2 s after the first late frame.
				_ if sent < 21.8 => 2.5 + (sent - 20.0) / 9.0,
				_ if sent < 340.0 => 2.8,
				_ => 3.8 + (sent - 340.0) / 9.0,
			},
			|_, sent| if sent >= 21.8 { 1.0 } else { 0.0 },
		)
		.await;
		assert!(run.err.is_none(), "{:?}, {} dropped", run.err, run.dropped);
		assert!(run.dropped > 0, "the growing stalls dropped nothing");
	}

	/// A lag that grows through one hold on one track, which then falls silent for longer
	/// than a [`STEER`] while the other keeps sending, and comes back within the delay. The
	/// silence ends the suspicion and the growth it saw. A growing stall on that track later
	/// is the first in a row: it drops what it made late rather than fail.
	#[tokio::test(start_paused = true)]
	async fn a_silenced_lag_forgets_its_growth() {
		let run = paced(
			LAGGED,
			10.0,
			0.0,
			41.5,
			|track, sent| match (track, sent) {
				(2, _) => 0.0,
				_ if sent < 20.0 => 0.0,
				_ if sent < 21.8 => 2.5 + (sent - 20.0) / 9.0,
				// Its next frame reaches us 2.4 s after the last held, 3.6 s of media later.
				_ if sent < 40.0 => 5.0,
				_ => 7.5 + (sent - 40.0) / 9.0,
			},
			|track, sent| match track == 1 && sent >= 21.8 {
				true => 3.5,
				false => 0.0,
			},
		)
		.await;
		assert!(run.err.is_none(), "{:?}, {} dropped", run.err, run.dropped);
		assert!(run.dropped > 0, "the growing stalls dropped nothing");
	}

	/// The same lag, from a source that closes before the hold it opens is judged: the poll
	/// that proves it fails, rather than the export ending clean on the frames it dropped.
	#[tokio::test(start_paused = true)]
	async fn a_lag_proven_after_the_source_closes_fails() {
		let run = lagged(0.0, 22.5, |sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if sent < 21.0 => 2.5,
			_ => 5.0,
		})
		.await;
		assert!(matches!(run.err, Some(Error::Lag)), "{:?}", run.err);
		assert_eq!(run.pushed, 2 * 225, "every frame was pushed before the lag was proven");
	}

	/// A source that resumes past the delay with one track stepped forward and the other still
	/// on the old timeline for 3 s opens one generation on the new timeline: the late frames of
	/// the old one anchor nothing, so the output goes on a delay behind the frames after the
	/// pause, and only the old timeline's frames from the pause until the step drop.
	#[tokio::test(start_paused = true)]
	async fn a_step_across_a_pause_anchors_on_the_new_timeline() {
		let run = stepped(
			0.0,
			60.0,
			|_, sent| if sent >= 20.0 { 2.5 } else { 0.0 },
			|track, sent| match (track, sent) {
				(2, _) if sent >= 20.0 => 100.0,
				_ if sent >= 23.0 => 100.0,
				_ => 0.0,
			},
		)
		.await;
		assert!(run.err.is_none(), "{:?}", run.err);
		assert!(run.dropped <= 30, "{} dropped", run.dropped);
		assert!(run.out.is_sorted(), "a generation went out after the next");
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert_eq!(run.out.last(), Some(&1));
		let held = 2 * ((LAGGED.as_secs_f64() * 10.0).ceil() as usize + 1);
		assert!(
			run.out.len() + held + run.dropped as usize >= run.pushed,
			"{} of {} went out",
			run.out.len(),
			run.pushed
		);
	}

	/// A source that resumes past the delay with every track stepped forward from its second
	/// frame after the pause opens one generation on the new timeline, though the tracks that
	/// step are the ones the late frames hold: only the frames across the pause drop.
	#[tokio::test(start_paused = true)]
	async fn a_step_on_a_held_track_anchors_on_the_new_timeline() {
		let run = stepped(
			0.0,
			60.0,
			|_, sent| if sent >= 20.0 { 2.5 } else { 0.0 },
			|_, sent| if sent >= 20.05 { 100.0 } else { 0.0 },
		)
		.await;
		assert!(run.err.is_none(), "{:?}", run.err);
		assert!(run.dropped <= 2, "{} dropped", run.dropped);
		assert!(run.out.is_sorted(), "a generation went out after the next");
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert_eq!(run.out.last(), Some(&1));
		let held = 2 * ((LAGGED.as_secs_f64() * 10.0).ceil() as usize + 1);
		assert!(
			run.out.len() + held + run.dropped as usize >= run.pushed,
			"{} of {} went out",
			run.out.len(),
			run.pushed
		);
	}

	/// A source that resumes past the delay and, once it has flowed long enough to read as
	/// paused, steps one track back 1.7 s: the step settles the held frames on a new clock, where
	/// the stepped frame would make its deadline, and still opens a generation of its own, so no
	/// frame goes out behind one decoding later.
	#[tokio::test(start_paused = true)]
	async fn a_step_back_behind_a_held_lag_opens_a_generation() {
		let run = stepped(
			0.0,
			60.0,
			|_, sent| if sent >= 20.0 { 2.5 } else { 0.0 },
			|track, sent| if track == 1 && sent >= 20.65 { -1.7 } else { 0.0 },
		)
		.await;
		assert!(run.err.is_none(), "{:?}", run.err);
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert!(run.out.is_sorted(), "a generation went out after the next");
		assert_eq!(run.dropped, 0);
		assert_eq!(run.out.last(), Some(&2));
	}

	/// A source that resumes past the delay and sends one frame 150 ms behind its slot, so it
	/// decodes before the last frame held of its track though after its last on the clock:
	/// the step is judged from the frame held, and no frame goes out behind one decoding later.
	#[tokio::test(start_paused = true)]
	async fn a_step_back_among_held_frames_opens_a_generation() {
		let run = stepped(
			0.0,
			60.0,
			|_, sent| if sent >= 20.0 { 2.5 } else { 0.0 },
			|track, sent| {
				if track == 1 && (20.65..20.75).contains(&sent) {
					-0.15
				} else {
					0.0
				}
			},
		)
		.await;
		assert!(run.err.is_none(), "{:?}", run.err);
		assert_eq!(run.backward, 0, "frames went out of decode order");
		assert!(run.out.is_sorted(), "a generation went out after the next");
	}

	/// A lag on the steady track that clears just before its own frames have lagged half the
	/// window, while the other track's, a second ahead of them in decode time, have passed it,
	/// leaves its floors where they were: a suspicion's age is its own track's.
	#[tokio::test(start_paused = true)]
	async fn a_suspicion_ages_on_its_own_frames() {
		let at = 20.0;
		let clears = at + RATE_WINDOW / 2.0 - 0.5;
		let run = stepped(
			0.0,
			clears + RATE_WINDOW,
			|track, sent| match track {
				1 if (at..clears).contains(&sent) => 1.0,
				1 => 0.0,
				_ => 0.2 * (1.0 + (sent * std::f64::consts::TAU / 97.0).sin()),
			},
			|_, _| 0.0,
		)
		.await;
		assert_carried_on(&run, 0, "a lag clearing at the half window");
		let worst = (run.rates.iter())
			.filter(|(arrived, _)| *arrived >= clears + 5.0)
			.map(|(_, rate)| rate.abs())
			.fold(0.0, f64::max);
		assert!(worst < 1.0, "measured {worst} ppm after the lag cleared");
	}

	/// A lag one track keeps, beside a spell of lag on the other that the delay absorbs and
	/// that is still on when the first has lasted half the window, moves only the first track's
	/// floors: the second, back on its old phase, leaves no step for the fit to read as drift,
	/// though it is the steady track the rate is fitted on, the first's send-ahead wandering.
	#[tokio::test(start_paused = true)]
	async fn a_spell_beside_a_lasting_lag_keeps_its_floors() {
		let at = 20.0;
		let rebased = at + RATE_WINDOW / 2.0;
		let run = stepped(
			0.0,
			rebased + RATE_WINDOW,
			|track, sent| match track {
				1 => 0.2 * (1.0 + (sent * std::f64::consts::TAU / 97.0).sin()) + if sent >= at { 1.0 } else { 0.0 },
				_ if (rebased - 20.0..rebased + 20.0).contains(&sent) => 1.0,
				_ => 0.0,
			},
			|_, _| 0.0,
		)
		.await;
		assert_carried_on(&run, 0, "a spell beside a lasting lag");
		let worst = (run.rates.iter())
			.filter(|(arrived, _)| *arrived >= rebased)
			.map(|(_, rate)| rate.abs())
			.fold(0.0, f64::max);
		assert!(worst < 1.0, "measured {worst} ppm after the rebase");
	}

	/// A replacement publisher whose clock re-acquired on a lag, once committed, still fails a
	/// lag the re-acquisition did not fix, though the commit renumbers its generations.
	#[tokio::test(start_paused = true)]
	async fn a_committed_resync_fails_a_second_lag() {
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let waiter = kio::Waiter::noop();
		let mut buffer = Buffer::new(LAGGED);
		buffer.push(0u16, arrival(start, 0, "A")).unwrap();
		clock.advance(start.saturating_add(LAGGED));
		assert_eq!(due(&mut buffer), ["A"]);
		buffer.start([1], [1]);
		let base = clock.now();
		let mut committed = false;
		for k in 0..100u64 {
			let sent = k as f64 / 10.0;
			let lag = match sent {
				_ if sent < 3.0 => 0.0,
				_ if sent < 6.0 => 2.5,
				_ => 5.0,
			};
			let arrived = base.saturating_add(Duration::from_secs_f64(sent + lag));
			clock.advance(arrived.max(clock.now()));
			match committed {
				true => {
					while let Poll::Ready(next) = buffer.poll_next(&waiter) {
						if let Err(err) = next {
							assert!(sent >= 6.0, "{sent} s: {err:?}");
							assert!(matches!(err, Error::Lag), "{err:?}");
							return;
						}
					}
				}
				false => {
					while let Poll::Ready(ready) = buffer.poll_pending(&waiter) {
						buffer.hold_pending(ready.expect("no preview error"));
					}
				}
			}
			// The clock re-acquired a delay after the first lagged frame.
			if !committed && sent >= 5.0 {
				let first = buffer.take_pending().pop().expect("the replacement's first frame");
				buffer.commit(first).unwrap();
				committed = true;
			}
			if let Err(err) = buffer.push(1, arrival(arrived, k * 100, "B")) {
				assert!(committed && sent >= 6.0, "{sent} s: {err:?}");
				assert!(matches!(err, Error::Lag), "{err:?}");
				return;
			}
		}
		panic!("the second lag did not fail");
	}

	/// A replacement publisher still previewed, one of whose tracks falls past the delay while
	/// the other stays on time, and that closes before the hold is judged, fails its preview
	/// poll with the lag, and the
	/// handoff is rejected, rather than the replacement reading as one that ended clean.
	#[tokio::test(start_paused = true)]
	async fn a_lag_proven_while_previewing_rejects_the_replacement() {
		let start = kio::clock::now();
		let clock = kio::clock::Deadlines::new(start);
		let _entered = clock.enter();
		let waiter = kio::Waiter::noop();
		let mut buffer = Buffer::new(LAGGED);
		buffer.push(0u16, arrival(start, 0, "A")).unwrap();
		buffer.start([1, 2], [1, 2]);
		let mut failed = None;
		let poll = |buffer: &mut Buffer<u16, &'static str>| loop {
			match buffer.poll_pending(&waiter) {
				Poll::Ready(Ok(_)) => continue,
				Poll::Ready(Err(err)) => break Some(err),
				Poll::Pending => break None,
			}
		};
		// Track 1 falls 2.5 s behind at 20 s; track 2 stays on time through the hold that opens.
		let mut frames: Vec<(Instant, u16, u64)> = [(1, 210u64), (2, 240)]
			.into_iter()
			.flat_map(|(track, end)| {
				(0..end).map(move |k| {
					let lag = if track == 1 && k >= 200 { 2.5 } else { 0.0 };
					let arrived = start.saturating_add(Duration::from_secs_f64(k as f64 / 10.0 + lag));
					(arrived, track, k)
				})
			})
			.collect();
		frames.sort();
		for (arrived, track, k) in frames {
			clock.advance(arrived.max(clock.now()));
			failed = failed.or_else(|| poll(&mut buffer));
			buffer.push(track, arrival(arrived, k * 100, "B")).unwrap();
		}
		// The source closes; the caller polls on.
		for _ in 0..100 {
			clock.advance(clock.now().saturating_add(Duration::from_millis(100)));
			failed = failed.or_else(|| poll(&mut buffer));
		}
		assert!(matches!(failed, Some(Error::Lag)), "{failed:?}");
		assert!(buffer.pending_failed(), "the handoff is rejected");
	}

	/// Asserts `run` neither failed nor went out of order, ended on generation `last`, and
	/// dropped at most `dropped` frames, letting go of every other but what is still within
	/// `held` at the end.
	pub(super) fn assert_recovered(run: &Lagged, held: Duration, fps: f64, last: u64, dropped: u64, case: &str) {
		assert!(run.err.is_none(), "{case}: {:?}", run.err);
		assert!(run.dropped <= dropped, "{case}: {} dropped", run.dropped);
		assert!(run.out.is_sorted(), "{case}: a generation went out after the next");
		assert_eq!(run.backward, 0, "{case}: frames went out of decode order");
		assert_eq!(run.out.last(), Some(&last), "{case}");
		let held = 2 * ((held.as_secs_f64() * fps).ceil() as usize + 1);
		assert!(
			run.out.len() + held + run.dropped as usize >= run.pushed,
			"{case}: {} of {} went out",
			run.out.len(),
			run.pushed
		);
	}

	/// A pause past the delay on a source whose video's send-ahead wanders 300 ms over each
	/// 3 s group, as a VBR encoder's does, still reads as a pause: the clock re-acquires once
	/// and nothing drops.
	#[tokio::test(start_paused = true)]
	async fn a_pause_through_wandering_send_ahead_carries_on() {
		let run = stepped(
			0.0,
			120.0,
			|track, sent| {
				let wander = match track {
					1 => 0.15 * (1.0 - (sent * std::f64::consts::TAU / 3.0).cos()),
					_ => 0.0,
				};
				wander + if sent >= 20.0 { 2.5 } else { 0.0 }
			},
			|_, _| 0.0,
		)
		.await;
		assert_recovered(&run, LAGGED, 10.0, 1, 0, "a pause through wandering send-ahead");
	}

	/// A pause between the delay and the delay plus how far ahead a track is sent leaves that
	/// track's frames on time, though they lag the pause as the late track's do: it is the
	/// same pause, so the clock re-acquires and neither track drops.
	#[tokio::test(start_paused = true)]
	async fn a_pause_a_track_sent_ahead_absorbs_carries_on() {
		for (ahead, pause) in [(0.3, 2.2), (0.8, 2.5)] {
			let run = stepped(
				0.0,
				120.0,
				|track, sent| {
					let behind = if track == 1 { ahead } else { 0.0 };
					behind + if sent >= 20.0 { pause } else { 0.0 }
				},
				|_, _| 0.0,
			)
			.await;
			let case = format!("a {pause} s pause, a track {ahead} s ahead");
			let held = LAGGED + Duration::from_secs_f64(ahead);
			assert_recovered(&run, held, 10.0, 1, 0, &case);
		}
	}

	/// A stall past the delay whose backlog drains to a lag it then keeps, still past the delay,
	/// settles back on the clock while it drains, but leaves the lag judged from the frame
	/// before it: the lag it keeps re-acquires the clock, rather than become each track's new
	/// phase and the drift fit's.
	#[tokio::test(start_paused = true)]
	async fn a_lag_a_drained_backlog_keeps_re_acquires() {
		let run = lagged(0.0, 120.0, |sent| match sent >= 20.0 {
			true => (4.0 - 0.5 * (sent - 20.0)).max(2.5),
			false => 0.0,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 1, 2 * 10 * 5, "a lag a drained backlog keeps");
	}

	/// At a 1 s delay, a pause past it reads as one though each keyframe arrives 60 ms behind
	/// its slot, and though the source sends a frame only every 1.25 s, so none follows the
	/// first held before the hold ends.
	#[tokio::test(start_paused = true)]
	async fn a_pause_at_a_short_delay_carries_on() {
		let delay = Duration::from_secs(1);
		let pause = |sent: f64| if sent >= 20.0 { 1.5 } else { 0.0 };
		let keyframes = paced(
			delay,
			10.0,
			0.0,
			120.0,
			|_, sent| {
				pause(sent)
					+ if ((sent * 10.0).round() as u64).is_multiple_of(10) {
						0.06
					} else {
						0.0
					}
			},
			|_, _| 0.0,
		)
		.await;
		assert_recovered(&keyframes, delay, 10.0, 1, 0, "keyframes 60 ms behind");
		let sparse = paced(delay, 0.8, 0.0, 120.0, |_, sent| pause(sent), |_, _| 0.0).await;
		assert_recovered(&sparse, delay, 0.8, 1, 0, "a frame every 1.25 s");
	}

	/// At a 500 ms delay, a pause past it reads as one though the track sent latest joins the
	/// hold the track sent 400 ms ahead of it opened only 100 ms before the hold ends: each track
	/// is judged over the time it was held, not over the hold's.
	#[tokio::test(start_paused = true)]
	async fn a_track_joining_a_hold_late_is_judged_on_its_own_time() {
		let delay = Duration::from_millis(500);
		let run = paced(
			delay,
			10.0,
			0.0,
			120.0,
			|track, sent| if track == 2 { 0.4 } else { 0.0 } + if sent >= 20.0 { 1.0 } else { 0.0 },
			|_, _| 0.0,
		)
		.await;
		let held = delay + Duration::from_millis(400);
		assert_recovered(&run, held, 10.0, 1, 0, "audio joining a hold 400 ms late");
	}

	/// At a 200 ms delay, spikes of 80 ms in arrival more often than each steering step leave
	/// the floors closing, so the clock still measures a source 25 ppm slow.
	#[tokio::test(start_paused = true)]
	async fn spikes_at_a_short_delay_keep_the_clock_steered() {
		let delay = Duration::from_millis(200);
		let run = paced(
			delay,
			10.0,
			25.0,
			600.0,
			|_, sent| if sent % 1.5 < 0.1 { 0.08 } else { 0.0 },
			|_, _| 0.0,
		)
		.await;
		assert_recovered(&run, delay, 10.0, 0, 0, "spikes at a short delay");
		let drift = run.drift.expect("a measurement") * 1e6;
		assert!((drift + 25.0).abs() < 2.0, "measured {drift} ppm");
	}

	/// A network stall past the delay soon after the clock re-acquired on a pause, whose
	/// backlog drains, drops what it made late and carries on: it is not a lag the
	/// re-acquisition did not fix.
	#[tokio::test(start_paused = true)]
	async fn a_stall_after_a_resync_drops_and_carries_on() {
		let run = lagged(0.0, 60.0, |sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if (20.95..21.05).contains(&sent) => 2.5 + 2.3,
			_ => 2.5,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 1, 2 * 10, "a stall after a resync");
	}

	/// A 2.5 s stall whose backlog drains 10 % faster than the media is not a pause, though it
	/// is still past the delay when the hold ends: the clock is kept, and only what the stall
	/// made late drops, rather than re-acquire the clock 2.3 s late and keep that latency.
	#[tokio::test(start_paused = true)]
	async fn a_stall_past_the_delay_that_drains_keeps_the_clock() {
		let run = lagged(0.0, 120.0, |sent| match sent >= 20.0 {
			true => (2.5 - (sent - 20.0) / 11.0).max(0.0),
			false => 0.0,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 0, 2 * 10 * 7, "a stall past the delay that drains");
	}

	/// A pause the delay absorbs, and once its phase is rebased a second that the delay no
	/// longer absorbs, though it alone is short of a step: together they are a lag past the
	/// delay, so the clock re-acquires, rather than drop frames until the drift catches up.
	#[tokio::test(start_paused = true)]
	async fn a_pause_after_an_absorbed_one_re_acquires() {
		let run = lagged(0.0, 480.0, |sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if sent < 400.0 => 1.8,
			_ => 2.2,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 1, 2 * 10, "a pause after an absorbed one");
	}

	/// One track falling past the delay while the other stays on time is a lag no resync of
	/// the shared clock fixes: the push fails, rather than drop that track for good.
	#[tokio::test(start_paused = true)]
	async fn a_lag_on_one_track_fails() {
		let run = stepped(
			0.0,
			60.0,
			|track, sent| if track == 1 && sent >= 20.0 { 2.5 } else { 0.0 },
			|_, _| 0.0,
		)
		.await;
		assert!(matches!(run.err, Some(Error::Lag)), "{:?}", run.err);
	}

	/// A pause the delay absorbs soon after a resync leaves that resync behind once a floor
	/// falls due, so an independent pause past the delay a minute later re-acquires the clock
	/// again rather than fail.
	#[tokio::test(start_paused = true)]
	async fn a_pause_a_minute_after_a_resync_re_acquires() {
		let run = lagged(0.0, 120.0, |sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if sent < 24.0 => 2.5,
			_ if sent < 81.5 => 3.5,
			_ => 6.0,
		})
		.await;
		assert_recovered(&run, LAGGED, 10.0, 2, 2 * 10, "a pause a minute after a resync");
	}

	/// A source within what the clock may follow never fails, though its first frames reached
	/// us late, so the clock was anchored that much late, and each frame jitters a few ms, so
	/// the first floors, a few ms apart over two seconds, measure a rate far past the limit.
	#[tokio::test(start_paused = true)]
	async fn a_late_start_within_the_drift_limit_never_fails() {
		for ppm in [-20.0, 0.0, 20.0] {
			for late in [0.3, 0.45] {
				for phase in 0..5u64 {
					let fed = feed(&PAIR, ppm, 600.0, |track, sent| {
						let jitter = ((sent / 2.0) as u64 * 3 + phase) % 5;
						let late = if sent < 1.0 { late } else { 0.0 };
						(track == 1).then_some(sent + late + jitter as f64 * 0.002)
					})
					.await;
					assert!(
						fed.err.is_none(),
						"{ppm} ppm, {late} s late, phase {phase}: {:?}",
						fed.err
					);
				}
			}
		}
	}

	/// Closing a late start is the clock's own steering, not what the rate cost: hours after
	/// the clock pulled a 450 ms late start shut, a source within the limit does not fail on
	/// a rise in latency long enough to move the measured rate past the limit.
	#[tokio::test(start_paused = true)]
	async fn closing_a_late_start_is_not_charged_to_the_rate() {
		let rise = 14_000.0..14_600.0;
		let fed = feed(&PAIR, 0.0, 16_000.0, |track, sent| {
			let late = match sent {
				_ if sent < 1.0 => 0.45,
				_ if rise.contains(&sent) => 0.04,
				_ => 0.0,
			};
			(track == 1).then_some(sent + late)
		})
		.await;
		assert!(fed.err.is_none(), "{:?}", fed.err);
	}

	/// The track sent latest stopping, as audio sent 700 ms after its video ending first, keeps
	/// the clock: each floor is still measured against that track, by how much earlier than it
	/// the others are sent, rather than leap 700 ms, which would read as a source far faster
	/// than ours. That holds when its last frames were queued 400 ms more on their way, since
	/// a spell of queueing does not move the lead.
	#[tokio::test(start_paused = true)]
	async fn the_track_sent_latest_stopping_keeps_the_clock() {
		for queued in [0.0, 0.4] {
			let fed = feed(&PAIR, 0.0, 300.0, |track, sent| match track {
				1 => Some(sent),
				_ if sent < 56.0 => Some(sent + 0.7),
				_ => (sent < 60.0).then_some(sent + 0.7 + queued),
			})
			.await;
			assert!(fed.err.is_none(), "{queued} s queued: {:?}", fed.err);
			assert_eq!(fed.dropped, 0, "{queued} s queued");
		}
	}

	/// The track sent latest, sent ahead by a lead that wanders as a TS mux's video does with
	/// how full the encoder's buffer is, here by 200 ms over 20 minutes, does not move the rate:
	/// it is measured on the track sent as it decodes, whose slack keeps to its envelope, so a
	/// source within the limit is never out of tolerance and the estimate settles at its rate.
	#[tokio::test(start_paused = true)]
	async fn a_wandering_track_sent_latest_does_not_move_the_rate() {
		for ppm in [-20.0, 0.0, 20.0] {
			let fed = feed(&PAIR, ppm, 3_600.0, |track, sent| match track {
				1 => Some(sent + 0.2 - 0.1 * (sent * std::f64::consts::TAU / 1_200.0).cos()),
				_ => Some(sent),
			})
			.await;
			assert!(fed.err.is_none(), "{ppm} ppm: {:?}", fed.err);
			assert_eq!(fed.dropped, 0, "{ppm} ppm");
			assert_eq!(fed.out_of_tolerance, 0, "{ppm} ppm");
			let drift = fed.drift.expect("a measurement") * 1e6;
			assert!((drift + ppm).abs() < 0.5, "{ppm} ppm: measured {drift} ppm");
		}
	}

	/// A spell of queueing on the steady track, four minutes of 200 ms more, does not hand the
	/// rate to the wandering one: a track's swing is the median of how far its slack lies under
	/// its envelope, which a spell shorter than half the window does not move.
	#[tokio::test(start_paused = true)]
	async fn a_spell_on_the_steady_track_keeps_the_rate_on_it() {
		let spell = 1_500.0..1_740.0;
		for ppm in [-20.0, 0.0, 20.0] {
			let fed = feed(&PAIR, ppm, 2_400.0, |track, sent| match track {
				1 => Some(sent + 0.2 - 0.1 * (sent * std::f64::consts::TAU / 900.0).cos()),
				_ => Some(sent + if spell.contains(&sent) { 0.2 } else { 0.0 }),
			})
			.await;
			assert!(fed.err.is_none(), "{ppm} ppm: {:?}", fed.err);
			let worst = fed
				.rates
				.iter()
				.filter(|(at, _)| *at > RATE_WINDOW + 60.0)
				.map(|(_, rate)| (rate * 1e6 + ppm).abs())
				.fold(0.0, f64::max);
			assert!(worst < 0.5, "{ppm} ppm: measured up to {worst} ppm off");
		}
	}

	/// A joiner is handed its group at once. The clock is anchored on the freshest frame, so
	/// what is older than the delay is dropped without counting as late, and the next group
	/// goes out a delay after it arrived.
	#[tokio::test(start_paused = true)]
	async fn a_joiner_anchors_on_its_freshest_frame() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		let video = |arrived, decode, sync, item| Arrival {
			sync,
			..arrival(arrived, decode, item)
		};
		// Joined 200 ms into a group, twice the delay.
		buffer.push(1, video(start, 0, true, "v0")).unwrap();
		for (decode, item) in [(40, "v40"), (80, "v80"), (120, "v120"), (160, "v160"), (200, "v200")] {
			buffer.push(1, video(start, decode, false, item)).unwrap();
		}
		tokio::time::advance(Duration::from_millis(40)).await;
		let next = start.saturating_add(Duration::from_millis(40));
		buffer.push(1, video(next, 240, true, "v240")).unwrap();
		buffer.push(1, video(next, 280, false, "v280")).unwrap();
		assert!(due(&mut buffer).is_empty());
		// Both frames were available together: v280, not its group's v240, is freshest.
		assert_eq!(buffer.next_deadline(), Some(start.saturating_add(DELAY)));
		tokio::time::advance(Duration::from_millis(60)).await;
		assert_eq!(due(&mut buffer), ["v240"]);
		tokio::time::advance(Duration::from_millis(40)).await;
		assert_eq!(due(&mut buffer), ["v280"]);
		assert_eq!(buffer.dropped(), 0, "trimming the join is not a loss");
		assert_eq!(buffer.trimmed(), 6);
	}

	/// Arrival before the deadline does not rescue an acquisition frame read after it.
	/// Reading exactly at the deadline still keeps it.
	#[tokio::test(start_paused = true)]
	async fn acquisition_drops_timely_arrivals_only_when_read_past_their_deadline() {
		for decode in [99, 100, 101] {
			let start = kio::clock::now();
			let mut buffer = Buffer::new(DELAY);
			tokio::time::advance(DELAY).await;
			let read = kio::clock::now();
			buffer
				.push(
					1,
					Arrival {
						read,
						..arrival(start, decode, "cached")
					},
				)
				.unwrap();
			// This freshest frame puts the cached frame's deadline at start + decode ms.
			buffer.push(1, arrival(read, 200, "fresh")).unwrap();
			tokio::time::advance(DELAY).await;
			let expected = if decode < 100 {
				vec!["fresh"]
			} else {
				vec!["cached", "fresh"]
			};
			assert_eq!(
				due(&mut buffer),
				expected,
				"cached deadline at {decode} ms, read at 100 ms"
			);
			assert_eq!((buffer.dropped(), buffer.trimmed()), (0, u64::from(decode < 100)));
			assert!(buffer.is_empty());
		}
	}

	/// A start group its source cuts short before anything of it went out still goes out, from
	/// its sync frame, ahead of the hole: a path narrower than the media cuts every group, so a
	/// track waiting for a whole one might never start. Nothing is trimmed.
	#[tokio::test(start_paused = true)]
	async fn a_start_group_cut_short_goes_out() {
		for replay in [false, true] {
			let mut buffer = Buffer::new(DELAY);
			if replay {
				buffer = buffer.replay();
			}
			let video = |decode, sync, item| Arrival {
				sync,
				..arrival(kio::clock::now(), decode, item)
			};
			buffer.push(1, video(0, true, "v0")).unwrap();
			tokio::time::advance(Duration::from_millis(40)).await;
			buffer.push(1, video(40, false, "v40")).unwrap();
			// The rest of the group never arrives: the source cuts it short.
			tokio::time::advance(Duration::from_millis(80)).await;
			buffer.push(1, video(120, true, "v120")).unwrap();
			tokio::time::advance(2 * DELAY).await;
			assert_eq!(due(&mut buffer), ["v0", "v40", "v120"], "replay {replay}");
			assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 0), "replay {replay}");
		}
	}

	/// The keyframe a joiner holds while the export starts is read early and passes, while the
	/// rest of its group, read later, is older than the delay. The keyframe goes with them,
	/// rather than out alone ahead of a hole.
	#[tokio::test(start_paused = true)]
	async fn a_join_drops_its_group_whole() {
		let start = Instant::now();
		let mut buffer = Buffer::new(DELAY);
		let video = |arrived, decode, sync, item| Arrival {
			sync,
			..arrival(arrived, decode, item)
		};
		buffer.push(1, video(start, 0, true, "v0")).unwrap();
		tokio::time::advance(Duration::from_millis(250)).await;
		let later = start.saturating_add(Duration::from_millis(250));
		for (decode, sync, item) in [(40, false, "v40"), (80, false, "v80"), (400, true, "v400")] {
			buffer.push(1, video(later, decode, sync, item)).unwrap();
		}
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(due(&mut buffer), ["v400"]);
		assert_eq!((buffer.dropped(), buffer.trimmed()), (0, 3));
	}

	/// A source that sends one track well ahead of its decode time and another just in time
	/// (a TS mux's video and audio) has the clock anchored on the one sent latest, so both
	/// keep the delay: anchored on the video, every audio frame would be late.
	#[tokio::test(start_paused = true)]
	async fn a_joiner_anchors_on_the_track_sent_latest() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		// Video is sent 300 ms ahead of its decode time, audio as it decodes.
		buffer.push(1, arrival(start, 300, "v300")).unwrap();
		tokio::time::advance(Duration::from_millis(20)).await;
		buffer
			.push(2, arrival(start.saturating_add(Duration::from_millis(20)), 20, "a20"))
			.unwrap();
		tokio::time::advance(Duration::from_millis(100)).await;
		assert_eq!(due(&mut buffer), ["a20"], "the audio keeps the delay");
		assert_eq!(
			buffer.next_deadline(),
			Some(start.saturating_add(Duration::from_millis(400)))
		);
		assert!(
			!buffer.full(&1, &kio::Waiter::noop()),
			"acquisition measures the video lead before steering starts"
		);
		assert_eq!(buffer.dropped(), 0);
	}

	/// The acquisition waits to hear from every track it expects, since the silent one may be
	/// the one sent latest, but two delays at most.
	#[tokio::test(start_paused = true)]
	async fn the_acquisition_waits_two_delays_at_most_for_a_silent_track() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		buffer.expect([1, 2]);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		assert_eq!(buffer.next_deadline(), Some(start.saturating_add(2 * DELAY)));
		tokio::time::advance(2 * DELAY).await;
		assert_eq!(due(&mut buffer), ["v0"]);
	}

	/// Frames of one decode time go out by track, even when a steering step between their
	/// pushes put their deadlines a nanosecond apart: the order is the media's, not the
	/// moment each was read.
	#[tokio::test(start_paused = true)]
	async fn a_steering_step_does_not_reorder_a_tie() {
		let start = kio::clock::now();
		let order = |first: (u16, &'static str), second: (u16, &'static str)| {
			let mut buffer = Buffer::new(DELAY).replay();
			buffer.push(1, arrival(start, 0, "v0")).unwrap();
			buffer.push(first.0, arrival(start, 100, first.1)).unwrap();
			buffer.clock.as_mut().unwrap().anchor = buffer
				.clock
				.as_mut()
				.unwrap()
				.anchor
				.saturating_add(Duration::from_nanos(1));
			buffer.push(second.0, arrival(start, 100, second.1)).unwrap();
			buffer
		};
		let mut video_first = order((1, "v100"), (2, "a100"));
		let mut audio_first = order((2, "a100"), (1, "v100"));
		tokio::time::advance(Duration::from_secs(1)).await;
		assert_eq!(due(&mut video_first), ["v0", "v100", "a100"]);
		assert_eq!(due(&mut audio_first), ["v0", "v100", "a100"]);
	}

	/// A frame the acquisition holds that is still in time goes out on time: the
	/// acquisition ends when the first of them falls due rather than drop it.
	#[tokio::test(start_paused = true)]
	async fn the_acquisition_ends_before_a_held_frame_is_due() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY);
		// Joined 60 ms into a group: its keyframe is due 40 ms from now.
		let key = Arrival {
			sync: true,
			..arrival(start, 0, "v0")
		};
		buffer.push(1, key).unwrap();
		buffer
			.push(
				1,
				Arrival {
					sync: false,
					..arrival(start, 60, "v60")
				},
			)
			.unwrap();
		assert_eq!(
			buffer.next_deadline(),
			Some(start.saturating_add(Duration::from_millis(40)))
		);
		tokio::time::advance(Duration::from_millis(40)).await;
		assert_eq!(due(&mut buffer), ["v0"]);
	}

	/// Zero holds nothing: frames read together go out at once in decode order, and a
	/// frame behind the clock still goes out.
	#[tokio::test(start_paused = true)]
	async fn zero_delay_releases_on_arrival() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::ZERO);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		buffer.push(1, arrival(start, 40, "v40")).unwrap();
		buffer.push(2, arrival(start, 20, "a20")).unwrap();
		assert_eq!(due(&mut buffer), ["v0", "a20", "v40"]);

		let late = start.saturating_add(Duration::from_secs(1));
		assert_eq!(buffer.push(2, arrival(late, 40, "a40")).unwrap(), Push::Queued);
		assert_eq!(due(&mut buffer), ["a40"]);
		assert_eq!(buffer.dropped(), 0);
	}

	/// Due output and a future tail each stop reads, while another track and a measured lead
	/// keep their own admission windows.
	#[tokio::test(start_paused = true)]
	async fn admission_respects_due_output_the_future_tail_and_each_tracks_lead() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(DELAY).replay();
		assert!(!buffer.full(&1, &kio::Waiter::noop()));
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		assert!(
			!buffer.full(&1, &kio::Waiter::noop()),
			"a frame inside the delay leaves room to read ahead"
		);
		buffer.push(1, arrival(start, 1, "v1")).unwrap();
		assert!(
			buffer.full(&1, &kio::Waiter::noop()),
			"the tail is beyond the delay though the front is not due"
		);
		assert!(
			!buffer.full(&2, &kio::Waiter::noop()),
			"the future tail only stops its own track"
		);
		buffer.leads.insert(1, Leads::new(0.2));
		assert!(
			!buffer.full(&1, &kio::Waiter::noop()),
			"a track sent ahead keeps its measured lead"
		);
		buffer.push(1, arrival(start, 201, "v201")).unwrap();
		assert!(
			buffer.full(&1, &kio::Waiter::noop()),
			"the tail is beyond the delay and lead"
		);
		tokio::time::advance(DELAY).await;
		assert!(buffer.full(&1, &kio::Waiter::noop()));
		assert!(
			!buffer.full(&2, &kio::Waiter::noop()),
			"another track's due frame does not stop this one"
		);
		assert_eq!(due(&mut buffer), ["v0"]);
		assert!(
			!buffer.full(&1, &kio::Waiter::noop()),
			"time advancing opens room in the admission window"
		);

		let mut buffer = Buffer::new(Duration::ZERO);
		buffer.push(1, arrival(start, 0, "v0")).unwrap();
		assert!(buffer.full(&1, &kio::Waiter::noop()));
	}

	/// A fast track must leave its future backlog in the source beside a real-time track.
	#[tokio::test(start_paused = true)]
	async fn admission_bounds_a_fast_track_beside_an_honest_track() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay();
		let mut next = [0, 0];
		let mut peak = 0;
		for step in 0..6_000 {
			let at = start.saturating_add(Duration::from_millis(step * 20));
			tokio::time::advance(at.saturating_duration_since(kio::clock::now())).await;
			for (key, speed) in [(0, 1), (1, 3)] {
				while next[key] <= step * 20 * speed && !buffer.full(&(key as u16), &kio::Waiter::noop()) {
					buffer.push(key as u16, arrival(at, next[key], "frame")).unwrap();
					next[key] += 20;
				}
			}
			peak = peak.max(buffer.len());
			due(&mut buffer);
		}
		assert!(
			peak <= 54,
			"a 500 ms window at 20 ms/frame plus one lookahead per track: {peak}"
		);
	}
	/// A hold a late frame opens keeps projecting and placing on the clock it holds, which still
	/// releases what made its deadline.
	#[kio::test]
	async fn a_lag_hold_projects_on_the_clock_it_holds() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(2));
		let waiter = kio::Waiter::noop();
		for k in 0..100 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			buffer.push(1, arrival(at, k * 100, "on time")).unwrap();
			drain(&mut buffer, &waiter);
		}
		let at = start.saturating_add(Duration::from_millis(12_500));
		kio::clock::sleep_until(at).await;
		drain(&mut buffer, &waiter);
		buffer.push(1, arrival(at, 10_000, "late")).unwrap();
		assert!(buffer.provisional(), "the late frame opens a hold");
		let decode = Decode::from_nanos(10_100_000_000);
		assert!(buffer.projected(&1, 0, decode).is_some());
		assert_eq!(buffer.projected(&1, 0, decode), buffer.at(0, decode));
		// A late section, as a SCTE-35 splice, is still placed on that clock for its floor.
		assert_eq!(buffer.placement(&1, 0, decode), buffer.at(0, decode));
	}

	/// A track that crosses a restart after another track opened a generation on it compares
	/// its first frame there with none of the old timeline, whose decode times it rewinds past.
	#[kio::test]
	async fn a_track_crossing_a_restart_suspects_no_lag() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(2));
		buffer.expect([1, 2]);
		let waiter = kio::Waiter::noop();
		for k in 0..200 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			// Video restarts at 10 s; audio stays on the old timeline for 3 s more.
			for (track, crosses) in [(1, 100), (2, 130)] {
				let (restart, decode) = match k {
					_ if k < crosses => (0, k * 100),
					_ => (1, (k - 100) * 100),
				};
				buffer
					.push(track, after(restart, arrival(at, decode, "frame")))
					.unwrap();
				assert!(buffer.steer.suspect.is_empty(), "{k}: track {track} suspected a lag");
			}
			drain(&mut buffer, &waiter);
		}
		assert_eq!(buffer.clock.map(|clock| clock.generation), Some(1));
	}

	/// A pause whose backlog fills the byte budget before a step of its media is read is judged
	/// on what it read, and re-anchors as one that delivered the step does: at `--delay 12s`, a
	/// budget of 2.7 s of media stops reading short of the 3 s step.
	#[kio::test]
	async fn a_pause_that_fills_the_byte_budget_re_acquires() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(12)).with_max_bytes(27_000);
		let waiter = kio::Waiter::noop();
		let frames: Vec<(Instant, u64)> = (0..600)
			.map(|k| {
				let lag = if k < 300 { 0 } else { 12_500 };
				(start.saturating_add(Duration::from_millis(k * 100 + lag)), k * 100)
			})
			.collect();
		let mut next = 0;
		// Read as the export does: a frame once it arrived and the buffer has room for it.
		while let Some(&(arrived, decode)) = frames.get(next) {
			drain(&mut buffer, &waiter);
			let now = kio::clock::now();
			if arrived <= now && !buffer.full(&1, &waiter) {
				let frame = Arrival {
					read: now,
					..sized(arrived, decode, 1_000)
				};
				buffer.push(1, frame).unwrap();
				next += 1;
				continue;
			}
			let wake = [Some(arrived).filter(|arrived| *arrived > now), buffer.next_deadline()];
			kio::clock::sleep_until(wake.into_iter().flatten().min().expect("a wake")).await;
		}
		assert_eq!(
			buffer.clock.map(|clock| clock.generation),
			Some(1),
			"the pause re-acquired"
		);
		assert!(buffer.dropped() <= 1, "{} dropped", buffer.dropped());
	}

	/// A cancel resumes the retired publisher without the lag its last acquisition proved as the
	/// commit settled it: one of its tracks fell past the delay while the other kept sending.
	#[kio::test]
	async fn a_cancel_resumes_without_the_retired_lag() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let waiter = kio::Waiter::noop();
		let mut buffer = Buffer::new(delay);
		buffer.expect([0, 3]);
		buffer.start([1], [1]);
		let mut first = None;
		for k in 0..113u64 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			drain(&mut buffer, &waiter);
			while let Poll::Ready(ready) = buffer.poll_pending(&waiter) {
				first = Some(ready.expect("no preview error"));
			}
			// Track 0 falls a second behind from 10 s; track 3 and the replacement stay on time.
			if k < 100 {
				buffer.push(0, arrival(at, k * 100, "A")).unwrap();
			} else if k >= 110 {
				buffer.push(0, arrival(at, (k - 10) * 100, "A late")).unwrap();
			}
			buffer.push(3, arrival(at, k * 100, "C")).unwrap();
			buffer.push(1, arrival(at, k * 100, "B")).unwrap();
		}
		assert!(buffer.provisional(), "the lagged frames are held");
		buffer.commit(first.expect("the replacement's first frame")).unwrap();
		buffer.cancel();
		let at = start.saturating_add(Duration::from_millis(11_300));
		buffer.push(0, arrival(at, 10_300, "A resumed")).unwrap();
	}

	/// A hold whose fresher frames a deadline floor keeps on time ends as the first of them falls
	/// due and settles on the clock it held, as one whose frames land back on it does.
	#[kio::test]
	async fn a_hold_on_floored_frames_settles() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(2));
		let waiter = kio::Waiter::noop();
		for k in 0..130 {
			let at = start.saturating_add(Duration::from_millis(k * 100 + if k < 100 { 0 } else { 2_500 }));
			kio::clock::sleep_until(at).await;
			drain(&mut buffer, &waiter);
			let frame = Arrival {
				deadline_floor: (k > 100).then(|| at.saturating_add(Duration::from_millis(100))),
				..arrival(at, k * 100, "frame")
			};
			buffer.push(1, frame).unwrap();
		}
		drain(&mut buffer, &waiter);
		assert_eq!(buffer.clock.map(|clock| clock.generation), Some(0), "the hold settled");
	}

	/// A hold that settles and drops what a stall made late marks the first frame it queues
	/// after them as following a loss, not the next frame read.
	#[kio::test]
	async fn a_settled_hold_marks_the_frame_after_its_drops() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(2));
		let waiter = kio::Waiter::noop();
		for k in 0..100 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			drain(&mut buffer, &waiter);
			buffer.push(1, arrival(at, k * 100, "on time")).unwrap();
		}
		// The stall releases its backlog at once: 10.0 s to 10.4 s miss their deadlines.
		let at = start.saturating_add(Duration::from_millis(12_500));
		kio::clock::sleep_until(at).await;
		drain(&mut buffer, &waiter);
		for k in 100..110 {
			buffer.push(1, arrival(at, k * 100, "backlog")).unwrap();
		}
		assert!(buffer.provisional(), "the late frame opens a hold");
		let mut after = Vec::new();
		for k in 105..110 {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(k * 100 + 2_000))).await;
			while let Poll::Ready(next) = buffer.poll_next(&waiter) {
				let ready = next.expect("no poll error");
				after.push((ready.decode, ready.place.after_loss));
			}
		}
		let first = Decode::from_nanos(10_500_000_000);
		assert_eq!(buffer.dropped(), 5);
		assert_eq!(
			after.first(),
			Some(&(first, true)),
			"the frame after the drops follows a loss"
		);
		assert!(after[1..].iter().all(|(_, lost)| !lost), "{after:?}");
	}

	/// A forgotten track leaves no suspicion of its own to judge the next track of its key by.
	#[kio::test]
	async fn forgetting_a_track_forgets_its_suspicion() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(1));
		buffer.expect([1, 2]);
		let waiter = kio::Waiter::noop();
		for k in 0..112 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			drain(&mut buffer, &waiter);
			match k {
				..100 => {
					buffer.push(1, arrival(at, k * 100, "on time")).unwrap();
				}
				106 => {
					buffer.push(1, arrival(at, 10_000, "lagged")).unwrap();
				}
				_ => {}
			}
			buffer.push(2, arrival(at, k * 100, "other")).unwrap();
		}
		assert!(buffer.steer.suspect.contains_key(&1), "the lagged frame is suspected");
		assert!(!buffer.holds(&1));
		buffer.forget(&1);
		assert!(!buffer.steer.suspect.contains_key(&1));
	}

	/// A catalog swapping one rendition for another under a new name every 2 s, each forgotten
	/// once it drains, leaves no record of when a forgotten one opened a group, so what the buffer
	/// keeps of them does not grow with the swaps.
	#[kio::test]
	async fn swapping_renditions_keeps_no_group_of_a_forgotten_one() {
		let start = kio::clock::now();
		let mut buffer = Buffer::new(Duration::from_secs(1));
		let waiter = kio::Waiter::noop();
		let opening = |arrival: Arrival<&'static str>| Arrival {
			delivered: Delivered {
				opens: true,
				gap: false,
			},
			..arrival
		};
		let mut retired = Vec::new();
		for k in 0..400u64 {
			let at = start.saturating_add(Duration::from_millis(k * 100));
			kio::clock::sleep_until(at).await;
			drain(&mut buffer, &waiter);
			retired.retain(|rendition| match buffer.holds(rendition) {
				true => true,
				false => {
					buffer.forget(rendition);
					false
				}
			});
			let rendition = 2 + (k / 20) as u16;
			if k % 20 == 0 && k > 0 {
				retired.push(rendition - 1);
			}
			buffer.push(1, opening(arrival(at, k * 100, "audio"))).unwrap();
			buffer.push(rendition, opening(arrival(at, k * 100, "video"))).unwrap();
		}
		assert!(retired.is_empty(), "{retired:?} still held");
		let kept: Vec<u16> = buffer.opened.keys().copied().collect();
		assert_eq!(kept, [1, 21], "the renditions it remembers");
	}

	/// A sparse future frame reopens input before the frame itself is due.
	#[kio::test]
	async fn admission_wakes_when_a_future_tail_enters_the_window() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay();
		buffer.push(1, arrival(start, 0, "first")).unwrap();
		buffer.push(1, arrival(start, 1_500, "future")).unwrap();
		kio::clock::sleep(delay).await;
		assert_eq!(due(&mut buffer), ["first"]);
		let reopened = kio::wait(|waiter| {
			loop {
				if !buffer.full(&1, waiter) {
					return Poll::Ready(kio::clock::now());
				}
				if buffer.poll_next(waiter).is_pending() {
					return Poll::Pending;
				}
			}
		})
		.await;
		assert_eq!(reopened, start.saturating_add(Duration::from_millis(1_500)));
	}

	/// A frame of `bytes` against the byte budget.
	fn sized(arrived: Instant, decode: u64, bytes: usize) -> Arrival<&'static str> {
		Arrival {
			bytes,
			..arrival(arrived, decode, "frame")
		}
	}

	/// Without a clock there is no time to judge a frame by, so the byte budget alone bounds what
	/// an acquisition copies out of the source's backlog.
	#[kio::test]
	async fn admission_bounds_the_backlog_while_acquiring_a_clock() {
		let start = kio::clock::now();
		for payload in [1_000, 0] {
			let mut buffer = Buffer::new(Duration::from_millis(500)).with_max_bytes(10_000);
			for frame in 0..1_024 {
				if buffer.full(&1, &kio::Waiter::noop()) {
					break;
				}
				buffer.push(1, sized(start, frame * 20, payload)).unwrap();
			}
			let cost = payload + std::mem::size_of::<Arrival<&str>>();
			assert_eq!(
				buffer.len(),
				10_000usize.div_ceil(cost),
				"an acquisition of {payload} byte frames holds its byte budget"
			);
			assert!(!buffer.full(&2, &kio::Waiter::noop()), "the budget is per track");
		}
	}

	/// Frames sharing one timestamp all fall within the time window, so the byte budget holds the
	/// dense track back in its source while the honest track beside it keeps playing.
	#[tokio::test(start_paused = true)]
	async fn admission_bounds_a_dense_track_beside_an_honest_track() {
		let start = kio::clock::now();
		let delay = Duration::from_millis(500);
		let mut buffer = Buffer::new(delay).replay().with_max_bytes(10_000);
		let mut honest = 0;
		let mut peak = 0;
		for step in 0..500u64 {
			let at = start.saturating_add(Duration::from_millis(step * 20));
			tokio::time::advance(at.saturating_duration_since(kio::clock::now())).await;
			while honest <= step * 20 && !buffer.full(&0, &kio::Waiter::noop()) {
				buffer.push(0, sized(at, honest, 100)).unwrap();
				honest += 20;
			}
			// The dense track stamps every frame it has with the current time: without the budget
			// this reads forever.
			while !buffer.full(&1, &kio::Waiter::noop()) {
				buffer.push(1, sized(at, step * 20, 1_000)).unwrap();
			}
			peak = peak.max(buffer.tracks.get(&1).map_or(0, |track| track.bytes));
			due(&mut buffer);
		}
		let cost = 1_000 + std::mem::size_of::<Arrival<&str>>();
		assert!(peak < 10_000 + cost, "the dense track holds its byte budget: {peak}");
		assert!(honest >= 9_000, "the honest track still read in real time: {honest}");
	}
}
