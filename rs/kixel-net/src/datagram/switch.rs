//! Where flows go: the prefixes accepted here, and the links that lead elsewhere.

use std::{
	collections::{BTreeMap, HashMap, btree_map, hash_map},
	sync::{Arc, Mutex, MutexGuard},
	task::{Poll, ready},
};

use rand::RngExt as _;

use super::{
	Config, Driver, Limits, driver,
	flow::{Flow, pair},
};
use crate::{
	Identity, NodeId, Path,
	clock::{Deadlines, Instant},
	link::{Attached, ResetCode, Service, Work},
	route::{
		Node, NodeName,
		node::{Attr, Change, Filing, Leg, Toward},
	},
	stream::{
		Awaited, BACKLOG, Claim, Dial, Error, Judge, Load, Loads, Metadata, RefuseCode, Role, Timers, Verdict, answer,
	},
	transport::poll::Session,
	wire::MAX_DATAGRAM,
};

/// A flow on its way. Dropping it before it is ready hangs up.
#[must_use = "dropping it hangs up"]
pub struct Dialing {
	awaited: Awaited,
	/// Until it is handed out.
	flow: Option<Flow>,
}

impl std::fmt::Debug for Dialing {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Dialing").finish_non_exhaustive()
	}
}

impl Dialing {
	/// The flow, once the acceptor takes it. Ready once.
	#[kio::wrapper]
	pub fn poll_accepted(&mut self, waiter: &kio::Waiter) -> Poll<Result<Flow, Error>> {
		Poll::Ready(match ready!(self.awaited.poll(waiter)) {
			Verdict::Accepted => self.flow.take().ok_or(Error::Closed),
			Verdict::Refused(code) => Err(Error::Refused(code)),
			Verdict::Lost(code) => Err(Error::Reset(code)),
		})
	}
}

/// The dialing side of a [`Call`].
pub(super) struct Placed {
	pub flow: Flow,
	pub awaited: Awaited,
}

impl From<Placed> for Dialing {
	fn from(Placed { flow, awaited }: Placed) -> Self {
		Self {
			awaited,
			flow: Some(flow),
		}
	}
}

/// A dial as one hop hands it to the next.
pub(super) struct Call {
	pub dial: Dial,
	/// It was dialed here, rather than through a link.
	pub own: bool,
	/// Ahead of the flow, so it is told of before that ends.
	pub judge: Judge,
	pub flow: Flow,
}

/// A flow someone dialed to a prefix accepted here. Dropping it refuses the flow.
pub struct Incoming {
	path: Path,
	prefix: Path,
	protocol: String,
	metadata: Metadata,
	judge: Judge,
	flow: Flow,
}

impl std::fmt::Debug for Incoming {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Incoming")
			.field("path", &self.path)
			.field("prefix", &self.prefix)
			.field("protocol", &self.protocol)
			.field("metadata", &self.metadata)
			.finish_non_exhaustive()
	}
}

impl Incoming {
	/// The whole path dialed.
	pub fn path(&self) -> &Path {
		&self.path
	}

	/// The accepted prefix that covers it.
	pub fn prefix(&self) -> &Path {
		&self.prefix
	}

	/// What the datagrams carry, such as `udp` or `ip`. Empty when the dialer did not say.
	pub fn protocol(&self) -> &str {
		&self.protocol
	}

	/// What the relays say of who dialed. Empty when none said.
	pub fn metadata(&self) -> &Metadata {
		&self.metadata
	}

	/// Take the flow.
	pub fn accept(self) -> Flow {
		let Self { mut judge, flow, .. } = self;
		judge.settle(Verdict::Accepted);
		flow
	}

	/// Turn the flow away.
	pub fn refuse(mut self, code: RefuseCode) {
		self.judge.settle(Verdict::Refused(code));
	}
}

/// A prefix accepted here. Dropping it withdraws the claim, and refuses the flows nobody took.
///
/// It holds 1,024 that wait to be taken, and refuses the rest for want of
/// [room](RefuseCode::NO_CAPACITY).
pub struct Acceptor {
	switch: Switch,
	claim: Claim,
	queue: kio::Queue<Incoming>,
}

impl std::fmt::Debug for Acceptor {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Acceptor")
			.field("claim", &self.claim)
			.finish_non_exhaustive()
	}
}

impl Acceptor {
	/// What it accepts.
	pub fn claim(&self) -> &Claim {
		&self.claim
	}

	/// The next flow dialed to the prefix.
	#[kio::wrapper]
	pub fn poll_accept(&self, waiter: &kio::Waiter) -> Poll<Incoming> {
		match ready!(self.queue.poll_pop(waiter)) {
			Ok(incoming) => Poll::Ready(incoming),
			// It closes only as this drops.
			Err(_) => Poll::Pending,
		}
	}
}

impl Drop for Acceptor {
	fn drop(&mut self) {
		let Claim { prefix, identity, .. } = &self.claim;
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
	pub calls: kio::Queue<Call>,
	/// Where the peer's paths start.
	pub root: Path,
	/// Bytes one flow holds each way.
	pub buffer: usize,
	/// Counts the flows over the link now, either way, from the moment one is handed to it.
	pub work: Work,
}

#[derive(Default)]
struct Table {
	/// By the tag each link has on the node.
	links: HashMap<u64, Exit>,
	own: BTreeMap<Path, BTreeMap<Identity, kio::Queue<Incoming>>>,
}

/// Connects the flows of one end or relay: what it accepts, and the links that lead elsewhere.
///
/// Clones share it.
#[derive(Clone)]
pub struct Switch {
	node: Node,
	table: Arc<Mutex<Table>>,
	loads: Loads,
}

impl std::fmt::Debug for Switch {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Switch").finish_non_exhaustive()
	}
}

impl Switch {
	#[cfg(test)]
	pub(super) fn loads(&self) -> &Loads {
		&self.loads
	}

	/// A switch that carries flows between its links as `node`, or `None` for one that only dials
	/// and accepts. [`Timers`] keeps its routes current.
	pub fn new(node: Option<NodeId>, now: Instant) -> (Self, Timers) {
		let clock = Deadlines::new(now);
		let name = NodeName::new(node.unwrap_or_else(NodeId::random));
		let node = Node::new(name, node.is_some(), clock.clone());
		let timers = Timers::new(&node, &clock);
		let table = Arc::default();
		// A simulated run replays it.
		let loads = Loads::new(kio::clock::rng().random());
		node.watch({
			let loads = loads.clone();
			move |changed| loads.change(changed.iter().map(|(_, identity)| identity))
		});
		(Self { node, table, loads }, timers)
	}

	/// The router that every link must run [`Service::Datagram`] over.
	pub fn node(&self) -> &Node {
		&self.node
	}

	fn table(&self) -> MutexGuard<'_, Table> {
		self.table.lock().unwrap_or_else(|poison| poison.into_inner())
	}

	/// Run the service on `link`, which must do so over [`Self::node`].
	///
	/// Neither half keeps the link open. The [`Port`] dials through it, and the [`Driver`] has to
	/// be polled beside the link's own.
	pub fn attach<S: Session>(&self, link: &Attached<S>, config: Config) -> Result<(Port, Driver<S>), Error> {
		if link.service() != Service::Datagram || !link.node().same(&self.node) {
			return Err(Error::Invalid("a link that does not run this switch's flows"));
		}
		let exit = Exit {
			calls: kio::Queue::new(),
			root: link.root().clone(),
			buffer: config.limits.buffer,
			work: link.work(),
		};
		match self.table().links.entry(link.tag()) {
			hash_map::Entry::Occupied(_) => return Err(Error::Invalid("a link attached twice")),
			hash_map::Entry::Vacant(entry) => _ = entry.insert(exit.clone()),
		}
		let port = Port {
			exit: exit.clone(),
			client: matches!(config.role, Role::Client),
		};
		Ok((port, driver::start(self.clone(), link.weak(), exit, config)))
	}

	/// The link is over.
	pub(super) fn detach(&self, tag: u64) {
		self.table().links.remove(&tag);
	}

	/// Accept the flows dialed at or below `claim`'s prefix, and tell every link that may know.
	pub fn accept(&self, claim: Claim) -> Result<Acceptor, Error> {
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
				return Err(Error::Invalid("a prefix already accepted under that Identity"));
			}
			btree_map::Entry::Vacant(entry) => _ = entry.insert(queue.clone()),
		}
		let live = Change::Live(crate::route::node::Claim {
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
		Ok(Acceptor {
			switch: self.clone(),
			claim,
			queue,
		})
	}

	/// Dial by what this switch knows is claimed, on whichever link or [`Acceptor`] that leads to.
	///
	/// Ready once the way is known, at once unless the claims behind a route are still arriving.
	/// A client dials its [`Port`] instead, which waits to hear of no claim.
	#[kio::wrapper]
	pub fn poll_dial(&self, dial: &Dial, waiter: &kio::Waiter) -> Poll<Result<Dialing, Error>> {
		dial.check()?;
		let mut dial = dial.clone();
		let Some((way, load)) = ready!(self.poll_route(None, &mut dial, waiter)) else {
			return Poll::Ready(Err(Error::Refused(RefuseCode::UNROUTABLE)));
		};
		let buffer = match &way {
			Way::Link(exit) => exit.buffer,
			Way::Here(..) => Limits::default().buffer,
		};
		let placed = way.dial(dial, true, buffer, MAX_DATAGRAM, Some(load));
		Poll::Ready(Ok(placed.into()))
	}

	/// Where `dial` goes, that the link of `tag` sent or this end did, pinning it to the claim it
	/// follows so every hop after agrees, and what counts the flow toward it. Of several ends that
	/// rank alike it is one with few flows. An end that had no room in the last ten seconds
	/// ranks last. `None` when nothing reaches one.
	pub(super) fn poll_route(
		&self,
		tag: Option<u64>,
		dial: &mut Dial,
		waiter: &kio::Waiter,
	) -> Poll<Option<(Way, Load)>> {
		let seen = self.loads.changes();
		let mut ends = ready!(
			self.node
				.poll_route(tag, &dial.path, dial.node, dial.identity.as_ref(), waiter)
		);
		// A link may close before the node hears of it, with every end behind it.
		let table = self.table();
		ends.retain(|end| match end.leg {
			Leg::Here => true,
			Leg::End { tag } | Leg::Onward { tag, .. } => table.links.contains_key(&tag),
		});
		drop(table);
		// Few go in between.
		while let Some(at) = self.loads.pick(&ends) {
			let Toward { identity, leg } = ends.swap_remove(at);
			let Some(way) = self.way(&dial.path, &identity, leg) else {
				continue;
			};
			let load = self.loads.enter(&identity, seen);
			dial.identity = Some(identity);
			dial.node = match leg {
				Leg::Onward { node, .. } => Some(node),
				Leg::Here | Leg::End { .. } => None,
			};
			return Poll::Ready(Some((way, load)));
		}
		Poll::Ready(None)
	}

	/// The way `leg` leaves by, to the claim of `identity` that covers `path`.
	fn way(&self, path: &Path, identity: &Identity, leg: Leg) -> Option<Way> {
		let table = self.table();
		match leg {
			Leg::Here => (0..=path.parts().count()).rev().find_map(|depth| {
				let prefix = path.head(depth)?;
				let queue = table.own.get(&prefix)?.get(identity)?.clone();
				Some(Way::Here(queue, prefix))
			}),
			Leg::End { tag } | Leg::Onward { tag, .. } => table.links.get(&tag).cloned().map(Way::Link),
		}
	}
}

/// Where a flow goes from here.
pub(super) enum Way {
	Link(Exit),
	/// The prefix that covers it, accepted here.
	Here(kio::Queue<Incoming>, Path),
}

impl Way {
	/// Hand `dial` over, with `buffer` bytes between the two each way, where payloads of up to
	/// `fits` bytes reach the dialer.
	pub fn dial(self, dial: Dial, own: bool, buffer: usize, fits: usize, load: Option<Load>) -> Placed {
		let (mut flow, mut far) = pair(buffer, fits);
		let unsaid = match &self {
			Self::Link(_) => Verdict::Lost(ResetCode::SESSION_CLOSED),
			Self::Here(..) => Verdict::Refused(RefuseCode::REFUSED),
		};
		let (mut judge, awaited) = answer(unsaid);
		if let Some(load) = load {
			judge.attach(&load);
			flow.set_load(load.clone());
			far.set_load(load);
		}
		// A queue closed since drops what it is handed, which answers.
		match self {
			Self::Link(exit) => {
				// Counted first, so the link is never idle with one on its way.
				*exit.work.0.lock() += 1;
				let call = Call {
					dial,
					own,
					judge,
					flow: far,
				};
				if exit.calls.try_push(call).is_err() {
					*exit.work.0.lock() -= 1;
				}
			}
			Self::Here(queue, prefix) => {
				let pushed = queue.try_push(Incoming {
					path: dial.path,
					prefix,
					protocol: dial.protocol,
					metadata: dial.metadata,
					judge,
					flow: far,
				});
				// scan:allow(error-branch, api): kio's `PushError::Full` hands back the refused item
				if let Err(kio::PushError::Full(incoming)) = pushed {
					incoming.refuse(RefuseCode::NO_CAPACITY);
				}
			}
		};
		Placed { flow, awaited }
	}
}

/// Dials straight through one link, whatever is claimed there. Clones share the link.
#[derive(Clone)]
pub struct Port {
	exit: Exit,
	client: bool,
}

impl std::fmt::Debug for Port {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Port").finish_non_exhaustive()
	}
}

impl Port {
	/// Dial through the link, whose peer finds the way on.
	///
	/// The dial leaves in the link's first flight. The path starts where the peer's do, and the
	/// flow is refused as [unroutable](RefuseCode::UNROUTABLE) unless this end grants the peer to
	/// accept there.
	pub fn dial(&self, mut dial: Dial) -> Result<Dialing, Error> {
		dial.check()?;
		if self.client && !dial.metadata.is_empty() {
			return Err(Error::Invalid("metadata from a client, which the relay says for it"));
		}
		dial.path = (self.exit.root.join(&dial.path)).map_err(|_| Error::Invalid("a path too long below the root"))?;
		let way = Way::Link(self.exit.clone());
		Ok(way.dial(dial, true, self.exit.buffer, MAX_DATAGRAM, None).into())
	}
}
