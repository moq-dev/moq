#![cfg(feature = "async")]

//! A broadcast nested under another's path is reached through its own claim, whichever
//! publisher's node id sorts first.
//!
//! A claim covers every path beneath its prefix, so the publisher of `src` also claims
//! `src/derived`, and refuses it. A stream answering a request for exactly `src/derived`
//! presents that covering claim at the request itself, beside the derivative's own claim.
//! A viewer ranks the two alike unless the presented claim says how much broader it is,
//! and the order the relay lists them in, by node id, then decides which one it asks, so the
//! same setup reaches the derivative on some runs and is refused on others.

use crate::support;
use support::AppendNext;

use std::time::Duration;

use moq_net::{Error, Prefix, Prefixes, StreamError, Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn lite07() -> Version {
	"moq-lite-07".parse().unwrap()
}

/// Have `to` pull everything `from` publishes.
async fn link(from: &origin::Producer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

/// Have `to` pull only what `from` publishes at or below `prefix`, as a viewer following
/// that one path asks.
async fn follow(from: &origin::Producer, to: &origin::Producer, prefix: &str) -> MockPair {
	let interest = Prefixes::from(Prefix::try_from(prefix).unwrap());
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.scope("", &interest).unwrap());
	connect_mock(options).await
}

/// Let every task settle. Time is paused, so this returns once the runtime is idle.
async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// Publish `path` on `node` with a `video` track whose one frame is `tag`.
fn publish(node: &origin::Producer, path: &str, tag: &'static str) -> (origin::Route, track::Producer) {
	let route = node.route(path, origin::RouteOptions::hidden()).unwrap();
	let track = route
		.broadcast()
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let group = track.append_next(tag.as_bytes().to_vec()).unwrap();
	group.finish().unwrap();
	route.announce().unwrap();
	(route, track)
}

/// The first frame of `video` at `path` through `viewer`.
async fn first(viewer: &origin::Producer, path: &str) -> String {
	let broadcast = viewer.consume().request(path, None).await.unwrap();
	let mut subscription = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung")
		.unwrap()
		.expect("the track ended before a group");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	String::from_utf8(frame.payload.to_vec()).unwrap()
}

/// A viewer behind a relay reaches the nested broadcast, not the broadcast above it, whether
/// the relay lists the claim above it first or last: equal claims rank the newest first, and
/// the relay lists them by node id.
#[kio::test]
async fn a_nested_broadcast_wins_over_the_claim_above_it() {
	for (source_hop, derived_hop) in [(10, 20), (20, 10)] {
		let relay = produce_origin(1);
		let source = produce_origin(source_hop);
		let derived = produce_origin(derived_hop);
		let viewer = produce_origin(2);

		let _published = [
			publish(&source, "src", "source"),
			publish(&derived, "src/derived", "derived"),
		];
		let _links = [
			link(&source, &relay).await,
			link(&derived, &relay).await,
			follow(&relay, &viewer, "src/derived").await,
		];
		settle().await;
		assert_eq!(
			first(&viewer, "src/derived").await,
			"derived",
			"source node {source_hop}, derivative node {derived_hop}"
		);
	}
}

/// Only `cam.hang` is published, and a viewer one or two relays away asks for a path nested
/// beneath it. The claim covers the path, so each relay forwards the request, but its publisher
/// has nothing there: it answers `NOT_FOUND`, which ends the reader at once on every stream
/// rather than wait at a relay for routes that never move.
#[kio::test]
async fn an_unserved_path_beneath_a_broadcast_is_not_found() {
	const NESTED: &str = "cam.hang/transcode.hang";
	fn absent<T>(res: moq_net::Result<T>) -> bool {
		matches!(res, Err(Error::Stream(StreamError::NotFound)))
	}
	for relays in [1, 2] {
		let publisher = produce_origin(10);
		let _published = publish(&publisher, "cam.hang", "source");
		let mut last = publisher;
		let mut links = Vec::new();
		for hop in 0..=relays {
			let next = produce_origin(20 + hop);
			links.push(link(&last, &next).await);
			last = next;
		}
		settle().await;

		// The path stays reachable optimistically: a claim asserts capability, not inventory.
		let request = async || last.consume().request(NESTED, None).await.unwrap();
		let answers = async {
			let track = request().await.track("video").unwrap();
			assert!(absent(track.info().await), "TRACK through {relays} relays");
			let subscription = request().await.track("video").unwrap().subscribe(None);
			let read = async { subscription.await?.recv_group().await };
			assert!(absent(read.await), "SUBSCRIBE through {relays} relays");
			let mut tracks = request().await.tracks().unwrap();
			let listed = loop {
				match tracks.next().await {
					Ok(Some(_)) => {}
					end => break end,
				}
			};
			assert!(absent(listed), "TRACKS through {relays} relays");
			let mut datagrams = request().await.datagrams("chat").unwrap();
			assert!(absent(datagrams.recv().await), "DATAGRAMS through {relays} relays");
		};
		kio::clock::timeout(Duration::from_secs(1), answers)
			.await
			.expect("an unserved path must not wait");
		// The broadcast above it serves on.
		assert_eq!(first(&last, "cam.hang").await, "source");
	}
}

/// A claim at the origin's root, exported through a handle rooted at `tenant`, covers all the
/// peer sees: at the peer's empty prefix it is no broader than the prefix is deep, so the peer
/// keeps the session.
#[kio::test]
async fn a_claim_above_a_rooted_export_keeps_the_session() {
	let relay = produce_origin(1);
	let source = produce_origin(10);
	let _published = publish(&source, "", "root");

	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(source.consume().scope("tenant", &Prefixes::all()).unwrap());
	options.client_subscribe = Some(relay.clone());
	let pair = connect_mock(options).await;
	settle().await;
	assert_eq!(pair.client_transport.close_reason(), None);
	assert_eq!(pair.server_transport.close_reason(), None);
}

/// The paths `node` lists now.
fn listed(node: &origin::Producer) -> Vec<String> {
	let mut routes = node.consume().routes();
	let mut seen = Vec::new();
	while let Some(event) = routes.try_next() {
		match event.kind {
			origin::RouteKind::Start | origin::RouteKind::Restart => seen.push(event.announce.prefix.to_string()),
			origin::RouteKind::End | origin::RouteKind::Offline => {
				seen.retain(|prefix| *prefix != event.announce.prefix.as_str())
			}
			_ => {}
		}
	}
	seen.sort();
	seen.dedup();
	seen
}

/// How the claim filed at `room` goes away while one of the same identity stays filed at
/// `room/a/b`.
#[derive(Clone, Copy, Debug)]
enum Upper {
	/// Its handle lets go of it.
	Ended,
	/// Another identity claims `room`.
	ClaimedOver,
	/// A broadcast is published at `room`.
	RoutedOver,
}

/// Two handles of one origin, scoped to `room` and `room/a/b`, claim `""` under one
/// identity, so the origin files it at both. Taking away the filing at `room` leaves the
/// independent one at `room/a/b` listed one and two hops away, and to a peer that connects
/// afterwards: only copies of the filing at `room` end with it.
async fn nested_filing_survives(upper: Upper) {
	let source = produce_origin(10);
	let relay = produce_origin(1);
	let viewer = produce_origin(2);
	let identity: moq_net::Identity = "nested".parse().unwrap();
	let options = || origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let scoped = |prefix: &str| {
		let prefixes = Prefixes::from(Prefix::try_from(prefix).unwrap());
		source.scope("", &prefixes).unwrap()
	};
	let mut above = Some(scoped("room").claim("", options()).unwrap());
	let beneath = scoped("room/a/b").claim("", options()).unwrap();
	let _links = [link(&source, &relay).await, link(&relay, &viewer).await];
	settle().await;
	let both = vec!["room".to_string(), "room/a/b".to_string()];
	assert_eq!(listed(&relay), both, "{upper:?}: one hop before");
	assert_eq!(listed(&viewer), both, "{upper:?}: two hops before");

	let mut _taken = None;
	let mut _routed = None;
	match upper {
		Upper::Ended => above = None,
		Upper::ClaimedOver => _taken = Some(source.claim("room", origin::RouteOptions::default()).unwrap()),
		Upper::RoutedOver => _routed = Some(publish(&source, "room", "other")),
	}
	settle().await;
	let expected = match upper {
		Upper::Ended => vec!["room/a/b".to_string()],
		_ => both,
	};
	assert_eq!(listed(&source), expected, "{upper:?}: the origin");
	assert_eq!(listed(&relay), expected, "{upper:?}: one hop");
	assert_eq!(listed(&viewer), expected, "{upper:?}: two hops");
	let late = produce_origin(3);
	let _late = link(&relay, &late).await;
	settle().await;
	assert_eq!(listed(&late), expected, "{upper:?}: a peer connecting later");

	if let Upper::Ended = upper {
		// Still reachable through its own filing, at every hop.
		let served = moq_net::broadcast::Info::new().produce();
		let track = served
			.create_track(
				"video",
				track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		track.append_next(b"beneath".to_vec()).unwrap().finish().unwrap();
		let serve = Box::pin(async {
			while let Some(request) = beneath.requested().await {
				assert_eq!(request.path().as_str(), "room/a/b");
				request.serve(&served);
			}
		});
		let read = Box::pin(async {
			for (node, hop) in [(&relay, "one hop"), (&viewer, "two hops"), (&late, "a later peer")] {
				assert_eq!(first(node, "room/a/b").await, "beneath", "{upper:?}: read {hop} away");
			}
		});
		match futures_util::future::select(serve, read).await {
			futures_util::future::Either::Left(_) => panic!("the claim closed"),
			futures_util::future::Either::Right(_) => {}
		}
	}
	drop((above, beneath));
}

#[kio::test]
async fn a_nested_filing_survives_the_end_of_the_one_above() {
	nested_filing_survives(Upper::Ended).await;
}

#[kio::test]
async fn a_nested_filing_survives_another_claim_above() {
	nested_filing_survives(Upper::ClaimedOver).await;
}

#[kio::test]
async fn a_nested_filing_survives_a_broadcast_above() {
	nested_filing_survives(Upper::RoutedOver).await;
}

/// A viewer following `room/a/b` is shown the claim at `room` presented there: with no
/// filing at `room/a/b` of its own, that copy ends with the claim.
#[kio::test]
async fn a_presented_copy_ends_with_the_claim_above() {
	let source = produce_origin(10);
	let relay = produce_origin(1);
	let viewer = produce_origin(2);
	let options = || origin::RouteOptions::default().with_identity("nested".parse().unwrap(), 0);
	let prefixes = Prefixes::from(Prefix::try_from("room").unwrap());
	let above = source.scope("", &prefixes).unwrap().claim("", options()).unwrap();
	let _links = [link(&source, &relay).await, follow(&relay, &viewer, "room/a/b").await];
	settle().await;
	assert_eq!(listed(&viewer), vec!["room/a/b".to_string()], "presented");

	drop(above);
	settle().await;
	assert_eq!(listed(&relay), Vec::<String>::new(), "one hop");
	assert_eq!(listed(&viewer), Vec::<String>::new(), "the presented copy");
}

over_a_link!(
	a_claim_above_a_rooted_export_keeps_the_session,
	a_nested_broadcast_wins_over_the_claim_above_it,
	a_nested_filing_survives_a_broadcast_above,
	a_nested_filing_survives_another_claim_above,
	a_nested_filing_survives_the_end_of_the_one_above,
	a_presented_copy_ends_with_the_claim_above,
	an_unserved_path_beneath_a_broadcast_is_not_found,
);
