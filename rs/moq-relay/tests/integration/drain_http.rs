//! A draining relay sheds its public HTTP connections: HTTP/1 closes after its response,
//! HTTP/2 hears a GOAWAY, and neither is held past the drain deadline.

use axum::body::{Body, Bytes};
use moq_relay::{Relay, shutdown};
use std::{convert::Infallible, net::SocketAddr, time::Duration};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpStream,
	sync::mpsc,
};

/// Only a hang reaches it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// One frame far past what a socket's buffers hold.
const LARGE: usize = 32 << 20;

/// A relay whose one `/stream` response sends what the test feeds it, after a first `a`.
struct Streaming {
	http: SocketAddr,
	/// Dropped to end the response.
	feed: Option<mpsc::UnboundedSender<Bytes>>,
	trigger: shutdown::Trigger,
	running: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Streaming {
	async fn start(drain: Duration) -> Self {
		kio::clock::host_time(); // a real relay on real sockets
		moq_tokio::crypto::install_default();
		let mut config = crate::relay_config();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.auth.public = vec![moq_auth::Prefix::all()];
		config.drain_timeout = Some(drain.into());
		let relay = Relay::load(config).await.expect("load relay").with_signals(false);

		let (feed, frames) = mpsc::unbounded_channel::<Bytes>();
		feed.send("a".into()).unwrap();
		let frames = std::sync::Arc::new(std::sync::Mutex::new(Some(frames)));
		let stream = async move || {
			let frames = frames.lock().unwrap().take().expect("one request");
			Body::from_stream(futures_util::stream::unfold(frames, async |mut frames| {
				let frame = frames.recv().await?;
				Some((Ok::<_, Infallible>(frame), frames))
			}))
		};
		let web = relay
			.web()
			.routes()
			.route("/stream", axum::routing::get(stream))
			.route("/large", axum::routing::get(async || Bytes::from_static(&[0; LARGE])));
		let http = relay.web_addrs().http.expect("bound HTTP");
		let trigger = relay.shutdown_trigger().clone();
		let ready = relay.ready();
		let running = tokio::spawn(relay.with_web(web).run());
		ready.wait().await.expect("relay ready");
		Self {
			http,
			feed: Some(feed),
			trigger,
			running,
		}
	}

	async fn exits(self) {
		kio::clock::timeout(TIMEOUT, self.running)
			.await
			.expect("relay exits")
			.expect("relay task")
			.expect("relay run");
	}
}

/// Send an HTTP/1.1 GET and read the response's head.
async fn get(stream: &mut TcpStream, path: &str) -> String {
	let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
	stream.write_all(request.as_bytes()).await.unwrap();
	let mut head = Vec::new();
	while !head.ends_with(b"\r\n\r\n") {
		head.push(stream.read_u8().await.unwrap());
	}
	String::from_utf8(head).unwrap().to_ascii_lowercase()
}

#[tokio::test]
async fn http1_closes_after_its_response() {
	let mut relay = Streaming::start(Duration::from_secs(600)).await;
	// Holds the drain, so the other connection outlives its start.
	let mut held = TcpStream::connect(relay.http).await.unwrap();
	get(&mut held, "/stream").await;

	let mut reused = TcpStream::connect(relay.http).await.unwrap();
	let head = get(&mut reused, "/health").await;
	assert!(!head.contains("connection: close"), "closed before the drain: {head}");
	reused.read_exact(&mut [0; 3]).await.unwrap();

	relay.trigger.start();
	let head = get(&mut reused, "/health").await;
	assert!(
		head.starts_with("http/1.1 200") && head.contains("connection: close"),
		"{head}"
	);
	let mut body = Vec::new();
	let read = kio::clock::timeout(TIMEOUT, reused.read_to_end(&mut body)).await;
	read.expect("the connection stayed open").unwrap();
	assert_eq!(body, b"ok\n");

	assert!(!relay.running.is_finished(), "the relay exited under a response");
	relay.feed = None;
	// Its headers went out before the drain, with no word of closing.
	let read = kio::clock::timeout(TIMEOUT, held.read_to_end(&mut Vec::new())).await;
	read.expect("the streamed connection stayed open").unwrap();
	relay.exits().await;
}

#[tokio::test]
async fn http2_hears_a_goaway() {
	let mut relay = Streaming::start(Duration::from_secs(600)).await;
	let stream = TcpStream::connect(relay.http).await.unwrap();
	let (mut client, connection) = h2::client::handshake(stream).await.unwrap();
	let connection = tokio::spawn(connection);
	let request = http(&relay, "/stream");
	let mut streaming = client.send_request(request, true).unwrap().0.await.unwrap().into_body();
	assert_eq!(streaming.data().await.unwrap().unwrap(), "a");

	relay.trigger.start();
	// The GOAWAY refuses new streams, and leaves the one in flight to finish.
	let refused = async {
		loop {
			match std::future::poll_fn(|cx| client.poll_ready(cx)).await {
				Ok(()) => {}
				Err(_) => return,
			}
			let Ok((response, _)) = client.send_request(http(&relay, "/health"), true) else {
				return;
			};
			match response.await {
				Ok(response) => assert!(!response.headers().contains_key("connection"), "{response:?}"),
				Err(_) => return,
			}
		}
	};
	kio::clock::timeout(TIMEOUT, refused).await.expect("no GOAWAY");

	relay.feed.as_ref().unwrap().send("b".into()).unwrap();
	assert_eq!(streaming.data().await.unwrap().unwrap(), "b");
	relay.feed = None;
	while let Some(data) = streaming.data().await {
		assert_eq!(data.expect("the GOAWAY cut the response"), "", "data past the end");
	}
	kio::clock::timeout(TIMEOUT, connection)
		.await
		.expect("the connection stayed open")
		.unwrap()
		.expect("a clean close");
	relay.exits().await;
}

fn http(relay: &Streaming, path: &str) -> axum::http::Request<()> {
	axum::http::Request::get(format!("http://{}{path}", relay.http))
		.body(())
		.unwrap()
}

#[tokio::test]
async fn a_stalled_response_ends_with_the_deadline() {
	const DRAIN: Duration = Duration::from_secs(1);
	let relay = Streaming::start(DRAIN).await;
	let mut held = TcpStream::connect(relay.http).await.unwrap();
	get(&mut held, "/stream").await;
	let started = kio::clock::now();
	relay.trigger.start();
	relay.exits().await;
	assert!(started.elapsed() >= DRAIN, "the drain left a response behind");
}

/// A client slow to take a response hyper already holds in full still gets all of it.
#[tokio::test]
async fn a_large_response_is_sent_before_the_exit() {
	let relay = Streaming::start(Duration::from_secs(600)).await;
	let mut http1 = TcpStream::connect(relay.http).await.unwrap();
	get(&mut http1, "/large").await;
	relay.trigger.start();
	kio::clock::sleep(Duration::from_millis(500)).await;
	// A Windows socket takes a write of any size whole, leaving the relay nothing to send.
	#[cfg(not(windows))]
	assert!(!relay.running.is_finished(), "the relay exited with a response unsent");
	kio::clock::timeout(TIMEOUT, http1.read_exact(&mut vec![0; LARGE]))
		.await
		.expect("the response stalled")
		.expect("the response was cut");
	relay.exits().await;

	let relay = Streaming::start(Duration::from_secs(600)).await;
	let stream = TcpStream::connect(relay.http).await.unwrap();
	let (mut client, connection) = h2::client::handshake(stream).await.unwrap();
	tokio::spawn(connection);
	let response = client.send_request(http(&relay, "/large"), true).unwrap().0.await;
	let mut body = response.unwrap().into_body();
	relay.trigger.start();
	kio::clock::sleep(Duration::from_millis(500)).await;
	assert!(!relay.running.is_finished(), "the relay exited with a stream unsent");
	let read = async {
		let mut total = 0;
		while let Some(data) = body.data().await {
			let len = data.expect("the response was cut").len();
			body.flow_control().release_capacity(len).unwrap();
			total += len;
		}
		total
	};
	assert_eq!(
		kio::clock::timeout(TIMEOUT, read).await.expect("the response stalled"),
		LARGE
	);
	relay.exits().await;
}
