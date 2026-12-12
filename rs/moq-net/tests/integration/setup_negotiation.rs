#![cfg(feature = "async")]

//! A transport that negotiated no version ALPN, such as WebTransport in a browser that cannot
//! offer subprotocols, negotiates the version in SETUP instead.

use crate::support::{
	harness::{now, spawn},
	mock::create_mock_session_pair,
};
use moq_net::{Session, Version, Versions, origin};

fn origin() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(Default::default());
	spawn(driver);
	origin
}

/// Dial `client` against `server` with no ALPN, the client discovering what `upstream` serves.
async fn dial(
	client: Versions,
	server: Versions,
	upstream: &origin::Producer,
	downstream: &origin::Producer,
) -> (moq_net::Result<Session>, moq_net::Result<Session>) {
	let (dial, serve) = create_mock_session_pair(Default::default());
	futures::join!(
		async {
			let (session, driver) = moq_net::Client::new()
				.with_versions(client)
				.with_subscriber(downstream.clone())
				.connect(now(), dial)
				.await?;
			spawn(driver);
			Ok(session)
		},
		async {
			let (session, driver) = moq_net::Server::new()
				.with_versions(server)
				.with_publisher(upstream.consume())
				.accept(now(), serve)
				.await?;
			spawn(driver);
			Ok(session)
		},
	)
}

#[kio::test]
async fn every_lite_version_negotiates_in_setup() {
	for name in [
		"moq-lite-08-wip",
		"moq-lite-07",
		"moq-lite-06",
		"moq-lite-05",
		"moq-lite-04",
		"moq-lite-03",
	] {
		let version: Version = name.parse().unwrap();
		let versions: Versions = vec![version, "moq-lite-02".parse().unwrap()].into();
		let (upstream, downstream) = (origin(), origin());
		let broadcast = upstream.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();

		let (client, server) = dial(versions.clone(), versions, &upstream, &downstream).await;
		let sessions = [client.unwrap(), server.unwrap()];
		for session in &sessions {
			assert_eq!(session.version(), version, "{name}");
		}
		// The session runs on the selected version, not on the SETUP stream.
		crate::support::announced(&downstream.consume(), "room").await;
	}
}

/// A work-in-progress version is negotiated only where both sides name it.
#[kio::test]
async fn wip_version_is_opt_in() {
	let wip: Version = "moq-lite-08-wip".parse().unwrap();
	let mut opted: Vec<Version> = vec![wip];
	opted.extend(Versions::default().iter().copied());

	// The server offers it, but a default client does not.
	let (upstream, downstream) = (origin(), origin());
	let (client, server) = dial(Versions::default(), opted.clone().into(), &upstream, &downstream).await;
	let newest = *Versions::default().iter().next().unwrap();
	assert_eq!(client.unwrap().version(), newest);
	assert_eq!(server.unwrap().version(), newest);

	// A client that offers only the wip version is refused by a default server.
	let (upstream, downstream) = (origin(), origin());
	let (client, server) = dial(wip.into(), Versions::default(), &upstream, &downstream).await;
	assert!(matches!(server, Err(moq_net::Error::Version)), "{:?}", server.err());
	assert!(client.is_err());

	// Both naming it negotiate it.
	let (upstream, downstream) = (origin(), origin());
	let (client, server) = dial(opted.clone().into(), opted.into(), &upstream, &downstream).await;
	assert_eq!(client.unwrap().version(), wip);
	assert_eq!(server.unwrap().version(), wip);
}

#[kio::test]
async fn disjoint_versions_are_refused() {
	let (upstream, downstream) = (origin(), origin());
	let (client, server) = dial(
		"moq-lite-06".parse::<Version>().unwrap().into(),
		"moq-lite-07".parse::<Version>().unwrap().into(),
		&upstream,
		&downstream,
	)
	.await;
	assert!(matches!(server, Err(moq_net::Error::Version)), "{:?}", server.err());
	assert!(client.is_err());
}
