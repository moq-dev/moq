use super::*;

#[tokio::test(start_paused = true)]
async fn websocket_refuses_rates_in_kuic_limits() {
	let mut config = Config::default();
	config.limits.send_rate = Some(kuic::Rate::BytesPerSecond(std::num::NonZeroU64::new(1000).unwrap()));
	let client = Client::new().with_session_config(config.clone());
	assert!(matches!(
		client.connect("ws://127.0.0.1:1").await,
		Err(Error::InvalidConfig(_))
	));

	let (io, _peer) = tokio::io::duplex(1024);
	let server = Upgraded::new(io, "qmux-02").with_session_config(config);
	assert!(matches!(server.accept().await, Err(Error::InvalidConfig(_))));
}

#[tokio::test(start_paused = true)]
async fn receive_limit_backpressures_an_incomplete_message() {
	use futures_util::{SinkExt, StreamExt};
	use tokio::io::AsyncWriteExt;
	use tungstenite::protocol::Role;

	let (client, raw) = tokio::io::duplex(1024);
	let client = Upgraded::new(client, "qmux-00");
	let (client, mut raw) = tokio::join!(client.connect(), async {
		let mut ws = WebSocketStream::from_raw_socket(raw, Role::Server, None).await;
		let params = ws.next().await.unwrap().unwrap();
		ws.send(params).await.unwrap();
		ws.into_inner()
	});
	let (session, mut driver) = client.unwrap();
	session
		.pacer()
		.unwrap()
		.receive
		.set(moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_bps(8)));

	// A binary message declaring 4096 bytes fills the pipe before its payload ends.
	let mut partial = [0; 1024];
	partial[..4].copy_from_slice(&[0x82, 126, 0x10, 0]);
	raw.write_all(&partial).await.unwrap();
	assert!(futures_util::poll!(&mut driver).is_pending());
	assert_eq!(raw.write(&partial).await.unwrap(), 1);
}
