//! Chat fan-out through a relay over the in-memory transport: one publisher session into
//! a relay origin and one viewer session out of it per subscriber, all on one thread. Each
//! cycle writes one 64-byte group that every viewer receives and reads.
//!
//! Usage: `fanout-session VIEWERS CYCLES [VERSION]`. Every session runs on this thread's
//! runtime and the memory transport has no sockets or clock waits, so the retired
//! instructions, less a run of zero cycles, are the per-group cost whatever the host does.
use std::hint::black_box;

use bytes::Bytes;
use moq_net::{Client, Server, Timestamp, Version, cache, origin, track, transport::memory};

/// An origin whose cache holds what the model scenario's does, so neither the relay's nor a
/// viewer's grows with the groups a run delivers. A relay `proxy`s: on lite-07 an origin
/// that doesn't sends its peers only its own claims, so the viewers would never be told of
/// the publisher's broadcast and setup would hang.
fn origin(proxy: bool) -> origin::Producer {
	let mut config = origin::Config::default();
	config.proxy = proxy;
	config.pool = cache::Pool::new(cache::Config::default().with_capacity(64 * 1024));
	let (producer, driver) = origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	producer
}

/// Start a group holding `payload`, through whichever write API this revision's moq-net has.
fn append(track: &track::Producer, at: Timestamp, payload: Bytes) -> moq_net::group::Producer {
	#[cfg(feature = "write-split")]
	{
		let mut group = track.append_group(at).unwrap();
		group.write_frame(at, payload).unwrap();
		group
	}
	#[cfg(feature = "write-pair")]
	{
		track.append_group(at, payload).unwrap()
	}
	#[cfg(not(any(feature = "write-split", feature = "write-pair")))]
	{
		track.append_group(moq_net::frame::Frame::new(at, payload)).unwrap()
	}
}

/// Connect `client` to `server` over one in-memory pair, returning both sessions.
async fn link(version: Version, client: Client, server: Server) -> (moq_net::Session, moq_net::Session) {
	let mut config = memory::Config::default();
	config.protocol = Some(version.alpn().to_string());
	let (near, far) = memory::pair(config);
	// Each driver runs as soon as its handshake resolves: a newer draft's accept waits on
	// the client's SETUP, which only its driver sends.
	futures_util::future::join(
		async {
			let (session, driver) = client.connect(kio::clock::now(), near).await.expect("client handshake");
			tokio::spawn(moq_net::clock::run(driver));
			session
		},
		async {
			let (session, driver) = server.accept(kio::clock::now(), far).await.expect("server handshake");
			tokio::spawn(moq_net::clock::run(driver));
			session
		}
	).await
}

fn main() {
	let mut args = std::env::args().skip(1);
	let viewers: u64 = args.next().unwrap().parse().unwrap();
	let cycles: usize = args.next().unwrap().parse().unwrap();
	let version: Version = args.next().as_deref().unwrap_or("moq-lite-06").parse().unwrap();
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_time()
		.build()
		.unwrap();
	runtime.block_on(async move {
		let relay = origin(true);
		let publisher = origin(false);
		let ingest = link(
			version,
			Client::new()
				.with_versions(version.into())
				.with_publisher(publisher.consume()),
			Server::new()
				.with_versions(version.into())
				.with_subscriber(relay.clone()),
		)
		.await;
		let broadcast = publisher.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let mut track = broadcast.broadcast().create_track("chat", info).unwrap();
		broadcast.announce().unwrap();

		let mut audience = Vec::new();
		for _ in 0..viewers {
			let local = origin(false);
			let sessions = link(
				version,
				Client::new()
					.with_versions(version.into())
					.with_subscriber(local.clone()),
				Server::new()
					.with_versions(version.into())
					.with_publisher(relay.consume()),
			)
			.await;
			let remote = local
				.consume()
				.follow("room", None)
				.unwrap()
				.available()
				.await
				.expect("broadcast resolves")
				.expect("the room is online");
			let subscriber = remote.track("chat").unwrap().subscribe(None).await.expect("subscribe");
			audience.push((sessions, local, subscriber));
		}
		while track.subscription_changed().await.expect("track open").is_none() {}

		let payload = Bytes::from(vec![0; 64]);
		// Past the first groups' one-time work, so the zero-cycle run shares it.
		for start in 0..(16 + cycles) as u64 {
			let at = Timestamp::from_millis(start).unwrap();
			let group = append(&track, at, payload.clone());
			group.finish().unwrap();
			for (_, _, subscriber) in &mut audience {
				let mut group = subscriber.recv_group().await.unwrap().expect("a group");
				black_box(group.read_frame().await.unwrap().expect("a frame"));
			}
		}
		// Left standing: their teardown grows with what they delivered, which the zero-cycle
		// run would not subtract.
		std::mem::forget((ingest, audience, broadcast, relay, publisher));
	});
	std::process::exit(0);
}
