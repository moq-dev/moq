use std::{
	io::{self, IoSliceMut},
	net::{Ipv4Addr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Context, Waker},
};

use rcgen::CertifiedKey;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

#[derive(Debug, Default)]
struct Gate {
	blocked: AtomicBool,
	attempted: tokio::sync::Notify,
	wakers: Mutex<Vec<Waker>>,
}

#[derive(Debug)]
struct Socket {
	inner: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket>,
	gate: Arc<Gate>,
}

impl crate::quic::driver::endpoint::AsyncUdpSocket for Socket {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [kuic_sock::udp::RecvMeta],
	) -> Poll<io::Result<usize>> {
		self.inner.poll_recv(cx, bufs, meta)
	}

	fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
		if self.gate.blocked.load(Ordering::SeqCst) {
			self.gate.attempted.notify_one();
			return Err(io::ErrorKind::WouldBlock.into());
		}
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		let mut wakers = self.gate.wakers.lock().unwrap();
		if self.gate.blocked.load(Ordering::SeqCst) {
			if !wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
				wakers.push(cx.waker().clone());
			}
			return Poll::Pending;
		}
		drop(wakers);
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}
}

/// A connected client and server QUIC connection, plus the endpoints that drive them.
async fn pair() -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
) {
	let (client, server, endpoints, _) = gated_pair().await;
	(client, server, endpoints)
}

#[tokio::test]
#[tracing_test::traced_test]
async fn connect_credentials_stay_out_of_traces() {
	let (client, server, _endpoints) = pair().await;
	let url: url::Url = "https://localhost/room?jwt=url-credential".parse().unwrap();
	let mut request = ConnectRequest::new(url);
	request
		.headers
		.append(http::header::AUTHORIZATION, "Bearer header-credential".parse().unwrap());
	request
		.headers
		.append(http::header::COOKIE, "session=cookie-credential".parse().unwrap());
	let accept = async {
		let request = crate::quic::web::Connecting::accept(&server).await.unwrap();
		assert_eq!(request.headers[http::header::COOKIE], "session=cookie-credential");
		request.respond(http::StatusCode::OK).await.unwrap()
	};
	let (client, server) = tokio::join!(Connected::open(&client, request), accept);
	assert_eq!(client.unwrap().request.url, server.request.url);
	assert!(logs_contain("sending CONNECT request"));
	assert!(logs_contain("received CONNECT request"));
	for secret in ["url-credential", "header-credential", "cookie-credential"] {
		assert!(!logs_contain(secret));
	}
}

/// A HEADERS frame carrying a CONNECT with these exact pseudo-headers, which our own encoder
/// can't produce because it derives them from a parsed URL.
fn raw_connect(authority: &str, path: &str) -> Vec<u8> {
	// The empty QPACK prefix: no dynamic table references.
	let mut section = vec![0, 0];
	for (name, value) in [
		(":method", "CONNECT"),
		(":scheme", "https"),
		(":authority", authority),
		(":path", path),
		(":protocol", "webtransport"),
	] {
		// RFC 9204 section 4.5.6: a literal name with a 3-bit length prefix, then a literal
		// value with a 7-bit one, neither Huffman coded.
		assert!(value.len() < 127);
		match name.len() as u8 {
			len @ ..7 => section.push(0x20 | len),
			len => section.extend([0x27, len - 7]),
		}
		section.extend(name.bytes());
		section.push(value.len() as u8);
		section.extend(value.bytes());
	}
	// The HEADERS type, then a two-byte varint length.
	let mut frame = vec![0x01];
	frame.extend((0x4000 | section.len() as u16).to_be_bytes());
	frame.extend(section);
	frame
}

/// Accept a CONNECT with these raw pseudo-headers over a real connection.
async fn accept_raw(authority: &str, path: &str) -> Result<crate::quic::web::Connecting, Error> {
	let (client, server, _endpoints) = pair().await;
	let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(&raw_connect(authority, path)[..]).await.unwrap();
	crate::quic::web::Connecting::accept(&server).await
}

#[tokio::test]
async fn connect_accepts_raw_pseudo_headers() {
	for (authority, path, url) in [
		(
			"relay.example.com",
			"/allowed?jwt=T",
			"https://relay.example.com/allowed?jwt=T",
		),
		("relay.example.com:8443", "/", "https://relay.example.com:8443/"),
		("[::1]:8443", "/allowed", "https://[::1]:8443/allowed"),
		// Only `:authority` bars these; a path may hold them.
		(
			"relay.example.com",
			"/a@b?x=/c?d",
			"https://relay.example.com/a@b?x=/c?d",
		),
	] {
		let request = accept_raw(authority, path).await.unwrap();
		assert_eq!(request.url.as_str(), url);
	}
}

/// `:authority` and `:path` are joined into one URL, so neither may hold a delimiter that moves
/// the boundary and serves a different path, query, or host than the peer's headers name.
#[tokio::test]
async fn connect_refuses_smuggled_pseudo_headers() {
	for (authority, path) in [
		// A query in `:authority` swallows `:path`.
		("relay.example.com/other-tenant?jwt=T&x=", "/allowed"),
		("relay.example.com?jwt=T&x=", "/allowed"),
		// So does a path, which prefixes it.
		("relay.example.com/other-tenant", "/allowed"),
		("relay.example.com\\other-tenant", "/allowed"),
		("user@relay.example.com", "/allowed"),
		("user:pass@relay.example.com", "/allowed"),
		(":pass@relay.example.com", "/allowed"),
		("@relay.example.com", "/allowed"),
		("relay.example.com#", "/allowed"),
		("relay.example.com/other-tenant#", "/allowed"),
		("relay.example.com", "/allowed#fragment"),
		("relay.example.com", "/allowed?jwt=T#fragment"),
		("relay.example.com", "#/allowed"),
		// Without a leading slash, `:path` extends the host or port.
		("relay.example.com", "allowed"),
		("relay.example.com", ".evil.example/allowed"),
		("relay.example.com", ":8443/allowed"),
		("relay.example.com", "@evil.example/allowed"),
		("relay.example.com", "?jwt=T"),
		("relay.example.com", "*"),
		("relay.example.com", ""),
	] {
		match accept_raw(authority, path).await {
			Err(Error::Handshake(crate::quic::web::HandshakeError::Connect(_))) => {}
			Err(err) => panic!("{authority:?} {path:?} failed outside the decoder: {err}"),
			Ok(request) => panic!("{authority:?} {path:?} accepted as {}", request.url),
		}
	}
}

/// The dialed URL's userinfo stays out of `:authority`, where the server would refuse it.
#[tokio::test]
async fn connect_sends_no_userinfo() {
	let (client, server, _endpoints) = pair().await;
	let url: url::Url = "https://user:pass@localhost/room?jwt=x".parse().unwrap();
	let accept = async {
		let request = crate::quic::web::Connecting::accept(&server).await.unwrap();
		request.respond(http::StatusCode::OK).await.unwrap()
	};
	let (client, server) = tokio::join!(Connected::open(&client, ConnectRequest::new(url)), accept);
	client.unwrap();
	assert_eq!(server.request.url.as_str(), "https://localhost/room?jwt=x");
}

async fn gated_pair() -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
	Arc<Gate>,
) {
	gated_pair_with_transport(Default::default(), Default::default()).await
}

async fn gated_pair_with_transport(
	server_transport: crate::quic::driver::transport::Config,
	client_transport: crate::quic::driver::transport::Config,
) -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
	[crate::quic::driver::endpoint::Endpoint; 2],
	Arc<Gate>,
) {
	let (mut server_config, mut client_config) = configs();
	server_config.transport = server_transport;
	client_config.transport = client_transport;
	let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let gate = Arc::new(Gate::default());
	let socket = Socket {
		inner: crate::quic::driver::wrap_udp_socket(udp).unwrap(),
		gate: gate.clone(),
	};
	let socket: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket> = Box::new(socket);
	let server = crate::quic::driver::endpoint::Endpoint::new(
		crate::quic::driver::endpoint::Config::default().with_server(server_config),
		socket,
	)
	.unwrap();
	let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
	let client = crate::quic::driver::endpoint::Endpoint::new(Default::default(), udp).unwrap();
	let (client_conn, server_conn) = establish(&client, &client_config, &server).await;
	(client_conn, server_conn, [client, server], gate)
}

/// Connect `client` to `server`, returning each end's connection.
async fn establish(
	client: &crate::quic::driver::endpoint::Endpoint,
	config: &crate::quic::driver::client::Config,
	server: &crate::quic::driver::endpoint::Endpoint,
) -> (
	crate::quic::driver::connection::Connection,
	crate::quic::driver::connection::Connection,
) {
	let connecting = client.connect(config, server.local_addr(), "localhost").unwrap();
	let accept = async { server.accept().await.unwrap().accept().unwrap().await.unwrap() };
	tokio::join!(async { connecting.await.unwrap() }, accept)
}

/// A server's configuration, and that of a client trusting its certificate.
fn configs() -> (crate::quic::driver::server::Config, crate::quic::driver::client::Config) {
	crate::crypto::install_default();

	let CertifiedKey { cert, signing_key } = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();
	let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

	let server = crate::quic::driver::server::Config::with_single_cert(vec![cert.der().clone()], key).unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	let client = crate::quic::driver::client::Config::with_root_certificates(Arc::new(roots)).unwrap();
	(server, client)
}

/// A rejection carries its headers, so a server can tell the client when to retry.
#[tokio::test]
async fn a_rejection_carries_its_headers() {
	let (client, server, _endpoints) = pair().await;
	let reject = async {
		let request = crate::quic::web::Request::accept(server).await.unwrap();
		let mut response = ConnectResponse::new(http::StatusCode::SERVICE_UNAVAILABLE);
		response.headers.insert(http::header::RETRY_AFTER, "5".parse().unwrap());
		request.reject(response).await.unwrap();
	};
	// The client's own handshake stops at the status, so read the raw response.
	let connect = async {
		let _settings = Settings::connect(&client).await.unwrap();
		let (mut send, mut recv) = client.open_bi(Default::default()).await.unwrap();
		let url = url::Url::parse("https://localhost/").unwrap();
		ConnectRequest::new(url).to_proto().write(&mut send).await.unwrap();
		web_transport_proto::ConnectResponse::read(&mut recv).await.unwrap()
	};
	let ((), response) = tokio::join!(reject, connect);
	assert_eq!(response.status, http::StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(response.headers[http::header::RETRY_AFTER], "5");
}

/// A rejection cancelled while it waits for the client's acknowledgement still closes.
#[tokio::test]
async fn a_cancelled_rejection_still_closes() {
	let (client, server, _endpoints, gate) = gated_pair().await;
	// The caller may hold the connection past the rejection, so no last-handle close can help.
	let conn = server.clone();
	let reject = async {
		let request = crate::quic::web::Request::accept(server).await.unwrap();
		// The response cannot leave, so the rejection waits out its grace period.
		gate.blocked.store(true, Ordering::SeqCst);
		let mut reject = Box::pin(request.reject(http::StatusCode::SERVICE_UNAVAILABLE));
		assert!(futures_util::poll!(&mut reject).is_pending());
		drop(reject);
		let reason = conn.close_reason();
		assert!(
			matches!(
				reason,
				Some(crate::quic::driver::connection::Error::LocallyClosed { .. })
			),
			"cancelling the rejection left it open: {reason:?}"
		);
		gate.blocked.store(false, Ordering::SeqCst);
		for waker in std::mem::take(&mut *gate.wakers.lock().unwrap()) {
			waker.wake();
		}
	};
	// The close discards the unsent response, so the client's handshake just ends.
	let (client, ()) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		reject,
	);
	assert!(client.is_err());
}

/// Both a WebTransport session over `client`/`server`, or both raw QUIC.
async fn sessions(
	framed: bool,
	client: crate::quic::driver::connection::Connection,
	server: crate::quic::driver::connection::Connection,
) -> (Session, Session) {
	if !framed {
		return (Session::raw(client), Session::raw(server));
	}
	let (client, server) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
	);
	(client.unwrap(), server.unwrap())
}

/// Reproduce the interval in run_recv after publishing the peer's reason but before closing QUIC.
#[tokio::test]
async fn session_is_closed_when_a_reset_reports_the_peer_close() {
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	let mut send = server.connection().open_uni(Default::default()).await.unwrap();
	send.write_all(server.web().unwrap().header_uni.clone()).await.unwrap();
	let mut recv = client.accept_uni().await.unwrap();
	send.reset(crate::quic::driver::VarInt::from_u64(super::super::error::WT_SESSION_GONE).unwrap());

	assert!(
		client
			.handles
			.close
			.set(Recorded::Peer(Error::Closed(21, "version".into())))
	);
	assert!(matches!(
		recv.closed().await,
		Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"
	));
	assert!(matches!(
		client.poll_closed(&Waiter::noop()),
		Poll::Ready(Error::Closed(21, reason)) if reason == "version"
	));
}

/// Both ends advertise RESET_STREAM_AT, so a raw QUIC reset keeps its prefix for the peer's
/// reader, which lets a lite-07 publisher account for a reset group by its header alone.
/// WebTransport never claims it, since a browser's API may drop that prefix anyway.
#[tokio::test]
async fn only_raw_quic_resets_are_reliable() {
	use moq_net::transport::poll::Session as _;

	for framed in [false, true] {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(framed, client, server).await;
		assert_eq!(client.reliable_reset(), !framed, "framed: {framed}");
		assert_eq!(server.reliable_reset(), !framed, "framed: {framed}");
	}
}

/// A socket that stays stalled cannot hold a close open: the connection closes at the
/// deadline and the close task lets go of the HTTP/3 streams. The peer then sees a plain
/// connection close instead of the capsule.
#[tokio::test]
async fn close_ends_at_the_deadline_on_a_stalled_socket() {
	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	let (client_conn, server_conn, _endpoints, gate) = gated_pair().await;
	let (_client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let server = server.unwrap();
	let conn = server.connection().clone();
	let Mode::Web(web) = &server.handles.mode else {
		panic!("an HTTP/3 session");
	};
	let settings = Arc::downgrade(web);
	gate.blocked.store(true, Ordering::SeqCst);
	server.close(2, "unauthorized");
	drop(server);
	gate.attempted.notified().await;
	kio::clock::timeout(Duration::from_secs(10), conn.closed())
		.await
		.expect("the close outlived its deadline");
	tokio::task::yield_now().await;
	assert_eq!(
		settings.strong_count(),
		0,
		"close task retained the HTTP/3 streams past the deadline"
	);
}

/// A peer that stops granting flow-control credit cannot hold a close open: the capsule write
/// gives up at the deadline and the connection closes. The credit withheld is the CONNECT
/// stream's, since a kuic peer evicts unread streams to free a stuck connection window.
#[tokio::test]
async fn close_ends_when_the_peer_withholds_credit() {
	use futures_util::FutureExt;

	let mut client_transport = crate::quic::driver::transport::Config::default();
	client_transport.limits.stream_receive_window = std::num::NonZeroU64::new(1024);
	let (client, server_conn, _endpoints, _gate) =
		gated_pair_with_transport(Default::default(), client_transport).await;
	// A raw peer that completes the handshake and then reads nothing, not even the CONNECT
	// stream, so the server's writes spend that stream's window for good.
	let (connected, server) = tokio::join!(
		async {
			let settings = Settings::connect(&client).await.unwrap();
			let connected = Connected::open(&client, url::Url::parse("https://localhost/").unwrap())
				.await
				.unwrap();
			(settings, connected)
		},
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let server = server.unwrap();
	let conn = server.connection().clone();
	{
		let web = server.web().unwrap();
		let mut connect = web.connect_send.lock().unwrap();
		let connect = connect.as_mut().unwrap();
		// Filler the peer never reads, until the window is spent.
		let mut rest = Bytes::from(vec![0x21; 4 * 1024]);
		while rest.has_remaining()
			&& let Some(Ok(_)) = connect.write(&mut rest).now_or_never()
		{}
		assert!(rest.has_remaining(), "the window never ran out");
	}

	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	let start = kio::clock::now();
	server.close(2, "unauthorized");
	drop(server);
	kio::clock::timeout(Duration::from_secs(10), conn.closed())
		.await
		.expect("the close outlived its deadline");
	// The write gave up at the deadline rather than failing outright.
	assert!(start.elapsed() >= Duration::from_millis(100), "{:?}", start.elapsed());
	drop(connected);
}

/// A CONNECT stream cut off by the connection's close is ordinary teardown, not a warning.
#[tokio::test]
#[tracing_test::traced_test]
async fn capsule_read_ends_quietly_with_connection() {
	use moq_net::transport::Error as _;

	let (client, server, _endpoints) = pair().await;

	// A zero-length reserved frame, so the server sees the stream without a capsule.
	let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(&[0x21, 0x00][..]).await.unwrap();
	let (_send, recv) = server.accept_bi().await.unwrap();

	let code = web_transport_proto::error_to_http3(42).try_into().unwrap();
	client.close(code, "done");
	let close = Arc::new(CloseReason::new(false));
	Session::run_recv(server, recv, close.clone()).await;
	assert_eq!(close.get().unwrap().session_error(), Some((42, "done".into())));
	assert!(!logs_contain("failed to read capsule"), "an ordinary close warned");
}

/// Run the server's CONNECT reader over a stream the client writes `prefix` to and then ends
/// with `end`, returning the recorded close and the HTTP/3 code the client's connection got.
async fn connect_stream_end(prefix: &[u8], end: impl FnOnce(crate::quic::driver::send::Stream)) -> (Error, u64) {
	let (client, server, _endpoints) = pair().await;
	let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
	send.write_all(prefix).await.unwrap();
	let (_send, recv) = server.accept_bi().await.unwrap();
	end(send);

	let close = Arc::new(CloseReason::new(false));
	Session::run_recv(server, recv, close.clone()).await;
	let crate::quic::driver::connection::Error::ApplicationClosed(closed) = client.closed().await else {
		panic!("the server closed without an application code");
	};
	(close.get().unwrap(), closed.error_code.into_inner())
}

/// A CONNECT stream that ends mid-capsule is malformed: H3_MESSAGE_ERROR, not a clean close.
#[tokio::test]
#[tracing_test::traced_test]
async fn capsule_read_truncated_is_a_message_error() {
	// A DATA frame that promises 5 bytes and carries 1.
	let (err, code) = connect_stream_end(&[0x00, 0x05, 0x01], |send| drop(send.finish())).await;
	assert!(matches!(err, Error::Http3 { code: 0x010e, .. }), "{err:?}");
	assert_eq!(code, 0x010e);
	assert!(
		logs_contain("failed to read capsule"),
		"a truncated capsule was not reported"
	);
}

/// A complete capsule settles the session as soon as it arrives, with the CONNECT stream still
/// open: a close capsule needs its 4-byte code, and one without it is an H3_MESSAGE_ERROR.
#[tokio::test]
async fn complete_capsule_settles_an_open_connect_stream() {
	// Real sockets, so the host clock: a watchdog the close beats never fires.
	kio::clock::host_time();
	for length in 0..=4 {
		// One DATA frame carrying a CloseWebTransportSession capsule with `length` payload bytes.
		let mut wire = vec![0x00, 3 + length, 0x68, 0x43, length];
		wire.extend_from_slice(&[0, 0, 0, 7][..length.into()]);

		let mut open = None;
		let (err, code) = kio::clock::timeout(
			Duration::from_secs(10),
			connect_stream_end(&wire, |send| open = Some(send)),
		)
		.await
		.unwrap_or_else(|_| panic!("length {length}: timed out"));

		if length < 4 {
			assert!(matches!(err, Error::Http3 { code: 0x010e, .. }), "{length}: {err:?}");
			assert_eq!(code, 0x010e);
		} else {
			assert!(
				matches!(err, Error::Closed(7, ref reason) if reason.is_empty()),
				"{err:?}"
			);
			assert_eq!(code, web_transport_proto::error_to_http3(7));
		}
	}
}

/// Streams released after a close are reset and stopped with WT_SESSION_GONE, so the peer
/// reads the close's code and reason from them, whether the reset or the capsule lands first.
#[tokio::test]
async fn streams_after_close_carry_the_close_reason() {
	let (client_conn, server_conn, _endpoints) = pair().await;
	let (client, server) = tokio::join!(
		Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
		async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
	);
	let (client, server) = (client.unwrap(), server.unwrap());

	let mut send = server.open_uni(Default::default()).await.unwrap();
	send.write_all(&b"setup"[..]).await.unwrap();
	let mut client_send = client.open_uni(Default::default()).await.unwrap();
	client_send.write_all(&b"setup"[..]).await.unwrap();
	let mut recv = client.accept_uni().await.unwrap();
	let mut server_recv = server.accept_uni().await.unwrap();
	server_recv.read_chunk(usize::MAX).await.unwrap();

	server.close(21, "version");
	drop((send, server_recv));

	let read = async {
		let read = loop {
			match recv.read_chunk(usize::MAX).await {
				Ok(Some(_)) => {}
				res => break res,
			}
		};
		let write = loop {
			if let Err(err) = client_send.write(&mut &b"more"[..]).await {
				break err;
			}
		};
		(read, write)
	};
	let (read, write) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
	assert!(
		matches!(&read, Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"),
		"{read:?}"
	);
	assert!(
		matches!(&write, crate::quic::web::send::Error::Session(Error::Closed(21, reason)) if reason == "version"),
		"{write:?}"
	);
}

/// The server completes CONNECT but never reads or answers another stream. In
/// particular, a reset of the client's control stream cannot provoke a close.
#[tokio::test]
async fn dropping_session_closes_without_idle_timeout() {
	kio::clock::host_time();
	let mut transport = crate::quic::driver::transport::Config::default();
	transport.idle_timeout = None;
	let (client, server, [endpoint, _server_endpoint], gate) =
		gated_pair_with_transport(transport.clone(), transport).await;
	let (client, _peer) = tokio::join!(
		Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
		async {
			let settings = Settings::connect(&server).await.unwrap();
			let request = crate::quic::web::Connecting::accept(&server).await.unwrap();
			(settings, request.respond(http::StatusCode::OK).await.unwrap())
		},
	);
	gate.blocked.store(true, Ordering::SeqCst);
	let client = client.unwrap();
	let reader = Arc::downgrade(&client.handles.close);
	let conn = client.connection().clone();
	let last = client.clone();
	drop(client);
	assert!(conn.close_reason().is_none());
	drop(last);
	// No task has had a chance to run since drop, even the CONNECT reader.
	assert!(conn.close_reason().is_some(), "last drop left QUIC open");
	drop(conn);
	let connection::Error::ApplicationClosed(closed) = server.closed().await else {
		panic!("the peer did not receive the QUIC close");
	};
	assert_eq!(closed.error_code.into_inner(), 0);
	assert_eq!(closed.reason, "dropped");
	endpoint.wait_idle().await;
	assert!(reader.upgrade().is_none(), "CONNECT reader still running");
}

/// A driver's panic must not cause a second panic when its session is dropped.
#[tokio::test]
async fn dropping_session_tolerates_poisoned_connection() {
	kio::clock::host_time();
	let (client, server, _endpoints) = pair().await;
	let (client, _server) = sessions(true, client, server).await;
	let conn = client.connection().inner();
	let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _guard = conn.state.lock();
		panic!("injected driver failure");
	}));
	assert!(panic.is_err());
	drop(client);
}

/// Each end has only one stream left. Both must keep their HTTP/3 session alive.
#[tokio::test]
async fn streams_outlive_their_sessions() {
	kio::clock::host_time();
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	let client_conn = client.connection().clone();
	let server_conn = server.connection().clone();
	let mut send = client.open_uni(Default::default()).await.unwrap();
	let mut recv = server.accept_uni().await.unwrap();
	drop((client, server));

	send.write_all(&b"alive"[..]).await.unwrap();
	let mut data = [0; 5];
	recv.read_exact(&mut data).await.unwrap();
	assert_eq!(&data, b"alive");
	assert!(client_conn.close_reason().is_none());
	assert!(server_conn.close_reason().is_none());
	drop(recv);
	assert!(server_conn.close_reason().is_some());
	drop(send);
	assert!(client_conn.close_reason().is_some());
}

/// The graceful close task keeps the HTTP/3 streams alive until the capsule arrives.
#[tokio::test]
async fn close_capsule_survives_immediate_drop() {
	kio::clock::host_time();
	let (client, server, _endpoints) = pair().await;
	let (client, server) = sessions(true, client, server).await;
	server.close(42, "done");
	drop(server);
	let reason = client.closed().await;
	assert!(
		matches!(reason, Error::Closed(42, ref text) if text == "done"),
		"{reason:?}"
	);
}
