//! What the end-to-end tests share: a listener and a client on loopback, and one broadcast
//! between them.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::{announce, origin, track};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyUsagePurpose};
use rind_rcgen::KeyPair;

pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Await `future`, failing the test at [`TIMEOUT`] with what it waited for.
pub async fn within<F: IntoFuture>(what: &str, future: F) -> F::Output {
	kio::clock::timeout(TIMEOUT, future.into_future())
		.await
		.unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// A millisecond track with no publisher max age: its frames carry timestamps, and superseded
/// groups stay readable.
pub fn timed() -> track::Info {
	track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

/// A listener config on a free port of `bind` with a generated localhost certificate.
pub fn listen_config(bind: &str) -> moq_tokio::listen::Config {
	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some(bind.parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	config
}

pub async fn listen(
	config: moq_tokio::listen::Config,
	quic: moq_tokio::quic::Config,
) -> (moq_tokio::Listener, SocketAddr) {
	kio::clock::host_time(); // real sockets
	let server = config.init(quic).expect("server").listen().await.expect("listen");
	let addr = server.local_addr().expect("local addr");
	(server, addr)
}

/// A default listener speaking only `version`, or every version.
pub async fn server(version: Option<moq_net::Version>) -> (moq_tokio::Listener, SocketAddr) {
	let mut config = listen_config("[::]:0");
	config.version = version.into_iter().collect();
	listen(config, Default::default()).await
}

/// A client that takes any certificate, since the listeners generate theirs.
pub fn client_config() -> moq_tokio::connect::Config {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config
}

/// A default client speaking only `version`, or every version.
pub fn client(version: Option<moq_net::Version>) -> moq_tokio::Client {
	let mut config = client_config();
	config.version = version.into_iter().collect();
	config.init(Default::default()).expect("client")
}

pub fn url(scheme: &str, addr: SocketAddr) -> url::Url {
	format!("{scheme}://localhost:{}", addr.port()).parse().unwrap()
}

/// Dial once and hand back the client with its connection.
///
/// Reconnecting is off, so dropping the connection closes the transport: it holds the last
/// session clone. The client comes back because it owns the transport endpoint, and the
/// caller has to outlive the connection it just got.
pub async fn connect_once(
	client: moq_tokio::Client,
	url: url::Url,
) -> moq_tokio::Result<(moq_tokio::Client, moq_tokio::Connection)> {
	let connection = within("connect", client.clone().with_reconnect(false).connect(url)).await?;
	Ok((client, connection))
}

/// The next announced route and whether it is active.
pub async fn next_announce(announced: &mut announce::Consumer) -> (announce::Announce, bool) {
	match within("an announce", announced.next()).await.expect("origin closed") {
		announce::Event::Present(route) => (route, true),
		announce::Event::Absent(route) => (route, false),
		event => panic!("unexpected announce event {event:?}"),
	}
}

/// One broadcast with one `video` track, kept alive by holding this.
pub struct Broadcast {
	pub origin: origin::Producer,
	_route: origin::Route,
	pub track: track::Producer,
}

impl Broadcast {
	pub fn new(path: &str) -> Self {
		let origin = moq_tokio::origin::spawn();
		let route = origin.route(path, origin::RouteOptions::default()).expect("route");
		let track = route.broadcast().create_track("video", timed()).expect("track");
		Self {
			origin,
			_route: route,
			track,
		}
	}

	/// A broadcast at `test` whose only group is `payload`.
	pub fn holding(payload: &[u8]) -> Self {
		let broadcast = Self::new("test");
		broadcast.write(payload);
		broadcast
	}

	/// Append a finished group of one frame.
	pub fn write(&self, payload: &[u8]) {
		let millis = self.track.largest().map_or(0, |largest| largest.group + 1);
		let timestamp = moq_net::Timestamp::from_millis(millis).unwrap();
		let group = self
			.track
			.append_group(Frame::new(timestamp, payload.to_vec()))
			.expect("append group");
		group.finish().expect("finish group");
	}

	/// Wait until the peer's subscription is being served.
	pub async fn subscribed(&mut self) {
		while self.track.subscription().is_none() {
			self.track.subscription_changed().await.expect("track closed");
		}
	}
}

/// An origin a session subscribes into, and what it hears announced there.
pub struct Viewer {
	pub origin: origin::Producer,
	pub consumer: origin::Consumer,
	pub announced: announce::Consumer,
}

impl Viewer {
	pub fn new() -> Self {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let announced = consumer.announced();
		Self {
			origin,
			consumer,
			announced,
		}
	}

	/// Wait for `path` to be announced, then subscribe to its `video` track.
	pub async fn subscribe(&mut self, path: &str) -> track::Subscriber {
		let (update, active) = next_announce(&mut self.announced).await;
		assert_eq!(update.prefix.as_str(), path);
		assert!(active, "expected announce, got retraction");
		let broadcast = within("the broadcast", self.consumer.request(path, None))
			.await
			.expect("announced broadcast resolves");
		let track = broadcast.track("video").unwrap();
		within("the subscription", track.subscribe(None))
			.await
			.expect("subscribe")
	}

	/// Subscribe to `test` and check its first group is `payload`.
	pub async fn receive(&mut self, payload: &[u8]) -> track::Subscriber {
		let mut track = self.subscribe("test").await;
		assert!(read_frame(&mut track).await == payload, "the frame arrives whole");
		track
	}
}

/// The first frame of the track's next group.
pub async fn read_frame(track: &mut track::Subscriber) -> bytes::Bytes {
	let mut group = within("a group", track.recv_group())
		.await
		.expect("recv group")
		.expect("track ended before the group");
	within("a frame", group.read_frame())
		.await
		.expect("read frame")
		.expect("group ended before the frame")
		.payload
}

/// Run `main` on a runtime of its own, gone as soon as it returns: nothing drives its
/// endpoint afterwards, exactly as when a process exits.
pub fn on_own_runtime<T: Send + 'static, F: Future<Output = T>>(
	main: impl FnOnce() -> F + Send + 'static,
) -> OwnRuntime<T> {
	OwnRuntime(std::thread::spawn(move || {
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("runtime")
			.block_on(main())
	}))
}

pub struct OwnRuntime<T>(std::thread::JoinHandle<T>);

impl<T: Send + 'static> OwnRuntime<T> {
	pub async fn join(self) -> T {
		tokio::task::spawn_blocking(move || self.0.join())
			.await
			.unwrap()
			.expect("the client's runtime panicked")
	}
}

/// A PEM certificate and its key, on disk.
pub struct Pem {
	pub cert: PathBuf,
	pub key: PathBuf,
}

impl Pem {
	fn write(dir: &Path, stem: &str, cert: &rcgen::Certificate, key: &KeyPair) -> Self {
		let write = |extension: &str, contents: String| {
			let path = dir.join(format!("{stem}.{extension}"));
			std::fs::write(&path, contents).expect("write pem file");
			path
		};
		Self {
			cert: write("pem", cert.pem()),
			key: write("key", pem::encode(&pem::Pem::new("PRIVATE KEY", key.serialized_der()))),
		}
	}
}

/// The key and parameters of a certificate for `names`, for the caller to sign.
pub fn generate(names: &[&str]) -> (CertificateParams, KeyPair) {
	let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
	let names = names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
	let mut params = CertificateParams::new(names).expect("params");
	params.serial_number = Some(1u64.into());
	(params, key)
}

/// A self-signed certificate for `name` as `{stem}.pem` and `{stem}.key` in `dir`.
pub fn self_signed(dir: &Path, stem: &str, name: &str) -> Pem {
	let (params, key) = generate(&[name]);
	let cert = params.self_signed(&key).expect("cert");
	Pem::write(dir, stem, &cert, &key)
}

/// A CA with a server and a client certificate signed by it.
pub struct Authority {
	_dir: tempfile::TempDir,
	pub ca: Pem,
	pub server: Pem,
	pub client: Pem,
}

impl Authority {
	pub fn new() -> Self {
		let dir = tempfile::tempdir().expect("tempdir");
		let (mut params, ca_key) = generate(&[]);
		params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
		params.distinguished_name.push(DnType::CommonName, "moq test CA");
		params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
		let ca = params.self_signed(&ca_key).expect("ca cert");
		let issuer = Issuer::from_params(&params, &ca_key);

		let signed = |stem: &str, name: &str, usage| {
			let (mut params, key) = generate(&[name]);
			params.distinguished_name.push(DnType::CommonName, name);
			params.extended_key_usages = vec![usage];
			let cert = params.signed_by(&key, &issuer).expect("cert");
			Pem::write(dir.path(), stem, &cert, &key)
		};
		let server = signed("server", "localhost", ExtendedKeyUsagePurpose::ServerAuth);
		let client = signed("client", "client.example", ExtendedKeyUsagePurpose::ClientAuth);
		let ca = Pem::write(dir.path(), "ca", &ca, &ca_key);
		Self {
			_dir: dir,
			ca,
			server,
			client,
		}
	}
}
