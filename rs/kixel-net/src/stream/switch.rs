//! Where tunnels go: the prefixes accepted here, and the links that lead elsewhere.

use std::{
	collections::{BTreeMap, HashMap, btree_map, hash_map},
	sync::{
		Arc, Mutex, MutexGuard, Weak,
		atomic::{AtomicBool, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use rand::{RngExt as _, SeedableRng as _, rngs::SmallRng};

use super::{
	Config, Driver, Error, Metadata, RecvStream, RefuseCode, Role, SendStream,
	driver::{self, Limits},
	pipe::{Cutter, Replay, pipe},
};
use crate::{
	Identity, NodeId, Path,
	clock::{Deadline, Deadlines, Instant},
	link::{Attached, ResetCode, Service, Work},
	route::{
		Node, NodeName,
		node::{Attr, Change, Filing, Leg, Toward},
	},
	transport::poll::{SendStream as _, Session},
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

	pub(crate) fn check(&self) -> Result<(), Error> {
		match self.protocol.len() <= wire::MAX_PROTOCOL {
			true => Ok(()),
			false => Err(Error::Invalid("a protocol past 256 bytes")),
		}
	}
}

/// How a dial went.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Verdict {
	Accepted,
	Refused(RefuseCode),
	/// The way to the acceptor was lost first.
	Lost(ResetCode),
}

/// The two ends of a dial's answer, which is `unsaid` if the first drops without one.
pub(crate) fn answer(unsaid: Verdict) -> (Judge, Awaited) {
	let verdict = kio::Shared::new(None);
	let awaited = Awaited(verdict.clone());
	let judge = Judge {
		verdict,
		unsaid,
		load: Weak::new(),
	};
	(judge, awaited)
}

/// Answers a dial, once.
pub(crate) struct Judge {
	verdict: kio::Shared<Option<Verdict>>,
	/// What dropping it answers.
	unsaid: Verdict,
	/// Counts the tunnel toward the end asked, whose answer says whether that has room. It is gone
	/// once the tunnel ended both ways.
	load: Weak<Loaded>,
}

impl Judge {
	pub(crate) fn attach(&mut self, load: &Load) {
		self.load = load.downgrade();
	}

	pub fn settle(&mut self, verdict: Verdict) {
		let mut said = self.verdict.lock();
		if said.is_some() {
			return;
		}
		// A dialer woken by this answer may immediately choose another end.
		if let Some(load) = std::mem::take(&mut self.load).upgrade() {
			match verdict {
				Verdict::Accepted => load.accept(),
				Verdict::Refused(RefuseCode::NO_CAPACITY) => load.refuse(),
				_ => {}
			}
		}
		*said = Some(verdict);
	}
}

impl Drop for Judge {
	fn drop(&mut self) {
		self.settle(self.unsaid);
	}
}

/// What a [`Judge`] answers.
#[derive(Clone)]
pub(crate) struct Awaited(kio::Shared<Option<Verdict>>);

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
	/// Behind the streams, so that a reader's stop is only passed on once nobody else reads.
	pub retry: Option<Box<Retry>>,
}

impl Call {
	/// Turn the tunnel away with `code`, which the dialer hears unless another end is there to try.
	pub fn refuse(self, code: RefuseCode) {
		let Self { judge, send, retry, .. } = self;
		refuse(code, judge, send, retry);
	}

	/// Turn the tunnel away because the link of `tag` may carry no more.
	pub fn overflow(mut self, tag: u64) {
		if let Some(retry) = &mut self.retry {
			retry.full.push(tag);
		}
		// The end was never asked.
		self.judge.load = Weak::new();
		self.refuse(RefuseCode::NO_CAPACITY);
	}
}

/// Answer a dial with `code`, whose bytes back would be `send`'s, or hand it to another end.
///
/// A relay on the way whose link is full answers with the same code as an end that is, so the end
/// is marked for either. That costs it no more than its rank for a while.
pub(super) fn refuse(code: RefuseCode, mut judge: Judge, send: SendStream, retry: Option<Box<Retry>>) {
	match retry {
		Some(retry) if code == RefuseCode::NO_CAPACITY => {
			if let Some(load) = std::mem::take(&mut judge.load).upgrade() {
				load.refuse();
			}
			retry.next(judge, send)
		}
		_ => judge.settle(Verdict::Refused(code)),
	}
}

/// The most ends one dial is offered to, however many claim its path as cheaply: past any pool that
/// has room but a few full ends, and what one dial costs the network at most.
const MAX_TRIES: usize = 16;

/// How long an end that had no room ranks behind the others, unless it is known to have some sooner.
///
/// Only the end knows when a tunnel from elsewhere leaves it, so this is what lets it back in. An
/// end that stays full costs a dial one wasted round trip each time. Any shorter, and a dial could
/// not get past the full ends of a large pool: asking [`MAX_TRIES`] of them a third of a second
/// away, as far as QUIC takes a peer to be before it measures (RFC 9002, section 6.2.2), takes over
/// five seconds, and the first must still be passed over as the next dial asks as many more.
const FULL: Duration = Duration::from_secs(10);

/// Finds a dial another end when the one it went to has no room.
///
/// Only the switch that chose among several ends has one. It names its choice to the next hop, so
/// no other switch on the way tries again.
pub(super) struct Retry {
	switch: Switch,
	/// The link the dial came over.
	from: Option<u64>,
	/// As it came, before it was pinned to an end.
	dial: Dial,
	own: bool,
	/// The ends that turned it away, and the one that has it.
	tried: Vec<Identity>,
	/// The links that may carry no more, by tag. None of the ends behind one is worth a try.
	full: Vec<u64>,
	replay: Replay,
}

impl Retry {
	/// Hand the tunnel to an end not tried yet that ranks no worse, with every byte sent so far.
	/// The dialer is told that there is no room if none is left, some of the bytes are gone, or
	/// it hung up.
	fn next(mut self: Box<Self>, mut judge: Judge, send: SendStream) {
		let noop = kio::Waiter::noop();
		let mut dial = self.dial.clone();
		let way = (self.tried.len() < MAX_TRIES && send.poll_closed(&noop).is_pending()).then(|| {
			self.switch
				.poll_route(self.from, &mut dial, &self.tried, &self.full, &noop)
		});
		// It waits for no claim still on its way: it has its answer.
		let Some(Poll::Ready(Some(Route { way, load, .. }))) = way else {
			return judge.settle(Verdict::Refused(RefuseCode::NO_CAPACITY));
		};
		let Some(recv) = self.replay.rewind() else {
			return judge.settle(Verdict::Refused(RefuseCode::NO_CAPACITY));
		};
		self.tried.push(load.identity().clone());
		judge.attach(&load);
		self.replay.set_load(load.clone());
		send.set_load(load);
		way.place(Call {
			dial,
			own: self.own,
			judge,
			recv,
			send,
			retry: Some(self),
		});
	}
}

/// How many tunnels, or flows, a switch has on their way to each end, and which ends had no room
/// lately, by which it spreads them.
#[derive(Clone)]
pub(crate) struct Loads(Arc<Mutex<Counts>>);

struct Counts {
	/// Only those with a tunnel, or a mark.
	ends: HashMap<Identity, End>,
	/// How many times claims changed.
	changes: u64,
	rng: SmallRng,
}

struct End {
	/// Those awaiting an answer included.
	tunnels: usize,
	/// What [`Counts::changes`] came to when a claim of it last changed, or later.
	changed: u64,
	/// It had no room, and ranks behind the others until then.
	full: Option<Instant>,
}

impl Counts {
	/// Change what is known of `identity`, if anything is, and forget it once nothing is left.
	fn update(&mut self, identity: &Identity, change: impl FnOnce(&mut End)) {
		let Some(end) = self.ends.get_mut(identity) else {
			return;
		};
		change(end);
		if end.tunnels == 0 && end.full.is_none() {
			self.ends.remove(identity);
		}
	}

	/// Whether `identity` had no room lately.
	fn full(&mut self, identity: &Identity, now: Instant) -> bool {
		self.update(identity, |end| end.full = end.full.filter(|until| now < *until));
		self.ends.get(identity).is_some_and(|end| end.full.is_some())
	}
}

impl Loads {
	pub fn new(seed: u64) -> Self {
		Self(Arc::new(Mutex::new(Counts {
			ends: HashMap::new(),
			changes: 0,
			rng: SmallRng::seed_from_u64(seed),
		})))
	}

	/// Nothing else is locked while this is: a claim changes under the node's lock, and a tunnel
	/// ends under its pipe's.
	fn lock(&self) -> MutexGuard<'_, Counts> {
		self.0.lock().unwrap_or_else(|poison| poison.into_inner())
	}

	/// How many times claims changed, for [`Self::enter`].
	pub fn changes(&self) -> u64 {
		self.lock().changes
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn reseed(&self, seed: u64) {
		self.lock().rng = SmallRng::seed_from_u64(seed);
	}

	#[cfg(test)]
	pub(crate) fn status(&self, identity: &Identity) -> Option<(usize, Option<Instant>)> {
		self.lock().ends.get(identity).map(|end| (end.tunnels, end.full))
	}

	/// The claims of `changed` did, or are gone, so whether their ends have room is anyone's guess.
	pub fn change<'a>(&self, changed: impl IntoIterator<Item = &'a Identity>) {
		let mut counts = self.lock();
		counts.changes += 1;
		let changes = counts.changes;
		for identity in changed {
			counts.update(identity, |end| {
				end.changed = changes;
				end.full = None;
			});
		}
	}

	/// Count one more to `identity`, chosen among the claims as they were after `seen`
	/// [changes](Self::changes).
	pub fn enter(&self, identity: &Identity, seen: u64) -> Load {
		let mut counts = self.lock();
		let changed = counts.changes;
		let end = counts.ends.entry(identity.clone()).or_insert(End {
			tunnels: 0,
			changed,
			full: None,
		});
		end.tunnels += 1;
		Load(Arc::new(Loaded {
			loads: self.clone(),
			identity: identity.clone(),
			seen,
			accepted: AtomicBool::new(false),
		}))
	}

	/// Which of `ends` a dial goes to, unless there is none: of two at random, the one with fewer
	/// tunnels. So the less loaded are preferred, and yet relays that know only their own tunnels
	/// do not all pick the same end. Those that had no room lately are left for last.
	pub fn pick(&self, ends: &[Toward]) -> Option<usize> {
		if ends.len() < 2 {
			return (!ends.is_empty()).then_some(0);
		}
		let now = kio::clock::now();
		let mut counts = self.lock();
		let mut tier: Vec<usize> = (0..ends.len())
			.filter(|at| !counts.full(&ends[*at].identity, now))
			.collect();
		if tier.is_empty() {
			tier.extend(0..ends.len());
		}
		if tier.len() < 2 {
			return tier.first().copied();
		}
		let first = counts.rng.random_range(0..tier.len());
		let second = (first + counts.rng.random_range(1..tier.len())) % tier.len();
		let (first, second) = (tier[first], tier[second]);
		let load = |at: usize| counts.ends.get(&ends[at].identity).map_or(0, |end| end.tunnels);
		Some(if load(second) < load(first) { second } else { first })
	}
}

/// Counts a tunnel among [`Loads`] until its last clone drops, one for each way.
#[derive(Clone)]
pub(crate) struct Load(Arc<Loaded>);

impl Load {
	fn identity(&self) -> &Identity {
		&self.0.identity
	}

	fn downgrade(&self) -> Weak<Loaded> {
		Arc::downgrade(&self.0)
	}
}

struct Loaded {
	loads: Loads,
	identity: Identity,
	/// The changes to claims that the choice of this end knew of.
	seen: u64,
	/// The end took the tunnel.
	accepted: AtomicBool,
}

impl Loaded {
	/// The end took the tunnel, so it has room.
	fn accept(&self) {
		self.accepted.store(true, Ordering::Relaxed);
		self.loads.lock().update(&self.identity, |end| end.full = None);
	}

	/// The end has no room. One whose claim changed since it was asked may by now.
	fn refuse(&self) {
		let until = kio::clock::now().saturating_add(FULL);
		self.loads.lock().update(&self.identity, |end| {
			if self.seen >= end.changed {
				end.full = Some(until);
			}
		});
	}
}

impl Drop for Loaded {
	fn drop(&mut self) {
		let accepted = *self.accepted.get_mut();
		self.loads.lock().update(&self.identity, |end| {
			end.tunnels -= 1;
			// One the end took leaves room behind, unlike one it turned away.
			if accepted {
				end.full = None;
			}
		});
	}
}

/// A tunnel someone dialed to a prefix accepted here. Dropping it refuses the tunnel.
pub struct Incoming {
	call: Call,
	prefix: Path,
}

impl std::fmt::Debug for Incoming {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Incoming")
			.field("path", &self.call.dial.path)
			.field("prefix", &self.prefix)
			.field("protocol", &self.call.dial.protocol)
			.field("metadata", &self.call.dial.metadata)
			.finish_non_exhaustive()
	}
}

impl Incoming {
	/// The whole path dialed.
	pub fn path(&self) -> &Path {
		&self.call.dial.path
	}

	/// The accepted prefix that covers it.
	pub fn prefix(&self) -> &Path {
		&self.prefix
	}

	/// What the dialer speaks inside the tunnel. Empty when it did not say.
	pub fn protocol(&self) -> &str {
		&self.call.dial.protocol
	}

	/// What the relays say of who dialed. Empty when none said.
	pub fn metadata(&self) -> &Metadata {
		&self.call.dial.metadata
	}

	/// The dialer's bytes, which may be read but not acted on before the tunnel is accepted.
	pub fn recv(&mut self) -> &mut RecvStream {
		&mut self.call.recv
	}

	/// Take the tunnel.
	pub fn accept(self) -> (SendStream, RecvStream) {
		let Call {
			mut judge, recv, send, ..
		} = self.call;
		judge.settle(Verdict::Accepted);
		(send, recv)
	}

	/// Turn the tunnel away. For want of [room](RefuseCode::NO_CAPACITY), it may go to another end
	/// that claims the path, with the same bytes.
	pub fn refuse(self, code: RefuseCode) {
		self.call.refuse(code);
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
pub(crate) const BACKLOG: usize = 1024;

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
	loads: Loads,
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
		let timers = Timers::new(&node, &clock);
		let table = Arc::default();
		// A simulated run replays it.
		let loads = Loads::new(kio::clock::rng().random());
		node.watch({
			let loads = loads.clone();
			move |changed| loads.change(changed.iter().map(|(_, identity)| identity))
		});
		(
			Self {
				node,
				clock,
				table,
				loads,
			},
			timers,
		)
	}

	/// Spread dials as `seed` says, so that a fuzzer's input replays outside a simulated run.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn reseed(&self, seed: u64) {
		self.loads.reseed(seed);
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
		self.poll_place(None, dial, None, waiter).map(|placed| match placed {
			Some(placed) => Ok(placed.into()),
			None => Err(Error::Refused(RefuseCode::UNROUTABLE)),
		})
	}

	/// Send `dial` on its way, that the link of `from` sent or this end did. Between the two are
	/// `buffer` bytes each way, or as many as the way there says. `None` when nothing reaches a
	/// claim of its path.
	///
	/// Of several ends that rank alike, each dial goes to one with few tunnels, and on to the next
	/// while they have no room. One that had none lately is asked last.
	pub(super) fn poll_place(
		&self,
		from: Option<u64>,
		dial: &Dial,
		buffer: Option<usize>,
		waiter: &kio::Waiter,
	) -> Poll<Option<Placed>> {
		let mut pinned = dial.clone();
		let Some(route) = ready!(self.poll_route(from, &mut pinned, &[], &[], waiter)) else {
			return Poll::Ready(None);
		};
		let Route { way, load, others } = route;
		let own = from.is_none();
		let buffer = buffer.unwrap_or(match &way {
			Way::Link(exit) => exit.buffer,
			Way::Here(..) => Limits::default().buffer,
		});
		let (placed, mut call) = open(pinned, own, buffer);
		let identity = load.identity().clone();
		call.judge.attach(&load);
		placed.send.set_load(load.clone());
		call.send.set_load(load);
		call.retry = others.then(|| {
			Box::new(Retry {
				switch: self.clone(),
				from,
				dial: dial.clone(),
				own,
				tried: vec![identity],
				full: Vec::new(),
				replay: placed.send.replay(),
			})
		});
		way.place(call);
		Poll::Ready(Some(placed))
	}

	/// Where `dial` goes, that the link of `tag` sent or this end did, pinning it to the claim it
	/// follows so every hop after agrees. It goes to none of `tried`, over no link of `full`,
	/// nor to an end that ranks below one of those. `None` when nothing reaches one.
	fn poll_route(
		&self,
		tag: Option<u64>,
		dial: &mut Dial,
		tried: &[Identity],
		full: &[u64],
		waiter: &kio::Waiter,
	) -> Poll<Option<Route>> {
		let seen = self.loads.changes();
		let mut ends = ready!(
			self.node
				.poll_route(tag, &dial.path, dial.node, dial.identity.as_ref(), waiter)
		);
		// A link may close before the node hears of it, with every end behind it.
		let table = self.table();
		ends.retain(|end| {
			let leads = match end.leg {
				Leg::Here => true,
				Leg::End { tag } | Leg::Onward { tag, .. } => !full.contains(&tag) && table.links.contains_key(&tag),
			};
			leads && !tried.contains(&end.identity)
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
			let others = !ends.is_empty();
			return Poll::Ready(Some(Route { way, load, others }));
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

/// Where a dial goes.
struct Route {
	way: Way,
	/// Counts it toward the end that is to answer.
	load: Load,
	/// Others would do as well.
	others: bool,
}

/// Both sides of a tunnel for `dial`, with `buffer` bytes between the two each way.
fn open(dial: Dial, own: bool, buffer: usize) -> (Placed, Call) {
	let (send, up) = pipe(buffer);
	let (down, recv) = pipe(buffer);
	let (judge, awaited) = answer(Verdict::Lost(ResetCode::SESSION_CLOSED));
	let call = Call {
		dial,
		own,
		judge,
		recv: up,
		send: down,
		retry: None,
	};
	(Placed { send, recv, awaited }, call)
}

/// Where a tunnel goes from here.
enum Way {
	Link(Exit),
	/// The prefix that covers it, accepted here.
	Here(kio::Queue<Incoming>, Path),
}

impl Way {
	/// Hand `call` over.
	fn place(self, mut call: Call) {
		// A queue closed since drops what it is handed, which answers.
		match self {
			Self::Link(exit) => {
				call.judge.unsaid = Verdict::Lost(ResetCode::SESSION_CLOSED);
				// Counted first, so the link is never idle with one on its way.
				*exit.work.0.lock() += 1;
				if exit.calls.try_push(call).is_err() {
					*exit.work.0.lock() -= 1;
				}
			}
			Self::Here(queue, prefix) => {
				call.judge.unsaid = Verdict::Refused(RefuseCode::REFUSED);
				if let Err(kio::PushError::Full(incoming)) = queue.try_push(Incoming { call, prefix }) {
					incoming.refuse(RefuseCode::NO_CAPACITY);
				}
			}
		}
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
		let (placed, call) = open(dial, true, self.exit.buffer);
		Way::Link(self.exit.clone()).place(call);
		Ok(placed.into())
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
	pub(crate) fn new(node: &Node, clock: &Deadlines) -> Self {
		Self {
			node: node.clone(),
			clock: clock.clone(),
			armed: None,
		}
	}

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

#[cfg(test)]
mod tests;
