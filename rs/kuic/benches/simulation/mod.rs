//! Shared by benchmark targets via #[path] so swole stays a dev-dependency.
//! A seed replays the scheduler and network draws for the same sends. HashMap
//! iteration, TLS randomness and tokio::select! can still change the workload.

use kuic::sim::udp;
use std::time::Duration;
use swole::Counter;

/// One complete scenario's observations, aggregated across all receivers.
#[derive(Default)]
pub struct Outcomes {
	/// One sample per delivered group, from publication to complete receipt.
	pub delivery: Vec<Duration>,
	pub skipped: u64,
	pub evicted: u64,
	pub stall: Duration,
	pub failover_gap: Duration,
}

impl Outcomes {
	fn report(mut self, totals: udp::Totals) {
		static P50: Counter = Counter::new("delivery_p50_us");
		static P99: Counter = Counter::new("delivery_p99_us");
		static DELIVERED: Counter = Counter::new("delivered_groups");
		static SKIPPED: Counter = Counter::new("skipped_groups");
		static EVICTED: Counter = Counter::new("evicted_groups");
		static STALL: Counter = Counter::new("stall_ms");
		static GAP: Counter = Counter::new("failover_gap_ms");
		static DROPS: Counter = Counter::new("queue_drops");
		static WIRE: Counter = Counter::new("wire_bytes");

		// Counter adds across calls. Take nearest ranks once for the entire topology.
		self.delivery.sort_unstable();
		let percentile = |p: usize| {
			let rank = (self.delivery.len() * p).div_ceil(100);
			self.delivery
				.get(rank.saturating_sub(1))
				.map_or(0, |d| d.as_micros() as u64)
		};
		P50.add(percentile(50));
		P99.add(percentile(99));
		DELIVERED.add(self.delivery.len() as u64);
		SKIPPED.add(self.skipped);
		EVICTED.add(self.evicted);
		STALL.add(self.stall.as_millis() as u64);
		GAP.add(self.failover_gap.as_millis() as u64);
		DROPS.add(totals.queue_drops);
		WIRE.add(totals.wire_bytes);
	}
}

/// Fixed Nightly cases, or exactly the local replay seed.
pub fn seeds() -> Vec<u64> {
	match std::env::var_os("KIO_SIM_SEED") {
		Some(seed) => vec![
			seed.to_str()
				.expect("KIO_SIM_SEED must be UTF-8")
				.parse()
				.expect("KIO_SIM_SEED must be a u64"),
		],
		None => vec![1, 7],
	}
}

/// Run one seed on a fresh clock and network. Wrap the UDP network with
/// driver::sim::Network::from_udp for QUIC, using Host for TLS relay dials.
///
/// The scenario returns what the call keeps past the run beside its outcomes, such as a
/// relay's state for `retained_bytes` to read.
pub fn run<R>(seed: u64, scenario: impl AsyncFnOnce(udp::Network) -> (Outcomes, R)) -> R {
	struct Replay(u64);
	impl Drop for Replay {
		fn drop(&mut self) {
			if std::thread::panicking() {
				eprintln!(
					"Replay with KIO_SIM_SEED={} and the same KIO_SIM_SCHEDULE and KIO_SIM_PROBE",
					self.0
				);
			}
		}
	}
	let _replay = Replay(seed);
	kio::clock::sim::run_seeded(seed, async move {
		// Keep link draws independent of kio's application RNG.
		let network = udp::Network::new(seed ^ u64::from_le_bytes(*b"udp-path"));
		let (outcomes, kept) = scenario(network.clone()).await;
		outcomes.report(network.totals());
		kept
	})
}
