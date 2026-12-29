//! A client that fell back to WebSocket returns to QUIC, over real sockets.

use std::{
	net::{Ipv4Addr, SocketAddr, UdpSocket},
	time::Duration,
};

use moq_net::{frame::Frame, track};
use moq_tokio::{Transport, connection::Phase, websocket};

/// How long a stuck wait on the real sockets may take, in host time.
const WATCHDOG: Duration = Duration::from_secs(10);

/// The longest wait before the first QUIC probe.
const PROBE: Duration = Duration::from_secs(10);

/// A WebSocket listener on a loopback TCP port whose UDP twin is free, and stays free.
///
/// The ports lie below the range Linux, macOS, and Windows assign for port 0, so no other
/// test is handed one, and the listener holds its port against another run of this test.
async fn listen() -> (websocket::Listener, SocketAddr) {
	for port in 28_000..32_768 {
		let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
		if let Ok(listener) = websocket::Listener::bind(addr).await
			&& UdpSocket::bind(addr).is_ok()
		{
			return (listener, addr);
		}
	}
	panic!("no loopback port is free for both TCP and UDP");
}

/// Accept every session `server` gets, publishing `origin` to each.
fn serve(mut server: moq_tokio::Listener, origin: moq_net::origin::Producer) {
	tokio::spawn(async move {
		let mut sessions = Vec::new();
		while let Ok(request) = server.accept().await {
			sessions.push(request.with_publisher(&origin).ok().await.expect("accept session"));
		}
	});
}

/// Publish `payload` as the next group and read it back through `subscriber`.
async fn deliver(track: &track::Producer, subscriber: &mut track::Subscriber, payload: &'static [u8]) {
	let sequence = track.largest().map_or(0, |largest| largest.group + 1);
	let timestamp = moq_net::Timestamp::from_millis(sequence).unwrap();
	let group = track.append_group(Frame::new(timestamp, payload)).unwrap();
	group.finish().unwrap();
	let mut group = subscriber.recv_group().await.unwrap().expect("the track ended");
	assert_eq!(group.start, sequence);
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload[..], *payload);
}

/// Move `clock` along with the host's, which QUIC's pacing and loss timers need over real UDP.
#[expect(
	clippy::disallowed_methods,
	reason = "the host's own time paces the installed manual clock"
)]
fn run(clock: kio::clock::Installed) {
	const TICK: Duration = Duration::from_millis(1);
	tokio::spawn(async move {
		loop {
			tokio::time::sleep(TICK).await;
			clock.advance(TICK).unwrap();
		}
	});
}

/// With UDP closed the client lands on WebSocket, and once QUIC listens on the same port the
/// first probe moves it over without dropping its subscription.
///
/// The clock is manual, so the probe's wait passes at once.
#[tokio::test]
async fn a_websocket_fallback_upgrades_to_quic() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());

	let test = async {
		let publisher = moq_tokio::origin::spawn();
		let broadcast = publisher
			.route("test", moq_net::origin::RouteOptions::default())
			.unwrap();
		let info = track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.broadcast().create_track("video", info).unwrap();

		let (listener, addr) = listen().await;
		let mut config = moq_tokio::server::Config::default();
		config.websocket = Some(listener);
		serve(
			config.init_streams().unwrap().listen().await.unwrap(),
			publisher.clone(),
		);

		let subscriber = moq_tokio::origin::spawn();
		let mut config = moq_tokio::connect::Config::default();
		config.tls.insecure = Some(true);
		config.websocket.delay = Some(Duration::ZERO.into());
		let client = config
			.init(Default::default())
			.unwrap()
			.with_subscriber(subscriber.clone());
		let url: url::Url = format!("http://{addr}").parse().unwrap();
		let connection = client.connect(url).await.unwrap();
		assert_eq!(connection.live().unwrap().transport, Transport::WebSocket);

		let broadcast = subscriber.consume().follow("test", None).unwrap().available().await;
		let mut video = broadcast
			.unwrap()
			.unwrap()
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		deliver(&track, &mut video, b"websocket").await;

		let mut config = moq_tokio::server::Config::default();
		config.listen.bind = Some(addr.to_string().parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		serve(config.init().unwrap().listen().await.unwrap(), publisher.clone());

		// Before the QUIC session exists, whose idle timeout this would otherwise reach.
		let monitor = connection.monitor();
		let mut watch = monitor.lifecycle();
		let mut state = watch.current();
		assert_eq!(state.connects, 1);
		clock.advance(PROBE).unwrap();
		run(clock);
		while state.connects == 1 {
			state = watch.changed().await.unwrap();
		}
		assert!(
			matches!(
				state.phase,
				Phase::Connected {
					transport: Transport::WebTransport,
					..
				}
			),
			"{:?}",
			state.phase
		);
		assert_eq!(connection.connects(), 2);
		assert_eq!(state.disconnects, 0, "the move went through a disconnect");
		deliver(&track, &mut video, b"quic").await;
	};
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on tokio's host timer, beside the installed manual clock"
	)]
	let watchdog = tokio::time::timeout(WATCHDOG, test);
	watchdog.await.expect("the client never moved to QUIC");
}
