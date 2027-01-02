use super::*;
use axum::{Router, routing::get, routing::post};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TIMEOUT: Duration = Duration::from_secs(10);

async fn pair(timeout: Option<Duration>) -> (Io<tokio::io::DuplexStream>, tokio::io::DuplexStream, Arc<State>) {
	let (server, client) = tokio::io::duplex(1024);
	let acceptor = Acceptor {
		inner: axum_server::accept::DefaultAcceptor::new(),
		timeout,
		shutdown: None,
	};
	let (io, service) = acceptor.accept(server, ()).await.unwrap();
	(io, client, service.state)
}

#[tokio::test(start_paused = true)]
async fn response_finishing_between_idle_check_and_wait_wakes_the_drain() {
	let (_io, _client, state) = pair(None).await;
	let mut active = Some(Active::new(state.clone(), Version::HTTP_11));
	let mut drain = std::pin::pin!(state.wait_until(|| {
		let idle = state.lock().active == 0;
		drop(active.take());
		idle
	}));
	assert!(futures_util::poll!(&mut drain).is_ready());
}

#[tokio::test(start_paused = true)]
async fn pre_request_idle_is_closable_but_a_partial_head_is_not() {
	let (mut io, mut client, state) = pair(None).await;
	let mut idle = std::pin::pin!(io.closable());
	assert!(futures_util::poll!(&mut idle).is_ready());
	client.write_all(b"G").await.unwrap();
	io.read_u8().await.unwrap();
	let mut idle = std::pin::pin!(io.closable());
	assert!(futures_util::poll!(&mut idle).is_pending());
	let active = Active::new(state, Version::HTTP_11);
	assert!(futures_util::poll!(&mut idle).is_pending());
	drop(active);
	assert!(futures_util::poll!(&mut idle).is_ready());
}

#[tokio::test(start_paused = true)]
async fn post_body_and_pipelined_head_have_separate_shutdown_boundaries() {
	for (body, split) in [(b"x".as_slice(), false), (b"x", true), (b"xG", false)] {
		let (io, mut client, state) = pair(None).await;
		let mut idle = std::pin::pin!(io.closable());
		let (release, wait) = tokio::sync::oneshot::channel();
		let wait = Arc::new(Mutex::new(Some(wait)));
		let router = Router::new().route(
			"/",
			post(move |body: Bytes| {
				let wait = wait.lock().unwrap().take().unwrap();
				async move {
					assert_eq!(body, "x");
					wait.await.unwrap();
					StatusCode::NO_CONTENT
				}
			}),
		);
		let service = Requests { inner: router, state };
		let builder = builder(None);
		let mut connection = std::pin::pin!(builder.serve_connection(
			hyper_util::rt::TokioIo::new(io),
			hyper_util::service::TowerToHyperService::new(service),
		));
		client
			.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n")
			.await
			.unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		client.write_all(body).await.unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		assert!(futures_util::poll!(&mut idle).is_pending());
		if split {
			client.write_all(b"G").await.unwrap();
			assert!(futures_util::poll!(&mut connection).is_pending());
		}
		release.send(()).unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		assert_eq!(futures_util::poll!(&mut idle).is_pending(), split || body == b"xG");
	}
}

/// An inner acceptor whose handshake never completes, like a TLS peer that
/// connects and never sends a ClientHello.
#[derive(Clone)]
struct Stalled;
impl<I, S> Accept<I, S> for Stalled {
	type Stream = I;
	type Service = S;
	type Future = std::future::Pending<io::Result<(I, S)>>;
	fn accept(&self, _stream: I, _service: S) -> Self::Future {
		std::future::pending()
	}
}

#[tokio::test(start_paused = true)]
async fn a_stalled_handshake_counts_toward_idle() {
	let (server, _client) = tokio::io::duplex(1024);
	let acceptor = Acceptor {
		inner: Stalled,
		timeout: Some(TIMEOUT),
		shutdown: None,
	};
	let start = Instant::now();
	let result = kio::clock::timeout(TIMEOUT * 2, acceptor.accept(server, ()))
		.await
		.expect("stalled handshake survived its deadline");
	assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
	assert_eq!(start.elapsed(), TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn incoming_activity_does_not_extend_an_incomplete_request() {
	let (mut io, mut client, _) = pair(Some(TIMEOUT)).await;
	for _ in 0..9 {
		client.write_all(b"x").await.unwrap();
		assert_eq!(io.read_u8().await.unwrap(), b'x');
		tokio::time::advance(Duration::from_secs(1)).await;
	}
	tokio::time::advance(Duration::from_secs(1)).await;
	assert_eq!(io.read_u8().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[tokio::test(start_paused = true)]
async fn active_response_defers_idle_until_its_body_ends() {
	let (mut io, _client, state) = pair(Some(TIMEOUT)).await;
	let active = Active::new(state, Version::HTTP_2);
	let mut body = ResponseBody {
		body: Body::from("response"),
		active: Some(active),
	};
	tokio::time::advance(TIMEOUT * 2).await;
	assert!(
		io.poll_deadline(&mut Context::from_waker(std::task::Waker::noop()))
			.is_ok()
	);
	std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
		.await
		.unwrap()
		.unwrap();
	assert!(
		io.poll_deadline(&mut Context::from_waker(std::task::Waker::noop()))
			.is_ok()
	);
	tokio::time::advance(TIMEOUT).await;
	assert_eq!(io.read_u8().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[tokio::test(start_paused = true)]
async fn a_disabled_timeout_has_no_deadline() {
	let (mut io, _client, _) = pair(None).await;
	tokio::time::advance(TIMEOUT * 2).await;
	assert!(
		io.poll_deadline(&mut Context::from_waker(std::task::Waker::noop()))
			.is_ok()
	);
}

#[tokio::test(start_paused = true)]
async fn http2_pings_and_partial_headers_do_not_extend_idle() {
	for mode in [0, 1, 2] {
		let trickle = mode == 1;
		let active = mode == 2;
		let (server, mut client) = tokio::io::duplex(4096);
		let acceptor = Acceptor {
			inner: axum_server::accept::DefaultAcceptor::new(),
			timeout: Some(TIMEOUT),
			shutdown: None,
		};
		let (started_tx, started_rx) = tokio::sync::oneshot::channel();
		let started = Arc::new(Mutex::new(Some(started_tx)));
		let router = axum::Router::new().route(
			"/",
			axum::routing::get(move || {
				let started = started.clone();
				async move {
					started.lock().unwrap().take().unwrap().send(()).unwrap();
					std::future::pending::<Response<Body>>().await
				}
			}),
		);
		let (io, service) = acceptor.accept(server, router).await.unwrap();
		let serving = tokio::spawn(crate::task::boxed(async move {
			let mut builder =
				hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new()).http2_only();
			builder
				.http2()
				.timer(hyper_util::rt::TokioTimer::new())
				.keep_alive_interval((!trickle).then_some(Duration::from_secs(2)))
				.keep_alive_timeout(Duration::from_secs(2));
			builder
				.serve_connection(
					hyper_util::rt::TokioIo::new(io),
					hyper_util::service::TowerToHyperService::new(service),
				)
				.await
		}));
		client
			.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
			.await
			.unwrap();
		if trickle {
			// A HEADERS frame announcing 100 bytes but sending only one never
			// completes a request, even though the connection is receiving data.
			client.write_all(&[0, 0, 100, 1, 1, 0, 0, 0, 1, 0x82]).await.unwrap();
		}
		if active {
			// Indexed GET, http, and /, followed by a literal :authority.
			let headers = [
				0x82, 0x86, 0x84, 0x01, 9, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
			];
			client
				.write_all(&[0, 0, headers.len() as u8, 1, 5, 0, 0, 0, 1])
				.await
				.unwrap();
			client.write_all(&headers).await.unwrap();
		}
		let pings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let observed = pings.clone();
		let peer = tokio::spawn(crate::task::boxed(async move {
			loop {
				let mut header = [0u8; 9];
				if client.read_exact(&mut header).await.is_err() {
					break;
				}
				let len = (usize::from(header[0]) << 16) | (usize::from(header[1]) << 8) | usize::from(header[2]);
				let mut payload = vec![0; len];
				client.read_exact(&mut payload).await.unwrap();
				if header[3] == 4 && header[4] == 0 && !trickle {
					client.write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0]).await.unwrap();
				}
				if header[3] == 6 && header[4] == 0 {
					observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					header[4] = 1;
					if client.write_all(&header).await.is_err() || client.write_all(&payload).await.is_err() {
						break;
					}
				}
			}
		}));
		if active {
			started_rx.await.unwrap();
			tokio::time::advance(TIMEOUT * 2).await;
			tokio::task::yield_now().await;
			assert!(!serving.is_finished(), "active HTTP/2 request was dropped");
			peer.abort();
			let _ = peer.await;
			serving.abort();
			let _ = serving.await;
			continue;
		}
		let start = Instant::now();
		let result = kio::clock::timeout(TIMEOUT * 2, serving)
			.await
			.expect("idle HTTP/2 connection survived its deadline")
			.unwrap();
		assert!(result.is_err(), "idle HTTP/2 connection succeeded");
		assert_eq!(start.elapsed(), TIMEOUT);
		if !trickle {
			assert!(
				pings.load(std::sync::atomic::Ordering::Relaxed) > 0,
				"client did not ACK a PING"
			);
		}
		peer.await.unwrap();
	}
}

/// Serve `router` over an in-memory connection buffering `buffer` bytes each way, as
/// `axum_server` does.
async fn serve(router: Router, buffer: usize) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<bool>) {
	let (server, client) = tokio::io::duplex(buffer);
	let acceptor = Acceptor {
		inner: axum_server::accept::DefaultAcceptor::new(),
		timeout: Some(TIMEOUT),
		shutdown: None,
	};
	let (io, service) = acceptor.accept(server, router).await.unwrap();
	let serving = tokio::spawn(crate::task::boxed(async move {
		builder(Some(TIMEOUT))
			.serve_connection_with_upgrades(
				hyper_util::rt::TokioIo::new(io),
				hyper_util::service::TowerToHyperService::new(service),
			)
			.await
			.is_ok()
	}));
	(client, serving)
}

/// Wait for the server to close a stalled connection at its deadline, returning whether it
/// thought the connection ended cleanly.
async fn closed(serving: tokio::task::JoinHandle<bool>) -> bool {
	let start = Instant::now();
	let clean = kio::clock::timeout(TIMEOUT * 2, serving)
		.await
		.expect("a stalled connection survived its deadline")
		.unwrap();
	assert_eq!(start.elapsed(), TIMEOUT);
	clean
}

/// An HTTP/2 client whose streams may each receive `window` bytes until it releases more.
async fn connect(io: tokio::io::DuplexStream, window: u32) -> h2::client::SendRequest<Bytes> {
	let (client, connection) = h2::client::Builder::new()
		.initial_window_size(window)
		.initial_connection_window_size(1 << 20)
		.handshake(io)
		.await
		.unwrap();
	tokio::spawn(crate::task::boxed(async move {
		let _ = connection.await;
	}));
	client
}

async fn request(client: &mut h2::client::SendRequest<Bytes>, path: &str) -> Result<h2::RecvStream, h2::Error> {
	std::future::poll_fn(|cx| client.poll_ready(cx)).await?;
	let request = Request::get(format!("http://localhost{path}")).body(()).unwrap();
	let (response, _) = client.send_request(request, true)?;
	Ok(response.await?.into_body())
}

type Frames = tokio::sync::mpsc::UnboundedReceiver<Bytes>;

/// A router answering `/small`, `/large` with `large` as one frame, and `/endless`.
fn responses(large: usize) -> Router {
	Router::new()
		.route("/small", get(|| async { "small" }))
		.route("/large", get(move || async move { vec![0u8; large] }))
		.route(
			"/endless",
			get(|| async {
				let frame = || Ok::<_, std::convert::Infallible>(Bytes::from_static(&[0; 1024]));
				Body::from_stream(futures_util::stream::repeat_with(frame))
			}),
		)
}

/// A body producing a frame each time one is sent.
fn produced(frames: Frames) -> Body {
	Body::from_stream(futures_util::stream::unfold(frames, |mut frames| async {
		let frame = frames.recv().await?;
		Some((Ok::<_, std::convert::Infallible>(frame), frames))
	}))
}

/// The response a client stops taking is reset, however little of it is left, while other
/// requests on the connection carry on.
#[tokio::test(start_paused = true)]
async fn an_unread_http2_response_is_reset_alone() {
	// No window at all, a last chunk cut short, a window ending on a chunk, and one mid-body.
	for (window, large) in [(0, 100), (10, 100), (CHUNK as u32, 1 << 20), (20_000, 1 << 20)] {
		let (io, serving) = serve(responses(large), 1 << 16).await;
		let mut client = connect(io, window).await;
		let mut stalled = request(&mut client, "/large").await.unwrap();
		let start = Instant::now();
		while start.elapsed() < TIMEOUT * 2 {
			drop(request(&mut client, "/small").await.unwrap());
			kio::clock::sleep(TIMEOUT / 10).await;
		}
		let err = loop {
			let data = kio::clock::timeout(TIMEOUT, stalled.data())
				.await
				.expect("a stalled response was never reset");
			match data.expect("a stalled response ended cleanly") {
				Ok(_) => {}
				Err(err) => break err,
			}
		};
		assert_eq!(err.reason(), Some(h2::Reason::CANCEL), "window {window}");
		// Nothing of the reset response keeps the connection active.
		kio::clock::timeout(TIMEOUT * 2, serving)
			.await
			.expect("a reset response kept its connection active")
			.unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn a_slow_http2_response_outlives_the_timeout() {
	let len = 20 * CHUNK;
	let (io, serving) = serve(responses(len), 1 << 16).await;
	let mut client = connect(io, CHUNK as u32).await;
	let mut body = request(&mut client, "/large").await.unwrap();
	let start = Instant::now();
	let mut received = 0;
	while let Some(data) = body.data().await {
		let data = data.unwrap();
		received += data.len();
		kio::clock::sleep(TIMEOUT / 4).await;
		body.flow_control().release_capacity(data.len()).unwrap();
	}
	assert_eq!(received, len);
	assert!(start.elapsed() > TIMEOUT * 2);
	assert!(!serving.is_finished());
}

/// A live response with nothing to send waits on its handler, not the client.
#[tokio::test(start_paused = true)]
async fn a_quiet_http2_response_has_no_deadline() {
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
	let body = Arc::new(Mutex::new(Some(produced(rx))));
	let router = Router::new().route(
		"/",
		get(move || std::future::ready(body.lock().unwrap().take().unwrap())),
	);
	let (io, serving) = serve(router, 1 << 16).await;
	let mut client = connect(io, 1 << 16).await;
	let mut body = request(&mut client, "/").await.unwrap();
	for _ in 0..3 {
		tx.send(Bytes::from_static(b"live")).unwrap();
		assert_eq!(body.data().await.unwrap().unwrap(), "live");
		kio::clock::sleep(TIMEOUT * 2).await;
	}
	assert!(!serving.is_finished());
	drop(tx);
	while let Some(data) = body.data().await {
		assert!(data.unwrap().is_empty());
	}
	assert!(
		!kio::clock::timeout(TIMEOUT * 2, serving)
			.await
			.expect("a finished response kept its connection active")
			.unwrap()
	);
}

/// A link slower than the timeout per response keeps it, whether or not more is still coming.
#[tokio::test(start_paused = true)]
async fn an_http2_response_draining_over_a_slow_link_outlives_the_timeout() {
	const LEN: usize = 20 * CHUNK;
	let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
	let body = Arc::new(Mutex::new(Some(produced(rx))));
	let router = Router::new().route(
		"/",
		get(move || std::future::ready(body.lock().unwrap().take().unwrap())),
	);
	let (link, serving) = serve(router, 1024).await;
	let (near, io) = tokio::io::duplex(1 << 20);
	let (mut from_server, mut to_server) = tokio::io::split(link);
	let (mut from_client, mut to_client) = tokio::io::split(near);
	tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut to_server).await });
	tokio::spawn(async move {
		let mut buf = vec![0; 4096];
		while let Ok(n @ 1..) = from_server.read(&mut buf).await {
			to_client.write_all(&buf[..n]).await.unwrap();
			kio::clock::sleep(TIMEOUT / 100).await;
		}
		to_client.shutdown().await.unwrap();
	});

	// The window takes the whole response at once, so only the link holds it back.
	let mut client = connect(io, 1 << 20).await;
	tx.send(Bytes::from(vec![0; LEN])).unwrap();
	let start = Instant::now();
	let mut body = request(&mut client, "/").await.unwrap();
	let mut received = 0;
	while received < LEN {
		received += body.data().await.unwrap().unwrap().len();
	}
	assert!(start.elapsed() > TIMEOUT * 2);
	// Everything sent was taken, so a quiet handler has no deadline.
	kio::clock::sleep(TIMEOUT * 2).await;
	assert!(!serving.is_finished());
	drop(tx);
}

#[tokio::test(start_paused = true)]
async fn an_unread_http1_response_is_closed_and_a_slow_one_is_not() {
	let len = 1 << 20;
	for (path, slow) in [("/large", false), ("/endless", false), ("/large", true)] {
		let (mut client, serving) = serve(responses(len), 1 << 14).await;
		client
			.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes())
			.await
			.unwrap();
		if !slow {
			assert!(!closed(serving).await);
			continue;
		}
		let start = Instant::now();
		let mut received = 0;
		let mut buf = vec![0; 1 << 14];
		loop {
			let n = client.read(&mut buf).await.unwrap();
			if n == 0 {
				break;
			}
			received += n;
			kio::clock::sleep(TIMEOUT / 10).await;
		}
		assert!(received > len, "a slow response was cut off at {received}");
		assert!(start.elapsed() > TIMEOUT * 2);
	}
}

#[tokio::test(start_paused = true)]
async fn a_stalled_request_body_is_closed_and_a_slow_one_is_not() {
	for slow in [false, true] {
		let router = Router::new().route("/", post(|body: Bytes| async move { body }));
		let (mut client, serving) = serve(router, 1024).await;
		client
			.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\n")
			.await
			.unwrap();
		if !slow {
			// Whether hyper calls it an error depends on what the handler answered.
			closed(serving).await;
			continue;
		}
		for _ in 0..10 {
			kio::clock::sleep(TIMEOUT / 2).await;
			client.write_all(b"x").await.unwrap();
		}
		let mut response = String::new();
		client.read_to_string(&mut response).await.unwrap();
		assert!(response.ends_with("xxxxxxxxxx"), "{response}");
	}
}

/// Building a 101 lifts nothing: only taking the stream out from under HTTP does.
#[tokio::test(start_paused = true)]
async fn an_upgrade_is_bounded_until_it_is_handed_over() {
	type Upgraded = tokio::sync::oneshot::Sender<hyper::upgrade::Upgraded>;
	async fn upgrade(tx: Upgraded, mut request: axum::extract::Request) -> Response<Body> {
		let upgrade = hyper::upgrade::on(&mut request);
		tokio::spawn(async move {
			if let Ok(upgraded) = upgrade.await {
				let _ = tx.send(upgraded);
			}
		});
		Response::builder()
			.status(axum::http::StatusCode::SWITCHING_PROTOCOLS)
			.header("connection", "upgrade")
			.header("upgrade", "test")
			.body(Body::empty())
			.unwrap()
	}

	for handed in [false, true] {
		let (tx, rx) = tokio::sync::oneshot::channel();
		let tx = Arc::new(Mutex::new(Some(tx)));
		let router = Router::new().route(
			"/",
			get(move |request: axum::extract::Request| {
				let tx = tx.lock().unwrap().take().unwrap();
				upgrade(tx, request)
			}),
		);
		let (mut client, _serving) = serve(router, 1024).await;
		client
			.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: test\r\n\r\n")
			.await
			.unwrap();
		let upgraded = rx.await.unwrap();
		let mut parts = hyper_util::server::conn::auto::upgrade::downcast::<
			hyper_util::rt::TokioIo<Io<tokio::io::DuplexStream>>,
		>(upgraded)
		.unwrap();
		if handed {
			let mut inner = parts.io.into_inner().into_inner();
			kio::clock::sleep(TIMEOUT * 2).await;
			inner.write_all(b"x").await.unwrap();
		} else {
			kio::clock::sleep(TIMEOUT * 2).await;
			let err = parts.io.inner_mut().write_all(b"x").await.unwrap_err();
			assert_eq!(err.kind(), io::ErrorKind::TimedOut);
		}
	}
}

/// hyper takes all of a response well before its client does, whatever it is asked for next, so
/// what the response keeps outlives its body.
#[tokio::test(start_paused = true)]
async fn an_unread_response_keeps_what_it_holds() {
	const LEN: usize = 1 << 16;
	for http2 in [false, true] {
		let guard = Arc::new(());
		let held = Arc::downgrade(&guard);
		// Taken by the one request for it, leaving none with the router.
		let guard = Arc::new(Mutex::new(Some(guard)));
		let router = Router::new()
			.route(
				"/held",
				get(move || async move {
					let guard = guard.lock().unwrap().take();
					(axum::Extension(UntilSent::new(guard)), vec![0u8; LEN])
				}),
			)
			.route("/", get(|| async { "hello" }));
		let (mut client, serving) = serve(router, 1 << 10).await;
		if http2 {
			let mut client = connect(client, 1 << 10).await;
			let mut body = request(&mut client, "/held").await.unwrap();
			kio::clock::sleep(TIMEOUT / 2).await;
			assert_eq!(held.strong_count(), 1, "released unread over HTTP/2");
			let mut received = 0;
			while let Some(data) = body.data().await {
				let data = data.unwrap();
				received += data.len();
				body.flow_control().release_capacity(data.len()).unwrap();
			}
			assert_eq!(received, LEN);
		} else {
			let get = |path| format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
			let requests = get("/held") + &get("/") + &get("/");
			client.write_all(requests.as_bytes()).await.unwrap();
			kio::clock::sleep(TIMEOUT / 2).await;
			assert_eq!(held.strong_count(), 1, "released unread over HTTP/1");
			let mut received = Vec::new();
			while !received.ends_with(b"hello") || received.len() < LEN {
				received.push(client.read_u8().await.unwrap());
			}
		}
		kio::clock::sleep(TIMEOUT / 10).await;
		assert_eq!(held.strong_count(), 0, "still held once read, http2={http2}");
		serving.abort();
	}
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_accept_needs_actual_http_bytes_to_hold_drain() {
	let (trigger, shutdown) = Observer::new(TIMEOUT);
	let (server, _client) = tokio::io::duplex(1024);
	let acceptor = Acceptor {
		inner: axum_server::accept::DefaultAcceptor::new(),
		timeout: Some(TIMEOUT),
		shutdown: Some(shutdown),
	};
	let accepting = acceptor.accept(server, ());
	trigger.start();
	let (mut io, _) = accepting.await.unwrap();
	assert!(futures_util::poll!(std::pin::pin!(io.read_u8())).is_pending());
	assert!(futures_util::poll!(std::pin::pin!(io.closable())).is_ready());
}

#[tokio::test(start_paused = true)]
async fn shutdown_after_chunked_body_preserves_a_pipelined_request() {
	for suffix in ["", "G", "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"] {
		let (trigger, shutdown) = Observer::new(TIMEOUT);
		let (server, mut client) = tokio::io::duplex(1024);
		let acceptor = Acceptor {
			inner: axum_server::accept::DefaultAcceptor::new(),
			timeout: None,
			shutdown: Some(shutdown),
		};
		let (io, requests) = acceptor.accept(server, ()).await.unwrap();
		let state = requests.state;
		let mut idle = std::pin::pin!(io.closable());
		let (release, wait) = tokio::sync::oneshot::channel();
		let wait = Arc::new(Mutex::new(Some(wait)));
		let router = Router::new().route(
			"/",
			post(move |body: Bytes| {
				let wait = wait.lock().unwrap().take().unwrap();
				async move {
					assert_eq!(body, "x");
					wait.await.unwrap();
					StatusCode::NO_CONTENT
				}
			})
			.get(|| async { std::future::pending::<StatusCode>().await }),
		);
		let service = Requests { inner: router, state };
		let builder = builder(None);
		let mut connection = std::pin::pin!(builder.serve_connection(
			hyper_util::rt::TokioIo::new(io),
			hyper_util::service::TowerToHyperService::new(service),
		));
		client
			.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n")
			.await
			.unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		client.write_all(format!("0\r\n\r\n{suffix}").as_bytes()).await.unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		trigger.start();
		release.send(()).unwrap();
		let served = futures_util::poll!(&mut connection);
		if suffix.is_empty() {
			assert!(served.is_ready());
		} else {
			assert!(served.is_pending(), "closed before dispatching {suffix:?}");
		}
		assert_eq!(
			futures_util::poll!(&mut idle).is_pending(),
			!suffix.is_empty(),
			"{suffix:?}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn shutdown_after_rejection_does_not_treat_an_unread_body_as_a_head() {
	let (mut io, mut client, state) = pair(None).await;
	let mut idle = std::pin::pin!(io.closable());
	let router = Router::new().route("/", post(|| async { StatusCode::FORBIDDEN }));
	let mut service = Requests { inner: router, state };
	// A one-byte body still on the socket, not queued in Hyper.
	struct Delayed;
	impl http_body::Body for Delayed {
		type Data = Bytes;
		type Error = std::convert::Infallible;
		fn poll_frame(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
			Poll::Pending
		}
		fn size_hint(&self) -> SizeHint {
			SizeHint::with_exact(1)
		}
	}
	let request = Request::post("/").body(Delayed).unwrap();
	assert_eq!(service.call(request).await.unwrap().status(), StatusCode::FORBIDDEN);
	client.write_all(b"x").await.unwrap();
	io.read_u8().await.unwrap();
	assert!(futures_util::poll!(&mut idle).is_ready());
}

#[tokio::test(start_paused = true)]
async fn shutdown_after_a_coalesced_post_distinguishes_the_next_head() {
	for (body, reject) in [
		("Content-Length: 2\r\n\r\nxx", false),
		("Transfer-Encoding: chunked\r\n\r\n2\r\nxx\r\n0\r\n\r\n", false),
		("Content-Length: 2\r\n\r\nxx", true),
	] {
		let (io, mut client, state) = pair(None).await;
		let mut idle = std::pin::pin!(io.closable());
		let mut next = std::pin::pin!(io.closable());
		let route = if reject {
			post(|| async { StatusCode::FORBIDDEN })
		} else {
			post(|body: Bytes| async move {
				assert_eq!(body, "xx");
				StatusCode::NO_CONTENT
			})
		};
		let service = Requests {
			inner: Router::new().route("/", route),
			state,
		};
		let builder = builder(None);
		let mut connection = std::pin::pin!(builder.serve_connection(
			hyper_util::rt::TokioIo::new(io),
			hyper_util::service::TowerToHyperService::new(service),
		));
		client
			.write_all(format!("POST / HTTP/1.1\r\nHost: localhost\r\n{body}").as_bytes())
			.await
			.unwrap();
		let mut response = [0; 12];
		tokio::select! {
			biased;
			end = &mut connection => panic!("unexpected close: {end:?}"),
			read = client.read_exact(&mut response) => read.unwrap(),
		};
		assert_eq!(&response, if reject { b"HTTP/1.1 403" } else { b"HTTP/1.1 204" });
		assert!(
			futures_util::poll!(&mut idle).is_ready(),
			"held an empty connection after {body:?}, reject={reject}"
		);
		client.write_all(b"G").await.unwrap();
		assert!(futures_util::poll!(&mut connection).is_pending());
		assert!(
			futures_util::poll!(&mut next).is_pending(),
			"lost a head after {body:?}, reject={reject}"
		);
	}
}
