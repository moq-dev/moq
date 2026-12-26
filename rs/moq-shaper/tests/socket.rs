//! What the shaper's own kernel sockets hold, and what they report dropping.
//!
//! Each test runs on one thread, so the shaper cannot read while a flood is sent
//! without awaiting: the flood overflows the socket however fast the host is.
#![cfg(target_os = "linux")]

use std::{
	net::{Ipv4Addr, SocketAddr, UdpSocket},
	time::Duration,
};

use moq_shaper::{Config, Counters, Setup, Shaper, Step};

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
const PAYLOAD: [u8; 1200] = [0; 1200];
const PHASE: Duration = Duration::from_secs(60);

fn setup(target: &UdpSocket) -> Setup {
	kio::clock::host_time();
	Config {
		bind: LOCAL,
		target: target.local_addr().unwrap(),
		seed: 7,
		up: Default::default(),
		down: Default::default(),
	}
	.into()
}

fn dropped(counters: Counters) -> u64 {
	counters.socket_dropped.expect("Linux reports socket drops")
}

/// Send to `dest` until `drops` moves, returning how many datagrams that took.
fn flood(from: &UdpSocket, dest: SocketAddr, drops: impl Fn() -> u64) -> u64 {
	let before = drops();
	// Far past any buffer the shaper asks for, so a counter that never moves fails.
	for sent in 1..=1_000_000 {
		from.send_to(&PAYLOAD, dest).unwrap();
		if drops() > before {
			return sent;
		}
	}
	panic!("the socket never overflowed");
}

/// Let the shaper run until `done`; a run that never gets there hits the test runner's limit.
async fn settle(done: impl Fn() -> bool) {
	while !done() {
		tokio::task::yield_now().await;
	}
}

/// Send one datagram through the client's flow, returning the address the flow sends from.
async fn open(client: &UdpSocket, target: &UdpSocket, shaper: &Shaper) -> SocketAddr {
	client.send_to(b"ping", shaper.addr()).unwrap();
	target.set_nonblocking(true).unwrap();
	let mut buf = [0; 4];
	loop {
		if let Ok((_, from)) = target.recv_from(&mut buf) {
			return from;
		}
		tokio::task::yield_now().await;
	}
}

#[tokio::test]
async fn the_listen_socket_is_sized_like_the_relays_and_counts_its_drops() {
	let target = UdpSocket::bind(LOCAL).unwrap();
	let shaper = Shaper::bind(setup(&target)).await.unwrap();
	let client = UdpSocket::bind(LOCAL).unwrap();
	assert_eq!(dropped(shaper.stats().up), 0);

	let sent = flood(&client, shaper.addr(), || dropped(shaper.stats().up));

	// The relay's own socket keeps exactly as much of the same flood, whatever this host grants.
	let relay = kuic_sock::bind::udp(kuic_sock::bind::Udp::new(LOCAL)).unwrap();
	for _ in 0..sent {
		client.send_to(&PAYLOAD, relay.local_addr().unwrap()).unwrap();
	}
	relay.set_nonblocking(true).unwrap();
	let mut buf = PAYLOAD;
	let kept = std::iter::from_fn(|| relay.recv_from(&mut buf).ok()).count() as u64;
	assert_eq!(
		kept,
		sent - 1,
		"the relay's socket and the shaper's hold different amounts"
	);

	// Every datagram is accounted for once, and none of the loss is the path's.
	let through = || shaper.stats().up.packets + dropped(shaper.stats().up);
	settle(|| through() == sent).await;
	let stats = shaper.stats();
	assert_eq!((stats.up.packets, dropped(stats.up)), (sent - 1, 1));
	assert_eq!((stats.up.lost, stats.up.overflowed), (0, 0));
	assert_eq!(dropped(stats.down), 0);
	assert!(stats.to_string().contains("1 dropped at the socket; down"), "{stats}");
	assert_eq!(serde_json::to_value(stats).unwrap()["up"]["socket_dropped"], 1);
}

#[tokio::test]
async fn a_flows_drops_count_down_and_outlive_its_rebind() {
	let target = UdpSocket::bind(LOCAL).unwrap();
	let mut setup = setup(&target);
	setup.up.steps = vec![Step {
		at: PHASE,
		rebind: true,
		..Default::default()
	}];
	let shaper = Shaper::bind(setup).await.unwrap();
	let client = UdpSocket::bind(LOCAL).unwrap();
	let down = || dropped(shaper.stats().down);

	let first = open(&client, &target, &shaper).await;
	let sent = flood(&target, first, down);
	assert_eq!(down(), 1);
	settle(|| shaper.stats().down.packets == sent - 1).await;

	// Between exchanges, so no real I/O races the paused clock's auto-advance.
	tokio::time::pause();
	tokio::time::advance(PHASE).await;
	tokio::time::resume();
	let second = open(&client, &target, &shaper).await;
	assert_ne!(first, second);
	assert_eq!(down(), 1, "the replaced socket's drops were lost");

	flood(&target, second, down);
	assert_eq!(down(), 2);
	assert_eq!(dropped(shaper.stats().up), 0);
}
