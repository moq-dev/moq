//! Observe NAT mappings from the target side of real loopback sockets.
use std::{net::SocketAddr, time::Duration};

use moq_shaper::{Config, Setup, Shaper, Step};
use tokio::net::UdpSocket;

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
const PHASE: Duration = Duration::from_secs(60);

// Advance only between exchanges, so no real I/O races a paused clock's auto-advance.
async fn advance() {
	tokio::time::pause();
	tokio::time::advance(PHASE).await;
	tokio::time::resume();
}

async fn send(client: &UdpSocket, target: &UdpSocket, addr: SocketAddr) -> SocketAddr {
	client.send_to(b"ping", addr).await.unwrap();
	let mut buf = [0; 4];
	let (_, source) = target.recv_from(&mut buf).await.unwrap();
	assert_eq!(&buf, b"ping");
	source
}

#[tokio::test]
async fn rebinds_are_per_flow_and_verified_per_step() {
	kio::clock::host_time();
	let target = UdpSocket::bind(LOCAL).await.unwrap();
	let mut setup = Setup::from(Config {
		bind: LOCAL,
		target: target.local_addr().unwrap(),
		seed: 7,
		up: Default::default(),
		down: Default::default(),
	});
	setup.shared = true;
	setup.up.steps = [PHASE, PHASE * 2]
		.map(|at| Step {
			at,
			rebind: true,
			..Default::default()
		})
		.into();
	let shaper = Shaper::bind(setup).await.unwrap();
	let addr = shaper.addr();
	let first = UdpSocket::bind(LOCAL).await.unwrap();
	let second = UdpSocket::bind(LOCAL).await.unwrap();
	let a = send(&first, &target, addr).await;
	let b = send(&second, &target, addr).await;
	advance().await;
	let next = send(&first, &target, addr).await;
	assert_ne!(a.port(), next.port());
	assert_ne!(b.port(), send(&second, &target, addr).await.port());

	advance().await;
	let late = UdpSocket::bind(LOCAL).await.unwrap();
	let new = send(&late, &target, addr).await;
	assert_eq!(send(&late, &target, addr).await, new);
	assert_eq!(shaper.stats().rebinds, 2);
	let error = shaper.verify().unwrap_err().to_string();
	assert!(error.contains("rebind step at 120s"), "{error}");
	assert!(!error.contains("rebind step at 60s"), "{error}");

	assert_ne!(next.port(), send(&first, &target, addr).await.port());
	assert_eq!(shaper.verify().unwrap().rebinds, 3);
}

#[tokio::test]
async fn a_pinned_peer_rejects_the_rebound_flow() {
	kio::clock::host_time();
	let target = UdpSocket::bind(LOCAL).await.unwrap();
	let mut setup = Setup::from(Config {
		bind: LOCAL,
		target: target.local_addr().unwrap(),
		seed: 7,
		up: Default::default(),
		down: Default::default(),
	});
	setup
		.up
		.steps
		.push(toml::from_str("at = '60s'\nrebind = true").unwrap());
	let shaper = Shaper::bind(setup).await.unwrap();
	let client = UdpSocket::bind(LOCAL).await.unwrap();
	let addr = shaper.addr();
	let pinned = send(&client, &target, addr).await;
	for expected in [b"allow", b"deny!"] {
		let from = send(&client, &target, addr).await;
		let verdict = if from == pinned { b"allow" } else { b"deny!" };
		target.send_to(verdict, from).await.unwrap();
		let mut reply = [0; 5];
		assert_eq!(client.recv_from(&mut reply).await.unwrap(), (5, addr));
		assert_eq!(&reply, expected);
		advance().await;
	}
	assert_eq!(serde_json::to_value(shaper.verify().unwrap()).unwrap()["rebinds"], 1);
}
