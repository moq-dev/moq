//! A client on a server's dialer sends and receives on the server's listening socket.

use std::net::SocketAddr;

use futures::FutureExt;
use moq_tokio::Client;
use tokio::sync::mpsc;

use crate::fresh_port::{DIAL, connect, drop_flow, fail, peer, proxy, socket_step};

/// A listening server, the dialer on its socket, and the sessions it accepts.
async fn listening() -> (
	SocketAddr,
	moq_tokio::quic::Dialer,
	mpsc::UnboundedReceiver<moq_net::Session>,
) {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let server = config.init(Default::default()).unwrap();
	let dialer = server.dialer().expect("a QUIC listener");
	let mut listener = server.listen().await.unwrap();
	let addr = listener.local_addr().unwrap();
	assert_eq!(dialer.local_addr(), addr);
	let (send, recv) = mpsc::unbounded_channel();
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			let session = request.ok().await.unwrap();
			send.send(session).unwrap();
		}
	});
	(addr, dialer, recv)
}

fn template() -> moq_tokio::connect::Config {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.timeout = Some(DIAL.into());
	config.backoff.initial = Some(std::time::Duration::ZERO.into());
	config.backoff.timeout = Some(moq_tokio::cli::Bound::NONE);
	config.websocket.enabled = Some(false);
	config
}

fn on(dialer: moq_tokio::quic::Dialer) -> Client {
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.dialer = Some(dialer);
	config.init().unwrap()
}

fn bound() -> Client {
	let mut connect = template();
	connect.bind = Some("127.0.0.1:0".parse().unwrap());
	connect.init(Default::default()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_dialer_leaves_from_the_listener_and_closes_only_its_dials() {
	let (peer, mut dialed) = peer().await;
	let (addr, dialer, mut accepted) = listening().await;

	// The server already serves a session it accepted.
	let outsider = bound();
	let _inbound = socket_step(connect(&outsider, addr)).await.unwrap();
	let served = socket_step(accepted.recv()).await.unwrap();

	let client = on(dialer);
	let _outbound = socket_step(connect(&client, peer)).await.unwrap();
	let (remote, session) = socket_step(dialed.recv()).await.unwrap();
	assert_eq!(remote, addr, "the dial left from another socket than the listener");

	// Closing the client closes its dial, and leaves the server's socket serving.
	socket_step(client.close()).await;
	socket_step(session.closed()).await;
	assert!(served.closed().now_or_never().is_none(), "an accepted session closed");
	let late = bound();
	let _again = socket_step(connect(&late, addr)).await.unwrap();
	socket_step(accepted.recv()).await.unwrap();

	socket_step(late.close()).await;
	socket_step(outsider.close()).await;
}

/// Once the listener closes, no retry can bring its QUIC socket back.
#[tokio::test(start_paused = true)]
async fn closing_the_listener_ends_quic_redials() {
	let (peer, mut sessions) = peer().await;
	let mut config = moq_tokio::listen::Config::default();
	config.tls.provider = Some(std::sync::Arc::new(rind_rustls::default_provider()));
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let listener = config.init(Default::default()).unwrap().listen().await.unwrap();
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.connect.websocket.enabled = Some(true);
	config.dialer = listener.dialer();
	let mut mismatch = config.clone();
	mismatch.connect.tls.provider = Some(moq_tokio::crypto::provider());
	assert!(mismatch.dialable(&"moqt://localhost/".parse().unwrap()).is_err());
	assert!(mismatch.init().is_err(), "the endpoint uses a different provider");
	// An unset provider inherits the listener's handle, including on redial.
	let client = config.init().unwrap();
	let connection = socket_step(connect(&client, peer)).await.unwrap();
	let _session = socket_step(sessions.recv()).await.unwrap();
	tokio::time::advance(DIAL).await;
	socket_step(listener.close()).await;
	assert!(client.dialable(&"moqt://localhost/".parse().unwrap()).is_err());
	client.dialable(&"https://localhost/".parse().unwrap()).unwrap();
	socket_step(connection.closed())
		.await
		.expect_err("a closed listener redialed");
}

/// The reconnect loop moves an ephemeral socket after failed dials; a listener's never moves.
#[tokio::test(start_paused = true)]
async fn a_dialer_redials_from_the_listener() {
	let (peer, mut sessions) = peer().await;
	let (addr, dialer, _accepted) = listening().await;
	let client = on(dialer);
	let mut proxy = proxy(peer).await;
	let reconnect = socket_step(connect(&client, proxy.addr)).await.unwrap();
	assert_eq!(socket_step(proxy.sources.recv()).await.unwrap(), addr);
	let (_, session) = socket_step(sessions.recv()).await.unwrap();
	drop_flow(&proxy, addr, session, &reconnect).await;
	for _ in 0..4 {
		fail(&reconnect).await;
	}
	assert!(proxy.sources.try_recv().is_err(), "a redial left the listener");
	drop(reconnect);
	socket_step(client.close()).await;
}

/// A dialer replaces the socket `connect.bind` names, so the two are refused together.
#[tokio::test]
async fn a_dialer_refuses_a_bind() {
	let (_, dialer, _accepted) = listening().await;
	let mut config = moq_tokio::client::Config::default();
	config.connect = template();
	config.connect.bind = Some("127.0.0.1:0".parse().unwrap());
	config.dialer = Some(dialer);
	let err = config.init().err().expect("a bind beside a dialer is refused");
	assert!(matches!(err, moq_tokio::Error::DialerConflict("connect.bind")), "{err}");
}
