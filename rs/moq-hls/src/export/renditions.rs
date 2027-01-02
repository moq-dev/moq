//! A broadcast's rendition set, as a `Producer`/[`Consumer`] pair.
//!
//! The `Producer` holds the current renditions, reconciled from the catalog by its `sync`;
//! the HTTP serve path reads them synchronously (look one up, render the master playlist). Each
//! rendition follows its own media track onto the broadcast's grid; the `Fanout` handle holds what
//! they share: the discontinuity counts and the publisher run.
//! A [`Consumer`] is a cursor for a recorder that mirrors the *whole* broadcast: [`next`](Consumer::next)
//! yields one [`Event`] at a time as renditions are added or removed, replaying the current
//! set as [`Added`](Event::Added) when first consumed, and returning `None` once the catalog
//! finishes cleanly or another publisher takes over. An incomplete recording returns an error.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::catalog::hang::Catalog;

use super::driver::{Owner, Spawner};
use super::master;
use super::rendition::text::Shared as TextShared;
use super::rendition::{Kind, Metadata, Rendition};

/// The `(kind, name)` identity of a rendition. Video and audio are separate axes, so a video
/// and an audio rendition may share a name without colliding.
pub(crate) type Key = (Kind, String);
/// The bound track identity shared by text renditions that are aliases of one source track.
pub(crate) type TextKey = (String, String, String);

/// Numbers each rendition's content breaks: its segments after its media timestamps went back, or
/// after a reconfigure's hand-over, start a new discontinuity, as does every rendition's next
/// segment after a publisher-run restart.
///
/// Counted per rendition, since each numbers its own segments. A break in one rendition only
/// makes its count diverge from its siblings', which players resync across by
/// `EXT-X-PROGRAM-DATE-TIME`. Kept by name, so a reconfigured rendition's replacement never
/// lists a lower sequence than its predecessor.
#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
struct Discontinuities {
	/// Each live rendition's newest sequence.
	renditions: BTreeMap<Key, u64>,
	/// Publisher-run restarts so far, where a rendition first seen starts.
	restarts: u64,
}

impl Discontinuities {
	/// The sequence of rendition `key`'s next segment, which starts a new one when `broken`.
	fn stamp(&mut self, key: &Key, broken: bool) -> u64 {
		if !self.renditions.contains_key(key) {
			self.renditions.insert(key.clone(), self.restarts);
		}
		let sequence = self.renditions.get_mut(key).expect("inserted above");
		*sequence += u64::from(broken);
		*sequence
	}

	/// Start a new discontinuity on every rendition, for a publisher run that restarts.
	fn restart(&mut self) {
		self.restarts += 1;
		for sequence in self.renditions.values_mut() {
			*sequence += 1;
		}
	}

	/// Forget the renditions not in `live`, the keys some rendition still alive carries. A
	/// replacement shares its predecessor's key, so its count survives.
	fn retain(&mut self, live: &BTreeSet<Key>) {
		self.renditions.retain(|key, _| live.contains(key));
	}
}

/// A change to the rendition set, yielded by [`Consumer::next`].
#[non_exhaustive]
pub enum Event {
	/// A rendition appeared, once the catalog declares its join interval or
	/// [`Config::fallback_interval`](super::Config::fallback_interval) supplies one (or was
	/// reconfigured: a `Removed` for the old one precedes it).
	Added(Arc<Rendition>),
	/// A rendition disappeared (removed from the catalog, or replaced by a reconfigure).
	Removed {
		/// Which axis (video or audio) the removed rendition was on.
		kind: Kind,
		/// The removed rendition's name.
		name: String,
	},
}

/// What every rendition of the broadcast shares.
///
/// Reaches renditions by `Weak` reference rather than through the rendition map: a recording
/// cursor's `Arc<Rendition>` must keep its records flowing after `Broadcaster::drop` clears the
/// map, or its final segments would be silently lost.
struct Feed {
	/// Whether root rendition watchers have been started. Separate from `lazy`, which also
	/// changes media binding and request behavior for included renditions.
	watching: bool,
	/// Every rendition created and still alive, the dropped ones pruned as the next registers. The
	/// key sits beside each so pruning never holds a rendition.
	targets: Vec<(Key, Weak<Rendition>)>,
	/// The latest listed media edge for each non-text rendition, updated when rows are appended.
	media_edges: BTreeMap<Key, (u64, u64)>,
	/// The aggregate edge, maintained as media rows move rather than scanned by every text cue.
	media_edge: Option<(u64, u64)>,
	/// Where the playlist of each audio rendition a player may pick by itself starts, by name.
	audio_starts: BTreeMap<String, Duration>,
	/// Each rendition's discontinuity count.
	discontinuities: Discontinuities,
	/// The longest duration the first catalog batch declared, in whole seconds rounded up: the
	/// floor of every target duration this run (see [`Producer::register`]).
	baseline: Option<u64>,
	/// The catalog failed; late-created renditions start failed.
	failed: Option<crate::Error>,
	/// The catalog ended cleanly.
	finished: bool,
	/// Another publisher run replaced this one, so every window ended where it was (see
	/// [`Producer::cut`]) and no later failure reaches them.
	cut: bool,
	/// The publisher run every segment URL carries; late-created renditions inherit it.
	generation: Option<Arc<str>>,
}

impl Feed {
	/// Every rendition still alive, pruning the rest. Release the feed before dropping these: one may
	/// be the last reference, and a rendition's drop takes locks its watcher holds while it stamps
	/// the feed.
	fn live(&mut self) -> Vec<Arc<Rendition>> {
		let mut live = Vec::with_capacity(self.targets.len());
		self.targets.retain(|(_, target)| {
			let rendition = target.upgrade();
			let alive = rendition.is_some();
			live.extend(rendition);
			alive
		});
		live
	}
}

/// The producing side of a broadcast's rendition set.
///
/// [`sync`](Self::sync) reconciles it against a catalog snapshot; [`close`](Self::close) marks
/// the source ended (so consumers stop). Cloneable: the catalog watcher and the owning
/// `Broadcaster` each hold one, and the channel stays open until both drop or one calls
/// `close`.
#[derive(Clone)]
pub(crate) struct Producer {
	state: kio::Producer<State>,
	fanout: Arc<Fanout>,
}

#[derive(Default)]
struct State {
	renditions: BTreeMap<Key, Arc<Rendition>>,
	warned_windows: BTreeSet<Key>,
	sync: Option<hang::catalog::Timeline>,
	/// The latest catalog, retained while root watching is deferred so its unmetered holds can
	/// start with the first live request.
	pending: Option<(moq_mux::Source, Catalog)>,
	/// The catalog's confirmed end, distinct from dropping its watcher.
	finished: Option<crate::Result<()>>,
	// Cache catalog quality order without counting it as a holder.
	audio: Vec<Weak<Rendition>>,
	/// The renditions and audio order the catalog last listed, kept while an update has emptied
	/// the set: a publisher that drops its tracks before its broadcast ends cleanly, and the set
	/// takes them back on [`close`](Producer::close), so the ended tail serves what it listed.
	emptied: Option<Listing>,
	/// What the ended tail serves in place of the emptied set, once [`close`](Producer::close)
	/// takes the emptied listing back. Kept apart from `renditions`, which a cursor reconciles
	/// against, so a recording still sees every removal and never sees them come back.
	tail: Option<Listing>,
	/// Each media track a catalog without a join interval yet lists, by the reference it was held
	/// on, held subscribed so an on-demand publisher produces the media its interval is measured
	/// from (see [`hold`]).
	waiting: BTreeMap<Key, (Held, Owner)>,
}

/// A rendition set and its audio in catalog quality order.
type Listing = (BTreeMap<Key, Arc<Rendition>>, Vec<Weak<Rendition>>);

impl State {
	/// The renditions and audio order the serve path lists: the ended tail's, once there is one.
	fn listed(&self) -> (&BTreeMap<Key, Arc<Rendition>>, &[Weak<Rendition>]) {
		match &self.tail {
			Some((renditions, audio)) => (renditions, audio),
			None => (&self.renditions, &self.audio),
		}
	}

	/// Whether no catalog update has listed a rendition here, not even one since emptied.
	fn is_unlisted(&self) -> bool {
		self.listed().0.is_empty() && self.emptied.is_none()
	}
}

/// Whether a windowed row must be excluded before it becomes a rendition identity.
fn skip_windowed(start: Option<u64>, end: Option<u64>, live_kind: bool, existing: bool) -> bool {
	end.is_some() && !existing && (start.is_none() || live_kind)
}

fn warn_windowed(warned: &mut BTreeSet<Key>, key: &Key, start: Option<u64>, end: Option<u64>) {
	if warned.insert(key.clone()) {
		tracing::warn!(rendition = %key.1, ?start, ?end, "ignoring windowed rendition in HLS export");
	}
}

/// Where a rendition's media track is: its broadcast and track name.
type Held = (Option<moq_net::path::Relative>, String);

/// Holds `track` on `binding` subscribed until dropped, as demand for its media.
///
/// A publisher that measures its join interval does so from media, and an on-demand one produces
/// media only for a subscriber: without this, an export that subscribes only once the interval
/// is declared would never see one.
#[expect(
	clippy::large_enum_variant,
	reason = "one per track a catalog lists before its join interval, held in place until dropped"
)]
enum Hold {
	/// Subscribing through the binding, so a cold claim's job serves the hold.
	Opening(moq_mux::binding::Open<Unmetered>),
	Held {
		_broadcast: moq_net::broadcast::Consumer,
		_track: moq_net::meta::Consumer,
		_subscriber: moq_net::meta::Subscriber,
	},
}

impl kio::Task for Hold {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if let Self::Opening(opening) = self {
			let Ok((broadcast, (track, subscriber))) = std::task::ready!(opening.poll_ok(waiter)) else {
				return Poll::Ready(());
			};
			*self = Self::Held {
				_broadcast: broadcast,
				_track: track,
				_subscriber: subscriber,
			};
		}
		// Held until the owner drops it.
		Poll::Pending
	}
}

/// Subscribes to a track as demand the export makes for itself rather than for a client, so a
/// metered source counts no viewer for it.
struct Unmetered {
	track: moq_net::meta::Consumer,
	subscribing: moq_net::meta::Subscribing,
}

impl kio::Task for Unmetered {
	type Output = moq_net::Result<(moq_net::meta::Consumer, moq_net::meta::Subscriber)>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let subscriber = std::task::ready!(self.subscribing.poll_ok(waiter))?;
		Poll::Ready(Ok((self.track.clone(), subscriber)))
	}
}

/// The shared state handle each rendition's record watcher reaches.
///
/// Deliberately separate from [`Producer`]: a watcher outlives the `Broadcaster` while a
/// recording cursor drains, and holding a full `Producer` there would keep the rendition-set
/// channel open (so `renditions()` cursors would never terminate).
///
/// Shared behind one `Arc`, never cloned: dropping a clone of `feed` would lock it, so a rendition
/// holding one could not drop while the feed is held.
pub(crate) struct Fanout {
	pub(super) lazy: bool,
	pub(super) named: bool,
	/// The window recordings keep and playlists list, as far as their track's max age serves it (see [`Config::window`](super::Config::window)).
	pub(super) window: Duration,
	/// The catalog encoding the broadcast is read by, once its watcher starts.
	pub(super) format: std::sync::OnceLock<moq_mux::catalog::CatalogFormat>,
	feed: kio::Producer<Feed>,
	/// Starts each rendition's background work on the broadcaster's driver.
	spawner: Spawner,
	/// One decoded timing index per bound text track. Values are weak so retired tracks do not
	/// remain alive after every rendition using them has gone away.
	text: Mutex<HashMap<TextKey, Weak<TextShared>>>,
	/// Reset epoch shared by every text rendition alias on a publisher run or horizon reset.
	text_epoch: AtomicU64,
}

impl Producer {
	pub fn new(window: Duration, spawner: Spawner, named: bool) -> Self {
		Self::build(window, spawner, named, false, true)
	}

	pub fn lazy(window: Duration, spawner: Spawner, named: bool) -> Self {
		Self::build(window, spawner, named, true, false)
	}

	pub(crate) fn deferred(window: Duration, spawner: Spawner, named: bool) -> Self {
		Self::build(window, spawner, named, false, false)
	}

	fn build(window: Duration, spawner: Spawner, named: bool, lazy: bool, watching: bool) -> Self {
		Self {
			state: kio::Producer::new(State::default()),
			fanout: Arc::new(Fanout {
				lazy,
				named,
				window,
				format: std::sync::OnceLock::new(),
				feed: kio::Producer::new(Feed {
					watching,
					targets: Vec::new(),
					media_edges: BTreeMap::new(),
					media_edge: None,
					audio_starts: BTreeMap::new(),
					discontinuities: Discontinuities::default(),
					baseline: None,
					failed: None,
					finished: false,
					cut: false,
					generation: None,
				}),
				spawner,
				text: Mutex::default(),
				text_epoch: AtomicU64::new(0),
			}),
		}
	}

	/// A producer whose renditions run on a driver spawned on the ambient runtime.
	#[cfg(test)]
	pub(super) fn spawned(window: Duration) -> Self {
		let (spawner, driver) = Spawner::new();
		tokio::spawn(driver.run());
		Self::new(window, spawner, false)
	}

	/// How many renditions the fanout still reaches, dropped ones not yet pruned included.
	#[cfg(test)]
	pub(super) fn targets(&self) -> usize {
		self.fanout.feed.read().targets.len()
	}

	/// The handle every rendition shares.
	pub fn fanout(&self) -> Arc<Fanout> {
		self.fanout.clone()
	}

	/// Whether this producer has started its root rendition watchers.
	#[cfg(feature = "server")]
	pub(crate) fn is_watching(&self) -> bool {
		self.fanout.watching()
	}

	/// Start root rendition watchers once, after a deferred server receives a live request.
	#[cfg(feature = "server")]
	pub(crate) fn start_watching(&self) {
		let (live, started) = {
			let mut feed = self
				.fanout
				.feed
				.write()
				.unwrap_or_else(|_| unreachable!("fanout is open"));
			if feed.watching || feed.failed.is_some() || feed.cut {
				(Vec::new(), false)
			} else {
				feed.watching = true;
				(feed.live(), true)
			}
		};
		if !started {
			return;
		}
		for rendition in live {
			if rendition.autoselect() {
				rendition.watch();
			}
		}

		self.start_holds();
	}

	/// Resume the catalog's unmetered holds without starting root rendition watchers.
	#[cfg(feature = "server")]
	pub(crate) fn start_holds(&self) {
		if self.fanout.lazy {
			return;
		}
		let Ok(mut state) = self.state.write() else { return };
		if state.pending.is_none() {
			return;
		}
		let Some((source, catalog)) = state.pending.take() else {
			return;
		};
		if catalog.sync.interval.is_none() {
			self.wait(&source, &catalog, &mut state.waiting);
		}
	}

	/// A cursor over rendition changes, replaying the current set as [`Event::Added`].
	pub fn subscribe(&self) -> Consumer {
		Consumer {
			state: self.state.consume(),
			feed: self.fanout.feed.consume(),
			seen: BTreeMap::new(),
		}
	}

	/// Look up a rendition by kind and name (serve path).
	pub fn get(&self, kind: Kind, name: &str) -> Option<Arc<Rendition>> {
		self.state.read().listed().0.get(&(kind, name.to_string())).cloned()
	}

	#[cfg(feature = "server")]
	pub fn poll_get(&self, waiter: &kio::Waiter, kind: Kind, name: &str) -> Poll<Option<Arc<Rendition>>> {
		match self.state.poll_ref(waiter, |state| {
			if state.sync.is_some() {
				Poll::Ready(state.listed().0.get(&(kind, name.to_string())).cloned())
			} else {
				Poll::Pending
			}
		}) {
			Poll::Ready(Ok(rendition)) => Poll::Ready(rendition),
			// Read through the closed state's guard: `get` would lock it again.
			Poll::Ready(Err(state)) => Poll::Ready(state.listed().0.get(&(kind, name.to_string())).cloned()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The rendition `kind` and `name` name, once the catalog lists it, or `None` once a catalog
	/// declaring its join interval, which lists every rendition it names, lacks it, or the set
	/// closed without it. A rendition an emptied catalog dropped waits for the set to close, whose
	/// ended tail serves it again, as does any while no catalog has listed one, since an ended
	/// catalog's history may.
	#[cfg(feature = "server")]
	pub(crate) fn poll_found(&self, waiter: &kio::Waiter, kind: Kind, name: &str) -> Poll<Option<Arc<Rendition>>> {
		let key = (kind, name.to_string());
		match self.state.poll_ref(waiter, |state| match state.listed().0.get(&key) {
			Some(rendition) => Poll::Ready(Some(rendition.clone())),
			None if state
				.emptied
				.as_ref()
				.is_some_and(|(emptied, _)| emptied.contains_key(&key)) =>
			{
				Poll::Pending
			}
			None if state.is_unlisted() => Poll::Pending,
			None if state.sync.is_some_and(|sync| sync.interval.is_some()) => Poll::Ready(None),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(rendition)) => Poll::Ready(rendition),
			// Read through the closed state's guard: `get` would lock it again.
			Poll::Ready(Err(state)) => Poll::Ready(state.listed().0.get(&key).cloned()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Snapshot video by name and audio in catalog quality order (for the master playlist).
	pub fn snapshot(&self) -> Vec<Arc<Rendition>> {
		let current = self.state.read();
		let (renditions, audio) = current.listed();
		let mut snapshot: Vec<_> = renditions
			.values()
			.filter(|rendition| matches!(rendition.kind, Kind::Video | Kind::Text))
			.cloned()
			.collect();
		snapshot.extend(
			audio
				.iter()
				.map(|rendition| rendition.upgrade().expect("ranked audio is held in the rendition map")),
		);
		snapshot
	}

	/// Leave lookups undecided until [`finish`](Self::finish) if no catalog update has listed a
	/// rendition here, returning whether that is so.
	pub fn recall(&self) -> bool {
		let Ok(mut current) = self.state.write() else {
			return false;
		};
		let unlisted = current.is_unlisted();
		if unlisted {
			current.sync = None;
		}
		unlisted
	}

	/// Whether the root still has tracks awaiting its interval or a rendition it can list,
	/// registering `waiter` for a referenced broadcast that would make one listable.
	pub fn listable(&self, waiter: &kio::Waiter) -> bool {
		let current = self.state.read();
		!current.waiting.is_empty()
			|| current.listed().0.values().any(|rendition| {
				rendition.kind != Kind::Text
					&& rendition.is_enabled()
					&& !rendition.failed_alone()
					&& !rendition.is_unannounced(waiter)
			})
	}

	/// Release every rendition the map is holding.
	///
	/// The map lives in shared state, so a surviving [`Consumer`] would otherwise keep every
	/// rendition alive after the owning `Broadcaster` is gone. `Broadcaster::drop` calls this
	/// so teardown doesn't depend on consumers dropping first.
	///
	/// Deliberately drops rather than [`Rendition::close`]s: a rendition a cursor still holds
	/// keeps following its records, so a recording in progress drains to the real end of the
	/// broadcast instead of being truncated here.
	pub fn clear(&self) {
		if let Ok(mut current) = self.state.write() {
			current.renditions.clear();
			current.audio.clear();
			current.emptied = None;
			current.tail = None;
			current.waiting.clear();
		}
	}

	/// Record the catalog's end before closing its change stream. A failed catalog fails every
	/// rendition, so none reads as finished.
	///
	/// The first end wins. The set stays locked while the windows fail, so a racing
	/// [`cut`](Self::cut) lands wholly before (and the failure is dropped) or after (and the
	/// failed windows keep their failure).
	pub fn finish(&self, result: crate::Result<()>) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		if state.finished.is_some() {
			return;
		}
		match &result {
			Ok(()) => self.fanout.finish(),
			Err(err) => self.fanout.fail(crate::Error::CatalogFailed {
				source: Box::new(err.clone()),
			}),
		}
		state.finished = Some(result);
		// No catalog follows to declare an interval, so nothing measures one from the held media.
		state.waiting.clear();
		drop(state);
		self.close();
	}

	/// End the rendition set and every window at what is listed now, because another publisher
	/// run replaced this one, which may go on publishing. A cursor drains the listed segments and
	/// then ends as after a clean finish; one already failed keeps its failure.
	///
	/// Closes the set first: that waits out a [`sync`](Self::sync) in flight, so no rendition
	/// joins after its siblings were cut.
	pub fn cut(&self) {
		if let Ok(mut state) = self.state.write() {
			state.finished.get_or_insert(Ok(()));
			state.waiting.clear();
		}
		self.close();
		self.fanout.cut();
	}

	/// Close the channel, signalling consumers that no more renditions will appear. A set the
	/// catalog emptied takes back what it last listed, under the same lock, so no catalog update
	/// lands in between.
	///
	/// Deliberately does NOT cascade into the renditions' own segment windows: each ends with its
	/// own records.
	pub fn close(&self) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		state.tail = state.emptied.take();
		state.close();
	}
}

impl Fanout {
	/// Return the shared decoder/index for a text track, creating it on first use.
	pub(super) fn text_index(&self, rendition: &Rendition) -> Arc<TextShared> {
		let key = rendition.text_index_key();
		let mut text = self.text.lock().expect("text index lock poisoned");
		text.retain(|_, index| index.strong_count() > 0);
		if let Some(index) = text.get(&key).and_then(Weak::upgrade) {
			return index;
		}
		let index = Arc::new(TextShared::new(rendition));
		text.insert(key, Arc::downgrade(&index));
		index
	}

	pub(super) fn text_epoch(&self) -> u64 {
		self.text_epoch.load(Ordering::Acquire)
	}

	pub(super) fn update_media_edge(&self, key: Key, edge: Option<(u64, u64)>) {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		let previous = match edge {
			Some(edge) => feed.media_edges.insert(key, edge),
			None => {
				if key.0 == Kind::Audio {
					feed.audio_starts.remove(&key.1);
				}
				feed.media_edges.remove(&key)
			}
		};
		let aggregate = feed.media_edge;
		let stale = match (aggregate, previous, edge) {
			(Some((oldest, newest)), Some((previous_oldest, previous_newest)), Some((first, last))) => {
				(previous_oldest == oldest && first > previous_oldest)
					|| (previous_newest == newest && last < previous_newest)
			}
			(Some((oldest, newest)), Some((previous_oldest, previous_newest)), None) => {
				previous_oldest == oldest || previous_newest == newest
			}
			(None, _, _) => false,
			(Some(_), None, _) => false,
		};
		feed.media_edge = if stale {
			feed.media_edges
				.values()
				.copied()
				.reduce(|(oldest, newest), (first, last)| (oldest.min(first), newest.max(last)))
		} else {
			match (aggregate, edge) {
				(None, edge) => edge,
				(Some((oldest, newest)), Some((first, last))) => Some((oldest.min(first), newest.max(last))),
				(Some(_), None) => aggregate,
			}
		}
	}

	/// The oldest and newest segment number listed by video and audio renditions.
	pub(super) fn poll_media_edge(&self, waiter: &kio::Waiter, known: Option<(u64, u64)>) -> Poll<Option<(u64, u64)>> {
		match self.feed.poll_ref(waiter, |feed| match feed.media_edge == known {
			true => Poll::Pending,
			false => Poll::Ready(feed.media_edge),
		}) {
			Poll::Ready(Ok(edge)) => Poll::Ready(edge),
			Poll::Ready(Err(feed)) => Poll::Ready(feed.media_edge),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Audio rendition `name` lists media from `start`, or none a player would pick by itself.
	pub(super) fn set_audio_start(&self, name: &str, start: Option<Duration>) {
		if self.feed.read().audio_starts.get(name).copied() == start {
			return;
		}
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		match start {
			Some(start) => feed.audio_starts.insert(name.to_string(), start),
			None => feed.audio_starts.remove(name),
		};
	}

	/// Where the earliest listed audio starts, if any is listed.
	pub(super) fn audio_start(&self) -> Option<Duration> {
		self.feed.read().audio_starts.values().min().copied()
	}

	/// Wake `waiter` on the next change to what the renditions share.
	pub(super) fn observe(&self, waiter: &kio::Waiter) {
		let _ = self.feed.poll_ref(waiter, |_| Poll::<()>::Pending);
	}

	fn watching(&self) -> bool {
		self.feed.read().watching
	}

	/// Record the catalog's clean end.
	fn finish(&self) {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		feed.finished = true;
	}

	/// Ready once the catalog ended cleanly.
	pub fn poll_finished(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.feed
			.poll_ref(
				waiter,
				|feed| if feed.finished { Poll::Ready(()) } else { Poll::Pending },
			)
			.map(|_| ())
	}

	/// Run `task` on the broadcaster's driver until it finishes or the returned [`Owner`] drops.
	pub fn spawn(&self, task: impl kio::Task<Output = ()> + Send + 'static) -> Owner {
		self.spawner.spawn(task)
	}

	/// The discontinuity sequence of rendition `key`'s next segment, which starts a new one when
	/// `broken` (see [`Discontinuities::stamp`]).
	pub fn stamp(&self, key: &Key, broken: bool) -> u64 {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		feed.discontinuities.stamp(key, broken)
	}

	/// Why the catalog failed, if it did.
	pub fn failure(&self) -> Option<crate::Error> {
		self.feed.read().failed.clone()
	}

	/// List every rendition under `generation` from now on.
	///
	/// Replacing a generation drops what was listed under it and the inits built from it: those
	/// belong to the run it named. The first one only labels the run already flowing, so an
	/// embedder that supplies it right after construction loses nothing to a race with the first
	/// records. A cut set keeps its generation, so its ended playlists keep their URLs.
	pub fn set_generation(&self, generation: Option<Arc<str>>) {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		if feed.generation == generation || feed.cut {
			return;
		}
		let restart = feed.generation.is_some();
		feed.generation = generation.clone();
		if restart {
			self.text_epoch.fetch_add(1, Ordering::AcqRel);
			feed.discontinuities.restart();
			feed.media_edges.clear();
			feed.media_edge = None;
			feed.audio_starts.clear();
		}
		let live = feed.live();
		drop(feed);
		for rendition in &live {
			if restart {
				rendition.restart(generation.clone());
			} else {
				rendition.label_run(generation.clone());
			}
		}
	}

	/// End every window, including those only a cursor still holds (see [`Producer::cut`]).
	fn cut(&self) {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		feed.cut = true;
		let live = feed.live();
		drop(feed);
		for rendition in &live {
			rendition.cut();
		}
	}

	/// Fail every window with `err`, so no playlist reads as finished.
	fn fail(&self, err: crate::Error) {
		let mut feed = self.feed.write().unwrap_or_else(|_| unreachable!("fanout is open"));
		if feed.failed.is_some() || feed.cut {
			return;
		}
		feed.failed = Some(err.clone());
		let live = feed.live();
		drop(feed);
		for rendition in &live {
			rendition.fail(err.clone());
			rendition.close();
		}
	}
}

impl Producer {
	/// Ready once at least one rendition has a playable media playlist, or the set closed.
	pub fn poll_ready(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll_ref(waiter, |current| {
				if current
					.renditions
					.values()
					.filter(|rendition| rendition.kind != Kind::Text)
					.any(|rendition| rendition.poll_playable(waiter).is_ready())
				{
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
			.map(|_| ())
	}

	/// A player keeps the first master's variants. Wait for every enabled, non-refused
	/// rendition, since either audio or video can list a segment first. One whose broadcast is
	/// unannounced is waited on only if nothing else can be listed, as an offline include is.
	pub(crate) fn poll_advertised(&self, waiter: &kio::Waiter) -> Poll<()> {
		let poll = self.state.poll_ref(waiter, |current| {
			let (renditions, _) = current.listed();
			let advertised =
				|rendition: &Arc<Rendition>| rendition.is_enabled() && rendition.poll_advertised(waiter).is_ready();
			let mut listable = renditions
				.values()
				.filter(|rendition| {
					rendition.kind != Kind::Text && rendition.is_enabled() && rendition.poll_servable(waiter)
				})
				.peekable();
			// A closed catalog can't add a rendition, so an empty or refused final set is settled.
			let ready = if current.is_closed() || listable.peek().is_some() {
				listable.all(advertised)
			} else {
				renditions
					.values()
					.filter(|rendition| rendition.kind != Kind::Text)
					.any(advertised)
			};
			if ready { Poll::Ready(()) } else { Poll::Pending }
		});
		match poll {
			Poll::Ready(Ok(())) => Poll::Ready(()),
			// Even after catalog closure the pending media window will wake this waiter.
			Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
		}
	}

	/// Whether any included rendition can be listed, once the catalog and all enabled
	/// bindings have answered. No media track is needed to advertise a lazy rendition.
	///
	/// Wakes `waiter` once the answer may change, even when ready.
	pub(super) fn poll_included(&self, waiter: &kio::Waiter) -> Poll<bool> {
		let mut settled = Poll::Pending;
		let _ = self.state.poll_ref(waiter, |current| {
			// Until the root supplies its grid even an enabled rendition has no binding.
			if !current.is_closed() && current.sync.is_none_or(|sync| sync.interval.is_none()) {
				return Poll::Pending;
			}
			let mut listable = false;
			for rendition in current.listed().0.values() {
				if rendition.kind != Kind::Text && rendition.is_enabled() && rendition.poll_servable(waiter) {
					listable |= ready!(rendition.poll_resolved(waiter));
				}
			}
			settled = Poll::Ready(listable);
			// The next catalog can add a variant or disable one, so keep waiting on it.
			Poll::<()>::Pending
		});
		settled
	}

	/// Whether a catalog was ever read.
	#[cfg(feature = "server")]
	pub(crate) fn is_catalogued(&self) -> bool {
		self.state.read().sync.is_some()
	}

	/// Ready once a catalog was read, or the set closed.
	pub(crate) fn poll_catalogued(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll_ref(waiter, |current| {
				if current.sync.is_some() {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			})
			.map(|_| ())
	}

	/// Wait until a catalog lists a rendition or closes, so a recorded master does not answer
	/// before an unnumbered catalog has declared its interval.
	#[cfg(feature = "server")]
	pub(crate) fn poll_listed(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.state.poll_ref(waiter, |current| {
			if !current.listed().0.is_empty() || current.finished.is_some() {
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}) {
			Poll::Ready(Ok(())) | Poll::Ready(Err(_)) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Enroll freshly created renditions with what their siblings share, and start following
	/// their own records.
	///
	/// A playlist URI keeps one `EXT-X-TARGETDURATION` while its rendition stays in the catalog
	/// (RFC 8216 6.2.1). The target is derived rather than stored per name, so a publisher
	/// churning names can't grow the feed: a new rendition gets the larger of its own declared
	/// duration and the [baseline](Feed::baseline), the longest the first batch declared.
	/// Renditions listed first all agree. A reconfigured rendition's replacement keeps its
	/// predecessor's (see [`Rendition::after`]), which already covers the baseline. One that
	/// leaves and returns gets the target its declaration derives: the same unless a reconfigure
	/// had kept an older one.
	fn register(&self, added: Vec<Rendition>) -> Vec<Arc<Rendition>> {
		// Most catalog updates only revise estimates; writing the feed would wake every cursor.
		if added.is_empty() {
			return Vec::new();
		}
		let mut guard = self
			.fanout
			.feed
			.write()
			.unwrap_or_else(|_| unreachable!("fanout is open"));
		let feed = &mut *guard;
		// Fixed by the first batch, while each target is still its own declared duration.
		let baseline = *feed
			.baseline
			.get_or_insert_with(|| added.iter().map(Rendition::target_duration).max().unwrap_or(1));
		let added: Vec<_> = added
			.into_iter()
			.map(|rendition| {
				let target_duration = rendition.target_duration().max(baseline);
				let rendition = Arc::new(rendition.pin(target_duration));
				rendition.label_run(feed.generation.clone());
				if let Some(err) = &feed.failed {
					rendition.fail(err.clone());
					rendition.close();
				}
				feed.targets.push((rendition.key(), Arc::downgrade(&rendition)));
				rendition
			})
			.collect();
		// Pruned here, so a catalog that keeps replacing renditions holds only the live ones.
		feed.targets.retain(|(_, target)| target.strong_count() > 0);
		let live: BTreeSet<Key> = feed.targets.iter().map(|(key, _)| key.clone()).collect();
		feed.discontinuities.retain(&live);
		let failed = feed.failed.is_some();
		let watching = feed.watching;
		// Started once the feed's lock is released: a watcher holds its claim while it stamps
		// the feed, so starting one under the feed's lock would take the two in both orders.
		drop(guard);
		if !failed && watching && !self.fanout.lazy {
			for rendition in &added {
				if rendition.autoselect() {
					rendition.watch();
				}
			}
		}
		added
	}

	/// Hold every video and audio track `catalog` lists subscribed in `waiting`, releasing those
	/// it no longer lists.
	fn wait(&self, source: &moq_mux::Source, catalog: &Catalog, waiting: &mut BTreeMap<Key, (Held, Owner)>) {
		use hang::catalog::Reference;
		let live_video = catalog
			.video
			.renditions
			.values()
			.any(|config| config.enabled && config.end.is_none());
		let live_audio = catalog
			.audio
			.renditions
			.values()
			.any(|config| config.enabled && config.end.is_none());
		let live_text = catalog.text.renditions.values().any(|config| config.end.is_none());
		let video = catalog
			.video
			.renditions
			.iter()
			.filter(move |(_, config)| !skip_windowed(config.start, config.end, live_video, false))
			.map(|(name, config)| {
				let reference = (config.broadcast.clone(), config.track(name).to_string());
				((Kind::Video, name.clone()), reference)
			});
		let audio = catalog
			.audio
			.renditions
			.iter()
			.filter(move |(_, config)| config.autoselect && !skip_windowed(config.start, config.end, live_audio, false))
			.map(|(name, config)| {
				let reference = (config.broadcast.clone(), config.track(name).to_string());
				((Kind::Audio, name.clone()), reference)
			});
		let text = catalog
			.text
			.renditions
			.iter()
			.filter(move |(_, config)| !skip_windowed(config.start, config.end, live_text, false))
			.map(|(name, config)| {
				let reference = (config.broadcast.clone(), config.track(name).to_string());
				((Kind::Text, name.clone()), reference)
			});
		let listed: BTreeMap<Key, Held> = video.chain(audio).chain(text).collect();
		// A rendition that now names another track drops the old hold for a new one.
		waiting.retain(|key, (held, _)| listed.get(key) == Some(held));
		for (key, held) in listed {
			if waiting.contains_key(&key) {
				continue;
			}
			let (broadcast, track) = &held;
			let Ok(binding) = source.bind(broadcast.as_ref()) else {
				continue;
			};
			let sibling = source.resolve_reference(broadcast.as_ref()) != source.resolve_reference(None);
			let enforce_named = self.fanout.named && sibling;
			let track_name = track.clone();
			let owner = self.fanout.spawn(Hold::Opening(
				binding
					.open(move |broadcast| {
						if enforce_named
							&& !broadcast
								.info()
								.identity
								.as_ref()
								.is_some_and(|identity| !identity.is_minted())
						{
							return Err(moq_net::Error::Stream(moq_net::StreamError::NotFound).into());
						}
						let track = broadcast.meta(&track_name)?.unmetered();
						let subscribing = track.subscribe(moq_net::track::Subscription::default()).into_inner();
						Ok(Unmetered { track, subscribing })
					})
					.into_inner(),
			));
			waiting.insert(key, (held, owner));
		}
	}

	/// Reconcile the rendition set with a complete catalog snapshot. Removed or reconfigured
	/// renditions are closed (so cursors over them end) before replacements become visible.
	///
	/// A disabled rendition stays in the set, serving its window and media playlist, and is only
	/// left out of the master playlist. Closing it would end its playlist
	/// with `EXT-X-ENDLIST`, which reads as a finished broadcast, and a rendition that
	/// re-enables keeps its media sequence and history.
	///
	/// "Reconfigured" means the media itself changed (see [`Rendition::matches_video`]). A
	/// rendition whose entry only edits its bitrate, jitter, or framerate is kept as-is and just
	/// takes the new advertised bitrate.
	///
	/// Renditions join the set only once the catalog's `sync.interval` is known: declared, which a
	/// publisher measures over its first second or group when it knows no GOP, or filled in by the
	/// root watcher from [`Config::fallback_interval`](super::Config::fallback_interval).
	/// Without that grid nothing numbers their segments, so none is listed or reported as
	/// [`Event::Added`]. The interval is fixed for a broadcast identity; should the one passed here
	/// change anyway, every rendition is rebuilt on the new grid (a root watcher
	/// keeps passing the interval it pinned instead). Returns whether it numbered a new rendition.
	///
	/// `source` holds the broadcast the snapshot was read from, so each rendition serves media
	/// from that same broadcast rather than whatever is at the path by the time it is asked. A
	/// rendition whose `broadcast` reference escapes above the origin root names no broadcast at
	/// all, so it is dropped with a warning rather than served. So is a rendition named `""`, `.`, or
	/// `..`, which no URL path segment can address, so the master playlist and
	/// the router agree on what is served.
	pub fn sync(&self, source: &moq_mux::Source, catalog: &Catalog) -> bool {
		let clock = catalog.sync.clock;
		let interval = catalog.sync.interval;

		let Ok(mut current) = self.state.write() else {
			return false;
		};
		current.sync = Some(catalog.sync);

		// Renditions the catalog dropped or reconfigured. Retire each as it goes so any cursor
		// over it drains and ends, instead of parking on a window that never finishes -- the
		// cursor's own `Arc<Rendition>` would otherwise keep it alive.
		let stale: Vec<Key> = current
			.renditions
			.iter()
			.filter(|((kind, name), rendition)| match kind {
				_ if interval != Some(rendition.interval()) => true,
				Kind::Video => !catalog
					.video
					.renditions
					.get(name)
					.is_some_and(|config| rendition.matches_video(config)),
				Kind::Audio => !catalog
					.audio
					.renditions
					.get(name)
					.is_some_and(|config| rendition.matches_audio(config)),
				Kind::Text => !catalog
					.text
					.renditions
					.get(name)
					.is_some_and(|config| rendition.matches_text(config)),
			})
			.map(|(key, _)| key.clone())
			.collect();
		// A replacement lists the segments its retired predecessor won't, so no segment is muxed
		// under both configs.
		let mut handoffs = BTreeMap::new();
		let mut removed = BTreeMap::new();
		for key in stale {
			if let Some(rendition) = current.renditions.remove(&key) {
				let successor = match &key {
					(Kind::Video, name) => catalog.video.renditions.get(name),
					(Kind::Audio, _) => None,
					(Kind::Text, _) => None,
				};
				handoffs.insert(key.clone(), rendition.retire(successor));
				removed.insert(key, rendition);
			}
		}

		// Until the interval is declared, nothing is listed, but every media track is held wanted.
		let current = &mut *current;
		match interval {
			Some(_) => {
				current.pending = None;
				current.waiting.clear();
			}
			None if !self.fanout.lazy && self.fanout.watching() => self.wait(source, catalog, &mut current.waiting),
			None if !self.fanout.lazy => {
				current.pending = Some((source.clone(), catalog.clone()));
				current.waiting.clear();
			}
			None => current.waiting.clear(),
		}

		let mut live = catalog.clone();
		live.retain_current();
		let listed_keys: BTreeSet<Key> = catalog
			.video
			.renditions
			.keys()
			.map(|name| (Kind::Video, name.clone()))
			.chain(catalog.audio.renditions.keys().map(|name| (Kind::Audio, name.clone())))
			.chain(catalog.text.renditions.keys().map(|name| (Kind::Text, name.clone())))
			.collect();
		current.warned_windows.retain(|key| listed_keys.contains(key));
		let live_video = catalog
			.video
			.renditions
			.values()
			.any(|config| config.enabled && config.end.is_none());
		let live_audio = catalog
			.audio
			.renditions
			.values()
			.any(|config| config.enabled && config.end.is_none());
		let live_text = catalog.text.renditions.values().any(|config| config.end.is_none());
		let mut added = Vec::new();
		let mut started = Vec::new();
		let video = catalog.video.renditions.iter().filter(|_| interval.is_some());
		let audio = catalog.audio.renditions.iter().filter(|_| interval.is_some());
		for (name, video) in video {
			if !master::is_path_segment(name) {
				tracing::warn!(
					rendition = name,
					"ignoring video rendition not named as a URL path segment"
				);
				continue;
			}
			let key = (Kind::Video, name.clone());
			let existing = current.renditions.contains_key(&key);
			if skip_windowed(video.start, video.end, live_video, existing) {
				warn_windowed(&mut current.warned_windows, &key, video.start, video.end);
				if let Some(rendition) = current.renditions.get(&key) {
					rendition.refresh(Metadata::from(video).current(false));
				}
				continue;
			}
			if let Some(rendition) = current.renditions.get(&key) {
				// Survived the stale pass, so it decodes the same: keep its window, its cached
				// init segment and its media sequence, and just take the new bitrate, framerate,
				// and `enabled` flag.
				rendition.refresh(Metadata::from(video).current(live.video.renditions.contains_key(name)));
				continue;
			}
			let interval = interval.expect("filtered above");
			match Rendition::video(name.clone(), video, source, interval, clock, self.fanout()) {
				Ok(rendition) => {
					rendition.refresh(Metadata::from(video).current(live.video.renditions.contains_key(name)));
					added.push(rendition.after(handoffs.get(&key)));
				}
				Err(err) => tracing::warn!(rendition = name, %err, "ignoring unservable video rendition"),
			}
		}
		for (name, audio) in audio {
			if !master::is_path_segment(name) {
				tracing::warn!(
					rendition = name,
					"ignoring audio rendition not named as a URL path segment"
				);
				continue;
			}
			let key = (Kind::Audio, name.clone());
			let existing = current.renditions.contains_key(&key);
			if skip_windowed(audio.start, audio.end, live_audio, existing) {
				warn_windowed(&mut current.warned_windows, &key, audio.start, audio.end);
				if let Some(rendition) = current.renditions.get(&key) {
					rendition.refresh(Metadata::from(audio).current(false));
				}
				continue;
			}
			if let Some(rendition) = current.renditions.get(&key) {
				let was_autoselect = rendition.autoselect();
				rendition.refresh(Metadata::from(audio).current(live.audio.renditions.contains_key(name)));
				if !was_autoselect && rendition.autoselect() && self.fanout.watching() && !self.fanout.lazy {
					started.push(rendition.clone());
				}
				continue;
			}
			let interval = interval.expect("filtered above");
			match Rendition::audio(name.clone(), audio, source, interval, clock, self.fanout()) {
				Ok(rendition) => {
					rendition.refresh(Metadata::from(audio).current(live.audio.renditions.contains_key(name)));
					added.push(rendition.after(handoffs.get(&key)));
				}
				Err(err) => tracing::warn!(rendition = name, %err, "ignoring unservable audio rendition"),
			}
		}
		let text = catalog.text.renditions.iter().filter(|_| interval.is_some());
		for (name, text) in text {
			if !master::is_path_segment(name) {
				tracing::warn!(
					rendition = name,
					"ignoring text rendition not named as a URL path segment"
				);
				continue;
			}
			let key = (Kind::Text, name.clone());
			let existing = current.renditions.contains_key(&key);
			if skip_windowed(text.start, text.end, live_text, existing) {
				warn_windowed(&mut current.warned_windows, &key, text.start, text.end);
				if let Some(rendition) = current.renditions.get(&key) {
					rendition.refresh(Metadata::from(text).current(false));
				}
				continue;
			}
			if let Some(rendition) = current.renditions.get(&key) {
				rendition.refresh(Metadata::from(text).current(live.text.renditions.contains_key(name)));
				rendition.refresh_text(text);
				continue;
			}
			let interval = interval.expect("filtered above");
			match Rendition::text(name.clone(), text, source, interval, clock, self.fanout()) {
				Ok(rendition) => {
					rendition.refresh(Metadata::from(text).current(live.text.renditions.contains_key(name)));
					added.push(rendition.after(handoffs.get(&key)));
				}
				Err(err) => tracing::warn!(rendition = name, %err, "ignoring unservable text rendition"),
			}
		}
		let added = self.register(added);
		let numbered = !added.is_empty();
		for rendition in added {
			current
				.renditions
				.insert((rendition.kind, rendition.name.clone()), rendition);
		}
		for rendition in started {
			rendition.watch();
		}
		if current.renditions.is_empty()
			&& (!catalog.video.renditions.is_empty() || !catalog.audio.renditions.is_empty())
		{
			tracing::debug!("the catalog declares no join interval yet; nothing to serve");
		}

		// Rank once per catalog update, keeping playlist reads linear. Updating state also wakes
		// the master's long-poll when metadata changes without replacing a rendition.
		let audio = catalog
			.audio
			.ranked()
			.filter_map(|(name, _)| current.renditions.get(&(Kind::Audio, name.clone())))
			.map(Arc::downgrade)
			.collect();
		let audio = std::mem::replace(&mut current.audio, audio);
		// Only an update that empties the set keeps what it removed: while any rendition is
		// listed, a removed one is gone for good.
		let has_media = current
			.renditions
			.values()
			.any(|rendition| rendition.kind != Kind::Text);
		if has_media {
			current.emptied = None;
		} else if !removed.is_empty() {
			if let Some((kept, _)) = current.emptied.as_mut() {
				kept.extend(removed);
			} else {
				current.emptied = Some((removed, audio));
			}
		}
		numbered
	}
}

/// A cursor over one broadcast's rendition changes.
///
/// Each [`next`](Self::next) yields a single [`Event`]. The cursor keeps its own view of the
/// set it has reported, so it diffs against the producer independently of any other consumer:
/// a fresh consumer replays every current rendition as [`Event::Added`].
pub struct Consumer {
	state: kio::Consumer<State>,
	feed: kio::Consumer<Feed>,
	/// The renditions this cursor has already reported, by identity, so a reconfigure (a
	/// replaced `Arc`) is seen as a remove followed by an add.
	seen: BTreeMap<Key, Arc<Rendition>>,
}

impl Consumer {
	/// The next rendition change, or `None` after a clean catalog end or publisher takeover.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Event>>> {
		let Some(event) = std::task::ready!(self.poll_event(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		match &event {
			Event::Added(rendition) => {
				self.seen
					.insert((rendition.kind, rendition.name.clone()), rendition.clone());
			}
			Event::Removed { kind, name } => {
				self.seen.remove(&(*kind, name.clone()));
			}
		}
		Poll::Ready(Ok(Some(event)))
	}

	fn poll_event(&self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Event>>> {
		// A failed catalog cannot wait for the change stream to close.
		if let Poll::Ready(Ok(err)) = self
			.feed
			.poll(waiter, |feed| feed.failed.clone().map_or(Poll::Pending, Poll::Ready))
		{
			return Poll::Ready(Err(err));
		}
		match self
			.state
			.poll(waiter, |current| match next_change(&current.renditions, &self.seen) {
				Some(Change::Added(rendition)) => Poll::Ready(Event::Added(rendition.clone())),
				Some(Change::Removed((kind, name))) => Poll::Ready(Event::Removed {
					kind: *kind,
					name: name.clone(),
				}),
				None => Poll::Pending,
			}) {
			Poll::Ready(Ok(event)) => Poll::Ready(Ok(Some(event))),
			Poll::Ready(Err(state)) => Poll::Ready(match &state.finished {
				Some(result) => result.clone().map(|()| None),
				None => Err(crate::Error::IncompleteRecording),
			}),
			Poll::Pending => Poll::Pending,
		}
	}
}

/// One difference between a cursor's set and the broadcast's.
#[derive(Debug, PartialEq, Eq)]
enum Change<'a, T> {
	Added(&'a Arc<T>),
	Removed(&'a Key),
}

/// The single next change that reconciles `seen` toward `current`: removals (including the
/// remove half of a reconfigure) before additions. `None` once they match.
///
/// Walks both in key order, where entries that match cost a pointer comparison rather than one of
/// their names.
fn next_change<'a, T>(current: &'a BTreeMap<Key, Arc<T>>, seen: &'a BTreeMap<Key, Arc<T>>) -> Option<Change<'a, T>> {
	let mut current = current.iter().peekable();
	let mut added = None;
	for (key, rendition) in seen {
		loop {
			let next = match current.peek() {
				Some((_, next)) if Arc::ptr_eq(next, rendition) => break,
				Some(&(listed, next)) if listed < key => next,
				// Missing, or replaced by a reconfigure: report the old one gone. The replacement
				// (if any) is reported as an add on a later call, once this removal clears `seen`.
				_ => return Some(Change::Removed(key)),
			};
			added.get_or_insert(next);
			current.next();
		}
		current.next();
	}
	added
		.or_else(|| current.next().map(|(_, rendition)| rendition))
		.map(Change::Added)
}

#[cfg(test)]
mod change_test;

#[cfg(test)]
mod model;
#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn hls_window_filter_keeps_open_turns_and_finished_vod() {
		assert!(!skip_windowed(None, None, true, false));
		assert!(!skip_windowed(Some(1_600), None, true, false));
		assert!(skip_windowed(None, Some(1_200), true, false));
		assert!(skip_windowed(Some(0), Some(1_200), true, false));
		assert!(!skip_windowed(Some(0), Some(1_200), false, false));
	}

	#[test]
	fn hls_window_filter_keeps_a_finished_rendition_in_place() {
		assert!(!skip_windowed(None, Some(1_200), true, true));
	}

	#[test]
	fn hls_window_warning_is_deduplicated_by_kind_and_name() {
		let mut warned = BTreeSet::new();
		let key = (Kind::Audio, "first".to_string());
		warn_windowed(&mut warned, &key, Some(0), Some(1_200));
		warn_windowed(&mut warned, &key, Some(0), Some(1_200));
		assert_eq!(warned.len(), 1);
	}

	/// A set whose catalog closed before its first snapshot answers a lookup instead of
	/// locking its state a second time.
	#[cfg(feature = "server")]
	#[test]
	fn a_set_closed_before_its_catalog_answers_a_lookup() {
		let (spawner, _driver) = Spawner::new();
		let renditions = Producer::lazy(Duration::from_secs(16), spawner, false);
		renditions.close();
		assert!(matches!(
			renditions.poll_get(&kio::Waiter::noop(), Kind::Video, "v"),
			Poll::Ready(None)
		));
	}

	#[tokio::test(start_paused = true)]
	async fn cursors_end_only_with_a_finished_catalog() {
		let producer = Producer::spawned(Duration::from_secs(30));
		let mut cursor = producer.subscribe();
		assert!(cursor.poll_next(&kio::Waiter::noop()).is_pending());
		producer.finish(Ok(()));
		assert!(cursor.next().await.unwrap().is_none());
		assert!(cursor.next().await.unwrap().is_none());

		let producer = Producer::spawned(Duration::from_secs(30));
		let mut cursor = producer.subscribe();
		producer.close();
		assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));
		assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));

		let producer = Producer::spawned(Duration::from_secs(30));
		let mut cursor = producer.subscribe();
		drop(producer);
		assert!(matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)));
	}

	/// The tracks held subscribed while a catalog has no join interval are released once the set
	/// ends, however it ends, rather than staying subscribed while a consumer holds the set.
	#[tokio::test(start_paused = true)]
	async fn an_ended_set_releases_its_held_tracks() {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let broadcast = moq_net::broadcast::Info::new().produce();
		let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
		let mut catalog = Catalog::default();
		let video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		catalog.video.renditions.insert("video".to_string(), video);

		let ends: [fn(&Producer); 3] = [|set| set.finish(Ok(())), |set| set.cut(), |set| set.clear()];
		for end in ends {
			let producer = Producer::spawned(Duration::from_secs(30));
			let _cursor = producer.subscribe();
			producer.sync(&source, &catalog);
			assert_eq!(producer.state.read().waiting.len(), 1, "the track was not held");
			end(&producer);
			assert!(producer.state.read().waiting.is_empty(), "the hold outlived the set");
		}
	}

	/// A track held while the catalog has no join interval is the export's own demand, so a
	/// metered source counts no subscription, and no viewer, for it.
	#[tokio::test(start_paused = true)]
	async fn a_held_track_counts_no_viewer() {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let route = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let track = route
			.broadcast()
			.create_track(
				"video",
				moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
		let consumer = origin.consume().with_stats(
			registry
				.tier(moq_net::stats::Tier::default())
				.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer"))),
		);
		let resolved = consumer.request("live", None).await.expect("the broadcast resolves");
		let source = moq_mux::Source::new(consumer, resolved);
		let mut catalog = Catalog::default();
		let video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
		catalog.video.renditions.insert("video".to_string(), video);

		let producer = Producer::spawned(Duration::from_secs(30));
		let _cursor = producer.subscribe();
		producer.sync(&source, &catalog);
		for _ in 0..20 {
			tokio::task::yield_now().await;
		}
		assert!(track.subscription().is_some(), "the track was not held");
		let subscriptions: u64 = registry
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, traffic)| traffic.subscriptions_started + traffic.broadcasts_started)
			.sum();
		assert_eq!(subscriptions, 0, "the hold counted a viewer");
	}

	#[test]
	fn each_rendition_counts_its_own_discontinuities() {
		let video = (Kind::Video, "video".to_string());
		let audio = (Kind::Audio, "audio".to_string());
		let mut breaks = Discontinuities::default();
		assert_eq!(breaks.stamp(&video, false), 0);
		assert_eq!(
			breaks.stamp(&video, true),
			1,
			"the segment after a stop starts a new one"
		);
		assert_eq!(
			breaks.stamp(&audio, false),
			0,
			"a break in one rendition leaves the others"
		);
		breaks.restart();
		assert_eq!(breaks.stamp(&video, false), 2);
		assert_eq!(breaks.stamp(&audio, false), 1);
		let late = (Kind::Video, "late".to_string());
		assert_eq!(
			breaks.stamp(&late, false),
			1,
			"a rendition first seen starts at the run"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_failed_catalog_never_completes_a_cursor() {
		let producer = Producer::spawned(Duration::from_secs(30));
		let mut cursor = producer.subscribe();
		producer.finish(Err(crate::Error::NoVariants));
		assert!(matches!(
			cursor.next().await,
			Err(crate::Error::CatalogFailed { source }) if matches!(*source, crate::Error::NoVariants)
		));
		assert!(producer.fanout.failure().is_some());
	}

	// A cut ends the set before it cuts the windows. A catalog failure landing in that gap must
	// not fail the windows the cut keeps, nor leave the set and its windows disagreeing.
	#[tokio::test(start_paused = true)]
	async fn a_failure_racing_a_cut_is_dropped() {
		let producer = Producer::spawned(Duration::from_secs(30));
		let mut cursor = producer.subscribe();
		// The first half of `cut`: the set ends cleanly while its windows are not cut yet.
		if let Ok(mut state) = producer.state.write() {
			state.finished = Some(Ok(()));
		}
		producer.close();
		producer.finish(Err(crate::Error::NoVariants));
		assert!(producer.fanout.failure().is_none(), "the failure reached the windows");
		producer.cut();
		assert!(cursor.next().await.unwrap().is_none());
		assert!(producer.fanout.failure().is_none());
	}
}
