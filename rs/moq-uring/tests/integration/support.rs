//! Shared test certificates.

#![expect(dead_code, reason = "shared by several test binaries, each using only part of it")]

/// A self-signed certificate on disk for `localhost` and `127.0.0.1`.
pub struct Certs {
	pub dir: tempfile::TempDir,
	pub cert: std::path::PathBuf,
	pub key: std::path::PathBuf,
}

pub fn certs() -> anyhow::Result<Certs> {
	let signed = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()])?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()?;
	let dir = tempfile::tempdir()?;
	let cert = dir.path().join("cert.pem");
	let key = dir.path().join("key.pem");
	std::fs::write(&cert, signed.cert.pem())?;
	std::fs::write(
		&key,
		pem::encode(&pem::Pem::new("PRIVATE KEY", signed.signing_key.serialized_der())),
	)?;
	Ok(Certs { dir, cert, key })
}

impl Certs {
	/// A server TLS policy presenting this certificate and speaking `alpn`.
	pub fn server(&self, alpn: &[&str]) -> std::sync::Arc<rustls::ServerConfig> {
		let mut tls = moq_tokio::tls::Listen::default();
		tls.cert = vec![self.cert.clone()];
		tls.key = vec![self.key.clone()];
		tls.server_config(alpn.iter().map(|proto| proto.as_bytes().to_vec()).collect())
			.expect("server tls")
	}
}

/// A client TLS policy offering `alpn` and trusting whatever certificate the server presents.
pub fn client_tls(alpn: &[&str]) -> std::sync::Arc<rustls::ClientConfig> {
	let mut tls = moq_tokio::tls::Connect::default();
	tls.trust = moq_tokio::tls::Trust::Insecure;
	let mut tls = tls.build().expect("client tls");
	tls.alpn_protocols = alpn.iter().map(|proto| proto.as_bytes().to_vec()).collect();
	std::sync::Arc::new(tls)
}

/// A socket of `handle`'s on a loopback port of its own.
#[cfg(feature = "quic")]
pub fn socket(handle: &moq_uring::Handle) -> moq_uring::udp::Socket {
	let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
	handle.udp(socket, Default::default()).expect("socket")
}

/// A server's settings for `alpn`, presenting a certificate of its own.
#[cfg(feature = "quic")]
pub fn server_config(alpn: &str) -> moq_uring::quic::server::Config {
	moq_uring::quic::server::Config::new(certs().expect("certificates").server(&[alpn]))
}

/// A client's settings for dialing `alpn`, trusting any certificate.
#[cfg(feature = "quic")]
pub fn dial_config(alpn: &str) -> moq_uring::quic::client::Config {
	moq_uring::quic::client::Config::new(client_tls(&[alpn]))
}

/// An endpoint accepting `server`'s connections on a [`socket`].
#[cfg(feature = "quic")]
pub fn listen(handle: &moq_uring::Handle, server: moq_uring::quic::server::Config) -> moq_uring::quic::Endpoint {
	let config = moq_uring::quic::endpoint::Config::default().with_server(server);
	moq_uring::quic::Endpoint::new(config, socket(handle)).expect("server endpoint")
}

/// An endpoint that only dials, on a [`socket`].
#[cfg(feature = "quic")]
pub fn dialer(handle: &moq_uring::Handle) -> moq_uring::quic::Endpoint {
	moq_uring::quic::Endpoint::new(Default::default(), socket(handle)).expect("dial-only endpoint")
}

/// Open a WebTransport session to `request` from tokio, through the driver's
/// own `connect`, trusting whatever certificate the server presents.
pub async fn web_connect(
	request: moq_tokio::quic::web::ConnectRequest,
	transport: moq_tokio::quic::driver::transport::Config,
) -> Result<moq_tokio::quic::web::Session, moq_tokio::quic::web::Error> {
	use moq_tokio::quic::{driver, web};

	let host = request.url.host_str().expect("url host").to_string();
	let port = request.url.port().unwrap_or(443);
	let addr = tokio::net::lookup_host((host.as_str(), port))
		.await
		.expect("resolve")
		.next()
		.expect("an address");

	let mut tls = moq_tokio::tls::Connect::default();
	tls.trust = moq_tokio::tls::Trust::Insecure;
	let mut crypto = tls.build().expect("tls");
	crypto.alpn_protocols = vec![web::ALPN.as_bytes().to_vec()];
	let mut config = driver::client::Config::new(std::sync::Arc::new(crypto));
	config.transport = transport;

	let socket = std::net::UdpSocket::bind((addr.ip(), 0)).expect("bind");
	let endpoint = driver::endpoint::Endpoint::new(Default::default(), socket).expect("endpoint");
	let conn = endpoint.connect(&config, addr, &host).expect("dial").await?;
	web::Session::connect(conn, request).await
}

/// A default worker, or `None` after a note when the kernel lacks io_uring and
/// `CI_STRICT` is unset, so `name`'s test skips loudly.
///
/// The worker runs on the host clock over real sockets, so the test opts into host time.
pub fn worker(name: &str) -> Option<moq_uring::Worker> {
	kio::clock::host_time();
	match moq_uring::Worker::new(moq_uring::Config::default()) {
		Ok(worker) => Some(worker),
		Err(moq_uring::Error::Unsupported(reason)) if std::env::var_os("CI_STRICT").is_none() => {
			eprintln!("skipping io_uring {name} test: {reason}");
			None
		}
		Err(err) => panic!("worker setup failed: {err}"),
	}
}

/// Await `future` on `handle`'s timer, panicking if `what` takes over ten seconds.
pub async fn within<T>(handle: &moq_uring::Handle, what: &str, future: impl Future<Output = T>) -> T {
	let mut deadline = moq_uring::Timer::after(handle, std::time::Duration::from_secs(10));
	let mut future = std::pin::pin!(future);
	kio::wait(|waiter| {
		let mut cx = waiter.context();
		if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
			return std::task::Poll::Ready(Some(value));
		}
		deadline.poll(waiter).map(|()| None)
	})
	.await
	.unwrap_or_else(|| panic!("timed out waiting for {what}"))
}

/// The ALPN [`EchoGroup`] serves.
pub const ECHO: &str = "moq-uring-echo";

/// A steered group of workers on one port, each on its own thread, echoing every bidirectional
/// stream a client opens. Dropping it stops them.
pub struct EchoGroup {
	pub addr: std::net::SocketAddr,
	/// Each worker's counters, in shard order.
	pub metrics: Vec<moq_uring::metrics::Metrics>,
	stops: Vec<tokio::sync::oneshot::Sender<()>>,
	threads: Vec<std::thread::JoinHandle<()>>,
	/// Holds the port, so it outlives the workers.
	_group: kuic_sock::shard::Bound,
}

impl EchoGroup {
	/// Serve `bind` from `workers` threads, splitting the port through `demux` if given.
	pub fn new(bind: &str, workers: u16, demux: Option<&moq_uring::quic::demux::Demux>) -> Self {
		let certs = certs().expect("certificates");
		let mut group = kuic_sock::shard::bind(
			bind.parse().expect("addr"),
			std::num::NonZeroU16::new(workers).expect("a worker"),
		)
		.expect("group");
		let (ready, started) = std::sync::mpsc::channel();
		let (mut metrics, mut stops, mut threads) = (Vec::new(), Vec::new(), Vec::new());
		while let Some(member) = group.member().expect("clone retained socket") {
			let socket = moq_uring::udp::Bound::from(member);
			// Before the thread, as a server does to hand out its feeds first.
			let port = demux.map(|demux| moq_uring::quic::demux::Port::new(demux, &socket).expect("port"));
			let counters = moq_uring::metrics::Metrics::default();
			metrics.push(counters.clone());
			let (stop, stopped) = tokio::sync::oneshot::channel();
			stops.push(stop);
			let (tls, ready) = (certs.server(&[ECHO]), ready.clone());
			threads.push(std::thread::spawn(move || {
				kio::clock::host_time();
				let mut config = moq_uring::Config::default();
				config.metrics = counters;
				let mut worker = moq_uring::Worker::new(config).expect("worker");
				let handle = worker.handle();
				let socket = handle.udp(socket, Default::default()).expect("socket");
				let mut config =
					moq_uring::quic::endpoint::Config::default().with_server(moq_uring::quic::server::Config::new(tls));
				config.demux = port;
				let endpoint = moq_uring::quic::Endpoint::new(config, socket).expect("endpoint");
				handle.spawn(echo(handle.clone(), endpoint));
				ready.send(()).expect("test alive");
				// So that a worker failing to start disconnects the channel rather than hanging `new`.
				drop(ready);
				let _ = worker.block_on(stopped).expect("worker loop");
			}));
		}
		drop(ready);
		for _ in 0..workers {
			started.recv().expect("a worker thread failed to start");
		}
		Self {
			addr: group.addr(),
			metrics,
			stops,
			threads,
			_group: group,
		}
	}
}

impl Drop for EchoGroup {
	fn drop(&mut self) {
		for stop in self.stops.drain(..) {
			let _ = stop.send(());
		}
		for thread in self.threads.drain(..) {
			// A worker's panic is the failure to report, unless one is already unwinding.
			if thread.join().is_err() && !std::thread::panicking() {
				panic!("an echo worker panicked");
			}
		}
	}
}

/// Echo every bidirectional stream of every connection `endpoint` accepts.
pub async fn echo(handle: moq_uring::Handle, endpoint: moq_uring::quic::Endpoint) {
	while let Ok(conn) = endpoint.accept().await {
		let streams = handle.clone();
		handle.spawn(async move {
			while let Ok((mut send, mut recv)) = conn.accept_bi().await {
				streams.spawn(async move {
					let mut buf = Vec::with_capacity(64 * 1024);
					while let Ok(Some(_)) = recv.read(&mut buf).await {
						if send.write_all(&buf[..]).await.is_err() {
							return;
						}
						buf.clear();
					}
					drop(send.finish());
				});
			}
		});
	}
}

/// A tokio QUIC connection to an [`EchoGroup`].
pub async fn echo_client(addr: std::net::SocketAddr) -> moq_tokio::quic::driver::connection::Connection {
	use moq_tokio::quic::driver;

	let bind: std::net::SocketAddr = match addr.is_ipv4() {
		true => ([127, 0, 0, 1], 0).into(),
		false => (std::net::Ipv6Addr::LOCALHOST, 0).into(),
	};
	let socket = std::net::UdpSocket::bind(bind).expect("bind");
	let endpoint = driver::endpoint::Endpoint::new(Default::default(), socket).expect("endpoint");
	let config = driver::client::Config::new(client_tls(&[ECHO]));
	endpoint
		.connect(&config, addr, "localhost")
		.expect("dial")
		.await
		.expect("handshake")
}

/// Send `payload` on a new stream of `conn` and require it back whole.
pub async fn echoed(conn: &moq_tokio::quic::driver::connection::Connection, payload: &[u8]) {
	let (mut send, mut recv) = conn.open_bi(Default::default()).await.expect("open stream");
	let write = async {
		send.write_all(payload).await.expect("write");
		drop(send.finish());
	};
	let ((), echoed) = tokio::join!(write, recv.read_to_end(payload.len()));
	assert!(echoed.expect("read") == payload, "the echo differs");
}
