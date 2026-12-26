//! Seeded UDP fan-out and direct QUIC. Run with cargo test -p moq-tokio --bench simulation.
//! Set KIO_SIM_SEED to select one seed across all cases.

#[path = "../../kuic/benches/simulation/mod.rs"]
mod simulation;
#[path = "../tests/integration/sim/tls.rs"]
mod tls;

use kuic::{fuzz::Plaintext, sim::Bottleneck};
use moq_tokio::quic::driver::{self, sim::Network};
use simulation::{Outcomes, run, seeds};
use std::{fmt, net::SocketAddr, time::Duration};
use swole::bench;

#[derive(Clone, Copy)]
struct Case {
	seed: u64,
	publishers: u16,
	viewers: u16,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}pub-{}sub-seed{}", self.publishers, self.viewers, self.seed)
	}
}

fn cases() -> Vec<Case> {
	let mut cases = Vec::new();
	for seed in seeds() {
		for publishers in [1, 4] {
			for viewers in [1, 8] {
				cases.push(Case {
					seed,
					publishers,
					viewers,
				});
			}
		}
	}
	cases
}

#[bench(args = cases())]
fn udp(case: Case) {
	run(case.seed, async move |network| {
		let viewers: Vec<_> = (0..case.viewers)
			.map(|i| network.bind(([10, 0, 0, 1], 1000 + i).into()).unwrap())
			.collect();
		let start = kio::clock::now();
		for i in 0..case.publishers {
			let source = network.bind(([10, 0, 0, 2], 1000 + i).into()).unwrap();
			for viewer in &viewers {
				let to = viewer.local_addr();
				network.path(source.local_addr(), to, |path| {
					path.link.jitter = Duration::from_millis(1);
					// 1 ms per group, with room for three waiting behind the one in service.
					path.link.bottleneck = Some(Bottleneck::new(1_000_000, 3000, false));
				});
				for n in 0..8 {
					source.send(to, None, &[0x80 + n; 1000]);
				}
			}
		}
		let paths = u64::from(case.publishers) * u64::from(case.viewers);
		assert_eq!(network.totals().queue_drops, 4 * paths);
		assert_eq!(network.totals().wire_bytes, 8000 * paths);
		// Drain concurrently so a slow viewer cannot inflate another's latencies.
		let samples = futures_util::future::join_all(viewers.into_iter().map(|viewer| async move {
			let mut samples = Vec::new();
			let mut next = vec![0x80; usize::from(case.publishers)];
			for _ in 0..4 * case.publishers {
				let packet = viewer.recv().await;
				samples.push(kio::clock::now() - start);
				assert_eq!(packet.from, SocketAddr::from(([10, 0, 0, 2], packet.from.port())));
				let marker = &mut next[usize::from(packet.from.port() - 1000)];
				assert_eq!(packet.contents, [*marker; 1000]);
				*marker += 1;
			}
			assert!(next.iter().all(|marker| *marker == 0x84));
			samples
		}))
		.await;
		let outcomes = Outcomes {
			delivery: samples.into_iter().flatten().collect(),
			..Default::default()
		};
		(outcomes, ())
	});
}

type Configs = (driver::server::Config, driver::client::Config);
fn transfer(seed: u64, (server, client): Configs) {
	run(seed, async move |udp| {
		let network = Network::from_udp(udp.clone());
		let addr = SocketAddr::from(([10, 0, 0, 1], 443));
		let listener = network
			.endpoint(addr, driver::endpoint::Config::default().with_server(server))
			.unwrap();
		let dialer = network
			.endpoint(([10, 0, 0, 2], 4433).into(), Default::default())
			.unwrap();
		network.path(dialer.local_addr(), addr, |path| {
			path.latency = Duration::from_millis(5)
		});
		let connect = dialer.connect(&client, addr, "localhost").unwrap();
		let accept = async { listener.accept().await.unwrap().accept().unwrap().await.unwrap() };
		let (sender, receiver) = futures_util::future::join(connect, accept).await;
		let sender = sender.unwrap();
		let mut outcomes = Outcomes::default();
		for n in 0..8 {
			let start = kio::clock::now();
			let mut stream = sender.open_uni(Default::default()).await.unwrap();
			let group = [n; 1000];
			stream.write_all(&group[..]).await.unwrap();
			drop(stream.finish());
			let mut incoming = receiver.accept_uni().await.unwrap();
			assert_eq!(incoming.read_to_end(group.len()).await.unwrap(), group);
			outcomes.delivery.push(kio::clock::now() - start);
		}
		assert!(udp.totals().wire_bytes > 8000);
		(outcomes, ())
	});
}

// Swole creates owned setup inputs before each timed call. Borrowing would
// share the client's session tickets and validation tokens across handshakes.
fn plain_configs(seed: u64) -> (u64, Configs) {
	(seed, (Plaintext::server(), Plaintext::client()))
}

#[bench(args = seeds(), setup = plain_configs)]
fn plaintext(input: (u64, Configs)) {
	transfer(input.0, input.1);
}

fn tls_configs(seed: u64) -> (u64, Configs) {
	(seed, tls::tls("moq-lite-07"))
}

#[bench(args = seeds(), setup = tls_configs)]
fn encrypted(input: (u64, Configs)) {
	transfer(input.0, input.1);
}

fn main() {
	swole::main();
}
