//! A broadcast is a named collection of tracks, split into a [Producer] and [Consumer] handle.
//!
//! A [Producer] creates tracks on demand: a [Consumer] subscribes by name, and the
//! producer either serves a track it already has or is handed a [`track::Request`] to
//! fill. Both handles are refcounted clones of one broadcast, which ends on
//! [`Producer::close`] or when the last producer drops. A broadcast has no finished state:
//! a publisher ends its content by finishing its tracks, and goes offline by closing.
//!
//! [Info] is the broadcast's static metadata, fixed for its lifetime.
use crate::{cache, datagram, origin::Incarnation, stats, track};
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
use track::{Backend, dispatch};

#[path = "listing.rs"]
mod listing;
// Sessions dedup a peer's listings per broadcast; a custom session has no public owner yet.
#[cfg(feature = "async")]
pub(crate) use listing::Owner;
pub(crate) use listing::TracksUpdate;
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
	#[deprecated(
		note = "Still caps track max_age until removal. Leave unset so publishers and subscribers determine freshness."
	)]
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
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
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

// Pending requests can themselves lead back to broadcasts and their tracks.
// Prove the graph once, before embedding it in the session's task sets.
type BroadcastState = crate::util::SendCell<BroadcastData>;
type SharedBroadcast = kio::Shared<BroadcastState>;

#[derive(Default)]
struct BroadcastData {
	#[cfg(debug_assertions)]
	reuse: track::Recent,
	// Weak references for deduplication. Doesn't prevent track auto-close.
	// Keyed by the track's shared `Arc<str>` name (the same Arc the handle holds) and its
	// copy: a metadata copy is an entry apart from the payload one.
	// The cache reclaims closed entries incrementally on insert so a long-lived
	// broadcast churning distinct track names stays bounded by the live count.
	tracks: WeakCache<track::Key, track::TrackWeak>,
	// Tracks a new one under their name replaced while their handlers still served their
	// history (see `track::TrackWeak::end_history`), which ends with the broadcast as theirs
	// does. Pruned as each joins.
	displaced: Vec<track::TrackWeak>,
	// When the groups of a relayed track first arrived, for the next copy of it.
	carries: track::Carries,

	// Shared across suffixes and producer clones; cache eviction must not reset IDs.
	unique: u64,

	// Pending requests keyed by track name, coalescing concurrent `track()` calls
	// and waiting for a dynamic handler to accept or deny them. A request leaves
	// here once handed out (the handler caches it in `tracks`, so lookups keep
	// coalescing onto it there).
	requests: TrackRequests,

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
	// Set on an origin's front, whose datagram readers follow the source it serves from.
	datagram_front: Option<datagram::Front>,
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

/// A front serves only logical tracks. Keep one queue of the right type, so each
/// pending lookup carries only what its handler will take.
type Routed = (track::RouteRequest, super::resume::Producer);
type Queue<T> = RequestQueue<track::Key, T>;
type TrackRequests = Backend<Queue<track::Request>, Queue<Routed>>;

impl Default for TrackRequests {
	fn default() -> Self {
		Self::Cached(Queue::default())
	}
}

impl TrackRequests {
	fn is_empty(&self) -> bool {
		dispatch!(self, |queue| queue.is_empty())
	}

	/// The name of each pending request, once per copy.
	fn names(&self) -> Vec<Arc<str>> {
		dispatch!(self, |queue| queue.keys().map(|key| key.name.clone()).collect())
	}

	fn has_handlers(&self) -> bool {
		dispatch!(self, |queue| queue.has_handlers())
	}

	fn peek(&self, key: &track::Key) -> Option<track::Passive> {
		match self {
			Self::Cached(queue) => Some(queue.get(key)?.peek()),
			Self::Routed(queue) => Some(queue.get(key)?.0.peek()),
		}
	}

	fn reject(&mut self, err: Error) {
		match self {
			Self::Cached(queue) => {
				for request in queue.drain_queued() {
					request.reject(err.clone());
				}
			}
			Self::Routed(queue) => {
				for (request, routes) in queue.drain_queued() {
					routes.end(Err(err.clone()));
					request.reject(err.clone());
				}
			}
		}
	}
}

/// The requests still queued under a name as its track is created, which the track answers.
#[derive(Default)]
struct Queued {
	/// The request the track accepts: the payload one, or else the metadata one, turned into it,
	/// as when every payload reader left.
	request: Option<track::Request>,
	/// The other of the two, whose readers the track takes over.
	waiting: Option<track::Request>,
	/// A metadata copy to renew. Its readers hold groups of headers alone, which no payload
	/// may join, so it ends.
	ended: Option<track::Request>,
}

impl Queued {
	fn take(queue: &mut Queue<track::Request>, key: &track::Key) -> Self {
		let mut queued = Self {
			request: queue.take(key),
			..Self::default()
		};
		let metadata = queue.take(&track::Key {
			meta: true,
			..key.clone()
		});
		match metadata {
			Some(metadata) if metadata.is_renewal() => queued.ended = Some(metadata),
			// Accepted outright where it can be, so its readers' demand is never off the track.
			Some(metadata) if queued.request.as_ref().is_none_or(track::Request::is_abandoned) => {
				queued.waiting = queued.request.replace(metadata.into_payload());
			}
			metadata => queued.waiting = metadata,
		}
		queued
	}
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
		// Judged once replaced: its producer may drop in between, moving it to serve history.
		let incumbent = self.tracks.get(weak.key());
		if let Some(live) = self.tracks.insert(weak.key().clone(), weak.clone()) {
			return Some(live);
		}
		if let Some(kept) = incumbent.filter(track::TrackWeak::serves_history) {
			self.displaced.retain(track::TrackWeak::serves_history);
			self.displaced.push(kept);
		}
		if self.relayed {
			weak.carry(&mut self.carries);
		}
		#[cfg(debug_assertions)]
		if !self.relayed && self.datagram_front.is_none() && !weak.key().meta {
			self.reuse.attach(&weak);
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
		self.requests.reject(err.clone());
		for request in self.datagram_requests.drain(..) {
			request.reject(err.clone());
		}
		self.datagram_front = None;
		for track in self.tracks.values() {
			track.reject(err.clone());
		}
	}

	/// End the history each track's handlers still serve once its producer left, returning the
	/// listings they kept, to drop once the broadcast's lock is released.
	fn end_histories(&mut self) -> Vec<Unlist> {
		let displaced = std::mem::take(&mut self.displaced);
		(self.tracks.values().chain(&displaced))
			.filter_map(track::TrackWeak::end_history)
			.collect()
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

	/// The track cached under `key`, live or kept after its producer left (see
	/// [`WeakEntry::is_live`]). Writing through the guard wakes every [`Demand`] watcher, so
	/// only reclaiming a closed entry writes: a hit or a miss just reads.
	fn live_track(state: &mut kio::Mut<'_, Self>, key: &track::Key) -> Option<track::TrackWeak> {
		let live = state.tracks.get(key);
		if live.is_none() && state.tracks.contains_key(key) {
			state.tracks.remove(key);
		}
		live
	}

	/// The track serving `key` now, published or requested, read without joining its demand.
	/// One kept after its producer left serves nothing now: only a read joins it (see
	/// [`track::TrackWeak::answers`]).
	fn peek(state: &mut kio::Mut<'_, Self>, key: &track::Key) -> Option<track::Passive> {
		if let Some(weak) = Self::live_track(state, key).filter(|weak| weak.is_live()) {
			return Some(weak.peek());
		}
		state.requests.peek(key)
	}

	/// The entry a use of `asked` reads now: the metadata copy only where the handler serves
	/// one apart, and the payload copy otherwise, whose headers a metadata reader takes. So
	/// does a track the producer created or reserved while it `answers` the use.
	fn key(&self, asked: &track::Key, answers: impl FnOnce(&track::TrackWeak) -> bool) -> track::Key {
		let payload = track::Key::payload(asked.name.clone());
		let apart = asked.meta
			&& self.meta
			&& !(self.tracks.get(&payload)).is_some_and(|track| track.is_created() && answers(&track));
		match apart {
			true => asked.clone(),
			false => payload,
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
	state: SharedBroadcast,

	// Ingress stats scope, set by a tagged `origin::Producer` at
	// `route`. Inherited by the tracks this producer creates. Empty
	// (no-op) for an untagged broadcast.
	stats: stats::Scope,
}

impl Producer {
	/// Create a producer for the given broadcast metadata. Prefer [`Info::produce`].
	pub fn new(info: Info) -> Self {
		let state = SharedBroadcast::default();
		Self {
			info: Arc::new(info),
			alive: Alive::new(state.clone()),
			state,
			stats: stats::Scope::default(),
		}
	}

	/// A front keeps payload and metadata requests apart. Each route decides which
	/// underlying copy serves them.
	pub(super) fn front(info: Info) -> Self {
		let broadcast = Self::new(info);
		{
			let mut state = broadcast.state.lock();
			state.requests = Backend::Routed(Queue::default());
			state.meta = true;
		}
		broadcast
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

	/// Serve [metadata subscriptions](crate::meta) separately for the lifetime of this broadcast.
	///
	/// Call before sharing the broadcast. The [request handler](Self::requests) then receives a
	/// separate [metadata request](track::Request::meta) for each name it serves. A track made
	/// with [`Self::create_track`], [`Self::unique_track`] or [`Self::reserve_track`] shares its
	/// payload copy with metadata readers instead, asking the handler for nothing. Serve a request
	/// with [`track::Producer::append_header`] and
	/// [`group::Producer::write_header`](crate::group::Producer::write_header), matching the
	/// payload track's info, timestamps, plain sizes and group boundaries exactly.
	///
	/// A payload request can be just an info lookup. Accept it to publish the track info,
	/// then wait for a subscription or a fill before producing payload.
	///
	/// By default metadata readers take headers from the payload track. A hop that cannot
	/// carry the mode still asks for payload, even when only metadata readers are downstream.
	pub fn serve_meta(&self) {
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
		Demand::new(self.alive.token.consume().passive(), self.state.clone(), None)
	}

	/// [`Self::demand`] counting only the tracks whose name `filter` returns `true` for,
	/// whether published or still requested, so readers of a status track don't keep an
	/// idle pipeline running.
	///
	/// `filter` must always answer the same for a name, since a track may be judged only once.
	///
	/// ```
	/// let broadcast = moq_net::broadcast::Info::new().produce();
	/// let demand = broadcast.demand_where(|name| !name.starts_with(".status"));
	/// assert!(!demand.wanted());
	/// ```
	pub fn demand_where(&self, filter: impl Fn(&str) -> bool + Send + Sync + 'static) -> Demand {
		Demand::new(
			self.alive.token.consume().passive(),
			self.state.clone(),
			Some(Filter(Arc::new(filter))),
		)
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
	/// This also serves the [metadata readers](Self::serve_meta) still waiting for a handler to
	/// take their request, which read this track instead. A metadata copy still queued for renewal
	/// ends, so its readers look the track up again.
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
		let (name, info) = (name.into(), info.into().unwrap_or_default().authored());
		let mut state = self.state.lock();
		// A queued renewal this info would change is answered as its handler would answer it,
		// ending the readers that hold the old info. Under the lock, so the name passes straight
		// to the new track; the ended track's producer drops after it, since its last guard looks
		// this broadcast up.
		let key = track::Key::payload(name.clone());
		let Backend::Cached(queue) = &mut state.requests else {
			return None;
		};
		let replaced = match queue.get(&key) {
			Some(request) if request.conflicts(&info) => {
				queue.take(&key).map(|request| request.unlisted().accept(info.clone()))
			}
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
		let key = track::Key::payload(name.clone());
		let live = state.tracks.get(&key).is_some_and(|track| track.is_live());
		let Queued {
			request,
			waiting,
			ended,
		} = match &mut state.requests {
			Backend::Routed(_) => Queued::default(),
			Backend::Cached(queue) => {
				// Refused below, leaving the metadata readers to the handler serving the name.
				if live && queue.get(&key).is_none() {
					return None;
				}
				Queued::take(queue, &key)
			}
		};
		// A consumer may have requested this name before it existed (a live
		// [`Requests`] queues such requests). Creating the track fulfills that
		// request: its consumers resolve against this very producer. Without
		// this they would be stranded, since the name is taken the moment the
		// track exists, so no handler could ever serve their queue entry.
		if let Some(request) = request {
			// Listed below, under the lock this holds, rather than by the accept.
			let track = request
				.unlisted()
				.with_stats(self.stats.clone())
				.homed(Home(self.state.clone()))
				.accept(info.clone());
			// Cache it like a served request so concurrent lookups coalesce. The
			// only live same-name entry is the request's own track, as a renewal's.
			// That entry is the handler's, so it gives way to one marked created.
			let weak = track.weak().created();
			if state.cache_track(weak.clone()).is_some() {
				state.tracks.remove(&key);
				state.tracks.insert(key, weak);
			}
			if let Some(waiting) = &waiting {
				waiting.hand_over(&track);
			}
			let unlist = Unlist::list(&self.state, &mut state.listing, name, Listed::Track(info));
			// Ending a request looks this broadcast up.
			drop(state);
			drop((waiting, ended));
			return Some(track.listed(unlist));
		}

		let track = track::Producer::new(self.info.clone(), name.clone(), info.clone())
			.with_stats(self.stats.clone())
			.homed(Home(self.state.clone()));
		if !state.insert_track(track.weak().created()) {
			return None;
		}
		let unlist = Unlist::list(&self.state, &mut state.listing, name, Listed::Track(info));
		drop(state);
		drop(ended);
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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

	/// Answer datagram lookups through `front`, on the broadcast an origin's front serves.
	pub(super) fn route_datagrams(&self, front: datagram::Front) {
		self.state.lock().datagram_front = Some(front);
	}

	/// Simulate a subscriber committing a received track, including its relay metadata.
	#[cfg(any(all(test, feature = "async"), feature = "_fuzz"))]
	pub(crate) fn received_track(&self, name: &str, info: track::Info) -> Option<track::Producer> {
		Some(self.reserve_track(name)?.stage(info).commit())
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
		if !state.insert_track(request.weak().created()) {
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
		state.insert_track(request.weak().created()).then_some(request)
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
		self.insert_created(state, name.into(), info.into().unwrap_or_default().authored())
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
			epoch: None,
			alive: self.alive.token.consume(),
			state: self.state.clone(),
			stats: stats::Scope::default(),
		}
	}

	/// Take the broadcast offline for good, whether or not other clones are still alive.
	///
	/// This ends no content: a broadcast has no finished state. To end it cleanly,
	/// [finish](track::Producer::finish) each track first, so its readers drain to its end; a
	/// track still open when its producer drops aborts for its readers instead.
	///
	/// Retracts its announcement and local discovery; a later [`super::origin::Route::announce`] fails
	/// with [`Error::Closed`]. Tracks already handed out carry on until their producers
	/// finish them or drop the last handle. Every later [`Consumer::track`], and every name reserved or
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
	state: SharedBroadcast,
	// Run once the broadcast ends: on close or the last producer-side handle dropping.
	// The route owning the broadcast retracts through it. `None` for a standalone broadcast.
	on_close: kio::Lock<Option<Box<dyn FnOnce() + Send>>>,
	// How long a session's source still names the identity that minted it. Held on the
	// producer side, never by a consumer, so the selection it may hold is dropped by its
	// session rather than wherever the last consumer goes.
	validity: RequestValidity,
}

impl Alive {
	fn new(state: SharedBroadcast) -> Arc<Self> {
		Arc::new(Self {
			token: kio::Producer::default(),
			state,
			on_close: kio::Lock::new(None),
			validity: RequestValidity::default(),
		})
	}

	/// Take the broadcast offline. See [`Producer::close`].
	fn close(&self) {
		{
			// A rejected route can wake a reader that looks up another track inline.
			let _hold = kio::hold();
			let mut state = self.state.lock();
			if std::mem::replace(&mut state.closing, true) {
				return;
			}
			// A name that was reserved or queued but never served can't arrive now,
			// and `Consumer::track` answers `Unroutable` for one asked about after this
			// point. Say the same to whoever asked earlier.
			state.reject_unserved(Error::Stream(crate::StreamError::Unroutable));
			let listings = state.end_histories();
			state.close_listing();
			drop(state);
			drop(listings);
		}
		let _ = self.token.close();
		self.retract();
	}

	/// See [`Producer::close_unheld`].
	fn close_unheld(&self) -> bool {
		let (token, listings) = {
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
			let listings = state.end_histories();
			state.close_listing();
			(token, listings)
		};
		drop(listings);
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
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn token(route: Option<kio::Consumer<()>>) -> Self {
		route.map(Self::Route).unwrap_or_default()
	}

	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
pub(crate) struct SourceGuard(Producer);

impl SourceGuard {
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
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
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) struct SourceHandlers {
	pub tracks: Requests,
	pub datagrams: DatagramRequests,
	pub lister: Lister,
}

impl SourceHandlers {
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
	state: SharedBroadcast,
	// Ingress stats scope, applied to the tracks this handler serves. Empty (no-op)
	// for an untagged broadcast.
	stats: stats::Scope,
	// Declared after `alive` so it drops second: when this was the broadcast's last
	// handle, `Alive` has already ended it and answered every queued request
	// `Unroutable`, so the handler's own `Dropped` rejection finds nothing left.
	_handler: Handler,
}

/// Counts one live [`Requests`], rejecting the queued requests when the last one drops.
struct Handler(SharedBroadcast);

impl Handler {
	fn new(state: SharedBroadcast) -> Self {
		dispatch!(&mut state.lock().requests, |queue| queue.add_handler());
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
		let _hold = kio::hold();
		let mut state = self.0.lock();
		if dispatch!(&mut state.requests, |queue| queue.remove_handler()) {
			// No handlers left to fulfill pending requests; reject them so consumers
			// don't block forever on tracks nobody will serve.
			state.requests.reject(Error::Dropped);
		}
	}
}

/// The broadcast a track was created or requested in: its closing ends a track still read when
/// its last producer leaves with `Unroutable`, and a track a [`Requests`] handler served is
/// requested again through it.
#[derive(Clone)]
pub(super) struct Home(SharedBroadcast);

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
	#[expect(
		clippy::result_large_err,
		reason = "hand the request back to end its readers without allocating"
	)]
	pub(super) fn request(&self, request: track::Request) -> Result<(), track::Request> {
		let mut state = self.0.lock();
		let weak = request.weak();
		if state.closing
			|| state
				.tracks
				.get(weak.key())
				.is_some_and(|live| live.is_live() && !live.same_channel(&weak))
		{
			return Err(request);
		}
		let Backend::Cached(queue) = &mut state.requests else {
			return Err(request);
		};
		if queue.get(weak.key()).is_some() {
			return Err(request);
		}
		queue.insert(weak.key().clone(), request)
	}
}

impl Requests {
	fn new(info: Arc<Info>, alive: Arc<Alive>, state: SharedBroadcast, stats: stats::Scope) -> Self {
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
		let request = ready!(self.poll_pending(
			waiter,
			|requests| match requests {
				Backend::Cached(queue) => Some(queue),
				Backend::Routed(_) => None,
			},
			track::Request::weak
		))?;
		Poll::Ready(Ok(request.claim().with_stats(self.stats.clone()).renewable()))
	}

	/// Take a front's logical track together with the routes its readers already watch.
	pub(super) fn poll_routed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Routed, Error>> {
		let (request, routes) = ready!(self.poll_pending(
			waiter,
			|requests| match requests {
				Backend::Routed(queue) => Some(queue),
				Backend::Cached(_) => None,
			},
			|(request, _)| request.weak()
		))?;
		Poll::Ready(Ok((request.claim(), routes)))
	}

	fn poll_pending<T>(
		&self,
		waiter: &kio::Waiter,
		select: fn(&mut TrackRequests) -> Option<&mut Queue<T>>,
		weak: fn(&T) -> track::TrackWeak,
	) -> Poll<Result<T, Error>> {
		// A source that no longer names the identity that minted it takes no new track:
		// ending it refuses what is queued with `Unroutable`, while the tracks it handed
		// out run on. Checked outside the broadcast lock, since the selection reads the origin.
		if self.alive.validity.check(waiter).is_err() {
			self.alive.close();
		}
		let mut state = ready!(self.state.poll(waiter, |state| {
			if dispatch!(&state.requests, |queue| queue.has_queued()) || state.closing {
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}));

		let queue = select(&mut state.requests).ok_or(Error::Closed)?;
		let name = queue.pop().ok_or(Error::Closed)?;
		let pending = queue.remove(&name).expect("popped key must be pending");
		// Cache the served track so concurrent lookups coalesce onto it. If a live track already
		// holds the name (a publish raced the request), `insert` keeps it rather than shadowing it.
		let _ = state.cache_track(weak(&pending));
		// Claimed after the lock is released, since claiming wakes the track's subscribers
		// and an inline executor can re-enter the broadcast from that wake. A close landing
		// in between rejects the request, as it would one still queued.
		drop(state);
		Poll::Ready(Ok(pending))
	}

	/// Create a consumer that can subscribe to tracks in this broadcast.
	pub fn consume(&self) -> Consumer {
		Consumer {
			info: self.info.clone(),
			epoch: None,
			alive: self.alive.token.consume(),
			state: self.state.clone(),
			stats: stats::Scope::default(),
		}
	}

	/// What a request to the peer for this source must still hold when it goes out, for
	/// an operation on a track the source already handed out.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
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
	state: SharedBroadcast,
	stats: stats::Scope,
}

impl DatagramRequests {
	fn new(alive: Arc<Alive>, state: SharedBroadcast, stats: stats::Scope) -> Self {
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
use futures_util::FutureExt;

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

/// Why a broadcast serves no lookup of a track now.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Unserved {
	/// The broadcast ended.
	Ended,
	/// Nothing publishes the track and no handler would serve a request for it.
	Absent,
}

impl Unserved {
	/// The error a lookup reports.
	pub(crate) fn error(self) -> Error {
		match self {
			Self::Ended => Error::Stream(crate::StreamError::Unroutable),
			Self::Absent => Error::Stream(crate::StreamError::NotFound),
		}
	}
}

impl From<Unserved> for track::Refusal {
	fn from(unserved: Unserved) -> Self {
		match unserved {
			Unserved::Ended => unserved.error().into(),
			Unserved::Absent => Self::Absent,
		}
	}
}

/// Subscribe to arbitrary broadcast/tracks.
///
/// Its close signal means this broadcast object ended, not that the path went
/// offline: announcements say whether a path is live, and a new publisher may
/// announce the same path again.
#[derive(Clone)]
pub struct Consumer {
	info: Arc<Info>,
	epoch: Option<u64>,
	// Broadcast liveness (read-only): watched for close.
	alive: kio::Consumer<()>,
	// Track registry plus request queue; a track handle's requests read the registry and enqueue.
	state: SharedBroadcast,
	// Egress stats scope, set by a tagged `origin::Consumer` at the broadcast
	// handoff. Inherited by the tracks subscribed through this handle. Empty (no-op)
	// for an untagged broadcast.
	stats: stats::Scope,
}

impl Consumer {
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

	/// Stamp the route that answered this request, overriding [`Info::identity`].
	pub(super) fn with_incarnation(mut self, incarnation: Incarnation, stats: stats::Scope) -> Self {
		self.stats = stats;
		#[cfg(feature = "_relay")]
		self.stats.bind(&incarnation);
		let Incarnation(identity, epoch) = incarnation;
		if self.info.identity.as_ref() != Some(&identity) {
			Arc::make_mut(&mut self.info).identity = Some(identity);
		}
		self.epoch = Some(epoch);
		self
	}

	/// The [route incarnation](crate::origin::RouteInfo::incarnation) at resolution,
	/// unchanged by later switches. Standalone broadcasts return `None`.
	pub fn incarnation(&self) -> Option<Incarnation> {
		Some(Incarnation(self.info.identity.clone()?, self.epoch?))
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
		self.lookup(name, false).map_err(Unserved::error)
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
		self.lookup(name, true).map_err(Unserved::error)
	}

	/// [`Self::track`], or [`Self::track_meta`] with `meta`, saying why it serves no lookup.
	pub(crate) fn lookup(&self, name: &str, meta: bool) -> Result<track::Consumer, Unserved> {
		let key = track::Key {
			name: name.into(),
			meta,
		};
		let current = {
			let mut state = self.state.lock();
			// An ended broadcast serves nothing new, not even a track it still has:
			// the lookup answers what a fresh `request` for the path would.
			// Tracks already handed out are untouched.
			if state.closing {
				return Err(Unserved::Ended);
			}
			let live = state.key(&key, |track| track.is_live());
			let current = BroadcastState::peek(&mut state, &live);
			// One kept after its producer left is still there to read.
			let kept = state.key(&key, |_| true);
			if current.is_none()
				&& !state.requests.has_handlers()
				&& BroadcastState::live_track(&mut state, &kept).is_none()
			{
				return Err(Unserved::Absent);
			}
			current
		};
		// Bound to *this* handle's view of the broadcast, so a catalog track resolves its
		// relative references against the path we were handed out at rather than the one
		// the producer was created at, and tagged with this broadcast's egress scope so its
		// subscriptions, fetches, and groups are attributed to the same broadcast. A payload
		// lookup is also attributed to the track on the session reading it; a metadata one
		// sends no payload, so it counts toward the broadcast alone.
		let stats = match meta {
			true => self.stats.metadata(),
			false => self.stats.track(name),
		};
		Ok(track::Consumer::lookup(key, self.info.clone(), self.clone(), current).with_stats(stats))
	}

	/// Consume the datagram track `name`, live from now.
	///
	/// Joins the track a producer publishes, or asks a [`DatagramRequests`] handler for it,
	/// whose answer the consumer reads. Fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable) once the broadcast
	/// has ended, and `Error::Stream(StreamError::NotFound)` when nothing publishes the track and no handler
	/// would serve a request for it.
	pub fn datagrams(&self, name: &str) -> Result<datagram::Consumer, Error> {
		self.datagrams_inner(name, true)
	}

	/// [`Self::datagrams`] for a reader held to answer a peer's lookup: it adds demand, but
	/// counts no subscription until its priority is set.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn datagrams_lookup(&self, name: &str) -> Result<datagram::Consumer, Error> {
		self.datagrams_inner(name, false)
	}

	fn datagrams_inner(&self, name: &str, counted: bool) -> Result<datagram::Consumer, Error> {
		self.datagrams_join(name, self.stats.track(name), datagram::DEFAULT_PRIORITY, counted)
	}

	/// [`Self::datagrams`] at `priority`, counting under `stats`.
	pub(super) fn datagrams_join(
		&self,
		name: &str,
		stats: stats::Scope,
		priority: i8,
		counted: bool,
	) -> Result<datagram::Consumer, Error> {
		let mut state = self.state.lock();
		if state.closing {
			return Err(Error::Stream(crate::StreamError::Unroutable));
		}
		if let Some(front) = state.datagram_front.clone() {
			drop(state);
			return front.join(name, stats, priority, counted, self.alive.clone());
		}
		if let Some(live) = state.datagrams.get(name)
			&& let Some(consumer) = live.try_consume(stats.clone(), priority, counted)
		{
			return Ok(consumer);
		}
		if state.datagram_handlers == 0 {
			return Err(Error::Stream(crate::StreamError::NotFound));
		}
		let request = datagram::Request::new(name.into()).homed(Home(self.state.clone()));
		let consumer = request
			.weak()
			.try_consume(stats, priority, counted)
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn datagrams_live(&self, name: &str) -> Option<datagram::Consumer> {
		self.datagrams_observe(name, self.stats.track(name))
	}

	/// [`Self::datagrams_live`], counting under `stats`.
	pub(super) fn datagrams_observe(&self, name: &str, stats: stats::Scope) -> Option<datagram::Consumer> {
		let state = self.state.lock();
		if state.closing {
			return None;
		}
		if let Some(front) = state.datagram_front.clone() {
			drop(state);
			return front.observe(name, stats, self.alive.clone());
		}
		state.datagrams.get(name)?.observe(stats)
	}

	/// Ready once [`Self::datagrams_observe`] would find a track `name`. Never on an origin's
	/// front, whose own readers wait for its sources.
	pub(super) fn poll_datagrams(&self, name: &str, waiter: &kio::Waiter) -> Poll<()> {
		let _state = ready!(self.state.poll(waiter, |state| {
			match !state.closing && state.datagram_front.is_none() && state.datagrams.get(name).is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		Poll::Ready(())
	}

	/// Whether datagram lookups reach a local producer or handler, rather than a session that
	/// relays a peer's broadcast, here or at the source an origin serves this broadcast from.
	///
	/// A session always answers a lookup, and a moq-lite 05/06 one subscribes to the stream
	/// track of the same name to answer one, so a lite-05/06 publisher only asks a local one
	/// for a name's datagram track before its stream track answers.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn has_local_datagrams(&self) -> bool {
		let state = self.state.lock();
		match state.datagram_front.clone() {
			Some(front) => {
				drop(state);
				front.source().is_some_and(|source| source.has_local_datagrams())
			}
			None => !state.relayed,
		}
	}

	/// Whether the source of this broadcast keeps a name's stream track and datagram track
	/// apart: a local one, or a moq-lite 07 peer's. The others carry a name's two kinds on one
	/// subscription, so a datagram beside a stream track of that name may be the same
	/// subscription's.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn distinguishes_kinds(&self) -> bool {
		let state = self.state.lock();
		match state.datagram_front.clone() {
			Some(front) => {
				drop(state);
				front.source().is_some_and(|source| source.distinguishes_kinds())
			}
			None => !state.relayed || state.kinds,
		}
	}

	/// Whether a producer serves the stream track `name`, here or at the source an origin
	/// serves this broadcast from, rather than a request still waiting for an answer.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn publishes_track(&self, name: &str) -> bool {
		let mut state = self.state.lock();
		if BroadcastState::live_track(&mut state, &track::Key::payload(name))
			.is_some_and(|live| live.is_live() && live.minted())
		{
			return true;
		}
		let Some(front) = state.datagram_front.clone() else {
			return false;
		};
		drop(state);
		front.source().is_some_and(|source| source.publishes_track(name))
	}

	/// Join the demand of the track serving `name`, requesting it from a [`Requests`]
	/// when nothing serves it yet. Registers the subscription before exposing demand.
	/// Errors as [`Self::track`] does.
	pub(super) fn resolve_track(
		&self,
		asked: &track::Key,
		read: track::Read<'_>,
	) -> Result<(track::Active, Option<track::Preferences>), Unserved> {
		let subscription = read.subscription();
		let (mut state, key) = loop {
			let mut state = self.state.lock();

			if state.closing {
				return Err(Unserved::Ended);
			}

			// Which copy serves a metadata read may change between uses, as the track is created
			// or its producer leaves.
			let key = state.key(asked, |track| {
				track.is_live() || track.answers(read, state.requests.has_handlers())
			});

			// Reuse a live producer if one is already publishing the track. A closed entry
			// is reclaimed and we fall through to a fresh request.
			let Some(weak) = BroadcastState::live_track(&mut state, &key) else {
				break (state, key);
			};
			// One kept after its producer left serves only a read it answers, which a handler
			// could otherwise serve with a new producer whose track then replaces it.
			let kept = !weak.is_live();
			if kept && !weak.answers(read, state.requests.has_handlers()) {
				break (state, key);
			}
			// Join outside the lock: the subscription and the first consumer wake the
			// serving session, which may re-enter this broadcast. The track's own lock
			// still orders the join against its idle teardown.
			drop(state);
			if let Some(resolved) = weak.try_consume(subscription, kept) {
				return Ok(resolved);
			}
			// It closed between the liveness probe and the count bump (an idle teardown
			// committing under us), or its broadcast stopped keeping it. Look again: a track
			// kept is judged for this read as one found closed is, and one gone is reclaimed
			// and requested again, rather than handing back a consumer of a dead track.
		};

		// Only a handler that already took the request can be watching demand, so
		// joining a queued request under the broadcast lock wakes no observer.
		if let Some(pending) = state.requests.peek(&key) {
			return Ok(pending.join(subscription));
		}

		// The first reader must already watch the front's routes. A cache writer
		// (and the fill queue and renewal it owns) belongs only to a copy.
		match &mut state.requests {
			Backend::Cached(queue) => {
				let request = track::Request::new(self.info.clone(), key.clone()).homed(Home(self.state.clone()));
				let resolved = request.peek().join(subscription);
				queue.insert(key.clone(), request).map_err(|_| Unserved::Absent)?;
				Ok(resolved)
			}
			Backend::Routed(queue) => {
				let routes = super::resume::Producer::new();
				let request = track::RouteRequest::new(self.info.clone(), key.clone(), routes.consume());
				let resolved = request.peek().join(subscription);
				queue
					.insert(key.clone(), (request, routes))
					.map_err(|_| Unserved::Absent)?;
				Ok(resolved)
			}
		}
	}

	/// Read the track serving `name` now, without joining its demand or requesting it.
	/// Once the broadcast has ended, `ended` stands in for a track it no longer serves.
	pub(super) fn peek_track(&self, key: &track::Key, ended: Option<&track::Passive>) -> Option<track::Passive> {
		let mut state = self.state.lock();
		let key = state.key(key, |track| track.is_live());
		BroadcastState::peek(&mut state, &key).or_else(|| ended.filter(|_| state.closing).cloned())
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
	pub(crate) fn weak(&self) -> WeakConsumer {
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
pub(crate) struct WeakConsumer {
	info: Arc<Info>,
	alive: kio::ConsumerPassive<()>,
	state: SharedBroadcast,
}

impl WeakConsumer {
	/// Wait for the broadcast to close without signalling fresh demand.
	pub(super) fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<&Info> {
		self.alive.poll_closed(waiter).map(|()| self.info.as_ref())
	}

	/// Upgrade to a full [`Consumer`] sharing the same broadcast state.
	pub fn consume(&self) -> Consumer {
		Consumer {
			info: self.info.clone(),
			epoch: None,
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
/// Obtained from [`Producer::demand`], or [`Producer::demand_where`] to count only some
/// tracks. The broadcast is wanted while any of its tracks is
/// ([`track::Demand::wanted`] is `Some`) or a track request waits for a [`Requests`]
/// handler, so a publisher can follow its readers without holding every track's producer.
/// Datagram tracks don't count.
/// It's a weak handle: it neither keeps the broadcast alive nor counts as demand.
/// Each clone watches on its own, so its first
/// [`poll_wanted_changed`](Self::poll_wanted_changed) reports the current value.
pub struct Demand {
	alive: kio::ConsumerPassive<()>,
	state: SharedBroadcast,
	// The track names that count, or every name without one. Only called with no lock held,
	// since it's the application's and may read the broadcast.
	filter: Option<Filter>,
	// This handle's inbox in [`BroadcastState::demands`].
	inbox: u64,
	// One watcher per track, each counting its track in `wanted` while the track is wanted,
	// so a reader coming or going re-polls only its own track.
	watchers: kio::Tasks<Watcher>,
	wanted: Arc<AtomicUsize>,
	// The value `poll_wanted_changed` last returned, or `None` before it returned any.
	prev: Option<bool>,
}

/// The names a [`Demand`] counts.
#[derive(Clone)]
struct Filter(Arc<dyn Fn(&str) -> bool + Send + Sync>);

// Keeps `Demand` unwind safe whatever the closure captures. Called with no lock held, a filter
// that panics costs only its own handle the tracks it was judging, never the broadcast's state.
impl std::panic::UnwindSafe for Filter {}
impl std::panic::RefUnwindSafe for Filter {}

impl Clone for Demand {
	fn clone(&self) -> Self {
		Self::new(self.alive.clone(), self.state.clone(), self.filter.clone())
	}
}

impl Demand {
	fn new(alive: kio::ConsumerPassive<()>, state: SharedBroadcast, filter: Option<Filter>) -> Self {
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
			filter,
			inbox,
			watchers: kio::Tasks::new(),
			wanted: Arc::default(),
			prev: None,
		}
	}

	/// Whether the broadcast is open and any track it counts is wanted or requested right now.
	pub fn wanted(&self) -> bool {
		if self.alive.is_closed() {
			return false;
		}
		let state = self.state.read();
		let Some(Filter(filter)) = &self.filter else {
			return !state.requests.is_empty() || state.tracks.values().any(|track| track.is_wanted());
		};
		let mut names = state.requests.names();
		names.extend(
			(state.tracks.values())
				.filter(|track| track.is_wanted())
				.map(|track| track.name().clone()),
		);
		drop(state);
		names.iter().any(|name| filter(name))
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

	/// Watch the counted tracks cached since the last look, returning whether a request for
	/// one is pending. Parks `waiter` on either changing.
	fn poll_cached(&mut self, waiter: &kio::Waiter) -> bool {
		loop {
			let mut requested = false;
			let mut names = Vec::new();
			let polled = self.state.poll(waiter, |state| {
				match self.filter {
					None => requested = !state.requests.is_empty(),
					Some(_) => names = state.requests.names(),
				}
				match state.demands[self.inbox].is_empty() {
					true => Poll::Pending,
					false => Poll::Ready(()),
				}
			});
			let Poll::Ready(mut state) = polled else {
				return requested || names.iter().any(|name| self.counts(name));
			};
			let cached = std::mem::take(&mut state.demands[self.inbox]);
			drop(state);
			for track in cached {
				if !self.counts(track.name()) {
					continue;
				}
				self.watchers.push(Watcher {
					track: track.demand(),
					counted: false,
					wanted: self.wanted.clone(),
				});
			}
		}
	}

	fn counts(&self, name: &str) -> bool {
		self.filter.as_ref().is_none_or(|Filter(filter)| filter(name))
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
mod test;
