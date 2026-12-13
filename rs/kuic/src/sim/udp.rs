//! Seeded UDP routing on kio virtual time. Protocol observers live at the sender.

use super::Link;
use crate::{Duration, EcnCodepoint, Instant};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::{
	collections::{HashMap, VecDeque},
	fmt, io,
	net::SocketAddr,
	sync::{Arc, Mutex},
	task::{Context, Poll, Waker},
};

/// Totals across all directions, including paths without a bottleneck.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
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
	/// The endpoint waiting for the next arrival
	waker: Option<Waker>,
}

/// A received UDP datagram.
#[derive(Debug)]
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

	fn deliver(&self, to: SocketAddr, datagram: Datagram) {
		let mut state = self.0.lock().unwrap();
		// Nobody bound the destination, or it closed since: the datagram is lost.
		let Some(host) = state.hosts.get_mut(&to) else {
			return;
		};
		host.inbound.push_back(datagram);
		let waker = host.waker.take();
		drop(state);
		if let Some(waker) = waker {
			waker.wake();
		}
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
		let (marked, arrivals) = {
			let state = &mut *self.network.0.lock().unwrap();
			state.totals.wire_bytes += contents.len() as u64;
			let path = state.paths.entry((from, to)).or_default();
			let drops = |link: &Link| link.bottleneck.as_ref().map_or(0, |b| b.stats.dropped);
			let before = drops(&path.link);
			let outcome = path.link.transmit(&mut state.rng, now, path.latency, contents.len());
			state.totals.queue_drops += drops(&path.link) - before;
			outcome
		};
		// Only an ECN-capable datagram can carry the bottleneck's mark, as at a router.
		let ecn = match ecn {
			Some(_) if marked => Some(EcnCodepoint::Ce),
			ecn => ecn,
		};
		for &arrival in &arrivals {
			let network = self.network.clone();
			let datagram = Datagram {
				from,
				ecn,
				contents: contents.to_vec(),
			};
			drop(kio::clock::sim::spawn(async move {
				kio::clock::sleep_until(arrival).await;
				network.deliver(to, datagram);
			}));
		}

		arrivals
	}

	/// Receive the next datagram. Only one receiver may wait at a time.
	pub async fn recv(&self) -> Datagram {
		std::future::poll_fn(|cx| self.poll_recv(cx)).await
	}

	/// Poll for one datagram in arrival order.
	pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Datagram> {
		let mut state = self.network.0.lock().unwrap();
		let host = state.hosts.get_mut(&self.addr).expect("bound until dropped");
		if let Some(datagram) = host.inbound.pop_front() {
			return Poll::Ready(datagram);
		}
		host.waker = Some(cx.waker().clone());
		Poll::Pending
	}
}

impl Drop for Socket {
	fn drop(&mut self) {
		self.network.0.lock().unwrap().hosts.remove(&self.addr);
	}
}
