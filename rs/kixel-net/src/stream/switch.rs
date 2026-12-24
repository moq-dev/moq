//! Where tunnels go: the prefixes accepted here, and the links that lead elsewhere.

use std::{
	collections::{BTreeMap, HashMap, btree_map, hash_map},
	sync::{Arc, Mutex, MutexGuard},
	task::{Poll, ready},
};

use super::{
	Config, Driver, Error, Metadata, RecvStream, RefuseCode, Role, SendStream,
	driver::{self, Limits},
	pipe::{Cutter, pipe},
};
use crate::{
	Identity, NodeId, Path,
	clock::{Deadline, Deadlines, Instant},
	link::{Attached, ResetCode, Service, Work},
	route::{
		Node, NodeName,
		node::{Attr, Change, Filing, Leg, Toward},
	},
	transport::poll::Session,
	wire,
};

/// Where a tunnel goes, and what the acceptor is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dial {
	/// The path, which reaches whoever claims its longest prefix.
	pub path: Path,
	/// Reach the claim of this Identity alone.
	pub identity: Option<Identity>,
	/// Reach a claim this forwarding node announces alone.
	pub node: Option<NodeName>,
	/// What the two ends speak inside the tunnel, such as `http/1.1`. At most 256 bytes, which
	/// every relay passes on as they are.
	pub protocol: String,
	/// Who dials. Only a relay says so: the first relay speaks for whoever dials through it, and
	/// for its own dials this does.
	pub metadata: Metadata,
}

impl Dial {
	/// Dial `path`, naming no protocol.
	pub fn new(path: Path) -> Self {
		Self {
			path,
			identity: None,
			node: None,
			protocol: String::new(),
			metadata: Metadata::default(),
		}
	}

	/// Speak `protocol` inside the tunnel.
	pub fn with_protocol(mut self, protocol: impl Into<String>) -> Self {
		self.protocol = protocol.into();
		self
	}

	/// Reach the claim of `identity` alone.
	pub fn with_identity(mut self, identity: Identity) -> Self {
		self.identity = Some(identity);
		self
	}

	/// Reach a claim `node` announces alone.
	pub fn with_node(mut self, node: NodeName) -> Self {
		self.node = Some(node);
		self
	}

	/// Say who dials, as a relay does for its own.
	pub fn with_metadata(mut self, metadata: Metadata) -> Self {
		self.metadata = metadata;
		self
	}

	fn check(&self) -> Result<(), Error> {
		match self.protocol.len() <= wire::MAX_PROTOCOL {
			true => Ok(()),
			false => Err(Error::Invalid("a protocol past 256 bytes")),
		}
	}
}

/// How a dial went.
#[derive(Clone, Copy, Debug)]
pub(super) enum Verdict {
	Accepted,
	Refused(RefuseCode),
	/// The way to the acceptor was lost first.
	Lost(ResetCode),
}

/// Answers a dial, once.
pub(super) struct Judge {
	verdict: kio::Shared<Option<Verdict>>,
	/// What dropping it answers.
	unsaid: Verdict,
}

impl Judge {
	pub fn settle(&mut self, verdict: Verdict) {
		let mut said = self.verdict.lock();
		if said.is_none() {
			*said = Some(verdict);
		}
	}
}

impl Drop for Judge {
	fn drop(&mut self) {
		self.settle(self.unsaid);
	}
}

/// What a [`Judge`] answers.
#[derive(Clone)]
pub(super) struct Awaited(kio::Shared<Option<Verdict>>);

impl Awaited {
	pub fn poll(&self, waiter: &kio::Waiter) -> Poll<Verdict> {
		let mut said = None;
		let _ = self.0.poll(waiter, |verdict| {
			said = **verdict;
			match said.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		said.map_or(Poll::Pending, Poll::Ready)
	}
}

/// The far end's answer to a dial. Dropping it before it is ready hangs up, both ways.
pub struct Answer {
	awaited: Awaited,
	/// Until it is handed out.
	recv: Option<RecvStream>,
	/// What the dialer sends.
	send: Cutter,
}

impl Drop for Answer {
	fn drop(&mut self) {
		if self.recv.is_some() {
			self.send.cut(ResetCode::CANCELLED);
		}
	}
}

impl std::fmt::Debug for Answer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Answer").finish_non_exhaustive()
	}
}

impl Answer {
	/// The bytes the acceptor sends, once it takes the tunnel. Ready once.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_accepted(&mut self, waiter: &kio::Waiter) -> Poll<Result<RecvStream, Error>> {
		Poll::Ready(match ready!(self.awaited.poll(waiter)) {
			Verdict::Accepted => self.recv.take().ok_or(Error::Closed),
			Verdict::Refused(code) => Err(Error::Refused(code)),
			Verdict::Lost(code) => Err(Error::Reset(code)),
		})
	}
}

/// A tunnel on its way: write to it at once, and wait for the answer to read.
#[derive(Debug)]
#[non_exhaustive]
pub struct Dialed {
	/// What the dialer sends. The first bytes leave with the dial.
	pub send: SendStream,
	/// The acceptor's answer.
	pub answer: Answer,
}

/// The dialing side of a [`Call`].
pub(super) struct Placed {
	pub send: SendStream,
	pub recv: RecvStream,
	pub awaited: Awaited,
}

impl From<Placed> for Dialed {
	fn from(placed: Placed) -> Self {
		let Placed { send, recv, awaited } = placed;
		let answer = Answer {
			awaited,
			recv: Some(recv),
			send: send.cutter(),
		};
		Self { send, answer }
	}
}

/// A dial as one hop hands it to the next.
pub(super) struct Call {
	pub dial: Dial,
	/// It was dialed here, rather than through a link.
	pub own: bool,
	/// Ahead of the streams, so it is told of before they end.
	pub judge: Judge,
	pub recv: RecvStream,
	pub send: SendStream,
}

/// A tunnel someone dialed to a prefix accepted here. Dropping it refuses the tunnel.
pub struct Incoming {
	path: Path,
	prefix: Path,
	protocol: String,
	metadata: Metadata,
	judge: Judge,
	recv: RecvStream,
	send: SendStream,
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

	/// What the dialer speaks inside the tunnel. Empty when it did not say.
	pub fn protocol(&self) -> &str {
		&self.protocol
	}

	/// What the relays say of who dialed. Empty when none said.
	pub fn metadata(&self) -> &Metadata {
		&self.metadata
	}

	/// The dialer's bytes, which may be read but not acted on before the tunnel is accepted.
	pub fn recv(&mut self) -> &mut RecvStream {
		&mut self.recv
	}

	/// Take the tunnel.
	pub fn accept(self) -> (SendStream, RecvStream) {
		let Self {
			mut judge, recv, send, ..
		} = self;
		judge.settle(Verdict::Accepted);
		(send, recv)
	}

	/// Turn the tunnel away.
	pub fn refuse(self, code: RefuseCode) {
		let Self { mut judge, .. } = self;
		judge.settle(Verdict::Refused(code));
	}
}

/// What an end accepts tunnels at.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Claim {
	/// Every path from here down.
	pub prefix: Path,
	/// Tells this end from others that accept at the same prefix, and lets a dial reach it alone.
	pub identity: Identity,
}

impl Claim {
	/// Accept at `prefix`, under a fresh Identity.
	pub fn new(prefix: Path) -> Self {
		Self {
			prefix,
			identity: Identity::random(),
		}
	}

	/// Accept under `identity`.
	pub fn with_identity(mut self, identity: Identity) -> Self {
		self.identity = identity;
		self
	}
}

/// The most tunnels an [`Acceptor`] holds that nobody took, far past what an end that accepts
/// falls behind by. A dialer that hangs up may dial again at once, so [`Limits::tunnels`] does not
/// bound them.
const BACKLOG: usize = 1024;

/// A prefix accepted here. Dropping it withdraws the claim, and refuses the tunnels nobody took.
///
/// It holds 1,024 that wait to be taken, those whose dialer hung up included, and refuses the rest
/// for want of [room](RefuseCode::NO_CAPACITY).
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

	/// The next tunnel dialed to the prefix.
	#[cfg_attr(feature = "async", kio::wrapper)]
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
	pub calls: kio::Queue<Call>,
	/// Where the peer's paths start.
	pub root: Path,
	/// Bytes one tunnel holds each way.
	pub buffer: usize,
	/// Counts the tunnels over the link now, either way, from the moment one is handed to it.
	pub work: Work,
	/// The peer sent every claim it held when first asked.
	pub synced: kio::Shared<bool>,
}

#[derive(Default)]
struct Table {
	/// By the tag each link has on the node.
	links: HashMap<u64, Exit>,
	own: BTreeMap<Path, BTreeMap<Identity, kio::Queue<Incoming>>>,
}

/// Connects the tunnels of one end or relay: what it accepts, and the links that lead elsewhere.
///
/// Clones share it.
#[derive(Clone)]
pub struct Switch {
	node: Node,
	/// Moved on by its [`Timers`].
	clock: Deadlines,
	table: Arc<Mutex<Table>>,
}

impl std::fmt::Debug for Switch {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Switch").finish_non_exhaustive()
	}
}

impl Switch {
	/// A switch that carries tunnels between its links as `node`, or `None` for one that only
	/// dials and accepts. [`Timers`] keeps its routes current.
	pub fn new(node: Option<NodeId>, now: Instant) -> (Self, Timers) {
		let clock = Deadlines::new(now);
		let name = NodeName::new(node.unwrap_or_else(NodeId::random));
		let node = Node::new(name, node.is_some(), clock.clone());
		let timers = Timers {
			node: node.clone(),
			clock: clock.clone(),
			armed: None,
		};
		let table = Arc::default();
		(Self { node, clock, table }, timers)
	}

	/// The router that every link must run [`Service::Stream`] over.
	pub fn node(&self) -> &Node {
		&self.node
	}

	fn table(&self) -> MutexGuard<'_, Table> {
		self.table.lock().unwrap_or_else(|poison| poison.into_inner())
	}

	/// Run the service on `link`, which must do so over [`Self::node`], from `now` on.
	///
	/// Neither half keeps the link open. The [`Port`] dials through it, and the [`Driver`] has to
	/// be polled beside the link's own.
	pub fn attach<S: Session>(
		&self,
		link: &Attached<S>,
		config: Config,
		now: Instant,
	) -> Result<(Port, Driver<S>), Error> {
		if link.service() != Service::Stream || !link.node().same(&self.node) {
			return Err(Error::Invalid("a link that does not run this switch's tunnels"));
		}
		let exit = Exit {
			calls: kio::Queue::new(),
			root: link.root().clone(),
			buffer: config.limits.buffer,
			work: link.work(),
			synced: link.syncing(),
		};
		match self.table().links.entry(link.tag()) {
			hash_map::Entry::Occupied(_) => return Err(Error::Invalid("a link attached twice")),
			hash_map::Entry::Vacant(entry) => _ = entry.insert(exit.clone()),
		}
		let port = Port {
			exit: exit.clone(),
			client: matches!(config.role, Role::Client),
		};
		Ok((port, driver::start(self.clone(), link.weak(), exit, config, now)))
	}

	/// Fires at `at`, by the switch's [`Timers`].
	pub(super) fn deadline(&self, at: Option<Instant>) -> Deadline {
		let mut deadline = Deadline::new(&self.clock);
		deadline.set(at);
		deadline
	}

	/// The link is over.
	pub(super) fn detach(&self, tag: u64) {
		self.table().links.remove(&tag);
	}

	/// Accept the tunnels dialed at or below `claim`'s prefix, and tell every link that may know.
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
			item: Attr { epoch: 0, above: 0 },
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
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_dial(&self, dial: &Dial, waiter: &kio::Waiter) -> Poll<Result<Dialed, Error>> {
		dial.check()?;
		let mut dial = dial.clone();
		let Some(way) = ready!(self.poll_route(None, &mut dial, waiter)) else {
			return Poll::Ready(Err(Error::Refused(RefuseCode::UNROUTABLE)));
		};
		let buffer = match &way {
			Way::Link(exit) => exit.buffer,
			Way::Here(..) => Limits::default().buffer,
		};
		Poll::Ready(Ok(way.dial(dial, true, buffer).into()))
	}

	/// Where `dial` goes, that the link of `tag` sent or this end did, pinning it to the claim it
	/// follows so every hop after agrees. `None` when nothing reaches one.
	pub(super) fn poll_route(&self, tag: Option<u64>, dial: &mut Dial, waiter: &kio::Waiter) -> Poll<Option<Way>> {
		let way = self
			.node
			.poll_route(tag, &dial.path, dial.node, dial.identity.as_ref(), waiter);
		let Some(Toward { identity, leg }) = ready!(way) else {
			return Poll::Ready(None);
		};
		let table = self.table();
		let way = match leg {
			Leg::Here => {
				let prefixes = (0..=dial.path.parts().count())
					.rev()
					.filter_map(|depth| dial.path.head(depth));
				(prefixes.into_iter()).find_map(|prefix| {
					let queue = table.own.get(&prefix)?.get(&identity)?.clone();
					Some(Way::Here(queue, prefix))
				})
			}
			Leg::End { tag } | Leg::Onward { tag, .. } => table.links.get(&tag).cloned().map(Way::Link),
		};
		dial.identity = Some(identity);
		dial.node = match leg {
			Leg::Onward { node, .. } => Some(node),
			Leg::Here | Leg::End { .. } => None,
		};
		Poll::Ready(way)
	}
}

/// Where a tunnel goes from here.
pub(super) enum Way {
	Link(Exit),
	/// The prefix that covers it, accepted here.
	Here(kio::Queue<Incoming>, Path),
}

impl Way {
	/// Hand `dial` over, with `buffer` bytes between the two each way.
	pub fn dial(self, dial: Dial, own: bool, buffer: usize) -> Placed {
		let (send, up) = pipe(buffer);
		let (down, recv) = pipe(buffer);
		let verdict = kio::Shared::new(None);
		let awaited = Awaited(verdict.clone());
		let judge = |unsaid| Judge { verdict, unsaid };
		// A queue closed since drops what it is handed, which answers.
		match self {
			Self::Link(exit) => {
				// Counted first, so the link is never idle with one on its way.
				*exit.work.0.lock() += 1;
				let pushed = exit.calls.try_push(Call {
					dial,
					own,
					judge: judge(Verdict::Lost(ResetCode::SESSION_CLOSED)),
					recv: up,
					send: down,
				});
				if pushed.is_err() {
					*exit.work.0.lock() -= 1;
				}
			}
			Self::Here(queue, prefix) => {
				let pushed = queue.try_push(Incoming {
					path: dial.path,
					prefix,
					protocol: dial.protocol,
					metadata: dial.metadata,
					judge: judge(Verdict::Refused(RefuseCode::REFUSED)),
					recv: up,
					send: down,
				});
				if let Err(kio::PushError::Full(incoming)) = pushed {
					incoming.refuse(RefuseCode::NO_CAPACITY);
				}
			}
		}
		Placed { send, recv, awaited }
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
	/// It waits for nothing: the dial and the first bytes leave in the link's first flight. The
	/// path starts where the peer's do, and the tunnel is refused as
	/// [unroutable](RefuseCode::UNROUTABLE) unless this end grants the peer to accept there.
	pub fn dial(&self, mut dial: Dial) -> Result<Dialed, Error> {
		dial.check()?;
		if self.client && !dial.metadata.is_empty() {
			return Err(Error::Invalid("metadata from a client, which the relay says for it"));
		}
		dial.path = (self.exit.root.join(&dial.path)).map_err(|_| Error::Invalid("a path too long below the root"))?;
		Ok(Way::Link(self.exit.clone()).dial(dial, true, self.exit.buffer).into())
	}

	/// Ready once the peer sent every claim it held as the link started, so a link this one
	/// replaces is no longer the only way to any. Never on a link that closed first.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		(self.exit.synced)
			.poll(waiter, |synced| match **synced {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(drop)
	}

	/// Ready while nothing is under way over the link, in this service or another, so closing it
	/// cuts nothing.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.exit.work.poll_idle(waiter)
	}
}

/// Fires a [`Switch`]'s timers, by which a claim nothing reaches is let go, and the tunnels over a
/// link its peer left are cut.
///
/// Poll it when woken, and at the instant it last returned.
#[must_use = "routes go stale unless their timers are polled"]
pub struct Timers {
	node: Node,
	clock: Deadlines,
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
		self.armed.into_iter().chain(self.clock.park(waiter)).min()
	}

	/// Fire them on the runtime's clock, for as long as this is polled.
	#[cfg(feature = "async")]
	pub async fn run(mut self) -> std::convert::Infallible {
		let mut sleep: Option<(Instant, kio::clock::Sleep)> = None;
		kio::wait(move |waiter| {
			loop {
				let Some(at) = self.poll(kio::clock::now(), waiter) else {
					return Poll::Pending;
				};
				if sleep.as_ref().is_none_or(|(armed, _)| *armed != at) {
					sleep = Some((at, kio::clock::sleep_until(at)));
				}
				let Some((_, timer)) = &mut sleep else {
					return Poll::Pending;
				};
				ready!(waiter.poll_future(std::pin::Pin::new(timer)));
				sleep = None;
			}
		})
		.await
	}
}
