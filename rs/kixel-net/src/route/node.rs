//! One origin's router, shared by the sessions on that origin.
//!
//! A lite-07 session has one neighbour key for both directions. A caller
//! using independent streams can register each under its own key. Keys on
//! the same session share a tag so a claim never travels back to its source.
//! Dropping a [`Stream`] removes its key and any send-only mounts
//! ([`Stream::mount`]) answering part of that watch.
//!
//! The node does no I/O. A session feeds it what the peer sent and takes from its queue
//! the messages to send and the claims to serve into the origin. A claim is served
//! through the session a request for it leaves on, once per node claiming it that a
//! route reaches. A session lets go of a claim only once another serves it, and a session
//! that closes leaves what it served behind ([`Orphan`]) until then, so the origin holds
//! the claim for as long as the router's reader shows it.
//!
//! The origin's own claims, everything in its table the route layer did not put there,
//! reach the router as an endpoint's would: through a neighbour that is the origin.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	sync::{Arc, Mutex, MutexGuard},
	task::{Poll, ready},
};

use kio::clock::{Deadlines, Instant};

use crate::{Identity, Path};

mod outbox;

use outbox::Outbox;

use super::{
	Error, Id, Item, Kind, Metric,
	prefix::ancestors,
	relay::{self, Next, NodeName, Port, Rank, Role, Router, Standing},
};

/// One routing session, independent watch, or mount.
pub type Key = u64;

/// The keys the origin's own claims are filed under, one per [`Filing`]; sessions are
/// numbered past them.
const OWN: std::ops::Range<Key> = 0..4;

/// How the origin files one of its own claims.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Filing {
	/// It crossed a marked link before it reached the origin, so a marked neighbour is
	/// never told it.
	pub marked: bool,
	/// It entered the origin from a cluster peer or upstream, so a neighbour reading the
	/// local view is never told it.
	pub remote: bool,
}

impl Filing {
	/// The key the claims filed so are given under.
	fn key(self) -> Key {
		Key::from(self.marked) | Key::from(self.remote) << 1
	}
}

/// What a claim's publisher says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
#[non_exhaustive]
pub struct Attr {
	/// Publisher run epoch; higher epochs supersede lower ones.
	pub epoch: u64,
	/// How many segments the claim's own prefix lacks of the path it is announced at: 0
	/// for a claim exactly there (see [`Item::lowered`]).
	pub above: u64,
}

impl Attr {
	/// A claim of the publisher run `epoch`, announced exactly where it is made.
	pub fn new(epoch: u64) -> Self {
		Self { epoch, above: 0 }
	}

	/// Announce it `above` segments beneath its own prefix.
	pub fn with_above(mut self, above: u64) -> Self {
		self.above = above;
		self
	}
}

impl Item for Attr {
	fn lowered(&self, by: u64) -> Self {
		Self {
			above: self.above.saturating_add(by),
			..self.clone()
		}
	}

	fn above(&self) -> u64 {
		self.above
	}

	fn epoch(&self) -> u64 {
		self.epoch
	}
}

/// A claim on the route layer.
pub type Claim = relay::Claim<Attr>;

/// A change to a claim on the route layer.
pub type Change = relay::Change<Attr>;

/// A message on a session's announce stream.
pub type Msg = relay::Msg<Identity, Attr>;

/// A broadcast on the route layer.
pub type Broadcast = relay::Broadcast<Identity>;

/// A claim as the origin serves it through one session.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Served {
	/// Claim attributes reported by the publisher.
	pub attr: Attr,
	/// From this node to the publisher.
	pub cost: Metric,
	/// The lowest link priority on the way.
	pub priority: i8,
	/// The way crosses a session whose far end sent GOAWAY, is being left, or is stale.
	pub draining: bool,
	/// Whether a route reaches it; while none does it stays shown, and serves nothing.
	pub available: bool,
	/// The one a reader here follows, and a request naming no node: one per broadcast,
	/// across every claimant, or each local giver of this node's own winning claim
	/// ([`relay::Way::closest`]).
	pub primary: bool,
	/// When [`Self::primary`] last changed, 0 for a way that never was the closest. One change
	/// moves it off a way and onto another at the same turn, but each session applies its own
	/// half: a primary way older than any other way's turn was replaced, and its session has
	/// yet to hear.
	pub turn: u64,
	/// The claimant's way this node sends on to its neighbours: one per claimant
	/// ([`relay::Way::exported`]).
	pub exported: bool,
	/// Each relay it entered or left a routing domain by, as [`relay::Claim::chain`].
	pub chain: Vec<Id>,
	/// The way to it crossed a marked link, so the origin never offers it to an upstream.
	pub marked: bool,
	/// The node a request through the session names, or `None` when the peer selects:
	/// it gave this node the claim itself.
	pub named: Option<NodeName>,
	/// Which showing of the claim this is: every slot of it shares one, and a claim
	/// shown again after every slot left gets a new one, so a session still releasing
	/// the old showing's copy never takes the new one's with it.
	pub lifecycle: u64,
}

/// A change to what a session serves into the origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
	/// Serve `origin`'s claim of the broadcast through this session, or update how it is
	/// served. Answer with [`Stream::serving`].
	#[non_exhaustive]
	Serve {
		/// Claimant node announcing this path.
		origin: NodeName,
		/// Broadcast path being served.
		path: Path,
		/// Stream identity for this claim.
		identity: Identity,
		/// Route metadata for serving this claim.
		served: Served,
	},
	/// Stop serving it, for the reason `gone` gives.
	#[non_exhaustive]
	Unserve {
		/// Claimant node whose claim stopped.
		origin: NodeName,
		/// Broadcast path being unserved.
		path: Path,
		/// Stream identity for this claim.
		identity: Identity,
		/// Reason the claim stopped being served.
		gone: Gone,
	},
}

/// Why a session stops serving a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
	/// Another session serves it now.
	Moved,
	/// The node let go of it here: every copy the origin holds goes, offline.
	Lost,
	/// Its publisher withdrew it, as far as this node knows: every copy the origin holds
	/// ends.
	Ended,
	/// Its publisher withdrew this copy, and the reader shows the claim again at once:
	/// this copy alone ends, and the copies still serving it stay.
	Withdrawn,
}

/// A served claim's place in the origin, which outlives the session that served it until
/// another session serves the claim or the reader lets it go.
pub trait Orphan: Send {
	/// Let go of it, for the reason `gone` gives.
	fn release(self: Box<Self>, gone: Gone);
}

/// Where a request a peer sent goes; see [`Node::poll_forward`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
	/// The origin serves it itself.
	Here,
	/// Along the claim the origin serves for `node`.
	#[non_exhaustive]
	Route {
		/// Forwarding node to route toward.
		node: NodeName,
	},
}

#[cfg(feature = "_kixel")]
pub use toward::{Leg, Toward};
#[cfg(not(feature = "_kixel"))]
pub(crate) use toward::{Leg, Toward};

/// What [`Node::poll_route`] answers, which only the `_kixel` feature exposes.
mod toward {
	use super::{Identity, NodeName};

	/// Where a request naming a path goes.
	#[derive(Clone, Debug, PartialEq, Eq)]
	#[non_exhaustive]
	pub struct Toward {
		/// The Identity of the claim it follows.
		pub identity: Identity,
		/// How it leaves this node.
		pub leg: Leg,
	}

	impl Toward {
		pub(super) fn new(identity: Identity, leg: Leg) -> Self {
			Self { identity, leg }
		}
	}

	/// How a request leaves this node.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	pub enum Leg {
		/// It is for this very node.
		Here,
		/// To the end of the session `tag` names, whose own claim it is.
		End {
			/// The session it leaves on.
			tag: u64,
		},
		/// Through the session `tag` names, on to `node`.
		Onward {
			/// The session it leaves on.
			tag: u64,
			/// The forwarding node whose claim it follows.
			node: NodeName,
		},
	}
}

/// Whether a session serves a claim it was handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirm {
	Waiting,
	Serving,
	/// It may not carry the claim.
	Refused,
}

/// Whether a slot is still wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stay {
	Wanted,
	/// Unwanted, and kept until a wanted one serves the claim. `ended` once its publisher
	/// withdrew it, which outlasts the wait.
	Leaving {
		ended: bool,
	},
}

/// One claim served through one session.
struct Slot {
	served: Served,
	confirm: Confirm,
	stay: Stay,
	/// What its session left behind when it closed.
	orphan: Option<Box<dyn Orphan>>,
}

/// A slot's claimant and session.
type SlotKey = (NodeName, Key);

/// A stats notification queued under the node lock and delivered once it drops.
enum Report {
	RefuseLooped(Arc<dyn super::Stats>, u64),
	RouteChanged(Arc<dyn super::Stats>, u64),
}

struct State {
	router: Router<Key, Identity, Attr>,
	clock: Deadlines,
	next_key: Key,
	/// The next [`Served::lifecycle`].
	next_lifecycle: u64,
	/// The last [`Served::turn`].
	last_turn: u64,
	queues: HashMap<Key, kio::Shared<Outbox>>,
	/// How many times the router's output went to the queues, so each tells one flush from
	/// the next.
	flushes: u64,
	/// Independent watches have distinct keys but share one session for split horizon.
	tags: HashMap<u64, BTreeSet<Key>>,
	/// The mounts of each session's own key.
	mounts: HashMap<Key, BTreeSet<Key>>,
	/// How the origin serves each broadcast the reader shows.
	lanes: BTreeMap<Broadcast, BTreeMap<SlotKey, Slot>>,
	/// The broadcasts each session has a slot for.
	serving: HashMap<Key, BTreeSet<Broadcast>>,
	/// Orphans to release once the lock is.
	released: Vec<(Box<dyn Orphan>, Gone)>,
	/// Stats callbacks to invoke once the lock is released.
	reports: Vec<Report>,
	/// Stats observers a session let go of, dropped once the lock is: an observer's
	/// destructor may query this node.
	unhooked: Vec<Arc<dyn super::Stats>>,
	/// How each of the origin's own claims is filed.
	own: BTreeMap<Broadcast, Filing>,
	/// Where each session counts what its peer causes.
	stats: HashMap<Key, Arc<dyn super::Stats>>,
	/// What the router changed since the last flush, each changed route with the session
	/// whose input first changed it.
	rerouted: BTreeMap<NodeName, Option<Key>>,
	redrawn: BTreeSet<Broadcast>,
	/// The prefixes each session's peer synced since the last flush, which has yet to serve the
	/// claims sent ahead of them.
	synced: HashMap<Key, BTreeSet<Path>>,
	/// Told of what joins `redrawn` ([`Node::watch`]).
	watch: Option<Watch>,
}

/// Hears of the broadcasts whose claims may have changed.
type Watch = Box<dyn Fn(&BTreeSet<Broadcast>) + Send>;

/// The node every lite-07 session of one origin shares.
#[derive(Clone)]
pub struct Node {
	state: Arc<Mutex<State>>,
	/// When the router's next timer fires, for the task that fires it.
	timer: kio::Shared<Option<Instant>>,
	/// Counts the times what the origin serves changed, for requests waiting on it.
	moved: kio::Shared<u64>,
}

impl std::fmt::Debug for Node {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Node").finish_non_exhaustive()
	}
}

/// The node's state, locked. A stream's wakes wait until the lock is released: a waker
/// may poll the stream's session inline, and the session calls back into the node.
struct Locked<'a> {
	state: Option<MutexGuard<'a, State>>,
	node: &'a Node,
	_hold: kio::Hold,
}

impl std::ops::Deref for Locked<'_> {
	type Target = State;

	fn deref(&self) -> &State {
		self.state.as_ref().expect("locked")
	}
}

impl std::ops::DerefMut for Locked<'_> {
	fn deref_mut(&mut self) -> &mut State {
		self.state.as_mut().expect("locked")
	}
}

impl Drop for Locked<'_> {
	fn drop(&mut self) {
		let mut state = self.state.take().expect("locked");
		// Whatever changed, the timer task waits for the router's next deadline. Published
		// under the lock, so a deadline read before another thread's change never replaces
		// the one read after it.
		let deadline = state.router.deadline();
		if *self.node.timer.read() != deadline {
			*self.node.timer.lock() = deadline;
		}
		let released = std::mem::take(&mut state.released);
		let reports = std::mem::take(&mut state.reports);
		let unhooked = std::mem::take(&mut state.unhooked);
		drop(state);
		// An orphan's release reaches into the origin, which may be feeding this node.
		for (orphan, gone) in released {
			orphan.release(gone);
		}
		// Observer callbacks may query this node without deadlocking on its lock.
		for report in reports {
			match report {
				Report::RefuseLooped(stats, count) => stats.refuse_looped(count),
				Report::RouteChanged(stats, rewritten) => stats.route_changed(rewritten),
			}
		}
		drop(unhooked);
	}
}

/// Whether a node still exists, without keeping it alive.
#[cfg(any(test, feature = "_test"))]
pub struct WeakNode(std::sync::Weak<Mutex<State>>);

#[cfg(any(test, feature = "_test"))]
impl WeakNode {
	/// Whether the referenced node still has strong handles.
	pub fn alive(&self) -> bool {
		self.0.strong_count() > 0
	}
}

impl Node {
	/// A handle that does not keep this node alive.
	#[cfg(any(test, feature = "_test"))]
	pub fn downgrade(&self) -> WeakNode {
		WeakNode(Arc::downgrade(&self.state))
	}

	/// A node naming itself `me`, dating what it hears by `clock`, that carries claims
	/// between its peers when it `forwards`, as a relay does.
	pub fn new(me: NodeName, forwards: bool, clock: Deadlines) -> Self {
		let mut router = Router::new(me, relay::debounce(relay::HOP));
		if !forwards {
			router.endpoint();
		}
		router.clock(clock.now());
		router.follow();
		for (marked, remote) in [(false, false), (true, false), (false, true), (true, true)] {
			let key = Filing { marked, remote }.key();
			// Free, so a claim costs what the links it crossed do.
			let port = Port {
				min_rtt: Some(0),
				cost: 0,
				priority: i8::MAX,
				upstream: marked,
				local: !remote,
				view_local: false,
				reach: true,
				role: Role::Endpoint,
			};
			router.connect(key, port).expect("a fresh key");
			// The origin answers at once: its table is what it holds.
			router.recv(key, Msg::Edited).expect("the origin was asked");
			router
				.recv(key, Msg::Synced(Path::empty()))
				.expect("the origin was asked");
		}
		router.drain();
		Self {
			state: Arc::new(Mutex::new(State {
				router,
				clock,
				next_key: OWN.end,
				next_lifecycle: 0,
				last_turn: 0,
				queues: HashMap::new(),
				flushes: 0,
				tags: HashMap::new(),
				mounts: HashMap::new(),
				lanes: BTreeMap::new(),
				serving: HashMap::new(),
				released: Vec::new(),
				reports: Vec::new(),
				unhooked: Vec::new(),
				own: BTreeMap::new(),
				stats: HashMap::new(),
				rerouted: BTreeMap::new(),
				redrawn: BTreeSet::new(),
				synced: HashMap::new(),
				watch: None,
			})),
			timer: kio::Shared::new(None),
			moved: kio::Shared::new(0),
		}
	}

	/// A node for the origin whose node is `relay`, that `forwards` as the origin does.
	pub fn origin(relay: Id, forwards: bool, clock: Deadlines) -> Self {
		Self::new(NodeName::new(relay), forwards, clock)
	}

	/// Tell `watch`, in place of any before, of the broadcasts whose claims may have changed or
	/// gone, before a request follows the change. It runs under the node's lock, so it must not
	/// call back into the node.
	pub(crate) fn watch(&self, watch: impl Fn(&BTreeSet<Broadcast>) + Send + 'static) {
		self.lock().watch = Some(Box::new(watch));
	}

	/// Whether `other` is this node, rather than another origin's.
	pub fn same(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.state, &other.state)
	}

	fn lock(&self) -> Locked<'_> {
		let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
		Locked {
			_hold: kio::hold(),
			node: self,
			state: Some(state),
		}
	}

	/// How this node names itself.
	pub fn me(&self) -> NodeName {
		self.lock().router.me()
	}

	/// The origin's own claim of `broadcast` changed, filed as `filing` says; an end
	/// goes wherever the claim is filed.
	pub fn own(&self, filing: Filing, broadcast: Broadcast, change: Change) {
		self.own_batch([(filing, broadcast, change)]);
	}

	/// Apply a batch of the origin's own claim changes under one lock and one flush,
	/// assigning at most one revision and `ANNOUNCE_FLOOR` per changed claimant (or up
	/// to three floors when a single batch moves or replaces claims in both directions
	/// between `me` and `me_marked`, preserving arrival-before-departure).
	pub fn own_batch(&self, changes: impl IntoIterator<Item = (Filing, Broadcast, Change)>) {
		// Consume the caller's iterator before taking the node lock so a lazy iterator
		// that calls back into `Node` cannot self-deadlock.
		let changes: Vec<_> = changes.into_iter().collect();
		if changes.is_empty() {
			return;
		}
		let mut state = self.lock();
		let now = state.clock.now();
		state.router.clock(now);
		let mut before: HashMap<Broadcast, Option<Filing>> = HashMap::new();
		let mut after: BTreeMap<Broadcast, (Filing, Change)> = BTreeMap::new();
		for (filing, broadcast, change) in changes {
			// A lite-06 route whose hop chain already hits `MAX_HOPS` cannot be adopted
			// by the router; treat that single claim as lost so it never rejects valid
			// sibling claims in the same batch.
			let change = match change {
				Change::Live(claim) if claim.chain.len() >= super::MAX_HOPS => Change::Lost,
				change => change,
			};
			before
				.entry(broadcast.clone())
				.or_insert_with(|| state.own.get(&broadcast).copied());
			match &change {
				Change::Live(_) => {
					state.own.insert(broadcast.clone(), filing);
				}
				Change::Ended | Change::Lost => {
					state.own.remove(&broadcast);
				}
			}
			after.insert(broadcast, (filing, change));
		}
		if after.is_empty() {
			return;
		}
		let mut live: [Vec<(Broadcast, Change)>; 4] = Default::default();
		let mut gone: [Vec<(Broadcast, Change)>; 4] = Default::default();
		for (broadcast, (filing, change)) in after {
			let was = before.get(&broadcast).copied().flatten();
			if matches!(change, Change::Live(_)) {
				live[filing.key() as usize].push((broadcast.clone(), change));
				// A claim that moved between the keys leaves the old one after the new one holds it.
				if let Some(was) = was.filter(|was| *was != filing) {
					gone[was.key() as usize].push((broadcast, Change::Lost));
				}
			} else {
				// An end goes to the key that holds the claim.
				let to = was.unwrap_or(filing);
				gone[to.key() as usize].push((broadcast, change));
			}
		}
		let batches = (live.into_iter().enumerate())
			.chain(gone.into_iter().enumerate())
			.filter(|(_, batch)| !batch.is_empty())
			.map(|(key, batch)| (key as Key, batch));
		let _ = state.router.adopt_many(batches);
		state.flush(self);
	}

	/// Register a stream of session `tag`, asking the peer as `port` specifies.
	pub fn connect(&self, tag: u64, port: Port) -> Result<Stream, Error> {
		let mut state = self.lock();
		let key = state.register(port, tag)?;
		state.tags.entry(tag).or_default().insert(key);
		state.mounts.insert(key, BTreeSet::new());
		state.flush(self);
		Ok(Stream {
			node: self.clone(),
			key,
			main: None,
			tag,
			queue: state.queues[&key].clone(),
			clock: None,
		})
	}

	/// Where a request for `broadcast` goes that the peer of the session `tag` names sent
	/// naming `named`, or no node: here, along a claim the origin serves, or `None` when
	/// nothing reaches it or the way would lead back to the peer. Waits while the session
	/// it leaves on has yet to serve the claim, and while the node shows the claim available
	/// but no neighbour's copy holds it yet.
	pub fn poll_forward(
		&self,
		tag: u64,
		named: Option<NodeName>,
		broadcast: &Broadcast,
		waiter: &kio::Waiter,
	) -> Poll<Option<Via>> {
		self.poll_moved(waiter, |state| state.forward(tag, named, broadcast))
	}

	/// Where a request for `path` goes that the session `tag` names sent, or this node
	/// itself: along a claim of the longest prefix covering it, and of those each that ranks as
	/// well as the best, one per Identity and in their order. `node` and `identity` narrow which
	/// claims those are.
	///
	/// Empty when nothing reaches one, even if a shorter prefix is claimed, or the way leads
	/// back to the sender. Waits only while this node knows such a claim to be available and
	/// no way to it yet, as when a route arrives before the claims behind it.
	#[cfg(feature = "_kixel")]
	pub fn poll_route(
		&self,
		tag: Option<u64>,
		path: &Path,
		node: Option<NodeName>,
		identity: Option<&Identity>,
		waiter: &kio::Waiter,
	) -> Poll<Vec<Toward>> {
		self.poll_moved(waiter, |state| state.toward(tag, path, node, identity))
	}

	/// As the public one the `_kixel` feature adds.
	#[cfg(not(feature = "_kixel"))]
	pub(crate) fn poll_route(
		&self,
		tag: Option<u64>,
		path: &Path,
		node: Option<NodeName>,
		identity: Option<&Identity>,
		waiter: &kio::Waiter,
	) -> Poll<Vec<Toward>> {
		self.poll_moved(waiter, |state| state.toward(tag, path, node, identity))
	}

	/// Whether a request for `path` from this node itself has somewhere to go, as
	/// [`Self::poll_route`] resolves it, once that differs from `was`.
	#[cfg(feature = "_kixel")]
	pub fn poll_routable(&self, path: &Path, was: bool, waiter: &kio::Waiter) -> Poll<bool> {
		self.poll_moved(waiter, |state| {
			let routable = !state.toward(None, path, None, None)?.is_empty();
			(routable != was).then_some(routable)
		})
	}

	/// Ask `read` again whenever what reaches a claim changed, until it answers.
	fn poll_moved<T>(&self, waiter: &kio::Waiter, read: impl Fn(&State) -> Option<T>) -> Poll<T> {
		loop {
			let seen = *self.moved.read();
			let mut state = self.lock();
			state.catch_up();
			if let Some(answer) = read(&state) {
				return Poll::Ready(answer);
			}
			drop(state);
			ready!(self.moved.poll(waiter, |moved| match **moved != seen {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}));
		}
	}

	/// Whether the node refuses every request for `broadcast` naming no node: it knows the
	/// claims of its tier, and none of them is available, as when a newer epoch no route
	/// reaches outranks an older one it still holds a way to.
	///
	/// A scoped reader that never saw the newer epoch may also miss its withdrawal.
	/// After a refusal it waits for a change to its covering routes, so it may need a
	/// fresh request once the tier clears.
	pub fn blocks(&self, broadcast: &Broadcast) -> bool {
		let mut state = self.lock();
		state.catch_up();
		state.router.blocks(broadcast)
	}

	/// Whether the known tier has no available way for the session `tag` to request
	/// `broadcast` without naming a node. Unlike [`Self::blocks`], this excludes ways
	/// back through that session or outside its view.
	pub fn blocks_for(&self, tag: u64, broadcast: &Broadcast) -> bool {
		let mut state = self.lock();
		state.catch_up();
		let Some(keys) = state.tags.get(&tag) else {
			return state.router.blocks(broadcast);
		};
		state.router.blocks_for(broadcast, keys)
	}

	/// Where a request for `broadcast` stands that the session `tag` names sent naming no node,
	/// or this node itself ([`Router::standing`]).
	pub fn standing(&self, tag: Option<u64>, broadcast: &Broadcast) -> Standing<Key> {
		let mut state = self.lock();
		state.catch_up();
		let from = tag.and_then(|tag| state.tags.get(&tag)?.first().copied());
		state.router.standing(broadcast, from)
	}

	/// Nobody asks for `broadcast` any more. Who refused it ([`Stream::refuse`]) is forgotten,
	/// unless a claim is filed there: that stays without those ways, or it would be shown and
	/// asked for again at once.
	pub fn pardon(&self, broadcast: &Broadcast) {
		let mut state = self.lock();
		if !state.router.refuses(broadcast) {
			return;
		}
		let now = state.clock.now();
		state.router.clock(now);
		state.router.pardon(broadcast);
		state.note(None);
		state.flush(self);
	}

	/// Let go of everything closed sessions left behind, which nothing serves again once
	/// nothing owns the origin: each claim goes offline, so no reader waits on it.
	pub fn release_orphans(&self) {
		let mut locked = self.lock();
		let state = &mut *locked;
		state.lanes.retain(|_, slots| {
			slots.retain(|_, slot| match slot.orphan.take() {
				Some(orphan) => {
					state.released.push((orphan, Gone::Lost));
					false
				}
				None => true,
			});
			!slots.is_empty()
		});
	}

	/// Fire the router's timers due by the origin's clock.
	pub fn timeout(&self) {
		let mut state = self.lock();
		let now = state.clock.now();
		state.router.clock(now);
		state.router.timeout(now);
		state.flush(self);
	}

	/// When the router's next timer fires, waking `waiter` once that changes from `armed`.
	pub fn poll_deadline(&self, armed: Option<Instant>, waiter: &kio::Waiter) -> Poll<Option<Instant>> {
		let deadline = ready!(self.timer.poll(waiter, |at| match **at != armed {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}));
		Poll::Ready(*deadline)
	}
}

/// One session's key on the node, or a mount's ([`Self::mount`]). Dropping a session's
/// closes it and every mount of it still held. Dropping a mount's while its session stays
/// up retires it quietly.
pub struct Stream {
	node: Node,
	key: Key,
	/// The session's own key, for a mount.
	main: Option<Key>,
	tag: u64,
	queue: kio::Shared<Outbox>,
	/// The clock of the session the stream belongs to. The origin's clock moves only as
	/// its driver polls, so an idle origin reads an old instant: what a session hands the
	/// node is dated by the later of the two.
	clock: Option<Deadlines>,
}

impl std::fmt::Debug for Stream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Stream").field("key", &self.key).finish_non_exhaustive()
	}
}

impl Stream {
	/// The session's key on the node.
	pub fn key(&self) -> Key {
		self.main.unwrap_or(self.key)
	}

	/// Date what the stream hands the node by its session's clock too.
	pub fn with_clock(mut self, clock: Deadlines) -> Self {
		self.clock = Some(clock);
		self
	}

	/// Count the route changes the session's peer causes on `stats`.
	pub fn with_stats(self, stats: Arc<dyn super::Stats>) -> Self {
		let mut state = self.node.lock();
		if let Some(old) = state.stats.insert(self.key, stats) {
			state.unhooked.push(old);
		}
		drop(state);
		self
	}

	/// The next message to send the peer: what changed since it was last sent one, as it
	/// stands now, so a peer that reads slowly is sent less rather than falling further
	/// behind. Takes only the session's own lock, unless the peer has yet to be told more of
	/// what it asked for, which it takes the node's to queue a bounded part of: once everything
	/// queued was sent, or as much as that part, so changes never hold it back.
	pub fn poll_wire(&self, waiter: &kio::Waiter) -> Poll<Msg> {
		let ready = |outbox: &kio::Ref<'_, Outbox>| match outbox.is_empty() && !outbox.filling() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		};
		loop {
			let mut outbox = ready!(self.queue.poll(waiter, ready));
			// Empty once it yields nothing: what was queued said nothing to the peer.
			if !outbox.starved()
				&& let Some(msg) = outbox.pop()
			{
				return Poll::Ready(msg);
			}
			let filling = outbox.filling();
			drop(outbox);
			if filling {
				self.fill();
			}
		}
	}

	/// How many claims broader than a prefix the peer asks for are told it, one counted once for
	/// each such prefix, once that is no longer `seen`. The node holds each until the peer drops
	/// it, however slowly it reads.
	#[cfg(feature = "_wire")]
	pub fn poll_presented(&self, seen: usize, waiter: &kio::Waiter) -> Poll<usize> {
		self.poll_broader(seen, waiter)
	}

	/// [`Self::poll_presented`], for a link.
	pub(crate) fn poll_broader(&self, seen: usize, waiter: &kio::Waiter) -> Poll<usize> {
		let changed = |outbox: &kio::Ref<'_, Outbox>| match outbox.presented == seen {
			true => Poll::Pending,
			false => Poll::Ready(()),
		};
		let outbox = ready!(self.queue.poll(waiter, changed));
		Poll::Ready(outbox.presented)
	}

	/// Queue more of what the peer asked for and has yet to be told: about as much as the
	/// outbox keeps as queued, so no one holds the node's lock for the rest.
	fn fill(&self) {
		let mut state = self.node.lock();
		let state = &mut *state;
		state.catch_up();
		let mut outbox = self.queue.lock();
		let queued = state.router.fill(self.key, outbox.chunk());
		for queued in queued {
			outbox.push(queued, state.flushes);
		}
		outbox.fill(state.router.filling(self.key));
		drop(outbox);
		state.charge();
	}

	/// Leave what an edit asks for to [`Self::fill`], as the peer reads it. Already left there,
	/// it stays as due as it is, whatever the peer sends meanwhile.
	fn filling(&self, state: &State) {
		if state.router.filling(self.key) && !self.queue.read().filling() {
			self.queue.lock().fill(true);
		}
	}

	/// The next message to send the peer already queued, without waiting.
	#[cfg(any(test, feature = "_fuzz", feature = "_test"))]
	pub fn try_wire(&self) -> Option<Msg> {
		loop {
			// Checked under the read lock, which wakes no waiter when nothing is queued.
			let (ready, filling) = {
				let outbox = self.queue.read();
				(!outbox.is_empty() && !outbox.starved(), outbox.filling())
			};
			if ready && let Some(msg) = self.queue.lock().pop() {
				return Some(msg);
			}
			if !filling {
				return None;
			}
			self.fill();
		}
	}

	/// How many routes, claims, and notices the peer has yet to be sent.
	#[cfg(test)]
	fn pending(&self) -> usize {
		self.queue.read().pending()
	}

	/// The next change to what the session serves into the origin.
	pub fn poll_serve(&self, waiter: &kio::Waiter) -> Poll<Output> {
		let ready = |outbox: &kio::Ref<'_, Outbox>| match outbox.serve.is_empty() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		};
		let mut outbox = ready!(self.queue.poll(waiter, ready));
		Poll::Ready(outbox.serve.pop_front().expect("checked above"))
	}

	/// The next change to what the session serves already queued, without waiting.
	#[cfg(any(test, feature = "_fuzz", feature = "_test"))]
	pub fn try_serve(&self) -> Option<Output> {
		// Checked under the read lock, which wakes no waiter when nothing is queued.
		let empty = self.queue.read().serve.is_empty();
		match empty {
			true => None,
			false => self.queue.lock().serve.pop_front(),
		}
	}

	/// A key answering part of what the peer asks for through a mount: the peer's edits
	/// of that part go to it, and it is asked for nothing.
	pub fn mount(&self) -> Result<Stream, Error> {
		let mut state = self.node.lock();
		let main = self.key();
		let port = state.router.port(main).ok_or(Error::UnknownNeighbor)?;
		let port = Port {
			role: Role::Scoped(Vec::new()),
			..port
		};
		let key = state.register(port, self.tag)?;
		state.mounts.entry(main).or_default().insert(key);
		if let Some(stats) = state.stats.get(&main).cloned() {
			state.stats.insert(key, stats);
		}
		Ok(Stream {
			node: self.node.clone(),
			key,
			main: Some(main),
			tag: self.tag,
			queue: state.queues[&key].clone(),
			clock: self.clock.clone(),
		})
	}

	/// The later of the origin's clock and the session's.
	fn now(&self, state: &State) -> Instant {
		let origin = state.clock.now();
		self.clock.as_ref().map_or(origin, |clock| origin.max(clock.now()))
	}

	/// Take in a message the peer sent. An error closes the session. What it changes
	/// reaches the other sessions at the next [`Self::flush`], so a burst of messages
	/// is advertised once.
	pub fn recv(&self, msg: Msg) -> Result<(), Error> {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		let synced = match &msg {
			Msg::Synced(prefix) => Some(prefix.clone()),
			_ => None,
		};
		let result = state.router.take(self.key, msg);
		if result.is_ok()
			&& let Some(prefix) = synced
		{
			state.synced.entry(self.key).or_default().insert(prefix);
		}
		self.filling(&state);
		state.note(Some(self.key));
		result
	}

	/// Edit in place what the peer asks for, as the session reading for it does when what it
	/// may be shown changes: nothing goes to the peer to ask for it, and what the old and new
	/// prefixes both show stays told ([`relay::Router::reshape`]). The queue then holds an
	/// `Edited` where it takes effect, behind everything queued before, what changed, and
	/// `Synced` for each added prefix, ahead of anything a later edit queues; as with a
	/// peer's own edit, a large part of it waits until the peer reads it. What it changes
	/// reaches the other sessions at the next [`Self::flush`].
	pub fn reshape(&self, edit: relay::Edit) -> Result<(), Error> {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		let result = state.router.take_reshape(self.key, edit);
		self.filling(&state);
		state.note(Some(self.key));
		result
	}

	/// Tell the other sessions what the messages taken in changed.
	pub fn flush(&self) {
		self.node.lock().flush(&self.node);
	}

	/// Price the session's link at `cost` before the peer answers anything: see
	/// [`relay::Router::price`].
	pub fn price(&self, cost: Metric) -> Result<(), Error> {
		self.node.lock().router.price(self.key, cost)
	}

	/// Edit what this node asks the peer for, which never forwards for it.
	pub fn ask(&self, edit: relay::Edit) -> Result<(), Error> {
		self.edit_asks(&mut self.node.lock(), edit)
	}

	fn edit_asks(&self, state: &mut State, edit: relay::Edit) -> Result<(), Error> {
		state.router.ask(self.key, edit)?;
		state.note(Some(self.key));
		state.flush(&self.node);
		Ok(())
	}

	/// As [`Self::ask`], unless `check` refuses what this node would then ask for, all under
	/// one lock.
	pub(crate) fn ask_if<E: From<Error>>(
		&self,
		edit: relay::Edit,
		check: impl FnOnce(&BTreeSet<Path>) -> Result<(), E>,
	) -> Result<(), E> {
		let mut state = self.node.lock();
		let mut asking = state.router.asking(self.key);
		edit.remove.iter().for_each(|path| _ = asking.remove(path));
		asking.extend(edit.add.iter().cloned());
		check(&asking)?;
		Ok(self.edit_asks(&mut state, edit)?)
	}

	/// What this node asks the peer for, once the peer answers every edit.
	pub fn asking(&self) -> BTreeSet<Path> {
		self.node.lock().router.asking(self.key)
	}

	/// Whether the two nodes exchange routes, so the peer is asked for the whole tree.
	pub(crate) fn exchanges(&self) -> bool {
		self.node.lock().router.exchanges(self.key)
	}

	/// Whether the peer answered every edit of what this node asks it for.
	pub fn answered(&self) -> bool {
		self.node.lock().router.answered(self.key)
	}

	/// The prefixes this node asks the peer for whose initial set it has yet to send, or to have
	/// served: a prefix leaves only at the [`Self::flush`] that queues its claims for
	/// [`Self::poll_serve`].
	pub(crate) fn unsynced(&self) -> BTreeSet<Path> {
		let state = self.node.lock();
		let mut unsynced = state.router.unsynced(self.key);
		unsynced.extend(state.synced.get(&self.key).into_iter().flatten().cloned());
		unsynced
	}

	/// The peer sent GOAWAY: what it gave over this session ranks below everything else.
	pub fn goaway(&self) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.goaway(self.key);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// This side is leaving the session: every route over it, either way, ranks below
	/// everything else.
	pub fn leave(&self) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.leave(self.key);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// Restate routes and claims that include this link's minimum RTT, in milliseconds.
	pub fn set_min_rtt(&self, min_rtt: Option<u64>) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.set_min_rtt(self.key, min_rtt);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// The peer turned stale, or live again: while stale, what it gave ranks below
	/// everything else.
	pub fn stale(&self, stale: bool) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.stale(self.key, stale);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// The peer said that it has no way for a request for `broadcast`: none that names no node
	/// goes there before `until`, and whoever relies on that way is told.
	pub fn refuse(&self, broadcast: &Broadcast, until: Instant) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.refuse(self.key, broadcast, until);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// The session is leaving: nothing more is queued for the peer.
	pub fn mute(&self) {
		let _state = self.node.lock();
		self.queue.lock().mute();
	}

	/// The peer left: everything it gave goes, and it is sent nothing more.
	pub fn finished(&self) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.close(self.key, self.tag);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// The peer finished its stream while the session stays open: everything it gave goes,
	/// and what it asked for is still answered.
	pub fn retract(&self) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		state.router.retract(self.key);
		state.unserve(self.key);
		state.note(Some(self.key));
		state.flush(&self.node);
	}

	/// Whether this session now serves `origin`'s claim of `broadcast` as it was last
	/// handed it, or may not carry it. Returns whether that newly refuses the claim, for
	/// its stats to count once however often it is handed again.
	pub fn serving(&self, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool {
		let mut state = self.node.lock();
		let key = (origin, self.key);
		let Some(slot) = (state.lanes.get_mut(broadcast)).and_then(|slots| slots.get_mut(&key)) else {
			return false;
		};
		let confirm = match ok {
			true => Confirm::Serving,
			false => Confirm::Refused,
		};
		let refused = confirm == Confirm::Refused && slot.confirm != Confirm::Refused;
		slot.confirm = confirm;
		state.settle(broadcast, false);
		*self.node.moved.lock() += 1;
		refused
	}

	/// Leave what this session serves of `origin`'s claim of `broadcast` behind as it
	/// closes, for the node to release once another session serves it.
	pub fn orphan(&self, origin: NodeName, broadcast: &Broadcast, orphan: Box<dyn Orphan>) {
		let mut state = self.node.lock();
		let key = (origin, self.key);
		match (state.lanes.get_mut(broadcast)).and_then(|slots| slots.get_mut(&key)) {
			Some(slot) => slot.orphan = Some(orphan),
			None => state.released.push((orphan, Gone::Moved)),
		}
	}
}

impl Drop for Stream {
	fn drop(&mut self) {
		let mut state = self.node.lock();
		let now = self.now(&state);
		state.router.clock(now);
		for mount in state.mounts.remove(&self.key).unwrap_or_default() {
			state.close(mount, self.tag);
			state.queues.remove(&mount);
			if let Some(stats) = state.stats.remove(&mount) {
				state.unhooked.push(stats);
			}
		}
		if let Some(main) = self.main
			&& let Some(mounts) = state.mounts.get_mut(&main)
		{
			mounts.remove(&self.key);
		}
		state.close(self.key, self.tag);
		state.queues.remove(&self.key);
		let key = self.key;
		state.note(Some(key));
		state.flush(&self.node);
		if let Some(stats) = state.stats.remove(&key) {
			state.unhooked.push(stats);
		}
	}
}

impl State {
	fn register(&mut self, port: Port, tag: u64) -> Result<Key, Error> {
		let key = self.next_key;
		let now = self.clock.now();
		self.router.clock(now);
		self.router.connect_tagged(key, port, Some(tag))?;
		self.next_key += 1;
		self.queues.insert(key, kio::Shared::default());
		Ok(key)
	}

	/// The session `key` is gone for the router: what it gave goes, and what it served
	/// stays only where it left an orphan.
	fn close(&mut self, key: Key, tag: u64) {
		if let Some(keys) = self.tags.get_mut(&tag) {
			keys.remove(&key);
			if keys.is_empty() {
				self.tags.remove(&tag);
			}
		}
		self.router.disconnect(key);
		if let Some(queue) = self.queues.get(&key) {
			queue.lock().mute();
		}
		self.unserve(key);
	}

	/// The session `key` serves nothing more, but what it left an orphan for stays.
	fn unserve(&mut self, key: Key) {
		if let Some(queue) = self.queues.get(&key) {
			queue.lock().serve.clear();
		}
		for broadcast in self.serving.remove(&key).unwrap_or_default() {
			let Some(slots) = self.lanes.get_mut(&broadcast) else {
				continue;
			};
			let gone: Vec<SlotKey> = (slots.iter())
				.filter(|((_, session), slot)| *session == key && slot.orphan.is_none())
				.map(|(slot, _)| *slot)
				.collect();
			for slot in gone {
				slots.remove(&slot);
			}
			// An orphan serves nothing, and waits for a session that does.
			for ((_, session), slot) in slots.iter_mut() {
				if *session == key {
					slot.served.available = false;
					slot.leave(false);
				}
			}
			if slots.is_empty() {
				self.lanes.remove(&broadcast);
			}
		}
	}

	/// Show what messages taken in since the last flush changed, noted for the next one: until it
	/// brings what the origin serves in line, a request for it waits.
	fn catch_up(&mut self) {
		if self.router.catch_up() {
			self.note(None);
		}
	}

	/// Take what the router changed, crediting each route it changed first here to the
	/// session `cause`, whose input changed it.
	fn note(&mut self, cause: Option<Key>) {
		let mut changes = self.router.changes();
		if changes.looped > 0
			&& let Some(stats) = cause.and_then(|cause| self.stats.get(&cause))
		{
			self.reports.push(Report::RefuseLooped(stats.clone(), changes.looped));
		}
		for origin in changes.routes {
			self.rerouted.entry(origin).or_insert(cause);
		}
		if let Some(watch) = &self.watch
			&& !changes.broadcasts.is_empty()
		{
			watch(&changes.broadcasts);
		}
		self.redrawn.append(&mut changes.broadcasts);
	}

	/// Queue what the router has to say, and bring what the origin serves in line with
	/// what its reader shows.
	fn flush(&mut self, node: &Node) {
		self.flushes += 1;
		for (to, queued) in self.router.queued() {
			if let Some(queue) = self.queues.get(&to) {
				queue.lock().push(queued, self.flushes);
			}
		}
		self.charge();
		let ended: BTreeSet<Broadcast> = (self.router.events().into_iter())
			.filter(|event| event.kind == Kind::End)
			.map(|event| (event.claim, event.id))
			.collect();
		self.note(None);
		let mut dirty = BTreeSet::new();
		for (origin, cause) in std::mem::take(&mut self.rerouted) {
			// Each broadcast is relaned once a flush, so it counts for the first change
			// that brings it in.
			let mut rewritten = 0;
			for broadcast in self.router.claimed(origin) {
				rewritten += u64::from(dirty.insert(broadcast.clone()));
			}
			if let Some(stats) = cause.and_then(|cause| self.stats.get(&cause)) {
				self.reports.push(Report::RouteChanged(stats.clone(), rewritten));
			}
		}
		dirty.append(&mut self.redrawn);
		let moved = !dirty.is_empty();
		// What the reader shows first, so the identity that replaces another at a path is
		// served before the one it replaces goes.
		let shown = |(path, identity): &Broadcast| self.router.shown().contains_key(&(identity.clone(), path.clone()));
		let (staying, going): (Vec<Broadcast>, Vec<Broadcast>) = dirty.into_iter().partition(shown);
		for broadcast in staying.into_iter().chain(going) {
			self.relane(&broadcast, ended.contains(&broadcast));
		}
		self.synced.clear();
		if moved {
			*node.moved.lock() += 1;
		}
	}

	/// Tell each session what it now makes the node hold ([`Stream::poll_broader`]).
	fn charge(&mut self) {
		for (key, presented) in self.router.presented() {
			if let Some(queue) = self.queues.get(&key) {
				queue.lock().presented = presented;
			}
		}
	}

	/// Queue a serving change for the session `key`.
	fn serve(&self, key: Key, output: Output) {
		if let Some(queue) = self.queues.get(&key) {
			queue.lock().serve.push_back(output);
		}
	}

	/// Bring how the origin serves `broadcast` in line with the router.
	fn relane(&mut self, broadcast: &Broadcast, ended: bool) {
		let (path, identity) = broadcast;
		let shown = self.router.shown().contains_key(&(identity.clone(), path.clone()));
		let mut wanted: BTreeMap<SlotKey, Served> = BTreeMap::new();
		// A slot still held keeps its showing; none, and this is a new one.
		let held = (self.lanes.get(broadcast)).and_then(|slots| slots.values().next());
		let lifecycle = match held {
			Some(slot) => slot.served.lifecycle,
			None => {
				self.next_lifecycle += 1;
				self.next_lifecycle
			}
		};
		let turning = self.last_turn + 1;
		if shown {
			for way in self.router.ways(broadcast) {
				let (session, named) = match way.next {
					Next::Via(session) => (session, Some(way.origin)),
					Next::Local(session) => (session, None),
				};
				// The origin's own table already holds its own claims.
				if OWN.contains(&session) {
					continue;
				}
				let was = (self.lanes.get(broadcast)).and_then(|slots| slots.get(&(way.origin, session)));
				let turn = match was {
					// The closest way again after it left takes a new turn: another way was the
					// closest meanwhile.
					Some(slot) if slot.served.primary == way.closest && (!way.closest || slot.stay == Stay::Wanted) => {
						slot.served.turn
					}
					None if !way.closest => 0,
					_ => {
						self.last_turn = turning;
						turning
					}
				};
				let served = Served {
					attr: way.claim.item,
					cost: way.claim.cost,
					priority: way.claim.priority,
					draining: way.claim.draining,
					available: true,
					primary: way.closest,
					turn,
					exported: way.exported,
					chain: way.claim.chain,
					marked: way.claim.marked,
					named,
					lifecycle,
				};
				wanted.insert((way.origin, session), served);
			}
		}
		let mut outputs = Vec::new();
		let slots = self.lanes.entry(broadcast.clone()).or_default();
		if shown && wanted.is_empty() {
			// No route reaches it, and the reader still shows it: what serves it stays,
			// marked so, in case one returns.
			for ((origin, session), slot) in slots.iter_mut() {
				if std::mem::replace(&mut slot.served.available, false) && slot.orphan.is_none() {
					outputs.push((*session, slot.output(*origin, broadcast)));
				}
			}
		} else {
			for slot in slots.values_mut() {
				slot.leave(false);
			}
			for (key, served) in wanted {
				let (origin, session) = key;
				self.serving.entry(session).or_default().insert(broadcast.clone());
				match slots.get_mut(&key) {
					Some(slot) => {
						slot.stay = Stay::Wanted;
						if slot.served != served {
							slot.served = served;
							outputs.push((session, slot.output(origin, broadcast)));
						}
					}
					None => {
						let slot = Slot {
							served,
							confirm: Confirm::Waiting,
							stay: Stay::Wanted,
							orphan: None,
						};
						outputs.push((session, slot.output(origin, broadcast)));
						slots.insert(key, slot);
					}
				}
			}
		}
		for (session, output) in outputs {
			self.serve(session, output);
		}
		self.settle(broadcast, ended);
	}

	/// Release every slot of `broadcast` that is leaving, once a wanted one serves it or
	/// the reader no longer shows it. With `ended`, its publisher withdrew it.
	fn settle(&mut self, broadcast: &Broadcast, ended: bool) {
		let (path, identity) = broadcast;
		let shown = self.router.shown().contains_key(&(identity.clone(), path.clone()));
		let Some(slots) = self.lanes.get_mut(broadcast) else {
			return;
		};
		if slots.is_empty() {
			self.lanes.remove(broadcast);
			return;
		}
		// Ended now, they end however long they wait.
		for slot in slots.values_mut() {
			if slot.stay != Stay::Wanted {
				slot.leave(ended);
			}
		}
		let staying = || slots.values().filter(|slot| slot.stay == Stay::Wanted);
		// Served elsewhere, or by nothing that may carry it.
		let served = staying().any(|slot| slot.confirm == Confirm::Serving)
			|| (staying().next().is_some() && staying().all(|slot| slot.confirm == Confirm::Refused));
		if shown && !served {
			return;
		}
		// Unshown, every slot leaves at once, so each tells its copy all of them go, for why
		// the reader lets go now: the origin then drops them together rather than showing
		// the rest in turn. Shown, the staying slots share the leaving ones' showing, so a
		// leaving slot speaks only for its own copy, ended if it ever was.
		let leaving: Vec<(SlotKey, bool)> = (slots.iter())
			.filter_map(|(key, slot)| match slot.stay {
				Stay::Wanted => None,
				Stay::Leaving { ended } => Some((*key, ended)),
			})
			.collect();
		let mut outputs = Vec::new();
		for (key, withdrawn) in leaving {
			let gone = match (shown, ended, withdrawn) {
				(false, true, _) => Gone::Ended,
				(false, false, _) => Gone::Lost,
				(true, _, true) => Gone::Withdrawn,
				(true, _, false) => Gone::Moved,
			};
			let slot = slots.remove(&key).expect("listed above");
			let (origin, session) = key;
			if let Some(serving) = self.serving.get_mut(&session) {
				serving.remove(broadcast);
				if serving.is_empty() {
					self.serving.remove(&session);
				}
			}
			match slot.orphan {
				Some(orphan) => self.released.push((orphan, gone)),
				None => {
					let (path, identity) = broadcast.clone();
					outputs.push((
						session,
						Output::Unserve {
							origin,
							path,
							identity,
							gone,
						},
					));
				}
			}
		}
		// A session keeps the broadcast listed while another slot of it stays.
		for (_, session) in slots.keys() {
			self.serving.entry(*session).or_default().insert(broadcast.clone());
		}
		if slots.is_empty() {
			self.lanes.remove(broadcast);
		}
		for (session, output) in outputs {
			self.serve(session, output);
		}
	}

	/// Where a request goes ([`Node::poll_forward`]), or `None` to wait.
	fn forward(&self, tag: u64, named: Option<NodeName>, broadcast: &Broadcast) -> Option<Option<Via>> {
		let Some(way) = self.way(self.tags.get(&tag), named, broadcast)? else {
			return Some(None);
		};
		if OWN.contains(&way.session) {
			return Some(Some(Via::Here));
		}
		let Way {
			origin, session, claim, ..
		} = way;
		// The lane of the filing the router followed, not a deeper one of the same claimant
		// that may be unavailable.
		match self.lanes.get(&claim).and_then(|slots| slots.get(&(origin, session))) {
			Some(slot) => match slot.confirm {
				Confirm::Serving if slot.served.available => Some(Some(Via::Route { node: origin })),
				Confirm::Serving | Confirm::Refused => Some(None),
				Confirm::Waiting => None,
			},
			// A peer's `recv` already moved the router onto `session`, while its `flush` has
			// yet to open the slot in `lanes`: wait for that flush (which `poll_receive` and
			// `Stream::drop` always run) rather than answer unroutable for a claim this node
			// already shows live and available.
			None if self.redrawn.contains(&claim) || self.rerouted.contains_key(&origin) => None,
			None => Some(None),
		}
	}

	/// Where a request for a path goes ([`Node::poll_route`]), or `None` to wait.
	fn toward(
		&self,
		tag: Option<u64>,
		path: &Path,
		named: Option<NodeName>,
		identity: Option<&Identity>,
	) -> Option<Vec<Toward>> {
		let keys = tag.and_then(|tag| self.tags.get(&tag));
		let asker = keys.and_then(BTreeSet::first).copied();
		let ways: Vec<(Identity, Option<NodeName>)> = match identity {
			Some(identity) => vec![(identity.clone(), named)],
			None => (self.router.covering(path, named, asker).into_iter())
				.map(|(identity, origin)| (identity, Some(origin)))
				.collect(),
		};
		let mut waits = false;
		let mut best: Option<Rank> = None;
		let mut found = Vec::new();
		for (identity, origin) in ways {
			let broadcast = (path.clone(), identity);
			let Some(way) = self.way(keys, origin, &broadcast) else {
				waits = true;
				continue;
			};
			let Some((way, rank)) = way.and_then(|way| {
				let (rank, ..) = self.router.order_of(way.origin, &way.claim)?;
				Some((way, rank))
			}) else {
				continue;
			};
			let leg = match (OWN.contains(&way.session), self.router.tag(way.session)) {
				(true, _) => Leg::Here,
				(false, Some(tag)) if way.onward => Leg::Onward { tag, node: way.origin },
				(false, Some(tag)) => Leg::End { tag },
				// Every session but the origin's own has one.
				(false, None) => continue,
			};
			if best.is_some_and(|best| rank > best) {
				continue;
			}
			if best.replace(rank) != Some(rank) {
				found.clear();
			}
			let (_, identity) = way.claim;
			found.push(Toward::new(identity, leg));
		}
		(!found.is_empty() || !waits).then_some(found)
	}

	/// The way a request for `broadcast` from one of `keys` takes, or `None` to wait.
	fn way(&self, keys: Option<&BTreeSet<Key>>, named: Option<NodeName>, broadcast: &Broadcast) -> Option<Option<Way>> {
		// A routing session has a single key. Independent watches have
		// no named routes and must never forward back over any sibling.
		let from = keys.and_then(BTreeSet::first).copied();
		let Some(origin) = named else {
			return match self.router.standing(broadcast, from) {
				Standing::Open {
					origin, filing, next, ..
				} => {
					let (Next::Via(session) | Next::Local(session)) = next;
					Some(Some(Way {
						origin,
						session,
						onward: matches!(next, Next::Via(_)),
						claim: (filing, broadcast.1.clone()),
					}))
				}
				Standing::Soon => None,
				Standing::Shut | Standing::Barred => Some(None),
			};
		};
		let Some(next) = self.router.step(origin, broadcast, from) else {
			// Shown available with no way yet: hold the request rather than answer it
			// unroutable, which nothing this node shows would ever make its sender retry.
			return match self.router.awaits(origin, broadcast, from) {
				true => None,
				false => Some(None),
			};
		};
		let (Next::Via(session) | Next::Local(session)) = next;
		if keys.is_some_and(|keys| keys.contains(&session)) {
			return Some(None);
		}
		let Some(filing) = self.router.filed(origin, broadcast, from) else {
			return Some(None);
		};
		let (path, identity) = broadcast;
		// A claim of the broadcast's Identity, filed at a path covering it.
		let claim = |above: Path| (above, identity.clone());
		// A session not filed here yet is told nothing, so any claim may serve it.
		let admits = |claim: &Broadcast| from.is_none_or(|from| self.router.admits(from, origin, claim));
		let admitted = match OWN.contains(&session) {
			true => (ancestors(path).rev()).any(|above| admits(&claim(above))),
			false => admits(&claim(filing.clone())),
		};
		Some(admitted.then(|| Way {
			origin,
			session,
			onward: matches!(next, Next::Via(_)),
			claim: claim(filing),
		}))
	}
}

/// The way a request leaves by.
struct Way {
	/// The node whose claim it follows.
	origin: NodeName,
	session: Key,
	/// The session leads on to `origin`, rather than to whom this node took the claim from.
	onward: bool,
	/// The claim, where it is filed.
	claim: Broadcast,
}

impl Slot {
	/// Unwanted from here, keeping that its publisher withdrew it, or marking it so.
	fn leave(&mut self, ended: bool) {
		let was = matches!(self.stay, Stay::Leaving { ended: true });
		self.stay = Stay::Leaving { ended: was || ended };
	}

	fn output(&self, origin: NodeName, (path, identity): &Broadcast) -> Output {
		Output::Serve {
			origin,
			path: path.clone(),
			identity: identity.clone(),
			served: self.served.clone(),
		}
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parity;
