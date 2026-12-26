#![cfg(feature = "async")]

use crate::support;

use std::time::Duration;

use moq_net::{Version, session::Limits};
use support::harness::{MockConnectOptions, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn lite07() -> Version {
	"moq-lite-07".parse().unwrap()
}

async fn resolve(origin: &moq_net::origin::Producer) -> moq_net::broadcast::Consumer {
	kio::clock::timeout(TIMEOUT, origin.consume().follow("bcast", None).unwrap().available())
		.await
		.expect("announce timeout")
		.expect("routed")
		.unwrap()
}

/// Each listed track counts against the session's `tracks` cap: past it, the listing is
/// reset rather than held, and the session stays.
#[kio::test]
async fn a_listing_past_the_tracks_cap_is_reset() {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	const CAP: usize = 10;
	let _tracks: Vec<_> = (0..=CAP)
		.map(|i| broadcast.broadcast().create_track(format!("t{i}"), None).unwrap())
		.collect();
	broadcast.announce().unwrap();

	let mut limits = Limits::default();
	limits.tracks = CAP;
	let registry = moq_net::stats::Registry::new(Default::default());
	let subscriber = produce_origin(2);
	let mut options = MockConnectOptions::new(lite07());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(subscriber.clone());
	options.server_limits = Some(limits);
	options.server_stats = registry
		.tier(Default::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("")));
	let pair = connect_mock(options).await;

	let remote = resolve(&subscriber).await;
	let mut listing = remote.tracks().unwrap();
	// One track more than fits, so the peer never syncs. The reset may withdraw adds not yet
	// read, so only an upper bound holds.
	let mut added = 0;
	let end = loop {
		match listing.next().await {
			Ok(Some(moq_net::broadcast::TracksEvent::Added { .. })) => added += 1,
			event => break event.unwrap_err(),
		}
	};
	assert_eq!(registry.snapshot().sessions()[0].1.tracks_peak, CAP as u64);
	assert!(added <= CAP, "listed {added} tracks under a cap of {CAP}");
	assert!(matches!(end, moq_net::Error::TooManyRequests));

	assert!(
		kio::clock::timeout(Duration::from_millis(100), pair.server.closed())
			.await
			.is_err(),
		"the session closed"
	);
}

over_a_link!(a_listing_past_the_tracks_cap_is_reset);
