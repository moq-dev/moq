//! A client certificate chain is judged once per connection, at its handshake, and admits
//! until its first certificate ends, on every transport that carries one.
//!
//! One relay serves them all over real sockets, on a clock whose wall time only the test
//! steps, and an in-process decider reports each request that reaches it.

use std::path::Path;
use std::sync::Arc;

use moq_auth::{Grant, Prefixes, Request, Transport};
use moq_net::transport::poll::{SendStream as _, Session};
use moq_relay::{Config, Relay};
use moq_tokio::quic::{driver, web};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer};
use rind_rcgen::KeyPair;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// When the chain ends, 2096-10-02: past the host's clock, which TLS verifies against.
const END: u64 = 3_999_974_400;

const ALPN: &str = "moq-lite-06";

type Tls = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// The certificates below the root, leaf first.
const CERTIFICATES: [&str; 3] = ["leaf", "issuer", "scoped"];

#[tokio::test]
async fn a_leaf_ends_the_chain() {
	check("leaf").await;
}

#[tokio::test]
async fn an_issuer_ends_the_chain() {
	check("issuer").await;
}

#[tokio::test]
async fn a_scoped_ca_ends_the_chain() {
	check("scoped").await;
}

/// Write a root and the chain under it, in which only `ending` ends at [`END`]. Returns
/// the SHA-256 of each certificate, leaf first and the root last.
fn issue(dir: &Path, ending: &str) -> Vec<String> {
	let params = |name: &str| {
		let mut params = CertificateParams::new(Vec::new()).unwrap();
		params.serial_number = Some(1u64.into());
		params.distinguished_name.push(rcgen::DnType::CommonName, name);
		if name == ending {
			params.not_after = rcgen::date_time_ymd(2096, 10, 2);
		}
		match name {
			"leaf" => params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth],
			_ => params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained),
		}
		params
	};
	let key = || KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();

	let (root, root_key) = (params("root"), key());
	let mut certs = vec![root.self_signed(&root_key).unwrap()];
	let mut issuer = Issuer::new(root, root_key);
	for name in CERTIFICATES.iter().rev() {
		let (params, key) = (params(name), key());
		certs.insert(0, params.signed_by(&key, &issuer).unwrap());
		if *name == "leaf" {
			let pem = pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der()));
			std::fs::write(dir.join("client.key"), pem).unwrap();
		}
		issuer = Issuer::new(params, key);
	}
	let (root, chain) = certs.split_last().unwrap();
	std::fs::write(dir.join("root.pem"), root.pem()).unwrap();
	std::fs::write(
		dir.join("client.pem"),
		chain.iter().map(|cert| cert.pem()).collect::<String>(),
	)
	.unwrap();
	let pem: String = certs.iter().map(|cert| cert.pem()).collect();
	moq_tokio::tls::Certificates::from_pem(pem.as_bytes())
		.unwrap()
		.fingerprints()
}

/// A client TLS config presenting the chain and offering `alpn`.
fn client_config(dir: &Path, alpn: &str) -> Arc<rustls::ClientConfig> {
	let mut connect = moq_tokio::tls::Connect::default();
	connect.insecure = Some(true);
	connect.cert = Some(dir.join("client.pem"));
	connect.key = Some(dir.join("client.key"));
	let mut tls = connect.build().unwrap();
	tls.alpn_protocols = vec![alpn.into()];
	Arc::new(tls)
}

async fn https(dir: &Path, port: u16) -> BufReader<Tls> {
	let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
	let tls = tokio_rustls::TlsConnector::from(client_config(dir, "http/1.1"))
		.connect("localhost".try_into().unwrap(), tcp)
		.await
		.unwrap();
	BufReader::new(tls)
}

/// Send one request on a kept-alive connection, and return its status once its body is read.
async fn request(tls: &mut BufReader<Tls>, path: &str, headers: &str) -> u16 {
	let head = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
	tls.write_all(head.as_bytes()).await.unwrap();
	let mut status = String::new();
	tls.read_line(&mut status).await.unwrap();
	let mut length = 0;
	loop {
		let mut header = String::new();
		tls.read_line(&mut header).await.unwrap();
		if header == "\r\n" {
			break;
		}
		if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
			length = value.trim().parse().unwrap();
		}
	}
	tls.read_exact(&mut vec![0; length]).await.unwrap();
	status.split(' ').nth(1).unwrap().parse().unwrap()
}

/// Upgrade a kept-alive HTTPS connection to a WebSocket session.
async fn upgrade(mut tls: BufReader<Tls>) -> qmux::Session {
	let protocol = format!("qmux-01.{ALPN}");
	let headers = format!(
		"Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
		Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: {protocol}\r\n"
	);
	assert_eq!(request(&mut tls, "/room", &headers).await, 101);
	let (session, driver) = qmux::ws::Upgraded::new(tls, &protocol).connect().await.unwrap();
	tokio::spawn(driver);
	session
}

async fn quic(
	endpoint: &driver::endpoint::Endpoint,
	dir: &Path,
	port: u16,
	alpn: &str,
) -> driver::connection::Connection {
	endpoint
		.connect(
			&driver::client::Config::new(client_config(dir, alpn)),
			([127, 0, 0, 1], port).into(),
			"localhost",
		)
		.unwrap()
		.await
		.unwrap()
}

async fn webtransport(conn: driver::connection::Connection) -> web::Session {
	let url: url::Url = "https://localhost/room".parse().unwrap();
	web::Session::connect(conn, web::ConnectRequest::new(url).with_protocol(ALPN))
		.await
		.unwrap()
}

/// Send an empty moq-lite SETUP, which is what asks for admission.
async fn setup(session: &impl Session) {
	let mut send = session.open_uni(Default::default()).await.unwrap();
	let mut setup = &[0x01, 0x01, 0x00][..];
	while !setup.is_empty() {
		let sent = send.write(setup).await.unwrap();
		setup = &setup[sent..];
	}
	send.finish().unwrap();
}

/// Requests reaching the decider, and what each must report.
struct Decider {
	requests: UnboundedReceiver<Request>,
	chain: Vec<String>,
}

impl Decider {
	async fn admits(&mut self, transport: Transport) {
		let request = self.requests.recv().await.unwrap();
		assert_eq!(request.transport, transport);
		let tls = request.tls.expect("the certificate is reported");
		assert_eq!(tls.chain, self.chain, "{transport}");
		assert_eq!(tls.expires, Some(kio::clock::Wall::from_unix_secs(END)), "{transport}");
	}

	/// The transport `session` asked to be admitted on, or `None` once the relay closed it
	/// without asking.
	async fn asked(&mut self, session: &impl Session) -> Option<Transport> {
		setup(session).await;
		tokio::select! {
			biased;
			request = self.requests.recv() => Some(request.unwrap().transport),
			_ = session.closed() => None,
		}
	}
}

/// Move `clock` along with the host's, since QUIC over real UDP needs its timers.
#[expect(
	clippy::disallowed_methods,
	reason = "the host's own time paces the installed manual clock"
)]
fn run(clock: kio::clock::Installed) {
	const TICK: std::time::Duration = std::time::Duration::from_millis(1);
	tokio::spawn(async move {
		loop {
			tokio::time::sleep(TICK).await;
			clock.advance(TICK).unwrap();
		}
	});
}

/// Every transport admits a chain in which `ending` ends first, and refuses it from then on,
/// on connections whose handshake accepted it.
async fn check(ending: &str) {
	let clock = crate::manual();
	run(clock.clone());
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let chain = issue(dir.path(), ending);
	let (cert, key) = crate::certificate(dir.path());

	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tcp.tls = Some(true);
	config.listen.tls.cert = vec![cert];
	config.listen.tls.key = vec![key];
	config.web.https.cert = config.listen.tls.cert.clone();
	config.web.https.key = config.listen.tls.key.clone();
	config.listen.tls.root = vec![dir.path().join("root.pem")];
	config.web.https.listen = Some("127.0.0.1:0".parse().unwrap());
	config.web.https.root = config.listen.tls.root.clone();
	config.web.ws = true;
	// Dedicated workers would read the host's clock, not this runtime's.
	config.runtime.workers = moq_relay::runtime::Workers::Shared;
	let mut relay = Relay::load(config).await.unwrap().with_signals(false);
	let quic_port = relay.quic_addr().unwrap().port();
	let tls_port = relay.tcp_addr().unwrap().port();
	let https_port = relay.web_addrs().https.unwrap().port();

	let (tx, requests) = unbounded_channel();
	let mut admissions = relay.admissions().unwrap();
	tokio::spawn(async move {
		while let Some(admission) = admissions.next().await {
			let _ = tx.send(admission.request.clone());
			// No end of its own, so only the relay can hold the session to the chain's.
			let grant = Grant::new(Prefixes::all(), Prefixes::all());
			admission.grant(moq_auth::lease::Consumer::fixed(grant));
		}
	});
	let mut decider = Decider { requests, chain };
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();

	let dir = dir.path();
	let endpoint =
		driver::endpoint::Endpoint::new(Default::default(), std::net::UdpSocket::bind("127.0.0.1:0").unwrap()).unwrap();
	let tls = async || {
		let (session, driver) = qmux::tls::Client::new(client_config(dir, ALPN))
			.with_protocol(ALPN, &[qmux::Version::QMux01])
			.connect(("127.0.0.1", tls_port), "localhost")
			.await
			.unwrap();
		tokio::spawn(driver);
		session
	};

	// Two connections each: one admitted before the chain ends, one after.
	let mut http = https(dir, https_port).await;
	assert_eq!(request(&mut http, "/announced/room", "").await, 200);
	decider.admits(Transport::Http).await;

	let ws = upgrade(https(dir, https_port).await).await;
	setup(&ws).await;
	decider.admits(Transport::WebSocket).await;
	let late_ws = https(dir, https_port).await;

	let raw = web::Session::raw(quic(&endpoint, dir, quic_port, ALPN).await);
	setup(&raw).await;
	decider.admits(Transport::Quic).await;
	let late_raw = web::Session::raw(quic(&endpoint, dir, quic_port, ALPN).await);

	let wt = webtransport(quic(&endpoint, dir, quic_port, "h3").await).await;
	setup(&wt).await;
	decider.admits(Transport::WebTransport).await;
	let late_wt = quic(&endpoint, dir, quic_port, "h3").await;

	let stream = tls().await;
	setup(&stream).await;
	decider.admits(Transport::Tls).await;
	let late_stream = tls().await;

	clock.step_wall(kio::clock::Wall::from_unix_secs(END));

	let status = request(&mut http, "/announced/room", "").await;
	let mut asked = vec![decider.requests.try_recv().ok().map(|request| request.transport)];
	asked.push(decider.asked(&upgrade(late_ws).await).await);
	asked.push(decider.asked(&late_raw).await);
	asked.push(decider.asked(&webtransport(late_wt).await).await);
	asked.push(decider.asked(&late_stream).await);
	assert_eq!(
		(status, asked),
		(401, vec![None; 5]),
		"admitted past the end of the chain"
	);

	assert!(!running.is_finished(), "the relay stopped while serving");
	running.abort();
}
