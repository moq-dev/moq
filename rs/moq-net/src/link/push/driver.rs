//! Runs the pushes of one link.

use std::{
	collections::HashMap,
	hash::{BuildHasher, RandomState},
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Poll, ready},
};

use kixel_net::{
	auth::Grant,
	link::{self, CloseCode, Service, Working},
	route::node::Output,
	transport::poll::Session as _,
};

use super::{
	egress::{Egress, Sending},
	handoff::Call,
	ingress::{Arriving, Inflow, Ingress, Receiving},
	streams::Streams,
	switch::{Exit, Switch},
};
use crate::{
	Identity, Path, SessionError, StreamError,
	clock::{Deadlines, Instant},
	coding::{Reader, Writer},
	driver::Transport,
	lite::Version,
	model::{broadcast, cache, frame},
	priority::PriorityQueue,
	transport,
};

/// Bounds on what one link's pushes make this end hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Tracks the peer may push at once, and as many pushed to it. One past either is refused for
	/// want of [room](super::RefuseCode::NO_CAPACITY).
	pub publishes: usize,
	/// Groups on their way at once from the peer, and as many to it. One past either costs the
	/// least urgent of them.
	pub groups: usize,
	/// Bytes held of the latest groups of the tracks the peer pushes. Past them, the least urgent
	/// track loses its latest group.
	pub bytes: u64,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			publishes: 1024,
			groups: 1024,
			bytes: 64 << 20,
		}
	}
}

/// The link a driver runs over, whatever its transport.
pub(super) trait Edge: Send + Sync {
	/// The link's tag on the switch's node.
	fn tag(&self) -> u64;
	/// Take every claim the node serves through the link, which routes by the node alone.
	fn serve(&self, waiter: &kio::Waiter);
	/// What the peer may do, once that is decided and differs from `last`.
	fn poll_issued(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Grant>;
	fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()>;
	/// Close the link: the peer broke the protocol.
	fn violation(&self, reason: &str);
}

/// A link that nothing here keeps open, and its push service.
pub(super) struct Linked<S: transport::poll::Session> {
	pub link: link::Link<S>,
	pub service: link::Attached<S>,
}

impl<S: transport::poll::Boxable> Edge for Linked<S> {
	fn tag(&self) -> u64 {
		self.service.tag()
	}

	fn serve(&self, waiter: &kio::Waiter) {
		while let Poll::Ready(Ok(output)) = self.service.poll_serve(waiter) {
			if let Output::Serve {
				origin, path, identity, ..
			} = output
			{
				self.service.serving(origin, &(path, identity), true);
			}
		}
	}

	fn poll_issued(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Grant> {
		let issued = match last {
			None => ready!(self.link.poll_decided(waiter)).map(|()| self.link.issued()),
			Some(last) => ready!(self.link.poll_issued_changed(waiter, last)),
		};
		// It fails only as the link closes, which its streams say too.
		issued.map_or(Poll::Pending, Poll::Ready)
	}

	fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.service.poll_synced(waiter)
	}

	fn violation(&self, reason: &str) {
		self.link.close(CloseCode::PROTOCOL_VIOLATION, reason);
	}
}

/// Tells the minted Identities of one link apart from any other's.
#[derive(Default)]
pub(super) struct Salt([RandomState; 2]);

impl Salt {
	/// What a relay calls a publisher the peer calls `identity`.
	///
	/// A minted Identity is one no publisher chose, so another link's may be the same text. This
	/// link always maps one to the same other, as nobody without the salt can.
	pub fn scope(&self, identity: Identity) -> Identity {
		if !identity.is_minted() {
			return identity;
		}
		let [high, low] = self.0.each_ref().map(|salt| salt.hash_one(identity.as_str()));
		// Hexadecimal is always a valid Identity.
		crate::identity::decoded(&format!("{high:016x}{low:016x}"), true).unwrap_or(identity)
	}
}

/// What a link's pushes share.
pub(super) struct Shared {
	pub edge: Arc<dyn Edge>,
	pub switch: Switch,
	pub exit: Exit,
	/// As of the driver's last poll.
	pub clock: Deadlines,
	pub session: Transport,
	/// Ranks the groups sent over a transport without send groups.
	pub priority: PriorityQueue,
	/// The tracks the peer pushes, by Publish ID: `None` until they are taken.
	inflows: Mutex<HashMap<u64, Option<Inflow>>>,
	/// Groups with a stream, on their way to the driver.
	pub opened: kio::Queue<Sending>,
	/// Bounds what the peer's groups may allocate ahead of their bytes, and hold.
	frames: frame::Budget,
	edges: cache::Edges,
	pub salt: Salt,
}

impl Shared {
	pub fn inflows(&self) -> MutexGuard<'_, HashMap<u64, Option<Inflow>>> {
		self.inflows.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Whether the peer may listen at, or push to, `path` as of now.
	pub fn may(&self, right: Right, path: &Path) -> bool {
		let issued = self.edge.poll_issued(&kio::Waiter::noop(), None);
		matches!(issued, Poll::Ready(issued) if right.allowed(&issued, path))
	}

	/// What the copy of a track the peer pushes belongs to, which is in no origin.
	pub fn broadcast(&self, path: Path, identity: Identity) -> broadcast::Info {
		let mut info = broadcast::Info::new();
		info.pool = self.switch.pool().clone();
		info.path = path;
		info.identity = Some(identity);
		info.frames = self.frames.clone();
		info.edges = self.edges.clone();
		info
	}
}

/// What of the peer's grant a push needs.
#[derive(Clone, Copy)]
pub(super) enum Right {
	/// The peer pushes to the path.
	Push,
	/// The peer listens at the path.
	Listen,
}

impl Right {
	pub fn allowed(self, issued: &Grant, path: &Path) -> bool {
		let prefixes = match self {
			Self::Push => Service::MoqPush.requests(issued),
			Self::Listen => Service::MoqPush.claims(issued),
		};
		prefixes.matches(path.as_str())
	}
}

/// One PUBLISH over the link.
enum Leg {
	In(Box<Ingress>),
	Out(Box<Egress>),
}

struct Slot {
	id: u64,
	/// Whether it takes one of [`Limits::publishes`]: not one refused for want of them.
	counted: bool,
	leg: Leg,
}

impl kio::Task for Slot {
	/// Fails when the peer broke the protocol, saying how.
	type Output = Result<(), String>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		match &mut self.leg {
			Leg::In(leg) => leg.poll(waiter),
			Leg::Out(leg) => leg.poll(waiter).map(|res| res.map_err(str::to_owned)),
		}
	}
}

impl Slot {
	fn allowed(&self, issued: &Grant) -> bool {
		let (right, path) = match &self.leg {
			Leg::In(leg) => (Right::Push, leg.path()),
			Leg::Out(leg) => (Right::Listen, leg.path()),
		};
		// One whose path is unknown is checked once it is.
		path.is_none_or(|path| right.allowed(issued, path))
	}

	fn cut(self, err: StreamError) {
		match self.leg {
			Leg::In(leg) => leg.cut(err),
			Leg::Out(leg) => leg.cut(err),
		}
	}
}

/// How many PUBLISHes are open each way.
#[derive(Default)]
struct Held {
	inbound: usize,
	outbound: usize,
}

impl Held {
	fn enter(&mut self, slot: &Slot) {
		if slot.counted {
			*self.count(&slot.leg) += 1;
		}
	}

	fn leave(&mut self, slot: &Slot) {
		if slot.counted {
			*self.count(&slot.leg) -= 1;
		}
	}

	fn count(&mut self, leg: &Leg) -> &mut usize {
		match leg {
			Leg::In(_) => &mut self.inbound,
			Leg::Out(_) => &mut self.outbound,
		}
	}
}

/// Runs a link's pushes, beside the link's own [`Driver`](kixel_net::link::Driver).
///
/// Poll it when woken: the switch's [`Timers`](super::Timers) fire its deadlines. Dropping it cuts
/// every push over the link.
#[must_use = "no push makes progress unless its driver is polled"]
pub struct Driver {
	shared: Arc<Shared>,
	limits: Limits,
	/// What the peer may do, once that is decided.
	issued: Option<Grant>,
	legs: kio::Tasks<Slot>,
	keys: HashMap<u64, kio::TaskKey>,
	/// The peer's streams that have yet to say which group they carry, as many as its credit opens.
	arriving: kio::Tasks<Arriving>,
	incoming: Streams<Receiving>,
	outgoing: Streams<Sending>,
	next: u64,
	held: Held,
	over: bool,
	budget: kio::coop::Budget,
}

impl std::fmt::Debug for Driver {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Driver")
			.field("publishes", &self.legs.len())
			.field("receiving", &self.incoming.len())
			.field("sending", &self.outgoing.len())
			.finish_non_exhaustive()
	}
}

pub(super) fn start(
	switch: Switch,
	edge: Arc<dyn Edge>,
	session: Transport,
	exit: Exit,
	limits: Limits,
	now: Instant,
) -> Driver {
	let shared = Shared {
		edge,
		switch,
		exit,
		clock: Deadlines::new(now),
		session,
		priority: PriorityQueue::default(),
		inflows: Mutex::default(),
		opened: kio::Queue::new(),
		frames: frame::Budget::default(),
		edges: cache::Edges::new(Some(limits.bytes)),
		salt: Salt::default(),
	};
	Driver {
		shared: Arc::new(shared),
		limits,
		issued: None,
		legs: kio::Tasks::new(),
		keys: HashMap::new(),
		arriving: kio::Tasks::new(),
		incoming: Streams::new(limits.groups),
		outgoing: Streams::new(limits.groups),
		next: 0,
		held: Held::default(),
		over: false,
		budget: kio::coop::Budget::new(64),
	}
}

impl Driver {
	/// Process what is ready at `now`. Ready once the link runs no more pushes, whether it closed or
	/// its peer does not run them.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Poll<()> {
		if self.over {
			return Poll::Ready(());
		}
		self.shared.clock.advance(now);
		waiter.batch(|| self.poll_pushes(waiter))
	}

	/// Run them until the link closes, on the runtime's clock.
	#[cfg(feature = "async")]
	pub async fn run(mut self) {
		kio::wait(move |waiter| self.poll(kio::clock::now(), waiter)).await
	}

	fn poll_pushes(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			let mut quiet = true;
			if let Poll::Ready(issued) = self.shared.edge.poll_issued(waiter, self.issued.as_ref()) {
				// Pushes no credential of the peer's covers any more are cut.
				self.cut_if(StreamError::Unauthorized, |slot| !slot.allowed(&issued));
				self.issued = Some(issued);
				quiet = false;
			}
			self.shared.edge.serve(waiter);
			match self.shared.session.poll_accept_bi(waiter) {
				Poll::Ready(Ok((send, recv))) => {
					let full = self.held.inbound >= self.limits.publishes;
					let (writer, reader) = (Writer::new(send, Version::Kixel), Reader::new(recv, Version::Kixel));
					let leg = Ingress::new(self.shared.clone(), writer, reader, full);
					self.insert(!full, Leg::In(Box::new(leg)));
					quiet = false;
				}
				Poll::Ready(Err(_)) => {
					self.end();
					return Poll::Ready(());
				}
				Poll::Pending => {}
			}
			match self.shared.session.poll_accept_uni(waiter) {
				Poll::Ready(Ok(recv)) => {
					let reader = Reader::new(recv, Version::Kixel);
					self.arriving.insert(Arriving::new(self.shared.clone(), reader));
					quiet = false;
				}
				Poll::Ready(Err(_)) => {
					self.end();
					return Poll::Ready(());
				}
				Poll::Pending => {}
			}
			// What the peer may listen at has to be known first.
			if self.issued.is_some()
				&& let Poll::Ready(Ok((call, working))) = self.shared.exit.calls.poll_pop(waiter)
			{
				self.place(call, working);
				quiet = false;
			}
			if let Some(reason) = self.poll_legs(waiter) {
				self.shared.edge.violation(&reason);
			}
			if let Poll::Ready(Ok(sending)) = self.shared.opened.poll_pop(waiter) {
				self.outgoing.insert(sending);
				quiet = false;
			}
			let incoming = &mut self.incoming;
			let _ = self.arriving.poll_each(waiter, |_, receiving| {
				if let Some(receiving) = receiving {
					incoming.insert(receiving);
				}
			});
			self.incoming.poll(waiter);
			self.outgoing.poll(waiter);
			if quiet {
				return Poll::Pending;
			}
		}
	}

	/// Move every PUBLISH on, returning how the peer broke the protocol if it did.
	fn poll_legs(&mut self, waiter: &kio::Waiter) -> Option<String> {
		let mut broken = None;
		let (keys, held) = (&mut self.keys, &mut self.held);
		let _ = self.legs.poll_each(waiter, |slot, over| {
			keys.remove(&slot.id);
			held.leave(&slot);
			broken = broken.take().or(over.err());
		});
		broken
	}

	/// A track leaves over the link.
	fn place(&mut self, call: Call, working: Working) {
		if self.held.outbound >= self.limits.publishes {
			call.side
				.handoff
				.end(super::handoff::End::Refused(super::RefuseCode::NO_CAPACITY));
			return;
		}
		let id = self.next;
		let leg = Egress::new(self.shared.clone(), id, call, working);
		self.insert(true, Leg::Out(Box::new(leg)));
	}

	fn insert(&mut self, counted: bool, leg: Leg) {
		let id = self.next;
		self.next += 1;
		let slot = Slot { id, counted, leg };
		self.held.enter(&slot);
		self.keys.insert(id, self.legs.insert(slot));
	}

	/// Cut every push `which` picks.
	fn cut_if(&mut self, err: StreamError, which: impl Fn(&Slot) -> bool) {
		let ids: Vec<u64> = (self.legs.iter())
			.filter(|slot| which(slot))
			.map(|slot| slot.id)
			.collect();
		for id in ids {
			let Some(slot) = self.keys.remove(&id).and_then(|key| self.legs.remove(key)) else {
				continue;
			};
			self.held.leave(&slot);
			slot.cut(err.clone());
		}
	}

	/// The link is over, and every push over it.
	fn end(&mut self) {
		if std::mem::replace(&mut self.over, true) {
			return;
		}
		self.shared.switch.detach(self.shared.edge.tag());
		self.shared.exit.calls.close();
		while let Ok(Some(_)) = self.shared.exit.calls.try_pop() {}
		self.cut_if(SessionError::Cancel.into(), |_| true);
		while let Ok(Some(_)) = self.shared.opened.try_pop() {}
		self.arriving = kio::Tasks::new();
		self.incoming.clear();
		self.outgoing.clear();
	}
}

impl Drop for Driver {
	fn drop(&mut self) {
		self.end();
	}
}

#[cfg(test)]
mod test;
