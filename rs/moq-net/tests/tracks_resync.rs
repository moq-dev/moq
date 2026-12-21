#![cfg(feature = "async")]

use std::{num::NonZeroU64, time::Duration};

use moq_net::{
	Client, Server, Session, Version,
	broadcast::{Tracks, TracksEvent, TracksOptions},
	origin,
};

const TIMEOUT: Duration = Duration::from_secs(10);

fn produce(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	kio::clock::sim::spawn(moq_net::clock::run(driver));
	producer
}

async fn connect(publisher: &origin::Producer, subscriber: &origin::Producer) -> (Session, Session) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let (client, server) = moq_net::transport::memory::pair({
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		config
	});
	let dial = Client::new()
		.with_versions(version.into())
		.with_publisher(publisher.consume());
	let serve = Server::new()
		.with_versions(version.into())
		.with_subscriber(subscriber.clone());
	futures::join!(
		async {
			let (session, driver) = dial.connect(kio::clock::now(), client).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = serve.accept(kio::clock::now(), server).await.unwrap();
			drop(kio::clock::sim::spawn(moq_net::clock::run(driver)));
			session
		},
	)
}

async fn next(reader: &mut Tracks) -> TracksEvent {
	kio::clock::timeout(TIMEOUT, reader.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap()
}

#[kio::test]
async fn unchanged_listing_resyncs_across_two_hops() {
	let publisher = produce(1);
	let relay = produce(2);
	let subscriber = produce(3);
	let source = publisher.route("bcast", origin::RouteOptions::default()).unwrap();
	let lister = source.broadcast().requests().lister().unwrap();
	let _stable = source.broadcast().create_track("stable", None).unwrap();
	lister.synced();

	let _links = [connect(&publisher, &relay).await, connect(&relay, &subscriber).await];
	let broadcast = subscriber
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut options = TracksOptions::default();
	options.resync = true;
	let mut tracks = broadcast.tracks_with(options).unwrap();
	assert!(matches!(next(&mut tracks).await, TracksEvent::Added { name, .. } if &*name == "stable"));
	assert!(matches!(next(&mut tracks).await, TracksEvent::Synced));

	lister.abort(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
	assert!(matches!(next(&mut tracks).await, TracksEvent::Incomplete));
	source.set_cost(2).unwrap();
	lister.synced();
	assert!(matches!(next(&mut tracks).await, TracksEvent::Synced));
}
