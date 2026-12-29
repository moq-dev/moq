//! A relay on sockets its embedder bound ([`Relay::builder`]), each served in place of
//! binding the configured address.

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::time::Duration;

use moq_relay::{Builder, Config, Relay};

use crate::{certificate, client, signed_client};

/// Only a hang reaches it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Admits everyone with a generated certificate, on no address of its own.
fn config() -> Config {
	let mut config = crate::relay_config();
	config.listen.config.tls.generate = vec!["localhost".into()];
	config.auth.public = vec![moq_auth::Prefix::all()];
	config
}

fn any() -> SocketAddr {
	"127.0.0.1:0".parse().unwrap()
}

fn udp() -> (UdpSocket, SocketAddr) {
	let socket = UdpSocket::bind(any()).unwrap();
	let addr = socket.local_addr().unwrap();
	(socket, addr)
}

fn tcp() -> (TcpListener, SocketAddr) {
	let listener = TcpListener::bind(any()).unwrap();
	let addr = listener.local_addr().unwrap();
	(listener, addr)
}

async fn load(builder: Builder) -> Relay {
	builder.load().await.expect("load relay").with_signals(false)
}

async fn refused(builder: Builder, needles: &[&str]) {
	let err = builder.load().await.err().expect("refused");
	for needle in needles {
		assert!(format!("{err:#}").contains(needle), "missing {needle:?} from {err:#}");
	}
}

async fn connect(client: moq_tokio::Client, url: &str) -> moq_tokio::Connection {
	kio::clock::timeout(
		TIMEOUT,
		client.with_reconnect(false).connect(url.parse::<url::Url>().unwrap()),
	)
	.await
	.unwrap_or_else(|_| panic!("connect timeout: {url}"))
	.unwrap_or_else(|err| panic!("{url}: {err}"))
}

/// The status line of a plain HTTP request.
async fn status(addr: SocketAddr, path: &str) -> String {
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
	let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
	stream.write_all(request.as_bytes()).await.unwrap();
	let mut response = String::new();
	kio::clock::timeout(TIMEOUT, stream.read_to_string(&mut response))
		.await
		.expect("response timeout")
		.unwrap();
	response.lines().next().unwrap_or_default().to_string()
}

/// One socket for each datagram and web listener. `listen.bind` is unset, which still
/// serves QUIC, and the default `runtime.workers` settles on the shared runtime.
#[tokio::test]
async fn single_sockets_serve_quic_the_cluster_and_the_web() {
	kio::clock::host_time(); // real sockets
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let (root, peer_cert, peer_key) = signed_client(dir.path());

	let mut config = config();
	assert!(config.listen.config.bind.is_none());
	// A client CA needs someone to grant what it verifies, here the test.
	config.auth.public.clear();
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec![cert];
	config.cluster.listen.key = vec![key];
	config.cluster.listen.root = vec![root];
	config.web.http.listen = Some(any());
	config.web.https.listen = Some(any());
	config.internal.listen = Some(any());

	let ((quic, quic_addr), (cluster, cluster_addr)) = (udp(), udp());
	let ((http, http_addr), (https, https_addr), (internal, internal_addr)) = (tcp(), tcp(), tcp());
	let mut relay = load(
		Relay::builder(config)
			.with_quic_socket(quic)
			.with_cluster_socket(cluster)
			.with_http_socket(http)
			.with_https_socket(https)
			.with_internal_socket(internal),
	)
	.await;
	assert_eq!(relay.config().runtime.workers, moq_relay::runtime::Workers::Shared);
	assert_eq!(relay.quic_addr(), Some(quic_addr));
	assert_eq!(relay.cluster_addr(), Some(cluster_addr));
	assert_eq!(relay.web_addrs().http, Some(http_addr));
	assert_eq!(relay.web_addrs().https, Some(https_addr));

	let mut admissions = relay.admissions().unwrap();
	tokio::spawn(async move {
		while let Some(admission) = admissions.next().await {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = admission.request.tls.is_some().then_some(moq_auth::Link::Peer);
			admission.grant(moq_auth::lease::Consumer::fixed(grant));
		}
	});
	let running = tokio::spawn(relay.run());
	let _quic = connect(client(), &format!("https://{quic_addr}/quic")).await;
	let _wss = connect(client(), &format!("wss://{https_addr}/wss")).await;

	let mut peer = moq_tokio::connect::Config::default();
	peer.tls.insecure = Some(true);
	peer.tls.cert = Some(peer_cert);
	peer.tls.key = Some(peer_key);
	peer.bind = Some("127.0.0.1:0".parse().unwrap());
	let _peer = connect(
		peer.init(Default::default()).unwrap(),
		&format!("moql://{cluster_addr}/"),
	)
	.await;

	assert!(status(http_addr, "/health").await.contains("200"));
	assert!(status(internal_addr, "/health").await.contains("200"));
	running.abort();
	let _ = running.await;
}

/// The stream listeners, whose Unix path keeps its owner's mode and outlives the relay.
#[cfg(unix)]
#[tokio::test]
async fn stream_sockets_are_served_and_the_unix_path_is_kept() {
	use std::os::unix::fs::PermissionsExt as _;

	kio::clock::host_time(); // real sockets
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("relay.sock");
	let unix = std::os::unix::net::UnixListener::bind(&path).unwrap();
	let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
	let (tcp, addr) = tcp();

	let mut config = config();
	config.listen.config.tls = Default::default();
	config.listen.config.tcp.bind = Some(any());
	config.listen.config.unix.bind = Some(path.clone());
	let relay = load(Relay::builder(config).with_tcp_socket(tcp).with_unix_socket(unix)).await;
	assert_eq!(relay.quic_addr(), None);
	assert_eq!(relay.tcp_addr(), Some(addr));

	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());
	let tcp = connect(client(), &format!("tcp://{addr}/")).await;
	let unix = connect(client(), &format!("unix://{}", path.display())).await;
	drop((tcp, unix));
	trigger.start();
	kio::clock::timeout(TIMEOUT, running)
		.await
		.expect("drain")
		.unwrap()
		.unwrap();
	assert_eq!(mode(), 0o600, "the relay changed the mode its embedder set");
	assert!(path.exists(), "the relay unlinked a path it did not bind");
}

/// A socket no listener takes fails the load instead of being dropped.
#[tokio::test]
async fn a_socket_for_a_disabled_listener_is_refused() {
	moq_tokio::crypto::install_default();
	let mut quic = config();
	quic.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	quic.runtime.workers = moq_relay::runtime::Workers::Shared;

	let mut stream_only = config();
	stream_only.listen.config.tcp.bind = Some(any());
	refused(
		Relay::builder(stream_only).with_quic_socket(udp().0),
		&["not enabled", "with_quic_socket", "--listen"],
	)
	.await;

	type Set = fn(Builder) -> Builder;
	let cases: [(&str, &str, Set); 5] = [
		("with_cluster_socket", "--cluster-listen", |relay| {
			relay.with_cluster_socket(udp().0)
		}),
		("with_tcp_socket", "--listen-tcp-bind", |relay| {
			relay.with_tcp_socket(tcp().0)
		}),
		("with_http_socket", "--web-http-listen", |relay| {
			relay.with_http_socket(tcp().0)
		}),
		("with_https_socket", "--web-https-listen", |relay| {
			relay.with_https_socket(tcp().0)
		}),
		("with_internal_socket", "--internal-listen", |relay| {
			relay.with_internal_socket(tcp().0)
		}),
	];
	for (method, flag, set) in cases {
		refused(set(Relay::builder(quic.clone())), &["not enabled", method, flag]).await;
	}
}

/// Worker sockets, which only Linux spreads a port over.
#[cfg(target_os = "linux")]
mod workers {
	use std::num::NonZeroU16;
	use std::sync::{Arc, Mutex};

	use moq_relay::{Cids, RandomConnectionIdGenerator, runtime::Workers};

	use super::*;
	use crate::next_update;

	const WORKERS: u16 = 2;

	/// Sockets steered by the embedder's own filter, which reads the slot that its generators
	/// put in each connection ID. The relay sees plain sockets.
	struct Steered {
		sockets: Vec<UdpSocket>,
		cids: Cids,
		/// The worker each generator was built for.
		built: Arc<Mutex<Vec<u16>>>,
		addr: SocketAddr,
	}

	fn steered() -> Steered {
		let mut group = kuic_sock::shard::bind(any(), NonZeroU16::new(WORKERS).unwrap()).unwrap();
		let addr = group.addr();
		let (mut sockets, mut shards) = (Vec::new(), Vec::new());
		while let Some(member) = group.member().unwrap() {
			shards.push(member.shard());
			sockets.push(member.into_inner());
		}
		let built = Arc::new(Mutex::new(Vec::new()));
		let record = built.clone();
		let cids = Cids::new(move |worker, shard| {
			assert!(shard.is_none(), "the relay cannot know how these sockets are steered");
			record.lock().unwrap().push(worker);
			let shard = &shards[usize::from(worker)];
			let mut cids = RandomConnectionIdGenerator::default();
			cids.set_shard(shard.index(), shard.count(), shard.handoff());
			Arc::new(cids)
		});
		Steered {
			sockets,
			cids,
			built,
			addr,
		}
	}

	/// Every session's announcements cross the workers, which a misrouted connection
	/// would never see.
	async fn serves(config: Config) {
		let Steered {
			sockets,
			cids,
			built,
			addr,
		} = steered();
		let relay = load(
			Relay::builder(config)
				.with_quic_worker_sockets(sockets)
				.with_listen_cids(cids),
		)
		.await;
		assert_eq!(
			relay.config().runtime.workers,
			Workers::Count(NonZeroU16::new(WORKERS).unwrap())
		);
		assert_eq!(relay.quic_addr(), Some(addr));

		let ready = relay.ready();
		let running = tokio::spawn(relay.run());
		ready.wait().await.expect("relay ready");
		let mut built = built.lock().unwrap().clone();
		built.sort_unstable();
		assert_eq!(built, (0..WORKERS).collect::<Vec<_>>(), "one generator per worker");

		let origin = moq_tokio::origin::spawn();
		let _broadcast = origin
			.route("test", moq_net::origin::RouteOptions::default())
			.expect("create broadcast");
		let _publisher = connect(client().with_publisher(&origin), &format!("https://{addr}/supplied")).await;
		for index in 0..8 {
			let origin = moq_tokio::origin::spawn();
			let mut announced = origin.consume().routes();
			let scheme = if index % 2 == 0 { "https" } else { "moql" };
			let _subscriber = connect(client().with_subscriber(origin), &format!("{scheme}://{addr}/supplied")).await;
			let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
				.await
				.unwrap_or_else(|_| panic!("subscriber {index} announcement timeout"))
				.expect("origin closed");
			assert_eq!(update.prefix.as_str(), "test");
			assert!(active);
		}
		assert!(!running.is_finished(), "a QUIC worker stopped while serving");
		running.abort();
		let _ = running.await;
	}

	/// The sockets set the count unless one is given, and serve QUIC beside a TCP listener
	/// even without `listen.bind`.
	#[tokio::test]
	async fn tokio_workers_serve_the_supplied_sockets() {
		moq_tokio::crypto::install_default();
		let mut counted = config();
		counted.runtime.workers = Workers::Count(NonZeroU16::new(WORKERS).unwrap());
		counted.listen.config.tcp.bind = Some(any());
		serves(counted).await;

		for workers in [Workers::Auto, Workers::Shared] {
			let mut config = config();
			config.runtime.workers = workers;
			serves(config).await;
		}
	}

	/// The io_uring workers take their address from the sockets, so need no `listen.bind`.
	#[cfg(uring)]
	#[tokio::test]
	async fn uring_workers_serve_the_supplied_sockets() {
		moq_tokio::crypto::install_default();
		if !crate::runtime_uring::supported() {
			return;
		}
		for workers in [Workers::Auto, Workers::Shared] {
			let mut config = config();
			config.runtime.workers = workers;
			config.runtime.io_uring = Some(true);
			serves(config).await;
		}
	}

	/// Sockets that could not form one steered group are refused by both runtimes.
	#[tokio::test]
	async fn mismatched_worker_sockets_are_refused() {
		moq_tokio::crypto::install_default();
		let io_uring = if cfg!(uring) { &[false, true][..] } else { &[false] };
		for &io_uring in io_uring {
			let mut config = config();
			config.runtime.io_uring = Some(io_uring);
			let apart = vec![udp().0, udp().0];
			refused(
				Relay::builder(config.clone())
					.with_quic_worker_sockets(apart)
					.with_listen_cids(steered().cids),
				&["worker 1's socket is bound to"],
			)
			.await;

			let shared: Arc<dyn moq_relay::CidGenerator> = Arc::new(RandomConnectionIdGenerator::default());
			refused(
				Relay::builder(config)
					.with_quic_worker_sockets(steered().sockets)
					.with_listen_cids(shared),
				&["generator of its own"],
			)
			.await;
		}
	}
}
