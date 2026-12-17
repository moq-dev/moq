//! The virtual clock and the shared path every flow's datagrams cross
//!
//! Client-to-server datagrams of every flow share one drop-tail [`Bottleneck`] FIFO, then the
//! one-way latency; server-to-client datagrams take only the latency. Nothing is lost at random:
//! `loss` stays 0, so every drop is the full queue's.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Duration;

use kuic::sim::{Bottleneck, Link, QueueStats};
use rand::{SeedableRng, rngs::StdRng};

use crate::stack::{Lost, Outgoing, Pair, Read, Side, Variant};

/// The bottleneck a run starts with
#[derive(Debug, Clone, Copy)]
pub struct Path {
	/// One-way propagation delay, each way
	pub latency: Duration,
	/// Bytes per second
	pub rate: u64,
	/// The queue in bytes, which tail-drops past it
	pub buffer: u32,
	/// Whether the queue marks CE once half full instead of only dropping
	pub ecn: bool,
}

impl Path {
	/// The bandwidth-delay product at `rate` and this round trip, in bytes
	pub fn bdp(rate: u64, rtt: Duration) -> u32 {
		(rate as f64 * rtt.as_secs_f64()).round() as u32
	}
}

/// Handshake allowance before a workload starts. At 200 ms per round trip it covers
/// two trips and each stack's initial RTT estimate (kuic 100 ms, quinn and noq 333 ms).
pub const HANDSHAKE: Duration = Duration::from_secs(2);

/// Gives up on a run whose stacks stop advancing time, as a livelocked timer would
const STALL: u64 = 1_000_000;

struct Arrival {
	at: Duration,
	/// Orders arrivals at the same instant as they were sent
	seq: u64,
	flow: usize,
	to: Side,
	data: Vec<u8>,
	ce: bool,
}

impl PartialEq for Arrival {
	fn eq(&self, other: &Self) -> bool {
		(self.at, self.seq) == (other.at, other.seq)
	}
}
impl Eq for Arrival {}
impl PartialOrd for Arrival {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}
impl Ord for Arrival {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		(self.at, self.seq).cmp(&(other.at, other.seq))
	}
}

/// One run: flows of any stacks sharing one path, on one virtual clock
pub struct Sim {
	epoch: std::time::Instant,
	now: Duration,
	latency: Duration,
	rng: StdRng,
	forward: Link,
	reverse: Link,
	flows: Vec<Box<dyn Pair>>,
	labels: Vec<&'static str>,
	/// What each flow's server read, in order
	reads: Vec<Vec<Read>>,
	/// What each flow's server read of each stream so far
	received: Vec<std::collections::BTreeMap<u64, u64>>,
	/// The running total of bytes each flow's datagrams brought the server, as `(time, bytes)`
	delivered: Vec<Vec<(Duration, u64)>>,
	arrivals: BinaryHeap<Reverse<Arrival>>,
	seq: u64,
	out: Vec<Outgoing>,
}

impl Sim {
	pub fn new(path: Path, seed: u64) -> Self {
		let mut bottleneck = Bottleneck::new(path.rate, path.buffer, path.ecn);
		bottleneck.trace = Some(Vec::new());
		let mut forward = Link::default();
		forward.bottleneck = Some(bottleneck);
		Self {
			epoch: std::time::Instant::now(),
			now: Duration::ZERO,
			latency: path.latency,
			rng: StdRng::seed_from_u64(seed),
			forward,
			reverse: Link::default(),
			flows: Vec::new(),
			labels: Vec::new(),
			reads: Vec::new(),
			received: Vec::new(),
			delivered: Vec::new(),
			arrivals: BinaryHeap::new(),
			seq: 0,
			out: Vec::new(),
		}
	}

	/// Connects a flow of `variant` seeded with `seed`, then runs the clock until it and every
	/// earlier flow finished the handshake, failing loud if it takes past [`HANDSHAKE`]
	pub fn connect(&mut self, variant: Variant, seed: u64) -> Result<usize, Lost> {
		self.flows.push(variant.connect(seed, self.epoch + self.now));
		self.labels.push(variant.label());
		self.reads.push(Vec::new());
		self.received.push(Default::default());
		self.delivered.push(Vec::new());
		let flow = self.flows.len() - 1;
		let deadline = self.now + HANDSHAKE;
		self.run_until(deadline)?;
		assert!(
			self.flows[flow].established(),
			"{} did not connect within {HANDSHAKE:?}",
			variant.label()
		);
		let rtt = self.flows[flow].stats().rtt;
		// The virtual clock reaches every stack: a handshake over an idle path measures the
		// propagation delay plus at most the peer's ACK delay.
		assert!(
			rtt >= 2 * self.latency && rtt <= 2 * self.latency + Duration::from_millis(50),
			"{} measured {rtt:?} over a {:?} round trip",
			variant.label(),
			2 * self.latency
		);
		Ok(flow)
	}

	pub fn now(&self) -> Duration {
		self.now
	}

	pub fn flow(&mut self, flow: usize) -> &mut dyn Pair {
		self.flows[flow].as_mut()
	}

	pub fn reads(&self, flow: usize) -> &[Read] {
		&self.reads[flow]
	}

	/// The running total of bytes `flow`'s datagrams brought the server, as `(time, bytes)` steps
	///
	/// Counted on arrival, so unlike an in-order read it never charges a window for bytes that
	/// arrived before it and waited behind a gap.
	pub fn delivered(&self, flow: usize) -> &[(Duration, u64)] {
		&self.delivered[flow]
	}

	/// The bytes `flow`'s server read of `stream` so far
	pub fn received(&self, flow: usize, stream: u64) -> u64 {
		self.received[flow].get(&stream).copied().unwrap_or(0)
	}

	/// Serves at `rate` bytes per second from now on, keeping the queue's size in bytes
	pub fn set_rate(&mut self, rate: u64) {
		self.bottleneck_mut().set_rate(rate);
	}

	fn bottleneck_mut(&mut self) -> &mut Bottleneck {
		self.forward.bottleneck.as_mut().expect("bottleneck")
	}

	pub fn queue(&self) -> &QueueStats {
		&self.forward.bottleneck.as_ref().expect("bottleneck").stats
	}

	/// Each packet the bottleneck queued: when it arrived, and how long it waited
	pub fn queue_trace(&self) -> impl Iterator<Item = (Duration, Duration)> + '_ {
		let epoch = kio::clock::Instant::from_std(self.epoch);
		self.forward
			.bottleneck
			.as_ref()
			.and_then(|b| b.trace.as_ref())
			.into_iter()
			.flatten()
			.map(move |&(at, delay)| (at - epoch, delay))
	}

	/// Advances the clock to `end`, delivering every datagram and timer due by then, or stops
	/// once a flow lost its connection
	pub fn run_until(&mut self, end: Duration) -> Result<(), Lost> {
		let mut stalled = 0;
		loop {
			for flow in 0..self.flows.len() {
				let before = self.reads[flow].len();
				self.flows[flow]
					.poll(self.now, &mut self.out, &mut self.reads[flow])
					.map_err(|Lost(reason)| Lost(format!("{}: {reason}", self.labels[flow])))?;
				for read in &self.reads[flow][before..] {
					self.received[flow].insert(read.stream, read.total);
				}
				for outgoing in std::mem::take(&mut self.out) {
					self.transmit(flow, outgoing);
				}
			}
			let next = self
				.flows
				.iter_mut()
				.filter_map(|flow| flow.timeout())
				.chain(self.arrivals.peek().map(|Reverse(arrival)| arrival.at))
				.min();
			let Some(next) = next.filter(|&next| next <= end) else {
				self.now = end;
				return Ok(());
			};
			if next <= self.now {
				stalled += 1;
				assert!(stalled < STALL, "no progress at {:?}", self.now);
			} else {
				stalled = 0;
				self.now = next;
			}
			while self
				.arrivals
				.peek()
				.is_some_and(|Reverse(arrival)| arrival.at <= self.now)
			{
				let Reverse(arrival) = self.arrivals.pop().unwrap();
				if arrival.to == Side::Server {
					let delivered = &mut self.delivered[arrival.flow];
					let total = delivered.last().map_or(0, |&(_, total)| total);
					delivered.push((arrival.at, total + arrival.data.len() as u64));
				}
				self.flows[arrival.flow].receive(arrival.to, arrival.at, &arrival.data, arrival.ce);
			}
		}
	}

	fn transmit(&mut self, flow: usize, outgoing: Outgoing) {
		let now = kio::clock::Instant::from_std(self.epoch + self.now);
		let (link, to) = match outgoing.from {
			Side::Client => (&mut self.forward, Side::Server),
			Side::Server => (&mut self.reverse, Side::Client),
		};
		let (marked, arrivals) = link.transmit(&mut self.rng, now, self.latency, outgoing.data.len());
		let epoch = kio::clock::Instant::from_std(self.epoch);
		for at in arrivals {
			self.seq += 1;
			self.arrivals.push(Reverse(Arrival {
				at: at - epoch,
				seq: self.seq,
				flow,
				to,
				data: outgoing.data.clone(),
				ce: marked && outgoing.ect,
			}));
		}
	}
}
