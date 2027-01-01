//! A track published over two connections at once, a primary and a backup relay, on kio's
//! simulator with each uplink a bufferbloated bottleneck: the encoder follows the lowest grant
//! among the connections reading it, and losing the primary hands it the backup's instead of
//! stranding it at the primary's last.

use std::{net::SocketAddr, time::Duration};

use moq_net::bandwidth::{Allocator, Consumer, Rate};
use moq_net::frame::Frame;
use moq_net::{Timescale, Timestamp, Version, track};
use moq_tokio::quic::driver::{
	self,
	sim::{Bottleneck, Link, Network, Path},
};
use moq_tokio::quic::web;

use super::sim::{endpoint, origin_producer, spawn, tls};

const PUBLISHER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)), 4433);
const PRIMARY: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1)), 443);
const BACKUP: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 3)), 443);

/// The encoder's frame interval.
const INTERVAL: Duration = Duration::from_millis(50);
/// The most the encoder can send, well above either uplink so the estimates set the rate.
const CEILING: Rate = Rate::from_mbps(20);
/// How often each side probes a quiet peer, and how long until it gives up on one.
const PROBE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(10);

/// The share of a probing connection left for the encoder.
fn budget(estimate: Rate) -> Rate {
	let bps = estimate.as_bps();
	Rate::from_bps(bps - bps.div_ceil(5))
}

/// An uplink serving `bytes_per_second` behind a full second of queue, so the sender fills it
/// long before anything drops: bufferbloat.
fn bloated(bytes_per_second: u64) -> Path {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::new(bytes_per_second, bytes_per_second as u32, false));
	Path {
		latency: Duration::from_millis(20),
		link,
	}
}

/// A link whose queue holds one packet and serves almost nothing, as a bufferbloated path
/// does once it fills for good.
fn collapsed() -> Path {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::timed(1, Duration::from_millis(200)));
	Path {
		latency: Duration::from_millis(20),
		link,
	}
}

#[test]
fn losing_the_primary_hands_over_the_backup() {
	for version in ["moq-lite-06", "moq-transport-22"] {
		let version: Version = version.parse().unwrap();
		kio::clock::sim::run(async move {
			kio::clock::timeout(Duration::from_secs(120), failover(version))
				.await
				.unwrap_or_else(|_| panic!("{version}: the failover never settled"));
		});
	}
}

async fn failover(version: Version) {
	let network = Network::new(5);
	// The primary's uplink is the slower, so it sets the rate while both read, and an encoder
	// left holding its grant would never use the backup's room.
	network.path(PUBLISHER, PRIMARY, |path| *path = bloated(250_000));
	network.path(PUBLISHER, BACKUP, |path| *path = bloated(500_000));
	for relay in [PRIMARY, BACKUP] {
		network.path(relay, PUBLISHER, |path| path.latency = Duration::from_millis(20));
	}

	let (mut server_config, mut client_config) = tls(version.alpn());
	for transport in [&mut server_config.transport, &mut client_config.transport] {
		transport.idle_timeout = Some(IDLE);
		transport.limits.ping_interval = Some(PROBE);
	}
	let publisher = origin_producer();
	let broadcast = publisher
		.route("live", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let source = broadcast
		.broadcast()
		.create_track(
			"video",
			track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None),
		)
		.unwrap();
	broadcast.announce().unwrap();

	let client = driver::endpoint::Endpoint::new(endpoint(5, 2), network.bind(PUBLISHER)).unwrap();
	let mut relays = Vec::new();
	let mut sessions = Vec::new();
	for (host, relay) in [(1, PRIMARY), (3, BACKUP)] {
		let server = driver::endpoint::Endpoint::new(
			endpoint(5, host).with_server(server_config.clone()),
			network.bind(relay),
		)
		.unwrap();
		let origin = origin_producer();
		let accept = async {
			let conn = server.accept().await.unwrap().accept().unwrap().await.unwrap();
			let (session, driver) = moq_net::Server::new()
				.with_versions(version.into())
				.with_subscriber(origin.clone())
				.accept(kio::clock::now(), web::Session::raw(conn))
				.await
				.unwrap();
			spawn(driver);
			session
		};
		let connect = async {
			let conn = client
				.connect(&client_config, relay, "localhost")
				.unwrap()
				.await
				.unwrap();
			let (session, driver) = moq_net::Client::new()
				.with_versions(version.into())
				.with_publisher(publisher.consume())
				.connect(kio::clock::now(), web::Session::raw(conn))
				.await
				.unwrap();
			spawn(driver);
			session
		};
		let (relay_session, session) = futures_util::future::join(accept, connect).await;
		relays.push((server, origin, relay_session));
		sessions.push(session);
	}
	let (primary, backup) = (&sessions[0], &sessions[1]);

	// A viewer on each relay, which subscribes the track over that relay's connection.
	let mut viewers = Vec::new();
	for (_, origin, _) in &relays {
		viewers.push(subscribe(origin).await);
	}

	// The encoder follows the lowest grant among the publisher's connections.
	let allocator = Allocator::lowest([primary.allocator(), backup.allocator()]);
	let reservation = allocator.reserve(&source.demand(), CEILING);
	let rate = reservation.consume();
	let encode = encoder(source.clone(), rate.clone());

	let check = async {
		let primary_estimate = primary.send_bandwidth().expect("the simulator estimates");
		let backup_estimate = backup.send_bandwidth().expect("the simulator estimates");
		let mut rate = rate.clone();

		// Both relays read it: the primary's slower uplink sets the rate.
		kio::clock::sleep(Duration::from_secs(5)).await;
		let (low, high) = (primary_estimate.peek().unwrap(), backup_estimate.peek().unwrap());
		assert!(
			low < high,
			"{version}: the primary's uplink is the slower: {low:?} vs {high:?}"
		);
		assert_eq!(
			rate.peek(),
			Some(budget(low)),
			"{version}: the lowest reading connection sets the rate"
		);

		// The primary's viewer leaves, so its relay stops reading: its connection no longer
		// holds the encoder back, though it is still up. The primary's estimate keeps moving a
		// little, so the rate is compared with its current one, not the reading above.
		drop(viewers.remove(0));
		let raised = settle(&mut rate, |rate| Some(rate) > primary_estimate.peek().map(budget)).await;
		assert_eq!(
			Some(raised),
			backup_estimate.peek().map(budget),
			"{version}: only the backup reads it"
		);

		// A viewer returns, and the primary sets the rate again.
		viewers.insert(0, subscribe(&relays[0].1).await);
		settle(&mut rate, |rate| Some(rate) <= primary_estimate.peek().map(budget)).await;

		// Then the primary is lost for good: its path fills and never drains, so its session
		// times out and its relay's subscription ends with it. The encoder is handed the
		// backup's grant rather than holding the primary's last.
		for (from, to) in [(PUBLISHER, PRIMARY), (PRIMARY, PUBLISHER)] {
			network.path(from, to, |path| *path = collapsed());
		}
		primary.closed().await;
		let recovered = settle(&mut rate, |rate| rate > budget(low)).await;
		assert_eq!(
			Some(recovered),
			backup_estimate.peek().map(budget),
			"{version}: following the backup"
		);
	};

	tokio::select! {
		biased;
		() = check => {},
		() = encode => panic!("{version}: the encoder stopped"),
	}
}

/// A viewer on a relay, which subscribes the track over that relay's connection. Holding the
/// subscription is the demand; the test reads none of it, since only the subscription matters.
async fn subscribe(origin: &moq_net::origin::Producer) -> track::Subscriber {
	let remote = origin.consume().request("live", None).await.unwrap();
	remote.track("video").unwrap().subscribe(None).await.unwrap()
}

/// Wait for the rate to report a value `until` accepts, returning it.
async fn settle(rate: &mut Consumer, until: impl Fn(Rate) -> bool) -> Rate {
	loop {
		if let Some(current) = rate.peek()
			&& until(current)
		{
			return current;
		}
		rate.changed().await.expect("the rate stays open while the backup does");
	}
}

/// Write one group per [`INTERVAL`], sized to the rate it is granted, as an encoder that
/// follows its reservation does.
async fn encoder(source: track::Producer, rate: Consumer) {
	let mut sequence = 0u64;
	loop {
		let bps = rate.peek().unwrap_or(Rate::from_kbps(500));
		let bytes = (bps.as_bps() as u128 * INTERVAL.as_millis() / 8_000) as usize;
		let timestamp = Timestamp::from_millis(sequence * INTERVAL.as_millis() as u64).unwrap();
		let group = source
			.append_group(Frame::new(timestamp, vec![0; bytes.max(1)]))
			.unwrap();
		group.finish().unwrap();
		sequence += 1;
		kio::clock::sleep(INTERVAL).await;
	}
}
