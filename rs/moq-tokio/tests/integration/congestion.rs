//! Choosing congestion control per connection: [`moq_tokio::server::Request::with_congestion`] on
//! the accepting end and [`moq_tokio::Client::with_congestion`] on the dialing end, each running
//! an application's own controller ([`moq_tokio::quic::CongestionControl::custom`]) whose state
//! the closure captures, with no map from connections to it.

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

/// What the controllers one closure built have done
#[derive(Default)]
struct Counts {
	built: AtomicUsize,
	sent: AtomicUsize,
	/// Woken on each send, so a test can await the first without polling the count
	sending: tokio::sync::Notify,
}

/// Counts what it sends into the state its closure captured, under a window no built-in
/// controller has
struct Counting(Arc<Counts>);

impl kongest::Controller for Counting {
	fn on_sent(&mut self, _: kongest::Sent, _: &mut kongest::Packet) {
		self.0.sent.fetch_add(1, Ordering::Relaxed);
		self.0.sending.notify_one();
	}
	fn on_ack(&mut self, _: kongest::Ack<'_>, _: &mut kongest::Delivery) {}
	fn on_loss(&mut self, _: kongest::Loss<'_>, _: &kongest::Delivery) {}
	fn on_ce(&mut self, _: kongest::Ce) {}
	fn on_mtu_update(&mut self, _: u16) {}
	fn window(&self) -> u64 {
		1 << 20
	}
	fn pace(&mut self, _: kongest::Instant, _: u64) -> Option<kongest::Instant> {
		None
	}
	fn clone_box(&self) -> Box<dyn kongest::Controller> {
		Box::new(Counting(self.0.clone()))
	}
}

/// A controller of its own for whatever `counts` belongs to
fn counting(counts: &Arc<Counts>) -> moq_tokio::quic::CongestionControl {
	let counts = counts.clone();
	moq_tokio::quic::CongestionControl::custom(move |_init| {
		counts.built.fetch_add(1, Ordering::Relaxed);
		Box::new(Counting(counts.clone()))
	})
}

/// A raw QUIC listener on loopback, and the URL that dials it at `path`
async fn listen() -> (moq_tokio::Listener, impl Fn(&str) -> url::Url) {
	kio::clock::host_time(); // Real QUIC sockets on loopback.
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	let server = config.init(Default::default()).expect("init server");
	let server = server.listen().await.expect("listen");
	let port = server.local_addr().expect("bound").port();
	let url = move |path: &str| format!("moqt://localhost:{port}{path}").parse().unwrap();
	(server, url)
}

/// A client of the loopback listener that redials fast
fn client() -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.backoff.initial = Some(Duration::from_millis(20).into());
	config.backoff.max = Some(Duration::from_millis(40).into());
	config.init(Default::default()).expect("init client")
}

/// Two sessions dialed at once from one client socket each run the controller their own
/// request chose, which counts into that request's state alone: one build for its one path,
/// and the packets the session sends from SETUP on.
#[tokio::test]
async fn request_congestion_is_per_session() {
	let (mut server, url) = listen().await;
	let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
	let _server = tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			let counts = Arc::new(Counts::default());
			let path = request.path().to_string();
			let session = request.with_congestion(counting(&counts)).ok().await.expect("accept");
			let _ = accepted.send((path, counts, session));
		}
	});

	let client = client();
	let (a, b) = tokio::join!(client.clone().connect(url("/a")), client.clone().connect(url("/b")));
	let _connections = (a.expect("dial /a"), b.expect("dial /b"));

	let mut seen = Vec::new();
	for _ in 0..2 {
		let (path, counts, session) = kio::clock::timeout(TIMEOUT, sessions.recv())
			.await
			.expect("accept timed out")
			.expect("server stopped");
		seen.push(path);
		assert_eq!(
			counts.built.load(Ordering::Relaxed),
			1,
			"one controller for the one path"
		);
		// The driver sends the SETUP answer after `Request::ok` queues it.
		kio::clock::timeout(TIMEOUT, counts.sending.notified())
			.await
			.expect("the session's own controller sends its SETUP answer");
		drop(session);
	}
	seen.sort();
	assert_eq!(seen, ["/a", "/b"]);
}

/// A client's choice runs every connection it dials, including the redial after the server
/// ends the first session, and a clone without it dials on the configured default.
#[tokio::test]
async fn client_congestion_survives_reconnects() {
	let (mut server, url) = listen().await;
	let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
	let _server = tokio::spawn(async move {
		while let Ok(request) = server.accept().await {
			if let Ok(session) = request.ok().await {
				let _ = accepted.send(session);
			}
		}
	});

	let counts = Arc::new(Counts::default());
	let plain = client();
	let chosen = plain.clone().with_congestion(counting(&counts));
	// Request::ok only queues the SETUP answer. Aborting before the client receives it
	// fails the initial dial, which never reconnects.
	let (_connection, first) = kio::clock::timeout(TIMEOUT, async {
		let connection = chosen.connect(url("/")).await.expect("first dial");
		let first = sessions.recv().await.expect("server stopped");
		(connection, first)
	})
	.await
	.expect("accept timed out");
	let built = counts.built.load(Ordering::Relaxed);
	assert!(built >= 1, "the first dial runs the chosen controller");
	assert!(counts.sent.load(Ordering::Relaxed) > 0, "from its first packet");

	// Ending the session sends the client back to dial again.
	first.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let _second = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("redial timed out")
		.expect("server stopped");
	assert!(
		counts.built.load(Ordering::Relaxed) > built,
		"the redial runs the chosen controller too"
	);

	// The clone without it leaves the chosen controller unbuilt.
	let built = counts.built.load(Ordering::Relaxed);
	let _plain = plain.with_reconnect(false).connect(url("/"));
	let _plain_session = kio::clock::timeout(TIMEOUT, sessions.recv())
		.await
		.expect("accept timed out")
		.expect("server stopped");
	assert_eq!(counts.built.load(Ordering::Relaxed), built);
}
