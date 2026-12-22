//! Seeded UDP routing on kio virtual time. Protocol observers live at the sender.

use super::Link;
use crate::{Duration, EcnCodepoint, Instant};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::{
	collections::{BTreeMap, HashMap, VecDeque},
	fmt, io,
	net::SocketAddr,
	sync::{Arc, Mutex},
	task::{Poll, ready},
};

/// Totals across all directions, including paths without a bottleneck.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct Totals {
	/// UDP payload bytes offered to paths, including packets subsequently dropped.
	pub wire_bytes: u64,
	/// Packets tail-dropped by full queues.
	pub queue_drops: u64,
}

/// One direction between two addresses
#[derive(Debug, Clone, Default)]
pub struct Path {
	/// The one-way delay every datagram takes, after any queueing
	pub latency: Duration,
	/// The bottleneck and the random impairments
	pub link: Link,
}

/// The addresses bound on the simulator and the paths between them
#[derive(Clone)]
pub struct Network(Arc<Mutex<State>>);

struct State {
	/// Draws every impairment, so the seed replays them
	rng: StdRng,
	hosts: HashMap<SocketAddr, Bound>,
	/// Keyed by sender, then destination. A pair never set is a clean path with no latency.
	paths: HashMap<(SocketAddr, SocketAddr), Path>,
	totals: Totals,
	/// Datagrams on the wire, keyed by arrival then send order, so arrivals tied on one instant
	/// land in the order they were sent
	in_flight: BTreeMap<(Instant, u64), (SocketAddr, Datagram)>,
	/// While a [`Delivery`] runs, its waiter, woken by a send that arrives before all of `in_flight`
	delivery: Option<kio::WaiterList>,
	/// The send order of the next datagram
	sent: u64,
	/// Where the search for a free ephemeral port starts, so a port is not reused soon after it closes
	ephemeral: u16,
}

/// The first port [`Network::bind`] hands out for port 0, the start of the IANA dynamic range
const EPHEMERAL: u16 = 49152;

/// A bound address
#[derive(Default)]
struct Bound {
	/// Datagrams that arrived and await a receive, in arrival order
	inbound: VecDeque<Datagram>,
	/// Receivers waiting for the next arrival
	receivers: kio::WaiterList,
}

/// A received UDP datagram.
#[derive(Debug)]
#[non_exhaustive]
pub struct Datagram {
	/// Sender address.
	pub from: SocketAddr,
	/// Congestion marking after traversal.
	pub ecn: Option<EcnCodepoint>,
	/// UDP payload.
	pub contents: Vec<u8>,
}

impl Network {
	/// A network with nothing bound, whose impairments `seed` replays
	pub fn new(seed: u64) -> Self {
		Self(Arc::new(Mutex::new(State {
			rng: StdRng::seed_from_u64(seed),
			hosts: HashMap::new(),
			paths: HashMap::new(),
			totals: Totals::default(),
			in_flight: BTreeMap::new(),
			delivery: None,
			sent: 0,
			ephemeral: EPHEMERAL,
		})))
	}

	/// Totals since network creation, even if a path has since been replaced.
	pub fn totals(&self) -> Totals {
		self.0.lock().unwrap().totals
	}

	/// Bind an address, allocating an ephemeral port for zero.
	pub fn bind(&self, addr: SocketAddr) -> io::Result<Socket> {
		let state = &mut *self.0.lock().unwrap();
		let port = match addr.port() {
			0 => {
				let range = u16::MAX - EPHEMERAL + 1;
				let free = (0..range)
					.map(|offset| EPHEMERAL + (state.ephemeral - EPHEMERAL + offset) % range)
					.find(|&port| !state.hosts.contains_key(&SocketAddr::new(addr.ip(), port)))
					.ok_or_else(|| io::Error::from(io::ErrorKind::AddrInUse))?;
				state.ephemeral = free.checked_add(1).unwrap_or(EPHEMERAL);
				free
			}
			port => port,
		};
		let addr = SocketAddr::new(addr.ip(), port);
		if state.hosts.contains_key(&addr) {
			return Err(io::ErrorKind::AddrInUse.into());
		}
		state.hosts.insert(addr, Bound::default());

		Ok(Socket {
			network: self.clone(),
			addr,
		})
	}
	/// Draw a reproducible endpoint seed.
	pub fn endpoint_seed(&self) -> [u8; 32] {
		self.0.lock().unwrap().rng.random()
	}

	/// Run `f` on the path from `from` to `to`, to set its impairments or read its queue's stats
	pub fn path<R>(&self, from: SocketAddr, to: SocketAddr, f: impl FnOnce(&mut Path) -> R) -> R {
		f(self.0.lock().unwrap().paths.entry((from, to)).or_default())
	}
}

/// The one task that lands a network's datagrams, alive while any is in flight.
///
/// One per network rather than per datagram, since a simulator run probing for lost wakeups
/// polls every parked task at every stall.
struct Delivery(Network);

impl Delivery {
	async fn run(self) {
		let mut sleep = std::pin::pin!(kio::clock::sleep_until(kio::clock::now()));
		kio::wait(|waiter| {
			while let Some(next) = self.deliver(waiter) {
				sleep.as_mut().reset(next);
				ready!(waiter.poll_future(sleep.as_mut()));
			}
			Poll::Ready(())
		})
		.await;
	}

	/// Hand every datagram due by now to its destination, in arrival then send order. Returns the
	/// next arrival, with `waiter` registered for a send that lands sooner.
	fn deliver(&self, waiter: &kio::Waiter) -> Option<Instant> {
		let mut state = self.0.0.lock().unwrap();
		let now = kio::clock::now();
		let mut receivers = Vec::new();
		let next = loop {
			let Some(entry) = state.in_flight.first_entry() else {
				break None;
			};
			let arrival = entry.key().0;
			if arrival > now {
				break Some(arrival);
			}
			let (to, datagram) = entry.remove();
			// Nobody bound the destination, or it closed since: the datagram is lost.
			let Some(host) = state.hosts.get_mut(&to) else {
				continue;
			};
			host.inbound.push_back(datagram);
			receivers.push(host.receivers.take());
		};
		if next.is_some() {
			waiter.register(state.delivery.as_mut().expect("set while a delivery runs"));
		}
		drop(state);
		receivers.iter_mut().for_each(kio::WaiterList::wake);
		next
	}
}

/// Also when the run ends with datagrams in flight, so a network that outlives it still delivers.
impl Drop for Delivery {
	fn drop(&mut self) {
		self.0.0.lock().unwrap().delivery = None;
	}
}

impl fmt::Debug for Network {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Network").finish_non_exhaustive()
	}
}

/// An address bound on a [`Network`], unbound when dropped
#[derive(Debug)]
pub struct Socket {
	network: Network,
	addr: SocketAddr,
}

impl Socket {
	/// The bound address.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// Schedule a datagram and return the arrival time of each surviving copy.
	pub fn send(&self, to: SocketAddr, ecn: Option<EcnCodepoint>, contents: &[u8]) -> Vec<Instant> {
		let from = self.addr;
		let now = kio::clock::now();
		let mut guard = self.network.0.lock().unwrap();
		let state = &mut *guard;
		state.totals.wire_bytes += contents.len() as u64;
		let path = state.paths.entry((from, to)).or_default();
		let drops = |link: &Link| link.bottleneck.as_ref().map_or(0, |b| b.stats.dropped);
		let before = drops(&path.link);
		let (marked, arrivals) = path.link.transmit(&mut state.rng, now, path.latency, contents.len());
		state.totals.queue_drops += drops(&path.link) - before;
		// Only an ECN-capable datagram can carry the bottleneck's mark, as at a router.
		let ecn = match ecn {
			Some(_) if marked => Some(EcnCodepoint::Ce),
			ecn => ecn,
		};
		let batch = state.sent;
		for &arrival in &arrivals {
			let datagram = Datagram {
				from,
				ecn,
				contents: contents.to_vec(),
			};
			state.in_flight.insert((arrival, state.sent), (to, datagram));
			state.sent += 1;
		}
		let lands_first = matches!(state.in_flight.first_key_value(), Some((&(_, sent), _)) if sent >= batch);
		match &mut state.delivery {
			None if !arrivals.is_empty() => {
				state.delivery = Some(kio::WaiterList::new());
				drop(guard);
				drop(kio::clock::sim::spawn(Delivery(self.network.clone()).run()));
			}
			Some(delivery) if lands_first => {
				let mut delivery = delivery.take();
				drop(guard);
				delivery.wake();
			}
			_ => {}
		}

		arrivals
	}

	/// Receive the next datagram in arrival order.
	#[kio::wrapper]
	pub fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Datagram> {
		let mut state = self.network.0.lock().unwrap();
		let host = state.hosts.get_mut(&self.addr).expect("bound until dropped");
		if let Some(datagram) = host.inbound.pop_front() {
			return Poll::Ready(datagram);
		}
		waiter.register(&mut host.receivers);
		Poll::Pending
	}
}

impl Drop for Socket {
	fn drop(&mut self) {
		self.network.0.lock().unwrap().hosts.remove(&self.addr);
	}
}

#[cfg(test)]
mod test;
