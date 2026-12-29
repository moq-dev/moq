use super::{Config, Dialed, Link};
use crate::{Client, Listener, Transport, server};
use bytes::Bytes;
use kixel_net::{
	Path,
	auth::Grant,
	link::{self, Attach, CloseCode, Refusal, Service},
	stream::{self, Acceptor, Claim, Dial, Limits, Metadata, Port, RecvStream, Role, SendStream, Switch},
	transport::poll::{RecvStream as _, SendStream as _, Session as _},
};
use std::{num::NonZeroU64, sync::Arc, time::Duration};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Fail rather than hang.
async fn within<T>(future: impl Future<Output = T>) -> T {
	kio::clock::timeout(TIMEOUT, future).await.expect("timed out")
}

/// A server on every transport, and where to reach each.
struct Everywhere {
	listener: Listener,
	urls: Vec<(Transport, Url)>,
	#[cfg(unix)]
	_dir: tempfile::TempDir,
}

/// Serve every transport, taking links as `link` says.
async fn everywhere(link: Option<Config>) -> Everywhere {
	let mut listen = crate::listen::Config {
		bind: Some("[::]:0".parse().unwrap()),
		tls: crate::tls::generated(),
		..Default::default()
	};
	let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	listen.tcp.bind = Some(plain.local_addr().unwrap());
	listen.tcp.tls = Some(false);
	#[cfg(unix)]
	let dir = tempfile::tempdir_in("/tmp").unwrap();
	#[cfg(unix)]
	let socket = dir.path().join("link.sock");
	#[cfg(unix)]
	{
		listen.unix.bind = Some(socket.clone());
	}
	let websocket = crate::websocket::Listener::bind("127.0.0.1:0".parse().unwrap())
		.await
		.unwrap();
	let http = websocket.local_addr().unwrap().port();
	let mut config = server::Config {
		listen,
		link,
		websocket: Some(websocket),
		..Default::default()
	};
	let tcp = plain.local_addr().unwrap().port();
	config.streams.tcp = Some(plain);
	let listener = config.init().unwrap().listen().await.unwrap();
	let quic = listener.local_addr().unwrap().port();

	let urls = [
		(Transport::Quic, format!("moqt://localhost:{quic}/room?key=1")),
		(Transport::WebTransport, format!("https://localhost:{quic}/room?key=1")),
		(Transport::Tcp, format!("tcp://127.0.0.1:{tcp}/room?key=1")),
		(Transport::WebSocket, format!("ws://127.0.0.1:{http}/room?key=1")),
		#[cfg(unix)]
		(
			Transport::Unix,
			format!("unix://{}?path=%2Froom%3Fkey%3D1", socket.display()),
		),
	];
	Everywhere {
		listener,
		urls: urls.map(|(transport, url)| (transport, url.parse().unwrap())).into(),
		#[cfg(unix)]
		_dir: dir,
	}
}

/// A server on `tls://` alone, which no other plain TCP listener can share.
async fn over_tls(link: Option<Config>) -> (Listener, Url) {
	let mut listen = crate::listen::Config {
		tls: crate::tls::generated(),
		..Default::default()
	};
	listen.tcp.bind = Some("[::]:0".parse().unwrap());
	listen.tcp.tls = Some(true);
	let config = server::Config {
		listen,
		link,
		..Default::default()
	};
	let listener = config.init().unwrap().listen().await.unwrap();
	let port = listener.tcp_local_addr().unwrap().port();
	let url = format!("tls://localhost:{port}/room?key=1").parse().unwrap();
	(listener, url)
}

/// Never retries, and trusts any server.
fn client() -> Client {
	let mut config = crate::connect::Config::default();
	config.tls.insecure = Some(true);
	config.init(Default::default()).unwrap().with_reconnect(false)
}

type Peers = tokio::sync::mpsc::UnboundedReceiver<server::Peer>;

/// Accept on `listener` for as long as the test runs, as only that completes a dial.
fn serve(mut listener: Listener) -> Peers {
	let (peers, accepted) = tokio::sync::mpsc::unbounded_channel();
	crate::runtime::spawn(async move {
		while let Ok(peer) = listener.accept_peer().await {
			let _ = peers.send(peer);
		}
	});
	accepted
}

async fn accept_link(peers: &mut Peers) -> super::Request {
	match within(peers.recv()).await.unwrap() {
		server::Peer::Link(request) => request,
		server::Peer::Moq(_) => panic!("a MoQ session"),
	}
}

/// One end of a link carrying tunnels.
struct End {
	link: Link,
	switch: Switch,
	port: Port,
}

impl End {
	fn new(role: Role, limits: Limits, start: impl FnOnce(link::Config) -> crate::Result<Link>) -> Self {
		let (switch, timers) = Switch::new(None, kio::clock::now());
		crate::runtime::spawn(timers.run());
		let config = link::Config::new()
			.with_grant(Grant::tunnel())
			.with_service(Service::Stream, Attach::new(switch.node().clone()));
		let link = start(config).unwrap();
		let service = link.service(Service::Stream).unwrap();
		let config = stream::Config::new(role).with_limits(limits);
		let (port, driver) = switch.attach(&service, config, kio::clock::now()).unwrap();
		crate::runtime::spawn(driver.run());
		Self { link, switch, port }
	}

	fn client(dialed: Dialed, limits: Limits) -> Self {
		Self::new(Role::Client, limits, |config| dialed.start(config))
	}

	fn server(request: super::Request, limits: Limits) -> Self {
		let role = Role::Relay(Arc::new(|_| Some(Metadata::default())));
		Self::new(role, limits, |config| request.ok(config))
	}

	fn accept(&self, prefix: &str) -> Acceptor {
		self.switch.accept(Claim::new(Path::new(prefix).unwrap())).unwrap()
	}
}

fn dial(path: &str) -> Dial {
	Dial::new(Path::new(path).unwrap()).with_protocol("test")
}

async fn write(send: &mut SendStream, mut bytes: Bytes) {
	while !bytes.is_empty() {
		send.write_buf(&mut bytes).await.unwrap();
	}
}

async fn read_all(recv: &mut RecvStream) -> Vec<u8> {
	let mut bytes = Vec::new();
	while let Some(chunk) = recv.read_chunk(usize::MAX).await.unwrap() {
		bytes.extend_from_slice(&chunk);
	}
	bytes
}

/// Carry `text` over a tunnel from `near` to what `accepts` on the far end, and back.
async fn echo(near: &End, accepts: &Acceptor, text: &'static str) {
	let dialed = near.port.dial(dial("svc/echo")).unwrap();
	let there = async {
		let (mut send, mut recv) = accepts.accept().await.accept();
		let heard = read_all(&mut recv).await;
		write(&mut send, heard.into()).await;
		send.finish().unwrap();
	};
	let here = async {
		let stream::Dialed {
			mut send, mut answer, ..
		} = dialed;
		write(&mut send, Bytes::from_static(text.as_bytes())).await;
		send.finish().unwrap();
		let mut recv = answer.accepted().await.unwrap();
		assert_eq!(read_all(&mut recv).await, text.as_bytes());
	};
	tokio::join!(there, here);
}

/// What a credential is tied to is the same at both ends of every transport, and a tunnel crosses
/// each.
async fn check(peers: &mut Peers, transport: Transport, url: Url) {
	let dialed = within(client().link(url, Config::default())).await;
	let dialed = dialed.unwrap_or_else(|err| panic!("{transport}: {err}"));
	assert_eq!(dialed.transport(), transport);
	assert_eq!(dialed.path(), "/room", "{transport}");
	let said = (
		dialed.authority().map(str::to_owned),
		dialed.path(),
		dialed.certificate().cloned(),
	);

	let near = End::client(dialed, Limits::default());
	let request = accept_link(peers).await;
	assert_eq!(request.transport(), transport);
	assert_eq!(request.query(), Some("key=1"), "{transport}");
	assert!(request.peer().services.contains(&Service::Stream));
	let heard = (
		request.authority().map(str::to_owned),
		request.path().to_owned(),
		request.certificate().cloned(),
	);
	assert_eq!(said, heard, "{transport}");
	let host = match transport {
		Transport::Quic | Transport::WebTransport | Transport::Tls => Some("localhost"),
		Transport::WebSocket => Some("127.0.0.1"),
		_ => None,
	};
	assert_eq!(heard.0.as_deref(), host, "{transport}");
	let certified = matches!(transport, Transport::Quic | Transport::WebTransport | Transport::Tls);
	assert_eq!(heard.2.is_some(), certified, "{transport}");

	let far = End::server(request, Limits::default());
	let accepts = far.accept("svc");
	within(echo(&near, &accepts, "hello")).await;

	near.link.close(CloseCode::NO_ERROR, "done");
	within(far.link.closed()).await;
}

#[tokio::test]
async fn a_link_runs_over_every_transport() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(Some(Config::default())).await;
	let mut peers = serve(server.listener);
	for (transport, url) in server.urls {
		check(&mut peers, transport, url).await;
	}
	let (listener, url) = over_tls(Some(Config::default())).await;
	check(&mut serve(listener), Transport::Tls, url).await;
}

/// Neither end settles for a protocol it was not asked for.
#[tokio::test]
async fn a_server_offers_no_links_by_default() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(None).await;
	let (tls, tls_url) = over_tls(None).await;
	let mut peers = [serve(server.listener), serve(tls)];
	let tls = (Transport::Tls, tls_url);
	for (transport, url) in server.urls.into_iter().chain([tls]) {
		let refused = within(client().link(url, Config::default())).await;
		assert!(refused.is_err(), "{transport}");
	}
	assert!(peers.iter_mut().all(|peers| peers.try_recv().is_err()));
}

/// `accept` hands out no link, and one it turned away does not end it.
#[tokio::test]
async fn accept_turns_links_away() {
	kio::clock::host_time(); // real sockets
	let mut server = everywhere(Some(Config::default())).await;
	for (transport, url) in server.urls {
		let accepts = async {
			let request = within(server.listener.accept()).await.unwrap();
			assert_eq!(request.transport(), transport);
		};
		let dials = async {
			let client = client();
			let dialed = within(client.link(url.clone(), Config::default())).await.unwrap();
			let end = End::client(dialed, Limits::default());
			within(end.link.closed()).await;
			client.connect(url)
		};
		let _connection = tokio::join!(accepts, dials);
	}
}

/// A client may be turned away once its credential is read, and hears why.
#[tokio::test]
async fn a_refusal_reaches_the_client() {
	kio::clock::host_time(); // real sockets
	let server = everywhere(Some(Config::default())).await;
	let mut peers = serve(server.listener);
	for (transport, url) in server.urls {
		let dialed = within(client().link(url, Config::default())).await.unwrap();
		let end = End::client(dialed, Limits::default());
		let request = accept_link(&mut peers).await;
		request.refuse(Refusal::new(CloseCode::UNAUTHORIZED, "who are you"));
		let closed = within(end.link.closed()).await;
		assert_eq!(closed.code(), CloseCode::UNAUTHORIZED, "{transport}: {closed}");
	}
}

/// A client that connects and never says who it is holds nothing past the deadline.
#[tokio::test]
async fn a_silent_client_is_let_go() {
	kio::clock::host_time(); // real sockets
	const DEADLINE: Duration = Duration::from_millis(500);
	let config = server::Config {
		listen: crate::listen::Config {
			bind: Some("[::]:0".parse().unwrap()),
			tls: crate::tls::generated(),
			timeout: Some(DEADLINE.into()),
			..Default::default()
		},
		link: Some(Config::default()),
		..Default::default()
	};
	let listener = config.init().unwrap().listen().await.unwrap();
	let url: Url = format!("moqt://localhost:{}", listener.local_addr().unwrap().port())
		.parse()
		.unwrap();
	let mut peers = serve(listener);
	let start = kio::clock::now();
	let silent = within(client().link(url.clone(), Config::default())).await.unwrap();
	within(silent.session.closed()).await;
	assert!(kio::clock::now() - start >= DEADLINE, "let go early");
	assert!(peers.try_recv().is_err());

	// One that asks and is never answered.
	let start = kio::clock::now();
	let dialed = within(client().link(url, Config::default())).await.unwrap();
	let _waiting = End::client(dialed, Limits::default());
	within(accept_link(&mut peers).await.expired()).await;
	assert!(kio::clock::now() - start >= DEADLINE, "expired early");
}

/// Tunnels that nobody reads leave the connection's receive window to the ones somebody does.
#[tokio::test]
async fn unread_tunnels_leave_room_for_the_rest() {
	let mut few = Limits::default();
	few.tunnels = 32;
	few.buffer = 1024;
	unread_tunnels(few, |limits, connection| {
		Config::default().with_initial_window(limits.initial_window(connection))
	})
	.await;
}

/// So they do where neither end says how much a stream may hold.
#[tokio::test]
async fn unread_tunnels_leave_room_by_default() {
	unread_tunnels(Limits::default(), |_, _| Config::default()).await;
}

async fn unread_tunnels(limits: Limits, config: fn(&Limits, NonZeroU64) -> Config) {
	kio::clock::host_time(); // real sockets
	const CONNECTION: u64 = 1 << 20;
	const UNREAD: usize = 256 << 10;
	let quic = crate::quic::Config {
		receive_window: Some(CONNECTION),
		stream_receive_window: Some(256 << 10),
		..Default::default()
	};
	let link = config(&limits, NonZeroU64::new(CONNECTION).unwrap());
	let mut listen = crate::listen::Config {
		bind: Some("[::]:0".parse().unwrap()),
		tls: crate::tls::generated(),
		..Default::default()
	};
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	listen.tcp.tls = Some(false);
	let config = server::Config {
		listen,
		quic,
		link: Some(link),
		..Default::default()
	};
	let listener = config.init().unwrap().listen().await.unwrap();
	let port = listener.local_addr().unwrap().port();
	let tcp = listener.tcp_local_addr().unwrap();
	let mut peers = serve(listener);
	for url in [
		format!("moqt://localhost:{port}"),
		format!("https://localhost:{port}"),
		format!("tcp://{tcp}"),
	] {
		let dialed = within(client().link(url.parse::<Url>().unwrap(), Config::default()))
			.await
			.unwrap();
		let near = End::client(dialed, limits);
		let far = End::server(accept_link(&mut peers).await, limits);
		let (unread, accepts) = (far.accept("unread"), far.accept("svc"));

		let mut held = Vec::new();
		// Plenty to hold all of the connection's window at the whole of a stream's each.
		for _ in 0..limits.tunnels.min(64) - 1 {
			let stream::Dialed {
				mut send, mut answer, ..
			} = near.port.dial(dial("unread/one")).unwrap();
			crate::runtime::spawn(async move {
				write(&mut send, vec![0; UNREAD].into()).await;
				send.finish().unwrap();
			});
			let accepted = within(unread.accept()).await.accept();
			held.push((accepted, within(answer.accepted()).await.unwrap()));
		}
		// Whatever the unread ones may send has arrived by the time this has crossed twice.
		for _ in 0..2 {
			within(echo(&near, &accepts, "still here")).await;
		}
		let long: &'static str = Box::leak("x".repeat(512 << 10).into_boxed_str());
		within(echo(&near, &accepts, long)).await;

		// None was cut to make that room.
		for ((_send, mut recv), _answer) in held {
			assert_eq!(within(read_all(&mut recv)).await.len(), UNREAD);
		}
	}
}

mod session;
