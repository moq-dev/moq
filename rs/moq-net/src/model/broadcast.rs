//! A broadcast is a named collection of tracks, split into a [Producer] and [Consumer] handle.
//!
//! A [Producer] creates tracks on demand: a [Consumer] subscribes by name, and the
//! producer either serves a track it already has or is handed a [`track::Request`] to
//! fill. Both handles are refcounted clones of one broadcast, which ends on
//! [`Producer::close`] or when the last producer drops. A broadcast has no finished state:
//! a publisher ends its content by finishing its tracks, and goes offline by closing.
//!
//! [Info] is the broadcast's static metadata, fixed for its lifetime.
use crate::{cache, datagram, stats, track};
use std::{
	collections::{HashSet, VecDeque},
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Poll, ready},
};

use crate::Error;

use super::slots::Slots;
use super::{RequestQueue, WeakCache, WeakEntry};

#[path = "listing.rs"]
mod listing;
// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
#[cfg(feature = "async")]
pub(crate) use listing::Owner;
pub use listing::{Kind, Listed, Lister, Tracks, TracksEvent};
pub(super) use listing::{ListOnAccept, Unlist};

/// A collection of media tracks that can be published and subscribed to.
///
/// Create via [`Info::produce`] to obtain both [`Producer`] and [`Consumer`] pair.
/// This is the broadcast's static identity, fixed for its lifetime.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Info {
	/// The cache pool this broadcast's tracks and groups inherit.
	pub pool: cache::Pool,

	/// Local ceiling on each track's max age: how long a superseded group stays fresh here.
	/// `None` imposes no ceiling.
	pub cache_duration: Option<std::time::Duration>,

	/// The path this broadcast is named by, which relative references in a catalog it
	/// serves (hang's `broadcast` field) resolve against.
	///
	/// [`origin::Producer::route`](super::origin::Producer::route) stamps
	/// the path the broadcast was created at, relative to the origin root (including through a
	/// scoped producer). Every [`Consumer`] an origin hands out is then re-stamped with the path
	/// *that handle* was requested or announced at, relative to its cursor's root, since the
	/// same broadcast can be reached under more than one name: a dynamic handler may serve a
	/// standalone broadcast at any path, and a rooted cursor names a broadcast more tightly
	/// than the origin does.
	///
	/// Empty (the default) for a standalone broadcast with no origin, which is then its own
	/// root: any `..` reference escapes.
	pub path: crate::Path,

	/// The identity of the route a [`Consumer`] was resolved through, naming the stream
	/// it reads.
	///
	/// Stamped on every [`Consumer`] an origin resolves, like [`Self::path`]. `None` for a
	/// handle not resolved through an origin.
	pub identity: Option<crate::Identity>,

	// What the frames this broadcast's groups are still receiving may allocate up front,
	// inherited from the origin handle that created it.
	pub(crate) frames: super::frame::Budget,

	// What the live edges of this broadcast's tracks may hold, shared with the session
	// ingesting it, inherited from the origin handle that created it.
	pub(crate) edges: cache::Edges,
}

impl Default for Info {
	fn default() -> Self {
		Self {
			pool: cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY)),
			cache_duration: None,
			path: crate::Path::default(),
			identity: None,
			frames: Default::default(),
			edges: Default::default(),
		}
	}
}

impl Info {
	/// Create a new broadcast with default metadata.
	pub fn new() -> Self {
		Self::default()
	}

	/// Consume this [Info] to create a producer that carries its metadata.
	///
	/// Keep the returned [`Producer`] alive for as long as the broadcast should stay
	/// available, and end it with [`Producer::close`]. See the note on [`Producer`].
	pub fn produce(self) -> Producer {
		Producer::new(self)
	}
}

#[derive(Default)]
struct BroadcastState {
	// Weak references for deduplication. Doesn't prevent track auto-close.
	// Keyed by the track's shared `Arc<str>` name (the same Arc the handle holds) and its
	// copy: a metadata copy is an entry apart from the payload one.
	// The cache reclaims closed entries incrementally on insert so a long-lived
	// broadcast churning distinct track names stays bounded by the live count.
	tracks: WeakCache<track::Key, track::TrackWeak>,

	// Shared across suffixes and producer clones; cache eviction must not reset IDs.
	unique: u64,

	// Pending requests keyed by track name, coalescing concurrent `track()` calls
	// and waiting for a dynamic handler to accept or deny them. A request leaves
	// here once handed out (the handler caches it in `tracks`, so lookups keep
	// coalescing onto it there).
	requests: RequestQueue<track::Key, track::Request>,

	// The tracks the broadcast lists, and the readers listing them; see [`Tracks`].
	listing: listing::ListingState,

	// Set once the broadcast ends: `Producer::close()` or the last producer-side
	// handle dropping. Every lookup after it answers `Unroutable`.
	closing: bool,

	// The tracks cached since each [`Demand`] handle last looked, by handle, so a
	// handle watches each track once rather than rescanning the table.
	demands: Slots<Vec<track::TrackWeak>>,

	// Datagram tracks, a namespace apart from stream tracks: published, requested, or
	// served. Weak, so a closed entry is reclaimed like a track's.
	datagrams: WeakCache<Arc<str>, datagram::Weak>,
	// Datagram tracks consumers asked for, waiting for a [`DatagramRequests`] to take them.
	datagram_requests: VecDeque<datagram::Request>,
	// Live [`DatagramRequests`] handles; a datagram track is requested only while one lives.
	datagram_handlers: usize,
	// Set on an origin's front: datagram lookups go to the source it serves from, if any.
	datagram_source: Option<Option<Consumer>>,
	// A session's source, relaying a peer's broadcast; see [`Consumer::has_local_datagrams`].
	relayed: bool,
	// Whether that peer names which kind a track is (moq-lite 07), rather than serving a name's
	// stream and datagram tracks as one (moq-lite 05/06, moq-transport); see
	// [`Consumer::distinguishes_kinds`].
	kinds: bool,
	// Whether its handler serves a metadata copy apart from the payload one; see
	// [`Consumer::track_meta`].
	meta: bool,
}

impl BroadcastState {
	/// Insert a track weak handle into the lookup, returning false if a live track
	/// already holds the name. A closed entry under the name is reclaimed.
	fn insert_track(&mut self, weak: track::TrackWeak) -> bool {
		self.cache_track(weak).is_none()
	}

	/// Mint a name no live track holds, as [`Producer::unique_name`] documents.
	fn unique_name(&mut self, suffix: &str) -> String {
		let separator = if suffix.starts_with(|c: char| c.is_ascii_digit()) {
			"-"
		} else {
			""
		};
		loop {
			let id = self.unique;
			self.unique = id.checked_add(1).expect("unique track IDs exhausted");
			let name = format!("{id}{separator}{suffix}");
			if !self.tracks.contains_key(&track::Key::payload(name.as_str())) {
				return name;
			}
		}
	}

	/// Cache a track under its name and hand it to every [`Demand`], unless a live track
	/// already holds the name, which is returned instead.
	fn cache_track(&mut self, weak: track::TrackWeak) -> Option<track::TrackWeak> {
		if let Some(live) = self.tracks.insert(weak.key().clone(), weak.clone()) {
			return Some(live);
		}
		for cached in self.demands.values_mut() {
			// A handle that stops polling must not pin every track it was handed. Headroom
			// for as many tracks as survive defers the next scan until the inbox doubles,
			// so a full inbox losing one track doesn't rescan it on every insert.
			if cached.len() == cached.capacity() {
				cached.retain(|track| !track.is_closed());
				cached.reserve(cached.len());
			}
			cached.push(weak.clone());
		}
		None
	}

	/// Resolve every name the broadcast never filled, so subscribers waiting on a
	/// [`track::Info`] that can no longer arrive fail with `err` instead of parking.
	///
	/// Covers a reservation nobody accepted and a request still queued for a handler.
	/// A request a [`Requests`] already took is left alone: it may be in flight to a peer
	/// still serving it, and the handler answers or drops it. So is a track that carries
	/// its info: an end there is that publisher's call, and its cache stays readable.
	fn reject_unserved(&mut self, err: Error) {
		for request in self.requests.drain_queued() {
			request.reject(err.clone());
		}
		for request in self.datagram_requests.drain(..) {
			request.reject(err.clone());
		}
		self.datagram_source = None;
		for track in self.tracks.values() {
			track.reject(err.clone());
		}
	}

	/// End every listing, reporting each listed track whose producer declared its end as
	/// finished, though that producer still holds it in the table.
	fn close_listing(&mut self) {
		let finished: HashSet<Arc<str>> = self
			.tracks
			.values()
			.filter(|track| !track.key().meta && track.is_finished())
			.map(|track| track.name().clone())
			.collect();
		self.listing.close(|name| finished.contains(name));
	}

	/// The live track cached under `key`. Writing through the guard wakes every [`Demand`]
	/// watcher, so only reclaiming a closed entry writes: a hit or a miss just reads.
	fn live_track(state: &mut kio::Mut<'_, Self>, key: &track::Key) -> Option<track::TrackWeak> {
		let live = state.tracks.get(key);
		if live.is_none() && state.tracks.contains_key(key) {
			state.tracks.remove(key);
		}
		live
	}

	/// The track serving `key` now, published or requested, read without joining its demand.
	fn peek(state: &mut kio::Mut<'_, Self>, key: &track::Key) -> Option<kio::ConsumerPassive<track::TrackState>> {
		if let Some(weak) = Self::live_track(state, key) {
			return Some(weak.peek());
		}
		state.requests.get(key).map(|pending| pending.peek())
	}

	/// The entry a lookup of `name` reads: the metadata copy only where the handler serves
	/// one apart, and the payload copy otherwise, whose headers a metadata reader takes.
	fn key(&self, name: Arc<str>, meta: bool) -> track::Key {
		track::Key {
			name,
			meta: meta && self.meta,
		}
	}
}

/// Manages tracks within a broadcast.
///
/// Create tracks up front with [Self::create_track], reserve a name to fill in
/// later with [Self::reserve_track], or handle on-demand consumer requests via
/// [Self::requests].
///
/// # Lifetime
///
/// A broadcast lives until [`Self::close`] or until the last [`Producer`] (or
/// [`Requests`]) drops, whichever comes first; both end it the same way. A publisher
/// whose input ended cleanly finishes its tracks first: a subscriber still catching up
/// drains them after the close. Children
/// do *not* keep it alive: cloning a [`Consumer`] or holding a [`track::Producer`]
/// does nothing for the broadcast's lifetime.
#[derive(Clone)]
pub struct Producer {
	// Held behind an Arc so each track born from this broadcast can inherit a shared
	// handle (threaded down by [`Self::create_track`] / [`Self::reserve_track`]).
	info: Arc<Info>,

	// Broadcast liveness, shared with every `Requests`. Consumers watch it (read-only)
	// for close; the guard ends the broadcast when the last of those handles drops.
	alive: Arc<Alive>,

	// Track registry plus the dynamic request queue, mutated by producers and
	// consumers alike under one lock.
	state: kio::Shared<BroadcastState>,

	// Ingress stats scope, set by a tagged `origin::Producer` at
	// `route`. Inherited by the tracks this producer creates. Empty
	// (no-op) for an untagged broadcast.
	stats: stats::Scope,
}

impl Producer {
	/// Create a producer for the given broadcast metadata. Prefer [`Info::produce`].
	pub fn new(info: Info) -> Self {
		let state = kio::Shared::<BroadcastState>::default();
		Self {
			info: Arc::new(info),
			alive: Alive::new(state.clone()),
			state,
			stats: stats::Scope::default(),
		}
	}

	/// Attach an ingress stats scope, inherited by the tracks created on this
	/// broadcast. Set by a tagged `origin::Producer` at `route`.
	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// Run `hook` once the broadcast closes: on [`Self::close`], an abort, or the last
	/// producer-side handle dropping. Runs at once on a broadcast already closed. One hook
	/// per broadcast: the route that owns it, which retracts when it closes.
	pub(super) fn on_close(&self, hook: Box<dyn FnOnce() + Send>) {
		{
			let mut slot = self.alive.on_close.lock();
			debug_assert!(slot.is_none(), "a close hook was already installed");
			if !self.alive.state.lock().closing {
				*slot = Some(hook);
				return;
			}
		}
		hook();
	}

	/// Serve metadata lookups ([`Consumer::track_meta`]) from a metadata copy apart from the
	/// payload one, which this broadcast's [`Requests`] handler fills with frame headers
	/// alone. Only a handler that can do so sets it: a lite-07 session, asking upstream with
	/// a metadata subscription, or an origin front, splicing each copy from its routes.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn serve_meta(&self) {
		self.state.lock().meta = true;
	}

	/// Answer track requests only while `validity` holds, ending the broadcast once it
	/// lapses. Set when a session mints a source, before any handle is shared.
	pub(crate) fn with_validity(mut self, validity: RequestValidity) -> Self {
		Arc::get_mut(&mut self.alive)
			.expect("validity is set on a fresh broadcast")
			.validity = validity;
		self
	}

	/// The broadcast's static metadata, fixed when it was created.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// A watch-only handle to whether anyone reads the broadcast. See [`Demand`].
	pub fn demand(&self) -> Demand {
		Demand::new(self.alive.token.consume().passive(), self.state.clone())
	}

	/// Produce a new track and insert it into the broadcast, or `None` while a live track
	/// holds the name.
	///
	/// A track a [`Requests`] handler served whose last producer dropped while read keeps holding
	/// its name until the handler answers the renewal. While the renewal is still queued,
	/// this fulfils it when `info` is the one the track was first accepted with, and otherwise
	/// replaces it, ending its readers with [`Error::MalformedTrack`](crate::Error::MalformedTrack)
	/// as an accept with another info would. Once the handler took it, this returns `None`.
	///
	/// Pass a name and an optional [`track::Info`], so a bare name works:
	/// `create_track("video", None)` creates an untimed track.
	///
	/// A track created here is never asked for again: dropping it unfinished while read ends its
	/// readers with [`Error::Dropped`](crate::Error::Dropped), or [`StreamError::Unroutable`](crate::StreamError::Unroutable)
	/// once the broadcast closed. Only a track a [`Requests`] handler served is renewed.
	///
	/// A track name carries one content: recreating it with different content, restarting at
	/// group 0 or continuing past its [`finish`](track::Producer::finish), is a protocol violation
	/// moq-net does not enforce. A recreated track continuing past earlier groups a relay may still
	/// hold calls [`track::Requests::drop_groups`]`(0..start)` before its first group at `start`.
	pub fn create_track(
		&self,
		name: impl Into<Arc<str>>,
		info: impl Into<Option<track::Info>>,
	) -> Option<track::Producer> {
		// Fulfilling a pending request wakes its readers, who may be polled inline and look this
		// broadcast up again: hold the wakes until the lock drops.
		let _hold = kio::hold();
		let (name, info) = (name.into(), info.into().unwrap_or_default());
		let mut state = self.state.lock();
		// A queued renewal this info would change is answered as its handler would answer it,
		// ending the readers that hold the old info. Under the lock, so the name passes straight
		// to the new track; the ended track's producer drops after it, since its last guard looks
		// this broadcast up.
		let key = track::Key::payload(name.clone());
		let replaced = match state.requests.get(&key) {
			Some(request) if request.conflicts(&info) => state
				.requests
				.take(&key)
				.map(|request| request.unlisted().accept(info.clone())),
			_ => None,
		};
		let track = self.insert_created(state, name, info);
		drop(replaced);
		track
	}

	fn insert_created(
		&self,
		mut state: kio::Mut<'_, BroadcastState>,
		name: Arc<str>,
		info: track::Info,
	) -> Option<track::Producer> {
		// A consumer may have requested this name before it existed (a live
		// [`Requests`] queues such requests). Creating the track fulfills that
		// request: its consumers resolve against this very producer. Without
		// this they would be stranded, since the name is taken the moment the
		// track exists, so no handler could ever serve their queue entry.
		if let Some(request) = state.requests.take(&track::Key::payload(name.clone())) {
			// Listed below, under the lock this holds, rather than by the accept.
			let track = request
				.unlisted()
				.with_stats(self.stats.clone())
				.homed(Home(self.state.clone()))
				.accept(info.clone());
			// Cache it like a served request so concurrent lookups coalesce. The
			// only live same-name entry is the request's own track, as a renewal's.
			let _ = state.cache_track(track.weak());
			let unlist = Unlist::list(&self.state, &mut state.listing, name, Listed::Track(info));
			return Some(track.listed(unlist));
		}

		let track = track::Producer::new(self.info.clone(), name.clone(), info.clone())
			.with_stats(self.stats.clone())
			.homed(Home(self.state.clone()));
		if !state.insert_track(track.weak()) {
			return None;
		}
		let unlist = Unlist::list(&self.state, &mut state.listing, name, Listed::Track(info));
		Some(track.listed(unlist))
	}

	/// Produce a new datagram track and insert it into the broadcast, listed until it ends.
	///
	/// Datagram tracks are a namespace apart from stream tracks, so this never conflicts with
	/// [`Self::create_track`]. Returns `None` while a live datagram track holds the name.
	///
	/// Moq-lite 05 and 06 carry it on its name's stream track subscriptions, but only those
	/// that start once it exists: create it before, or with, a stream track of the same name.
	/// See [`datagram`](crate::datagram).
	pub fn create_datagrams(&self, name: impl Into<Arc<str>>, info: datagram::Info) -> Option<datagram::Producer> {
		self.insert_datagrams(name.into(), info, true)
	}

	/// [`Self::create_datagrams`] for a track no listing ever names, as a session's datagram
	/// track riding a stream track's subscription, which serves a request rather than the
	/// broadcast's inventory.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn create_unlisted_datagrams(
		&self,
		name: impl Into<Arc<str>>,
		info: datagram::Info,
	) -> Option<datagram::Producer> {
		self.insert_datagrams(name.into(), info, false)
	}

	fn insert_datagrams(&self, name: Arc<str>, info: datagram::Info, listed: bool) -> Option<datagram::Producer> {
		let mut state = self.state.lock();
		let producer = match state.datagrams.get(name.as_ref()) {
			Some(live) => {
				// A consumer asked for it before it existed, and no handler took the request
				// yet: creating the track serves those consumers.
				let queued = state
					.datagram_requests
					.iter()
					.position(|request| live.same_channel(&request.weak()));
				let queued = queued?;
				let request = state.datagram_requests.remove(queued).expect("found above");
				request.with_stats(self.stats.clone()).accept(info)
			}
			None => {
				let producer = datagram::Producer::new(name.clone(), Some(info))
					.with_stats(self.stats.clone())
					.homed(Home(self.state.clone()));
				state.datagrams.insert(name.clone(), producer.weak());
				producer
			}
		};
		if !listed {
			return Some(producer);
		}
		let unlist = Unlist::list(&self.state, &mut state.listing, name, Listed::Datagrams(info));
		Some(producer.listed(unlist))
	}

	/// Answer datagram lookups from `source`, the broadcast an origin's front serves from,
	/// or refuse them with [`StreamError::Unroutable`] while it has none.
	pub(super) fn serve_datagrams_from(&self, source: Option<Consumer>) {
		self.state.lock().datagram_source = Some(source);
	}

	/// Reserve a track by name without finalizing its [`track::Info`], or `None` while a
	/// live track holds the name.
	///
	/// Returns a [`track::Request`] already discoverable by consumers; call
	/// [`track::Request::accept`] to set its info and start producing. Use this when
	/// the producer can't pick the track's properties (e.g. timescale) until it has
	/// inspected the media, the same shape as a consumer-driven
	/// [`Requests::poll_requested_track`].
	///
	/// Subscribers wait on the name until it is accepted, so a reservation the producer
	/// ends up never filling has to be dropped or rejected. Ending the broadcast
	/// resolves whatever is left.
	///
	/// Like [`Self::create_track`], the accepted track is never asked for again when it drops,
	/// and the same rules for reusing its name apply.
	pub fn reserve_track(&self, name: impl Into<Arc<str>>) -> Option<track::Request> {
		let name = name.into();
		let mut state = self.state.lock();
		let request = track::Request::new(self.info.clone(), name.clone())
			.with_stats(self.stats.clone())
			.homed(Home(self.state.clone()));
		if !state.insert_track(request.weak()) {
			return None;
		}
		Some(request.listed(ListOnAccept {
			state: self.state.clone(),
			name,
		}))
	}

	/// [`Self::reserve_track`] for a track no listing ever names, so only a reader who
	/// already knows the name finds it, such as a per-session track whose name the two
	/// sides agreed on.
	///
	/// Unlisted controls discovery, not authorization: anyone allowed to subscribe to the
	/// broadcast can read the track by name.
	pub fn reserve_unlisted_track(&self, name: impl Into<Arc<str>>) -> Option<track::Request> {
		let mut state = self.state.lock();
		let request = track::Request::new(self.info.clone(), name.into())
			.with_stats(self.stats.clone())
			.homed(Home(self.state.clone()));
		state.insert_track(request.weak()).then_some(request)
	}

	/// Create a track with a unique name using the given suffix.
	///
	/// Uses [`Self::unique_name`]; minted names are never reused, even after closure.
	pub fn unique_track(&self, suffix: &str, info: impl Into<Option<track::Info>>) -> track::Producer {
		// A consumer may already have requested the minted name: hold the wakes as
		// `create_track` does.
		let _hold = kio::hold();
		let mut state = self.state.lock();
		let name = state.unique_name(suffix);
		// Minted under the same lock, so no live track can hold the name.
		self.insert_created(state, name.into(), info.into().unwrap_or_default())
			.expect("a minted name is free")
	}

	/// Generate a unique track name from a suffix without creating the track.
	///
	/// Returns `{id}{suffix}` with an increasing ID shared across all suffixes and
	/// producer clones in this broadcast, skipping names already in the lookup.
	/// A digit-leading suffix gets a `-` separator so it cannot be confused with the ID.
	/// Minted names are never reused, even if no track is created or it is closed.
	/// Explicit calls to [`Self::create_track`] can still reuse names.
	///
	/// # Panics
	///
	/// Panics if the broadcast exhausts its `u64` IDs.
	pub fn unique_name(&self, suffix: &str) -> String {
		self.state.lock().unique_name(suffix)
	}

	/// Create a dynamic producer that handles on-demand track requests from consumers.
	pub fn requests(&self) -> Requests {
		Requests::new(
			self.info.clone(),
			self.alive.clone(),
			self.state.clone(),
			self.stats.clone(),
		)
	}

	/// Create a consumer of this one publisher's broadcast.
	///
	/// A view of this broadcast object, not of its path: a new publisher at the same
	/// path never feeds it, so it ends when this broadcast does. Go through
	/// an origin for a consumer that should not care which publisher serves the path.
	pub fn consume(&self) -> Consumer {
		Consumer {
			info: self.info.clone(),
			alive: self.alive.token.consume(),
			state: self.state.clone(),
			stats: stats::Scope::default(),
		}
	}

	/// End the broadcast for good, whether or not other clones are still alive.
	///
	/// Retracts its announcement and local discovery; a later [`super::origin::Route::announce`] fails
	/// with [`Error::Closed`]. Tracks already handed out carry on and end with their
	/// own finish or abort. Every later [`Consumer::track`], and every name reserved or
	/// still queued for a handler, answers [`StreamError::Unroutable`](crate::StreamError::Unroutable): the same answer an
	/// origin gives for a path nobody publishes. A request a [`Requests`] already took is
	/// left for that handler to answer.
	///
	/// Dropping the last producer does the same. Closing twice is a no-op.
	pub fn close(&self) {
		self.alive.close();
	}

	/// Whether any [`Consumer`] handle exists, which is not itself demand for a track.
	pub(super) fn is_held(&self) -> bool {
		self.alive.token.wanted()
	}

	/// `Ready(Ok)` once a [`Consumer`] handle exists, `Ready(Err)` once the broadcast ended.
	pub(super) fn poll_held(&self, waiter: &kio::Waiter) -> Poll<Result<(), kio::Closed>> {
		self.alive.token.poll_wanted_changed(waiter, false).map_ok(drop)
	}

	/// `Ready(Ok)` once no [`Consumer`] handle is left, `Ready(Err)` once the broadcast ended.
	pub(crate) fn poll_unheld(&self, waiter: &kio::Waiter) -> Poll<Result<(), kio::Closed>> {
		self.alive.token.poll_wanted_changed(waiter, true).map_ok(drop)
	}

	/// [`Self::close`], unless a [`Consumer`] holds the broadcast or a track it asked for
	/// still waits for a handler. Atomic with minting a consumer, so a holder either keeps
	/// the broadcast or only ever sees it closed. Returns whether the broadcast is closed.
	pub(crate) fn close_unheld(&self) -> bool {
		self.alive.close_unheld()
	}

	/// Return true if this is the same broadcast identity.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// Ends the broadcast on [`Producer::close`] or when the last [`Producer`] or
/// [`Requests`] drops, closing the liveness channel every [`Consumer`] watches.
///
/// A refcount rather than a "am I the last one?" check inside `Drop`: that answer is
/// a snapshot, and acting on it is exactly what invalidates it.
struct Alive {
	token: kio::Producer<()>,
	state: kio::Shared<BroadcastState>,
	// Run once the broadcast ends: on close or the last producer-side handle dropping.
	// The route owning the broadcast retracts through it. `None` for a standalone broadcast.
	on_close: kio::Lock<Option<Box<dyn FnOnce() + Send>>>,
	// How long a session's source still names the identity that minted it. Held on the
	// producer side, never by a consumer, so the selection it may hold is dropped by its
	// session rather than wherever the last consumer goes.
	validity: RequestValidity,
}

impl Alive {
	fn new(state: kio::Shared<BroadcastState>) -> Arc<Self> {
		Arc::new(Self {
			token: kio::Producer::default(),
			state,
			on_close: kio::Lock::new(None),
			validity: RequestValidity::default(),
		})
	}

	/// End the broadcast. See [`Producer::close`].
	fn close(&self) {
		{
			let mut state = self.state.lock();
			if std::mem::replace(&mut state.closing, true) {
				return;
			}
			// A name that was reserved or queued but never served can't arrive now,
			// and `Consumer::track` answers `Unroutable` for one asked about after this
			// point. Say the same to whoever asked earlier.
			state.reject_unserved(Error::Stream(crate::StreamError::Unroutable));
			state.close_listing();
		}
		let _ = self.token.close();
		self.retract();
	}

	/// See [`Producer::close_unheld`].
	fn close_unheld(&self) -> bool {
		let token = {
			let mut state = self.state.lock();
			if state.closing {
				return true;
			}
			// A queued track is a reader on its way that let go of its handle.
			if !state.requests.is_empty() || !state.datagram_requests.is_empty() {
				return false;
			}
			// Held under the lock a consumer's first mint takes, so none appears until the
			// close below lands.
			let token = match self.token.write_unwanted() {
				kio::Unwanted::Idle(token) => token,
				kio::Unwanted::Wanted => return false,
				kio::Unwanted::Closed => return true,
			};
			state.closing = true;
			state.reject_unserved(Error::Stream(crate::StreamError::Unroutable));
			state.close_listing();
			token
		};
		token.close();
		self.retract();
		true
	}

	/// Run the close hook, if any. Outside the hook's lock: the route's retraction
	/// re-syncs the origin's cursors under the origin's own lock.
	fn retract(&self) {
		let hook = self.on_close.lock().take();
		if let Some(hook) = hook {
			hook();
		}
	}
}

impl Drop for Alive {
	fn drop(&mut self) {
		self.close();
	}
}

/// Whether a path request still names the source that handed out its track.
#[derive(Clone, Default)]
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) enum RequestValidity {
	#[default]
	Unrestricted,
	Route(kio::Consumer<()>),
	Selected(std::sync::Arc<crate::model::origin_impl::Selection>),
	/// One period of a selection and its answering lease, captured by [`Self::start`].
	Period(
		kio::Consumer<()>,
		kio::Consumer<()>,
		// Keeps the selection registered, which is what keeps the two periods open.
		#[expect(dead_code, reason = "held only for its registration")]
		std::sync::Arc<crate::model::origin_impl::Selection>,
	),
}

impl RequestValidity {
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn token(route: Option<kio::Consumer<()>>) -> Self {
		route.map(Self::Route).unwrap_or_default()
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn for_source(route: &crate::origin::Claim, path: &crate::Path) -> Self {
		route
			.request_validity(path)
			.map(|selected| Self::Selected(std::sync::Arc::new(selected)))
			.unwrap_or_else(|| Self::Route(kio::Producer::new(()).consume()))
	}

	/// Capture one selection period so a pending request never revives after a replacement.
	pub(crate) fn start(&self) -> Self {
		match self {
			Self::Selected(selected) => Self::Period(selected.current(), selected.answering(), selected.clone()),
			other => other.clone(),
		}
	}

	pub(crate) fn check(&self, waiter: &kio::Waiter) -> Result<(), crate::Error> {
		match self {
			Self::Route(route) if route.poll_closed(waiter).is_ready() => {
				Err(crate::Error::Stream(crate::StreamError::Unroutable))
			}
			Self::Period(route, _, _) if route.poll_closed(waiter).is_ready() => {
				Err(crate::Error::Stream(crate::StreamError::Unroutable))
			}
			Self::Selected(_) => self.start().check(waiter),
			_ => Ok(()),
		}
	}

	/// [`Self::check`] for a request already sent but not yet answered: only another
	/// identity taking the path refuses it. A withdrawal leaves it to its answer, as
	/// moq-lite has the publisher conclude in-flight requests.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn check_unanswered(&self, waiter: &kio::Waiter) -> Result<(), crate::Error> {
		match self {
			Self::Period(_, answering, _) if answering.poll_closed(waiter).is_ready() => {
				Err(crate::Error::Stream(crate::StreamError::Unroutable))
			}
			Self::Selected(_) => self.start().check_unanswered(waiter),
			_ => Ok(()),
		}
	}
}

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Producer {
	pub fn assert_create_track(
		&mut self,
		name: impl Into<Arc<str>>,
		info: impl Into<Option<track::Info>>,
	) -> track::Producer {
		self.create_track(name, info).expect("should not have errored")
	}
}

/// A session-owned source broadcast, closed on drop even while the session's
/// serve machines still hold its [`Requests`].
///
/// A peer's retraction and a dead session end the source the same way: a broadcast
/// carries no end cause past this hop. Shared by the lite and IETF subscribers.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) struct SourceGuard(Producer);

impl SourceGuard {
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub fn new(producer: Producer, kinds: bool) -> Self {
		let mut state = producer.state.lock();
		state.relayed = true;
		state.kinds = kinds;
		drop(state);
		Self(producer)
	}
}

impl std::ops::Deref for SourceGuard {
	type Target = Producer;

	fn deref(&self) -> &Producer {
		&self.0
	}
}

impl Drop for SourceGuard {
	fn drop(&mut self) {
		self.0.close();
	}
}

/// Every handler a session's source answers with, registered before the source is served,
/// so nothing its requester asks of it first fails `NotFound` or lists as synced.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) struct SourceHandlers {
	pub tracks: Requests,
	pub datagrams: DatagramRequests,
	pub lister: Lister,
}

impl SourceHandlers {
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub fn new(tracks: Requests) -> Self {
		Self {
			datagrams: tracks.datagrams(),
			lister: tracks
				.lister()
				.expect("only the source answers its broadcast's listings"),
			tracks,
		}
	}
}

/// Handles on-demand track creation for a broadcast.
///
/// When a consumer requests a track that doesn't exist, the dynamic producer
/// picks up the request via [`Self::poll_requested_track`] and either
/// [`track::Request::accept`]s it with a concrete [`track::Info`] or
/// [`track::Request::reject`]s it. Dropped when no longer needed; pending requests
/// are automatically aborted.
///
/// A track served here is asked for again, once per reader joining, when its last producer
/// drops unfinished while a reader still wants it, so the reader carries on from the next
/// producer. Tracks made with [`Producer::create_track`] or [`Producer::reserve_track`] never
/// are. The next producer must continue the same content: see [`Producer::create_track`] for
/// reusing a track name.
#[derive(Clone)]
pub struct Requests {
	info: Arc<Info>,
	// Keeps the broadcast alive while a handler exists (mirrors a producer).
	alive: Arc<Alive>,
	state: kio::Shared<BroadcastState>,
	// Ingress stats scope, applied to the tracks this handler serves. Empty (no-op)
	// for an untagged broadcast.
	stats: stats::Scope,
	// Declared after `alive` so it drops second: when this was the broadcast's last
	// handle, `Alive` has already ended it and answered every queued request
	// `Unroutable`, so the handler's own `Dropped` rejection finds nothing left.
	_handler: Handler,
}

/// Counts one live [`Requests`], rejecting the queued requests when the last one drops.
struct Handler(kio::Shared<BroadcastState>);

impl Handler {
	fn new(state: kio::Shared<BroadcastState>) -> Self {
		state.lock().requests.add_handler();
		Self(state)
	}
}

impl Clone for Handler {
	fn clone(&self) -> Self {
		// Count each live handle, or dropping a clone would flip the handler count to
		// zero and future `track` calls would return `NotFound`.
		Self::new(self.0.clone())
	}
}

impl Drop for Handler {
	fn drop(&mut self) {
		// Decrement and reject under one lock, so a `track` call that saw a live
		// handler through the same lock can't slip a request past the rejection.
		let mut state = self.0.lock();
		if state.requests.remove_handler() {
			// No handlers left to fulfill pending requests; reject them so consumers
			// don't block forever on tracks nobody will serve.
			for request in state.requests.drain_queued() {
				request.reject(Error::Dropped);
			}
		}
	}
}

/// The broadcast a track was created or requested in: its closing ends a track still read when
/// its last producer leaves with `Unroutable`, and a track a [`Requests`] handler served is
/// requested again through it.
#[derive(Clone)]
pub(super) struct Home(kio::Shared<BroadcastState>);

impl Home {
	/// Whether the broadcast closed, taking no new track.
	pub(super) fn closing(&self) -> bool {
		self.0.read().closing
	}

	/// Whether a request queued now would reach a handler: the broadcast is open and one is live.
	pub(super) fn serves(&self) -> bool {
		let state = self.0.read();
		!state.closing && state.requests.has_handlers()
	}

	/// Queue `request` for a [`Requests`] to serve, as a lookup of its name would, handing it
	/// back when none can: the broadcast ended, no handler is alive, or another track or
	/// request holds the name.
	#[cfg_attr(
		target_pointer_width = "64",
		expect(
			clippy::result_large_err,
			reason = "hand the request back to end its readers without allocating"
		)
	)]
	pub(super) fn request(&self, request: track::Request) -> Result<(), track::Request> {
		let mut state = self.0.lock();
		let weak = request.weak();
		if state.closing
			|| state.requests.join(weak.key()).is_some()
			|| state
				.tracks
				.get(weak.key())
				.is_some_and(|live| !live.same_channel(&weak))
		{
			return Err(request);
		}
		state.requests.insert(weak.key().clone(), request)
	}
}

impl Requests {
	fn new(info: Arc<Info>, alive: Arc<Alive>, state: kio::Shared<BroadcastState>, stats: stats::Scope) -> Self {
		Self {
			info,
			alive,
			_handler: Handler::new(state.clone()),
			state,
			stats,
		}
	}

	/// The broadcast's static metadata, fixed when it was created.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// The next track a consumer requests, as a [`track::Request`] to serve.
	///
	/// Returns [`Error::Closed`] once the broadcast has ended, so a serving loop
	/// knows to stop and release its handle.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested_track(&mut self, waiter: &kio::Waiter) -> Poll<Result<track::Request, Error>> {
		// A source that no longer names the identity that minted it takes no new track:
		// ending it refuses what is queued with `Unroutable`, while the tracks it handed
		// out run on. Checked outside the broadcast lock, since the selection reads the origin.
		if self.alive.validity.check(waiter).is_err() {
			self.alive.close();
		}
		let mut state = ready!(self.state.poll(waiter, |state| {
			if state.requests.has_queued() || state.closing {
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}));

		if state.closing && !state.requests.has_queued() {
			return Poll::Ready(Err(Error::Closed));
		}

		let name = state.requests.pop().expect("predicate guaranteed a request");
		let pending = state.requests.remove(&name).expect("popped key must be pending");
		// Cache the served track so concurrent lookups coalesce onto it. If a live track already
		// holds the name (a publish raced the request), `insert` keeps it rather than shadowing it.
		let _ = state.cache_track(pending.weak());
		// Claimed after the lock is released, since claiming wakes the track's subscribers
		// and an inline executor can re-enter the broadcast from that wake. A close landing
		// in between rejects the request, as it would one still queued.
		drop(state);
		// Attribute the served track to this broadcast's ingress scope (no-op untagged).
		// Only a track a handler serves is asked for again when its producer drops while read.
		Poll::Ready(Ok(pending.claim().with_stats(self.stats.clone()).renewable()))
	}

	/// Create a consumer that can subscribe to tracks in this broadcast.
	pub fn consume(&self) -> Consumer {
		Consumer {
			info: self.info.clone(),
			alive: self.alive.token.consume(),
			state: self.state.clone(),
			stats: stats::Scope::default(),
		}
	}

	/// What a request to the peer for this source must still hold when it goes out, for
	/// an operation on a track the source already handed out.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn validity(&self) -> &RequestValidity {
		&self.alive.validity
	}

	/// A handler for the datagram tracks consumers ask for. Until one exists, asking for a
	/// datagram track nothing publishes fails with `Error::Stream(StreamError::NotFound)`.
	pub fn datagrams(&self) -> DatagramRequests {
		DatagramRequests::new(self.alive.clone(), self.state.clone(), self.stats.clone())
	}

	/// Answer the broadcast's track listings, for a handler that knows the tracks it
	/// would serve, such as a relay listing its upstream's. See [`Lister`].
	///
	/// A handler that serves any name on request takes none, so it lists nothing. One
	/// answer per broadcast: fails with [`Error::Duplicate`] while another lister exists.
	pub fn lister(&self) -> Result<Lister, Error> {
		Lister::new(self.state.clone())
	}

	/// Resolves once the broadcast ends, by [`Producer::close`] or every producer dropping.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.alive.token.poll_closed(waiter)
	}

	/// Return true if this is the same broadcast identity.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// Handles on-demand datagram tracks for a broadcast, like [`Requests`] does stream tracks.
///
/// Created by [`Requests::datagrams`]. When the last handle drops, the requests it never
/// took are rejected with [`Error::Dropped`].
pub struct DatagramRequests {
	// Keeps the broadcast alive while a handler exists, as `Requests` does.
	alive: Arc<Alive>,
	state: kio::Shared<BroadcastState>,
	stats: stats::Scope,
}

impl DatagramRequests {
	fn new(alive: Arc<Alive>, state: kio::Shared<BroadcastState>, stats: stats::Scope) -> Self {
		state.lock().datagram_handlers += 1;
		Self { alive, state, stats }
	}

	/// The next datagram track a consumer asks for, to accept or reject.
	///
	/// Returns [`Error::Closed`] once the broadcast has ended.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested(&mut self, waiter: &kio::Waiter) -> Poll<Result<datagram::Request, Error>> {
		if self.alive.validity.check(waiter).is_err() {
			self.alive.close();
		}
		let mut state = ready!(self.state.poll(waiter, |state| {
			match !state.datagram_requests.is_empty() || state.closing {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		match state.datagram_requests.pop_front() {
			Some(request) => Poll::Ready(Ok(request.with_stats(self.stats.clone()))),
			None => Poll::Ready(Err(Error::Closed)),
		}
	}
}

impl Clone for DatagramRequests {
	fn clone(&self) -> Self {
		Self::new(self.alive.clone(), self.state.clone(), self.stats.clone())
	}
}

impl Drop for DatagramRequests {
	fn drop(&mut self) {
		let mut state = self.state.lock();
		state.datagram_handlers -= 1;
		if state.datagram_handlers == 0 {
			for request in state.datagram_requests.drain(..) {
				request.reject(Error::Dropped);
			}
		}
	}
}

#[cfg(test)]
use futures::FutureExt;

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Requests {
	pub fn assert_request(&mut self) -> track::Request {
		kio::wait(|waiter| self.poll_requested_track(waiter))
			.now_or_never()
			.expect("should not have blocked")
			.expect("should not have errored")
	}

	pub fn assert_no_request(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_requested_track(waiter))
				.now_or_never()
				.is_none(),
			"should have blocked"
		);
	}
}

/// Subscribe to arbitrary broadcast/tracks.
///
/// Its close signal means this broadcast object ended, not that the path went
/// offline: announcements say whether a path is live, and a new publisher may
/// announce the same path again.
pub struct Consumer {
	info: Arc<Info>,
	// Broadcast liveness (read-only): watched for close.
	alive: kio::Consumer<()>,
	// Track registry plus request queue; a track handle's requests read the registry and enqueue.
	state: kio::Shared<BroadcastState>,
	// Egress stats scope, set by a tagged `origin::Consumer` at the broadcast
	// handoff. Inherited by the tracks subscribed through this handle. Empty (no-op)
	// for an untagged broadcast.
	stats: stats::Scope,
}

impl Clone for Consumer {
	fn clone(&self) -> Self {
		Self {
			info: self.info.clone(),
			alive: self.alive.clone(),
			state: self.state.clone(),
			stats: self.stats.clone(),
		}
	}
}

impl Consumer {
	/// Attach an egress stats scope, inherited by the tracks subscribed through this
	/// handle. Set by a tagged `origin::Consumer` at the broadcast handoff.
	pub(super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// Stamp the path this handle was handed out at, overriding [`Info::path`].
	///
	/// The origin applies it to every broadcast it resolves, because the name belongs to
	/// the (broadcast, cursor) pair rather than to the broadcast: what a catalog's relative
	/// references resolve against is where the *reader* found the broadcast, not where its
	/// producer happened to create it. Free when the two already agree, which is the case
	/// for a broadcast created at the path an unrooted cursor asks for.
	pub(super) fn with_path(mut self, path: crate::Path) -> Self {
		if self.info.path != path {
			let mut info = (*self.info).clone();
			info.path = path;
			self.info = Arc::new(info);
		}
		self
	}

	/// Stamp the identity of the route this handle was resolved through, overriding
	/// [`Info::identity`].
	pub(super) fn with_identity(mut self, identity: Option<crate::Identity>) -> Self {
		if self.info.identity != identity {
			let mut info = (*self.info).clone();
			info.identity = identity;
			self.info = Arc::new(info);
		}
		self
	}

	/// The broadcast's metadata, as reached through this handle.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// Get a lazy handle to a track on this broadcast.
	///
	/// Nothing is requested until the handle queries, subscribes, or fetches, each of
	/// which looks the name up again. Fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable) once the broadcast
	/// has ended, and `Error::Stream(StreamError::NotFound)` when nothing publishes the track and no
	/// [`Requests`] would serve a request for it.
	pub fn track(&self, name: &str) -> Result<track::Consumer, Error> {
		self.lookup(name, false)
	}

	/// Get a lazy handle to a track's metadata: its groups and each frame's header, without
	/// the payload. See [`meta`](crate::meta).
	///
	/// Fails as [`Self::track`] does.
	pub fn meta(&self, name: &str) -> Result<crate::meta::Consumer, Error> {
		self.track_meta(name).map(crate::meta::Consumer::new)
	}

	/// [`Self::track`] for what a metadata subscription reads: the metadata copy where the
	/// broadcast's handler serves one apart, as a lite-07 session does with a metadata
	/// subscription upstream, and otherwise the payload copy, whose headers the reader takes.
	pub(crate) fn track_meta(&self, name: &str) -> Result<track::Consumer, Error> {
		self.lookup(name, true)
	}

	fn lookup(&self, name: &str, meta: bool) -> Result<track::Consumer, Error> {
		let (key, current) = {
			let mut state = self.state.lock();
			// An ended broadcast serves nothing new, not even a track it still has:
			// the lookup answers what a fresh `request` for the path would.
			// Tracks already handed out are untouched.
			if state.closing {
				return Err(Error::Stream(crate::StreamError::Unroutable));
			}
			let key = state.key(name.into(), meta);
			let current = BroadcastState::peek(&mut state, &key);
			if current.is_none() && !state.requests.has_handlers() {
				return Err(Error::Stream(crate::StreamError::NotFound));
			}
			(key, current)
		};
		// Bound to *this* handle's view of the broadcast, so a catalog track resolves its
		// relative references against the path we were handed out at rather than the one
		// the producer was created at, and tagged with this broadcast's egress scope so its
		// subscriptions, fetches, and groups are attributed to the same broadcast.
		Ok(track::Consumer::lookup(key, self.info.clone(), self.clone(), current).with_stats(self.stats.clone()))
	}

	/// Consume the datagram track `name`, live from now.
	///
	/// Joins the track a producer publishes, or asks a [`DatagramRequests`] handler for it,
	/// whose answer the consumer reads. Fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable) once the broadcast
	/// has ended, and `Error::Stream(StreamError::NotFound)` when nothing publishes the track and no handler
	/// would serve a request for it.
	pub fn datagrams(&self, name: &str) -> Result<datagram::Consumer, Error> {
		let mut state = self.state.lock();
		if state.closing {
			return Err(Error::Stream(crate::StreamError::Unroutable));
		}
		if let Some(source) = &state.datagram_source {
			let source = source.clone().ok_or(Error::Stream(crate::StreamError::Unroutable))?;
			drop(state);
			return Ok(source.datagrams(name)?.with_stats(self.stats.clone()));
		}
		if let Some(live) = state.datagrams.get(name)
			&& let Some(consumer) = live.try_consume(self.stats.clone())
		{
			return Ok(consumer);
		}
		if state.datagram_handlers == 0 {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}
		let request = datagram::Request::new(name.into()).homed(Home(self.state.clone()));
		let consumer = request
			.weak()
			.try_consume(self.stats.clone())
			.expect("a fresh request is open");
		state.datagrams.insert(name.into(), request.weak());
		// Requests their readers left are withdrawn, so the queue holds only what someone
		// still waits for, however long a handler goes without taking any.
		state.datagram_requests.retain(|queued| !queued.is_closed());
		state.datagram_requests.push_back(request);
		Ok(consumer)
	}

	/// Join the datagram track `name` if one is published or already asked for, asking no
	/// handler for it otherwise. The reader adds no demand until `set_priority` is called:
	/// an existing stream subscription already carries this forwarding work.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn datagrams_live(&self, name: &str) -> Option<datagram::Consumer> {
		let state = self.state.lock();
		if state.closing {
			return None;
		}
		if let Some(source) = &state.datagram_source {
			let source = source.clone()?;
			drop(state);
			return Some(source.datagrams_live(name)?.with_stats(self.stats.clone()));
		}
		state.datagrams.get(name)?.observe(self.stats.clone())
	}

	/// Whether datagram lookups reach a local producer or handler, rather than a session that
	/// relays a peer's broadcast, here or at the source an origin serves this broadcast from.
	///
	/// A session always answers a lookup, and a moq-lite 05/06 one subscribes to the stream
	/// track of the same name to answer one, so a lite-05/06 publisher only asks a local one
	/// for a name's datagram track before its stream track answers.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn has_local_datagrams(&self) -> bool {
		let state = self.state.lock();
		match &state.datagram_source {
			Some(Some(source)) => {
				let source = source.clone();
				drop(state);
				source.has_local_datagrams()
			}
			Some(None) => false,
			None => !state.relayed,
		}
	}

	/// Whether the source of this broadcast keeps a name's stream track and datagram track
	/// apart: a local one, or a moq-lite 07 peer's. The others carry a name's two kinds on one
	/// subscription, so a datagram beside a stream track of that name may be the same
	/// subscription's.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn distinguishes_kinds(&self) -> bool {
		let state = self.state.lock();
		match &state.datagram_source {
			Some(Some(source)) => {
				let source = source.clone();
				drop(state);
				source.distinguishes_kinds()
			}
			Some(None) => false,
			None => !state.relayed || state.kinds,
		}
	}

	/// Whether a producer serves the stream track `name`, here or at the source an origin
	/// serves this broadcast from, rather than a request still waiting for an answer.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn publishes_track(&self, name: &str) -> bool {
		let mut state = self.state.lock();
		if BroadcastState::live_track(&mut state, &track::Key::payload(name)).is_some_and(|live| live.minted()) {
			return true;
		}
		let Some(Some(source)) = state.datagram_source.clone() else {
			return false;
		};
		drop(state);
		source.publishes_track(name)
	}

	/// Join the demand of the track serving `name`, requesting it from a [`Requests`]
	/// when nothing serves it yet. Registers the subscription before exposing demand.
	/// Errors as [`Self::track`] does.
	pub(super) fn resolve_track(
		&self,
		key: &track::Key,
		subscription: Option<&track::Subscription>,
	) -> Result<(kio::Consumer<track::TrackState>, Option<track::Preferences>), Error> {
		let mut state = loop {
			let mut state = self.state.lock();

			if state.closing {
				return Err(Error::Stream(crate::StreamError::Unroutable));
			}

			// Reuse a live producer if one is already publishing the track. A closed entry
			// is reclaimed and we fall through to a fresh request.
			let Some(weak) = BroadcastState::live_track(&mut state, key) else {
				break state;
			};
			// Join outside the lock: the subscription and the first consumer wake the
			// serving session, which may re-enter this broadcast. The track's own lock
			// still orders the join against its idle teardown.
			drop(state);
			if let Some(resolved) = weak.try_consume(subscription) {
				return Ok(resolved);
			}
			// It closed between the liveness probe and the count bump (an idle teardown
			// committing under us). Look again: `live_track` reclaims it and the track is
			// requested again, rather than handing back a consumer of a dead track.
		};

		if let Some(pending) = state.requests.join(key) {
			// Coalesce onto a queued request for the same name. Joining under the lock
			// wakes no subscription observer: only a handler that popped the request
			// can watch its subscriptions, and popping moves it to `tracks`.
			return Ok(pending.join(subscription));
		}

		// Allocate the name once and share the same Arc across the request, the
		// requests map, and the FIFO order. The request inherits the broadcast's
		// cache pool through its `Arc<Info>`, same as a producer-created track.
		let request = track::Request::new(self.info.clone(), key.clone()).homed(Home(self.state.clone()));
		let resolved = request.join(subscription);

		// With no handler alive to serve it, the request is dropped: `NotFound` beats
		// handing back a consumer that would only resolve `Dropped`.
		if state.requests.insert(key.clone(), request).is_err() {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}

		Ok(resolved)
	}

	/// Read the track serving `name` now, without joining its demand or requesting it.
	/// Once the broadcast has ended, `ended` stands in for a track it no longer serves.
	pub(super) fn peek_track(
		&self,
		key: &track::Key,
		ended: Option<&kio::ConsumerPassive<track::TrackState>>,
	) -> Option<kio::ConsumerPassive<track::TrackState>> {
		let mut state = self.state.lock();
		BroadcastState::peek(&mut state, key).or_else(|| ended.filter(|_| state.closing).cloned())
	}

	/// Returns true once the broadcast has ended.
	pub fn is_closed(&self) -> bool {
		self.alive.is_closed()
	}

	/// Whether the broadcast has ended, observed under the state lock. The origin's
	/// dispatcher treats a rejection from such a source as imminent detach rather
	/// than a strike.
	pub(super) fn is_closing(&self) -> bool {
		self.state.read().closing
	}

	/// Resolves once the broadcast ends, by [`Producer::close`] or every producer dropping.
	///
	/// The poll composes close-detection into a larger one without spawning a task
	/// per broadcast.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.alive.poll_closed(waiter)
	}

	/// Check if this is the exact same identity of a broadcast.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}

	/// Create a weak reference that doesn't keep the broadcast alive.
	///
	/// Used to deduplicate dynamically-served broadcasts in the origin: a live weak yields
	/// a shared clone, a closed one is discarded so the next request re-serves.
	pub(super) fn weak(&self) -> WeakConsumer {
		WeakConsumer {
			info: self.info.clone(),
			alive: self.alive.passive(),
			state: self.state.clone(),
		}
	}
}

/// A weak reference to a broadcast that doesn't prevent it from closing.
///
/// Mirrors [`track::TrackWeak`]: held by the origin's dynamic cache to share one
/// dynamically-served broadcast across repeat requests without pinning it alive.
/// Only the `alive` handle needs to be weak; a [`kio::Shared`] carries no liveness,
/// so holding the state outright pins nothing.
#[derive(Clone)]
pub(super) struct WeakConsumer {
	info: Arc<Info>,
	alive: kio::ConsumerPassive<()>,
	state: kio::Shared<BroadcastState>,
}

impl WeakConsumer {
	/// Upgrade to a full [`Consumer`] sharing the same broadcast state.
	pub fn consume(&self) -> Consumer {
		Consumer {
			info: self.info.clone(),
			alive: self.alive.consume(),
			state: self.state.clone(),
			stats: stats::Scope::default(),
		}
	}
}

impl super::WeakEntry for WeakConsumer {
	fn is_closed(&self) -> bool {
		self.alive.is_closed()
	}

	fn same_channel(&self, other: &Self) -> bool {
		self.state.is_clone(&other.state)
	}
}

/// A cloneable, watch-only handle to whether anyone reads a broadcast.
///
/// Obtained from [`Producer::demand`]. The broadcast is wanted while any of its tracks is
/// ([`track::Demand::wanted`] is `Some`) or a track request waits for a [`Requests`]
/// handler, so a publisher can follow its readers without holding every track's producer.
/// It's a weak handle: it neither keeps the broadcast alive nor counts as demand.
/// Each clone watches on its own, so its first
/// [`poll_wanted_changed`](Self::poll_wanted_changed) reports the current value.
pub struct Demand {
	alive: kio::ConsumerPassive<()>,
	state: kio::Shared<BroadcastState>,
	// This handle's inbox in [`BroadcastState::demands`].
	inbox: u64,
	// One watcher per track, each counting its track in `wanted` while the track is wanted,
	// so a reader coming or going re-polls only its own track.
	watchers: kio::Tasks<Watcher>,
	wanted: Arc<AtomicUsize>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	prev: Option<bool>,
}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self::new(self.alive.clone(), self.state.clone())
	}
}

impl Demand {
	fn new(alive: kio::ConsumerPassive<()>, state: kio::Shared<BroadcastState>) -> Self {
		let inbox = {
			let mut state = state.lock();
			let open = state
				.tracks
				.values()
				.filter(|track| !track.is_closed())
				.cloned()
				.collect();
			state.demands.insert(open)
		};
		Self {
			alive,
			state,
			inbox,
			watchers: kio::Tasks::new(),
			wanted: Arc::default(),
			prev: None,
		}
	}

	/// Whether the broadcast is open and any of its tracks is wanted or requested right now.
	pub fn wanted(&self) -> bool {
		if self.alive.is_closed() {
			return false;
		}
		let state = self.state.read();
		!state.requests.is_empty() || state.tracks.values().any(|track| track.is_wanted())
	}

	/// Resolves to [`wanted`](Self::wanted) once it differs from what this handle last
	/// returned: immediately on the first call, then on each change. Errors once the
	/// broadcast closes.
	///
	/// So `while !demand.wanted_changed().await? {}` waits for a reader, and
	/// `while demand.wanted_changed().await? {}` waits for the last one to leave.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_wanted_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, Error>> {
		if self.alive.poll_closed(waiter).is_ready() {
			return Poll::Ready(Err(Error::Dropped));
		}
		let requested = self.poll_cached(waiter);
		// Ready only while no track is watched; the parent waker is registered either way.
		let _ = self.watchers.poll(waiter);
		let wanted = requested || self.wanted.load(Ordering::Relaxed) > 0;
		if self.prev == Some(wanted) {
			return Poll::Pending;
		}
		self.prev = Some(wanted);
		Poll::Ready(Ok(wanted))
	}

	/// Watch the tracks cached since the last look, returning whether a track request is
	/// pending. Parks `waiter` on either changing.
	fn poll_cached(&mut self, waiter: &kio::Waiter) -> bool {
		loop {
			let mut requested = false;
			let polled = self.state.poll(waiter, |state| {
				requested = !state.requests.is_empty();
				match state.demands[self.inbox].is_empty() {
					true => Poll::Pending,
					false => Poll::Ready(()),
				}
			});
			let Poll::Ready(mut state) = polled else {
				return requested;
			};
			let cached = std::mem::take(&mut state.demands[self.inbox]);
			drop(state);
			for track in cached {
				self.watchers.push(Watcher {
					track: track.demand(),
					counted: false,
					wanted: self.wanted.clone(),
				});
			}
		}
	}
}

impl Drop for Demand {
	fn drop(&mut self) {
		self.state.lock().demands.remove(self.inbox);
	}
}

/// Counts one track in its [`Demand`] while the track is wanted.
struct Watcher {
	track: track::Demand,
	counted: bool,
	wanted: Arc<AtomicUsize>,
}

impl kio::Task for Watcher {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let state = self.track.poll_state(waiter);
		let wanted = state == track::DemandState::Active;
		if wanted != self.counted {
			self.counted = wanted;
			match wanted {
				true => self.wanted.fetch_add(1, Ordering::Relaxed),
				false => self.wanted.fetch_sub(1, Ordering::Relaxed),
			};
		}
		match state {
			track::DemandState::Closed => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}
}

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Consumer {
	pub fn assert_not_closed(&self) {
		assert!(
			kio::wait(|waiter| self.poll_closed(waiter)).now_or_never().is_none(),
			"should not be closed"
		);
	}

	pub fn assert_closed(&self) {
		assert!(
			kio::wait(|waiter| self.poll_closed(waiter)).now_or_never().is_some(),
			"should be closed"
		);
	}

	/// The tracks still open on the broadcast, whether or not anyone reads them.
	pub fn open_tracks(&self) -> usize {
		self.state
			.read()
			.tracks
			.values()
			.filter(|track| !track.is_closed())
			.count()
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::frame::Frame;

	#[test]
	fn a_subscription_is_registered_before_its_request_is_visible() {
		struct Serve {
			dynamic: std::sync::Mutex<Requests>,
			request: std::sync::Mutex<Option<track::Request>>,
			subscription: std::sync::Mutex<Option<Option<track::Subscription>>>,
		}
		impl std::task::Wake for Serve {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				let Poll::Ready(Ok(request)) = self.dynamic.lock().unwrap().poll_requested_track(&kio::Waiter::noop())
				else {
					return;
				};
				*self.subscription.lock().unwrap() = Some(request.subscription());
				*self.request.lock().unwrap() = Some(request);
			}
		}

		let producer = Info::new().produce();
		let serve = Arc::new(Serve {
			dynamic: std::sync::Mutex::new(producer.requests()),
			request: Default::default(),
			subscription: Default::default(),
		});
		let consumer = producer.consume().track("catalog").unwrap();
		let waiter = kio::Waiter::new(std::task::Waker::from(serve.clone()));
		assert!(serve.dynamic.lock().unwrap().poll_requested_track(&waiter).is_pending());
		let expected = track::Subscription::default().prioritized(3);
		let _pending = consumer.subscribe(expected.clone());
		assert_eq!(*serve.subscription.lock().unwrap(), Some(Some(expected)));
	}

	#[test]
	fn a_subscription_is_registered_before_its_demand_is_visible() {
		struct Inspect {
			track: track::Producer,
			seen: std::sync::Mutex<Option<Option<track::Subscription>>>,
		}
		impl std::task::Wake for Inspect {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				*self.seen.lock().unwrap() = Some(self.track.subscription());
			}
		}

		for lookup in [false, true] {
			let producer = Info::new().produce();
			let inspect = Arc::new(Inspect {
				track: producer.create_track("catalog", None).unwrap(),
				seen: Default::default(),
			});
			let waiter = kio::Waiter::new(std::task::Waker::from(inspect.clone()));
			assert_eq!(inspect.track.demand().poll_state(&waiter), track::DemandState::Idle);
			let consumer = if lookup {
				producer.consume().track("catalog").unwrap()
			} else {
				inspect.track.consume()
			};
			let expected = track::Subscription::default().prioritized(3);
			let _pending = consumer.subscribe(expected.clone());
			assert_eq!(*inspect.seen.lock().unwrap(), Some(Some(expected)), "lookup: {lookup}");
		}
	}

	#[test]
	fn a_subscription_wakes_its_observers_outside_the_broadcast_lock() {
		struct Reenter {
			broadcast: Consumer,
			woken: std::sync::atomic::AtomicBool,
		}
		impl std::task::Wake for Reenter {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				// Deadlocks if the subscribe that woke us still holds the broadcast lock.
				let _ = self.broadcast.track("other");
				self.woken.store(true, std::sync::atomic::Ordering::Relaxed);
			}
		}

		let producer = Info::new().produce();
		let mut track = producer.create_track("catalog", None).unwrap();
		let reenter = Arc::new(Reenter {
			broadcast: producer.consume(),
			woken: Default::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
		assert!(track.poll_subscription_changed(&waiter).is_pending());
		let consumer = producer.consume().track("catalog").unwrap();
		let _pending = consumer.subscribe(track::Subscription::default().prioritized(3));
		assert!(reenter.woken.load(std::sync::atomic::Ordering::Relaxed));
	}

	#[test]
	fn unique_names_are_never_reused() {
		let producer = Info::new().produce();
		let name = producer.unique_name(".opus");
		assert_eq!(name, "0.opus");
		let track = producer
			.create_track(name.clone(), crate::track::Info::timed())
			.unwrap();
		assert_eq!(producer.unique_name(".opus"), "1.opus");
		drop(track);
	}

	#[test]
	fn unique_names_survive_closed_track_pruning() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.unique_track(".opus", crate::track::Info::timed());
		assert_eq!(track.name(), "0.opus");
		drop(track);
		assert!(matches!(
			consumer.track("0.opus"),
			Err(Error::Stream(crate::StreamError::NotFound))
		));
		assert_eq!(producer.unique_name(".opus"), "1.opus");
	}

	/// A live track holds its name against every creator, a minted name skips it, and the
	/// name frees once the track ends.
	#[test]
	fn a_live_name_is_taken_until_its_track_ends() {
		let producer = Info::new().produce();
		let track = producer.create_track("0.opus", crate::track::Info::timed()).unwrap();
		assert!(producer.create_track("0.opus", None).is_none());
		assert!(producer.reserve_track("0.opus").is_none());
		assert!(producer.reserve_unlisted_track("0.opus").is_none());
		assert_eq!(producer.unique_track(".opus", None).name(), "1.opus");

		drop(track);
		assert!(producer.create_track("0.opus", None).is_some());
	}

	/// A track handle reads what an open broadcast serves now, so a track that went away
	/// reads empty rather than its stale cache.
	#[test]
	fn a_handle_forgets_a_track_its_open_broadcast_dropped() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("a", crate::track::Info::timed()).unwrap();
		let _open = track.append_next().unwrap();
		let handle = consumer.track("a").unwrap();
		assert_eq!(handle.latest_key(), Some(0));
		drop(track);
		assert_eq!(handle.latest_key(), None);
	}

	/// A handle's largest reads the identity its open broadcast serves now, without asking
	/// for it, and ends once nothing is served under the name.
	#[test]
	fn a_handle_follows_the_largest_its_broadcast_serves() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("a", crate::track::Info::default()).unwrap();
		let mut group = track.append_next().unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), &b"a"[..]))
			.unwrap();
		let mut handle = consumer.track("a").unwrap();
		let waiter = kio::Waiter::noop();
		assert_eq!(
			handle.poll_largest(&waiter),
			std::task::Poll::Ready(Some(crate::track::Position { group: 0, frame: 0 }))
		);
		assert!(handle.poll_largest(&waiter).is_pending(), "nothing newer yet");
		drop(group);
		drop(track);
		assert_eq!(handle.poll_largest(&waiter), std::task::Poll::Ready(None));
	}

	/// Once the broadcast ends, a handle keeps reading the track it saw when it was made.
	#[test]
	fn a_handle_keeps_its_track_once_the_broadcast_ends() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("a", crate::track::Info::timed()).unwrap();
		let _open = track.append_next().unwrap();
		let handle = consumer.track("a").unwrap();
		producer.close();
		drop(track);
		assert_eq!(handle.latest_key(), Some(0));
	}

	#[test]
	fn unique_name_skips_a_live_collision() {
		let producer = Info::new().produce();
		let track = producer.create_track("0.opus", crate::track::Info::timed()).unwrap();
		assert_eq!(producer.unique_name(".opus"), "1.opus");
		drop(track);
		assert_eq!(producer.unique_name(".opus"), "2.opus");
	}

	#[test]
	fn unique_names_share_a_counter() {
		let producer = Info::new().produce();
		assert_eq!(producer.unique_name("-video"), "0-video");
		assert_eq!(producer.clone().unique_name("-audio"), "1-audio");
		assert_eq!(producer.unique_name("-video"), "2-video");
	}

	#[test]
	fn unique_names_separate_numeric_suffixes() {
		let producer = Info::new().produce();
		assert_eq!(producer.unique_name(""), "0");
		let name = producer.unique_name("2");
		assert_eq!(name, "1-2");
		for _ in 2..12 {
			producer.unique_name("");
		}
		assert_eq!(producer.unique_name(""), "12");
	}

	/// Records whether it was woken.
	#[derive(Default)]
	struct Flag(std::sync::atomic::AtomicBool);

	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}

	impl Flag {
		fn waiter(self: &Arc<Self>) -> kio::Waiter {
			kio::Waiter::new(self.clone().into())
		}

		fn take(&self) -> bool {
			self.0.swap(false, Ordering::Relaxed)
		}
	}

	/// Poll `demand` for a change with `waiter`, without waiting.
	fn wanted_changed(demand: &mut Demand, waiter: &kio::Waiter) -> Option<bool> {
		match demand.poll_wanted_changed(waiter) {
			Poll::Ready(res) => Some(res.unwrap()),
			Poll::Pending => None,
		}
	}

	/// Looking up a track the broadcast holds live, whether a bare handle, a read through it,
	/// or a subscription, only reads the table, so it wakes no [`Demand`] watcher.
	#[test]
	fn a_live_lookup_wakes_no_demand() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let video = producer.create_track("video", None).unwrap();
		let _reader = video.subscribe(None);
		let mut demand = producer.demand();
		let flag = Arc::new(Flag::default());
		let waiter = flag.waiter();
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));
		assert_eq!(wanted_changed(&mut demand, &waiter), None);

		let track = consumer.track("video").unwrap();
		assert!(track.declared_end().is_none());
		let _subscriber = track.subscribe(None);
		assert!(!flag.take(), "a live lookup woke a demand watcher");
		assert_eq!(wanted_changed(&mut demand, &waiter), None);
	}

	/// Any track's demand is the broadcast's, whether the track existed before the handle or
	/// came after it, and a reader arriving straight through a track producer, which never
	/// touches the broadcast's state, still wakes it. It stays wanted until the last wanted
	/// track goes.
	#[test]
	fn demand_follows_every_track() {
		let producer = Info::new().produce();
		let video = producer.create_track("video", None).unwrap();
		let mut demand = producer.demand();
		let audio = producer.create_track("audio", None).unwrap();
		let flag = Arc::new(Flag::default());
		let waiter = flag.waiter();
		assert_eq!(
			wanted_changed(&mut demand, &waiter),
			Some(false),
			"the first call reports"
		);

		let _bare = producer.consume().track("audio").unwrap();
		assert_eq!(
			wanted_changed(&mut demand, &waiter),
			None,
			"a bare handle is not demand"
		);

		flag.take();
		let reading_audio = audio.subscribe(None);
		assert!(flag.take(), "a reader wakes the parked poll");
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));
		assert!(demand.wanted());

		let reading_video = video.subscribe(None);
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "already wanted");
		drop(reading_audio);
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "video is still read");
		flag.take();
		drop(reading_video);
		assert!(flag.take(), "the last reader leaving wakes the parked poll");
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
		assert!(!demand.wanted());

		// A clone reports the current value first, whatever the original last returned.
		let _reading = video.subscribe(None);
		assert_eq!(wanted_changed(&mut demand.clone(), &waiter), Some(true));
	}

	/// A request waiting for a handler is demand, and handing it out moves that demand onto
	/// the track it became without a gap, until its subscriber leaves.
	#[test]
	fn a_pending_request_is_demand_until_its_reader_leaves() {
		let producer = Info::new().produce();
		let mut requests = producer.requests();
		let mut demand = producer.demand();
		let waiter = kio::Waiter::noop();
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));

		let subscribing = producer.consume().track("video").unwrap().subscribe(None);
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(true), "queued");

		let Poll::Ready(Ok(request)) = requests.poll_requested_track(&waiter) else {
			panic!("the request was not queued");
		};
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "handed out, still read");
		let _track = request.accept(None);
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "accepted, still read");

		drop(subscribing);
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
	}

	/// A closed track is never demand, even while a reader lingers to drain it.
	#[test]
	fn a_closed_track_is_not_demand() {
		let producer = Info::new().produce();
		let video = producer.create_track("video", None).unwrap();
		let mut demand = producer.demand();
		let _reading = video.subscribe(None);
		let waiter = kio::Waiter::noop();
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));

		video.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
		assert!(!demand.wanted());
	}

	/// The handle reports the broadcast closing, wanted or not.
	#[test]
	fn demand_errors_once_closed() {
		let producer = Info::new().produce();
		let video = producer.create_track("video", None).unwrap();
		let _reading = video.subscribe(None);
		let mut demand = producer.demand();
		producer.close();
		assert!(!demand.wanted());
		assert!(matches!(
			demand.poll_wanted_changed(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::Dropped))
		));
	}

	/// A reader of a frame keeps its group wanted, the group its track, and the track the
	/// broadcast, after every handle above it is gone.
	#[test]
	fn a_frame_read_keeps_the_broadcast_wanted() {
		let producer = Info::new().produce();
		let video = producer.create_track("video", track::Info::timed()).unwrap();
		let mut demand = producer.demand();
		let waiter = kio::Waiter::noop();
		let mut subscriber = video.subscribe(None);
		let mut writing = video.append_next().unwrap();
		writing
			.write_frame(Frame::new(crate::Timestamp::ZERO, &b"key"[..]))
			.unwrap();
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(true));

		let mut group = subscriber.assert_group();
		drop(subscriber);
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "the group is read");
		assert!(video.demand().wanted());

		let Poll::Ready(Ok(Some(frame))) = group.poll_next_frame(&waiter) else {
			panic!("the frame was written");
		};
		drop(group);
		assert!(writing.demand().wanted(), "the frame's reader reads the group");
		assert_eq!(wanted_changed(&mut demand, &waiter), None, "the frame is read");

		drop(frame);
		assert!(!writing.demand().wanted());
		assert_eq!(video.demand().wanted_start(), None);
		assert_eq!(wanted_changed(&mut demand, &waiter), Some(false));
	}

	/// Subscribe and assert the result hasn't resolved yet (it stays pending until
	/// a publisher accepts). Returns the pending subscription to resolve after accepting.
	macro_rules! subscribe_pending {
		($consumer:expr, $name:expr) => {{
			let pending = $consumer.track($name).unwrap().subscribe(None);
			assert!(
				pending.poll_ok(&kio::Waiter::noop()).is_pending(),
				"subscribe should stay pending until the request is accepted"
			);
			pending
		}};
	}

	#[kio::test]
	#[cfg(feature = "async")]
	async fn insert() {
		let mut producer = Info::new().produce();

		// Create the track before any consumer exists.
		let track1 = producer.assert_create_track("track1", crate::track::Info::timed());
		track1.append_next().unwrap().finish().unwrap();

		let consumer = producer.consume();

		// The track already exists, so subscribe resolves immediately.
		let mut track1_sub = consumer.track("track1").unwrap().subscribe(None).await.unwrap();
		track1_sub.assert_group();

		let track2 = producer.assert_create_track("track2", crate::track::Info::timed());

		let consumer2 = producer.consume();
		let mut track2_consumer = consumer2.track("track2").unwrap().subscribe(None).await.unwrap();
		track2_consumer.assert_no_group();

		track2.append_next().unwrap().finish().unwrap();

		track2_consumer.assert_group();
	}

	#[kio::test]
	#[cfg(feature = "async")]
	async fn closed() {
		let mut producer = Info::new().produce();
		let dynamic = producer.requests();

		let consumer = producer.consume();
		consumer.assert_not_closed();

		// Create a new track and insert it into the broadcast (resolves immediately).
		let track1 = producer.assert_create_track("track1", crate::track::Info::timed());
		let mut track1c = consumer.track("track1").unwrap().subscribe(None).await.unwrap();

		// A track nobody publishes stays pending until accepted.
		let track2_fut = subscribe_pending!(consumer, "track2");

		// Dropping the last dynamic handler rejects pending requests, but must NOT
		// cascade to externally-owned tracks.
		drop(dynamic);

		// track2 was a pending dynamic request, so its subscribe surfaces the rejection.
		assert!(track2_fut.await.is_err());

		// track1's producer is held outside the broadcast, so it survives.
		assert!(!track1.is_closed());
		track1c.assert_not_closed();
	}

	/// `close()` ends the broadcast for every clone at once, and a second close is a no-op.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_ends_every_clone() {
		let producer = Info::new().produce();
		let clone = producer.clone();
		let consumer = producer.consume();

		producer.close();
		consumer.closed().await;
		assert!(matches!(
			consumer.track("video"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		assert!(matches!(
			clone.consume().track("video"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));

		clone.close();
		producer.close();
	}

	/// Dropping the last producer ends the broadcast exactly like `close()`.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn drop_ends_like_close() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		drop(producer);
		consumer.closed().await;
		assert!(matches!(
			consumer.track("video"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
	}

	#[kio::test]
	#[cfg(feature = "async")]
	async fn requests() {
		let mut producer = Info::new().produce().requests();

		let consumer = producer.consume();
		let consumer2 = consumer.clone();

		// Two subscribers to the same name coalesce into one request.
		let track1_fut = subscribe_pending!(consumer, "track1");
		let track2_fut = subscribe_pending!(consumer2, "track1");

		// There should be exactly one request to serve.
		let request = producer.assert_request();
		producer.assert_no_request();
		assert_eq!(request.name(), "track1");

		// Accept it, which resolves both waiting subscribers.
		let track3 = request.accept(crate::track::Info::timed());
		let mut track1 = track1_fut.await.unwrap();
		let mut track2 = track2_fut.await.unwrap();

		track1.assert_not_closed();
		track1.assert_is_clone(&track2);
		track3.subscribe(None).assert_is_clone(&track1);

		// Append a group and make sure they all get it.
		track3.append_next().unwrap().finish().unwrap();
		track1.assert_group();
		track2.assert_group();

		// A pending request is cancelled when the dynamic producer is dropped.
		let track4_fut = subscribe_pending!(consumer, "track2");
		drop(producer);
		assert!(track4_fut.await.is_err());

		// With no dynamic producer left, requesting the handle fails outright.
		let track5 = consumer2.track("track3");
		assert!(track5.is_err(), "should have errored");
	}

	#[kio::test]
	#[cfg(feature = "async")]
	async fn stale_producer() {
		let mut broadcast = Info::new().produce().requests();
		let consumer = broadcast.consume();

		// Subscribe to a track and serve it.
		let track1_fut = subscribe_pending!(consumer, "track1");
		let producer1 = broadcast.assert_request().accept(crate::track::Info::timed());
		let mut track1 = track1_fut.await.unwrap();

		// Close the producer (simulating publisher disconnect).
		producer1.append_next().unwrap().finish().unwrap();
		let producer1 = producer1.finish().unwrap();
		drop(producer1);

		// The consumer should see the track as closed.
		track1.assert_closed();

		// Subscribe again to the same track: should get a NEW producer, not the stale one.
		let track2_fut = subscribe_pending!(consumer, "track1");
		let producer2 = broadcast.assert_request().accept(crate::track::Info::timed());
		let mut track2 = track2_fut.await.unwrap();
		track2.assert_not_closed();
		track2.assert_not_clone(&track1);

		// The new consumer should receive the new group, which continues past the first's.
		producer2
			.create_empty(crate::group::Info { start: 1 })
			.unwrap()
			.finish()
			.unwrap();
		track2.assert_group();
	}

	/// A broadcast keeps nothing of a name once its track is gone: a replacement numbers and
	/// times its groups from scratch, and the application owns keeping them past its
	/// predecessor's.
	#[test]
	fn replacement_starts_over() {
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let track = consumer.track("media").unwrap().subscribe(None);
		let first = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut group = first.create_empty(crate::group::Info { start: 8 }).unwrap();
		group.write_frame(Frame::new(at(1000), b"a".as_slice())).unwrap();
		group.finish().unwrap();
		let first = first.finish().unwrap();
		drop((first, track));

		let track = consumer.track("media").unwrap().subscribe(None);
		let second = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut group = second.append_next().unwrap();
		assert_eq!(group.start, 0);
		group.write_frame(Frame::new(at(500), b"b".as_slice())).unwrap();
		// Nobody reads it when it goes, so nothing asks for it again.
		drop((track, group, second));

		let mut third = producer.create_track("media", crate::track::Info::timed()).unwrap();
		third.finish_at(crate::track::Position::group(0)).unwrap();
	}

	/// Names that are gone leave nothing behind, served or not, so churning distinct names
	/// keeps the broadcast bounded by its live tracks.
	#[test]
	fn gone_names_are_forgotten() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		for i in 0..1000 {
			let track = consumer.track(&format!("requested/{i}")).unwrap().subscribe(None);
			let served = dynamic.assert_request().accept(crate::track::Info::timed());
			served.append_next().unwrap().finish().unwrap();
			drop((served, track));

			let track = consumer.track(&format!("refused/{i}")).unwrap().subscribe(None);
			drop((dynamic.assert_request(), track));

			let created = producer
				.create_track(format!("created/{i}"), crate::track::Info::timed())
				.unwrap();
			created.append_next().unwrap().finish().unwrap();
		}
		let state = producer.state.lock();
		assert!(state.tracks.len() < 16, "{} names retained", state.tracks.len());
	}

	#[kio::test]
	#[cfg(feature = "async")]
	async fn requested_unused() {
		let mut broadcast = Info::new().produce().requests();
		let bc = broadcast.consume();

		// Subscribe to a track that doesn't exist yet, then serve it.
		let c1_fut = subscribe_pending!(bc, "unknown_track");
		let producer1 = broadcast.assert_request().accept(crate::track::Info::timed());
		let consumer1 = c1_fut.await.unwrap();

		// The producer should NOT be unused yet because there's a consumer.
		assert!(producer1.demand().wanted(), "track producer should be used");

		// A second subscriber reuses the live producer (fast path / dedup).
		let consumer2 = bc.track("unknown_track").unwrap().subscribe(None).await.unwrap();
		consumer2.assert_is_clone(&consumer1);

		drop(consumer1);
		assert!(producer1.demand().wanted(), "track producer should be used");

		drop(consumer2);
		assert!(
			!producer1.demand().wanted(),
			"track producer should be unused after all consumers are dropped"
		);

		// While the producer is still alive, re-subscribing to the same name reuses
		// it (no new request). This is what lets the relay linger upstream
		// subscriptions across transient consumer churn.
		let consumer3 = bc.track("unknown_track").unwrap().subscribe(None).await.unwrap();
		consumer3.assert_is_clone(&producer1.subscribe(None));
		broadcast.assert_no_request();
		drop(consumer3);

		// Aborting the producer closes its lookup entry; the next subscribe sees the
		// stale weak, evicts it, and creates a fresh request.
		producer1.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();

		let c4_fut = subscribe_pending!(bc, "unknown_track");
		let producer2 = broadcast.assert_request().accept(crate::track::Info::timed());
		let consumer4 = c4_fut.await.unwrap();
		drop(consumer4);
		assert!(
			!producer2.demand().wanted(),
			"new track producer should be unused after its consumer is dropped"
		);
	}

	/// Creating a track a consumer already requested fulfills that request: the
	/// waiting subscriber resolves against the created producer, and no handler
	/// ever sees the (now-taken) name. Without this the requester is stranded:
	/// the name exists the moment the track does, so the queue entry could
	/// never be served under it.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn create_track_fulfills_queued_request() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let bc = dynamic.consume();

		// Queue a request for a track that doesn't exist yet.
		let subscribing = subscribe_pending!(bc, "video");

		// The producer creates the track before any handler drains the queue.
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let mut sub = subscribing.await.expect("fulfilled by create_track");

		// The fulfilled subscription is live against this very producer.
		track.append_next().unwrap().finish().unwrap();
		sub.recv_group().await.expect("recv").expect("group");

		// The handler never sees the request; a fresh subscribe reuses the track.
		dynamic.assert_no_request();
		let again = bc.track("video").unwrap().subscribe(None).await.unwrap();
		again.assert_is_clone(&track.subscribe(None));
	}

	// Cloning a `Requests` and dropping the clone must not flip the handler
	// count to zero. The relay's lite subscriber clones the
	// dynamic per spawned subscribe; if Clone skipped the increment, the
	// first finished subscribe would tear down the broadcast and any
	// follow-up `track` would return `NotFound`.
	#[test]
	fn dynamic_clone_keeps_alive() {
		let broadcast = Info::new().produce().requests();
		let consumer = broadcast.consume();

		let clone = broadcast.clone();
		drop(clone);

		// Original handle is still live, so the request registers (stays pending)
		// instead of failing with NotFound.
		let _fut = subscribe_pending!(consumer, "track1");
	}

	/// Closing an unheld broadcast yields to a consumer handle, and to a track a reader
	/// asked for before letting go, which no handler has taken yet. A handle minted from a
	/// weak once it closes sees it closed, so it never holds a broadcast that is ending.
	#[test]
	fn close_unheld_yields_to_holders() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let weak = consumer.weak();
		assert!(producer.is_held());
		assert!(!producer.close_unheld(), "closed under a holder");

		let track = consumer.track("video").unwrap();
		drop(consumer);
		assert!(producer.is_held(), "a track handle holds its broadcast");
		let subscribing = track.subscribe(None);
		drop(track);
		drop(subscribing);
		assert!(!producer.is_held());
		assert!(!producer.close_unheld(), "closed under a track on its way");

		let request = dynamic.assert_request();
		drop(request);
		assert!(producer.close_unheld());
		assert!(weak.consume().is_closed());
		assert!(producer.close_unheld(), "closing twice is a no-op");
	}

	/// A reserved name nobody accepts is the parking case a publisher has to be able to
	/// end. Ending the broadcast is where it does: `Consumer::track` answers
	/// `Unroutable` for a name asked about after this point, so whoever asked earlier gets
	/// the same answer instead of waiting on info that can never arrive.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_resolves_a_reserved_name() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let _request = producer.reserve_track("track1").unwrap();
		let pending = subscribe_pending!(consumer, "track1");

		producer.close();
		assert!(matches!(
			pending.await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
	}

	/// A request still queued for a handler is the same parking case reached from the
	/// consumer side, so it ends the same way.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_resolves_a_queued_request() {
		let producer = Info::new().produce();
		let dynamic = producer.requests();
		let consumer = dynamic.consume();

		let pending = subscribe_pending!(consumer, "track1");

		producer.close();
		assert!(matches!(
			pending.await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		drop(dynamic);
	}

	/// A queued request answers the same when the broadcast ends by its last handle
	/// dropping, even when that handle is the `Requests` that would have served it.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn dropping_the_last_handle_resolves_a_queued_request() {
		let dynamic = Info::new().produce().requests();
		let consumer = dynamic.consume();

		let pending = subscribe_pending!(consumer, "track1");

		drop(dynamic);
		assert!(matches!(
			pending.await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
	}

	/// A source that no longer names the identity that minted it takes no new track, even
	/// from a handler that checks nothing: its request stream ends and every later request
	/// answers `Unroutable`, while the track it accepted earlier runs on.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_lapsed_source_refuses_new_tracks() {
		let route = kio::Producer::new(());
		let producer = Info::new()
			.produce()
			.with_validity(RequestValidity::Route(route.consume()));
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let pending = subscribe_pending!(consumer, "accepted");
		let served = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut accepted = pending.await.unwrap();
		let queued = subscribe_pending!(consumer, "queued");

		drop(route);
		assert!(matches!(dynamic.requested_track().await, Err(Error::Closed)));
		assert!(matches!(
			queued.await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		assert!(matches!(
			consumer.track("later"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));

		served.append_next().unwrap().finish().unwrap();
		accepted.assert_group();
	}

	/// With a producer still alive, losing the last handler is not the broadcast ending:
	/// the queued request fails as `Dropped`.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn dropping_the_last_handler_resolves_a_queued_request_dropped() {
		let producer = Info::new().produce();
		let dynamic = producer.requests();
		let consumer = dynamic.consume();

		let pending = subscribe_pending!(consumer, "track1");

		drop(dynamic);
		assert!(matches!(pending.await, Err(Error::Dropped)));
		producer.close();
	}

	/// A request a handler already took is the handler's to answer: it may be in flight
	/// to a peer, and a retraction does not disturb subscriptions already in flight.
	/// Whatever the handler decides still reaches the consumer.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_leaves_a_claimed_request_to_its_handler() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = dynamic.consume();

		let accepted = subscribe_pending!(consumer, "track1");
		let request = dynamic.requested_track().await.unwrap();
		let dropped = subscribe_pending!(consumer, "track2");
		let abandoned = dynamic.requested_track().await.unwrap();

		producer.close();
		assert!(
			accepted.poll_ok(&kio::Waiter::noop()).is_pending(),
			"close rejected a claimed request"
		);
		assert!(
			dropped.poll_ok(&kio::Waiter::noop()).is_pending(),
			"close rejected a claimed request"
		);

		let _track = request.accept(crate::track::Info::timed());
		assert!(accepted.await.is_ok(), "the handler's accept reaches the consumer");
		drop(abandoned);
		assert!(dropped.await.is_err(), "the handler dropping it rejects the consumer");
		drop(dynamic);
	}

	/// A reverse fetch can install the track metadata before the live request is
	/// accepted, but it does not create a live publisher. Closing the broadcast
	/// must still reject that name so an arrival-order subscriber does not park on
	/// backfill that is deliberately absent from its queue.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_resolves_an_unaccepted_track_with_fetched_info() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let request = producer.reserve_track("track1").unwrap();
		let dynamic = request.requests();
		let track = consumer.track("track1").unwrap();
		let pending_fetch = track.fetch_group(0, None);
		let fetch = dynamic.requested_fill_group().await.unwrap();
		let group = fetch
			.accept(crate::track::Info::timed())
			.unwrap()
			.expect("a fresh group");
		group.finish().unwrap();
		pending_fetch.await.unwrap();

		let mut subscriber = track.subscribe(None).await.unwrap();
		producer.close();
		assert!(matches!(
			subscriber.recv_group().await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));

		let stale = request.accept(crate::track::Info::timed());
		assert!(stale.append_next().is_err());
	}

	/// A staged track resolves no subscriber until it commits, and then with what was
	/// written meanwhile.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_staged_track_resolves_subscribers_at_commit() {
		let producer = Info::new().produce();
		let request = producer.reserve_track("track1").unwrap();
		let track = producer.consume().track("track1").unwrap();
		let mut subscribing = std::pin::pin!(track.subscribe(None));
		assert!(futures::poll!(subscribing.as_mut()).is_pending());

		let mut staged = request.stage(crate::track::Info::timed());
		staged
			.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()))
			.unwrap();
		kio::clock::sim::yield_now().await;
		assert!(futures::poll!(subscribing.as_mut()).is_pending(), "still staged");

		let _track = staged.commit();
		let mut subscriber = subscribing.await.unwrap();
		assert_eq!(subscriber.recv_group().await.unwrap().unwrap().start, 0);
	}

	/// Dropping a staged track uncommitted rejects the request, so its subscribers fail
	/// rather than wait on a track nobody will publish.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn dropping_a_staged_track_rejects_the_request() {
		let producer = Info::new().produce();
		let request = producer.reserve_track("track1").unwrap();
		let track = producer.consume().track("track1").unwrap();
		let subscribing = track.subscribe(None);

		let mut staged = request.stage(crate::track::Info::timed());
		staged
			.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()))
			.unwrap();
		drop(staged);
		assert!(matches!(subscribing.await, Err(Error::Dropped)));
	}

	/// Dropping a staged track uncommitted aborts a group still being written through it, so
	/// its writer fails rather than fill a track nobody will read.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn dropping_a_staged_track_aborts_its_open_groups() {
		let producer = Info::new().produce();
		let request = producer.reserve_track("track1").unwrap();
		let staged = request.stage(crate::track::Info::timed());
		let mut group = staged.append_next().unwrap();
		drop(staged);
		let write = group.write_frame(Frame::new(crate::Timestamp::ZERO, b"x".as_slice()));
		assert!(matches!(write, Err(Error::Dropped)), "{write:?}");
	}

	/// Ending the broadcast doesn't cascade into a track someone is publishing: it keeps
	/// its cache and its publisher decides when it ends. Only a new lookup is refused.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_spares_a_served_track() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let track = producer.create_track("track1", crate::track::Info::timed()).unwrap();
		let mut subscriber = consumer.track("track1").unwrap().subscribe(None).await.unwrap();

		producer.close();
		assert!(matches!(
			consumer.track("track1"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));

		track.append_next().unwrap().finish().unwrap();
		subscriber.assert_group();
		let _track = track.finish().unwrap();
	}

	/// The publisher may still be holding the `track::Request` for a name the broadcast
	/// just gave up on. Accepting it afterwards must not resurrect the track, or a
	/// subscriber that was told `Unroutable` could be contradicted by a later one.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn close_leaves_a_stale_reservation_inert() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let request = producer.reserve_track("track1").unwrap();
		let pending = subscribe_pending!(consumer, "track1");

		producer.close();
		assert!(matches!(
			pending.await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));

		let track = request.accept(crate::track::Info::timed());
		assert!(track.append_next().is_err());
		let mut subscriber = track.subscribe(None);
		assert!(matches!(
			subscriber.recv_group().await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		assert!(consumer.track("track1").is_err());
	}

	/// Dropping a `track::Request` is not a verdict about the name, so it resolves as
	/// `Dropped` (a handler lost to a crashed publisher or a dead transport), never as
	/// `NotFound`. Only an explicit rejection may claim the track is absent.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn dropping_a_reserved_request_resolves_dropped() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let request = producer.reserve_track("track1").unwrap();
		let pending = subscribe_pending!(consumer, "track1");

		drop(request);
		assert!(matches!(pending.await, Err(Error::Dropped)));
		producer.close();
	}

	/// `track::Request::reject` carries its reason the same way, which is what lets a
	/// subscriber tell "no such track" from "the publisher went away".
	#[kio::test]
	#[cfg(feature = "async")]
	async fn rejecting_a_reserved_request_carries_the_reason() {
		let producer = Info::new().produce();
		let consumer = producer.consume();

		let request = producer.reserve_track("track1").unwrap();
		let pending = subscribe_pending!(consumer, "track1");

		request.reject(Error::Stream(crate::StreamError::NotFound));
		assert!(matches!(
			pending.await,
			Err(Error::Stream(crate::StreamError::NotFound))
		));
		producer.close();
	}

	/// The interleave every unused-driven teardown has to survive: a wire subscriber
	/// observes zero consumers, and a viewer looks the track up again before the
	/// teardown commits. The returning viewer keeps the track alive, and once it
	/// really does commit the cached handle is reclaimed rather than handed out
	/// cancelled.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn an_idle_teardown_yields_to_a_returning_viewer() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();

		// The unused wake a teardown acts on.
		assert!(!track.demand().wanted());

		// Demand returns in the gap before it commits.
		let viewer = consumer.track("video").unwrap().subscribe(None);
		let track = track
			.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
			.expect_err("viewer keeps the track alive");

		// So the viewer holds a live track, not a cancelled one.
		assert!(!track.is_closed());
		let mut subscriber = viewer.await.unwrap();
		subscriber.assert_no_group();
		track.append_next().unwrap().finish().unwrap();
		assert!(subscriber.recv_group().await.unwrap().is_some());

		// Once the viewer really leaves, the same teardown commits, and the lookup
		// re-requests the track instead of resolving the closed one.
		drop(subscriber);
		assert!(track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)).is_ok());
		assert!(matches!(
			consumer.track("video"),
			Err(Error::Stream(crate::StreamError::NotFound))
		));

		producer.close();
	}

	/// The race a safe drop closes: the publisher sees nobody wants the track, a reader looks
	/// it up before the producer drops, and the drop hands that reader to a fresh request
	/// rather than failing it. A lookup handle made before the drop reads the replacement on
	/// its next request too.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_drop_hands_a_joining_reader_to_the_next_producer() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let handle = consumer.track("video").unwrap();

		let first = handle.subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut first = first.await.unwrap();
		track.append_next().unwrap().finish().unwrap();
		assert_eq!(first.recv_group().await.unwrap().unwrap().start, 0);
		drop(first);

		// The idle report the publisher acts on, then a reader joining before the drop.
		let mut demand = track.demand();
		assert!(!demand.wanted_changed().await.unwrap());
		let joined = consumer.track("video").unwrap().subscribe(None);
		drop((demand, track));

		let next = dynamic.assert_request().accept(crate::track::Info::timed());
		dynamic.assert_no_request();
		let mut joined = joined.await.unwrap();
		next.append_next().unwrap().finish().unwrap();
		let mut starts = Vec::new();
		while starts.last() != Some(&1) {
			starts.push(joined.recv_group().await.unwrap().unwrap().start);
		}

		let mut later = handle.subscribe(None).await.unwrap();
		next.append_next().unwrap().finish().unwrap();
		while later.recv_group().await.unwrap().unwrap().start != 2 {}
		dynamic.assert_no_request();
	}

	/// A renewal accepted with an info its reader doesn't hold aborts the track with `MalformedTrack`,
	/// for the reader and the producer alike, and a later lookup asks for the track afresh.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_renewal_with_another_info_aborts_the_track() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let first = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		drop(first);
		let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		drop(track);

		let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
		let next = dynamic.assert_request().accept(compressed.clone());
		assert!(matches!(next.append_next(), Err(Error::MalformedTrack)));
		assert!(matches!(joined.recv_group().await, Err(Error::MalformedTrack)));

		let later = consumer.track("video").unwrap().subscribe(None);
		let _fresh = dynamic.assert_request().accept(compressed.clone());
		assert_eq!(later.await.unwrap().info(), &compressed);
	}

	/// Creating a track whose renewal is still queued, with an info its reader doesn't hold,
	/// replaces it: the reader ends as a conflicting accept ends it, and later ones read the new
	/// track at once.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn creating_over_a_queued_renewal_with_another_info_replaces_it() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let joined = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut joined = joined.await.unwrap();
		drop(track);

		let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
		let next = producer
			.create_track("video", compressed.clone())
			.expect("replaces the renewal");
		assert!(matches!(joined.recv_group().await, Err(Error::MalformedTrack)));
		dynamic.assert_no_request();

		let mut later = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		assert_eq!(later.info(), &compressed);
		next.append_next().unwrap().finish().unwrap();
		assert_eq!(later.recv_group().await.unwrap().unwrap().start, 0);
	}

	/// A conflicting renewal also ends the unfinished groups its request filled before the
	/// accept, so their readers read `MalformedTrack` instead of waiting on a writer nobody serves.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_conflicting_renewal_aborts_the_groups_its_request_filled() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let first = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		drop(first);
		let handle = consumer.track("video").unwrap();
		let _joined = handle.subscribe(None).await.unwrap();
		drop(track);

		let request = dynamic.assert_request();
		let fills = request.requests();
		let fetch = handle.fetch_group(5, None);
		let fill = fills.requested_fill().await.unwrap().expect("a live track");
		let mut group = fill.accept(5, None).unwrap().expect("a fresh group");
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(5).unwrap(), b"a".as_slice()))
			.unwrap();
		let mut held = fetch.await.unwrap();
		assert!(held.read_frame().await.unwrap().is_some());

		let compressed = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
		let _next = request.accept(compressed);
		assert!(matches!(held.read_frame().await, Err(Error::MalformedTrack)));
		drop(group);
	}

	/// `create_track` with the info a queued renewal's reader holds fulfils it, so the reader
	/// reads on.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn create_track_fulfils_a_renewal_with_the_same_info() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = reader.await.unwrap();
		drop(track);

		let next = producer.create_track("video", crate::track::Info::timed()).unwrap();
		next.append_next().unwrap().finish().unwrap();
		assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
	}

	/// A renewal retires the outgoing producer's fill handler: its loop ends rather than taking a
	/// fill meant for the next producer, and its writes no longer land. A fetch it never took
	/// stays queued for the next producer's handler.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_renewal_retires_the_outgoing_fill_handler() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let _reader = reader.await.unwrap();
		track.append_next().unwrap().finish().unwrap();
		let old = track.requests();
		let fetching = consumer.track("video").unwrap();
		let early = kio::clock::sim::spawn(async move { fetching.fetch_group(7, None).await });
		// Queued, and taken by nobody before the producer drops.
		kio::clock::sim::yield_now().await;
		let waiting = old.requested_fill();
		drop(track);

		assert!(matches!(waiting.await, Ok(None)), "the old loop ends");
		// Taken before the accept, as a handler serving fetches does, so the queued one waits for it.
		let request = dynamic.assert_request();
		let fills = request.requests();
		let next = request.accept(crate::track::Info::timed());
		next.append_next().unwrap().finish().unwrap();
		next.append_next().unwrap().finish().unwrap();
		let fill = fills.requested_fill().await.unwrap().expect("a live track");
		assert_eq!(fill.start().group, 7, "the queued fetch carried over");
		fill.accept(7, None).unwrap().expect("a fresh group").finish().unwrap();
		drop(fill);
		assert_eq!(early.await.unwrap().unwrap().start, 7);

		assert!(
			matches!(old.requested_fill().await, Ok(None)),
			"the old handler takes none"
		);
		old.skip_groups(9..10);
		assert!(
			matches!(
				old.create_group(Frame::new(crate::Timestamp::from_millis(9).unwrap(), &b"x"[..])),
				Err(Error::Dropped)
			),
			"a retired handler writes nothing"
		);
		fills
			.create_group(Frame::new(crate::Timestamp::from_millis(9).unwrap(), &b"y"[..]))
			.expect("the retired handler's skip did not land")
			.finish()
			.unwrap();
	}

	/// A fill handler taken from a request ends with the request's rejection, rather than keeping
	/// its track open and its loop waiting.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_rejected_request_ends_its_fill_handler() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let request = dynamic.assert_request();
		let fills = request.requests();
		let waiting = fills.requested_fill();
		request.reject(Error::Stream(crate::StreamError::NotFound));
		assert!(matches!(
			waiting.await,
			Err(Error::Stream(crate::StreamError::NotFound))
		));
		assert!(reader.await.is_err());
	}

	/// A request dropped unanswered ends its waiting reader and the fill handler taken from it,
	/// rather than leaving the track open for as long as the handler lives.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn an_unanswered_request_ends_its_fill_handler() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let request = dynamic.assert_request();
		let fills = request.requests();
		let waiting = fills.requested_fill();
		drop(request);
		assert!(matches!(waiting.await, Ok(None)));
		assert!(reader.await.is_err());
	}

	/// A track `create_track` made to answer a queued renewal is still a created track: dropped
	/// while read, it ends its readers as dropped rather than asking the handler again, even once
	/// another reader refilled the renewal budget.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_created_track_answering_a_renewal_is_not_renewed() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = reader.await.unwrap();
		drop(track);

		let created = producer.create_track("video", crate::track::Info::timed()).unwrap();
		created.append_next().unwrap().finish().unwrap();
		let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		drop(created);
		dynamic.assert_no_request();
		for reader in [&mut reader, &mut joined] {
			loop {
				match reader.recv_group().await {
					Ok(Some(_)) => continue,
					result => break assert!(matches!(result, Err(Error::Dropped)), "{:?}", result.err()),
				}
			}
		}
	}

	/// `create_track` wakes a renewed track's reader once the broadcast unlocks, so an inline
	/// executor can look the broadcast up again from the wake.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn create_track_wakes_a_renewed_reader_after_unlocking() {
		struct Reenter {
			consumer: Consumer,
			woken: std::sync::atomic::AtomicBool,
		}
		impl std::task::Wake for Reenter {
			fn wake(self: Arc<Self>) {
				let _ = self.consumer.track("other");
				self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
			}
		}

		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = reader.await.unwrap();
		drop(track);

		let reenter = Arc::new(Reenter {
			consumer: consumer.clone(),
			woken: false.into(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
		assert!(reader.poll_recv_group(&waiter).is_pending());
		let _next = producer.create_track("video", crate::track::Info::timed()).unwrap();
		assert!(reenter.woken.load(std::sync::atomic::Ordering::SeqCst));
	}

	/// `unique_track` minting a name a consumer already requested fulfils that request, and
	/// wakes its subscriber only once the broadcast unlocks.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn unique_track_wakes_a_queued_subscriber_after_unlocking() {
		struct Reenter {
			consumer: Consumer,
			woken: std::sync::atomic::AtomicBool,
		}
		impl std::task::Wake for Reenter {
			fn wake(self: Arc<Self>) {
				let _ = self.consumer.track("other");
				self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
			}
		}

		let producer = Info::new().produce();
		let _dynamic = producer.requests();
		let consumer = producer.consume();
		let pending = consumer.track("0.opus").unwrap().subscribe(None);

		let reenter = Arc::new(Reenter {
			consumer: consumer.clone(),
			woken: false.into(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(reenter.clone()));
		assert!(pending.poll_ok(&waiter).is_pending());
		let track = producer.unique_track(".opus", crate::track::Info::timed());
		assert_eq!(track.name(), "0.opus");
		assert!(reenter.woken.load(std::sync::atomic::Ordering::SeqCst));
	}

	/// A reader that joined in the race and holds the group the producer left open reads that
	/// group's end as superseded, as past a group gone old, then the next producer's group.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_joining_reader_moves_past_the_group_a_drop_left_open() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let first = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		drop(first);
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"a".as_slice()))
			.unwrap();

		let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		let mut held = joined.recv_group().await.unwrap().unwrap();
		assert!(held.read_frame().await.unwrap().is_some());
		drop((track, open));

		assert!(matches!(
			held.read_frame().await,
			Err(Error::Stream(crate::StreamError::Old))
		));
		let next = dynamic.assert_request().accept(crate::track::Info::timed());
		next.append_next().unwrap().finish().unwrap();
		assert_eq!(joined.recv_group().await.unwrap().unwrap().start, 1);
	}

	/// A track nobody wants ends cleanly when its producer drops, with no `Dropped` for a
	/// handle still watching, and a later lookup asks for it afresh.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn an_unwanted_drop_ends_cleanly() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();

		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		drop(reader.await.unwrap());
		track.append_next().unwrap().finish().unwrap();
		let open = track.append_next().unwrap();
		let demand = track.demand();
		drop(track);

		assert!(matches!(demand.closed().await, Ok(())));
		assert!(open.handle().is_aborted(), "nobody can finish the open group");
		dynamic.assert_no_request();
		let _again = consumer.track("video").unwrap().subscribe(None);
		dynamic.assert_request();
	}

	/// A track the producer created upfront is never asked for again, even with a handler alive:
	/// a reader still holding it when it drops reads `Dropped`.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_created_track_dropped_while_read_is_not_requested_again() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		drop(track);

		dynamic.assert_no_request();
		assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
	}

	/// A track created over a consumer's queued request fulfils it, yet is still upfront: dropping
	/// it while read never asks the handler again.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_created_track_fulfilling_a_request_is_not_requested_again() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let subscribing = subscribe_pending!(consumer, "video");
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let mut reader = subscribing.await.unwrap();
		drop(track);

		dynamic.assert_no_request();
		assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
	}

	/// A track a handler served is asked for again when it drops while read, and the reader reads
	/// on from the next producer.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_served_track_dropped_while_read_is_requested_again() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = reader.await.unwrap();
		drop(track);

		let next = dynamic.assert_request().accept(crate::track::Info::timed());
		next.append_next().unwrap().finish().unwrap();
		assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
	}

	/// An unfinished track dropped after its broadcast closed sends a reader still holding it to
	/// another route with `Unroutable`; one nobody reads closes cleanly.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_track_dropped_after_its_broadcast_closed_is_unroutable() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let wanted = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let unwanted = producer.create_track("audio", crate::track::Info::timed()).unwrap();
		let idle = unwanted.demand();
		let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		producer.close();
		drop((wanted, unwanted));

		assert!(matches!(
			reader.recv_group().await,
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		assert!(matches!(idle.closed().await, Ok(())));
	}

	/// The same holds for a datagram track: dropped after its broadcast closed, its reader reads
	/// `Unroutable` rather than `Dropped`.
	#[test]
	fn a_datagram_track_dropped_after_its_broadcast_closed_is_unroutable() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_datagrams("video", datagram::Info::default()).unwrap();
		let mut reader = consumer.datagrams("video").unwrap();
		producer.close();
		drop(track);
		assert!(matches!(
			recv_datagram(&mut reader),
			Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)))
		));
	}

	/// Without a closed broadcast, a dropped datagram track ends its reader with `Dropped`.
	#[test]
	fn a_dropped_datagram_track_is_dropped() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_datagrams("video", datagram::Info::default()).unwrap();
		let mut reader = consumer.datagrams("video").unwrap();
		drop(track);
		assert!(matches!(recv_datagram(&mut reader), Poll::Ready(Err(Error::Dropped))));
	}

	/// With no handler to ask, a reader still holding a dropped track reads `Dropped`, as before,
	/// and so does one holding only the group the producer left open.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_drop_nothing_can_request_again_fails_its_reader() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let mut reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(crate::Timestamp::from_millis(0).unwrap(), b"a".as_slice()))
			.unwrap();
		let mut held = reader.recv_group().await.unwrap().unwrap();
		assert!(held.read_frame().await.unwrap().is_some());
		drop((track, open));
		assert!(matches!(held.read_frame().await, Err(Error::Dropped)));
		assert!(matches!(reader.recv_group().await, Err(Error::Dropped)));
	}

	/// A drop nothing can request again keeps the position its teardown found, so a replacement
	/// route continues the group the producer left open rather than skip past it.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_refused_renewal_resumes_where_the_producer_stopped() {
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let handle = track.consume();
		let _reader = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
		open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
		drop((track, open));
		assert_eq!(
			handle.resume_position(),
			Some(crate::track::Position { group: 0, frame: 2 })
		);
	}

	/// A renewal queued for a handler that then refuses it still resumes where the producer
	/// stopped, though the group it stopped in is gone.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_queued_renewal_refused_later_resumes_where_the_producer_stopped() {
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let handle = track.consume();
		let _reader = reader.await.unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
		open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
		drop((track, open));

		dynamic
			.assert_request()
			.reject(Error::Stream(crate::StreamError::Unroutable));
		assert_eq!(
			handle.resume_position(),
			Some(crate::track::Position { group: 0, frame: 2 })
		);
	}

	/// A renewal spends the budget its readers' joins refilled, however much its producer then
	/// writes: dropping that producer while the same reader still reads ends it with `Dropped`
	/// instead of asking again, so a handler failing each time cannot loop. Another reader joining
	/// refills the budget for one more renewal.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_renewal_is_asked_for_again_only_after_a_reader_joins() {
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = reader.await.unwrap();
		track.append_next().unwrap().finish().unwrap();
		drop(track);

		let next = dynamic.assert_request().accept(crate::track::Info::timed());
		next.append_next().unwrap().finish().unwrap();
		let mut joined = consumer.track("video").unwrap().subscribe(None).await.unwrap();
		drop(next);

		let last = dynamic.assert_request().accept(crate::track::Info::timed());
		last.append_next().unwrap().finish().unwrap();
		drop(last);
		dynamic.assert_no_request();
		for reader in [&mut reader, &mut joined] {
			loop {
				match reader.recv_group().await {
					Ok(Some(_)) => continue,
					result => break assert!(matches!(result, Err(Error::Dropped)), "{:?}", result.err()),
				}
			}
		}

		// A lookup after that asks for the track afresh.
		let subscribing = subscribe_pending!(consumer, "video");
		let fresh = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut reader = subscribing.await.unwrap();
		fresh.append_next().unwrap().finish().unwrap();
		assert_eq!(reader.recv_group().await.unwrap().unwrap().start, 0);
	}

	/// A renewal's producer replaying fewer frames of the group its predecessor left open does
	/// not move the resume back, before or after it drops.
	#[kio::test]
	#[cfg(feature = "async")]
	async fn a_renewal_replaying_fewer_frames_keeps_the_resume() {
		let at = |millis| crate::Timestamp::from_millis(millis).unwrap();
		let producer = Info::new().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let reader = consumer.track("video").unwrap().subscribe(None);
		let track = dynamic.assert_request().accept(crate::track::Info::timed());
		let handle = track.consume();
		let _reader = reader.await.unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
		open.write_frame(Frame::new(at(1), b"b".as_slice())).unwrap();
		drop((track, open));

		let next = dynamic.assert_request().accept(crate::track::Info::timed());
		let mut again = next.create_empty(crate::group::Info { start: 0 }).unwrap();
		again.write_frame(Frame::new(at(0), b"a".as_slice())).unwrap();
		let stopped = Some(crate::track::Position { group: 0, frame: 2 });
		assert_eq!(handle.resume_position(), stopped);
		drop((next, again));
		assert_eq!(handle.resume_position(), stopped);
	}

	#[test]
	fn abort_unwanted_accepts_an_already_closed_track_with_consumers() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let track = producer.create_track("video", crate::track::Info::timed()).unwrap();
		let _viewer = consumer.track("video").unwrap().subscribe(None);
		assert!(track.demand().is_wanted());
		track.clone().abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
		assert!(!track.demand().is_wanted());
		assert!(track.abort_unwanted(Error::Stream(crate::StreamError::Cancel)).is_ok());
		producer.close();
	}

	fn recv_datagram(consumer: &mut datagram::Consumer) -> Poll<Result<Option<crate::datagram::Datagram>, Error>> {
		consumer.poll_recv(&kio::Waiter::noop())
	}

	fn received(consumer: &mut datagram::Consumer) -> u64 {
		match recv_datagram(consumer) {
			Poll::Ready(Ok(Some(datagram))) => datagram.timestamp.value(),
			other => panic!("expected a datagram, got {other:?}"),
		}
	}

	/// A datagram track shares no name with a stream track, and holds its own while live.
	#[test]
	fn datagram_tracks_are_a_namespace_apart() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		let _track = producer.create_track("audio", crate::track::Info::timed()).unwrap();
		let mut datagrams = producer.create_datagrams("audio", datagram::Info::default()).unwrap();
		assert!(producer.create_datagrams("audio", datagram::Info::default()).is_none());

		let mut reader = consumer.datagrams("audio").unwrap();
		datagrams
			.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
			.unwrap();
		assert_eq!(received(&mut reader), 0);

		// Once it ends, the name is free again, and a reader no longer joins it.
		datagrams.finish();
		assert!(matches!(recv_datagram(&mut reader), Poll::Ready(Ok(None))));
		assert!(matches!(
			consumer.datagrams("audio"),
			Err(Error::Stream(crate::StreamError::NotFound))
		));
		producer.create_datagrams("audio", datagram::Info::default()).unwrap();
	}

	/// A datagram track nothing publishes is asked of a handler, once however many readers
	/// want it, and the handler's answer reaches them all.
	#[test]
	fn a_datagram_request_resolves_with_its_answer() {
		let producer = Info::new().produce();
		let consumer = producer.consume();
		assert!(matches!(
			consumer.datagrams("audio"),
			Err(Error::Stream(crate::StreamError::NotFound))
		));

		let mut handler = producer.requests().datagrams();
		let requested = |handler: &mut DatagramRequests| handler.poll_requested(&kio::Waiter::noop());
		let mut first = consumer.datagrams("audio").unwrap();
		let mut second = consumer.datagrams("audio").unwrap();
		assert!(first.poll_info(&kio::Waiter::noop()).is_pending());
		let Poll::Ready(Ok(request)) = requested(&mut handler) else {
			panic!("expected a request");
		};
		assert!(requested(&mut handler).is_pending(), "the readers share one request");
		assert_eq!(request.name(), "audio");

		let info = datagram::Info::default().with_priority(2);
		let mut served = request.accept(info);
		assert!(matches!(second.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));
		served
			.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
			.unwrap();
		assert_eq!(received(&mut first), 0);
		assert_eq!(received(&mut second), 0);

		let mut refused = consumer.datagrams("video").unwrap();
		let Poll::Ready(Ok(request)) = requested(&mut handler) else {
			panic!("expected a request");
		};
		request.reject(Error::Stream(crate::StreamError::NotFound));
		assert!(matches!(
			recv_datagram(&mut refused),
			Poll::Ready(Err(Error::Stream(crate::StreamError::NotFound)))
		));
	}

	/// Creating a datagram track serves the readers already asking for it, before any
	/// handler takes their request.
	#[test]
	fn create_datagrams_fulfills_a_queued_request() {
		let producer = Info::new().produce();
		let mut handler = producer.requests().datagrams();
		let mut reader = producer.consume().datagrams("audio").unwrap();

		let info = datagram::Info::default().with_priority(2);
		let mut datagrams = producer.create_datagrams("audio", info).unwrap();
		assert!(matches!(reader.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));
		datagrams
			.write(crate::datagram::Datagram::new(crate::Timestamp::unscaled(0), "x"))
			.unwrap();
		assert_eq!(received(&mut reader), 0);
		assert!(handler.poll_requested(&kio::Waiter::noop()).is_pending());
	}

	/// Closing the broadcast refuses its queued datagram requests and every later one, and
	/// ends its handlers.
	#[test]
	fn close_refuses_datagram_requests() {
		let producer = Info::new().produce();
		let mut handler = producer.requests().datagrams();
		let consumer = producer.consume();
		let mut queued = consumer.datagrams("audio").unwrap();

		producer.close();
		assert!(matches!(
			recv_datagram(&mut queued),
			Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)))
		));
		assert!(matches!(
			consumer.datagrams("audio"),
			Err(Error::Stream(crate::StreamError::Unroutable))
		));
		assert!(matches!(
			handler.poll_requested(&kio::Waiter::noop()),
			Poll::Ready(Err(Error::Closed))
		));
	}

	/// A request whose readers all left is withdrawn, so a handler that never polls holds
	/// only the requests someone still waits for.
	#[test]
	fn a_datagram_request_nobody_waits_for_is_withdrawn() {
		let producer = Info::new().produce();
		let _handler = producer.requests().datagrams();
		let consumer = producer.consume();
		for name in ["a", "b", "c", "d"] {
			let left = consumer.datagrams(name).unwrap();
			drop(left);
		}
		let mut waiting = consumer.datagrams("e").unwrap();
		assert_eq!(producer.state.lock().datagram_requests.len(), 1);
		assert!(recv_datagram(&mut waiting).is_pending());
		// A withdrawn name is asked for afresh.
		let _again = consumer.datagrams("a").unwrap();
		assert_eq!(producer.state.lock().datagram_requests.len(), 2);
	}

	/// Losing the last datagram handler drops the requests it never took, and readers find
	/// nothing to ask after.
	#[test]
	fn dropping_the_datagram_handler_drops_its_queue() {
		let producer = Info::new().produce();
		let handler = producer.requests().datagrams();
		let consumer = producer.consume();
		let mut queued = consumer.datagrams("audio").unwrap();

		drop(handler.clone());
		assert!(recv_datagram(&mut queued).is_pending(), "a clone still handles it");
		drop(handler);
		assert!(matches!(recv_datagram(&mut queued), Poll::Ready(Err(Error::Dropped))));
		assert!(matches!(
			consumer.datagrams("audio"),
			Err(Error::Stream(crate::StreamError::NotFound))
		));
	}
}
