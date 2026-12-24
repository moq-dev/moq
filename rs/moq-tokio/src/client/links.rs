//! What a dial for a link settles for, when the transports of one server differ.

use super::*;
use crate::{Transport, listen, server, websocket};

/// Accept whatever reaches a server that takes links as `link` says, for as long as the test runs.
/// Returns its QUIC port.
async fn serve(link: Option<crate::link::Config>, websocket: Option<websocket::Listener>) -> u16 {
	let config = server::Config {
		listen: listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			tls: crate::tls::generated(),
			..Default::default()
		},
		link,
		websocket,
		..Default::default()
	};
	let mut listener = config.init().unwrap().listen().await.unwrap();
	let port = listener.local_addr().unwrap().port();
	crate::runtime::spawn(async move { while listener.accept_peer().await.is_ok() {} });
	port
}

/// A WebTransport server that connects without the protocol asked of it loses to a WebSocket one
/// that has it, however much sooner it answers, and is still QUIC that gets through.
#[tokio::test]
async fn a_server_without_links_loses_the_race() {
	kio::clock::host_time(); // real sockets
	let listener = websocket::Listener::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
	let http = listener.local_addr().unwrap().port();
	let _links = serve(Some(Default::default()), Some(listener)).await;
	let quic = serve(None, None).await;

	let mut config = crate::connect::Config::default();
	config.tls.insecure = Some(true);
	let client = config.init(Default::default()).unwrap();
	let offer = Offer {
		alpns: crate::link::ALPNS,
		link: true,
		initial_window: None,
	};
	let quic: Url = format!("https://localhost:{quic}/").parse().unwrap();
	let http: Url = format!("http://127.0.0.1:{http}/").parse().unwrap();
	let dial = async {
		let reached = client
			.quic()?
			.connect(&client.tls, quic.into(), offer.alpns, None, Default::default());
		Ok(reached.await?)
	};
	let websocket = client.websocket_dial(offer.alpns, &client.qmux);
	let arms = Arms::default();
	let raced = race(websocket, http.clone().into(), offer, &arms, dial);
	let raced = kio::clock::timeout(std::time::Duration::from_secs(20), raced).await;
	let (transport, reached) = raced.expect("timed out").unwrap();
	assert_eq!(transport, Transport::WebSocket);
	let session = crate::link::Session::from(reached.session);
	assert_eq!(
		moq_net::transport::poll::Session::protocol(&session),
		Some(kixel_net::ALPN)
	);
	assert!(!websocket::won(&http), "the next dial skips QUIC's head start");
}
