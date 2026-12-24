//! moq-tokio's dial and accept paths end to end, on kio's simulator: a [`moq_tokio::Server`]
//! and its [`moq_tokio::Client`]s bind simulated hosts, so each call runs a whole scenario
//! (QUIC and TLS handshakes, the MoQ setup, and teardown) with no sockets and no host clock,
//! replaying exactly from one seed.
//!
//! - `accept`: a burst of clients, each on its own host, dial one server at once. Every
//!   session must open, then close once its client closes, before the call returns.
//! - `happy_eyeballs`: one client dials a list of addresses whose leading ones are
//!   blackholed, so the race stages an attempt per address before the last one connects.
//! - `goaway`: a publisher with live subscriptions on one server is redirected to another,
//!   which takes over while the first drains.
//!
//! Everything a call creates drops before it returns, so `retained_bytes` reads what a
//! closed session leaks.
//!
//! Run with `cargo bench -p moq-tokio --bench tokio_connect`.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

use std::{
	future::IntoFuture as _,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	time::Duration,
};

use futures::{StreamExt as _, channel::mpsc, stream::FuturesUnordered};
use moq_net::{Timescale, Timestamp, frame::Frame, origin, track};
use moq_tokio::quic::driver::sim::{Link, Network, Path};

/// Every call replays the same network.
const SEED: u64 = 1;
const PORT: u16 = 443;
/// The one-way latency of every path, so a handshake takes real round trips.
const LATENCY: Duration = Duration::from_millis(10);
/// How long a scenario may take, in simulated time, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(60);

fn server_addr(n: u16) -> SocketAddr {
	SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), PORT + n)
}

/// The `n`th client's host, each its own machine.
fn client_ip(n: usize) -> IpAddr {
	let n = u16::try_from(n).expect("client count");
	let [hi, lo] = n.to_be_bytes();
	IpAddr::V4(Ipv4Addr::new(10, 1, hi, lo))
}

/// A server identity for `localhost`, generated once per case rather than per call.
///
/// Also runs an empty simulation, so the simulator reads its environment settings here
/// rather than in a measured call.
fn identity() -> moq_tokio::tls::Serve {
	kio::clock::sim::run_seeded(SEED, async {});
	let _ = rind_rustls::default_provider().install_default();
	let mut listen = moq_tokio::tls::Listen::default();
	listen.generate = vec!["localhost".into()];
	listen.load().expect("generate identity")
}

/// Run `scenario` on a fresh simulator, failing if it stalls.
fn simulate<F: Future>(scenario: F) -> F::Output {
	kio::clock::sim::run_seeded(SEED, async {
		kio::clock::timeout(TIMEOUT, scenario)
			.await
			.expect("the scenario stalled")
	})
}

/// Give every path between `client` and `servers` [`LATENCY`] each way.
fn paths(network: &Network, client: SocketAddr, servers: &[SocketAddr]) {
	for &server in servers {
		let path = Path {
			latency: LATENCY,
			link: Link::default(),
		};
		network.path(client, server, |p| *p = path.clone());
		network.path(server, client, |p| *p = path);
	}
}

/// A server accepting on a simulated host, handing over each session it accepts.
struct Server {
	fingerprints: Vec<String>,
	origin: origin::Producer,
	sessions: mpsc::UnboundedReceiver<moq_net::Session>,
}

impl Server {
	async fn start(network: &Network, addr: SocketAddr, tls: moq_tokio::tls::Serve) -> Self {
		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
		config.tls = Some(tls);
		config.sim = Some(network.host(addr.ip()));
		let mut listener = config.init().expect("init server").listen().await.expect("listen");
		let fingerprints = listener.certificates().fingerprints();

		let origin = moq_tokio::origin::spawn();
		let (accepted, sessions) = mpsc::unbounded();
		let subscriber = origin.clone();
		// Each request finishes its setup on its own task, so a burst is accepted concurrently.
		drop(kio::clock::sim::spawn(async move {
			while let Ok(request) = listener.accept().await {
				let accepted = accepted.clone();
				let request = request.with_subscriber(subscriber.clone());
				drop(kio::clock::sim::spawn(async move {
					let session = request.ok().await.expect("server session");
					let _ = accepted.unbounded_send(session);
				}));
			}
		}));
		Self {
			fingerprints,
			origin,
			sessions,
		}
	}

	async fn session(&mut self) -> moq_net::Session {
		self.sessions.next().await.expect("the server stopped")
	}
}

/// A client on `ip` trusting `fingerprints`.
fn client(network: &Network, ip: IpAddr, fingerprints: &[String]) -> moq_tokio::client::Config {
	let mut config = moq_tokio::client::Config::default();
	config.connect.bind = Some(SocketAddr::new(ip, 4433));
	config.connect.tls.fingerprint = fingerprints.to_vec();
	config.sim = Some(moq_tokio::client::Sim::Host(network.host(ip)));
	config
}

mod accept {
	use super::*;
	use swole::bench;

	/// Concurrent handshakes per call.
	const CLIENTS: [usize; 3] = [1, 16, 64];

	struct Burst {
		clients: usize,
		tls: moq_tokio::tls::Serve,
	}

	fn case(clients: usize) -> Burst {
		Burst {
			clients,
			tls: identity(),
		}
	}

	/// `clients` clients dial one server at once; every session opens, then closes cleanly.
	#[bench(args = CLIENTS, setup = case, items = |clients| clients)]
	fn burst(burst: &Burst) {
		simulate(async {
			let network = Network::new(SEED);
			let addr = server_addr(0);
			let mut server = Server::start(&network, addr, burst.tls.clone()).await;

			let mut dials: FuturesUnordered<_> = (0..burst.clients)
				.map(|n| {
					let ip = client_ip(n);
					paths(&network, SocketAddr::new(ip, 4433), &[addr]);
					let client = client(&network, ip, &server.fingerprints).init().expect("init client");
					let url: url::Url = format!("moqt://localhost:{PORT}/").parse().unwrap();
					let addr = moq_tokio::connect::Addr::pinned(url, [addr]).expect("pinned");
					client.connect(addr).into_future()
				})
				.collect();
			let mut connections = Vec::with_capacity(burst.clients);
			while let Some(connection) = dials.next().await {
				connections.push(connection.expect("dial"));
			}
			let mut sessions = Vec::with_capacity(burst.clients);
			for _ in 0..burst.clients {
				sessions.push(server.session().await);
			}

			for connection in connections {
				connection.close().await.expect("close");
			}
			for session in sessions {
				session.closed().await;
			}
		});
	}
}

mod happy_eyeballs {
	use super::*;
	use swole::bench;

	/// Addresses per dial, every one but the last blackholed.
	const CANDIDATES: [usize; 3] = [2, 8, 16];
	/// The stagger between attempts, connect's default.
	const RACE: Duration = Duration::from_millis(250);

	struct Race {
		candidates: usize,
		tls: moq_tokio::tls::Serve,
	}

	fn race(candidates: usize) -> Race {
		Race {
			candidates,
			tls: identity(),
		}
	}

	/// Dial `candidates` addresses where only the last answers: the race stages an attempt on
	/// each blackholed one in turn, then connects on the last and abandons the rest.
	#[bench(args = CANDIDATES, setup = race, items = |candidates| candidates)]
	fn blackholed(race: &Race) {
		simulate(async {
			let network = Network::new(SEED);
			// Nobody binds the leading addresses, so the simulator drops what reaches them.
			let addrs: Vec<SocketAddr> = (1..=race.candidates).map(|n| server_addr(n as u16)).collect();
			let live = *addrs.last().expect("a candidate");
			let mut server = Server::start(&network, live, race.tls.clone()).await;

			let ip = client_ip(0);
			paths(&network, SocketAddr::new(ip, 4433), &addrs);
			let client = client(&network, ip, &server.fingerprints).init().expect("init client");
			let url: url::Url = format!("moqt://localhost:{PORT}/").parse().unwrap();
			let addr = moq_tokio::connect::Addr::pinned(url, addrs).expect("pinned");

			let start = kio::clock::now();
			let connection = client.connect(addr).await.expect("dial");
			let elapsed = kio::clock::now() - start;
			let staged = RACE * (race.candidates as u32 - 1);
			assert!(
				elapsed >= staged && elapsed < staged + RACE,
				"connected after {elapsed:?}, expected the last attempt to start at {staged:?}"
			);
			assert_eq!(connection.connects(), 1);
			let session = server.session().await;

			connection.close().await.expect("close");
			session.closed().await;
		});
	}
}

mod goaway {
	use super::*;
	use swole::bench;

	/// Tracks the publisher serves live through the handover.
	const TRACKS: [usize; 2] = [1, 8];
	/// One group per track every interval, through the whole call.
	const INTERVAL: Duration = Duration::from_millis(20);
	const FRAME: usize = 1_000;
	/// How long the first server serves before redirecting.
	const LIFE: Duration = Duration::from_millis(200);

	struct Handover {
		tracks: usize,
		tls: moq_tokio::tls::Serve,
	}

	fn handover(tracks: usize) -> Handover {
		Handover {
			tracks,
			tls: identity(),
		}
	}

	/// A publisher serving `tracks` live tracks to a viewer on server A is redirected to server
	/// B. The call ends once B's viewer reads a group of every track and A's session closed.
	#[bench(args = TRACKS, setup = handover, items = |tracks| tracks)]
	fn redirect(handover: &Handover) {
		simulate(async {
			let network = Network::new(SEED);
			let (a, b) = (server_addr(0), server_addr(1));
			let mut server_a = Server::start(&network, a, handover.tls.clone()).await;
			let mut server_b = Server::start(&network, b, handover.tls.clone()).await;

			let origin = moq_tokio::origin::spawn();
			let route = origin.route("live", origin::RouteOptions::default()).expect("route");
			let tracks: Vec<track::Producer> = (0..handover.tracks)
				.map(|n| {
					route
						.broadcast()
						.create_track(
							format!("{n}"),
							track::Info::default()
								.with_timescale(Timescale::MILLI)
								.with_max_age(None),
						)
						.expect("track")
				})
				.collect();
			route.announce().expect("announce");

			let ip = client_ip(0);
			paths(&network, SocketAddr::new(ip, 4433), &[a, b]);
			let client = client(&network, ip, &server_a.fingerprints)
				.init()
				.expect("init client")
				.with_publisher(&origin);
			let url: url::Url = format!("moqt://{a}/").parse().unwrap();
			let connecting = client.connect(url);

			let publish = async {
				let mut millis = 0;
				loop {
					let timestamp = Timestamp::from_millis(millis).unwrap();
					for track in &tracks {
						let group = track
							.append_group(Frame::new(timestamp, vec![0; FRAME]))
							.expect("group");
						group.finish().expect("finish");
					}
					millis += INTERVAL.as_millis() as u64;
					kio::clock::sleep(INTERVAL).await;
				}
			};

			let handover = async {
				let connection = connecting.await.expect("dial");
				let session_a = server_a.session().await;
				let viewing_a = subscribe(&server_a.origin, tracks.len()).await;
				kio::clock::sleep(LIFE).await;

				session_a
					.goaway(moq_net::goaway::Goaway::redirect(format!("moqt://{b}/")))
					.expect("goaway");
				let _session_b = server_b.session().await;
				let viewing_b = subscribe(&server_b.origin, tracks.len()).await;
				// A drains once its subscriptions end, which the viewer leaving does.
				drop(viewing_a);
				session_a.closed().await;
				assert_eq!(connection.connects(), 2);

				drop(viewing_b);
				connection.close().await.expect("close");
			};

			futures::select_biased! {
				() = futures::FutureExt::fuse(handover) => {}
				() = futures::FutureExt::fuse(publish) => unreachable!(),
			}
		});
	}

	/// Subscribe to every track through `origin`, returning once each delivered a group.
	async fn subscribe(origin: &origin::Producer, tracks: usize) -> Vec<track::Subscriber> {
		let remote = origin.consume().request("live", None).await.expect("broadcast");
		let mut subscribers = Vec::with_capacity(tracks);
		for n in 0..tracks {
			let mut subscriber = remote
				.track(&format!("{n}"))
				.expect("track")
				.subscribe(None)
				.await
				.expect("subscribe");
			let mut group = subscriber.recv_group().await.expect("recv").expect("a group");
			let frame = group.read_frame().await.expect("read").expect("a frame");
			assert_eq!(frame.payload.len(), FRAME);
			subscribers.push(subscriber);
		}
		subscribers
	}
}

fn main() {
	swole::main();
}
