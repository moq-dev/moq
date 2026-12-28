//! A client moves its live QUIC sessions to a new local address without redialing.

use std::{
	net::{IpAddr, Ipv4Addr, SocketAddr},
	sync::Arc,
	time::Duration,
};

use moq_tokio::{Connection, quic};
use rustls::CipherSuite;

use crate::{
	fresh_port::{CLIENT, DIAL, connect, drop_flow, fail, insecure, listen, observed, reconnected, run, template},
	support::{self, Broadcast, Viewer, read_frame},
};

/// The address the client's device moves to.
const MOVED: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
const MOVED_ANY: SocketAddr = SocketAddr::new(MOVED, 0);

/// The address the server sees `connection` at once it is no longer `before`.
async fn moved(connection: &Connection, before: SocketAddr) -> SocketAddr {
	let monitor = connection.monitor();
	loop {
		let state = observed(connection).await;
		match state.observed_address {
			Some(addr) if addr != before => return addr,
			_ => monitor.state_changed(state.revision).await.unwrap(),
		};
	}
}

fn refusal(err: moq_tokio::Error) -> Arc<quic::Error> {
	match err {
		moq_tokio::Error::Quic(err) => err,
		err => panic!("not a QUIC error: {err}"),
	}
}

/// A viewer only acknowledges, so once its old address is gone nothing it sends would tell the
/// server where it went until its next PING, 3 seconds in.
#[test]
fn a_viewer_keeps_its_session_across_a_rebind() {
	run(|net| async move {
		let mut listener = listen(Some(net.host("10.0.0.1".parse().unwrap())), None).await;
		let addr = listener.local_addr().unwrap();
		let broadcast = Broadcast::new("test");
		let mut viewer = Viewer::new();
		let client = net.client(0).with_subscriber(viewer.origin.clone());

		let accept = async {
			let request = listener.accept().await.unwrap();
			let remote = request.remote_addr_handle().unwrap();
			let accepted = request.link().remote.unwrap();
			assert_eq!(remote.get(), accepted);
			(
				request.with_publisher(&broadcast.origin).ok().await.unwrap(),
				remote,
				accepted,
			)
		};
		let (connection, (session, remote, accepted)) = tokio::join!(connect(&client, addr), accept);
		let connection = connection.unwrap();
		let mut track = viewer.subscribe("test").await;
		broadcast.write(b"before");
		assert_eq!(read_frame(&mut track).await, "before");
		let before = observed(&connection).await.observed_address.unwrap();
		assert_eq!(before.ip(), CLIENT);
		assert_eq!(accepted, before);

		// Let every acknowledgment out first, so none is left to carry the move.
		kio::clock::sleep(Duration::from_millis(500)).await;
		net.cut(before, addr);
		broadcast.write(b"after");
		let start = kio::clock::Instant::now();
		client.rebind(MOVED_ANY).unwrap();
		assert_eq!(read_frame(&mut track).await, "after");
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"stalled {:?}",
			start.elapsed()
		);

		let after = moved(&connection, before).await;
		assert_eq!(after.ip(), MOVED);
		assert_eq!(remote.get(), after);
		assert_eq!(connection.connects(), 1, "the client redialed");
		drop((session, connection));
		client.close().await;
		assert_eq!(remote.get(), after);
	});
}

/// A rebind moves the socket a reconnect loop opened for itself too, and where it opens the next.
#[test]
fn a_rebind_reaches_every_socket_and_later_redials() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let client = net.client(0);
		let healthy = connect(&client, peer).await.unwrap();
		let (_, _healthy) = sessions.recv().await.unwrap();
		let mut proxy = net.proxy(peer);
		let reconnect = connect(&client, proxy.addr).await.unwrap();
		let shared = proxy.sources.recv().await.unwrap();
		let (_, session) = sessions.recv().await.unwrap();
		drop_flow(&proxy, shared, session, &reconnect).await;
		fail(&reconnect).await;
		assert_eq!(proxy.sources.recv().await.unwrap().ip(), CLIENT);
		reconnected(&reconnect).await;
		let (_, session) = sessions.recv().await.unwrap();

		// Two sockets cannot share a fixed port, so neither moves.
		let err = refusal(client.rebind(SocketAddr::new(MOVED, 4433)).unwrap_err());
		assert!(matches!(*err, quic::Error::BindSocket(_)), "{err}");
		kio::clock::sleep(DIAL).await;
		assert!(proxy.sources.try_recv().is_err(), "a refused rebind moved a socket");
		let before = observed(&healthy).await.observed_address.unwrap();
		assert_eq!(before.ip(), CLIENT);

		client.rebind(MOVED_ANY).unwrap();
		assert_eq!(moved(&healthy, before).await.ip(), MOVED);
		let source = proxy.sources.recv().await.unwrap();
		assert_eq!(source.ip(), MOVED);
		assert_eq!((healthy.connects(), reconnect.connects()), (1, 2));

		// The loop's next socket leaves from the new address, not the one it was built with.
		drop_flow(&proxy, source, session, &reconnect).await;
		fail(&reconnect).await;
		let fresh = proxy.sources.recv().await.unwrap();
		assert_eq!(fresh.ip(), MOVED);
		assert_ne!(fresh, source);
		reconnected(&reconnect).await;

		drop((healthy, reconnect));
		client.close().await;
	});
}

/// Clients with no socket of their own to move say so, and touch nothing.
#[test]
fn a_rebind_needs_a_live_socket_of_the_clients_own() {
	run(|net| async move {
		// The address is taken, so a closed client that tried to bind it would say that instead.
		let taken = SocketAddr::new(CLIENT, 4433);
		let holder = net.client(taken.port());
		let client = net.client(0);
		client.clone().close().await;
		let err = refusal(client.rebind(taken).unwrap_err());
		assert!(matches!(*err, quic::Error::Closed), "{err}");
		holder.close().await;

		let listener = listen(Some(net.host(MOVED)), None).await;
		let addr = listener.local_addr().unwrap();
		let mut config = moq_tokio::client::Config::default();
		config.connect = template();
		config.dialer = listener.dialer();
		let client = config.init().unwrap();
		let err = refusal(client.rebind(SocketAddr::new(CLIENT, 0)).unwrap_err());
		assert!(matches!(*err, quic::Error::RebindDialer), "{err}");
		assert_eq!(listener.local_addr().unwrap(), addr);

		// QUIC needs a suite this provider lacks, so the client has only the stream transports.
		let mut provider = rind_rustls::default_provider();
		provider
			.cipher_suites
			.retain(|suite| suite.suite() != CipherSuite::TLS13_AES_128_GCM_SHA256);
		let mut config = moq_tokio::client::Config::default();
		config.connect = template();
		config.connect.tls = Default::default();
		config.tls = Some(insecure(Some(Arc::new(provider))));
		let client = config.init().unwrap();
		let err = refusal(client.rebind(MOVED_ANY).unwrap_err());
		assert!(matches!(*err, quic::Error::Config(_)), "{err}");
	});
}

/// The default dual-stack client takes an IPv4 address, from a caller whose runtime ends at once,
/// as a network monitor's callback may.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dual_stack_client_rebinds_to_ipv4_from_another_runtime() {
	let (mut listener, addr) = support::server(None).await;
	let broadcast = Broadcast::holding(b"before");
	let mut viewer = Viewer::new();
	let client = support::client(None).with_subscriber(viewer.origin.clone());
	let url = format!("moqt://127.0.0.1:{}", addr.port()).parse().unwrap();

	let accept = async {
		let request = listener.accept().await.unwrap();
		request.with_publisher(&broadcast.origin).ok().await.unwrap()
	};
	let (connected, _session) = tokio::join!(support::connect_once(client, url), accept);
	let (client, connection) = connected.unwrap();
	let mut track = viewer.receive(b"before").await;

	let before = support::within("the first address", observed(&connection)).await;
	let before = before.observed_address.unwrap();
	let mover = client.clone();
	support::on_own_runtime(move || async move { mover.rebind("127.0.0.1:0".parse().unwrap()) })
		.join()
		.await
		.unwrap();
	// Loopback never loses the old address, so data could still arrive there: the server has to
	// hear from the new one.
	support::within("the move", moved(&connection, before)).await;
	broadcast.write(b"after");
	assert_eq!(read_frame(&mut track).await, "after");
	assert_eq!(connection.connects(), 1);

	drop(connection);
	support::within("the close", client.close()).await;
}
