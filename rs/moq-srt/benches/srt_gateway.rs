//! MPEG-TS over SRT on kio's simulator, each call one seeded run with no sockets or host clock:
//! the listener and every caller bind on kuic's seeded UDP network, each caller on its own host
//! behind its own path.
//!
//! - `srt_ingest`: callers push a broadcast into the listener ([`Client::publish`] into
//!   [`moq_srt::Publish`]), the contribution path.
//! - `srt_egress`: callers pull a broadcast out of the listener ([`Client::pull`] from
//!   [`moq_srt::Play`]), the playback path.
//!
//! Both sweep concurrent streams (1, 8, 32) by link (`clean`, or `bloated`: the media's
//! direction through a bottleneck at half again the clip's mean rate, queueing 50 ms of it before
//! tail-dropping, plus up to 5 ms of jitter) by encryption (`plain` or `aes`). Each stream is the
//! same five-second HEVC and Opus capture, imported into a source origin at the pace its PCR sets,
//! remuxed to MPEG-TS, carried over SRT, and demuxed into a destination origin. Every destination
//! track must carry every source group whole, frame for frame and byte for byte, from the group
//! its export joined at, before a call counts.
//!
//! Beside swole's compute and memory measures, each call records the shared
//! [`simulation::Outcomes`] (`delivery_*` from a source group's last frame to its copy's), the
//! queue's drops and wire bytes, the SRT connections' `retransmitted_packets` and
//! `dropped_packets`, and `joined_late_groups`, the source groups before each export joined.
//!
//! Run with `cargo bench -p moq-srt --bench srt_gateway`, and replay or pick a seed with
//! `KIO_SIM_SEED`.

#[path = "../../moq-mux/benches/gateway/mod.rs"]
mod gateway;
#[path = "../../kuic/benches/simulation/mod.rs"]
mod simulation;

use std::{
	fmt,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use futures_util::future::join_all;
use gateway::{Verified, read, verify};
use kio::clock::Instant;
use kuic::sim::{Bottleneck, Link, udp};
use moq_mux::container::ts;
use moq_net::origin;
use moq_srt::{Client, Config, Encryption, Export, Import, Request, Server};
use simulation::{Outcomes, run, seeds};
use swole::Counter;

/// A five-second HEVC and Opus capture at a constant rate.
const CLIP: &[u8] = include_bytes!("../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
/// The listener's port.
const PORT: u16 = 9000;
/// Each caller's port, on its own host.
const CALLER_PORT: u16 = 5000;
/// The one-way latency of every path.
const LATENCY: Duration = Duration::from_millis(20);
/// The SRT latency both ends request.
const SRT_LATENCY: Duration = Duration::from_millis(500);
/// How long a run may take, in simulated time, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long callers have to connect before the source starts.
const SETUP: Duration = Duration::from_secs(1);
/// The passphrase every `aes` case encrypts with.
const PASSPHRASE: &str = "correct horse battery staple";

/// How a stream's path behaves.
#[derive(Clone, Copy)]
enum Profile {
	Clean,
	Bloated,
}

#[derive(Clone, Copy)]
struct Case {
	seed: u64,
	streams: usize,
	profile: Profile,
	encrypted: bool,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let profile = match self.profile {
			Profile::Clean => "clean",
			Profile::Bloated => "bloated",
		};
		let encryption = if self.encrypted { "aes" } else { "plain" };
		write!(f, "{}streams-{profile}-{encryption}-seed{}", self.streams, self.seed)
	}
}

fn cases() -> Vec<Case> {
	let seed = seeds()[0];
	let mut cases = Vec::new();
	for streams in [1, 8, 32] {
		for profile in [Profile::Clean, Profile::Bloated] {
			for encrypted in [false, true] {
				cases.push(Case {
					seed,
					streams,
					profile,
					encrypted,
				});
			}
		}
	}
	cases
}

/// Read the simulator's environment settings here rather than in a measured call.
fn setup(case: Case) -> Case {
	kio::clock::sim::run_seeded(0, async {});
	case
}

/// The clip's mean rate in bytes a second.
fn clip_rate() -> u64 {
	CLIP.len() as u64 / 5
}

/// The `n`th caller's address, each on its own host.
fn caller(n: usize) -> SocketAddr {
	let [hi, lo] = u16::try_from(n).expect("caller count").to_be_bytes();
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, hi, lo)), CALLER_PORT)
}

fn listener() -> SocketAddr {
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), PORT)
}

/// Set both directions between the listener and `caller`, impairing the direction media takes.
fn link(network: &udp::Network, profile: Profile, from: SocketAddr, to: SocketAddr) {
	let mut media = Link::default();
	if let Profile::Bloated = profile {
		let rate = clip_rate() * 3 / 2;
		let buffer = u32::try_from(rate / 20).expect("queue size");
		media.bottleneck = Some(Bottleneck::new(rate, buffer, false));
		media.jitter = Duration::from_millis(5);
	}
	network.path(from, to, |path| {
		path.latency = LATENCY;
		path.link = media;
	});
	network.path(to, from, |path| {
		path.latency = LATENCY;
		path.link = Link::default();
	});
}

fn config(network: &udp::Network, bind: SocketAddr) -> Config {
	let mut config = Config::default();
	config.latency = SRT_LATENCY;
	config.sim = Some(moq_srt::sim::Host {
		network: network.clone(),
		bind,
	});
	config
}

fn encryption(case: Case) -> Option<Encryption> {
	case.encrypted
		.then(|| Encryption::new(PASSPHRASE.parse().expect("passphrase")))
}

fn spawn_origin() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
	origin
}

/// The stream's path, which callers send as their resource.
fn path(stream: usize) -> moq_net::Path {
	moq_net::Path::new(&format!("stream{stream}")).expect("path")
}

/// Each 7-packet SRT payload of the clip with when it is due, from the first PCR.
fn paced() -> Vec<(Duration, &'static [u8])> {
	let mut first = None;
	let mut due = Duration::ZERO;
	CLIP.chunks(7 * 188)
		.map(|chunk| {
			for pkt in chunk.as_chunks::<188>().0 {
				if let Some(pcr) = pcr(pkt) {
					let first = *first.get_or_insert(pcr);
					due = Duration::from_nanos((pcr - first) * 1_000 / 27);
				}
			}
			(due, chunk)
		})
		.collect()
}

/// The PCR a packet's adaptation field carries, in 27 MHz ticks.
fn pcr(pkt: &[u8; 188]) -> Option<u64> {
	if pkt[3] & 0x20 == 0 || pkt[4] < 7 || pkt[5] & 0x10 == 0 {
		return None;
	}
	let base = (u64::from(pkt[6]) << 25)
		| (u64::from(pkt[7]) << 17)
		| (u64::from(pkt[8]) << 9)
		| (u64::from(pkt[9]) << 1)
		| (u64::from(pkt[10]) >> 7);
	Some(base * 300 + ((u64::from(pkt[10] & 0x01) << 8) | u64::from(pkt[11])))
}

/// Import the clip into `origin` at `path` as an encoder would send it, then finish it. It starts
/// once every caller has had [`SETUP`] to connect, so each export joins at the first group.
async fn publish(origin: origin::Producer, path: moq_net::Path) {
	let start = Instant::now().saturating_add(SETUP);
	let mut import = ts::Republish::new(
		origin,
		path,
		moq_net::Identity::random(),
		moq_mux::catalog::Config::default(),
	)
	.expect("republish");
	for (due, payload) in paced() {
		kio::clock::sleep_until(start.saturating_add(due)).await;
		assert!(
			import.decode_at(payload, None).expect("import").is_none(),
			"the clip never steps"
		);
	}
	let finished = import.finish().expect("finish");
	// Keep the finished broadcast up until every reader has its end.
	kio::clock::sleep(TIMEOUT).await;
	drop(finished);
}

/// Which end sends the media.
#[derive(Clone, Copy)]
enum Direction {
	/// Each caller publishes into the listener.
	Ingest,
	/// Each caller plays from the listener.
	Egress,
}

/// Run one case's streams in `direction`, reading every stream at its source and its
/// destination until both end.
async fn scenario(network: udp::Network, case: Case, direction: Direction) -> Outcomes {
	static RETRANSMITTED: Counter = Counter::new("retransmitted_packets");
	static DROPPED: Counter = Counter::new("dropped_packets");
	static JOINED_LATE: Counter = Counter::new("joined_late_groups");
	let before = moq_srt::sim::totals();

	let (source, destination) = (spawn_origin(), spawn_origin());
	let mut server = Server::bind(listener(), config(&network, listener()))
		.await
		.expect("bind");
	for stream in 0..case.streams {
		let (from, to) = match direction {
			Direction::Ingest => (caller(stream), listener()),
			Direction::Egress => (listener(), caller(stream)),
		};
		link(&network, case.profile, from, to);
		drop(kio::clock::sim::spawn(publish(source.clone(), path(stream))));
	}

	// The listener serves exactly the case's callers, each until its connection ends.
	let (consumer, producer) = (source.consume(), destination.clone());
	let serving = kio::clock::sim::spawn(async move {
		let mut served = Vec::new();
		for _ in 0..case.streams {
			let request = server.accept().await.expect("a request");
			let (consumer, producer) = (consumer.clone(), producer.clone());
			served.push(async move {
				match request {
					Request::Publish(publish) => {
						let path = moq_net::Path::new(publish.resource()).expect("path");
						let mut import = Import::new(&producer, path);
						import.encryption = encryption(case);
						import.ingest.linger = Duration::ZERO;
						publish.accept(import).await
					}
					Request::Play(play) => {
						let path = moq_net::Path::new(play.resource()).expect("path");
						let mut export = Export::new(&consumer, path);
						export.encryption = encryption(case);
						play.accept(export).await
					}
					_ => panic!("an unknown request"),
				}
				.expect("serve");
			});
		}
		join_all(served).await;
	});
	let calling = join_all((0..case.streams).map(|stream| {
		let client = Client::new(listener(), path(stream).as_str(), config(&network, caller(stream))).expect("client");
		let (consumer, producer) = (source.consume(), destination.clone());
		kio::clock::sim::spawn(async move {
			match direction {
				Direction::Ingest => {
					let mut export = Export::new(&consumer, path(stream));
					export.encryption = encryption(case);
					client.publish(export).await
				}
				Direction::Egress => {
					let mut import = Import::new(&producer, path(stream));
					import.encryption = encryption(case);
					import.ingest.linger = Duration::ZERO;
					client.pull(import).await
				}
			}
			.expect("call");
		})
	}));
	let reads = join_all((0..case.streams).map(|stream| {
		futures_util::future::join(
			read::<ts::Ext>(source.consume(), path(stream)),
			read::<ts::Ext>(destination.consume(), path(stream)),
		)
	}));

	// Every connection has ended, and counted its statistics, once both ends return.
	let (reads, served, called) = kio::clock::timeout(TIMEOUT, futures_util::future::join3(reads, serving, calling))
		.await
		.expect("the streams stalled");
	served.expect("the listener panicked");
	called.into_iter().for_each(|called| called.expect("a caller panicked"));
	let mut verified = Verified::default();
	for (stream, (sent, received)) in reads.iter().enumerate() {
		verify(&format!("stream {stream}"), sent, received, &mut verified);
	}
	let after = moq_srt::sim::totals();
	RETRANSMITTED.add(after.retransmitted - before.retransmitted);
	DROPPED.add(after.dropped - before.dropped);
	JOINED_LATE.add(verified.joined_late);
	Outcomes {
		delivery: verified.delivery,
		..Outcomes::default()
	}
}

#[swole::bench(args = cases(), setup = setup)]
fn srt_ingest(case: Case) {
	run(case.seed, async move |network| {
		(scenario(network, case, Direction::Ingest).await, ())
	})
}

#[swole::bench(args = cases(), setup = setup)]
fn srt_egress(case: Case) {
	run(case.seed, async move |network| {
		(scenario(network, case, Direction::Egress).await, ())
	})
}

fn main() {
	swole::main();
}
