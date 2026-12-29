//! Which video renditions are encoding, and how much each has produced.
//!
//! Nothing is encoded until a consumer asks for a rung, so a transcoder that is
//! publishing a catalog and a transcoder that is saturating a GPU look identical
//! from the outside. Track demand ([`moq_net::track::Demand`]) closes half the
//! gap: it says *someone* is watching. This module closes the other
//! half by naming *which* renditions are being produced, and counting what each
//! one produced, which is what a caller pricing or admitting the work needs.
//!
//! [`Consumer`] is a cursor shaped like [`moq_net::announce::Consumer`]: it
//! reports the ladder as it resolves, then one rendition starting or stopping at
//! a time. Each [`Rendition`] it hands over is a lasting handle, so a caller
//! keeps them all and reads the counters whenever it bills.
//!
//! The cursor cannot bill on its own. A rendition whose pipelines start and stop
//! between two calls is never reported as an edge (the same is true of
//! `announce`), and a group fetch is exactly that: one pipeline per group, alive
//! for milliseconds. The counters behind the handle count it anyway, which is
//! why the ladder is delivered up front rather than on the first edge.
//!
//! Frames are the unit rather than wall-clock time, because the two only agree
//! on the live path. A group fetch encodes seconds of media in milliseconds, and
//! a subscriber attached to a stalled source holds a pipeline open for minutes
//! while producing nothing; counting frames is right in both. Media seconds, if
//! that is the bill, are estimated as [`Rendition::frames`] over
//! [`Rendition::framerate`]: a capped rung's rate assumes the source's groups span
//! its divisor, and reads `None` once the source declares they don't.
//!
//! A rendition counts as encoding from its first encoded frame, not from the
//! moment a consumer asked, for the same reason.
//!
//! A source that resizes retires rungs from the published ladder, and a source
//! that ends retires them all. Every cursor
//! that reported one as published reports its retirement once, with
//! [`Update::published`] false, so a caller pricing the ladder it currently
//! serves never has to read the derivative catalog (which would be demand).
//! One that never encoded a frame is then dropped rather than kept for a bill it
//! never ran up, so a source that keeps resizing does not grow the ladder
//! without bound, and its handle stays at zero, unless a pipeline already
//! running for it (a fetch that beat retirement) encodes after all: the entry
//! then comes back under the same handle and is reported as encoding, still
//! unpublished. One that did encode stays, since its counters are owed.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Poll, ready};
use std::time::Duration;

use crate::catalog::Resolved;

mod lateness;

pub use lateness::Lateness;

/// A change to one rendition, delivered by [`Consumer`]: it started or stopped
/// encoding, or the ladder retired it.
///
/// Also delivered once per rendition when the ladder resolves, with `encoding`
/// false, so a caller has every handle before any encoding can be missed.
/// Either field may be unchanged from the rendition's previous update (a
/// retirement keeps `encoding` as it was), so act on the difference from what
/// you last saw for it rather than on each update as a start or a stop.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Update {
	/// The rendition this is about.
	pub rendition: Rendition,

	/// Whether it is encoding right now.
	pub encoding: bool,

	/// Whether it is in the published ladder right now, rather than retired by a
	/// source resize or the source ending.
	pub published: bool,
}

/// A handle to one output rendition, holding the counters a caller bills against.
///
/// Cheap to clone, and it outlives the encode: the totals stay readable while
/// the rendition is idle, and keep accumulating if it starts again. Obtained
/// from [`Update::rendition`].
#[derive(Clone)]
pub struct Rendition(Arc<Meter>);

/// A handle to monotonic source decode counters.
///
/// Cheap to clone and independent of demand. The counters remain readable while
/// the decoder is idle and after its source track ends.
#[derive(Clone, Default)]
pub struct Decoded(Arc<DecodedMeter>);

impl Decoded {
	/// How many source video pictures have been decoded.
	pub fn frames(&self) -> u64 {
		self.0.counts.lock().frames
	}

	/// How many source pixels have been decoded, summing each picture's size.
	pub fn pixels(&self) -> u64 {
		self.0.counts.lock().pixels
	}

	pub(crate) fn record(&self, size: moq_video::Size) {
		let mut counts = self.0.counts.lock();
		counts.frames += 1;
		counts.pixels += size.pixels();
	}
}

#[derive(Default)]
struct DecodedMeter {
	counts: kio::Lock<DecodedCounts>,
}

#[derive(Default)]
struct DecodedCounts {
	frames: u64,
	pixels: u64,
}

impl Rendition {
	fn new(rung: &Resolved, interval: Arc<OnceLock<Duration>>) -> Self {
		Self(Arc::new(Meter {
			rung: rung.clone(),
			counts: kio::Lock::new(Counts::default()),
			applied: kio::Lock::new(None),
			published: AtomicBool::new(true),
			interval,
		}))
	}

	/// The rendition/track name, e.g. `video/360p`.
	pub fn name(&self) -> &str {
		&self.0.rung.name
	}

	/// The output resolution, derived from the source aspect ratio. An AV1 encoder can settle a
	/// few pixels below it; the catalog carries what it coded.
	///
	/// Fixed for the life of the rendition: a source that resizes the ladder
	/// under it retires this rung and publishes the replacement under a new name
	/// (see the [module docs](self)).
	pub fn size(&self) -> moq_video::Size {
		self.0.rung.size
	}

	/// Whether this rendition is in the published ladder right now.
	///
	/// False for good once a source resize retires it or the source ends; a rung a
	/// later resize brings back is a new rendition under a new name.
	/// [`Update::published`] reports the same change as an edge.
	pub fn published(&self) -> bool {
		self.0.published.load(Ordering::Acquire)
	}

	/// The target bitrate.
	pub fn bitrate(&self) -> moq_net::bandwidth::Rate {
		self.0.rung.bitrate
	}

	/// The output frame rate: the source's, divided down to the rung's
	/// [maximum](crate::Rung::max_framerate).
	///
	/// `None` once the source declares groups too short for a capped rung to meet its cap,
	/// which retires it: each group keeps its keyframe, so it encoded faster than the cap and
	/// at no rate this knows. Its [frames](Self::frames) still count.
	pub fn framerate(&self) -> Option<moq_video::FrameRate> {
		match crate::catalog::paces(&self.0.rung, self.0.interval.get().copied()) {
			true => self.0.rung.framerate,
			false => None,
		}
	}

	/// How many frames this rendition has encoded, over every pipeline.
	///
	/// This is the meter to bill: monotonic, never reset, and counting what was
	/// produced rather than how long a pipeline stayed alive, so a group fetch
	/// and a live session are charged the same way. Subtracting two reads bills
	/// the span between them. `frames / framerate` gives encoded media seconds,
	/// including frames written during a [`crate::Lifecycle`] linger with no viewers.
	/// Frames that failed to reach the output group are not counted.
	pub fn frames(&self) -> u64 {
		self.0.counts.lock().frames
	}

	/// How many bytes of encoded bitstream this rendition has produced.
	///
	/// The payloads written to the output track, excluding container framing.
	pub fn bytes(&self) -> u64 {
		self.0.counts.lock().bytes
	}

	/// Steady-state live encode time from decoded picture availability to output on the track.
	///
	/// Includes time queued behind other live pictures, discounting any remaining startup delay.
	/// Excludes on-demand fetches, initial encoder startup, cached catch-up and pictures
	/// queued during that work. These still
	/// count toward [`Self::frames`] and [`Self::bytes`].
	/// Snapshots stay readable while idle and never create demand for the rendition.
	/// An output with no unambiguous pending input timestamp contributes no sample.
	pub fn lateness(&self) -> Lateness {
		self.0.counts.lock().lateness.clone()
	}

	/// The latency and compression controls this rendition's encoder applied,
	/// or `None` before one has opened.
	///
	/// The most recent open's report: every pipeline opens the same
	/// configuration, so a reopen only changes it if the backend does.
	pub fn applied(&self) -> Option<moq_video::encode::Applied> {
		self.0.applied.lock().clone()
	}

	/// Record what a newly opened encoder applied.
	pub(crate) fn opened(&self, applied: moq_video::encode::Applied) {
		*self.0.applied.lock() = Some(applied);
	}

	/// Bank encoded output. Called on the writing path, off the cursor's lock.
	fn produced(&self, frames: u64, bytes: u64, elapsed: Option<Duration>) {
		let mut counts = self.0.counts.lock();
		counts.frames += frames;
		counts.bytes += bytes;
		if let Some(elapsed) = elapsed {
			counts.lateness.record(elapsed, frames);
		}
	}
}

impl std::fmt::Debug for Rendition {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Rendition")
			.field("name", &self.name())
			.field("frames", &self.frames())
			.finish()
	}
}

struct Meter {
	rung: Resolved,
	counts: kio::Lock<Counts>,
	applied: kio::Lock<Option<moq_video::encode::Applied>>,
	/// Written only under the [`State`] lock, so a cursor reading it there sees
	/// every change as an edge; the atomic lets [`Rendition::published`] read it
	/// without that lock.
	published: AtomicBool,
	/// The source's longest group, shared by every meter once the source declares it.
	interval: Arc<OnceLock<Duration>>,
}

/// Output counters behind one lock independent of the cursor.
#[derive(Default)]
struct Counts {
	/// Frames written to the output track.
	frames: u64,
	/// Bytes of encoded bitstream written to the output track.
	bytes: u64,
	lateness: Lateness,
}

/// One rendition's entry in the shared ladder.
struct Entry {
	rendition: Rendition,
	/// Pipelines producing it right now. Lives here rather than behind the
	/// handle so bumping it is the same mutation that wakes the cursors.
	refs: usize,
}

#[derive(Default)]
struct State {
	/// The resolved ladder, by track name. A rendition that encoded is never
	/// pruned, since a caller subtracting two [`Rendition::frames`] reads needs
	/// the counters to survive an idle gap. One retired before its first frame
	/// is, since it owes nothing.
	ladder: BTreeMap<String, Entry>,
	/// Bumped whenever an entry is pruned, so a cursor forgets the names it holds
	/// for it only when there is something to forget.
	pruned: u64,
}

/// The writing half, held by the transcoder and every rung serving off it.
#[derive(Clone, Default)]
pub(crate) struct Producer {
	state: kio::Producer<State>,
	decoded: Decoded,
	/// The source's longest group, once declared. hang fixes it once set, so the first holds.
	interval: Arc<OnceLock<Duration>>,
}

impl Producer {
	/// A fresh cursor, positioned before the ladder so it reports every
	/// rendition once and everything already encoding.
	pub(crate) fn consume(&self) -> Consumer {
		Consumer {
			state: self.state.consume(),
			decoded: self.decoded.clone(),
			seen: Seen::default(),
		}
	}

	pub(crate) fn decoded(&self) -> Decoded {
		self.decoded.clone()
	}

	/// Publish the resolved ladder, and retire the `retired` renditions it no
	/// longer carries, in one change so a cursor never sees the ladder half moved.
	///
	/// Called when the ladder first resolves, so a cursor holds every handle
	/// before any rung can encode, and again whenever the source resizes it. A
	/// rung re-resolved under a new picture is a new name and so a new handle;
	/// the retired one keeps its own, since the bill for what it already encoded
	/// outlives it.
	///
	/// Every cursor that reported a retired rendition published reports its
	/// retirement once. One that never encoded a frame is then forgotten: a source
	/// that keeps resizing mints a new name per resize, and every one of them
	/// would otherwise stay here and in every cursor for good. One that did
	/// encode stays, since its counters are owed. A pipeline of a pruned rendition
	/// that encodes after all (a fetch that beat retirement) puts it back, under
	/// the same handle.
	pub(crate) fn publish<'a>(
		&self,
		rungs: impl IntoIterator<Item = &'a Resolved>,
		retired: impl IntoIterator<Item = &'a str>,
	) {
		let Ok(mut state) = self.state.write() else { return };
		for name in retired {
			state.retire(name);
		}
		for rung in rungs {
			state.entry(rung, &self.interval);
		}
	}

	/// The source's longest group, which every meter judges its own capped rate against.
	pub(crate) fn declare(&self, interval: Duration) {
		let _ = self.interval.set(interval);
	}

	/// The handle for a rung, the same one the cursors were handed when it was
	/// published. Hold it for every pipeline the rung builds, so their output is
	/// counted on the handle a caller bills even after the entry is pruned.
	pub(crate) fn rendition(&self, rung: &Resolved) -> Rendition {
		match self.state.write() {
			Ok(mut state) => state.entry(rung, &self.interval).rendition.clone(),
			// Closed: an orphan meter, so the pipelines still count their own work.
			Err(_) => Rendition::new(rung, self.interval.clone()),
		}
	}

	/// Attach a pipeline to a rendition until the returned guard drops.
	///
	/// Attaching is not encoding: the rendition starts on the guard's first
	/// [`Guard::produced`], so a pipeline that never encodes a frame is never
	/// reported and never billed.
	pub(crate) fn attach(&self, rendition: &Rendition) -> Guard {
		// The guard holds a producer clone, so the channel stays open until the
		// last of them is gone.
		Guard {
			state: self.state.clone(),
			rendition: rendition.clone(),
			producing: AtomicBool::new(false),
		}
	}
}

impl State {
	/// Take `name` out of the published ladder, forgetting it unless it encoded or still is.
	fn retire(&mut self, name: &str) {
		// Through `get_mut`, so the write wakes the cursors even when the entry stays.
		let Some(entry) = self.ladder.get_mut(name) else {
			return;
		};
		entry.rendition.0.published.store(false, Ordering::Release);
		if entry.refs > 0 || entry.rendition.frames() > 0 {
			return;
		}
		self.ladder.remove(name);
		self.pruned += 1;
	}

	fn entry(&mut self, rung: &Resolved, interval: &Arc<OnceLock<Duration>>) -> &mut Entry {
		self.ladder.entry(rung.name.clone()).or_insert_with(|| Entry {
			rendition: Rendition::new(rung, interval.clone()),
			refs: 0,
		})
	}

	/// Adjust how many pipelines are producing `rendition`. Zero to one (and
	/// back) is the edge a cursor reports. Starting one that was pruned puts it
	/// back, so its first frame is still an edge.
	fn count(&mut self, rendition: &Rendition, delta: isize) {
		let entry = self
			.ladder
			.entry(rendition.name().to_string())
			.or_insert_with(|| Entry {
				rendition: rendition.clone(),
				refs: 0,
			});
		entry.refs = entry.refs.saturating_add_signed(delta);
	}
}

/// Holds a rendition encoding until dropped.
///
/// RAII rather than an explicit release: every encode path is cancelled by being
/// dropped (a rung whose demand goes away, a fetch aborted with its `JoinSet`),
/// so a release call would be skipped exactly when it matters and leave the
/// rendition reported as encoding forever.
pub(crate) struct Guard {
	state: kio::Producer<State>,
	rendition: Rendition,
	/// Whether this pipeline has produced a frame, so it is counted in the
	/// rendition's refs and has to take itself back out on drop. Atomic rather
	/// than a `Cell` only so a `&Guard` can cross an `.await` in a spawned task.
	producing: AtomicBool,
}

impl Guard {
	/// Count frames written to the output track.
	///
	/// The first call is what makes the rendition encoding, waking the cursors.
	/// Later calls only touch this rendition's counters, so a per-frame call
	/// costs one uncontended lock and no wakeups.
	pub(crate) fn produced(&self, frames: u64, bytes: u64, elapsed: Option<Duration>) {
		if frames == 0 {
			return;
		}
		self.rendition.produced(frames, bytes, elapsed);

		if self.producing.swap(true, Ordering::Relaxed) {
			return;
		}
		if let Ok(mut state) = self.state.write() {
			state.count(&self.rendition, 1);
		}
	}
}

impl Drop for Guard {
	fn drop(&mut self) {
		if !self.producing.load(Ordering::Relaxed) {
			return;
		}
		if let Ok(mut state) = self.state.write() {
			state.count(&self.rendition, -1);
		}
	}
}

/// A cursor over the video renditions this transcoder produces.
///
/// Shaped like [`moq_net::announce::Consumer`]: it yields one rendition at a
/// time rather than a snapshot of the whole ladder, and it starts before the
/// ladder, so it reports every rendition once (with [`Update::encoding`] false)
/// and then every start and stop. Obtained from
/// [`Transcoder::active`](crate::Transcoder::active).
///
/// It is a cursor, not a log: a rendition that starts and stops between two
/// calls is reported neither time. Bill from [`Rendition::frames`], which counts
/// it regardless. A retirement is reported once, with [`Update::published`]
/// false; a retired rendition that never encoded is then not reported again
/// unless a pipeline already running for it encodes after all, which reports it
/// under its original handle (see the [module docs](self)).
///
/// ```no_run
/// # async fn example(active: &mut moq_transcode::active::Consumer) {
/// // What was last reported for each rendition: (encoding, published).
/// let mut seen = std::collections::HashMap::new();
/// while let Some(update) = active.next().await {
///     let name = update.rendition.name().to_string();
///     let (encoding, published) = seen.insert(name.clone(), (update.encoding, update.published)).unwrap_or((false, true));
///     if update.encoding != encoding {
///         match update.encoding {
///             true => println!("{name} started"),
///             false => println!("{name} idle after {} frames", update.rendition.frames()),
///         }
///     }
///     if published && !update.published {
///         println!("{name} retired");
///     }
/// }
/// # }
/// ```
pub struct Consumer {
	state: kio::Consumer<State>,
	decoded: Decoded,
	seen: Seen,
}

/// A cursor's position: what it last reported for each rendition.
#[derive(Default)]
struct Seen {
	/// A name absent from it has never been reported at all, or was pruned after
	/// its retirement was reported.
	names: BTreeMap<String, Reported>,
	/// The [`State::pruned`] these names were last checked against.
	pruned: u64,
}

/// What a cursor last reported for one rendition. Keeps the handle so a pruned
/// rendition's retirement can still be reported after the ladder forgot it.
struct Reported {
	rendition: Rendition,
	encoding: bool,
	published: bool,
}

impl Consumer {
	/// A handle to monotonic source decode counters.
	pub fn decoded(&self) -> Decoded {
		self.decoded.clone()
	}

	/// The next rendition to report, or `None` once the transcoder is gone.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<Update>> {
		let seen = &mut self.seen;
		match ready!(self.state.poll(waiter, |state| match next_update(state, seen) {
			Some(update) => Poll::Ready(update),
			None => Poll::Pending,
		})) {
			Ok(update) => Poll::Ready(Some(update)),
			// Closed: discard the Ref so its lock guard doesn't escape this call.
			Err(_) => Poll::Ready(None),
		}
	}

	/// The next rendition to report, or `None` if there is nothing new.
	///
	/// `None` does NOT mean the cursor is closed; see [`is_closed`](Self::is_closed).
	pub fn try_next(&mut self) -> Option<Update> {
		next_update(&self.state.read(), &mut self.seen)
	}

	/// True once the transcoder is gone: nothing will start encoding again.
	pub fn is_closed(&self) -> bool {
		self.state.is_closed()
	}
}

/// The first rendition whose state differs from `seen`, in name order, moving
/// the cursor past it. A name missing from `seen` has never been reported, so
/// the ladder lands first.
///
/// Forgets the names of pruned renditions first, reporting the retirement of
/// any it last reported published, so a cursor's position stays as small as the
/// ladder.
fn next_update(state: &State, seen: &mut Seen) -> Option<Update> {
	if seen.pruned != state.pruned {
		while let Some(name) = seen
			.names
			.keys()
			.find(|name| !state.ladder.contains_key(*name))
			.cloned()
		{
			let Some(pruned) = seen.names.remove(&name) else { break };
			// Pruning needs no frames, so a pruned rendition was never reported encoding.
			if pruned.published {
				return Some(Update {
					rendition: pruned.rendition,
					encoding: false,
					published: false,
				});
			}
		}
		seen.pruned = state.pruned;
	}
	let update = state.ladder.values().find_map(|entry| {
		let encoding = entry.refs > 0;
		let published = entry.rendition.published();
		let current = seen.names.get(entry.rendition.name());
		if current.is_some_and(|seen| seen.encoding == encoding && seen.published == published) {
			return None;
		}
		Some(Update {
			rendition: entry.rendition.clone(),
			encoding,
			published,
		})
	})?;
	seen.names.insert(
		update.rendition.name().to_string(),
		Reported {
			rendition: update.rendition.clone(),
			encoding: update.encoding,
			published: update.published,
		},
	);
	Some(update)
}

#[cfg(test)]
mod test;
