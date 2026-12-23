use rind_rustls::default_provider;

use std::{
	future::Future,
	io::{self, IoSliceMut},
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
	num::NonZeroU64,
	pin::pin,
	str,
	sync::{
		Arc, Condvar, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	task::{Context, Poll, Waker},
};

use crate::quic::driver::Duration;
use crate::quic::driver::runtime::{AsyncUdpSocket, wrap_udp_socket};
use bytes::{Buf, Bytes};
use kio::clock::{sleep, timeout};
use kuic::RandomConnectionIdGenerator;
use kuic_sock::udp::RecvMeta;
use rand::{Rng, SeedableRng, rngs::StdRng};
use rustls::{
	RootCertStore,
	pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use tokio::{
	join,
	runtime::{Builder, Runtime},
};
use tracing::instrument::Instrument as _;
use tracing::{error_span, info};
use tracing_subscriber::EnvFilter;

use super::{
	VarInt, client,
	connection::Connection,
	endpoint::{self, Endpoint},
	recv, send, server, transport,
};

/// Nobody answers the dial, so only the handshake timer can end it.
#[tokio::test]
async fn handshake_timeout() {
	let _guard = subscribe();
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let client = client_endpoint(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
	let peer = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();

	let roots = EndpointFactory::new().roots();

	let mut client_config = client::Config::with_root_certificates(roots).unwrap();
	// Make the configured deadline longer than the three-probe minimum at the initial RTT.
	const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
	client_config.transport.handshake_timeout = HANDSHAKE_TIMEOUT;

	let mut connecting = pin!(
		client
			.connect(&client_config, peer.local_addr().unwrap(), "localhost")
			.unwrap()
	);
	// Keep time at zero until the first Initial arms the handshake timer.
	handshake_watchdog(peer.recv_from(&mut [0; 2048])).await.unwrap();
	let tick = Duration::from_millis(1);
	clock.advance(HANDSHAKE_TIMEOUT - tick).unwrap();
	tokio::task::yield_now().await;
	assert!(futures::poll!(&mut connecting).is_pending());
	clock.advance(tick).unwrap();
	match handshake_watchdog(connecting).await {
		Err(crate::quic::driver::connection::Error::HandshakeTimeout) => {}
		Err(e) => panic!("unexpected error: {e:?}"),
		Ok(_) => panic!("unexpected success"),
	}
}

#[tokio::test]
async fn close_endpoint() {
	let _guard = subscribe();

	let roots = EndpointFactory::new().roots();

	let endpoint = client_endpoint(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
	endpoint.set_default_client_config(client::Config::with_root_certificates(roots).unwrap());

	let conn = endpoint
		.dial(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234), "localhost")
		.unwrap();

	tokio::spawn(crate::runtime::boxed(async move {
		let _ = conn.await;
	}));

	let conn = endpoint
		.dial(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234), "localhost")
		.unwrap();
	drop(endpoint.close(0u32.into(), ""));
	match conn.await {
		Err(crate::quic::driver::connection::Error::LocallyClosed { .. }) => (),
		Err(e) => panic!("unexpected error: {e}"),
		Ok(_) => {
			panic!("unexpected success");
		}
	}
}

/// A driver panic wakes the handshake it was driving instead of leaving it pending forever.
///
/// The waiter panics on the poisoned state, for its owner to isolate (as `Server` does per handshake).
#[tokio::test]
async fn driver_panic_fails_connecting() {
	let _guard = subscribe();

	let roots = EndpointFactory::new().roots();

	let endpoint = client_endpoint(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
	endpoint.set_default_client_config(client::Config::with_root_certificates(roots).unwrap());

	// Nothing answers here, and the dead driver can't time the handshake out.
	let connecting = endpoint
		.dial(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234), "localhost")
		.unwrap();
	connecting.poison();

	// The waiter wakes into the poisoned state and panics there, and dropping it doesn't abort.
	let woken = timeout(Duration::from_secs(5), crate::panic::isolate(connecting)).await;
	assert!(matches!(woken, Ok(None)), "the handshake waiter hung");
}

#[test]
fn local_addr() {
	kio::clock::host_time();
	let socket = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
	let addr = socket.local_addr().unwrap();
	let runtime = rt_basic();
	let ep = {
		let _guard = runtime.enter();
		Endpoint::new(endpoint::Config::default(), socket).unwrap()
	};
	assert_eq!(addr, ep.local_addr());
}

#[test]
fn read_after_close() {
	let _guard = subscribe();
	let runtime = rt_basic();
	let endpoint = {
		let _guard = runtime.enter();
		endpoint()
	};

	const MSG: &[u8] = b"goodbye!";
	let endpoint2 = endpoint.clone();
	runtime.spawn(async move {
		let new_conn = endpoint2
			.accept()
			.await
			.expect("endpoint")
			.accept()
			.expect("accept")
			.await
			.expect("connection");
		let mut s = new_conn.open_uni(Default::default()).await.unwrap();
		s.write_all(MSG).await.unwrap();
		let s = s.finish();
		// Wait for the stream to be closed, one way or another.
		_ = s.closed().await;
	});
	runtime.block_on(async move {
		let new_conn = endpoint
			.dial(endpoint.local_addr(), "localhost")
			.unwrap()
			.await
			.expect("connect");
		// The peer closes once its stream is acknowledged; read only after that close.
		let _ = wait_closed(&new_conn).await;
		let mut stream = new_conn.accept_uni().await.expect("incoming streams");
		let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
		assert_eq!(msg, MSG);
	});
}

#[tokio::test]
async fn ip_blocking() {
	let _guard = subscribe();
	let endpoint_factory = EndpointFactory::new();
	let client_1 = endpoint_factory.endpoint();
	let client_1_addr = client_1.local_addr();
	let client_2 = endpoint_factory.endpoint();
	let server = endpoint_factory.endpoint();
	let server_addr = server.local_addr();
	let server_task = tokio::spawn(crate::runtime::boxed(async move {
		loop {
			let accepting = server.accept().await.unwrap();
			if accepting.remote_address() == client_1_addr {
				accepting.refuse();
			} else if let Some(accepting) = accepting.validate_address() {
				accepting.accept().expect("accept").await.expect("connection");
			}
		}
	}));
	tokio::join!(
		async move {
			let e = client_1
				.dial(server_addr, "localhost")
				.unwrap()
				.await
				.expect_err("server should have blocked this");
			assert!(
				matches!(e, crate::quic::driver::connection::Error::ConnectionClosed(_)),
				"wrong error"
			);
		},
		async move {
			client_2.dial(server_addr, "localhost").unwrap().await.expect("connect");
		}
	);
	server_task.abort();
}

/// Construct an endpoint suitable for connecting to itself
fn endpoint() -> Endpoint {
	EndpointFactory::new().endpoint()
}

/// A dial-only endpoint on `addr`, dual-stack when the platform allows it for an IPv6 wildcard
fn client_endpoint(addr: SocketAddr) -> Result<Endpoint, endpoint::Error> {
	Endpoint::new(endpoint::Config::default(), bind(addr)?)
}

/// An endpoint serving `config` on `addr`, dual-stack as [`client_endpoint`]
fn server_endpoint(config: server::Config, addr: SocketAddr) -> Result<Endpoint, endpoint::Error> {
	Endpoint::new(endpoint::Config::default().with_server(config), bind(addr)?)
}

fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
	// Real sockets run host timers.
	kio::clock::host_time();
	kuic_sock::bind::udp(kuic_sock::bind::Udp::new(addr))
}

fn endpoint_with_config(transport_config: transport::Config) -> Endpoint {
	EndpointFactory::new().endpoint_with_config(transport_config)
}

/// Constructs endpoints suitable for connecting to themselves and each other
struct EndpointFactory {
	cert: rcgen::CertifiedKey<rind_rcgen::KeyPair>,
	endpoint_config: endpoint::Config,
}

impl EndpointFactory {
	fn new() -> Self {
		// Real sockets run host timers.
		kio::clock::host_time();
		Self {
			cert: (|| -> std::result::Result<_, rcgen::Error> {
				let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
				let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
				params.serial_number = Some(1u64.into());
				let cert = params.self_signed(&signing_key)?;
				Ok(rcgen::CertifiedKey { cert, signing_key })
			})()
			.unwrap(),
			endpoint_config: endpoint::Config::default(),
		}
	}

	fn endpoint(&self) -> Endpoint {
		self.endpoint_with_config(transport::Config::default())
	}

	fn server_config(&self, transport_config: transport::Config) -> server::Config {
		let key = PrivateKeyDer::Pkcs8(self.cert.signing_key.serialize_der().into());
		let mut server_config =
			crate::quic::driver::server::Config::with_single_cert(vec![self.cert.cert.der().clone()], key).unwrap();
		server_config.transport = transport_config;
		server_config
	}

	fn roots(&self) -> Arc<RootCertStore> {
		let mut roots = RootCertStore::empty();
		roots.add(self.cert.cert.der().clone()).unwrap();
		Arc::new(roots)
	}

	fn endpoint_with_config(&self, transport_config: transport::Config) -> Endpoint {
		let server_config = self.server_config(transport_config.clone());

		let endpoint = Endpoint::new(
			self.endpoint_config.clone().with_server(server_config),
			UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
		)
		.unwrap();
		let mut client_config = client::Config::with_root_certificates(self.roots()).unwrap();
		client_config.transport = transport_config;
		endpoint.set_default_client_config(client_config);

		endpoint
	}
}

#[derive(Debug, Default)]
struct HandshakeBlocker {
	state: Mutex<HandshakeBlockerState>,
	changed: Condvar,
}

#[derive(Debug, Default)]
struct HandshakeBlockerState {
	started: bool,
	released: bool,
}

impl HandshakeBlocker {
	fn block(&self) {
		let mut state = self.state.lock().unwrap();
		state.started = true;
		self.changed.notify_all();
		while !state.released {
			state = self.changed.wait(state).unwrap();
		}
	}

	fn wait_until_started(&self) {
		let state = self.state.lock().unwrap();
		let (state, _) = self
			.changed
			.wait_timeout_while(state, Duration::from_secs(5), |state| !state.started)
			.unwrap();
		assert!(state.started, "timed out waiting for handshake to start");
	}

	fn release(&self) {
		let mut state = self.state.lock().unwrap();
		state.released = true;
		self.changed.notify_all();
	}
}

struct HandshakeReleaseGuard(Arc<HandshakeBlocker>);

impl Drop for HandshakeReleaseGuard {
	fn drop(&mut self) {
		self.0.release();
	}
}

/// Blocks the server's handshake on the ClientHello, which `Incoming::accept` processes
#[derive(Debug)]
struct BlockingResolver {
	key: Arc<rustls::sign::CertifiedKey>,
	blocker: Arc<HandshakeBlocker>,
}

impl rustls::server::ResolvesServerCert for BlockingResolver {
	fn resolve(&self, _hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
		self.blocker.block();
		Some(self.key.clone())
	}
}

/// Wraps a socket so that a test can make its next receive fail, which ends the endpoint driver
#[derive(Debug)]
struct FailingSocket {
	inner: Box<dyn AsyncUdpSocket>,
	failure: Arc<SocketFailure>,
}

#[derive(Debug, Default)]
struct SocketFailure {
	armed: AtomicBool,
	recv_waker: Mutex<Option<Waker>>,
}

impl SocketFailure {
	/// Make the next receive fail, waking the endpoint driver so that it observes the failure
	fn trigger(&self) {
		self.armed.store(true, Ordering::SeqCst);
		if let Some(waker) = self.recv_waker.lock().unwrap().as_ref() {
			waker.wake_by_ref();
		}
	}
}

impl AsyncUdpSocket for FailingSocket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		if self.failure.armed.load(Ordering::SeqCst) {
			return Poll::Ready(Err(io::Error::other("injected socket failure")));
		}
		*self.failure.recv_waker.lock().unwrap() = Some(cx.waker().clone());
		self.inner.poll_recv(cx, bufs, meta)
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}

	fn max_receive_segments(&self) -> usize {
		self.inner.max_receive_segments()
	}

	fn may_fragment(&self) -> bool {
		self.inner.may_fragment()
	}
}

fn localhost_socket() -> Box<dyn AsyncUdpSocket> {
	// Real sockets run host timers.
	kio::clock::host_time();
	wrap_udp_socket(UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap()).unwrap()
}

fn blocking_server_pair(
	server_alpn: &[u8],
	client_alpn: &[u8],
	server_socket: Box<dyn AsyncUdpSocket>,
) -> (Endpoint, Endpoint, Arc<HandshakeBlocker>) {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let factory = EndpointFactory::new();
	let key = PrivateKeyDer::Pkcs8(factory.cert.signing_key.serialize_der().into());
	let provider = Arc::new(default_provider());
	let key = rustls::sign::CertifiedKey::from_der(vec![factory.cert.cert.der().clone()], key, &provider).unwrap();
	let blocker = Arc::new(HandshakeBlocker::default());
	let mut server_crypto = rustls::ServerConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_no_client_auth()
		.with_cert_resolver(Arc::new(BlockingResolver {
			key: Arc::new(key),
			blocker: blocker.clone(),
		}));
	server_crypto.alpn_protocols = vec![server_alpn.to_vec()];
	let server_config = crate::quic::driver::server::Config::new(Arc::new(server_crypto));

	let server = Endpoint::new(
		factory.endpoint_config.clone().with_server(server_config),
		server_socket,
	)
	.unwrap();

	let mut roots = RootCertStore::empty();
	roots.add(factory.cert.cert.der().clone()).unwrap();
	// One classical key share keeps the ClientHello in the first Initial, so a handshake failure
	// surfaces from `accept` itself. rind's default post-quantum share spills it into a
	// second packet, which only reaches the connection after it is registered.
	let mut provider = default_provider();
	provider
		.kx_groups
		.retain(|group| group.name() == rustls::NamedGroup::X25519);
	let provider = Arc::new(provider);
	// The dial runs on its endpoint's provider.
	let mut client_endpoint = endpoint::Config::default();
	client_endpoint.provider = Some(provider.clone());
	let client = Endpoint::new(
		client_endpoint,
		bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
	)
	.unwrap();
	let mut client_crypto = rustls::ClientConfig::builder_with_provider(provider)
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	client_crypto.alpn_protocols = vec![client_alpn.to_vec()];
	let client_config = client::Config::new(Arc::new(client_crypto));
	client.set_default_client_config(client_config);

	(client, server, blocker)
}

async fn wait_for_blocked_handshake(blocker: Arc<HandshakeBlocker>) {
	tokio::task::spawn_blocking(move || blocker.wait_until_started())
		.await
		.unwrap();
}

async fn accept_with_blocked_start_session(
	server: Endpoint,
) -> Result<crate::quic::driver::connection::Connection, crate::quic::driver::connection::Error> {
	let incoming = server.accept().await.unwrap();
	// The test crypto provider intentionally blocks in `start_session`, so run
	// accept on the blocking pool rather than parking a Tokio worker thread.
	let connecting = tokio::task::spawn_blocking(move || incoming.accept()).await.unwrap()?;
	connecting.await
}

struct BlockedHandshake {
	client: Endpoint,
	server: Endpoint,
	blocker: Arc<HandshakeBlocker>,
	release_guard: HandshakeReleaseGuard,
	accept: tokio::task::JoinHandle<
		Result<crate::quic::driver::connection::Connection, crate::quic::driver::connection::Error>,
	>,
	connect: tokio::task::JoinHandle<
		Result<crate::quic::driver::connection::Connection, crate::quic::driver::connection::Error>,
	>,
}

#[expect(
	clippy::disallowed_methods,
	reason = "the protocol clock is held while real socket I/O completes"
)]
async fn handshake_watchdog<F: Future>(future: F) -> F::Output {
	tokio::time::timeout(Duration::from_secs(5), future).await.unwrap()
}

fn blocked_handshake(server_alpn: &[u8], client_alpn: &[u8]) -> BlockedHandshake {
	blocked_handshake_with_socket(server_alpn, client_alpn, localhost_socket())
}

fn blocked_handshake_with_socket(
	server_alpn: &[u8],
	client_alpn: &[u8],
	server_socket: Box<dyn AsyncUdpSocket>,
) -> BlockedHandshake {
	let (client, server, blocker) = blocking_server_pair(server_alpn, client_alpn, server_socket);
	let server_addr = server.local_addr();

	let accept = tokio::spawn(crate::runtime::boxed({
		let server = server.clone();
		async move { accept_with_blocked_start_session(server).await }
	}));
	let connect = tokio::spawn(crate::runtime::boxed({
		let client = client.clone();
		async move { client.dial(server_addr, "localhost").unwrap().await }
	}));

	BlockedHandshake {
		client,
		server,
		blocker: blocker.clone(),
		release_guard: HandshakeReleaseGuard(blocker),
		accept,
		connect,
	}
}

async fn await_connection(
	task: tokio::task::JoinHandle<
		Result<crate::quic::driver::connection::Connection, crate::quic::driver::connection::Error>,
	>,
) -> Result<crate::quic::driver::connection::Connection, crate::quic::driver::connection::Error> {
	handshake_watchdog(task).await.unwrap()
}

/// Idleness is the endpoint's own state, so one poll reads it.
fn assert_wait_idle_pending(endpoint: &Endpoint) {
	let (waker, _) = new_count_waker();
	assert!(
		pin!(endpoint.wait_idle())
			.poll(&mut Context::from_waker(&waker))
			.is_pending()
	);
}

fn advance_close_timer() {
	// The close timer can take three probe timeouts at the initial RTT during a handshake.
	kio::clock::Installed::current()
		.unwrap()
		.advance(Duration::from_secs(5))
		.unwrap();
}

async fn wait_idle(endpoint: &Endpoint) {
	advance_close_timer();
	handshake_watchdog(endpoint.wait_idle()).await;
}

/// A parked `wait_idle` must wake when dropping the driver clears the connection senders.
#[test]
fn wait_idle_returns_when_the_driver_is_dropped() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();

	// A custom socket keeps the endpoint driver on the runtime we shut down.
	let endpoint_runtime = rt_threaded();
	let endpoint_handle = endpoint_runtime.handle().clone();
	let endpoint = {
		let _guard = endpoint_runtime.enter();
		Endpoint::new(
			endpoint::Config::default().with_server(factory.server_config(transport::Config::default())),
			localhost_socket(),
		)
		.unwrap()
	};
	let endpoint_addr = endpoint.local_addr();

	// A peer on a second runtime, so a live connection exists to wait for.
	let peer_runtime = rt_threaded();
	let peer = {
		let _guard = peer_runtime.enter();
		factory.endpoint()
	};
	let peer_handle = peer_runtime.handle().clone();
	// Accept concurrently: the client's handshake cannot complete until the
	// server drives its half, and the accepted handle must stay alive or the
	// connection would close and the endpoint become idle before the assertion.
	let accepted = {
		let handle = endpoint_handle.clone();
		let endpoint = endpoint.clone();
		std::thread::spawn(move || {
			handle.block_on(async {
				let incoming = endpoint.accept().await.expect("incoming");
				incoming.accept().expect("accept").await.expect("accept")
			})
		})
	};
	let connection = peer_handle.block_on(async {
		peer.dial(endpoint_addr, "localhost")
			.expect("connect")
			.await
			.expect("connection")
	});
	let _server_connection = accepted.join().expect("accept thread");

	// Park `wait_idle`; it blocks while that connection is live. Otherwise a pass
	// below would be vacuous.
	struct Signal(Mutex<std::sync::mpsc::Sender<()>>);
	impl std::task::Wake for Signal {
		fn wake(self: Arc<Self>) {
			let _ = self.0.lock().unwrap().send(());
		}
	}
	let (woken_tx, woken) = std::sync::mpsc::channel();
	let waker = Waker::from(Arc::new(Signal(Mutex::new(woken_tx))));
	let mut idle = pin!(endpoint.wait_idle());
	assert!(
		idle.as_mut().poll(&mut Context::from_waker(&waker)).is_pending(),
		"wait_idle returned before the driver was dropped"
	);

	// Dropping the runtime drops the endpoint driver.
	drop(endpoint_runtime);
	assert!(endpoint.inner.slot.is_released());

	let woke = woken.recv_timeout(Duration::from_secs(10)).is_ok();
	drop(connection);
	drop(peer);
	drop(peer_runtime);
	assert!(woke, "wait_idle was never woken after the endpoint driver was dropped");
	assert!(
		idle.as_mut().poll(&mut Context::from_waker(&waker)).is_ready(),
		"wait_idle still pending after the endpoint driver was dropped"
	);
}

async fn wait_closed(conn: &crate::quic::driver::connection::Connection) -> crate::quic::driver::connection::Error {
	timeout(Duration::from_secs(5), conn.closed()).await.unwrap()
}

#[test]
#[cfg_attr(
	any(target_os = "solaris", target_os = "illumos"),
	ignore = "Fails on Solaris and Illumos"
)]
fn echo_v6() {
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
		nr_streams: 1,
		stream_size: 10 * 1024,
		receive_window: None,
		stream_receive_window: None,
	});
}

/// Windows rejects the IPv4 options the driver sets on a dual-stack socket, so an endpoint on a
/// specific IPv6 address must be bound v6-only.
#[tokio::test]
#[cfg_attr(
	any(target_os = "solaris", target_os = "illumos"),
	ignore = "Fails on Solaris and Illumos"
)]
async fn specific_v6_addr() {
	let _guard = subscribe();
	let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);

	let cert = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
	let cert = CertificateDer::from(cert.cert);
	let server_config = server::Config::with_single_cert(vec![cert.clone()], key.into()).unwrap();
	let server = server_endpoint(server_config, addr).unwrap();

	let mut roots = RootCertStore::empty();
	roots.add(cert).unwrap();
	let client = client_endpoint(addr).unwrap();
	client.set_default_client_config(client::Config::with_root_certificates(Arc::new(roots)).unwrap());

	tokio::join!(
		async { server.accept().await.unwrap().accept().unwrap().await.unwrap() },
		async { client.dial(server.local_addr(), "localhost").unwrap().await.unwrap() },
	);
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Sometimes hangs in poll() on Solaris")]
fn echo_v4() {
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
		nr_streams: 1,
		stream_size: 10 * 1024,
		receive_window: None,
		stream_receive_window: None,
	});
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn echo_dualstack() {
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
		nr_streams: 1,
		stream_size: 10 * 1024,
		receive_window: None,
		stream_receive_window: None,
	});
}

#[test]
#[ignore = "receive-window stress test; run nightly with just rs quic-stress"]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_receive_window() {
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
		nr_streams: 50,
		stream_size: 25 * 1024 + 11,
		receive_window: Some(37),
		stream_receive_window: Some(100 * 1024 * 1024),
	});
}

#[test]
#[ignore = "receive-window stress test; run nightly with just rs quic-stress"]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_stream_receive_window() {
	// Note that there is no point in running this with too many streams,
	// since the window is only active within a stream.
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
		nr_streams: 2,
		stream_size: 250 * 1024 + 11,
		receive_window: Some(100 * 1024 * 1024),
		stream_receive_window: Some(37),
	});
}

#[test]
#[ignore = "receive-window stress test; run nightly with just rs quic-stress"]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_both_windows() {
	run_echo(EchoArgs {
		client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
		server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
		nr_streams: 50,
		stream_size: 25 * 1024 + 11,
		receive_window: Some(37),
		stream_receive_window: Some(37),
	});
}

fn run_echo(args: EchoArgs) {
	let _guard = subscribe();
	let runtime = rt_basic();
	let handle = {
		// Use small receive windows
		let mut transport_config = transport::Config::default();
		if let Some(receive_window) = args.receive_window {
			transport_config.limits.receive_window = NonZeroU64::new(receive_window);
		}
		if let Some(stream_receive_window) = args.stream_receive_window {
			transport_config.limits.stream_receive_window = NonZeroU64::new(stream_receive_window);
		}
		transport_config.limits.max_streams = NonZeroU64::new(1);

		// We don't use the `endpoint` helper here because we want two different endpoints with
		// different addresses.
		let cert = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();
		let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
		let cert = CertificateDer::from(cert.cert);
		let mut server_config =
			crate::quic::driver::server::Config::with_single_cert(vec![cert.clone()], key.into()).unwrap();

		server_config.transport = transport_config.clone();
		let server_sock = UdpSocket::bind(args.server_addr).unwrap();
		let server_addr = server_sock.local_addr().unwrap();
		let server = {
			let _guard = runtime.enter();
			let _guard = error_span!("server").entered();
			Endpoint::new(endpoint::Config::default().with_server(server_config), server_sock).unwrap()
		};

		let client = {
			let _guard = runtime.enter();
			let _guard = error_span!("client").entered();
			client_endpoint(args.client_addr).unwrap()
		};
		let mut roots = RootCertStore::empty();
		roots.add(cert).unwrap();
		let mut client_crypto = rustls::ClientConfig::builder_with_provider(client.provider())
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		client_crypto.key_log = Arc::new(rustls::KeyLogFile::new());
		let mut client_config = client::Config::new(Arc::new(client_crypto));
		client_config.transport = transport_config;
		client.set_default_client_config(client_config);

		let handle = runtime.spawn(async move {
			let incoming = server.accept().await.unwrap();

			// Note for anyone modifying the platform support in this test:
			// If `local_ip` gets available on additional platforms - which
			// requires modifying this test - please update the list of supported
			// platforms in the doc comment of `kuic_sock::udp::RecvMeta::dst_ip`.
			if cfg!(target_os = "linux")
				|| cfg!(target_os = "android")
				|| cfg!(target_os = "freebsd")
				|| cfg!(target_os = "openbsd")
				|| cfg!(target_os = "netbsd")
				|| cfg!(target_os = "macos")
				|| cfg!(target_os = "windows")
			{
				let local_ip = incoming.local_ip().expect("Local IP must be available");
				assert!(local_ip.is_loopback());
			} else {
				assert_eq!(None, incoming.local_ip());
			}

			let new_conn = incoming.accept().expect("accept").await.unwrap();
			tokio::spawn(crate::runtime::boxed(async move {
				while let Ok(stream) = new_conn.accept_bi().await {
					tokio::spawn(crate::runtime::boxed(echo(stream)));
				}
			}));
			server.wait_idle().await;
		});

		info!("connecting from {} to {}", args.client_addr, server_addr);
		runtime.block_on(
			async move {
				let new_conn = client.dial(server_addr, "localhost").unwrap().await.expect("connect");

				/// This is just an arbitrary number to generate deterministic test data
				const SEED: u64 = 0x12345678;

				for i in 0..args.nr_streams {
					println!("Opening stream {i}");
					let (mut send, mut recv) = new_conn.open_bi(Default::default()).await.expect("stream open");
					let msg = gen_data(args.stream_size, SEED);

					let send_task = async {
						send.write_all(&msg[..]).await.expect("write");
						send.finish();
					};
					let recv_task = async { recv.read_to_end(usize::MAX).await.expect("read") };

					let (_, data) = tokio::join!(send_task, recv_task);

					assert_eq!(data[..], msg[..], "Data mismatch");
				}
				new_conn.close(0u32.into(), "done");
				client.wait_idle().await;
			}
			.instrument(error_span!("client")),
		);
		handle
	};
	runtime.block_on(handle).unwrap();
}

struct EchoArgs {
	client_addr: SocketAddr,
	server_addr: SocketAddr,
	nr_streams: usize,
	stream_size: usize,
	receive_window: Option<u64>,
	stream_receive_window: Option<u64>,
}

async fn echo((mut send, mut recv): (send::Stream, recv::Stream)) {
	while let Some(chunk) = recv.read_chunk(32 << 10).await.expect("read chunk") {
		send.write_all(chunk).await.expect("write chunk");
	}

	drop(send.finish());
}

fn gen_data(size: usize, seed: u64) -> Vec<u8> {
	let mut rng: StdRng = SeedableRng::seed_from_u64(seed);
	let mut buf = vec![0; size];
	rng.fill_bytes(&mut buf);
	buf
}

fn subscribe() -> tracing::subscriber::DefaultGuard {
	let sub = tracing_subscriber::FmtSubscriber::builder()
		.with_env_filter(EnvFilter::from_default_env())
		.with_writer(|| TestWriter)
		.finish();
	tracing::subscriber::set_default(sub)
}

struct TestWriter;

impl io::Write for TestWriter {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		print!("{}", str::from_utf8(buf).expect("tried to log invalid UTF-8"));
		Ok(buf.len())
	}
	fn flush(&mut self) -> io::Result<()> {
		io::stdout().flush()
	}
}

fn rt_basic() -> Runtime {
	Builder::new_current_thread().enable_all().build().unwrap()
}

fn rt_threaded() -> Runtime {
	Builder::new_multi_thread().enable_all().build().unwrap()
}

/// A Retry answers the first datagram of a dial, and the redial validates on the rebound socket.
///
/// The client's first flight spans two datagrams, and the second can reach the server after the
/// Retry consumed the attempt's state, as a tokenless Initial of its own. [`HoldUntilRetry`] makes
/// that the case every run, so the test checks the outcome a network may produce at any time.
#[tokio::test]
async fn retry_after_rebind() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let server = factory.endpoint();
	let client = factory.endpoint();
	server
		.rebind(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap())
		.unwrap();
	let held = Arc::new(Mutex::new(HoldState::default()));
	let socket = wrap_udp_socket(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()).unwrap();
	let socket: Box<dyn AsyncUdpSocket> = Box::new(HoldUntilRetry {
		inner: socket,
		state: held.clone(),
	});
	client.rebind(socket).unwrap();

	timeout(Duration::from_secs(5), async {
		let connecting = client.dial(server.local_addr(), "localhost").unwrap();
		let incoming = server.accept().await.unwrap();
		let client_addr = incoming.remote_address();
		assert!(incoming.validate_address().is_none(), "a first dial is unvalidated");

		// Each late datagram of the first flight starts a tokenless attempt, which gets a Retry
		// the client ignores (RFC 9000 section 17.2.5.2), until the redial carries the token.
		let mut late = 0;
		let incoming = loop {
			let incoming = server.accept().await.unwrap();
			assert_eq!(incoming.remote_address(), client_addr);
			match incoming.validate_address() {
				Some(incoming) => break incoming,
				None => late += 1,
			}
		};
		let held = held.lock().unwrap().held;
		assert!(held > 0, "the first flight spans more than one datagram");
		assert!(
			(1..=held).contains(&late),
			"{late} unvalidated attempts from {held} late datagrams"
		);
		let (accepted, connected) = join!(incoming.accept().unwrap(), connecting);
		let _server_connection = accepted.unwrap();
		let _client_connection = connected.unwrap();
		drop(server.close(0u32.into(), "done"));
		drop(client.close(0u32.into(), "done"));
	})
	.await
	.expect("retried handshake must complete using the rebound socket");
}

/// A socket that sends its first datagram and holds the rest until it receives one
#[derive(Debug)]
struct HoldUntilRetry {
	inner: Box<dyn AsyncUdpSocket>,
	state: Arc<Mutex<HoldState>>,
}

#[derive(Debug, Default)]
struct HoldState {
	receiver: Option<Waker>,
	sent: bool,
	received: bool,
	/// How many datagrams were held
	held: usize,
	queue: Vec<(SocketAddr, Vec<u8>, Option<usize>)>,
}

impl AsyncUdpSocket for HoldUntilRetry {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		// Loopback can return the Retry before pacing releases the second Initial.
		// Deliver it only once there is a late datagram to send.
		{
			let mut state = self.state.lock().unwrap();
			if state.held == 0 {
				state.receiver = Some(cx.waker().clone());
				return Poll::Pending;
			}
		}
		let received = self.inner.poll_recv(cx, bufs, meta);
		if let Poll::Ready(Ok(_)) = received {
			let mut state = self.state.lock().unwrap();
			state.received = true;
			for (destination, contents, segment_size) in state.queue.drain(..) {
				self.inner
					.try_send(&kuic_sock::udp::Transmit {
						destination,
						ecn: None,
						contents: &contents,
						segment_size,
						src_ip: None,
					})
					.unwrap();
			}
		}
		received
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		{
			let mut state = self.state.lock().unwrap();
			if state.sent && !state.received {
				let segments = transmit
					.segment_size
					.map_or(1, |size| transmit.contents.len().div_ceil(size));
				state.held += segments;
				if let Some(receiver) = state.receiver.take() {
					receiver.wake();
				}
				state
					.queue
					.push((transmit.destination, transmit.contents.to_vec(), transmit.segment_size));
				return Ok(());
			}
		}
		self.inner.try_send(transmit)?;
		self.state.lock().unwrap().sent = true;
		Ok(())
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}
}

#[tokio::test]
async fn rebind_recv() {
	let _guard = subscribe();

	let cert = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
	let cert = CertificateDer::from(cert.cert);

	let mut roots = RootCertStore::empty();
	roots.add(cert.clone()).unwrap();

	let client = client_endpoint(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
	let mut client_config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
	client_config.transport.limits.max_streams = NonZeroU64::new(1);
	client.set_default_client_config(client_config);

	let server_config = crate::quic::driver::server::Config::with_single_cert(vec![cert.clone()], key.into()).unwrap();
	let server = {
		let _guard = tracing::error_span!("server").entered();
		server_endpoint(server_config, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap()
	};
	let server_addr = server.local_addr();

	const MSG: &[u8; 5] = b"hello";

	let write_send = Arc::new(tokio::sync::Notify::new());
	let write_recv = write_send.clone();
	let connected_send = Arc::new(tokio::sync::Notify::new());
	let connected_recv = connected_send.clone();
	let server = tokio::spawn(crate::runtime::boxed(async move {
		let connection = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		info!("got conn");
		connected_send.notify_one();
		write_recv.notified().await;
		let mut stream = connection.open_uni(Default::default()).await.unwrap();
		stream.write_all(MSG.as_slice()).await.unwrap();
		let stream = stream.finish();
		// Wait for the stream to be closed, one way or another.
		_ = stream.closed().await;
	}));

	let connection = {
		let _guard = tracing::error_span!("client").entered();
		client.dial(server_addr, "localhost").unwrap().await.unwrap()
	};
	info!("connected");
	connected_recv.notified().await;
	client
		.rebind(UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap())
		.unwrap();
	info!("rebound");
	write_send.notify_one();
	let mut stream = connection.accept_uni().await.unwrap();
	assert_eq!(stream.read_to_end(MSG.len()).await.unwrap(), MSG);
	server.await.unwrap();
}

/// Verify endpoint behavior while a connection is between `start_accept` and `finish_accept`:
/// `open_connections` must be 0, and `wait_idle` must not complete while `pending_accepts > 0`.
/// After the accept completes and the connection is closed, `wait_idle` must resolve.
#[tokio::test]
async fn split_accept_wait_idle_and_open_connections() {
	let _guard = subscribe();
	let BlockedHandshake {
		client,
		server,
		blocker,
		release_guard: _release_guard,
		accept,
		connect,
	} = blocked_handshake(b"test", b"test");

	wait_for_blocked_handshake(blocker.clone()).await;
	assert_eq!(server.open_connections(), 0);
	assert_wait_idle_pending(&server);

	blocker.release();

	let client_conn = await_connection(connect).await.unwrap();
	let server_conn = await_connection(accept).await.unwrap();
	assert_eq!(server.open_connections(), 1);

	client_conn.close(0u32.into(), "done");
	let _ = handshake_watchdog(client_conn.closed()).await;
	let _ = handshake_watchdog(server_conn.closed()).await;
	wait_idle(&server).await;
	wait_idle(&client).await;
}

/// A failed accept never becomes a connection, so no Drained event will wake idle waiters.
#[tokio::test]
async fn split_accept_failure_wakes_idle_waiter() {
	let _guard = subscribe();
	let BlockedHandshake {
		client,
		server,
		blocker,
		release_guard: _release_guard,
		accept,
		connect,
	} = blocked_handshake(b"server", b"client");

	wait_for_blocked_handshake(blocker.clone()).await;
	assert_eq!(server.open_connections(), 0);

	let mut idle = pin!(server.wait_idle());
	let (waker, wake_counter) = new_count_waker();
	assert!(idle.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
	assert_eq!(wake_counter.wakes(), 0);

	blocker.release();
	let error = await_connection(accept).await.unwrap_err();
	assert!(matches!(
		error,
		crate::quic::driver::connection::Error::TransportError(error)
			if error.code == kuic::TransportErrorCode::crypto(0x78)
	));
	// Repolling wait_idle alone would hide a missing notification now that the endpoint is
	// idle. Verify that the waiter registered before the failure was actually woken.
	assert!(wake_counter.wakes() > 0);
	handshake_watchdog(idle).await;
	assert_eq!(server.open_connections(), 0);

	assert!(await_connection(connect).await.is_err());
	wait_idle(&client).await;
}

/// Verify that calling `Endpoint::close` while a connection is in the `Accepting` state
/// (between `start_accept` and `finish_accept`) produces `LocallyClosed` on the server side
/// and `ConnectionClosed` on the client side, and that `wait_idle` resolves afterward.
#[tokio::test]
async fn split_accept_close_during_pending_accept() {
	let _guard = subscribe();
	let BlockedHandshake {
		client,
		server,
		blocker,
		release_guard: _release_guard,
		accept,
		connect,
	} = blocked_handshake(b"test", b"test");

	wait_for_blocked_handshake(blocker.clone()).await;
	drop(server.close(0u32.into(), "closing"));
	assert_wait_idle_pending(&server);

	blocker.release();

	match await_connection(accept).await {
		Ok(conn) => {
			let err = handshake_watchdog(conn.closed()).await;
			assert!(matches!(
				err,
				crate::quic::driver::connection::Error::LocallyClosed { .. }
			));
		}
		Err(err) => assert!(matches!(
			err,
			crate::quic::driver::connection::Error::LocallyClosed { .. }
		)),
	}

	match await_connection(connect).await {
		Ok(conn) => {
			let err = handshake_watchdog(conn.closed()).await;
			assert!(matches!(
				err,
				crate::quic::driver::connection::Error::ConnectionClosed(_)
			));
		}
		Err(err) => {
			assert!(matches!(
				err,
				crate::quic::driver::connection::Error::ConnectionClosed(_)
			));
		}
	}

	wait_idle(&server).await;
	wait_idle(&client).await;
	assert_eq!(server.open_connections(), 0);
}

/// An accept still in progress when the endpoint closes will send a close of its own, so
/// `wait_all_draining` must not report the endpoint drained until that accept finishes.
#[tokio::test]
async fn split_accept_close_holds_off_all_draining() {
	let _guard = subscribe();
	let BlockedHandshake {
		client,
		server,
		blocker,
		release_guard: _release_guard,
		accept,
		connect,
	} = blocked_handshake(b"test", b"test");

	wait_for_blocked_handshake(blocker.clone()).await;
	drop(server.close(0u32.into(), "closing"));

	let mut draining = pin!(server.wait_all_draining());
	let (waker, _) = new_count_waker();
	assert!(draining.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

	blocker.release();
	let _ = await_connection(accept).await;
	assert!(await_connection(connect).await.is_err());
	// The waiter parked above resolves only if the accept's close is accounted for and announced.
	advance_close_timer();
	handshake_watchdog(draining).await;

	wait_idle(&server).await;
	wait_idle(&client).await;
}

/// `close` refuses attempts still queued for `accept`, so the peer hears back before
/// `wait_all_draining` lets the caller release the socket.
#[tokio::test]
async fn close_refuses_queued_incoming() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let server = factory.endpoint();
	let client = factory.endpoint();

	let connect = client.dial(server.local_addr(), "localhost").unwrap();
	timeout(Duration::from_secs(5), server.wait_queued()).await.unwrap();

	timeout(Duration::from_secs(5), server.close(0u32.into(), "closing"))
		.await
		.unwrap();
	assert!(server.accept().await.is_none());

	// Without the refusal, the attempt sits in the queue and the client waits out its timeout.
	let error = timeout(Duration::from_secs(5), connect).await.unwrap().unwrap_err();
	assert!(matches!(
		error,
		crate::quic::driver::connection::Error::ConnectionClosed(close)
			if close.error_code == kuic::TransportErrorCode::CONNECTION_REFUSED
	));
}

/// Taking the last queued attempt and refusing it sends no event, so `accept` itself must wake a
/// parked `wait_all_draining`.
#[tokio::test]
async fn refused_incoming_wakes_all_draining_waiter() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let server = factory.endpoint();
	let client = factory.endpoint();

	let connect = client.dial(server.local_addr(), "localhost").unwrap();
	timeout(Duration::from_secs(5), server.wait_queued()).await.unwrap();

	let mut draining = pin!(server.wait_all_draining());
	let (waker, wake_counter) = new_count_waker();
	assert!(draining.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
	assert_eq!(wake_counter.wakes(), 0);

	server.accept().await.unwrap().refuse();
	assert!(wake_counter.wakes() > 0);
	timeout(Duration::from_secs(5), draining).await.unwrap();

	assert!(timeout(Duration::from_secs(5), connect).await.unwrap().is_err());
}

/// Nothing revives a closed endpoint or one whose driver is gone: neither dials nor accepts again.
#[tokio::test]
async fn a_closed_or_driverless_endpoint_stays_closed() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let mut roots = RootCertStore::empty();
	roots.add(factory.cert.cert.der().clone()).unwrap();
	let config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();

	let closed = factory.endpoint();
	let addr = closed.local_addr();
	closed.close(0u32.into(), "done").await;
	assert!(matches!(
		closed.connect(&config, addr, "localhost"),
		Err(endpoint::ConnectError::EndpointStopping)
	));
	assert!(closed.accept().await.is_none());

	let failure = Arc::new(SocketFailure::default());
	let socket: Box<dyn AsyncUdpSocket> = Box::new(FailingSocket {
		inner: localhost_socket(),
		failure: failure.clone(),
	});
	let driverless = Endpoint::new(
		endpoint::Config::default().with_server(factory.server_config(transport::Config::default())),
		socket,
	)
	.unwrap();
	failure.trigger();
	assert!(
		timeout(Duration::from_secs(5), driverless.accept())
			.await
			.unwrap()
			.is_none()
	);
	assert!(matches!(
		driverless.connect(&config, addr, "localhost"),
		Err(endpoint::ConnectError::EndpointStopping)
	));
}

/// The endpoint driver may exit while an accept runs without the lock. The connection registered
/// afterwards must still be told that the driver is gone, so that its `Connecting` fails promptly
/// and `wait_idle` does not wait on a connection nobody drives.
#[tokio::test]
async fn split_accept_driver_lost_during_handshake() {
	let _guard = subscribe();
	let failure = Arc::new(SocketFailure::default());
	let socket = Box::new(FailingSocket {
		inner: localhost_socket(),
		failure: failure.clone(),
	});
	let BlockedHandshake {
		client,
		server,
		blocker,
		release_guard: _release_guard,
		accept,
		connect,
	} = blocked_handshake_with_socket(b"test", b"test", socket);

	wait_for_blocked_handshake(blocker.clone()).await;
	// Fail the server socket, which ends the endpoint driver while the handshake is blocked.
	// `accept` yields `None` once the driver is gone.
	failure.trigger();
	assert!(handshake_watchdog(server.accept()).await.is_none());

	// Register an idle waiter while the accept is still pending. Nothing but the accept's
	// completion can wake it now that the driver is gone.
	let mut idle = pin!(server.wait_idle());
	let (waker, wake_counter) = new_count_waker();
	assert!(idle.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
	assert_eq!(wake_counter.wakes(), 0);

	blocker.release();
	// Without the fix this waits for the handshake timeout, well past `await_connection`'s limit.
	assert!(await_connection(accept).await.is_err());
	assert!(wake_counter.wakes() > 0);
	handshake_watchdog(idle).await;

	drop(client.close(0u32.into(), "done"));
	assert!(await_connection(connect).await.is_err());
	wait_idle(&client).await;
}

#[tokio::test]
async fn remote_address_follows_migration() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	let server = factory.endpoint();
	let server_addr = server.local_addr();
	let client = factory.endpoint();

	let trigger_migration = Arc::new(tokio::sync::Notify::new());
	let trigger_migration_clone = trigger_migration.clone();

	let server_task = tokio::spawn(crate::runtime::boxed(async move {
		let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let old_remote = conn.remote_address();

		trigger_migration_clone.notify_one();

		let mut stream = conn.accept_uni().await.unwrap();
		assert_eq!(stream.read_to_end(16).await.unwrap(), b"hello");
		let addr_a = conn.remote_address();
		assert_eq!(addr_a.port(), 23_001);
		assert_ne!(old_remote, addr_a);

		trigger_migration_clone.notify_one();

		for _ in 0..2 {
			let mut stream = conn.accept_uni().await.unwrap();
			assert_eq!(stream.read_to_end(16).await.unwrap(), b"hello");
		}
		let addr_b = conn.remote_address();
		assert_eq!(addr_b.port(), 23_003);
		assert_ne!(addr_a, addr_b);
	}));

	let client_conn = client.dial(server_addr, "localhost").unwrap().await.unwrap();

	let mut port = 23_000;
	let mut migrate = async || {
		port += 1;
		client
			.rebind(UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap())
			.unwrap();

		// send data from the new socket to trigger migration on the server
		let mut stream = client_conn.open_uni(Default::default()).await.unwrap();
		stream.write_all(&b"hello"[..]).await.unwrap();
		stream.finish();
	};

	trigger_migration.notified().await;
	migrate().await;
	trigger_migration.notified().await;
	migrate().await;
	migrate().await;

	server_task.await.unwrap();
	client_conn.close(0u32.into(), "done");
}

/// Three servers sit behind one front address. A connection whose handshake reached the first
/// keeps working while the front sends its packets to the second, then the third: each forwards
/// them to the first, which replies to the client directly.
#[tokio::test]
async fn forwarded_packets_reach_their_owner() {
	use crate::quic::driver::forward::{self, Forward, Map, Peers, ServerIdGenerator};

	let _guard = subscribe();
	let localhost = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
	let factory = EndpointFactory::new();
	let key = [7; 32];

	let sockets: Vec<UdpSocket> = (0..3).map(|_| UdpSocket::bind(localhost).unwrap()).collect();
	let peers = Peers::default();
	let mut map = Map::default();
	for (id, socket) in (1u8..).zip(&sockets) {
		map.insert(&[id], socket.local_addr().unwrap());
	}
	peers.set(map);
	let servers: Vec<Endpoint> = (1u8..)
		.zip(sockets)
		.map(|(id, socket)| {
			let mut config = factory.endpoint_config.clone();
			config.cid_generator = Some(Arc::new(move || Box::new(ServerIdGenerator::new(&[id], 4))));
			let forward = Forward::new(
				socket,
				&[id],
				peers.clone(),
				forward::test_key(&key),
				config.max_udp_payload_size,
			)
			.unwrap();
			Endpoint::start(
				config.with_server(factory.server_config(transport::Config::default())),
				UdpSocket::bind(localhost).unwrap().into(),
				Some(forward),
				std::convert::identity,
			)
			.unwrap()
		})
		.collect();

	// The front end: the client's packets go to whichever server it names, from one address, and
	// a reply from any server goes back to the client.
	let front = tokio::net::UdpSocket::bind(localhost).await.unwrap();
	let front_addr = front.local_addr().unwrap();
	let back = tokio::net::UdpSocket::bind(localhost).await.unwrap();
	let back_addr = back.local_addr().unwrap();
	let target = Arc::new(Mutex::new(servers[0].local_addr()));
	let front_task = tokio::spawn(crate::runtime::boxed({
		let target = target.clone();
		async move {
			let (mut up, mut down) = ([0; 1500], [0; 1500]);
			let mut client = None;
			loop {
				tokio::select! {
					received = front.recv_from(&mut up) => {
						let (len, from) = received.unwrap();
						client = Some(from);
						let to = *target.lock().unwrap();
						back.send_to(&up[..len], to).await.unwrap();
					}
					received = back.recv_from(&mut down) => {
						let (len, _) = received.unwrap();
						front.send_to(&down[..len], client.unwrap()).await.unwrap();
					}
				}
			}
		}
	}));

	let owner = servers[0].clone();
	let server_task = tokio::spawn(crate::runtime::boxed(async move {
		let conn = owner.accept().await.unwrap().accept().unwrap().await.unwrap();
		loop {
			let Ok(stream) = conn.accept_bi().await else { break };
			// The client's packets keep arriving from the address its handshake took, whichever
			// server they reached first.
			assert_eq!(conn.remote_address(), back_addr);
			echo(stream).await;
		}
	}));

	let client = factory.endpoint();
	let conn = client.dial(front_addr, "localhost").unwrap().await.unwrap();
	for (round, server) in [0, 1, 2, 0].into_iter().enumerate() {
		*target.lock().unwrap() = servers[server].local_addr();
		let message = format!("round {round} through server {server}");
		let (mut send, mut recv) = conn.open_bi(Default::default()).await.unwrap();
		send.write_all(message.as_bytes()).await.unwrap();
		drop(send.finish());
		let echoed = timeout(Duration::from_secs(10), recv.read_to_end(1024))
			.await
			.expect("the owner answered")
			.unwrap();
		assert_eq!(echoed, message.as_bytes());
	}
	assert_eq!(servers[1].open_connections(), 0);
	assert_eq!(servers[2].open_connections(), 0);

	conn.close(0u32.into(), "done");
	server_task.await.unwrap();
	front_task.abort();
}

/// Closing a forwarding endpoint frees its forward port with its main one, even while a handle
/// keeps the endpoint alive, so a listener restarted on the same configuration can bind both.
#[tokio::test]
async fn close_releases_the_forward_socket() {
	use crate::quic::driver::forward::{self, Forward, Peers};

	let _guard = subscribe();
	let localhost = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
	let factory = EndpointFactory::new();
	let forward_socket = UdpSocket::bind(localhost).unwrap();
	let forward_addr = forward_socket.local_addr().unwrap();
	let config = factory.endpoint_config.clone();
	let forward = Forward::new(
		forward_socket,
		&[1],
		Peers::default(),
		forward::test_key(&[7; 32]),
		config.max_udp_payload_size,
	)
	.unwrap();
	let endpoint = Endpoint::start(
		config.with_server(factory.server_config(transport::Config::default())),
		UdpSocket::bind(localhost).unwrap().into(),
		Some(forward),
		std::convert::identity,
	)
	.unwrap();

	endpoint.close(0u32.into(), "done").await;
	UdpSocket::bind(forward_addr).expect("the forward port is free once close returns");
	drop(endpoint);
}

/// A send group from another connection panics where it is passed in, without poisoning the
/// connection's lock: a poisoned lock panics again in every handle's drop, aborting the process.
#[tokio::test]
async fn foreign_send_group_panics_cleanly() {
	use futures::FutureExt;
	use std::panic::{AssertUnwindSafe, catch_unwind};

	let _guard = subscribe();
	let endpoint = endpoint();
	let connect = || async {
		tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
			endpoint.accept().await.unwrap().accept().unwrap().await
		})
		.unwrap()
	};
	let (conn, server_conn) = connect().await;
	let (other, _other_server) = connect().await;
	let group = other.send_group(0);
	let options = super::send::Options {
		group: Some(&group),
		priority: 0,
	};

	let uni = AssertUnwindSafe(conn.open_uni(options)).catch_unwind();
	assert!(uni.await.is_err(), "open_uni accepted a foreign group");
	let bi = AssertUnwindSafe(conn.open_bi(options)).catch_unwind();
	assert!(bi.await.is_err(), "open_bi accepted a foreign group");
	let datagram = catch_unwind(AssertUnwindSafe(|| {
		conn.send_datagram(Bytes::from_static(b"x"), options)
	}));
	assert!(datagram.is_err(), "send_datagram accepted a foreign group");
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	let set = catch_unwind(AssertUnwindSafe(|| send.set_group(Some(&group))));
	assert!(set.is_err(), "set_group accepted a foreign group");

	// The connection still works, and its handles drop without panicking.
	send.write_all(&b"after"[..]).await.unwrap();
	send.finish();
	let mut recv = server_conn.accept_uni().await.unwrap();
	assert_eq!(recv.read_to_end(usize::MAX).await.unwrap(), b"after");
}

#[tokio::test]
async fn stream_id_flow_control() {
	let _guard = subscribe();
	let mut cfg = transport::Config::default();
	cfg.limits.max_streams = NonZeroU64::new(1);
	let endpoint = endpoint_with_config(cfg);

	let (client, server) = tokio::join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	});
	let client = client.unwrap();
	let server = server.unwrap();

	// If `open_uni` doesn't get unblocked when the previous stream is dropped, this will time out.
	tokio::join!(
		async {
			client.open_uni(Default::default()).await.unwrap();
		},
		async {
			client.open_uni(Default::default()).await.unwrap();
		},
		async {
			client.open_uni(Default::default()).await.unwrap();
		},
		async {
			server.accept_uni().await.unwrap();
			server.accept_uni().await.unwrap();
		}
	);
}

#[tokio::test]
async fn two_datagram_readers() {
	let _guard = subscribe();
	let endpoint = endpoint();

	let (client, server) = tokio::join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	});
	let client = client.unwrap();
	let server = server.unwrap();

	let done = tokio::sync::Notify::new();
	let (a, b, ()) = tokio::join!(
		async {
			let x = client.recv_datagram().await.unwrap();
			done.notify_waiters();
			x
		},
		async {
			let x = client.recv_datagram().await.unwrap();
			done.notify_waiters();
			x
		},
		async {
			server.send_datagram(&b"one"[..], Default::default()).unwrap();
			done.notified().await;
			server.send_datagram(&b"two"[..], Default::default()).unwrap();
		}
	);
	assert!(*a == *b"one" || *b == *b"one");
	assert!(*a == *b"two" || *b == *b"two");
}

#[tokio::test]
async fn multiple_conns_with_zero_length_cids() {
	let _guard = subscribe();
	let mut factory = EndpointFactory::new();
	factory.endpoint_config.cid_generator = Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0))));
	let server = {
		let _guard = error_span!("server").entered();
		factory.endpoint()
	};
	let server_addr = server.local_addr();

	let client1 = {
		let _guard = error_span!("client1").entered();
		factory.endpoint()
	};
	let client2 = {
		let _guard = error_span!("client2").entered();
		factory.endpoint()
	};

	let client1 = async move {
		let conn = client1.dial(server_addr, "localhost").unwrap().await.unwrap();
		conn.closed().await;
	}
	.instrument(error_span!("client1"));
	let client2 = async move {
		let conn = client2.dial(server_addr, "localhost").unwrap().await.unwrap();
		conn.closed().await;
	}
	.instrument(error_span!("client2"));
	let server = async move {
		let client1 = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let client2 = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		// Both connections are now concurrently live.
		client1.close(42u32.into(), "");
		client2.close(42u32.into(), "");
	}
	.instrument(error_span!("server"));
	tokio::join!(client1, client2, server);
}

#[tokio::test]
async fn stream_stopped() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let server = {
		let _guard = error_span!("server").entered();
		factory.endpoint()
	};
	let server_addr = server.local_addr();

	let client = {
		let _guard = error_span!("client1").entered();
		factory.endpoint()
	};

	let client = async move {
		let conn = client.dial(server_addr, "localhost").unwrap().await.unwrap();
		let mut stream = conn.open_uni(Default::default()).await.unwrap();
		let stopped1 = stream.closed();
		let stopped2 = stream.closed();
		let stopped3 = stream.closed();

		stream.write_all(&b"hi"[..]).await.unwrap();
		// spawn one of the futures into a task
		let stopped1 = tokio::task::spawn(stopped1);
		// verify that both futures resolved
		let (stopped1, stopped2) = tokio::join!(stopped1, stopped2);
		assert!(matches!(stopped1, Ok(Ok(Some(val))) if val == 42u32.into()));
		assert!(matches!(stopped2, Ok(Some(val)) if val == 42u32.into()));
		// drop the stream
		drop(stream);
		// verify that a future also resolves after dropping the stream
		let stopped3 = stopped3.await;
		assert_eq!(stopped3, Ok(Some(42u32.into())));
	};
	let client = client.instrument(error_span!("client"));
	let server = async move {
		let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
		let mut stream = conn.accept_uni().await.unwrap();
		let mut buf = [0u8; 2];
		stream.read_exact(&mut buf).await.unwrap();
		stream.stop(42u32.into());
		conn
	}
	.instrument(error_span!("server"));
	let ((), conn) = tokio::join!(client, server);
	drop(conn);
}

#[tokio::test]
async fn stream_stopped_2() {
	let _guard = subscribe();
	let endpoint = endpoint();

	let (conn, _server_conn) = tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();
	let send_stream = conn.open_uni(Default::default()).await.unwrap();
	let stopped = send_stream.closed().instrument(error_span!("stopped"));
	tokio::pin!(stopped);
	// poll the future once so that the waker is registered.
	tokio::select! {
		biased;
		_x = &mut stopped => {},
		_x = std::future::ready(()) => {}
	}
	// finish and drop the send stream, since dropping it unfinished would reset it
	let send_stream = send_stream.finish();
	drop(send_stream);
	// make sure the stopped future still resolves
	let res = stopped.await;
	assert_eq!(res, Ok(None));
}

/// A send stream dropped before `finish` is reset, so the peer can't mistake the truncated data
/// for the whole stream.
#[tokio::test]
async fn dropped_send_stream_resets() {
	let _guard = subscribe();
	let endpoint = endpoint();

	let (conn, server_conn) = tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();
	let mut send_stream = conn.open_uni(Default::default()).await.unwrap();
	send_stream.write_all(&b"truncated"[..]).await.unwrap();
	drop(send_stream);

	let mut recv_stream = server_conn.accept_uni().await.unwrap();
	let res = recv_stream.read_to_end(usize::MAX).await;
	assert!(
		matches!(res, Err(recv::Error::Reset(code)) if code == VarInt::from_u32(0)),
		"{res:?}"
	);
}

/// A send stream finished before it drops still delivers its data and FIN.
#[tokio::test]
async fn finished_send_stream_survives_drop() {
	let _guard = subscribe();
	let endpoint = endpoint();

	let (conn, server_conn) = tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();
	let mut send_stream = conn.open_uni(Default::default()).await.unwrap();
	send_stream.write_all(&b"complete"[..]).await.unwrap();
	let send_stream = send_stream.finish();
	drop(send_stream);

	let mut recv_stream = server_conn.accept_uni().await.unwrap();
	let data = recv_stream.read_to_end(usize::MAX).await.unwrap();
	assert_eq!(data, b"complete");
}

/// Connects `endpoint` to itself, returning the client and server sides
async fn connect_self(endpoint: &Endpoint) -> (Connection, Connection) {
	tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap()
}

/// Whether a connection offers moq-net its probe target follows the controller `set_congestion`
/// swaps in, and every offer is the one target, so a session holding it keeps steering the
/// connection across swaps
#[tokio::test]
async fn probe_follows_set_congestion() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, server) = connect_self(&endpoint).await;
	// The default, KBR, probes for bandwidth.
	let probe = conn.probe().expect("KBR probes");
	let target = moq_net::bandwidth::Rate::from_bps(8_000_000);
	probe.set_target(target);

	conn.set_congestion(Arc::new(kongest::cubic::Config::default()));
	assert!(conn.probe().is_none(), "CUBIC never probes");
	assert!(conn.stats().path.cwnd < u64::MAX);

	conn.set_congestion(Arc::new(kongest::bbr3::Config::default()));
	let probe = conn.probe().expect("BBR3 probes again");
	assert_eq!(probe.target(), target, "one target across swaps");

	// The swapped-in controller carries the connection.
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&[0xab_u8; 64 * 1024][..]).await.unwrap();
	drop(send.finish());
	let mut recv = server.accept_uni().await.unwrap();
	let data = timeout(Duration::from_secs(10), recv.read_to_end(usize::MAX))
		.await
		.expect("timed out")
		.unwrap();
	assert_eq!(data.len(), 64 * 1024);
}

/// Wait until the peer's STOP_SENDING has been processed
async fn stop_sending_received(conn: &Connection) {
	timeout(Duration::from_secs(10), async {
		while conn.stats().frame_rx.stop_sending == 0 {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("no STOP_SENDING arrived");
}

/// A peer's stop code that arrived before a local reset still wins
#[tokio::test]
async fn stream_stop_before_reset_wins() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, server) = connect_self(&endpoint).await;
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	let recv = server.accept_uni().await.unwrap();
	recv.stop(5u32.into());
	stop_sending_received(&conn).await;

	let stopped = send.closed();
	send.reset(7u32.into());
	let stopped = timeout(Duration::from_secs(10), stopped).await;
	assert_eq!(stopped, Ok(Ok(Some(5u32.into()))));
}

/// A STOP_SENDING that arrives after a local reset no longer counts
#[tokio::test]
async fn stream_stop_after_reset_is_ignored() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, server) = connect_self(&endpoint).await;
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	let recv = server.accept_uni().await.unwrap();
	// Neither side runs in between, so the peer stops a stream it hasn't seen reset yet.
	let stopped = send.closed();
	send.reset(7u32.into());
	recv.stop(5u32.into());
	stop_sending_received(&conn).await;

	let stopped = timeout(Duration::from_secs(10), stopped).await;
	assert_eq!(stopped, Ok(Ok(None)));
}

/// A stop code that arrived first still wins once the reset stream is freed before the waiter polls
#[tokio::test]
async fn stream_stop_survives_freed_reset() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, server) = connect_self(&endpoint).await;
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	let id = send.id();
	let stopped = send.closed();
	let recv = server.accept_uni().await.unwrap();
	recv.stop(5u32.into());
	stop_sending_received(&conn).await;

	send.reset(7u32.into());
	timeout(Duration::from_secs(10), async {
		while conn.has_send_stream(id) {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the reset stream was never freed");
	let stopped = timeout(Duration::from_secs(10), stopped).await;
	assert_eq!(stopped, Ok(Ok(Some(5u32.into()))));
}

/// A local reset resolves `closed` without a stream event, even for a pending waiter.
#[tokio::test]
async fn stream_stopped_pending_across_reset() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, _server) = connect_self(&endpoint).await;
	for partial in [false, true] {
		let mut send = conn.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"he"[..]).await.unwrap();
		let offset = send.offset();
		send.write_all(&b"llo"[..]).await.unwrap();
		let unpolled = send.closed();
		let polled = tokio::spawn(crate::runtime::boxed(send.closed()));
		tokio::task::yield_now().await;
		assert!(!polled.is_finished());
		if partial {
			send.reset_at(offset, 7u32.into());
		} else {
			send.reset(7u32.into());
		}
		let polled = timeout(Duration::from_secs(10), polled).await;
		assert_eq!(
			polled.expect("polled never resolved").unwrap(),
			Ok(None),
			"partial: {partial}"
		);
		let unpolled = timeout(Duration::from_secs(10), unpolled).await;
		assert_eq!(unpolled, Ok(Ok(None)), "partial: {partial}");
	}
}

/// A `closed` future outliving its stream resolves on the drop reset
#[tokio::test]
async fn dropped_stream_resolves_stopped() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, _server) = connect_self(&endpoint).await;
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"truncated"[..]).await.unwrap();
	let id = send.id();
	let stopped = send.closed();
	drop(send);
	assert!(!conn.send_released(id), "the stopped future keeps the stream's end");
	let stopped = timeout(Duration::from_secs(10), stopped).await;
	assert_eq!(stopped, Ok(Ok(None)));
	assert!(conn.send_released(id), "the last stopped future releases the stream");
}

/// A `closed` future dropped while pending leaves the stream to release itself
#[tokio::test]
async fn stream_reset_releases_stopped() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, _server) = connect_self(&endpoint).await;
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	let id = send.id();
	{
		let mut stopped = pin!(send.closed());
		let poll = std::future::poll_fn(|cx| Poll::Ready(stopped.as_mut().poll(cx))).await;
		assert!(poll.is_pending());
	}
	assert!(!conn.send_released(id));
	send.reset(7u32.into());
	assert!(conn.send_released(id));
}

/// A blocked read wakes when the connection closes, and one dropped with its stream leaves no
/// waiter behind
#[tokio::test]
async fn dropped_read_leaves_no_waiter() {
	let _guard = subscribe();

	for drop_stream in [false, true] {
		let endpoint_factory = EndpointFactory::new();
		let server = endpoint_factory.endpoint();
		let server_address = server.local_addr();
		let client = endpoint_factory.endpoint();

		let server_task = tokio::spawn(crate::runtime::boxed(async move {
			let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
			let mut stream = conn.accept_uni().await.unwrap();

			// read "hello"
			let mut buf = [0u8; 5];
			stream.read_exact(&mut buf).await.unwrap();

			let (waker, wake_counter) = new_count_waker();
			let mut cx = Context::from_waker(&waker);
			// A blocking read registers its waiter with kuic.
			let mut buf = [0u8; 64];
			let mut buf = &mut buf[..];
			let mut read_fut = Box::pin(stream.read(&mut buf));
			assert!(matches!(read_fut.as_mut().poll(&mut cx), Poll::Pending));

			if !drop_stream {
				assert_eq!(wake_counter.wakes(), 0);
				// Closing the connection wakes the blocked reader.
				conn.close(0u32.into(), "done");
				assert_eq!(wake_counter.wakes(), 1);
			} else {
				// The dropped read took its waiter with it, so nothing is left to wake.
				drop(read_fut);
				drop(stream);
				assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
				conn.close(0u32.into(), "done");
				assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
			}
		}));

		let conn = client.dial(server_address, "localhost").unwrap().await.unwrap();
		let mut stream = conn.open_uni(Default::default()).await.unwrap();
		// need to send some data to actually start the stream
		stream.write_all(&b"hello"[..]).await.unwrap();

		server_task.await.unwrap();
	}
}

/// A lease wait belongs to its caller, so cancelling it leaves the live stream with no wakeup.
#[tokio::test]
async fn dropped_lease_waiter_leaves_no_registration() {
	let _guard = subscribe();
	for cancel in [false, true] {
		let endpoint = endpoint();
		let (dialed, accepted) = connect_self(&endpoint).await;
		let mut send = dialed.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"hello"[..]).await.unwrap();
		let mut recv = accepted.accept_uni().await.unwrap();
		recv.read_exact(&mut [0; 5]).await.unwrap();

		let (waker, counter) = new_count_waker();
		let waiter = kio::Waiter::new(waker);
		assert!(recv.poll_lease(&waiter, 1).is_pending());
		assert_eq!(counter.wakes(), 0);
		let waiter = if cancel {
			drop(waiter);
			None
		} else {
			Some(waiter)
		};
		accepted.close(0u32.into(), "done");
		assert_eq!(counter.wakes(), usize::from(!cancel));
		drop((waiter, recv));
	}
}

/// Test that dropping a `RecvStream` after cancelling a read and then
/// explicitly `stop`ing it doesn't panic.
#[tokio::test]
async fn recv_stream_cancel_stop_drop() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let server = {
		let _guard = error_span!("server").entered();
		factory.endpoint()
	};
	let server_addr = server.local_addr();

	let client = {
		let _guard = error_span!("client").entered();
		factory.endpoint()
	};
	let recv_dropped = tokio::sync::SetOnce::new();
	join!(
		async {
			let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
			let mut recv = conn.accept_uni().await.unwrap();
			// Create a future to read from the stream, poll it once, then immediately drop it
			{
				let fut = pin!(recv.read_to_end(usize::MAX));
				let mut cx = Context::from_waker(Waker::noop());
				assert!(fut.poll(&mut cx).is_pending());
			}
			recv_dropped.set(()).unwrap();
			recv.stop(0u32.into());
		},
		async {
			let conn = client.dial(server_addr, "localhost").unwrap().await.unwrap();
			let mut send = conn.open_uni(Default::default()).await.unwrap();
			_ = send.write_all(&b"hello"[..]).await;
			// Don't drop (finish) the send stream until the read has been
			// cancelled by the server, ensuring that read_to_end can't complete
			// immediately.
			recv_dropped.wait().await;
		},
	);
}

#[tokio::test(start_paused = true)]
async fn dropped_endpoint_cleans_up() {
	let _guard = subscribe();

	let endpoint = endpoint();
	let addr = endpoint.local_addr();
	drop(endpoint);
	// Let the driver task run; paused runtimes are guaranteed to drain pending work on sleep.
	sleep(Duration::from_millis(1)).await;
	UdpSocket::bind(addr).expect("the driver released the port");
}

/// Closing the endpoint releases its port even while connection handles outlive it, since every
/// connection sends through the endpoint rather than a socket of its own.
#[tokio::test]
async fn close_releases_the_port_under_live_connections() {
	let _guard = subscribe();

	let endpoint = endpoint();
	let addr = endpoint.local_addr();
	let conns = connect_self(&endpoint).await;
	endpoint.close(0u32.into(), "done").await;
	UdpSocket::bind(addr).expect("close released the port");
	drop(conns);
}

/// A connection whose driver ends early still counts as drained, so `close` does not wait on it
/// while the application holds the handle.
#[tokio::test]
async fn close_does_not_wait_on_a_dead_driver() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	let (server, client) = (factory.endpoint(), factory.endpoint());
	let _client = client.dial(server.local_addr(), "localhost").unwrap();
	let dead = server.accept().await.unwrap().accept().unwrap();
	// The driver panics on its first poll, and `dead` keeps the connection alive.
	dead.poison();
	timeout(Duration::from_secs(5), server.close(0u32.into(), "done"))
		.await
		.expect("close waited on a connection whose driver ended");
	drop(dead);
}

/// An embedder can keep an endpoint past its runtime and close it from a thread with none: the
/// stopped runtime already ended every connection, so the close returns, and its stall timer is
/// never polled on the stopped runtime.
#[test]
fn close_after_its_runtime_stopped_returns() {
	let _guard = subscribe();
	// Real sockets on an unpaused runtime run host timers.
	kio::clock::host_time();

	let runtime = rt_threaded();
	let (server, _conns) = runtime.block_on(async {
		let server = endpoint();
		let conns = connect_self(&server).await;
		(server, conns)
	});
	drop(runtime);
	// Dropping the worker pool must also join its reactor, even with live handles.
	assert!(server.inner.slot.is_released());
	futures::executor::block_on(server.close(0u32.into(), "done"));
	assert!(server.inner.slot.is_released());
}

/// A client that gives up a dial before its first flight leaves the server an Initial that
/// already carries its close, which the server accepts. That connection is no longer active, so
/// closing the server does not wait out a handshake timeout on it.
#[tokio::test(start_paused = true)]
async fn close_does_not_wait_on_a_dial_closed_before_its_first_flight() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	let (server, client) = (factory.endpoint(), factory.endpoint());
	// Dropped before the connection's driver ever runs, which closes it unanswered.
	drop(client.dial(server.local_addr(), "localhost").unwrap());
	let _accepted = server.accept().await.unwrap().accept().unwrap();

	let start = kio::clock::now();
	server.close(0u32.into(), "done").await;
	let elapsed = start.elapsed();
	assert_eq!(elapsed, Duration::ZERO, "waited {elapsed:?}");
}

/// The endpoint hears a connection's end exactly once: kuic hands its freed handle to the next
/// connection, which a repeat would remove.
#[tokio::test]
async fn a_dead_driver_reports_drained_once() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	// The first dial has an endpoint of its own, and outlives the test's accepts: dropping it
	// sends an Initial close that the server would accept as a new attempt.
	let (server, first_client, client) = (factory.endpoint(), factory.endpoint(), factory.endpoint());
	let _first = first_client.dial(server.local_addr(), "localhost").unwrap();
	let dead = server.accept().await.unwrap().accept().unwrap();
	dead.poison();
	timeout(Duration::from_secs(5), server.wait_all_draining())
		.await
		.expect("the dead connection never drained");

	// The next connection takes the freed handle, and survives the dead one's drop.
	let (conn, accepted) = tokio::try_join!(client.dial(server.local_addr(), "localhost").unwrap(), async {
		// The first dial still retransmits its Initial, which arrives as another attempt.
		loop {
			let incoming = server.accept().await.unwrap();
			if incoming.remote_address() == client.local_addr() {
				break incoming.accept().unwrap().await;
			}
			incoming.refuse();
		}
	})
	.unwrap();
	drop(dead);
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	let mut recv = accepted.accept_uni().await.unwrap();
	let mut buf = [0u8; 5];
	recv.read_exact(&mut buf).await.unwrap();
	assert_eq!(&buf, b"hello");
}

/// The endpoint hears nothing of a connection once told that it drained, not even kuic's own word
/// that it did.
#[tokio::test]
async fn a_drained_connection_tells_its_endpoint_nothing_more() {
	let _guard = subscribe();

	let endpoint = endpoint();
	let (client, _server) = connect_self(&endpoint).await;
	let heard = client.heard_from_drained();
	assert!(heard.is_empty(), "{heard:?}");
}

/// Closing right after a rebind releases the old port too, which the endpoint keeps receiving on
/// until traffic arrives on the new socket.
#[tokio::test]
async fn close_releases_the_port_left_by_a_rebind() {
	let _guard = subscribe();

	let endpoint = endpoint();
	let old = endpoint.local_addr();
	endpoint
		.rebind(bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap())
		.unwrap();
	endpoint.close(0u32.into(), "done").await;
	UdpSocket::bind(old).expect("close released the old port");
}

#[tokio::test]
async fn dropped_connection_cleans_up() {
	let _guard = subscribe();
	let endpoint = endpoint();
	join!(
		async {
			endpoint
				.dial(endpoint.local_addr(), "localhost")
				.unwrap()
				.await
				.unwrap()
		},
		async { endpoint.accept().await.unwrap().accept().unwrap().await.unwrap() }
	);
	endpoint.wait_idle().await;
}

/// Leases keep the connection window spent until consumed, while a reader waiting for more than
/// a stream window far smaller than it gets room for what it waits on; a lease outlives its
/// stream.
#[tokio::test]
async fn leases_spend_the_connection_window() {
	const WINDOW: usize = 32 * 1024;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	transport.limits.stream_receive_window = NonZeroU64::new(4096);
	let endpoint = endpoint_with_config(transport);

	let (client, server) = tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();
	let mut send = client.open_uni(Default::default()).await.unwrap();
	let writer = tokio::spawn(crate::runtime::boxed(async move {
		send.write_all(&[7; WINDOW + 500][..]).await.unwrap();
		send.finish();
	}));

	let mut recv = server.accept_uni().await.unwrap();
	assert_eq!(leased(&mut recv, WINDOW).await, WINDOW);
	let stats = server.stats().credit;
	assert_eq!((stats.leased, stats.available), (WINDOW as u64, 0));

	// Far below the usual update threshold, and still enough to unblock.
	consume(&mut recv, 100).await;
	assert_eq!(leased(&mut recv, WINDOW).await, WINDOW);
	assert_eq!(server.stats().credit.leased, WINDOW as u64);

	consume(&mut recv, WINDOW).await;
	assert_eq!(leased(&mut recv, 400).await, 400);
	let fin = kio::wait(|waiter| recv.poll_lease(waiter, 401).map_ok(|lease| lease.is_fin())).await;
	assert!(fin.unwrap(), "the FIN ends a wait for more");
	writer.await.unwrap();
	assert_eq!(server.stats().credit.leased, 400, "a lease outlives its stream");
	drop(recv);
	assert_eq!(server.stats().credit.leased, 0);
}

/// Two readers each waiting for more than the window can give both: the lower-priority stream
/// is evicted, and the other gets the window to itself.
#[tokio::test]
async fn stuck_window_evicts_the_lower_priority() {
	const WINDOW: usize = 32 * 1024;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	// Short of the window, so the first stream cannot keep the second from arriving.
	transport.limits.stream_receive_window = NonZeroU64::new(WINDOW as u64 / 4 * 3);
	let endpoint = endpoint_with_config(transport);

	let (client, server) = tokio::try_join!(endpoint.dial(endpoint.local_addr(), "localhost").unwrap(), async {
		endpoint.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();
	let streams = [
		client.open_uni(Default::default()).await.unwrap(),
		client.open_uni(Default::default()).await.unwrap(),
	];
	let low_id = streams[0].id();
	let writers = streams.map(|mut send| {
		let id = send.id();
		let writer = tokio::spawn(crate::runtime::boxed(async move {
			// Keep the low stream open: an acknowledged FIN wins over a later STOP_SENDING.
			if send.write_all(&[7; WINDOW][..]).await.is_ok() && id != low_id {
				send.finish().closed().await.unwrap()
			} else {
				send.closed().await.unwrap()
			}
		}));
		(id, writer)
	});

	let mut low = server.accept_uni().await.unwrap();
	let mut high = server.accept_uni().await.unwrap();
	if low.id() != low_id {
		std::mem::swap(&mut low, &mut high);
	}
	low.set_priority(-1);
	high.set_priority(1);
	let leased = tokio::join!(
		kio::wait(|waiter| low.poll_lease(waiter, WINDOW).map_ok(|lease| lease.remaining())),
		kio::wait(|waiter| high.poll_lease(waiter, WINDOW).map_ok(|mut lease| {
			let len = lease.remaining();
			lease.advance(len);
			lease.release();
			len
		})),
	);
	assert_eq!(leased, (Err(recv::Error::Evicted), Ok(WINDOW)));
	// A reader waiting for a reset instead of reading learns of it too.
	assert_eq!(low.received_reset().await, Err(recv::Error::Evicted));

	// The peer hears of the eviction once the stream is stopped. Drain the survivor to FIN
	// instead of dropping unread data, which would stop that stream too.
	drop(low);
	assert!(
		kio::wait(|waiter| high.poll_lease(waiter, 1).map_ok(|lease| lease.is_fin()))
			.await
			.unwrap()
	);
	for (id, writer) in writers {
		assert_eq!(writer.await.unwrap(), (id == low_id).then(|| 0u32.into()));
	}
}

/// Wait until `recv` leases at least `want` bytes, returning how many it leased.
async fn leased(recv: &mut recv::Stream, want: usize) -> usize {
	kio::wait(|waiter| recv.poll_lease(waiter, want).map_ok(|lease| lease.remaining()))
		.await
		.unwrap()
}

/// Consume the first `n` leased bytes of `recv`.
async fn consume(recv: &mut recv::Stream, n: usize) {
	kio::wait(|waiter| {
		recv.poll_lease(waiter, n).map_ok(|mut lease| {
			lease.advance(n);
			lease.release();
		})
	})
	.await
	.unwrap()
}

/// A lease owns its bytes and holds no lock, so the connection keeps moving its other streams
/// while one is held, and the lease may cross an await in a spawned task.
#[tokio::test]
async fn held_lease_does_not_stall_the_connection() {
	fn assert_send<T: Send>() {}
	assert_send::<recv::Lease<'static>>();

	let _guard = subscribe();
	let endpoint = endpoint();
	let (client, server) = connect_self(&endpoint).await;
	let mut held = client.open_uni(Default::default()).await.unwrap();
	held.write_all(&b"held"[..]).await.unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	let lease = recv.lease(4).await.unwrap();

	let mut other = client.open_uni(Default::default()).await.unwrap();
	other.write_all(&b"other"[..]).await.unwrap();
	other.finish();
	let mut other = server.accept_uni().await.unwrap();
	let read = timeout(Duration::from_secs(10), other.read_to_end(64)).await;
	assert_eq!(read.unwrap().unwrap(), b"other");

	assert_eq!(lease.chunk(), b"held");
	lease.release();
}

/// Once a read reaches the reset, kuic has freed the stream, so later reads, leases and
/// `received_reset` report the same reset instead of finding no stream.
#[tokio::test]
async fn reads_after_a_received_reset_fail_with_it() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (client, server) = connect_self(&endpoint).await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"x"[..]).await.unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	send.reset(VarInt::from_u32(7));

	// A read that hit the reset reads it again, never a clean end.
	let mut buf = Vec::with_capacity(8);
	loop {
		match timeout(Duration::from_secs(10), recv.read(&mut buf)).await.unwrap() {
			Ok(Some(_)) => {}
			res => {
				assert!(matches!(res, Err(recv::Error::Reset(_))), "{res:?}");
				break;
			}
		}
	}
	let read = recv.read(&mut Vec::with_capacity(8)).await;
	assert!(matches!(read, Err(recv::Error::Reset(_))), "{read:?}");

	let reset = timeout(Duration::from_secs(10), recv.received_reset()).await.unwrap();
	assert_eq!(reset.unwrap(), Some(VarInt::from_u32(7)));
	let lease = recv.lease(1).await.err();
	assert!(matches!(lease, Some(recv::Error::Reset(code)) if code == VarInt::from_u32(7)));
	let read = recv.read(&mut Vec::new()).await;
	assert!(
		matches!(read, Err(recv::Error::Reset(code)) if code == VarInt::from_u32(7)),
		"{read:?}"
	);
}

/// A lease wanting more than a reset stream has left fails with the reset, but leaves its
/// reliable bytes for a smaller lease.
#[tokio::test]
async fn a_failed_lease_keeps_a_reset_streams_reliable_bytes() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (client, server) = connect_self(&endpoint).await;
	let mut send = client.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"reliable"[..]).await.unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	let offset = send.offset();
	send.reset_at(offset, VarInt::from_u32(7));

	let lease = timeout(Duration::from_secs(10), recv.lease(16)).await.unwrap().err();
	assert!(
		matches!(lease, Some(recv::Error::Reset(code)) if code == VarInt::from_u32(7)),
		"{lease:?}"
	);
	assert_eq!(recv.received_reset().await.unwrap(), Some(VarInt::from_u32(7)));
	assert!(recv.poll_closed(&kio::Waiter::noop()).is_pending());
	let mut lease = recv.lease(8).await.unwrap();
	assert_eq!(lease.copy_to_bytes(8), &b"reliable"[..]);
	lease.release();
	let reset = recv.received_reset().await;
	assert_eq!(reset.unwrap(), Some(VarInt::from_u32(7)));
}

/// A close wait parked behind unread bytes still fails once the connection is lost, including
/// after a reset that delivers those bytes.
#[tokio::test]
async fn closed_behind_unread_bytes_fails_on_loss() {
	for reset in [false, true] {
		let _guard = subscribe();
		let endpoint = endpoint();
		let (client, server) = connect_self(&endpoint).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"abc"[..]).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		// Dropping the lease leaves its bytes unread.
		drop(timeout(Duration::from_secs(10), recv.lease(3)).await.unwrap().unwrap());
		if reset {
			let offset = send.offset();
			send.reset_at(offset, VarInt::from_u32(7));
			let code = timeout(Duration::from_secs(10), recv.received_reset()).await.unwrap();
			assert_eq!(code.unwrap(), Some(VarInt::from_u32(7)));
		}

		let mut closed = std::pin::pin!(kio::wait(|waiter| recv.poll_closed(waiter)));
		std::future::poll_fn(|cx| {
			assert!(closed.as_mut().poll(cx).is_pending(), "reset={reset}");
			Poll::Ready(())
		})
		.await;
		client.close(0u32.into(), "done");
		let res = timeout(Duration::from_secs(10), closed).await.unwrap();
		assert!(matches!(res, Err(recv::Error::Connection(_))), "reset={reset}: {res:?}");
	}
}

/// A tiny datagram, and a tiny stream frame taken from a lease, each reach the application in
/// an allocation of their own rather than as a slice of the receive batch they arrived in, which
/// their credit does not pay for.
#[tokio::test]
async fn tiny_frames_do_not_pin_receive_batches() {
	let _guard = subscribe();
	let endpoint = endpoint();
	let (client, server) = connect_self(&endpoint).await;

	client
		.send_datagram(Bytes::from_static(b"x"), Default::default())
		.unwrap();
	assert!(owns_exactly(server.recv_datagram().await.unwrap()));

	let mut send = client.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"y"[..]).await.unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	let taken = kio::wait(|waiter| {
		recv.poll_lease(waiter, 1).map_ok(|mut lease| {
			let len = lease.chunk().len();
			lease.copy_to_bytes(len)
		})
	})
	.await
	.unwrap();
	assert_eq!(taken, &b"y"[..]);
	assert!(owns_exactly(taken));
}

/// Whether `bytes` is the only handle on an allocation of exactly its own size.
fn owns_exactly(bytes: Bytes) -> bool {
	let len = bytes.len();
	bytes.try_into_mut().is_ok_and(|bytes| bytes.capacity() == len)
}

#[derive(Default)]
struct WakeCounter {
	wakes: AtomicUsize,
}

impl WakeCounter {
	fn wakes(&self) -> usize {
		self.wakes.load(Ordering::SeqCst)
	}
}

impl std::task::Wake for WakeCounter {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.wakes.fetch_add(1, Ordering::SeqCst);
	}
}

fn new_count_waker() -> (Waker, Arc<WakeCounter>) {
	let counter = Arc::new(WakeCounter::default());
	(Waker::from(counter.clone()), counter)
}

/// A dial to an address the host cannot route fails at once with `NO_VIABLE_PATH`, rather than at
/// the handshake timeout, so a dial race can move on to the next address.
///
/// Linux refuses a v4-mapped destination on an IPv6-only socket with `ENETUNREACH`, which makes an
/// unroutable family without touching the host's routes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn unroutable_dial_fails_with_no_viable_path() {
	let _guard = subscribe();

	let socket = socket2::Socket::new(
		socket2::Domain::IPV6,
		socket2::Type::DGRAM,
		Some(socket2::Protocol::UDP),
	)
	.unwrap();
	socket.set_only_v6(true).unwrap();
	socket
		.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0).into())
		.unwrap();
	let client = Endpoint::new(endpoint::Config::default(), UdpSocket::from(socket)).unwrap();

	let cert = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let mut roots = RootCertStore::empty();
	roots.add(cert.cert.into()).unwrap();
	let client_config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();

	let unroutable = SocketAddr::new(IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()), 1);
	let err = client
		.connect(&client_config, unroutable, "localhost")
		.unwrap()
		.await
		.expect_err("nothing can be sent to an unroutable address");

	// A swallowed send error waits out the handshake instead and reports `TimedOut`.
	let crate::quic::driver::connection::Error::TransportError(err) = err else {
		panic!("expected a transport error, got {err:?}");
	};
	assert_eq!(err.code, kuic::TransportErrorCode::NO_VIABLE_PATH);
}

/// Once established, a connection treats an unreachable destination as loss: a route that drops
/// for a moment, as when a client switches networks, must not end the connection.
#[tokio::test]
async fn unreachable_sends_are_loss_once_established() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	let server = factory.endpoint();
	let outage = Arc::new(Outage::default());
	let client = Endpoint::new(
		endpoint::Config::default(),
		Box::new(UnreachableSocket {
			inner: localhost_socket(),
			outage: outage.clone(),
		}) as Box<dyn AsyncUdpSocket>,
	)
	.unwrap();
	let mut roots = RootCertStore::empty();
	roots.add(factory.cert.cert.der().clone()).unwrap();
	client.set_default_client_config(client::Config::with_root_certificates(Arc::new(roots)).unwrap());

	let (client_conn, server_conn) = join!(
		async { client.dial(server.local_addr(), "localhost").unwrap().await },
		async { server.accept().await.unwrap().accept().unwrap().await }
	);
	let client_conn = client_conn.unwrap();
	let server_conn = server_conn.unwrap();

	outage.active.store(true, Ordering::SeqCst);
	let mut send = client_conn.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"hello"[..]).await.unwrap();
	send.finish();
	outage.dropped.notified().await;
	outage.active.store(false, Ordering::SeqCst);

	// The stream arrives on a retransmission once the route is back.
	let received = async {
		let mut recv = server_conn.accept_uni().await.unwrap();
		recv.read_to_end(usize::MAX).await.unwrap()
	};
	tokio::select! {
		received = received => assert_eq!(received, b"hello"),
		reason = client_conn.closed() => panic!("the outage closed the connection: {reason}"),
	}
}

/// A handshake that fails on an unreachable peer drains while the application holds its future.
#[tokio::test(start_paused = true)]
async fn unreachable_handshake_drains_while_held() {
	let _guard = subscribe();

	let factory = EndpointFactory::new();
	let key = PrivateKeyDer::Pkcs8(factory.cert.signing_key.serialize_der().into());
	let server_config =
		crate::quic::driver::server::Config::with_single_cert(vec![factory.cert.cert.der().clone()], key).unwrap();
	let outage = Arc::new(Outage::default());
	outage.active.store(true, Ordering::SeqCst);
	let server = Endpoint::new(
		endpoint::Config::default().with_server(server_config),
		Box::new(UnreachableSocket {
			inner: localhost_socket(),
			outage: outage.clone(),
		}) as Box<dyn AsyncUdpSocket>,
	)
	.unwrap();
	let client = factory.endpoint();

	let connecting = client.dial(server.local_addr(), "localhost").unwrap();
	let incoming = server.accept().await.unwrap();
	let connecting_server = incoming.accept().unwrap();
	// Stop the client retrying, which would only start new handshakes.
	drop(client.close(0u32.into(), "done"));
	drop(connecting);

	let crate::quic::driver::connection::Error::TransportError(err) = connecting_server.await.unwrap_err() else {
		panic!("expected a transport error");
	};
	assert_eq!(err.code, kuic::TransportErrorCode::NO_VIABLE_PATH);
	timeout(Duration::from_secs(60), server.wait_idle())
		.await
		.expect("the failed connection never drained out of the endpoint");
}

/// Whether [`UnreachableSocket`] is refusing sends, and a signal once it has refused one.
#[derive(Debug, Default)]
struct Outage {
	active: AtomicBool,
	dropped: tokio::sync::Notify,
}

/// Wraps a socket so that a test can make every send fail as though the peer had no route.
#[derive(Debug)]
struct UnreachableSocket {
	inner: Box<dyn AsyncUdpSocket>,
	outage: Arc<Outage>,
}

impl AsyncUdpSocket for UnreachableSocket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		self.inner.poll_recv(cx, bufs, meta)
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		if self.outage.active.load(Ordering::SeqCst) {
			self.outage.dropped.notify_one();
			return Err(io::ErrorKind::NetworkUnreachable.into());
		}
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}

	fn max_transmit_segments(&self) -> usize {
		self.inner.max_transmit_segments()
	}
}

/// A handshake the peer never answered has nobody to repeat its close to, so closing the endpoint
/// must not wait out a closing period for it.
#[tokio::test(start_paused = true)]
async fn close_during_handshake_does_not_wait_for_silent_peer() {
	let _guard = subscribe();
	let client = endpoint();
	// Bound but never read, so the handshake stays in flight.
	let silent = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
	let connect = client.dial(silent.local_addr().unwrap(), "localhost").unwrap();
	// Let the driver send the Initial.
	tokio::task::yield_now().await;

	let start = kio::clock::now();
	client.close(0u32.into(), "closing").await;
	let elapsed = start.elapsed();
	assert!(connect.await.is_err());
	assert_eq!(elapsed, Duration::ZERO, "waited {elapsed:?}");
}

/// A socket whose output can be held independently of QUIC's flow control.
#[cfg(feature = "test-support")]
#[derive(Debug)]
struct ControlledSocket {
	inner: super::sim::Socket,
	output: Arc<Mutex<ControlledOutput>>,
}

#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
struct ControlledOutput {
	blocked: bool,
	/// Sends that still pass while blocked
	allowed: usize,
	attempts: usize,
	writable: Option<Waker>,
	parked: kio::WaiterList,
}

#[cfg(feature = "test-support")]
impl ControlledOutput {
	/// Wait until a send parks on the blocked socket, past `attempts` earlier ones
	async fn parked(output: &Mutex<Self>, attempts: usize) {
		kio::wait(|waiter| {
			let mut output = output.lock().unwrap();
			if output.writable.is_some() && output.attempts > attempts {
				return Poll::Ready(());
			}
			waiter.register(&mut output.parked);
			Poll::Pending
		})
		.await;
	}

	/// Let `sends` more through, keeping the socket blocked once they are spent, or every one
	/// with `None`
	fn release(output: &Mutex<Self>, sends: Option<usize>) {
		let waker = {
			let mut output = output.lock().unwrap();
			match sends {
				Some(sends) => output.allowed = sends,
				None => output.blocked = false,
			}
			output.writable.take().unwrap()
		};
		waker.wake();
	}
}

/// A client connected to a server whose output the test holds, with the handshake settled
#[cfg(feature = "test-support")]
struct Controlled {
	output: Arc<Mutex<ControlledOutput>>,
	_client: Endpoint,
	server: Endpoint,
	/// The client's end
	conn: Connection,
	/// The server's end, which sends through the held socket
	peer: Connection,
}

#[cfg(feature = "test-support")]
impl Controlled {
	async fn connect() -> Self {
		let network = super::sim::Network::new(1);
		let client_addr = SocketAddr::from(([10, 0, 0, 1], 4433));
		let server_addr = SocketAddr::from(([10, 0, 0, 2], 443));
		let factory = EndpointFactory::new();
		let mut transport = transport::Config::default();
		transport.idle_timeout = None;
		let mut roots = RootCertStore::empty();
		roots.add(factory.cert.cert.der().clone()).unwrap();
		let mut config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
		config.transport = transport.clone();
		let output = Arc::new(Mutex::new(ControlledOutput::default()));
		let socket: Box<dyn AsyncUdpSocket> = Box::new(ControlledSocket {
			inner: network.bind(server_addr),
			output: output.clone(),
		});
		let client = Endpoint::new(endpoint::Config::default(), network.bind(client_addr)).unwrap();
		let server = Endpoint::new(
			endpoint::Config::default().with_server(factory.server_config(transport)),
			socket,
		)
		.unwrap();
		let (conn, peer) = tokio::try_join!(client.connect(&config, server_addr, "localhost").unwrap(), async {
			server.accept().await.unwrap().accept().unwrap().await
		})
		.unwrap();

		// Settle the server's handshake flight and FIN before holding an ACK-only packet.
		let warmup = peer.open_uni(Default::default()).await.unwrap().finish();
		assert_eq!(warmup.await, Ok(None));
		// Retire handshake keys on the simulated clock before blocking its next send.
		sleep(Duration::from_secs(1)).await;

		Self {
			output,
			_client: client,
			server,
			conn,
			peer,
		}
	}
}

#[cfg(feature = "test-support")]
impl AsyncUdpSocket for ControlledSocket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		// Once output stalls, suppress further ingress too, so the peer's retransmits cannot
		// accidentally drive the close timer for us.
		if self.output.lock().unwrap().writable.is_some() {
			return Poll::Pending;
		}
		self.inner.poll_recv(cx, bufs, meta)
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		{
			let mut output = self.output.lock().unwrap();
			if output.blocked {
				if output.allowed == 0 {
					return Err(io::ErrorKind::WouldBlock.into());
				}
				output.allowed -= 1;
			}
		}
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		let mut output = self.output.lock().unwrap();
		if !output.blocked || output.allowed > 0 {
			return Poll::Ready(Ok(()));
		}
		output.attempts += 1;
		output.writable = Some(cx.waker().clone());
		output.parked.wake();
		Poll::Pending
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}
}

/// Output resumes on release, and closing never depends on that release.
#[cfg(feature = "test-support")]
#[test]
fn a_close_behind_a_blocked_socket_is_bounded() {
	for release in [false, true] {
		kio::clock::sim::run(async {
			let Controlled {
				output,
				server,
				conn,
				peer,
				..
			} = Controlled::connect().await;

			output.lock().unwrap().blocked = true;
			let mut stream = conn.open_uni(Default::default()).await.unwrap();
			stream.write_all(&b"held"[..]).await.unwrap();
			let finished = stream.finish();
			ControlledOutput::parked(&output, 0).await;

			// Consume any transmit registration left from before the socket blocked. The driver
			// must park again without polling transmission, which would consume a packet.
			let attempts = output.lock().unwrap().attempts;
			peer.send_datagram(Bytes::from_static(b"queued"), Default::default())
				.unwrap();
			ControlledOutput::parked(&output, attempts).await;

			if release {
				ControlledOutput::release(&output, None);
				let mut received = peer.accept_uni().await.unwrap();
				assert_eq!(received.read_to_end(4).await.unwrap(), b"held");
				assert_eq!(finished.await, Ok(None));
			}

			peer.close(0u32.into(), "closed while blocked");
			// With zero path latency, three PTOs take about 78 ms. Closing must use that
			// deadline rather than the unrelated timer left from the handshake.
			timeout(Duration::from_secs(1), async {
				server.wait_all_draining().await;
				server.wait_idle().await;
			})
			.await
			.expect("socket backpressure held the closing period open");
			if !release {
				assert!(output.lock().unwrap().blocked);
			}
		});
	}
}

/// A peer that stopped answering, its link cut, does not hold the close open past the closing
/// period: every connection has a timer left to end its activity, with no idle timeout to help.
#[cfg(feature = "test-support")]
#[test]
fn close_ends_at_the_closing_period_for_a_silent_peer() {
	kio::clock::sim::run(async {
		let network = super::sim::Network::new(1);
		let client_addr = SocketAddr::from(([10, 0, 0, 1], 4433));
		let server_addr = SocketAddr::from(([10, 0, 0, 2], 443));
		let factory = EndpointFactory::new();
		let mut transport = transport::Config::default();
		transport.idle_timeout = None;
		let mut roots = RootCertStore::empty();
		roots.add(factory.cert.cert.der().clone()).unwrap();
		let mut config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
		config.transport = transport.clone();
		let client = Endpoint::new(endpoint::Config::default(), network.bind(client_addr)).unwrap();
		let server = Endpoint::new(
			endpoint::Config::default().with_server(factory.server_config(transport)),
			network.bind(server_addr),
		)
		.unwrap();
		let (_conn, _peer) = tokio::try_join!(client.connect(&config, server_addr, "localhost").unwrap(), async {
			server.accept().await.unwrap().accept().unwrap().await
		})
		.unwrap();

		for (from, to) in [(client_addr, server_addr), (server_addr, client_addr)] {
			network.path(from, to, |path| path.link.loss = 1.0);
		}
		let start = kio::clock::now();
		server.close(0u32.into(), "done").await;
		let elapsed = start.elapsed();
		assert!(elapsed <= Duration::from_secs(5), "waited {elapsed:?}");
	});
}

/// A close that outlasts [`CLOSE_STALL`] logs once which connections it waits on and where each
/// stands, and still ends only when they do.
#[cfg(feature = "test-support")]
#[tracing_test::traced_test]
#[test]
fn a_stalled_close_reports_its_connections() {
	kio::clock::sim::run(async {
		let network = super::sim::Network::new(1);
		let client_addr = SocketAddr::from(([10, 0, 0, 1], 4433));
		let server_addr = SocketAddr::from(([10, 0, 0, 2], 443));
		// A round trip of 6 s stretches the closing period, three PTOs, to its limit.
		for (from, to) in [(client_addr, server_addr), (server_addr, client_addr)] {
			network.path(from, to, |path| path.latency = Duration::from_secs(3));
		}
		let factory = EndpointFactory::new();
		let mut transport = transport::Config::default();
		transport.idle_timeout = None;
		let mut roots = RootCertStore::empty();
		roots.add(factory.cert.cert.der().clone()).unwrap();
		let mut config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
		config.transport = transport.clone();
		let client = Endpoint::new(endpoint::Config::default(), network.bind(client_addr)).unwrap();
		let server = Endpoint::new(
			endpoint::Config::default().with_server(factory.server_config(transport)),
			network.bind(server_addr),
		)
		.unwrap();
		let (_conn, _peer) = tokio::try_join!(client.connect(&config, server_addr, "localhost").unwrap(), async {
			server.accept().await.unwrap().accept().unwrap().await
		})
		.unwrap();

		for (from, to) in [(client_addr, server_addr), (server_addr, client_addr)] {
			network.path(from, to, |path| path.link.loss = 1.0);
		}
		let start = kio::clock::now();
		server.close(0u32.into(), "done").await;
		let elapsed = start.elapsed();
		assert!(
			elapsed > super::endpoint::CLOSE_STALL,
			"ended at {elapsed:?}, before the stall"
		);
	});
	assert!(logs_contain("still waiting for connections"));
	assert!(logs_contain("close_event_seen=true"));
	assert!(logs_contain("drained_reported=false"));
}

/// What arrived before a close stays readable for as long as a handle is left, even past the
/// driver, and goes with the last one rather than with the closing period.
#[cfg(feature = "test-support")]
#[test]
fn a_closed_connection_keeps_unread_data_only_for_its_handles() {
	kio::clock::sim::run(async {
		for outlives_driver in [false, true] {
			let Controlled { conn, peer, .. } = Controlled::connect().await;
			let mut streams = Vec::new();
			for _ in 0..2 {
				let mut stream = conn.open_uni(Default::default()).await.unwrap();
				stream.write_all(&b"unread"[..]).await.unwrap();
				streams.push(stream);
			}
			for _ in 0..2 {
				conn.send_datagram(Bytes::from_static(b"unread"), Default::default())
					.unwrap();
			}
			let accepted = peer.accept_uni().await.unwrap();
			let id = accepted.id();
			sleep(Duration::from_secs(1)).await;

			conn.close(0u32.into(), "done");
			peer.closed().await;
			if outlives_driver {
				sleep(Duration::from_secs(60)).await;
			}
			assert_eq!(peer.recv_datagram().await.unwrap(), "unread");

			let inner = peer.inner();
			drop(peer);
			drop(accepted);
			let mut state = inner.state.lock();
			assert_eq!(state.inner.is_drained(), outlives_driver);
			let waiter = kio::Waiter::noop();
			assert!(state.inner.recv_stream(id).stop(0u32.into()).is_err());
			if !outlives_driver {
				assert!(matches!(
					state.inner.datagrams().poll_recv(&waiter),
					Poll::Ready(Err(_))
				));
				assert!(matches!(
					state.inner.streams().poll_accept(&waiter, kuic::stream::Dir::Uni),
					Poll::Ready(Err(_))
				));
			}
		}
	});
}

/// A datagram the socket held from before a local close is not the CONNECTION_CLOSE, so
/// sending it leaves `closed` waiting for the close itself.
#[cfg(feature = "test-support")]
#[test]
fn closed_waits_past_a_datagram_held_from_before_the_close() {
	use futures::FutureExt;

	kio::clock::sim::run(async {
		let Controlled { output, conn, peer, .. } = Controlled::connect().await;

		output.lock().unwrap().blocked = true;
		peer.send_datagram(Bytes::from_static(b"held"), Default::default())
			.unwrap();
		ControlledOutput::parked(&output, 0).await;
		peer.close(7u32.into(), "bye");

		// Send only the held datagram, so the close behind it parks.
		let attempts = output.lock().unwrap().attempts;
		ControlledOutput::release(&output, Some(1));
		ControlledOutput::parked(&output, attempts).await;
		assert_eq!(output.lock().unwrap().allowed, 0, "the held datagram was not sent");
		assert!(
			peer.closed().now_or_never().is_none(),
			"resolved before the close was sent"
		);

		ControlledOutput::release(&output, None);
		assert!(matches!(
			wait_closed(&peer).await,
			crate::quic::driver::connection::Error::LocallyClosed { .. }
		));
		assert!(matches!(
			wait_closed(&conn).await,
			crate::quic::driver::connection::Error::ApplicationClosed(_)
		));
	});
}

/// A finished handle keeps the terminal outcome when driven as a future or a caller-owned poll.
#[tokio::test]
async fn finished_waits_keep_the_terminal_outcome() {
	for stopped in [false, true] {
		let endpoint = endpoint();
		let (conn, peer) = connect_self(&endpoint).await;
		let mut stream = conn.open_uni(Default::default()).await.unwrap();
		stream.write_all(&b"data"[..]).await.unwrap();
		let received = peer.accept_uni().await.unwrap();
		let finished = stream.finish();
		if stopped {
			received.stop(42u32.into());
		} else {
			peer.close(5u32.into(), "connection lost before FIN was acknowledged");
		}
		let polled = kio::wait(|waiter| finished.poll_closed(waiter)).await;
		let awaited = finished.await;
		assert_eq!(polled, awaited);
		if stopped {
			assert_eq!(awaited, Ok(Some(42u32.into())));
		} else {
			assert!(matches!(awaited, Err(send::Error::Connection(_))));
		}
	}
}

/// A datagram sent once the connection is lost reports the loss, whether closed locally,
/// still owing the peer its CONNECTION_CLOSE, or by the peer.
#[tokio::test]
async fn a_lost_connection_fails_datagrams_with_its_reason() {
	use crate::quic::driver::{connection, datagram};

	let endpoint = endpoint();
	let (conn, peer) = connect_self(&endpoint).await;
	conn.close(7u32.into(), "bye");
	let sent = conn.send_datagram(Bytes::from_static(b"late"), Default::default());
	assert!(
		matches!(&sent, Err(datagram::Error::Connection(connection::Error::LocallyClosed { code, .. })) if *code == 7u32.into()),
		"got {sent:?}"
	);

	wait_closed(&peer).await;
	let sent = peer.send_datagram(Bytes::from_static(b"late"), Default::default());
	assert!(
		matches!(
			&sent,
			Err(datagram::Error::Connection(connection::Error::ApplicationClosed(_)))
		),
		"got {sent:?}"
	);
}

/// A local close resolves `closed` once the driver has sent the CONNECTION_CLOSE, as on the
/// other backends, so a caller that exits the moment it resolves still tells the peer.
#[tokio::test]
async fn closed_waits_for_the_close_to_be_sent() {
	use futures::FutureExt;

	let _guard = subscribe();
	let endpoint = endpoint();
	let (conn, server) = connect_self(&endpoint).await;
	let sent = conn.stats().udp_tx.datagrams;
	conn.close(7u32.into(), "bye");
	assert!(conn.closed().now_or_never().is_none(), "nothing has sent the close yet");
	assert!(matches!(
		wait_closed(&conn).await,
		crate::quic::driver::connection::Error::LocallyClosed { .. }
	));
	assert!(
		conn.stats().udp_tx.datagrams > sent,
		"resolved before the close was sent"
	);
	assert!(matches!(
		wait_closed(&server).await,
		crate::quic::driver::connection::Error::ApplicationClosed(_)
	));
}

/// An endpoint's close is the first close of each of its connections, so a connection closed
/// after it, before its driver ran to take the endpoint's, still sends the endpoint's reason.
#[tokio::test]
async fn an_endpoint_close_wins_over_a_later_connection_close() {
	let _guard = subscribe();
	let factory = EndpointFactory::new();
	let client = factory.endpoint();
	let server = factory.endpoint();
	let (conn, peer) = tokio::try_join!(client.dial(server.local_addr(), "localhost").unwrap(), async {
		server.accept().await.unwrap().accept().unwrap().await
	})
	.unwrap();

	// Neither driver runs between these: the test's runtime has one thread.
	let closing = client.close(3u32.into(), "endpoint");
	conn.close(7u32.into(), "connection");
	closing.await;

	match wait_closed(&peer).await {
		crate::quic::driver::connection::Error::ApplicationClosed(close) => {
			assert_eq!((close.error_code, close.reason.as_str()), (3u32.into(), "endpoint"));
		}
		other => panic!("the peer saw {other:?}, not the endpoint's close"),
	}
}

/// Observing a reset frees nothing: the bytes before it stay readable, and the stream keeps its
/// slot until a read reaches the reset, or the reader stops or drops it.
#[tokio::test]
async fn observed_reset_holds_the_stream_slot_until_released() {
	#[derive(Debug, Clone, Copy)]
	enum Release {
		Read,
		Stop,
		Drop,
	}
	for release in [Release::Read, Release::Stop, Release::Drop] {
		let _guard = subscribe();
		let mut config = transport::Config::default();
		config.limits.max_streams = NonZeroU64::new(1);
		let endpoint = endpoint_with_config(config);
		let (client, server) = connect_self(&endpoint).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"abc"[..]).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		let offset = send.offset();
		send.reset_at(offset, VarInt::from_u32(7));

		let reset = timeout(Duration::from_secs(10), recv.received_reset()).await.unwrap();
		assert_eq!(reset.unwrap(), Some(VarInt::from_u32(7)), "{release:?}");
		assert_eq!(recv.received_reset().await.unwrap(), Some(VarInt::from_u32(7)));
		assert!(recv.poll_closed(&kio::Waiter::noop()).is_pending(), "{release:?}");
		match release {
			Release::Read => {
				let read = recv.read_to_end(3).await;
				assert!(matches!(read, Err(recv::Error::Reset(code)) if code == VarInt::from_u32(7)));
				assert_eq!(recv.received_reset().await.unwrap(), Some(VarInt::from_u32(7)));
				let mut lease = recv.lease(0).await.unwrap_err();
				assert!(matches!(lease, recv::Error::Reset(code) if code == VarInt::from_u32(7)));
				lease = recv.lease(1).await.unwrap_err();
				assert_eq!(lease, recv::Error::Reset(VarInt::from_u32(7)));
			}
			Release::Stop => {
				assert_eq!(recv.read_chunk(8).await.unwrap().unwrap(), &b"abc"[..]);
				recv.stop(VarInt::from_u32(0));
			}
			Release::Drop => drop(recv),
		}
		let next = timeout(Duration::from_secs(10), client.open_uni(Default::default())).await;
		assert!(next.unwrap().is_ok(), "{release:?}");
	}
}

#[tokio::test]
async fn consumed_fin_returns_the_stream_slot() {
	for together in [true, false] {
		let _guard = subscribe();
		let mut config = transport::Config::default();
		config.limits.max_streams = NonZeroU64::new(1);
		let endpoint = endpoint_with_config(config);
		let (client, server) = connect_self(&endpoint).await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"abc"[..]).await.unwrap();
		let mut recv = server.accept_uni().await.unwrap();
		if together {
			send.finish();
			let mut lease = recv.lease(4).await.unwrap();
			assert!(lease.is_fin());
			assert_eq!(lease.copy_to_bytes(3), &b"abc"[..]);
			lease.release();
		} else {
			assert_eq!(recv.read_chunk(3).await.unwrap().unwrap(), &b"abc"[..]);
			send.finish();
		}
		assert!(recv.read_chunk(1).await.unwrap().is_none());
		let eof = recv.lease(1).await.unwrap();
		assert!(eof.is_fin() && !eof.has_remaining());
		eof.release();
		let next = client.open_uni(Default::default()).await.unwrap();
		drop((recv, next));
	}
}

#[cfg(feature = "test-support")]
#[test]
fn fin_lease_survives_a_later_reset() {
	kio::clock::sim::run(async {
		let link = Controlled::connect().await;
		// Hold the ACK so the sender can still reset its finished stream.
		link.output.lock().unwrap().blocked = true;
		let mut send = link.conn.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"abc"[..]).await.unwrap();
		let fin = send.finish();
		let mut recv = link.peer.accept_uni().await.unwrap();
		let mut lease = recv.lease(4).await.unwrap();
		assert!(lease.is_fin());
		fin.reset(7u32.into());
		ControlledOutput::parked(&link.output, 0).await;
		ControlledOutput::release(&link.output, None);

		let marker = link.conn.open_uni(Default::default()).await.unwrap().finish();
		marker.await.unwrap();
		assert!(link.peer.stats().frame_rx.reset_stream > 0);
		assert_eq!(lease.copy_to_bytes(1), &b"a"[..]);
		lease.release();
		assert!(recv.poll_received_reset(&kio::Waiter::noop()).is_pending());
		assert_eq!(recv.read_to_end(3).await.unwrap(), b"bc");
		assert_eq!(recv.received_reset().await.unwrap(), None);
	});
}

#[test]
fn connection_wakes_wait_until_unlock() {
	let mutex = super::mutex::Mutex::new(());
	let (waker, counter) = new_count_waker();
	let waiter = kio::Waiter::new(waker);
	let mut list = kio::WaiterList::new();
	list.register(&waiter);
	let guard = mutex.lock();
	list.wake();
	assert_eq!(counter.wakes(), 0);
	drop(guard);
	assert_eq!(counter.wakes(), 1);
}

#[cfg(feature = "test-support")]
#[test]
fn dropping_after_the_final_write_delivers_data_and_fin_together() {
	use moq_net::transport::poll::SendStream as _;
	kio::clock::sim::run(async {
		let link = Controlled::connect().await;
		let client = crate::quic::web::Session::raw(link.conn.clone());
		let mut send = client.open_uni(Default::default()).await.unwrap();
		let before = link.conn.stats().frame_tx.stream;
		let mut data = &b"last"[..];
		assert!(matches!(
			send.poll_write_buf_fin(&kio::Waiter::noop(), &mut data),
			Poll::Ready(Ok(4))
		));
		// No yield to the driver or the peer before drop.
		drop(send);
		let mut recv = link.peer.accept_uni().await.unwrap();
		let mut lease = recv.lease(4).await.unwrap();
		assert!(lease.is_fin());
		assert_eq!(lease.copy_to_bytes(4), &b"last"[..]);
		lease.release();
		assert_eq!(link.conn.stats().frame_tx.stream - before, 1);
	});
}

#[cfg(feature = "test-support")]
#[test]
fn close_capsule_and_fin_share_a_stream_frame() {
	use crate::quic::web;
	kio::clock::sim::run(async {
		let link = Controlled::connect().await;
		// Drain the fixture's warmup stream before HTTP/3 accepts its control stream.
		let mut warmup = link.conn.accept_uni().await.unwrap();
		assert!(warmup.read_chunk(1).await.unwrap().is_none());
		let (client, server) = tokio::try_join!(
			web::Session::connect(link.conn.clone(), url::Url::parse("https://localhost/").unwrap()),
			async { web::Request::accept(link.peer.clone()).await?.ok().await },
		)
		.unwrap();
		let before = link.peer.stats().frame_tx.stream;
		server.close(2, "unauthorized");
		assert!(matches!(client.closed().await, web::Error::Closed(2, reason) if reason == "unauthorized"));
		assert_eq!(link.peer.stats().frame_tx.stream - before, 1);
	});
}

// Zero-length IDs route short headers by address, giving us opaque kuic events without
// running a handshake or relying on a randomly chosen connection ID.
fn packets() -> impl FnMut() -> kuic::ConnectionEvent {
	use kuic::endpoint::{Config, DatagramEvent, Dial, Endpoint, Received};
	let mut config = Config::default();
	config.cid_generator = Some(Arc::new(|| Box::new(kuic::RandomConnectionIdGenerator::new(0))));
	let mut endpoint = Endpoint::new(config, true).unwrap();
	let remote = "127.0.0.1:443".parse().unwrap();
	let client = kuic::client::Config::with_root_certificates(EndpointFactory::new().roots()).unwrap();
	let now = kio::clock::Instant::now();
	endpoint
		.connect(
			now,
			Dial {
				config: &client,
				remote,
				server_name: "localhost",
			},
		)
		.unwrap();
	move || {
		let packet = Received {
			remote,
			local_ip: None,
			ecn: None,
			data: bytes::BytesMut::from(&[0x40; 32][..]),
			arrival: None,
		};
		let Some(DatagramEvent::ConnectionEvent(_, event)) = endpoint.handle(now, packet, &mut Vec::new()) else {
			panic!("expected a routed packet")
		};
		event
	}
}

#[test]
fn a_full_connection_drops_only_new_datagrams() {
	use super::{ConnectionEvent, IO_LOOP_BOUND, events::channel};
	let mut packet = packets();
	let (tx, mut rx) = channel(64);
	let mut cx = Context::from_waker(Waker::noop());
	// A last GRO batch can arrive one packet before the endpoint would yield.
	let capacity = IO_LOOP_BOUND - 1 + kuic_sock::udp::BATCH_SIZE * 64;
	for _ in 0..=capacity {
		tx.send(ConnectionEvent::Datagram(packet())).unwrap();
	}
	tx.send(ConnectionEvent::Rebind).unwrap();
	tx.send(ConnectionEvent::NewIdentifiers(packet())).unwrap();
	tx.send(ConnectionEvent::Close {
		error_code: VarInt::from_u32(0),
		reason: String::new(),
	})
	.unwrap();
	assert_eq!(rx.close(), Some((VarInt::from_u32(0), String::new())));
	drop(tx);
	for _ in 0..capacity {
		assert!(matches!(
			rx.poll_recv(&mut cx),
			Poll::Ready(Some(ConnectionEvent::Datagram(_)))
		));
	}
	assert!(matches!(
		rx.poll_recv(&mut cx),
		Poll::Ready(Some(ConnectionEvent::Rebind))
	));
	assert!(matches!(
		rx.poll_recv(&mut cx),
		Poll::Ready(Some(ConnectionEvent::NewIdentifiers(_)))
	));
	assert!(matches!(
		rx.poll_recv(&mut cx),
		Poll::Ready(Some(ConnectionEvent::Close { .. }))
	));
	assert!(matches!(rx.poll_recv(&mut cx), Poll::Ready(None)));
}
