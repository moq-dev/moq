//! The thread-per-core QUIC mode, end to end through a real relay, beside the default
//! shared runtime.
//!
//! Linux-only, because the mode is: every worker binds the listen address with
//! `SO_REUSEPORT`, and no other platform load-balances a unicast UDP port
//! across the group.
#![cfg(target_os = "linux")]

use moq_net::frame::Frame;
use std::time::Duration;

use moq_relay::{Config, Relay, runtime::Workers};

use crate::{certificate, client, next_update, timed};

const TIMEOUT: Duration = Duration::from_secs(10);
const SUBSCRIBERS: usize = 4;

/// A relay config serving QUIC on the default runtime.
fn config(cert: &std::path::Path, key: &std::path::Path) -> Config {
	let mut config = Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.cert = vec![cert.to_path_buf()];
	config.listen.tls.key = vec![key.to_path_buf()];
	config.auth.public = vec![moq_auth::Prefix::all()];
	config
}

async fn connect(client: moq_tokio::Client, url: url::Url) -> moq_tokio::Connection {
	kio::clock::timeout(TIMEOUT, client.with_reconnect(false).connect(url))
		.await
		.expect("connect timeout")
		.expect("connect failed")
}

/// A publisher and several subscribers over QUIC, served by a pool of workers.
///
/// The relay hands each connection to whichever worker the kernel steered its
/// first packet to, so the subscribers are spread over threads the publisher is
/// probably not on: the frame has to travel through the shared origin to reach
/// them. That crossing is the part of the mode that could deadlock or drop, and
/// it is what this asserts, whichever way the placement lands.
async fn serve_and_share_one_origin(workers: Workers) {
	let _ = rind_rustls::default_provider().install_default();

	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = config(&cert, &key);
	config.runtime.workers = workers;

	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let port = relay.quic_addr().expect("workers bound an address").port();

	// The owner keeps the worker group; aborting this task is what joins them.
	let running = tokio::spawn(relay.run());

	let url: url::Url = format!("https://127.0.0.1:{port}/workers").parse().expect("parse url");

	// ── publisher ───────────────────────────────────────────────────
	let origin = moq_tokio::origin::spawn();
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

	let publisher = connect(client().with_publisher(&origin), url.clone()).await;

	// ── subscribers ─────────────────────────────────────────────────
	let mut subscribers = Vec::new();
	for _ in 0..SUBSCRIBERS {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let announced = consumer.routes();
		let connection = connect(client().with_subscriber(origin), url.clone()).await;
		subscribers.push((connection, consumer, announced));
	}

	for (index, (_connection, consumer, announced)) in subscribers.iter_mut().enumerate() {
		let (update, active) = kio::clock::timeout(TIMEOUT, next_update(announced))
			.await
			.unwrap_or_else(|_| panic!("subscriber {index} announcement timeout"))
			.expect("origin closed");
		assert_eq!(update.prefix.as_str(), "test");
		assert!(active, "expected announce, got retraction");
		let broadcast = kio::clock::timeout(TIMEOUT, consumer.request("test", None))
			.await
			.unwrap_or_else(|_| panic!("subscriber {index} request timeout"))
			.expect("announced broadcast resolves");

		let mut subscription = broadcast
			.track("video")
			.unwrap()
			.subscribe(None)
			.await
			.expect("subscribe");
		let mut group = kio::clock::timeout(TIMEOUT, subscription.recv_group())
			.await
			.unwrap_or_else(|_| panic!("subscriber {index} recv_group timeout"))
			.expect("recv_group failed")
			.expect("track closed prematurely");
		let frame = kio::clock::timeout(TIMEOUT, group.read_frame())
			.await
			.unwrap_or_else(|_| panic!("subscriber {index} read_frame timeout"))
			.expect("read_frame failed")
			.expect("group closed prematurely");
		assert_eq!(&frame.payload[..], b"hello");
	}

	assert!(!running.is_finished(), "a QUIC worker stopped while serving");

	drop(track);
	drop(broadcast);
	drop(publisher);
	drop(subscribers);
	running.abort();
	let _ = running.await;
}

#[tokio::test]
async fn auto_workers_serve_quic_and_share_one_origin() {
	serve_and_share_one_origin(Workers::Auto).await;
}

#[tokio::test]
async fn counted_workers_serve_quic_and_share_one_origin() {
	serve_and_share_one_origin(Workers::Count(std::num::NonZeroU16::new(4).unwrap())).await;
}

#[tokio::test]
async fn the_default_shared_runtime_serves_quic_and_shares_one_origin() {
	serve_and_share_one_origin(Workers::default()).await;
}

/// A QUIC-LB server ID takes the connection ID bytes that steer packets to a worker, so
/// an `auto` relay serves it from the shared runtime. An explicit count is refused.
#[tokio::test]
async fn an_auto_quic_lb_relay_uses_the_shared_runtime() {
	let _ = rind_rustls::default_provider().install_default();
	let dir = tempfile::tempdir().expect("tempdir");
	let (cert, key) = certificate(dir.path());
	let mut config = config(&cert, &key);
	config.listen.lb.id = Some("ab".parse().unwrap());
	config.runtime.workers = Workers::Auto;

	let mut counted = config.clone();
	counted.runtime.workers = Workers::Count(std::num::NonZeroU16::MIN);
	assert!(Relay::load(counted).await.is_err(), "workers cannot carry a server ID");

	let relay = Relay::load(config).await.expect("load relay").with_signals(false);
	let addr = relay.quic_addr().expect("a QUIC listener");
	let running = tokio::spawn(relay.run());
	let url = format!("https://{addr}/lb").parse().expect("parse url");
	let _session = connect(client().with_subscriber(moq_tokio::origin::spawn()), url).await;
	running.abort();
	let _ = running.await;
}

/// An `auto` relay with only a stream listener opens no QUIC port.
#[tokio::test]
async fn a_stream_only_relay_opens_no_quic_port() {
	let _ = rind_rustls::default_provider().install_default();
	let mut config = Config::default();
	config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
	config.runtime.workers = Workers::Auto;
	config.auth.public = vec![moq_auth::Prefix::all()];
	let relay = Relay::load(config).await.expect("load relay");
	assert_eq!(relay.quic_addr(), None);
}
