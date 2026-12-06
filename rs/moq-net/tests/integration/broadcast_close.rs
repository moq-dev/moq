#![cfg(feature = "async")]

//! `broadcast::Producer::close()` ends a broadcast the same way for a local consumer
//! and a remote one: the handle closes, every new track lookup answers
//! [`StreamError::Unroutable`](moq_net::StreamError::Unroutable), a fresh request for the path
//! answers the same, and the broadcast can never be announced again.

use crate::support;

use std::time::Duration;

use moq_net::{Error, Version};
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Close a published broadcast and check what `reader`'s origin answers afterwards.
async fn close_then_lookup(publisher: moq_net::origin::Producer, reader: moq_net::origin::Producer) {
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let _track = broadcast.broadcast().create_track("video", None).unwrap();
	broadcast.announce().unwrap();

	let consumer = reader.consume();
	let handle = kio::clock::timeout(TIMEOUT, consumer.follow("bcast", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	handle.track("video").expect("a live broadcast serves its track");

	broadcast.broadcast().close();

	kio::clock::timeout(TIMEOUT, handle.closed())
		.await
		.expect("the handle never closed");
	assert!(matches!(
		handle.track("video"),
		Err(Error::Stream(moq_net::StreamError::Unroutable))
	));
	assert!(matches!(
		handle.track("audio"),
		Err(Error::Stream(moq_net::StreamError::Unroutable))
	));
	assert!(matches!(
		consumer.request("bcast", None).await,
		Err(Error::Stream(moq_net::StreamError::Unroutable))
	));
	assert!(matches!(broadcast.announce(), Err(Error::Closed)));
}

#[kio::test]
async fn close_ends_a_local_consumer() {
	let origin = produce_origin(1);
	close_then_lookup(origin.clone(), origin).await;
}

#[kio::test]
async fn close_ends_a_remote_consumer() {
	for version in ["moq-lite-05", "moq-transport-18"] {
		let publisher = produce_origin(1);
		let subscriber = produce_origin(2);
		let mut options = MockConnectOptions::new(version.parse::<Version>().unwrap());
		options.server_publish = Some(publisher.consume());
		options.client_subscribe = Some(subscriber.clone());
		let _pair = connect_mock(options).await;

		close_then_lookup(publisher, subscriber).await;
	}
}
