//! What the scripts call, by the names that `rattle/parity/src/api.rt` has for the port.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use kio::clock::Deadlines;
use kio::{Producer, Waiter};

use crate::goaway::{Consumer, Deadline, Draining, Handle, Protocol};
use crate::route::node::{Node, Orphan, Stream};
use crate::route::{self, Stats, relay};
use crate::transport::Liveness;

pub use crate::goaway::{Error as GoawayError, Goaway};
pub use crate::route::Close;
pub use crate::route::node::{Attr, Broadcast, Change, Claim, Filing, Gone, Leg, Msg, Output, Served, Toward, Via};
pub(in crate::route) use crate::route::relay::{Clear, Held};
pub use crate::route::relay::{Edit, Hop, NodeName, Offer, Port, Reach, Role};
pub use crate::route::{Error, Kind, within, within_any};
pub use crate::{Identity, NodeId, Path};
pub use kio::clock::Instant;

pub type Router = relay::Router<u64, Identity, Attr>;
pub type Queued = relay::Queued<Identity, Attr>;
pub type Way = relay::Way<u64, Attr>;
pub type Standing = relay::Standing<u64>;
pub type Next = relay::Next<u64>;
pub type Event = route::Event<Attr, Identity>;
pub type Shown = route::Shown<Attr>;

pub fn instant(nanos: u64) -> Instant {
	Instant::ZERO.saturating_add(Duration::from_nanos(nanos))
}

pub fn nanos(at: Instant) -> u64 {
	at.duration_since(Instant::ZERO).as_nanos() as u64
}

pub fn offer(path: Vec<Hop>, draining: bool, priority: i8, cost: u64, marked: bool) -> Offer {
	Offer {
		min_rtt: None,
		path: path.into(),
		draining,
		priority,
		cost,
		marked,
	}
}

pub fn ancestors(path: &Path) -> Vec<Path> {
	route::ancestors(path).collect()
}

pub fn heads(path: &Path) -> Vec<&str> {
	route::heads(path).collect()
}

pub fn below<'a, V>(map: &'a BTreeMap<Path, V>, prefix: &Path) -> Vec<(&'a Path, &'a V)> {
	route::below(map, prefix).collect()
}

pub fn below_except<'a, V>(
	map: &'a BTreeMap<Path, V>,
	prefix: &'a Path,
	skips: &'a BTreeSet<Path>,
) -> Vec<(&'a Path, &'a V)> {
	route::below_except(map, prefix, skips).collect()
}

pub fn within_set<'a>(set: &'a BTreeSet<Path>, prefix: &Path) -> Vec<&'a Path> {
	route::within_set(set, prefix).collect()
}

pub fn connect_tagged(router: &mut Router, key: u64, port: Port, tag: Option<u64>) -> Result<(), Error> {
	match tag {
		Some(_) => router.connect_tagged(key, port, tag),
		None => router.connect(key, port),
	}
}

pub fn queued(router: &mut Router) -> Vec<(u64, Queued)> {
	router.queued()
}

pub fn adopt_many(router: &mut Router, batches: Vec<(u64, Vec<(Broadcast, Change)>)>) -> Result<(), Error> {
	router.adopt_many(batches)
}

pub fn pick_for(router: &Router, broadcast: &Broadcast, asker: Option<u64>) -> Option<NodeName> {
	match asker {
		Some(_) => router.pick_for(broadcast, asker),
		None => router.pick(broadcast),
	}
}

pub fn blocks(router: &Router, broadcast: &Broadcast) -> bool {
	router.blocks(broadcast)
}

pub fn blocks_for(router: &Router, broadcast: &Broadcast, keys: &BTreeSet<u64>) -> bool {
	router.blocks_for(broadcast, keys)
}

/// It restates until nothing is pending.
pub fn is_settled(_: &Router) -> bool {
	true
}

/// What [`Node::poll_forward`] says.
pub enum Forward {
	Wait,
	Nowhere,
	To(Via),
}

/// What an observer is told.
pub enum Report {
	RefuseLooped { observer: u64, count: u64 },
	RouteChanged { observer: u64, rewritten: u64 },
}

struct Observer(u64, Arc<Mutex<Vec<Report>>>);

impl Stats for Observer {
	fn refuse_looped(&self, count: u64) {
		let observer = self.0;
		self.1.lock().unwrap().push(Report::RefuseLooped { observer, count });
	}

	fn route_changed(&self, rewritten: u64) {
		let observer = self.0;
		self.1
			.lock()
			.unwrap()
			.push(Report::RouteChanged { observer, rewritten });
	}
}

struct Left(u64, Arc<Mutex<Vec<(u64, Gone)>>>);

impl Orphan for Left {
	fn release(self: Box<Self>, gone: Gone) {
		self.1.lock().unwrap().push((self.0, gone));
	}
}

/// The node, and the streams that its sessions would own, by their keys.
pub struct Hub {
	node: Node,
	clock: Deadlines,
	streams: BTreeMap<u64, Stream>,
	released: Arc<Mutex<Vec<(u64, Gone)>>>,
	reports: Arc<Mutex<Vec<Report>>>,
	changed: Arc<Mutex<BTreeSet<Broadcast>>>,
}

impl Hub {
	pub fn new(me: NodeName, forwards: bool) -> Hub {
		let clock = Deadlines::new(Instant::ZERO);
		let node = Node::new(me, forwards, clock.clone());
		let changed = Arc::<Mutex<BTreeSet<Broadcast>>>::default();
		node.watch({
			let changed = changed.clone();
			move |broadcasts| changed.lock().unwrap().extend(broadcasts.iter().cloned())
		});
		Hub {
			node,
			clock,
			streams: BTreeMap::new(),
			released: Arc::default(),
			reports: Arc::default(),
			changed,
		}
	}

	pub fn me(&self) -> NodeName {
		self.node.me()
	}

	pub fn clock(&mut self, now: u64) {
		self.clock.advance(instant(now));
	}

	pub fn timeout(&mut self) {
		self.node.timeout();
	}

	pub fn moved(&self) -> u64 {
		*self.node.moved.read()
	}

	pub fn deadline(&self) -> Option<u64> {
		// Ready with whatever it is, if that isn't this.
		let never = Some(instant(u64::MAX));
		match self.node.poll_deadline(never, &Waiter::noop()) {
			Poll::Ready(at) => at.map(nanos),
			Poll::Pending => Some(u64::MAX),
		}
	}

	pub fn released(&mut self) -> Vec<(u64, Gone)> {
		std::mem::take(&mut self.released.lock().unwrap())
	}

	pub fn reports(&mut self) -> Vec<Report> {
		std::mem::take(&mut self.reports.lock().unwrap())
	}

	pub fn own_batch(&mut self, changes: Vec<(Filing, Broadcast, Change)>) {
		self.node.own_batch(changes);
	}

	pub fn connect(&mut self, tag: u64, port: Port) -> Result<u64, Error> {
		let stream = self.node.connect(tag, port)?;
		let key = stream.key();
		self.streams.insert(key, stream);
		Ok(key)
	}

	/// Its own key, which `Stream::key` doesn't give.
	pub fn mount(&mut self, main: u64) -> Result<u64, Error> {
		let stream = (self.streams.get(&main)).ok_or(Error::UnknownNeighbor)?.mount()?;
		let key = stream.key;
		self.streams.insert(key, stream);
		Ok(key)
	}

	pub fn observe(&mut self, key: u64, observer: u64) {
		if let Some(stream) = self.streams.remove(&key) {
			let stream = stream.with_stats(Arc::new(Observer(observer, self.reports.clone())));
			self.streams.insert(key, stream);
		}
	}

	pub fn disconnect(&mut self, key: u64) {
		self.streams.remove(&key);
	}

	pub fn forward(&mut self, tag: u64, named: Option<NodeName>, broadcast: &Broadcast) -> Forward {
		match self.node.poll_forward(tag, named, broadcast, &Waiter::noop()) {
			Poll::Pending => Forward::Wait,
			Poll::Ready(None) => Forward::Nowhere,
			Poll::Ready(Some(via)) => Forward::To(via),
		}
	}

	pub fn toward(
		&mut self,
		tag: Option<u64>,
		path: &Path,
		node: Option<NodeName>,
		identity: Option<&Identity>,
	) -> Option<Vec<Toward>> {
		ready(self.node.poll_route(tag, path, node, identity, &Waiter::noop()))
	}

	/// Which of the two it would tell a waiter that saw the other.
	pub fn routable(&mut self, path: &Path) -> Option<bool> {
		let from = |was| ready(self.node.poll_routable(path, was, &Waiter::noop()));
		from(false).or_else(|| from(true))
	}

	pub fn changed(&mut self) -> BTreeSet<Broadcast> {
		std::mem::take(&mut self.changed.lock().unwrap())
	}

	pub fn blocks(&mut self, broadcast: &Broadcast) -> bool {
		self.node.blocks(broadcast)
	}

	pub fn blocks_for(&mut self, tag: u64, broadcast: &Broadcast) -> bool {
		self.node.blocks_for(tag, broadcast)
	}

	pub fn standing(&mut self, tag: Option<u64>, broadcast: &Broadcast) -> Standing {
		self.node.standing(tag, broadcast)
	}

	/// Of a session that is gone, it says nothing.
	pub fn refuse(&mut self, key: u64, broadcast: &Broadcast, until: Instant) {
		if let Some(stream) = self.streams.get(&key) {
			stream.refuse(broadcast, until);
		}
	}

	pub fn pardon(&mut self, broadcast: &Broadcast) {
		self.node.pardon(broadcast);
	}

	pub fn release_orphans(&mut self) {
		self.node.release_orphans();
	}

	pub fn wire(&mut self, key: u64) -> Option<Msg> {
		self.streams.get(&key)?.try_wire()
	}

	pub fn presented(&self, key: u64) -> usize {
		// Ready with how many it is, if that isn't this.
		let Some(stream) = self.streams.get(&key) else {
			return 0;
		};
		match stream.poll_broader(usize::MAX, &Waiter::noop()) {
			Poll::Ready(count) => count,
			Poll::Pending => usize::MAX,
		}
	}

	pub fn serve(&mut self, key: u64) -> Option<Output> {
		self.streams.get(&key)?.try_serve()
	}

	/// A session that is gone has nothing to call. The port says that it has no such neighbour.
	fn with(&mut self, key: u64, run: impl FnOnce(&Stream) -> Result<(), Error>) -> Result<(), Error> {
		self.streams.get(&key).map_or(Err(Error::UnknownNeighbor), run)
	}

	pub fn recv(&mut self, key: u64, msg: Msg) -> Result<(), Error> {
		self.with(key, |it| it.recv(msg))
	}

	pub fn reshape(&mut self, key: u64, edit: Edit) -> Result<(), Error> {
		self.with(key, |it| it.reshape(edit))
	}

	pub fn price(&mut self, key: u64, cost: u64) -> Result<(), Error> {
		self.with(key, |it| it.price(cost))
	}

	/// Every stream flushes its node.
	pub fn flush(&mut self) {
		self.node.lock().flush(&self.node);
	}

	pub fn ask(&mut self, key: u64, edit: Edit) -> Result<(), Error> {
		self.with(key, |it| it.ask(edit))
	}

	pub fn asking(&self, key: u64) -> BTreeSet<Path> {
		self.streams.get(&key).map(Stream::asking).unwrap_or_default()
	}

	pub fn answered(&self, key: u64) -> bool {
		self.streams.get(&key).is_some_and(Stream::answered)
	}

	pub fn goaway(&mut self, key: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.goaway();
		}
	}

	pub fn leave(&mut self, key: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.leave();
		}
	}

	pub fn set_min_rtt(&mut self, key: u64, min_rtt: Option<u64>) {
		if let Some(stream) = self.streams.get(&key) {
			stream.set_min_rtt(min_rtt);
		}
	}

	pub fn stale(&mut self, key: u64, stale: bool) {
		if let Some(stream) = self.streams.get(&key) {
			stream.stale(stale);
		}
	}

	pub fn mute(&mut self, key: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.mute();
		}
	}

	pub fn finished(&mut self, key: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.finished();
		}
	}

	pub fn retract(&mut self, key: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.retract();
		}
	}

	pub fn unsynced(&self, key: u64) -> BTreeSet<Path> {
		self.streams.get(&key).map(Stream::unsynced).unwrap_or_default()
	}

	pub fn serving(&mut self, key: u64, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool {
		self.streams
			.get(&key)
			.is_some_and(|it| it.serving(origin, broadcast, ok))
	}

	pub fn orphan(&mut self, key: u64, origin: NodeName, broadcast: &Broadcast, orphan: u64) {
		if let Some(stream) = self.streams.get(&key) {
			stream.orphan(origin, broadcast, Box::new(Left(orphan, self.released.clone())));
		}
	}
}

pub fn redirect(uri: String) -> Goaway {
	Goaway::redirect(uri)
}

pub fn goaway_shown(goaway: &Goaway) -> String {
	format!("{goaway:?}")
}

pub fn goaway_error(error: GoawayError) -> String {
	format!("{error:?}")
}

/// Both halves of a session's GOAWAY, and its deadline.
pub struct Drains {
	handle: Option<Handle>,
	protocol: Option<Protocol>,
	consumer: Consumer,
	draining: Draining,
	liveness: Producer<Liveness>,
	deadline: Deadline,
	clock: Deadlines,
}

fn ready<T>(poll: Poll<T>) -> Option<T> {
	match poll {
		Poll::Ready(it) => Some(it),
		Poll::Pending => None,
	}
}

impl Drains {
	pub fn new(redirect: bool) -> Drains {
		let (handle, protocol) = Handle::new(redirect);
		let liveness = Producer::new(Liveness::Live);
		let clock = Deadlines::new(Instant::ZERO);
		Drains {
			consumer: handle.consumer(),
			draining: Draining::new(protocol.going_away().clone(), Some(liveness.consume())),
			deadline: handle.deadline(&clock),
			handle: Some(handle),
			protocol: Some(protocol),
			liveness,
			clock,
		}
	}

	pub fn send(&mut self, goaway: Goaway) -> Result<(), GoawayError> {
		self.handle.as_ref().map_or(Ok(()), |it| it.send(goaway))
	}

	pub fn leave(&mut self) {
		if let Some(handle) = &self.handle {
			handle.leave();
		}
	}

	pub fn record(&mut self, goaway: Goaway) -> Result<(), GoawayError> {
		self.protocol.as_ref().map_or(Ok(()), |it| it.record(goaway))
	}

	pub fn release(&mut self) {
		self.handle = None;
	}

	pub fn close(&mut self) {
		self.protocol = None;
	}

	pub fn stale(&mut self, stale: bool) {
		if let Ok(mut now) = self.liveness.write() {
			*now = if stale { Liveness::Stale } else { Liveness::Live };
		}
	}

	pub fn advance(&mut self, by: Duration) {
		let now = self.clock.now().saturating_add(by);
		self.clock.advance(now);
	}

	pub fn now(&self) -> u64 {
		nanos(self.clock.now())
	}

	pub fn triggered(&self) -> Option<Option<Goaway>> {
		ready(self.protocol.as_ref()?.poll_triggered(&Waiter::noop()))
	}

	pub fn received(&self) -> Option<Result<Goaway, GoawayError>> {
		ready(self.consumer.poll(&Waiter::noop()))
	}

	/// The flag, which has to agree with the wakeup.
	pub fn is_going_away(&self) -> bool {
		let set = self.draining.going_away.is_set();
		assert_eq!(set, self.draining.going_away.poll(&Waiter::noop()).is_ready());
		set
	}

	/// The flag, which has to agree with the wakeup.
	pub fn is_sent(&self) -> bool {
		let set = self.draining.going_away.is_sent();
		assert_eq!(set, (self.draining.going_away).poll_sent(&Waiter::noop()).is_ready());
		set
	}

	pub fn is_draining(&self) -> bool {
		self.handle.as_ref().is_some_and(Handle::draining)
	}

	pub fn is_demoted(&self) -> bool {
		self.draining.is_set()
	}

	pub fn demoted_since(&self, last: bool) -> Option<bool> {
		ready(self.draining.poll_changed(&Waiter::noop(), last))
	}

	pub fn stale_since(&self, last: bool) -> Option<bool> {
		ready(self.draining.poll_stale(&Waiter::noop(), last))
	}

	pub fn expired(&mut self) -> Option<Option<Duration>> {
		ready(self.deadline.poll(&Waiter::noop()))
	}

	pub fn finish(self) {}
}
