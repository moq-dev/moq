//! A live connection's congestion control swapped with `Connection::set_congestion`: whether it
//! offers moq-net a probe target follows the controller running it.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use crate::support::{self, worker};

use std::net::UdpSocket;
use std::sync::Arc;

use moq_net::transport::poll::Session as _;
use moq_uring::{quic, udp};

const ALPN: &str = "moq-uring-test";

/// The probe target a raw session offers comes and goes with a controller that probes, and is
/// the one target throughout, so a session holding it keeps steering the connection
#[test]
fn probe_follows_set_congestion() {
	let Some(mut worker) = worker("congestion") else { return };
	let handle = worker.handle();
	let certs = support::certs().expect("certificates");
	let sock = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), udp::Config::default())
		.expect("socket");
	let server = quic::server::Config::new(certs.server(&[ALPN]));
	let endpoint = quic::Endpoint::new(quic::endpoint::Config::default().with_server(server), sock).expect("endpoint");

	worker
		.block_on(async move {
			let dial = quic::client::Config::new(support::client_tls(&[ALPN]));
			let conn = endpoint
				.connect(&dial, endpoint.local_addr(), "localhost")
				.await
				.expect("dial");
			let _accepted = endpoint.accept().await.expect("accept");
			let session = quic::web::Session::raw(conn.clone());

			// moq-uring's default, KBR, probes for bandwidth.
			let probe = session.probe().expect("KBR probes");
			let target = moq_net::bandwidth::Rate::from_bps(8_000_000);
			probe.set_target(target);

			conn.set_congestion(Arc::new(kongest::cubic::Config::default()));
			assert!(session.probe().is_none(), "CUBIC never probes");

			conn.set_congestion(Arc::new(kongest::bbr3::Config::kbr()));
			let probe = session.probe().expect("KBR probes again");
			assert_eq!(probe.target(), target, "one target across swaps");
		})
		.expect("worker");
}
