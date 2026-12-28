//! A permanently dropped UDP flow must not strand a reconnecting client.

use std::{
	collections::{HashMap, HashSet},
	io::IoSliceMut,
	net::{IpAddr, Ipv4Addr, SocketAddr},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use kuic_sock::udp::{RecvMeta, Transmit};
use moq_tokio::{
	Client, Connecting, Connection,
	quic::driver::{endpoint::AsyncUdpSocket, sim},
};
use tokio::sync::mpsc;

pub(crate) const DIAL: Duration = Duration::from_secs(1);

/// The peer and its [`Proxy`], together because a GOAWAY redirect may not leave the host.
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
pub(crate) const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

/// Run `test` on a simulated network, failing once it stalls for a simulated minute.
pub(crate) fn run<F: Future<Output = ()>>(test: impl FnOnce(Net) -> F) {
	kio::clock::sim::run(async {
		kio::clock::timeout(Duration::from_secs(60), test(Net(sim::Network::new(0))))
			.await
			.expect("the test stalled");
	});
}

/// The network a test's endpoints and [`Proxy`] share.
pub(crate) struct Net(sim::Network);

impl Net {
	pub(crate) fn host(&self, ip: IpAddr) -> sim::Host {
		self.0.host(ip)
	}

	/// Lose every datagram between `a` and `b`, as when a device leaves the network one is on.
	pub(crate) fn cut(&self, a: SocketAddr, b: SocketAddr) {
		for (from, to) in [(a, b), (b, a)] {
			self.0.path(from, to, |path| path.link.loss = 1.0);
		}
	}

	/// A server for clients to dial, and each session it accepts with the address it came from.
	pub(crate) async fn peer(&self) -> (SocketAddr, mpsc::UnboundedReceiver<(SocketAddr, moq_net::Session)>) {
		let listener = listen(Some(self.host(PEER)), None).await;
		let addr = listener.local_addr().unwrap();
		let (send, recv) = mpsc::unbounded_channel();
		drop(kio::clock::sim::spawn(accept(listener, send)));
		(addr, recv)
	}

	/// A client on [`CLIENT`] bound to `port`, or an ephemeral one for 0.
	pub(crate) fn client(&self, port: u16) -> Client {
		client(SocketAddr::new(CLIENT, port), Some(self.host(CLIENT)))
	}

	pub(crate) fn proxy(&self, upstream: SocketAddr) -> Proxy {
		let front = Arc::new(self.0.bind(SocketAddr::new(PEER, 0)));
		let addr = front.local_addr().unwrap();
		let (send, sources) = mpsc::unbounded_channel();
		let blocked = Arc::new(Mutex::new(HashSet::new()));
		let rebind = Arc::new(AtomicBool::new(false));
		let (network, drop_sources, change_port) = (self.0.clone(), blocked.clone(), rebind.clone());
		drop(kio::clock::sim::spawn(async move {
			let mut heard = HashSet::new();
			let mut flows = HashMap::<SocketAddr, Arc<sim::Socket>>::new();
			loop {
				let (source, datagram) = receive(&front).await;
				if heard.insert(source) {
					// The test may have finished with the sources.
					let _ = send.send(source);
				}
				if drop_sources.lock().unwrap().contains(&source) {
					continue;
				}
				if change_port.swap(false, Ordering::Relaxed) {
					flows.remove(&source);
				}
				let back = flows.entry(source).or_insert_with(|| {
					let back = Arc::new(network.bind(SocketAddr::new(PEER, 0)));
					let (front, reply) = (front.clone(), back.clone());
					drop(kio::clock::sim::spawn(async move {
						loop {
							let (_, datagram) = receive(&reply).await;
							send_to(&front, source, &datagram);
						}
					}));
					back
				});
				send_to(back, upstream, &datagram);
			}
		}));
		Proxy {
			addr,
			sources,
			blocked,
			rebind,
		}
	}
}

/// The next datagram and its sender.
async fn receive(socket: &sim::Socket) -> (SocketAddr, Vec<u8>) {
	let mut contents = vec![0; 65536];
	let mut meta = [RecvMeta::default()];
	std::future::poll_fn(|cx| socket.poll_recv(cx, &mut [IoSliceMut::new(&mut contents)], &mut meta))
		.await
		.unwrap();
	contents.truncate(meta[0].len);
	(meta[0].addr, contents)
}

fn send_to(socket: &sim::Socket, destination: SocketAddr, contents: &[u8]) {
	socket
		.try_send(&Transmit {
			destination,
			contents,
			ecn: None,
			segment_size: None,
			src_ip: None,
		})
		.unwrap();
}

/// Each source gets an independent upstream socket, and a blocked source is
/// black-holed. Report each source only once.
pub(crate) struct Proxy {
	pub(crate) addr: SocketAddr,
	pub(crate) sources: mpsc::UnboundedReceiver<SocketAddr>,
	blocked: Arc<Mutex<HashSet<SocketAddr>>>,
	rebind: Arc<AtomicBool>,
}

/// Listen on `host`, or on a real loopback socket without one.
pub(crate) async fn listen(
	host: Option<sim::Host>,
	provider: Option<moq_tokio::crypto::Provider>,
) -> moq_tokio::Listener {
	let ip = host.as_ref().map_or(Ipv4Addr::LOCALHOST.into(), sim::Host::ip);
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some(moq_tokio::listen::Bind::Addr(SocketAddr::new(ip, 0)));
	let mut tls = moq_tokio::tls::Listen::default();
	tls.generate = vec!["localhost".into()];
	tls.provider = provider;
	config.tls = Some(tls.load().unwrap());
	config.sim = host;
	config.init().unwrap().listen().await.unwrap()
}

/// Accept every session, reporting it with the address it came from.
pub(crate) async fn accept(
	mut listener: moq_tokio::Listener,
	sessions: mpsc::UnboundedSender<(SocketAddr, moq_net::Session)>,
) {
	while let Ok(request) = listener.accept().await {
		let remote = request.link().remote.unwrap();
		let session = request.ok().await.unwrap();
		sessions.send((remote, session)).unwrap();
	}
}

/// Trust any server, on `provider` or the process default.
pub(crate) fn insecure(provider: Option<moq_tokio::crypto::Provider>) -> moq_tokio::tls::Connect {
	let mut tls = moq_tokio::tls::Connect::default();
	tls.trust = moq_tokio::tls::Trust::Insecure;
	tls.provider = provider;
	tls
}

/// Dials that fail after [`DIAL`] and redial at once.
pub(crate) fn template() -> moq_tokio::connect::Config {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.timeout = Some(DIAL.into());
	config.backoff.initial = Some(Duration::ZERO.into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.websocket.enabled = Some(false);
	config
}

/// A client bound to `bind`, on `host` or on a real socket without one.
fn client(bind: SocketAddr, host: Option<sim::Host>) -> Client {
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.connect.bind = Some(bind);
	// Both the initial and replacement endpoints must use this exact handle.
	config.connect.tls = Default::default();
	config.tls = Some(insecure(Some(Arc::new(rind_rustls::default_provider()))));
	config.sim = host.map(moq_tokio::client::Sim::Host);
	config.init().unwrap()
}

pub(crate) fn connect(client: &Client, addr: SocketAddr) -> Connecting {
	client.connect(format!("moqt://{addr}/").parse::<url::Url>().unwrap())
}

/// Black-hole `source` and end the session it carried, waiting until `connection` sees it go.
///
/// Until a session has been healthy, a failure ends the loop rather than retrying, so a test
/// of how the loop redials holds a session past the default healthy bar and drops its flow
/// with this.
pub(crate) async fn drop_flow(proxy: &Proxy, source: SocketAddr, session: moq_net::Session, connection: &Connection) {
	kio::clock::sleep(Duration::from_secs(1)).await;
	proxy.blocked.lock().unwrap().insert(source);
	let monitor = connection.monitor();
	let revision = monitor.state().lifecycle_revision;
	drop(session);
	monitor.lifecycle_changed(revision).await.unwrap();
}

/// Wait until `connection` serves on a session again.
pub(crate) async fn reconnected(connection: &Connection) {
	let monitor = connection.monitor();
	let mut state = monitor.state();
	while !matches!(state.phase, moq_tokio::connection::Phase::Connected { .. }) {
		state = monitor.lifecycle_changed(state.lifecycle_revision).await.unwrap();
	}
}

/// Wait until the reconnect loop observes its next failed dial.
pub(crate) async fn fail(connection: &Connection) {
	let monitor = connection.monitor();
	let before = monitor.state().lifecycle_revision;
	let state = monitor.lifecycle_changed(before).await.unwrap();
	assert!(matches!(
		state.phase,
		moq_tokio::connection::Phase::Connecting { failure: Some(_), .. }
			| moq_tokio::connection::Phase::Disconnected { failure: Some(_), .. }
	));
}

pub(crate) async fn observed(connection: &Connection) -> moq_tokio::connection::Observation {
	let monitor = connection.monitor();
	let mut state = monitor.state();
	while state.observed_address.is_none() {
		state = monitor.state_changed(state.revision).await.unwrap();
	}
	state
}

#[test]
fn a_rebinding_wakes_the_monitor_without_a_redial() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let proxy = net.proxy(peer);
		let client = net.client(0);
		let connection = connect(&client, proxy.addr).await.unwrap();
		let monitor = connection.monitor();
		let (before, _session) = sessions.recv().await.unwrap();
		let initial = observed(&connection).await;
		assert_eq!(initial.observed_address, Some(before));
		let mut lifecycle = std::pin::pin!(monitor.lifecycle_changed(initial.lifecycle_revision));
		assert!(futures_util::poll!(&mut lifecycle).is_pending());
		proxy.rebind.store(true, Ordering::Relaxed);
		let broadcast = connection.consume_broadcast("cam").unwrap();
		// Our peer publishes nothing. The request alone exercises the new mapping.
		assert!(broadcast.track("live").unwrap().subscribe(None).await.is_err());
		let changed = monitor.state_changed(initial.revision).await.unwrap();
		assert_eq!(changed.connects, initial.connects);
		assert_eq!(changed.lifecycle_revision, initial.lifecycle_revision);
		assert_ne!(changed.observed_address.unwrap(), before);
		assert_eq!(changed.observed_address, connection.observed_address());
		assert!(futures_util::poll!(&mut lifecycle).is_pending());
	});
}

#[test]
fn a_redirect_switches_the_monitors_observed_address() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let proxy = net.proxy(peer);
		let client = net.client(0);
		let connection = connect(&client, proxy.addr).await.unwrap();
		let monitor = connection.monitor();
		let (proxied, first) = sessions.recv().await.unwrap();
		assert_eq!(observed(&connection).await.observed_address, Some(proxied));
		first
			.goaway(moq_net::goaway::Goaway::redirect(format!("moqt://{peer}/")))
			.unwrap();
		let (direct, _second) = sessions.recv().await.unwrap();
		let mut state = monitor.state();
		while state.connects == 1 || state.observed_address.is_none() {
			state = monitor.state_changed(state.revision).await.unwrap();
		}
		assert_ne!(proxied, direct);
		assert_eq!(monitor.observed_address(), Some(direct));
	});
}

#[test]
fn a_dropped_flow_recovers_without_moving_a_healthy_connection() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let client = net.client(0);
		let healthy = connect(&client, peer).await.unwrap();
		let (healthy_addr, healthy_session) = sessions.recv().await.unwrap();
		let mut proxy = net.proxy(peer);
		let reconnect = connect(&client, proxy.addr).await.unwrap();
		let first = proxy.sources.recv().await.unwrap();
		assert_eq!(first, healthy_addr);
		let (before, session) = sessions.recv().await.unwrap();
		let monitor = reconnect.monitor();
		assert_eq!(observed(&reconnect).await.observed_address, Some(before));
		assert_eq!(observed(&healthy).await.observed_address, Some(healthy_addr));
		drop_flow(&proxy, first, session, &reconnect).await;
		assert_eq!(monitor.observed_address(), None);

		fail(&reconnect).await;
		let second = proxy.sources.recv().await.unwrap();
		assert_ne!(first.port(), second.port());
		reconnected(&reconnect).await;
		let (after, recovered_session) = sessions.recv().await.unwrap();
		assert_ne!(before, after);
		assert_eq!(observed(&reconnect).await.observed_address, Some(after));
		assert_eq!(reconnect.observed_address(), Some(after));
		assert_eq!(healthy.connects(), 1);
		assert_eq!(reconnect.connects(), 2);
		assert!(matches!(
			healthy.monitor().state().phase,
			moq_tokio::connection::Phase::Connected { .. }
		));

		// The original client still owns and closes endpoints created by its reconnect loops.
		client.close().await;
		healthy_session.closed().await;
		recovered_session.closed().await;
		healthy.closed().await.expect_err("a closed endpoint redialed");
		reconnect
			.closed()
			.await
			.expect_err("a fresh endpoint redialed after shutdown");
		drop((healthy, reconnect));
	});
}

/// Only a failed dial moves the port: a session that ends while its flow still works redials
/// from the same one.
#[test]
fn a_dropped_session_keeps_its_port() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let client = net.client(0);
		let mut proxy = net.proxy(peer);
		let reconnect = connect(&client, proxy.addr).await.unwrap();
		proxy.sources.recv().await.unwrap();
		let (_, mut session) = sessions.recv().await.unwrap();

		for _ in 0..2 {
			// Past the healthy bar, so the end is retried rather than ending the loop.
			kio::clock::sleep(Duration::from_secs(1)).await;
			let monitor = reconnect.monitor();
			let revision = monitor.state().revision;
			drop(session);
			monitor.state_changed(revision).await.unwrap();
			reconnected(&reconnect).await;
			(_, session) = sessions.recv().await.unwrap();
		}
		assert!(
			proxy.sources.try_recv().is_err(),
			"a redial that never failed moved the port"
		);
		assert_eq!(reconnect.connects(), 3);
		drop(session);
		client.close().await;
	});
}

/// Wait on real sockets while the clock crawls, so QUIC can pace its packets.
///
/// Each tick takes a turn of the runtime that drives every socket, so a stalled host stalls the
/// clock with it instead of timing out a dial.
#[cfg(unix)]
async fn socket_step<T>(clock: &kio::clock::Installed, future: impl IntoFuture<Output = T>) -> T {
	let mut future = std::pin::pin!(future.into_future());
	loop {
		#[expect(clippy::disallowed_methods, reason = "the wait on real sockets needs host time")]
		let tick = tokio::time::sleep(Duration::from_millis(1));
		tokio::select! {
			biased;
			result = &mut future => return result,
			() = tick => clock.advance(Duration::from_micros(100)).unwrap(),
		};
	}
}

/// Exhaust descriptors in a child so the limit never affects another test or runner.
#[cfg(unix)]
#[test]
fn a_failed_socket_allocation_keeps_the_old_port_available_for_redial() {
	const CHILD: &str = "MOQ_FRESH_PORT_FD_CHILD";
	if std::env::var_os(CHILD).is_none() {
		let output = std::process::Command::new(std::env::current_exe().unwrap())
			.args([
				"--exact",
				"fresh_port::a_failed_socket_allocation_keeps_the_old_port_available_for_redial",
				"--nocapture",
			])
			.env(CHILD, "1")
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"descriptor-limited child failed:\n{}\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);
		return;
	}

	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.unwrap()
		.block_on(async {
			let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
			let listener = listen(None, None).await;
			let peer = listener.local_addr().unwrap();
			let (send, mut sessions) = mpsc::unbounded_channel();
			tokio::spawn(accept(listener, send));

			// Forward one client, reporting each source port it moves to.
			let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
			let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
			back.connect(peer).await.unwrap();
			let proxy = front.local_addr().unwrap();
			let blocked = Arc::new(AtomicBool::new(false));
			let dropping = blocked.clone();
			let (send, mut sources) = mpsc::unbounded_channel();
			tokio::spawn(async move {
				let mut client = None;
				let (mut request, mut reply) = (vec![0; 65536], vec![0; 65536]);
				loop {
					tokio::select! {
						received = front.recv_from(&mut request) => {
							let (len, source) = received.unwrap();
							if client.replace(source) != Some(source) {
								send.send(source).unwrap();
							}
							if !dropping.load(Ordering::Relaxed) {
								back.send(&request[..len]).await.unwrap();
							}
						}
						received = back.recv(&mut reply) => {
							let len = received.unwrap();
							front.send_to(&reply[..len], client.unwrap()).await.unwrap();
						}
					}
				}
			});

			let client = client("127.0.0.1:0".parse().unwrap(), None);
			let reconnect = socket_step(&clock, connect(&client, proxy)).await.unwrap();
			socket_step(&clock, sources.recv()).await.unwrap();
			let (_, session) = socket_step(&clock, sessions.recv()).await.unwrap();

			// Past the healthy bar, so the end is retried rather than ending the loop.
			clock.advance(Duration::from_secs(1)).unwrap();
			blocked.store(true, Ordering::Relaxed);
			let monitor = reconnect.monitor();
			let revision = monitor.state().lifecycle_revision;
			drop(session);
			socket_step(&clock, monitor.lifecycle_changed(revision)).await.unwrap();

			let mut limit = libc::rlimit {
				rlim_cur: 0,
				rlim_max: 0,
			};
			// SAFETY: these pointers address initialized limits in this isolated child.
			assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
			let exhausted = libc::rlimit { rlim_cur: 0, ..limit };
			// SAFETY: only the soft limit changes, so restoring it needs no privileges.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &exhausted) }, 0);
			for _ in 0..2 {
				clock.advance(DIAL).unwrap();
				fail(&reconnect).await;
			}
			// SAFETY: restore the limits read above before anything else needs a descriptor.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

			blocked.store(false, Ordering::Relaxed);
			socket_step(&clock, reconnected(&reconnect)).await;
			let (_, _session) = socket_step(&clock, sessions.recv()).await.unwrap();
			assert!(sources.try_recv().is_err(), "the old socket was replaced");
			assert_eq!(reconnect.connects(), 2);
			socket_step(&clock, client.close()).await;
		});
}

#[test]
fn a_fixed_bind_port_survives_consecutive_failed_dials() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let bind = SocketAddr::new(CLIENT, 4433);
		let client = net.client(bind.port());
		let mut proxy = net.proxy(peer);
		let reconnect = connect(&client, proxy.addr).await.unwrap();
		assert_eq!(proxy.sources.recv().await.unwrap(), bind);
		let (_, session) = sessions.recv().await.unwrap();
		drop_flow(&proxy, bind, session, &reconnect).await;
		for _ in 0..4 {
			fail(&reconnect).await;
		}
		assert!(proxy.sources.try_recv().is_err(), "a fixed bind port changed");
		assert_eq!(reconnect.connects(), 1);
		drop(reconnect);
		client.close().await;
	});
}
