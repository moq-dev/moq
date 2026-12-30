//! `just bench -- -p moq-relay --bench activity`. The current-thread runtime
//! parks all network drivers after setup. Admission measures registering and
//! dropping a new request while another thread continuously takes snapshots.
//! Set `ACTIVITY_PUBLISHERS` to measure a single fleet size.

use std::hint::black_box;
use std::sync::mpsc;
use std::thread;

use moq_auth::{Grant, Prefixes, Request, Transport, lease};
use moq_net::{Path, origin, transport::memory};
use moq_relay::{
	Config, Relay,
	auth::Lease,
	session::{Registry, activity},
};
use swole::bench;

const MATCHING: usize = 100;
const ROOTS: usize = 1_000;

#[derive(Clone, Copy)]
struct Case {
	total: usize,
	scoped: bool,
}

impl std::fmt::Display for Case {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		write!(f, "{}/{}", if self.scoped { "prefix" } else { "full" }, self.total)
	}
}

fn cases() -> Vec<Case> {
	// Keep the debug harness check small while exercising every grant root.
	let totals = match std::env::var_os("ACTIVITY_PUBLISHERS") {
		Some(value) => {
			let total = value
				.to_str()
				.unwrap()
				.parse()
				.expect("ACTIVITY_PUBLISHERS must be a publisher count");
			assert!(total >= MATCHING + ROOTS - 1, "each root needs a publisher");
			vec![total]
		}
		None if cfg!(debug_assertions) => vec![ROOTS + MATCHING],
		None => vec![10_000, 100_000],
	};
	totals
		.into_iter()
		.flat_map(|total| [false, true].map(|scoped| Case { total, scoped }))
		.collect()
}

struct Fleet {
	handle: activity::Handle,
	case: Case,
	registry: Registry,
	_runtime: tokio::runtime::Runtime,
	_relay: Relay,
	_live: Vec<(moq_net::Session, origin::Producer, origin::Route)>,
}

impl Case {
	fn collect(self, handle: &mut activity::Handle) -> activity::Snapshot {
		if self.scoped {
			handle.snapshot_prefix(&Path::from_static("0"))
		} else {
			handle.snapshot()
		}
	}
}

fn fleet(case: Case) -> Fleet {
	moq_tokio::crypto::install_default();
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap();
	// Keep earlier publishers idle while the remaining handshakes run.
	let _clock = kio::clock::Manual::new().install(runtime.handle());
	let (relay, handle, live) = runtime.block_on(async {
		let mut config = Config::default();
		config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.config.tls.generate = vec!["localhost".into()];
		let relay = Relay::load(config).await.unwrap().with_signals(false);
		let mut handle = relay.activity();
		let mut live = Vec::with_capacity(case.total);
		for i in 0..case.total {
			let root = if i < MATCHING {
				0
			} else {
				1 + (i - MATCHING) % (ROOTS - 1)
			};
			let path = format!("/{root}");
			let mut request = relay.auth().request(Transport::Tcp, &path);
			request.role = Some(moq_auth::Role::Publisher);
			let grant = Grant::new(Prefixes::all(), Prefixes::new());
			let lease = Lease::new(&path, lease::Consumer::fixed(grant)).unwrap();
			let registration = relay.sessions().register(request);
			let source = moq_tokio::origin::spawn();
			let route = source.route(i.to_string(), Default::default()).unwrap();
			let mut config = memory::Config::default();
			config.protocol = Some(moq_net::ALPNS[0].to_string());
			let (client, server) = memory::pair(config);
			let now = moq_net::clock::Instant::now();
			let dial = moq_net::Client::new().with_publisher(&source);
			let accept = moq_net::Server::new().with_subscriber(relay.cluster().publisher(lease.granted()).unwrap());
			// Lite can return the client before the server finishes SETUP.
			let dialing = async {
				let (client, driver) = dial.connect(now, client).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				client
			};
			let (client, server) = tokio::join!(dialing, accept.accept(now, server));
			let (server, driver) = server.unwrap();
			tokio::spawn(moq_net::clock::run(driver));
			tokio::spawn(moq_relay::supervise(
				server,
				lease,
				relay.shutdown().serve(),
				Some(registration),
			));
			let absolute = Path::new(&format!("{root}/{i}")).unwrap();
			while handle.routes(&absolute).selected.is_none() {
				assert!(handle.changed().await);
			}
			live.push((client, source, route));
		}
		(relay, handle, live)
	});
	let mut fleet = Fleet {
		handle,
		case,
		registry: relay.sessions().clone(),
		_runtime: runtime,
		_relay: relay,
		_live: live,
	};
	let snapshot = fleet.case.collect(&mut fleet.handle);
	let expected = if case.scoped { MATCHING } else { case.total };
	assert_eq!(snapshot.connections.len(), expected);
	assert_eq!(snapshot.routes.len(), expected);
	fleet
}

#[bench(args = cases(), setup = fleet)]
fn collection(fleet: &mut Fleet) {
	black_box(fleet.case.collect(&mut fleet.handle));
}

struct Admission {
	stop: mpsc::Sender<()>,
	reader: Option<thread::JoinHandle<()>>,
	fleet: Fleet,
}

impl Drop for Admission {
	fn drop(&mut self) {
		self.stop.send(()).unwrap();
		self.reader.take().unwrap().join().unwrap();
	}
}

fn admission(case: Case) -> Admission {
	let fleet = fleet(case);
	let mut handle = fleet.handle.clone();
	let (stop, done) = mpsc::channel();
	let (started, ready) = mpsc::sync_channel(0);
	let reader = thread::spawn(move || {
		started.send(()).unwrap();
		while let Err(mpsc::TryRecvError::Empty) = done.try_recv() {
			black_box(case.collect(&mut handle));
		}
	});
	ready.recv().unwrap();
	Admission {
		stop,
		reader: Some(reader),
		fleet,
	}
}

#[bench(args = cases(), setup = admission)]
fn register(admission: &Admission) {
	let request = Request::new("bench", Transport::Tcp, "/new");
	black_box(admission.fleet.registry.register(request));
}

fn main() {
	swole::main();
}
