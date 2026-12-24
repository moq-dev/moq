//! External-crate embedding: custom routes, cloned handles, the owner keeps
//! listeners and workers.
//!
//! Integration tests compile as a separate crate, so they can only use the
//! public API. Each runtime layout (shared Tokio, worker Tokio, Linux
//! io_uring) mounts a custom HTTP route, clones the cluster origin, serves a
//! live QUIC subscriber, then stops the owner through its shutdown trigger
//! and proves `run` returned with its sockets closed.

use moq_net::frame::Frame;
#[cfg(not(target_os = "linux"))]
use std::net::SocketAddr;
use std::net::TcpListener;
use std::time::Duration;

use moq_relay::{Config, Relay};

use crate::{certificate, client, next_update, timed};

const TIMEOUT: Duration = Duration::from_secs(10);

fn public_auth(config: &mut Config) {
	config.auth.public = vec![moq_auth::Prefix::all()];
}

#[cfg(not(target_os = "linux"))]
async fn assert_owner_stopped(quic: SocketAddr, http: SocketAddr) {
	assert!(
		tokio::net::TcpStream::connect(http).await.is_err(),
		"HTTP still accepted after the owner stopped"
	);
	// Without the Linux socket-inode proof, probe the listeners. A closed UDP
	// port never answers, so this only ends at the timeout.
	let url: url::Url = format!("https://{quic}/").parse().expect("parse url");
	let after = kio::clock::timeout(Duration::from_millis(500), client().with_reconnect(false).connect(url)).await;
	assert!(
		matches!(after, Err(_) | Ok(Err(_))),
		"QUIC still accepted after the owner stopped"
	);
}

/// The socket inodes this process holds bound to `port` of type `kind`: every
/// UDP socket, but only a TCP listener, since accepted connections are not the
/// owner's to close. The type matters because UDP and TCP number ports
/// separately: the test's own QUIC client can hold the HTTP port's number.
///
/// Asked of this process's own descriptors, for two reasons. Rebinding the port
/// races any concurrent process's ephemeral bind, which may take a freed port.
/// And `/proc/net/udp` is served in chunks that skip entries while other
/// processes churn sockets.
#[cfg(target_os = "linux")]
fn bound(kind: socket2::Type, port: u16) -> std::collections::HashSet<u64> {
	use std::os::fd::FromRawFd;
	use std::os::unix::fs::{FileTypeExt, MetadataExt};

	let mut bound = std::collections::HashSet::new();
	for entry in std::fs::read_dir("/proc/self/fd").expect("read /proc/self/fd") {
		let entry = entry.expect("read /proc/self/fd");
		let Some(fd) = entry.file_name().to_str().and_then(|name| name.parse().ok()) else {
			continue;
		};
		// Duplicated rather than borrowed: another thread may close the original
		// meanwhile, which fails the duplicate instead of pulling the descriptor
		// out from under a borrow, and the copy pins the socket it names.
		let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
		if dup < 0 {
			continue;
		}
		// SAFETY: `dup` is a fresh descriptor that nothing else owns.
		let file = std::fs::File::from(unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) });
		let Ok(meta) = file.metadata() else { continue };
		if !meta.file_type().is_socket() {
			continue;
		}
		let socket = socket2::SockRef::from(&file);
		let owned = match socket.r#type() {
			Ok(socket2::Type::DGRAM) => kind == socket2::Type::DGRAM,
			Ok(socket2::Type::STREAM) => kind == socket2::Type::STREAM && socket.is_listener().unwrap_or(false),
			_ => false,
		};
		let on_port = socket
			.local_addr()
			.ok()
			.and_then(|addr| addr.as_socket())
			.map(|addr| addr.port())
			== Some(port);
		if owned && on_port {
			bound.insert(meta.ino());
		}
	}
	bound
}

/// The inode of the socket at a `/proc/self/fd` entry, or `None` for anything else.
#[cfg(target_os = "linux")]
fn socket_inode(path: &std::path::Path) -> Option<u64> {
	use std::os::unix::fs::{FileTypeExt, MetadataExt};

	let meta = std::fs::metadata(path).ok()?;
	meta.file_type().is_socket().then(|| meta.ino())
}

/// The inodes of every socket this process has open.
#[cfg(target_os = "linux")]
fn open_sockets() -> std::collections::HashSet<u64> {
	std::fs::read_dir("/proc/self/fd")
		.expect("read /proc/self/fd")
		.filter_map(|entry| socket_inode(&entry.ok()?.path()))
		.collect()
}

/// Fire the embedder stop and wait for `run` to return: the join every
/// worker thread and listener goes through, as opposed to aborting the task.
async fn stop(trigger: moq_relay::shutdown::Trigger, running: tokio::task::JoinHandle<anyhow::Result<()>>) {
	trigger.start();
	kio::clock::timeout(TIMEOUT, running)
		.await
		.expect("run did not return after the shutdown trigger")
		.expect("run panicked")
		.expect("run returned an error after shutdown");
}

/// Load, mount a custom route, clone the origin, run the owner, prove QUIC
/// plus HTTP, then stop it through the trigger and prove its sockets closed.
async fn embed_and_stop(mut config: Config) {
	let _ = rind_rustls::default_provider().install_default();

	// No drain window: the sessions are already gone by the time the owner
	// stops, and the test should not wait out the default.
	config.drain_timeout = Some((Duration::ZERO).into());
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let quic = relay.quic_addr().expect("quic listener bound");
	let http = relay.web_addrs().http.expect("http listener bound");
	assert_eq!(
		relay.config().quic.max_streams,
		Some(moq_tokio::quic::DEFAULT_MAX_STREAMS)
	);
	assert_eq!(relay.cluster().id(), relay.cluster().origin.node().get());

	// The application handles: in-process workers publish into the origin the
	// QUIC sessions see, and the trigger stops the owner from any task. Both
	// are cloned before `run` consumes the relay.
	let origin = relay.cluster().origin.clone();
	let trigger = relay.shutdown_trigger().clone();
	let web = relay
		.web()
		.routes()
		.route("/embedded", axum::routing::get(|| async { "embedded\n" }))
		.route(
			"/restricted",
			axum::routing::post(|| async { ([("access-control-allow-origin", "https://trusted.example")], "private") }),
		)
		.route("/plain-post", axum::routing::post(|| async { "plain" }));
	let ready = relay.ready();
	let running = tokio::spawn(relay.with_web(web).run());
	ready.wait().await.expect("relay ready");
	assert!(!running.is_finished(), "the relay stopped while serving");

	let body = reqwest::get(format!("http://127.0.0.1:{}/embedded", http.port()))
		.await
		.expect("fetch embedded route")
		.text()
		.await
		.expect("read embedded response");
	assert_eq!(body, "embedded\n");
	let response = reqwest::Client::new()
		.get(format!("http://127.0.0.1:{}/embedded", http.port()))
		.header(reqwest::header::ORIGIN, "https://example.test")
		.send()
		.await
		.expect("fetch embedded route with Origin");
	assert_eq!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
			.unwrap(),
		"*"
	);
	let response = reqwest::Client::new()
		.post(format!("http://127.0.0.1:{}/restricted", http.port()))
		.header(reqwest::header::ORIGIN, "https://untrusted.example")
		.send()
		.await
		.expect("post to restricted embedder route");
	assert_eq!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
			.unwrap(),
		"https://trusted.example",
		"relay CORS must preserve the embedder's policy on POST"
	);
	let response = reqwest::Client::new()
		.post(format!("http://127.0.0.1:{}/plain-post", http.port()))
		.header(reqwest::header::ORIGIN, "https://untrusted.example")
		.send()
		.await
		.expect("post to plain embedder route");
	assert!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
			.is_none(),
		"relay CORS must not grant wildcard access to POST"
	);
	let response = reqwest::Client::new()
		.request(
			reqwest::Method::OPTIONS,
			format!("http://127.0.0.1:{}/embedded", http.port()),
		)
		.header(reqwest::header::ORIGIN, "https://example.test")
		.header(reqwest::header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
		.header(reqwest::header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
		.send()
		.await
		.expect("preflight embedded GET route");
	assert_eq!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
			.unwrap(),
		"*"
	);
	assert_eq!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_METHODS)
			.unwrap(),
		"GET"
	);
	assert_eq!(
		response
			.headers()
			.get(reqwest::header::ACCESS_CONTROL_ALLOW_HEADERS)
			.unwrap(),
		"authorization"
	);

	let broadcast = origin
		.route("test", moq_net::origin::RouteOptions::default())
		.expect("create broadcast");
	let track = broadcast
		.broadcast()
		.create_track("video", timed())
		.expect("create track");
	let group = track
		.append_group(Frame::new(
			moq_net::Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			b"hello".as_ref(),
		))
		.expect("append group");
	group.finish().expect("finish group");

	let url: url::Url = format!("https://{quic}/").parse().expect("parse url");
	let subscriber_origin = moq_tokio::origin::spawn();
	let consumer = subscriber_origin.consume();
	let mut announced = consumer.routes();
	let subscriber = kio::clock::timeout(
		TIMEOUT,
		client()
			.with_reconnect(false)
			.with_subscriber(subscriber_origin)
			.connect(url),
	)
	.await
	.expect("connect timeout")
	.expect("connect failed");

	let (update, active) = kio::clock::timeout(TIMEOUT, next_update(&mut announced))
		.await
		.expect("announcement timeout")
		.expect("origin closed");
	assert_eq!(update.prefix.as_str(), "test");
	assert!(active, "expected announce, got retraction");
	let announced = kio::clock::timeout(TIMEOUT, consumer.request("test", None))
		.await
		.expect("request timeout")
		.expect("announced broadcast resolves");
	let mut subscription = announced
		.track("video")
		.unwrap()
		.subscribe(None)
		.await
		.expect("subscribe");
	let mut group = kio::clock::timeout(TIMEOUT, subscription.recv_group())
		.await
		.expect("recv_group timeout")
		.expect("recv_group failed")
		.expect("track closed prematurely");
	let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("read_frame timeout")
		.expect("read_frame failed")
		.expect("group closed prematurely");
	assert_eq!(&frame.payload[..], b"hello");

	drop(track);
	drop(broadcast);
	drop(subscriber);

	#[cfg(target_os = "linux")]
	let owned = {
		let quic_sockets = bound(socket2::Type::DGRAM, quic.port());
		let http_sockets = bound(socket2::Type::STREAM, http.port());
		assert!(!quic_sockets.is_empty(), "no QUIC socket found on {quic}");
		assert!(!http_sockets.is_empty(), "no HTTP listener found on {http}");
		&quic_sockets | &http_sockets
	};

	stop(trigger, running).await;

	// Every worker and listener joined before `run` returned, so none of the
	// owner's sockets are still open.
	#[cfg(target_os = "linux")]
	assert!(owned.is_disjoint(&open_sockets()), "the owner's sockets outlived `run`");
	// A freed port can already belong to another test. Linux checks the owner's
	// socket identities instead; probe only where that proof is unavailable.
	#[cfg(not(target_os = "linux"))]
	assert_owner_stopped(quic, http).await;
}

fn http_and_quic(cert: &std::path::Path, key: &std::path::Path, quic_bind: String) -> Config {
	let mut config = Config::default();
	config.listen.bind = Some(quic_bind.parse().unwrap());
	config.listen.tls.cert = vec![cert.to_path_buf()];
	config.listen.tls.key = vec![key.to_path_buf()];
	config.web.http.listen = Some("127.0.0.1:0".parse().expect("parse http"));
	config.web.ws = false;
	public_auth(&mut config);
	config
}

/// An occupied TCP port fails `load`, before anything could report readiness.
#[tokio::test]
async fn tcp_bind_failure_fails_load() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let occupied = TcpListener::bind("127.0.0.1:0").expect("reserve TCP port");
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.listen.tcp.bind = Some(occupied.local_addr().expect("reserved address"));
	let error = Relay::load(config)
		.await
		.err()
		.expect("load accepted an occupied TCP port");
	assert!(error.to_string().contains("failed to bind listeners"), "{error:#}");
}

/// An occupied internal port fails `load`, before anything could report readiness.
#[tokio::test]
async fn internal_bind_failure_fails_load() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let occupied = TcpListener::bind("127.0.0.1:0").expect("reserve internal port");
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.internal.listen = Some(occupied.local_addr().expect("reserved address"));
	let error = Relay::load(config)
		.await
		.err()
		.expect("load accepted an occupied internal port");
	assert!(
		error.to_string().contains("failed to bind internal listener"),
		"{error:#}"
	);
}

/// Shared Tokio runtime: one work-stealing runtime owns QUIC.
#[tokio::test]
async fn shared_tokio_custom_route_and_quic() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.runtime.workers = moq_relay::runtime::Workers::Shared;
	embed_and_stop(config).await;
}

/// Thread-per-core Tokio workers. Linux-only: the mode binds with `SO_REUSEPORT`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn worker_tokio_custom_route_and_quic() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = false;
	embed_and_stop(config).await;
}

/// A relay config served by two io_uring workers, or `None` below the 6.12 floor unless
/// CI_STRICT.
#[cfg(uring)]
fn uring_config(cert: &std::path::Path, key: &std::path::Path) -> Option<Config> {
	if !crate::runtime_uring::supported() {
		return None;
	}
	let mut config = http_and_quic(cert, key, "127.0.0.1:0".into());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = false;
	config.runtime.io_uring = true;
	Some(config)
}

#[cfg(uring)]
#[tokio::test]
async fn uring_custom_route_and_quic() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let Some(config) = uring_config(&cert, &key) else {
		return;
	};
	embed_and_stop(config).await;
}

/// The WebRTC media path on the QUIC port reaches the embedder's feed, whichever
/// worker read it, and the feed's reply leaves from the QUIC port.
async fn webrtc_feed(mut config: Config) {
	let _ = rind_rustls::default_provider().install_default();
	config.drain_timeout = Some((Duration::ZERO).into());
	let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let quic = relay.quic_addr().expect("quic listener bound");
	let feed = relay.webrtc().expect("the relay serves QUIC");
	assert_eq!(feed.local_addr(), Some(quic), "the port is known before the relay runs");
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());

	// Enough sources that a reuseport group's 4-tuple hash spreads them over every member.
	// Each peer connects to the QUIC port so the kernel drops datagrams from any other
	// source: parallel tests' QUIC endpoints keep sending to loopback ports their closed
	// clients freed, and one of those can be the ephemeral port a peer just bound.
	let mut peers = Vec::new();
	for i in 0..16u8 {
		let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind peer");
		peer.connect(quic).await.expect("connect peer");
		peer.send(&[0x16, 0xfe, 0xfd, i]).await.expect("send DTLS");
		peers.push(peer);
	}
	let mut seen = std::collections::HashSet::new();
	kio::clock::timeout(TIMEOUT, async {
		while seen.len() < peers.len() {
			let datagram = feed.recv().await.expect("feed open");
			assert_eq!(datagram.data[..3], [0x16, 0xfe, 0xfd]);
			seen.insert(datagram.remote);
		}
	})
	.await
	.expect("every peer's datagram reached the feed");

	let peer = &peers[0];
	// A stray short-header QUIC packet from another loopback endpoint must not reach the peer.
	let stray = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind stray");
	stray
		.send_to(&[0x4d; 32], peer.local_addr().expect("peer addr"))
		.await
		.expect("send stray");
	feed.send(&moq_tokio::quic::demux::Transmit {
		destination: peer.local_addr().expect("peer addr"),
		ecn: None,
		contents: b"reply",
		segment_size: None,
		src_ip: None,
	})
	.await
	.expect("send reply");
	let mut buf = [0; 1500];
	let (len, from) = kio::clock::timeout(TIMEOUT, peer.recv_from(&mut buf))
		.await
		.expect("reply arrived")
		.expect("recv reply");
	assert_eq!(&buf[..len], b"reply", "{len}-byte datagram from {from}");
	assert_eq!(from.port(), quic.port());

	stop(trigger, running).await;
}

#[tokio::test]
async fn shared_tokio_webrtc_feed() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.runtime.workers = moq_relay::runtime::Workers::Shared;
	webrtc_feed(config).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn worker_tokio_webrtc_feed() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.runtime.workers = moq_relay::runtime::Workers::Count(std::num::NonZeroU16::new(2).unwrap());
	config.runtime.pin = false;
	webrtc_feed(config).await;
}

#[cfg(uring)]
#[tokio::test]
async fn uring_webrtc_feed() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let Some(config) = uring_config(&cert, &key) else {
		return;
	};
	webrtc_feed(config).await;
}

/// The start of an SRT caller's induction: the handshake header, HSv4, a datagram socket,
/// and handshake type 1, padded to a handshake's length.
fn srt_induction() -> Vec<u8> {
	let mut packet = vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55, 0, 0, 0, 0];
	packet.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
	packet.resize(64, 0);
	packet
}

/// An embedder takes both feeds: SRT handshakes on the QUIC port reach the SRT feed and
/// WebRTC's DTLS its own, and the SRT feed answers from the QUIC port.
async fn srt_feed(mut config: Config) {
	let _ = rind_rustls::default_provider().install_default();
	config.drain_timeout = Some((Duration::ZERO).into());
	let mut relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let quic = relay.quic_addr().expect("quic listener bound");
	let srt = relay.srt().expect("the relay serves QUIC");
	assert!(relay.srt().is_none(), "one SRT feed at a time");
	let webrtc = relay.webrtc().expect("the WebRTC feed is separate");
	assert_eq!(srt.local_addr(), quic);
	let trigger = relay.shutdown_trigger().clone();
	let running = tokio::spawn(relay.run());

	let caller = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind caller");
	let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind peer");
	caller.send_to(&srt_induction(), quic).await.expect("send induction");
	peer.send_to(&[0x16, 0xfe, 0xfd], quic).await.expect("send DTLS");
	let datagram = kio::clock::timeout(TIMEOUT, srt.recv())
		.await
		.expect("the induction reached the SRT feed")
		.expect("feed open");
	assert_eq!(datagram.remote, caller.local_addr().unwrap());
	assert_eq!(datagram.data[..], srt_induction()[..]);
	let datagram = kio::clock::timeout(TIMEOUT, webrtc.recv())
		.await
		.expect("the DTLS reached the WebRTC feed")
		.expect("feed open");
	assert_eq!(datagram.remote, peer.local_addr().unwrap());

	srt.send(&moq_tokio::quic::demux::Transmit {
		destination: caller.local_addr().expect("caller addr"),
		ecn: None,
		contents: b"reply",
		segment_size: None,
		src_ip: None,
	})
	.await
	.expect("send reply");
	let mut buf = [0; 16];
	let (len, from) = kio::clock::timeout(TIMEOUT, caller.recv_from(&mut buf))
		.await
		.expect("reply arrived")
		.expect("recv reply");
	assert_eq!(&buf[..len], b"reply");
	assert_eq!(from.port(), quic.port());

	stop(trigger, running).await;
	let ended = kio::clock::timeout(TIMEOUT, srt.recv()).await;
	assert!(ended.expect("the SRT feed ends with the relay").is_none());
}

#[tokio::test]
async fn shared_tokio_srt_feed() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	srt_feed(http_and_quic(&cert, &key, "127.0.0.1:0".into())).await;
}

#[cfg(uring)]
#[tokio::test]
async fn uring_srt_feed() {
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let Some(config) = uring_config(&cert, &key) else {
		return;
	};
	srt_feed(config).await;
}

/// An embedder-owned accept loop joins the relay's own /metrics exposition.
#[tokio::test]
async fn embedded_listener_health_reaches_metrics() {
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	config.drain_timeout = Some((Duration::ZERO).into());
	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let internal = relay.internal().addr().expect("internal listener bound");
	let trigger = relay.shutdown_trigger().clone();
	let health = moq_tokio::accept::Health::new("embedded");
	let ready = relay.ready();
	let running = tokio::spawn(relay.with_listeners([health]).run());
	ready.wait().await.expect("relay ready");
	let body = reqwest::get(format!("http://{internal}/metrics"))
		.await
		.expect("fetch metrics")
		.text()
		.await
		.expect("read metrics");
	assert!(
		body.contains("moq_relay_accept_failures_total{listener=\"embedded\",class=\"exhausted\"} 0"),
		"{body}"
	);
	stop(trigger, running).await;
}

#[derive(usage_rs::Cli, Clone, Debug, Default, serde::Deserialize)]
#[serde(default)]
#[usage(name = "embedded-relay", unknown_flags = "error", args_override_self = false)]
#[usage(settings)]
struct EmbeddedConfig {
	#[usage(flatten)]
	#[serde(flatten)]
	relay: Config,
	#[usage(long = "worker-name")]
	#[serde(skip)]
	worker_name: Option<String>,
}

/// A flattened relay merges its settings without resetting the embedder's flags.
#[test]
#[expect(deprecated, reason = "tests cover the legacy stats.enabled compatibility input")]
fn embedded_cli_merges_only_relay_settings() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("relay.toml");
	std::fs::write(&path, "[cluster]\nmax_hops = 7\n[stats]\nenabled = false\n").unwrap();
	let (mut parsed, cli) = EmbeddedConfig::parse_from_with_settings(&[
		path.as_os_str(),
		std::ffi::OsStr::new("--worker-name"),
		std::ffi::OsStr::new("recorder"),
		std::ffi::OsStr::new("--cluster-max-hops"),
		std::ffi::OsStr::new("9"),
	])
	.expect("parse embedding CLI");
	let (_, observer) = moq_relay::shutdown::Observer::new(TIMEOUT);
	parsed.relay.cluster_shutdown = Some(observer);
	parsed.relay.merge(&cli).unwrap();
	assert_eq!(parsed.relay.cluster_shutdown.as_ref().unwrap().drain_timeout, TIMEOUT);
	assert!(!toml::to_string(&parsed.relay).unwrap().contains("cluster_shutdown"));
	assert_eq!(parsed.worker_name.as_deref(), Some("recorder"));
	assert_eq!(parsed.relay.cluster.max_hops, Some(9));
	assert_eq!(parsed.relay.source("cluster.max_hops"), Some("--cluster-max-hops"));
	assert!(!parsed.relay.stats.enabled);
	assert!(parsed.relay.source("stats.enabled").unwrap().contains("enabled"));
	// The explicit file value equals the runtime default but still has file provenance.
	let (mut defaults, cli) = EmbeddedConfig::parse_from_with_settings(&[]).unwrap();
	defaults.relay.merge(&cli).unwrap();
	assert_eq!(defaults.relay.stats.enabled, parsed.relay.stats.enabled);
	assert_ne!(
		defaults.relay.source("stats.enabled"),
		parsed.relay.source("stats.enabled")
	);
}

/// A composed CLI refuses obsolete file keys before constructing a relay or initializing logging.
#[test]
fn embedded_loader_refuses_obsolete_file_settings() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("relay.toml");
	std::fs::write(&path, "[server]\nbind = \"127.0.0.1:0\"\n").unwrap();
	let (mut parsed, cli) = EmbeddedConfig::parse_from_with_settings(&[path.as_os_str()]).unwrap();
	let error = parsed.relay.merge(&cli).unwrap_err();
	assert!(error.to_string().contains("[server]"), "{error}");
	assert!(error.to_string().contains("[listen]"), "{error}");
}

#[tokio::test]
async fn peer_handles_forward_and_withdraw_an_embedded_broadcast() {
	use moq_relay::cluster::Peer;

	kio::clock::host_time();
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().unwrap();
	let (cert, key) = certificate(dir.path());
	let mut config = http_and_quic(&cert, &key, "127.0.0.1:0".into());
	config.connect.tls.insecure = Some(true);
	config.drain_timeout = Some(Duration::ZERO.into());
	let relay = Relay::load(config).await.unwrap().with_signals(false);
	let cluster = relay.cluster().clone();
	let trigger = relay.shutdown_trigger().clone();
	let ready = relay.ready();

	for peer in [
		Peer::new("https://["),
		Peer::new("ftp://peer.example"),
		Peer::new("https://peer.example").with_cost(0),
		Peer::new("https://peer.example")
			.with_mount("a", "b")
			.with_mount("a/c", "d"),
	] {
		assert!(cluster.connect(peer).is_err());
	}

	let mut listen = moq_tokio::listen::Config::default();
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	let mut server = listen.init(Default::default()).unwrap().listen().await.unwrap();
	let peer = Peer::new(format!("tcp://{}/", server.tcp_local_addr().unwrap()));
	let broadcast = cluster.origin.route("live", Default::default()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	track
		.append_group(Frame::new(moq_net::Timestamp::ZERO, b"hello".as_ref()))
		.unwrap()
		.finish()
		.unwrap();

	let first = relay.cluster().connect(peer.clone()).unwrap();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();
	kio::clock::timeout(TIMEOUT, async {
		let mut first = Some(first);
		for _ in 0..2 {
			let handle = first.take().unwrap_or_else(|| cluster.connect(peer.clone()).unwrap());
			let origin = moq_tokio::origin::spawn();
			let consumer = origin.consume();
			let mut routes = consumer.routes();
			let session = server
				.accept()
				.await
				.unwrap()
				.with_subscriber(origin)
				.ok()
				.await
				.unwrap();
			let (route, active) = next_update(&mut routes).await.unwrap();
			assert!(active);
			assert_eq!(route.prefix.as_str(), "live");
			let other = cluster.connect(peer.clone()).unwrap();
			drop(handle);
			let received = consumer.request("live", None).await.unwrap();
			let mut subscription = received.track("video").unwrap().subscribe(None).await.unwrap();
			let mut group = subscription.recv_group().await.unwrap().unwrap();
			assert_eq!(&group.read_frame().await.unwrap().unwrap().payload[..], b"hello");
			drop(other);
			session.closed().await;
			let (route, active) = next_update(&mut routes).await.unwrap();
			assert!(!active);
			assert_eq!(route.prefix.as_str(), "live");
		}
	})
	.await
	.expect("peer did not forward or withdraw the broadcast");
	stop(trigger, running).await;
}

/// A peer can still receive a new announcement from a peer connected before the cutoff.
#[tokio::test]
async fn cluster_listener_outlives_external_drain() {
	use futures::FutureExt;
	use moq_relay::shutdown::Observer;

	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	let dir = tempfile::tempdir().unwrap();
	let (root, cert, key) = crate::signed_client(dir.path());
	let (server_cert, server_key) = certificate(dir.path());
	let (finish, peers) = Observer::new(Duration::ZERO);
	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
	config.internal.listen = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.cluster.listen.cert = vec![server_cert];
	config.cluster.listen.key = vec![server_key];
	config.cluster.listen.root = vec![root];
	config.drain_timeout = Some(Duration::ZERO.into());
	config.cluster_shutdown = Some(peers.clone());
	let mut relay = Relay::load(config).await.unwrap().with_signals(false);
	let mut admissions = relay.admissions().unwrap();
	tokio::spawn(async move {
		while let Some(admission) = admissions.next().await {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.link = admission.request.tls.is_some().then_some(moq_auth::Link::Peer);
			admission.grant(moq_auth::lease::Consumer::fixed(grant));
		}
	});
	let public = relay.quic_addr().unwrap();
	let tcp = relay.tcp_addr().unwrap();
	let http = relay.web_addrs().http.unwrap();
	let internal = relay.cluster_addr().unwrap();
	let ops = relay.internal().addr().unwrap();
	let probe = async |path: &str| {
		reqwest::get(format!("http://{ops}{path}"))
			.await
			.unwrap()
			.status()
			.as_u16()
	};
	#[cfg(target_os = "linux")]
	let sockets = bound(socket2::Type::DGRAM, internal.port());
	let trigger = relay.shutdown_trigger().clone();
	let external = relay.shutdown().clone();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();

	let mut peer_config = moq_tokio::connect::Config::default();
	peer_config.tls.insecure = Some(true);
	peer_config.tls.cert = Some(cert);
	peer_config.tls.key = Some(key);
	let peer = peer_config.init(Default::default()).unwrap().with_reconnect(false);
	let url = format!("moql://{internal}/").parse::<url::Url>().unwrap();
	let published = moq_tokio::origin::spawn();
	let first = peer
		.clone()
		.with_publisher(published.consume())
		.connect(url.clone())
		.await
		.unwrap();
	let goaway = first.draining().unwrap();
	assert_eq!(external.tally().open, 0, "peer counted against the external cutoff");

	assert_eq!(probe("/ready").await, 200);
	trigger.start();
	assert_eq!(probe("/ready").await, 503, "the external drain left the relay ready");
	assert_eq!(probe("/health").await, 200);
	assert!(external.admission().enter().is_none(), "external admission stayed open");
	assert!(
		client()
			.connect(format!("moql://{public}/").parse::<url::Url>().unwrap())
			.await
			.is_err()
	);
	external.drained().await;
	assert!(tokio::net::TcpStream::connect(tcp).await.is_err());
	assert!(tokio::net::TcpStream::connect(http).await.is_err());
	assert!(!running.is_finished());
	assert!(kio::wait(|waiter| goaway.poll(waiter)).now_or_never().is_none());

	let received = moq_tokio::origin::spawn();
	let late = peer.with_subscriber(received.clone()).connect(url).await.unwrap();
	let _route = published.route("live", Default::default()).unwrap();
	received
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.expect("announcement crossed both peers");
	assert_eq!(peers.tally().open, 2);

	finish.start();
	running.await.unwrap().unwrap();
	assert_eq!(peers.tally().open, 0);
	#[cfg(target_os = "linux")]
	assert!(!sockets.is_empty() && sockets.is_disjoint(&open_sockets()));
	let _ = first.closed().await;
	let _ = late.closed().await;
}

/// Only the manual clock can cut the legacy client. The relay must still
/// forward to the peer it dialed and be able to start another dial afterwards.
#[tokio::test]
async fn dialed_peer_outlives_external_drain() {
	use futures::FutureExt;
	use moq_relay::{cluster::Peer, shutdown::Observer};

	let clock = crate::manual();
	let window = Duration::from_secs(1);
	let (finish, peers) = Observer::new(Duration::ZERO);
	let mut config = Config::default();
	public_auth(&mut config);
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.drain_timeout = Some(window.into());
	config.cluster_shutdown = Some(peers.clone());
	let relay = Relay::load(config).await.unwrap().with_signals(false);
	let tcp = relay.tcp_addr().unwrap();
	let trigger = relay.shutdown_trigger().clone();
	let mut external = relay.shutdown().clone();
	let cluster = relay.cluster().clone();
	let mut listen = moq_tokio::listen::Config::default();
	listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	let mut server = listen.init(Default::default()).unwrap().listen().await.unwrap();
	let peer = Peer::new(format!("tcp://{}/", server.tcp_local_addr().unwrap()));
	let dial = cluster.connect(peer.clone()).unwrap();
	let running = tokio::spawn(relay.run());
	let received = moq_tokio::origin::spawn();
	let session = server
		.accept()
		.await
		.unwrap()
		.with_subscriber(received.clone())
		.ok()
		.await
		.unwrap();

	// Lite-03 has neither GOAWAY nor an acceptance message. Wait on the
	// relay's own tally with the clock frozen.
	let mut legacy = moq_tokio::connect::Config::default();
	legacy.version = vec!["moq-lite-03".parse().unwrap()];
	let _straggler = legacy
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.connect(format!("tcp://{tcp}/").parse::<url::Url>().unwrap());
	assert_eq!(external.changed().await.open, 1);
	trigger.start();
	assert!(external.drained().now_or_never().is_none());
	assert!(external.admission().enter().is_none());
	clock.advance(window).unwrap();
	let summary = external.drained().await;
	assert_eq!((summary.forced, summary.elapsed), (1, window));
	assert_eq!(peers.tally().open, 1);
	assert!(
		kio::wait(|waiter| session.draining().poll(waiter))
			.now_or_never()
			.is_none()
	);
	let _broadcast = cluster.origin.route("live", Default::default()).unwrap();
	received
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.expect("dial remained usable");
	drop(dial);
	session.closed().await;
	let _new = cluster.connect(peer).unwrap();
	let new = server
		.accept()
		.await
		.unwrap()
		.with_subscriber(received)
		.ok()
		.await
		.unwrap();
	finish.start();
	running.await.unwrap().unwrap();
	new.closed().await;
}
