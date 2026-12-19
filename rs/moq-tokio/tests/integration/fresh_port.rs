//! A permanently dropped UDP flow must not strand a reconnecting client.

use std::{
	collections::{HashMap, HashSet},
	net::SocketAddr,
	sync::{Arc, Mutex},
	time::Duration,
};

use moq_tokio::{Client, Connecting, Connection};
use tokio::{net::UdpSocket, sync::mpsc};

pub(crate) const DIAL: Duration = Duration::from_secs(1);

/// Resume only around real I/O; failed dials expire on the paused clock.
pub(crate) async fn socket_step<T>(future: impl IntoFuture<Output = T>) -> T {
	kio::clock::host_time();
	tokio::time::resume();
	let result = kio::clock::timeout(Duration::from_secs(10), future)
		.await
		.expect("socket operation stalled");
	tokio::time::pause();
	result
}

pub(crate) async fn peer() -> (SocketAddr, mpsc::UnboundedReceiver<(SocketAddr, moq_net::Session)>) {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (send, recv) = mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			let remote = request.link().remote.unwrap();
			let session = request.ok().await.unwrap();
			send.send((remote, session)).unwrap();
		}
	});
	(addr, recv)
}

/// Each source gets an independent upstream socket, and a blocked source is
/// black-holed. Report each source only once.
pub(crate) struct Proxy {
	pub(crate) addr: SocketAddr,
	pub(crate) sources: mpsc::UnboundedReceiver<SocketAddr>,
	pub(crate) blocked: Arc<Mutex<HashSet<SocketAddr>>>,
	rebind: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) async fn proxy(upstream: SocketAddr) -> Proxy {
	let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let addr = front.local_addr().unwrap();
	let (send, recv) = mpsc::unbounded_channel();
	let blocked = Arc::new(Mutex::new(HashSet::new()));
	let drop_sources = blocked.clone();
	let rebind = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let change_port = rebind.clone();
	tokio::spawn(async move {
		let mut heard = HashSet::new();
		let mut flows = HashMap::<SocketAddr, Arc<UdpSocket>>::new();
		let mut buf = vec![0; 65536];
		loop {
			let (len, source) = front.recv_from(&mut buf).await.unwrap();
			if heard.insert(source) {
				send.send(source).unwrap();
			}
			if drop_sources.lock().unwrap().contains(&source) {
				continue;
			}
			if change_port.swap(false, std::sync::atomic::Ordering::Relaxed) {
				flows.remove(&source);
			}
			let back = match flows.get(&source) {
				Some(back) => back.clone(),
				None => {
					let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
					back.connect(upstream).await.unwrap();
					let (front, reply) = (front.clone(), back.clone());
					tokio::spawn(async move {
						let mut buf = vec![0; 65536];
						loop {
							let len = reply.recv(&mut buf).await.unwrap();
							front.send_to(&buf[..len], source).await.unwrap();
						}
					});
					flows.insert(source, back.clone());
					back
				}
			};
			back.send(&buf[..len]).await.unwrap();
		}
	});
	Proxy {
		addr,
		sources: recv,
		blocked,
		rebind,
	}
}

fn client(bind: SocketAddr) -> Client {
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some(bind);
	// Both the initial and replacement endpoints must use this exact handle.
	config.tls.provider = Some(Arc::new(rind_rustls::default_provider()));
	config.tls.insecure = Some(true);
	config.timeout = Some(DIAL.into());
	config.backoff.initial = Some(Duration::ZERO.into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.websocket.enabled = Some(false);
	config.init(Default::default()).unwrap()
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
	tokio::time::advance(Duration::from_secs(1)).await;
	proxy.blocked.lock().unwrap().insert(source);
	let monitor = connection.monitor();
	let revision = monitor.state().lifecycle_revision;
	drop(session);
	socket_step(monitor.lifecycle_changed(revision)).await.unwrap();
}

/// Wait until `connection` serves on a session again.
pub(crate) async fn reconnected(connection: &Connection) {
	let monitor = connection.monitor();
	let mut state = monitor.state();
	while !matches!(state.phase, moq_tokio::connection::Phase::Connected { .. }) {
		state = monitor.lifecycle_changed(state.lifecycle_revision).await.unwrap();
	}
}

/// Advance one failed dial and wait until the reconnect loop observes it.
pub(crate) async fn fail(connection: &Connection) {
	let monitor = connection.monitor();
	let before = monitor.state().lifecycle_revision;
	tokio::time::advance(DIAL).await;
	let state = monitor.lifecycle_changed(before).await.unwrap();
	assert!(matches!(
		state.phase,
		moq_tokio::connection::Phase::Connecting { failure: Some(_), .. }
			| moq_tokio::connection::Phase::Disconnected { failure: Some(_), .. }
	));
}

async fn observed(connection: &Connection) -> moq_tokio::connection::Observation {
	let monitor = connection.monitor();
	socket_step(async {
		let mut state = monitor.state();
		while state.observed_address.is_none() {
			state = monitor.state_changed(state.revision).await.unwrap();
		}
		state
	})
	.await
}

#[tokio::test(start_paused = true)]
async fn a_rebinding_wakes_the_monitor_without_a_redial() {
	let (peer, mut sessions) = peer().await;
	let proxy = proxy(peer).await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let monitor = connection.monitor();
	let (before, _session) = socket_step(sessions.recv()).await.unwrap();
	let initial = observed(&connection).await;
	assert_eq!(initial.observed_address, Some(before));
	let mut lifecycle = std::pin::pin!(monitor.lifecycle_changed(initial.lifecycle_revision));
	assert!(futures::poll!(&mut lifecycle).is_pending());
	proxy.rebind.store(true, std::sync::atomic::Ordering::Relaxed);
	let broadcast = connection.consume_broadcast("cam").unwrap();
	// Our peer publishes nothing. The request alone exercises the new mapping.
	assert!(
		socket_step(broadcast.track("live").unwrap().subscribe(None))
			.await
			.is_err()
	);
	let changed = socket_step(monitor.state_changed(initial.revision)).await.unwrap();
	assert_eq!(changed.connects, initial.connects);
	assert_eq!(changed.lifecycle_revision, initial.lifecycle_revision);
	assert_ne!(changed.observed_address.unwrap(), before);
	assert_eq!(changed.observed_address, connection.observed_address());
	assert!(futures::poll!(&mut lifecycle).is_pending());
}

#[tokio::test(start_paused = true)]
async fn a_redirect_switches_the_monitors_observed_address() {
	let (peer, mut sessions) = peer().await;
	let proxy = proxy(peer).await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let connection = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let monitor = connection.monitor();
	let (proxied, first) = socket_step(sessions.recv()).await.unwrap();
	assert_eq!(observed(&connection).await.observed_address, Some(proxied));
	first
		.goaway(moq_net::goaway::Goaway::redirect(format!("moqt://{peer}/")))
		.unwrap();
	let (direct, _second) = socket_step(sessions.recv()).await.unwrap();
	socket_step(async {
		let mut state = monitor.state();
		while state.connects == 1 || state.observed_address.is_none() {
			state = monitor.state_changed(state.revision).await.unwrap();
		}
	})
	.await;
	assert_ne!(proxied, direct);
	assert_eq!(monitor.observed_address(), Some(direct));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_flow_recovers_without_moving_a_healthy_connection() {
	let (peer, mut sessions) = peer().await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let healthy = socket_step(connect(&client, peer)).await.unwrap();
	let (healthy_addr, healthy_session) = socket_step(sessions.recv()).await.unwrap();
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	let first = socket_step(proxy.sources.recv()).await.unwrap();
	assert_eq!(first, healthy_addr);
	let (before, session) = socket_step(sessions.recv()).await.unwrap();
	let monitor = reconnect.monitor();
	assert_eq!(observed(&reconnect).await.observed_address, Some(before));
	assert_eq!(observed(&healthy).await.observed_address, Some(healthy_addr));
	drop_flow(&proxy, first, session, &reconnect).await;
	assert_eq!(monitor.observed_address(), None);

	fail(&reconnect).await;
	let second = socket_step(proxy.sources.recv()).await.unwrap();
	assert_ne!(first.port(), second.port());
	socket_step(reconnected(&reconnect)).await;
	let (after, recovered_session) = socket_step(sessions.recv()).await.unwrap();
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
	socket_step(client.close()).await;
	socket_step(healthy_session.closed()).await;
	socket_step(recovered_session.closed()).await;
	socket_step(healthy.closed())
		.await
		.expect_err("a closed endpoint redialed");
	socket_step(reconnect.closed())
		.await
		.expect_err("a fresh endpoint redialed after shutdown");
	drop((healthy, reconnect));
}

/// Only a failed dial moves the port: a session that ends while its flow still works redials
/// from the same one.
#[tokio::test(start_paused = true)]
async fn a_dropped_session_keeps_its_port() {
	let (peer, mut sessions) = peer().await;
	let client = client("127.0.0.1:0".parse().unwrap());
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	socket_step(proxy.sources.recv()).await.unwrap();
	let (_, mut session) = socket_step(sessions.recv()).await.unwrap();

	for _ in 0..2 {
		// Past the healthy bar, so the end is retried rather than ending the loop.
		tokio::time::advance(Duration::from_secs(1)).await;
		let monitor = reconnect.monitor();
		let revision = monitor.state().revision;
		drop(session);
		socket_step(monitor.state_changed(revision)).await.unwrap();
		socket_step(reconnected(&reconnect)).await;
		(_, session) = socket_step(sessions.recv()).await.unwrap();
	}
	assert!(
		proxy.sources.try_recv().is_err(),
		"a redial that never failed moved the port"
	);
	assert_eq!(reconnect.connects(), 3);
	drop(session);
	socket_step(client.close()).await;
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
			tokio::time::pause();
			let (peer, mut sessions) = peer().await;
			let client = client("127.0.0.1:0".parse().unwrap());
			let mut proxy = proxy(peer).await;
			let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
			let first = socket_step(proxy.sources.recv()).await.unwrap();
			let (_, session) = socket_step(sessions.recv()).await.unwrap();
			drop_flow(&proxy, first, session, &reconnect).await;

			let mut limit = libc::rlimit {
				rlim_cur: 0,
				rlim_max: 0,
			};
			// SAFETY: these pointers address initialized limits in this isolated child.
			assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
			let exhausted = libc::rlimit { rlim_cur: 0, ..limit };
			// SAFETY: only the soft limit changes, so restoring it needs no privileges.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &exhausted) }, 0);
			fail(&reconnect).await;
			fail(&reconnect).await;
			// SAFETY: restore the limits read above before the peer allocates its flow socket.
			assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

			proxy.blocked.lock().unwrap().remove(&first);
			socket_step(reconnected(&reconnect)).await;
			let (_, _session) = socket_step(sessions.recv()).await.unwrap();
			assert!(proxy.sources.try_recv().is_err(), "the old socket was replaced");
			assert_eq!(reconnect.connects(), 2);
			socket_step(client.close()).await;
		});
}

#[tokio::test(start_paused = true)]
async fn a_fixed_bind_port_survives_consecutive_failed_dials() {
	let (peer, mut sessions) = peer().await;
	let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let bind = reserved.local_addr().unwrap();
	drop(reserved);
	let client = client(bind);
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	assert_eq!(socket_step(proxy.sources.recv()).await.unwrap(), bind);
	let (_, session) = socket_step(sessions.recv()).await.unwrap();
	drop_flow(&proxy, bind, session, &reconnect).await;
	for _ in 0..4 {
		fail(&reconnect).await;
	}
	assert!(proxy.sources.try_recv().is_err(), "a fixed bind port changed");
	assert_eq!(reconnect.connects(), 1);
	drop(reconnect);
	socket_step(client.close()).await;
}
