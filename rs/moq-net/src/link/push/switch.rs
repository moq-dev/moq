//! Where pushed tracks go: the prefixes listened at here, and the links that lead elsewhere.

use std::{
	collections::{BTreeMap, HashMap, btree_map, hash_map},
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Poll, ready},
};

use kixel_net::{
	link::{self, Service, Work, Working},
	route::{
		Node,
		node::{Attr, Change, Filing, Leg, Toward},
	},
	stream::Role,
};

use super::{
	Error, Offer, RefuseCode,
	driver::{self, Driver, Edge, Limits, Linked},
	handoff::{Call, End, Handoff, Incoming, Publish, Side},
};
use crate::{
	Identity, NodeId, Path, SessionError, cache,
	clock::{Deadlines, Instant},
	route::NodeName,
	track, transport,
};

/// What an end listens at.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Claim {
	/// Every path from here down.
	pub prefix: Path,
	/// Tells this end from others that listen at the same prefix.
	pub identity: Identity,
}

impl Claim {
	/// Listen at `prefix`, under a fresh Identity.
	pub fn new(prefix: Path) -> Self {
		Self {
			prefix,
			identity: Identity::random(),
		}
	}

	/// Listen under `identity`.
	pub fn with_identity(mut self, identity: Identity) -> Self {
		self.identity = identity;
		self
	}
}

/// The most tracks a [`Listener`] holds that nobody took, far past what an end that listens falls
/// behind by. A publisher that hangs up may try again at once, so [`Limits::publishes`] does not
/// bound them.
const BACKLOG: usize = 1024;

/// A prefix listened at here. Dropping it withdraws the claim, and refuses the tracks nobody took.
///
/// It holds 1,024 that wait to be taken, and refuses the rest for want of
/// [room](RefuseCode::NO_CAPACITY).
pub struct Listener {
	switch: Switch,
	claim: Claim,
	queue: kio::Queue<Incoming>,
}

impl std::fmt::Debug for Listener {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Listener")
			.field("claim", &self.claim)
			.finish_non_exhaustive()
	}
}

impl Listener {
	/// What it listens at.
	pub fn claim(&self) -> &Claim {
		&self.claim
	}

	/// The next track pushed to the prefix, past those whose publisher already hung up.
	#[kio::wrapper]
	pub fn poll_accept(&self, waiter: &kio::Waiter) -> Poll<Incoming> {
		loop {
			match ready!(self.queue.poll_pop(waiter)) {
				Ok(incoming) if incoming.is_closed() => {}
				Ok(incoming) => return Poll::Ready(incoming),
				// It closes only as this drops.
				Err(_) => return Poll::Pending,
			}
		}
	}
}

impl Drop for Listener {
	fn drop(&mut self) {
		let Claim { prefix, identity } = &self.claim;
		let broadcast = (prefix.clone(), identity.clone());
		self.switch.node.own(Filing::default(), broadcast, Change::Ended);
		let mut table = self.switch.table();
		if let Some(claims) = table.own.get_mut(prefix) {
			claims.remove(identity);
			if claims.is_empty() {
				table.own.remove(prefix);
			}
		}
		drop(table);
		self.queue.close();
		while let Ok(Some(_)) = self.queue.try_pop() {}
	}
}

/// The way onto one link.
#[derive(Clone)]
pub(super) struct Exit {
	/// Each counted among what the link has under way, from the moment it is handed over.
	pub calls: kio::Queue<(Call, Working)>,
	/// Where the peer's paths start.
	pub root: Path,
	/// Who says who publishes.
	pub role: Role,
	pub work: Work,
}

impl Exit {
	/// Whether what is published here may leave through it as `offer` says.
	fn check(&self, offer: &Offer) -> Result<(), Error> {
		match matches!(self.role, Role::Client) && !offer.metadata.is_empty() {
			true => Err(Error::Invalid("metadata from a client, which the relay says for it")),
			false => Ok(()),
		}
	}
}

#[derive(Default)]
struct Table {
	/// By the tag each link has on the node.
	links: HashMap<u64, Exit>,
	own: BTreeMap<Path, BTreeMap<Identity, kio::Queue<Incoming>>>,
}

/// Connects the tracks pushed through one end or relay: what it listens at, and the links that
/// lead elsewhere.
///
/// Clones share it.
#[derive(Clone)]
pub struct Switch {
	node: Node,
	/// Whether it passes tracks on from one link to another.
	forwards: bool,
	/// What every track passing through is held in, until it is sent or stale.
	pool: cache::Pool,
	table: Arc<Mutex<Table>>,
}

impl std::fmt::Debug for Switch {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Switch").finish_non_exhaustive()
	}
}

impl Switch {
	/// Bytes a switch without a [pool](Self::with_pool) of its own keeps of superseded groups on
	/// their way.
	const CAPACITY: u64 = 64 << 20;

	/// A switch that passes tracks between its links as `node`, or `None` for one that only
	/// publishes and listens. [`Timers`] keeps its routes current.
	pub fn new(node: Option<NodeId>, now: Instant) -> (Self, Timers) {
		let config = cache::Config::default()
			.with_capacity(Self::CAPACITY)
			.with_expiry(cache::DEFAULT_EXPIRY);
		Self::with_pool(node, cache::Pool::new(config), now)
	}

	/// As [`Self::new`], holding what is on its way in `pool`, beside whatever else it holds.
	pub fn with_pool(node: Option<NodeId>, pool: cache::Pool, now: Instant) -> (Self, Timers) {
		let clock = Deadlines::new(now);
		let name = NodeName::new(node.unwrap_or_else(NodeId::random));
		let forwards = node.is_some();
		let node = Node::new(name, forwards, clock.clone());
		let timers = Timers {
			node: node.clone(),
			clock,
			pool: pool.clone(),
			armed: None,
		};
		let switch = Self {
			node,
			forwards,
			pool,
			table: Arc::default(),
		};
		(switch, timers)
	}

	/// The router that every link must run [`Service::MoqPush`] over.
	pub fn node(&self) -> &Node {
		&self.node
	}

	/// What holds the tracks on their way, whose groups the [`Timers`] give up on time.
	///
	/// Make the broadcast of a track [published](Self::publish) here with it, or with another pool
	/// something [polls](cache::Pool::poll). A group in one nothing does may wait past its max delay.
	pub fn pool(&self) -> &cache::Pool {
		&self.pool
	}

	fn table(&self) -> MutexGuard<'_, Table> {
		self.table.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Run the service on `link`, which must do so over [`Self::node`]. `role` decides who says who
	/// [publishes](Offer::metadata) what crosses it. The link of a [client](Role::Client) carries
	/// only what this end publishes or listens for itself.
	///
	/// Neither half keeps the link open. The [`Port`] publishes through it, and the [`Driver`] has
	/// to be polled beside the link's own.
	pub fn attach<S: transport::poll::Boxable>(
		&self,
		link: &link::Link<S>,
		role: Role,
		limits: Limits,
	) -> Result<(Port, Driver), Error> {
		let link = link.downgrade();
		let service = link.service(Service::MoqPush).ok_or(link::Error::NotSupported)?;
		if !service.node().same(&self.node) {
			return Err(Error::Invalid("a link that does not run this switch's pushes"));
		}
		let exit = Exit {
			// One that waits past this would be refused by the driver anyway.
			calls: kio::Queue::bounded(limits.publishes.max(1)),
			root: service.root().clone(),
			role,
			work: link.work().clone(),
		};
		match self.table().links.entry(service.tag()) {
			hash_map::Entry::Occupied(_) => return Err(Error::Invalid("a link attached twice")),
			hash_map::Entry::Vacant(entry) => _ = entry.insert(exit.clone()),
		}
		let transport = crate::driver::Transport::new(service.transport()).with_work(link.work().clone());
		let edge: Arc<dyn Edge> = Arc::new(Linked { link, service });
		let port = Port {
			exit: exit.clone(),
			edge: edge.clone(),
		};
		Ok((port, driver::start(self.clone(), edge, transport, exit, limits)))
	}

	/// The link is over.
	pub(super) fn detach(&self, tag: u64) {
		self.table().links.remove(&tag);
	}

	/// Take the tracks pushed at or below `claim`'s prefix, and tell every link that may know.
	pub fn listen(&self, claim: Claim) -> Result<Listener, Error> {
		let queue = kio::Queue::bounded(BACKLOG);
		let Claim { prefix, identity } = claim.clone();
		match self
			.table()
			.own
			.entry(prefix.clone())
			.or_default()
			.entry(identity.clone())
		{
			btree_map::Entry::Occupied(_) => {
				return Err(Error::Invalid("a prefix already listened at under that Identity"));
			}
			btree_map::Entry::Vacant(entry) => _ = entry.insert(queue.clone()),
		}
		let live = Change::Live(kixel_net::route::node::Claim {
			min_rtt: Some(0),
			hops: Some(0),
			item: Attr::new(0),
			cost: 0,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			chain: Vec::new(),
			marked: false,
		});
		self.node.own(Filing::default(), (prefix, identity), live);
		Ok(Listener {
			switch: self.clone(),
			claim,
			queue,
		})
	}

	/// Whether someone reachable listens at `path`, so [publishing](Self::publish) there has
	/// somewhere to go, once that differs from `was`. Start from `false`.
	///
	/// One that stops listening keeps the tracks it took: only [`Publish::poll_closed`] says those
	/// are over.
	#[kio::wrapper]
	pub fn poll_listening(&self, path: &Path, was: bool, waiter: &kio::Waiter) -> Poll<bool> {
		self.node.poll_routable(path, was, waiter)
	}

	/// Push `track` as `offer` says, to whoever listens for it by what this switch knows.
	///
	/// Ready once the way is known, at once unless the claims behind a route are still arriving,
	/// and [refused](RefuseCode::UNROUTABLE) when nobody listens yet. The track's own name says
	/// nothing: the listener goes by the offer's.
	#[kio::wrapper]
	pub fn poll_publish(
		&self,
		offer: &Offer,
		track: &track::Producer,
		waiter: &kio::Waiter,
	) -> Poll<Result<Publish, Error>> {
		check(track)?;
		let toward = ready!(self.poll_toward(None, offer, waiter));
		let mut offer = offer.clone();
		let Some(way) = toward.and_then(|toward| self.way(None, &mut offer, toward)) else {
			return Poll::Ready(Err(Error::Refused(RefuseCode::UNROUTABLE)));
		};
		if let Way::Link(exit) = &way {
			exit.check(&offer)?;
		}
		let handoff = way.hand(offer, track);
		Poll::Ready(Ok(Publish::new(handoff)))
	}

	/// Where `offer` goes, that the link of `tag` sent or this end did, pinning it to the claim it
	/// follows so every hop after agrees. `None` when nothing reaches one.
	pub(super) fn poll_route(&self, tag: Option<u64>, offer: &mut Offer, waiter: &kio::Waiter) -> Poll<Option<Way>> {
		let toward = ready!(self.poll_toward(tag, offer, waiter));
		Poll::Ready(toward.and_then(|toward| self.way(tag, offer, toward)))
	}

	/// The claim `offer` goes to, that the link of `tag` sent or this end did.
	fn poll_toward(&self, tag: Option<u64>, offer: &Offer, waiter: &kio::Waiter) -> Poll<Option<Toward>> {
		let ends = self
			.node
			.poll_route(tag, &offer.path, offer.node, offer.listener.as_ref(), waiter);
		// All tie, and the first is always the same, so a path keeps its listener.
		ends.map(|ends| ends.into_iter().next())
	}

	/// The way there, pinning `offer` to it.
	fn way(&self, tag: Option<u64>, offer: &mut Offer, toward: Toward) -> Option<Way> {
		let table = self.table();
		let way = match toward.leg {
			Leg::Here => {
				let prefixes = (0..=offer.path.parts().count())
					.rev()
					.filter_map(|depth| offer.path.head(depth));
				(prefixes.into_iter()).find_map(|prefix| {
					let queue = table.own.get(&prefix)?.get(&toward.identity)?.clone();
					Some(Way::Here(queue, prefix))
				})
			}
			// An end passes on only what it publishes itself.
			Leg::End { .. } | Leg::Onward { .. } if tag.is_some() && !self.forwards => None,
			Leg::End { tag: to } | Leg::Onward { tag: to, .. } => (table.links.get(&to))
				// Sent on as a client, it would pass for this end's own.
				.filter(|exit| tag.is_none() || !matches!(exit.role, Role::Client))
				.cloned()
				.map(Way::Link),
		};
		offer.listener = Some(toward.identity);
		offer.node = match toward.leg {
			Leg::Onward { node, .. } => Some(node),
			Leg::Here | Leg::End { .. } => None,
		};
		way
	}
}

/// Whether a push can carry `track`.
fn check(track: &track::Producer) -> Result<(), Error> {
	match track.info().compressed() {
		true => Err(Error::Invalid("a compressed track, which PUBLISH cannot say")),
		false => Ok(()),
	}
}

/// Where a track goes from here.
pub(super) enum Way {
	Link(Exit),
	/// The prefix that covers it, listened at here.
	Here(kio::Queue<Incoming>, Path),
}

impl Way {
	/// Hand `track` over, returning what its two sides share.
	pub fn hand(self, offer: Offer, track: &track::Producer) -> Handoff {
		let handoff = Handoff::new();
		let call = |unsaid| Call {
			offer: Arc::new(offer),
			info: track.info().clone(),
			track: track.consume(),
			side: Side::new(handoff.clone(), unsaid),
		};
		// A queue closed since drops what it is handed, which answers.
		match self {
			Self::Link(exit) => {
				let call = call(End::Cut(SessionError::Cancel.into()));
				// scan:allow(error-branch, api): kio's `PushError::Full` hands back the refused item
				if let Err(kio::PushError::Full((call, _))) = exit.calls.try_push((call, exit.work.start())) {
					call.side.handoff.end(End::Refused(RefuseCode::NO_CAPACITY));
				}
			}
			Self::Here(queue, prefix) => {
				let incoming = Incoming::new(prefix, call(End::Refused(RefuseCode::REFUSED)));
				// scan:allow(error-branch, api): kio's `PushError::Full` hands back the refused item
				if let Err(kio::PushError::Full(incoming)) = queue.try_push(incoming) {
					incoming.refuse(RefuseCode::NO_CAPACITY);
				}
			}
		}
		handoff
	}
}

/// Publishes straight through one link, whatever is claimed there. Clones share the link.
#[derive(Clone)]
pub struct Port {
	exit: Exit,
	edge: Arc<dyn Edge>,
}

impl std::fmt::Debug for Port {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Port").finish_non_exhaustive()
	}
}

impl Port {
	/// Push `track` through the link, whose peer finds the way on.
	///
	/// It waits for no claim. The path starts where the peer's do, and the track is refused as
	/// [unroutable](RefuseCode::UNROUTABLE) unless this end grants the peer to listen there.
	pub fn publish(&self, mut offer: Offer, track: &track::Producer) -> Result<Publish, Error> {
		check(track)?;
		self.exit.check(&offer)?;
		offer.path =
			(self.exit.root.join(&offer.path)).map_err(|_| Error::Invalid("a path too long below the root"))?;
		Ok(Publish::new(Way::Link(self.exit.clone()).hand(offer, track)))
	}

	/// Ready once the peer sent every claim it held as the link started, so a link this one
	/// replaces is no longer the only way to any, or once it sends no more.
	#[kio::wrapper]
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.edge.poll_synced(waiter)
	}

	/// Ready while nothing is under way over the link, in this service or another, so closing it
	/// cuts nothing.
	#[kio::wrapper]
	pub fn poll_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.exit.work.poll_idle(waiter)
	}
}

/// Fires a [`Switch`]'s timers, by which a claim nothing reaches is let go and a group past its
/// time given up.
///
/// Poll it when woken, and at the instant it last returned.
#[must_use = "routes go stale unless their timers are polled"]
pub struct Timers {
	node: Node,
	clock: Deadlines,
	pool: cache::Pool,
	armed: Option<Instant>,
}

impl std::fmt::Debug for Timers {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Timers")
			.field("armed", &self.armed)
			.finish_non_exhaustive()
	}
}

impl Timers {
	/// Fire what is due at `now`, and return when to poll next.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Option<Instant> {
		self.clock.advance(now);
		if self.armed.is_some_and(|at| at <= now) {
			self.node.timeout();
		}
		while let Poll::Ready(at) = self.node.poll_deadline(self.armed, waiter) {
			self.armed = at;
		}
		let gc = self.pool.poll(now, waiter);
		self.armed.into_iter().chain(self.clock.park(waiter)).chain(gc).min()
	}

	/// Fire them on the runtime's clock, for as long as this is polled.
	pub async fn run(mut self) -> std::convert::Infallible {
		kio::clock::drive(move |now, waiter| Ok::<_, std::convert::Infallible>(self.poll(now, waiter))).await
	}
}
