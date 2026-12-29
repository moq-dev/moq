//! A client on a server's dialer sends and receives on the server's listening socket.

use std::{
	net::{IpAddr, Ipv4Addr, SocketAddr},
	sync::Arc,
};

use futures_util::FutureExt;
use moq_tokio::Client;
use tokio::sync::mpsc;

use crate::fresh_port::{DIAL, Net, accept, connect, drop_flow, fail, insecure, listen, run, template};

const LISTENER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4));

/// A listening server, the dialer on its socket, and the sessions it accepts.
async fn listening(
	net: &Net,
) -> (
	SocketAddr,
	moq_tokio::quic::Dialer,
	mpsc::UnboundedReceiver<(SocketAddr, moq_net::Session)>,
) {
	let listener = listen(Some(net.host(LISTENER)), None).await;
	let dialer = listener.dialer().expect("a QUIC listener");
	let addr = listener.local_addr().unwrap();
	assert_eq!(dialer.local_addr(), addr);
	let (send, recv) = mpsc::unbounded_channel();
	drop(kio::clock::sim::spawn(accept(listener, send)));
	(addr, dialer, recv)
}

fn on(dialer: moq_tokio::quic::Dialer) -> Client {
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.dialer = Some(dialer);
	config.init().unwrap()
}

#[test]
fn a_dialer_leaves_from_the_listener_and_closes_only_its_dials() {
	run(|net| async move {
		let (peer, mut dialed) = net.peer().await;
		let (addr, dialer, mut accepted) = listening(&net).await;

		// The server already serves a session it accepted.
		let outsider = net.client(0);
		let _inbound = connect(&outsider, addr).await.unwrap();
		let (_, served) = accepted.recv().await.unwrap();

		let client = on(dialer);
		let _outbound = connect(&client, peer).await.unwrap();
		let (remote, session) = dialed.recv().await.unwrap();
		assert_eq!(remote, addr, "the dial left from another socket than the listener");

		// Closing the client closes its dial, and leaves the server's socket serving.
		client.close().await;
		session.closed().await;
		assert!(served.closed().now_or_never().is_none(), "an accepted session closed");
		let late = net.client(0);
		let _again = connect(&late, addr).await.unwrap();
		let (_, _late_session) = accepted.recv().await.unwrap();

		late.close().await;
		outsider.close().await;
	});
}

/// Once the listener closes, no retry can bring its QUIC socket back.
#[test]
fn closing_the_listener_ends_quic_redials() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let provider = Arc::new(rind_rustls::default_provider());
		let listener = listen(Some(net.host(LISTENER)), Some(provider)).await;
		let mut config = moq_tokio::client::Config::default();
		config.connect = template();
		config.dialer = listener.dialer();
		let mut mismatch = config.clone();
		mismatch.connect.tls = Default::default();
		mismatch.tls = Some(insecure(Some(moq_tokio::crypto::provider())));
		assert!(mismatch.dialable(&"moqt://localhost/".parse().unwrap()).is_err());
		assert!(mismatch.init().is_err(), "the endpoint uses a different provider");
		// An unset provider inherits the listener's handle, including on redial.
		let client = config.init().unwrap();
		let connection = connect(&client, peer).await.unwrap();
		let _session = sessions.recv().await.unwrap();
		kio::clock::sleep(DIAL).await;
		listener.close().await;
		assert!(client.dialable(&"moqt://localhost/".parse().unwrap()).is_err());
		connection.closed().await.expect_err("a closed listener redialed");
	});
}

/// Closing the listener takes only QUIC from its dialer: WebSocket opens a socket of its own.
///
/// A simulated host carries only QUIC, so the listener is real, but nothing dials.
#[tokio::test]
async fn closing_the_listener_leaves_websocket() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let listener = listen(None, None).await;
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.connect.websocket.enabled = Some(true);
	config.dialer = listener.dialer();
	let client = config.init().unwrap();
	listener.close().await;
	assert!(client.dialable(&"moqt://localhost/".parse().unwrap()).is_err());
	client.dialable(&"https://localhost/".parse().unwrap()).unwrap();
}

/// The reconnect loop moves an ephemeral socket after failed dials; a listener's never moves.
#[test]
fn a_dialer_redials_from_the_listener() {
	run(|net| async move {
		let (peer, mut sessions) = net.peer().await;
		let (addr, dialer, _accepted) = listening(&net).await;
		let client = on(dialer);
		let mut proxy = net.proxy(peer);
		let reconnect = connect(&client, proxy.addr).await.unwrap();
		assert_eq!(proxy.sources.recv().await.unwrap(), addr);
		let (_, session) = sessions.recv().await.unwrap();
		drop_flow(&proxy, addr, session, &reconnect).await;
		for _ in 0..4 {
			fail(&reconnect).await;
		}
		assert!(proxy.sources.try_recv().is_err(), "a redial left the listener");
		drop(reconnect);
		client.close().await;
	});
}

/// A dialer replaces the socket `connect.bind` names, so the two are refused together.
#[test]
fn a_dialer_refuses_a_bind() {
	run(|net| async move {
		let (_, dialer, _accepted) = listening(&net).await;
		let mut config = moq_tokio::client::Config::default();
		config.connect = template();
		config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
		config.dialer = Some(dialer);
		let err = config.init().err().expect("a bind beside a dialer is refused");
		assert!(matches!(err, moq_tokio::Error::DialerConflict("connect.bind")), "{err}");
	});
}
