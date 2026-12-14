use super::*;

#[tokio::test(start_paused = true)]
async fn websocket_rate_caps_are_refused() {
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
