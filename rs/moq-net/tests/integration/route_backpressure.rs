#![cfg(feature = "async")]

//! A relay-to-relay route stream that falls behind under announce churn stays open.
//!
//! Relay `A` peers with relay `B` over moq-lite-07 with a small stream buffer, and `B`'s
//! driver is gated, as a peer whose process is starved: it stops reading, so `A`'s
//! Announce Stream backs up. `A` keeps announcing and withdrawing broadcasts. What `A`
//! has yet to send stays as large as its table, not its churn, so the link stays open
//! and `B` converges on `A`'s table once it reads again. A peer that never reads again
//! is still cut off once it stalls.

use crate::{mesh_withdraw::produce_origin, support};

use std::{collections::BTreeSet, time::Duration};

use moq_net::{Path, Version, origin, stats};
use support::harness::{MockConnectOptions, MockPair, connect_mock};
use support::{Kind, drain, watch};

/// Broadcasts that stay announced throughout.
const STABLE: usize = 20;
/// Broadcasts announced and withdrawn each round while `B` reads nothing.
const CHURN: usize = 600;
const ROUNDS: usize = 3;
/// Short enough per step that every round fits well inside the stall timeout.
const STEP: Duration = Duration::from_millis(500);

/// Peer `a` (client) with `b` (server) as moq-relay's cluster does, gating `b`'s driver.
async fn peer(a: &origin::Producer, b: &origin::Producer, gate: &kio::Producer<bool>) -> MockPair {
	counted_peer(a, b, gate, Default::default()).await
}

/// [`peer`], counting `a`'s side under `stats`.
async fn counted_peer(
	a: &origin::Producer,
	b: &origin::Producer,
	gate: &kio::Producer<bool>,
	stats: stats::Session,
) -> MockPair {
	let a = a.clone().with_link(origin::Link::Peer);
	let b = b.clone().with_link(origin::Link::Peer);
	let mut options = MockConnectOptions::new("moq-lite-07".parse::<Version>().unwrap());
	// A few claims' worth, so the churn backs the stream up at once.
	options.transport.stream_buffer = 4096;
	options.client_publish = Some(a.consume().with_hidden(true));
	options.client_subscribe = Some(a);
	options.server_publish = Some(b.consume().with_hidden(true));
	options.server_subscribe = Some(b);
	options.server_gate = Some(gate.consume());
	options.client_stats = stats;
	connect_mock(options).await
}

fn announce(origin: &origin::Producer, path: String) -> origin::Route {
	let broadcast = origin.route(path, origin::RouteOptions::hidden()).unwrap();
	broadcast.announce().unwrap();
	broadcast
}

/// Announce and withdraw `CHURN` broadcasts `ROUNDS` times while `B` reads nothing.
async fn churn(a: &origin::Producer, pair: &MockPair) {
	let blocked = pair.client_transport.blocked_writes();
	for _ in 0..ROUNDS {
		let churn: Vec<_> = (0..CHURN).map(|i| announce(a, format!("churn/{i}"))).collect();
		kio::clock::sleep(STEP).await;
		drop(churn);
		kio::clock::sleep(STEP).await;
	}
	assert!(
		pair.client_transport.blocked_writes() > blocked,
		"the churn backed `A`'s stream up"
	);
}

#[kio::test]
async fn a_backpressured_routing_link_stays_open_and_converges() {
	let [a, b] = [1, 2].map(produce_origin);
	let gate = kio::Producer::new(true);
	let pair = peer(&a, &b, &gate).await;
	let mut watched = watch(b.consume().routes());

	let _stable: Vec<_> = (0..STABLE).map(|i| announce(&a, format!("stable/{i}"))).collect();
	kio::clock::sim::idle().await;
	assert_eq!(drain(&mut watched).len(), STABLE);

	*gate.write().ok().unwrap() = false;
	churn(&a, &pair).await;
	let _kept: Vec<_> = (0..STABLE).map(|i| announce(&a, format!("kept/{i}"))).collect();
	kio::clock::sleep(STEP).await;
	assert_eq!(pair.client_transport.close_reason(), None, "`A` kept the link open");

	*gate.write().ok().unwrap() = true;
	kio::clock::sim::idle().await;
	assert_eq!(pair.client_transport.close_reason(), None, "the link stays open");

	// `B` converged on `A`'s table: each kept broadcast started, and no churned one is left.
	let updates = drain(&mut watched);
	let mut started = BTreeSet::new();
	for (prefix, kinds) in &updates {
		assert!(!prefix.starts_with("stable/"), "{prefix}: {kinds:?}");
		match prefix.starts_with("kept/") {
			true => {
				assert_eq!(kinds.as_slice(), [Kind::Start], "{prefix}");
				started.insert(prefix.clone());
			}
			// Whatever `B` saw of the churn, it ends withdrawn.
			false => assert_eq!(kinds.last(), Some(&Kind::End), "{prefix}: {kinds:?}"),
		}
	}
	assert_eq!(started.len(), STABLE);
	// What `A` sent once `B` read again was a delta of its table, not every churned change:
	// at most the round it was writing when `B` stopped reading, where a log would replay
	// every round's start and end of each churned broadcast.
	let churned: usize = (updates.iter())
		.filter(|(prefix, _)| prefix.starts_with("churn/"))
		.map(|(_, kinds)| kinds.len())
		.sum();
	assert!(churned <= 2 * CHURN, "{churned} churned updates reached `B`");
}

#[kio::test]
async fn a_silent_routing_peer_still_stalls_out() {
	let [a, b] = [1, 2].map(produce_origin);
	let gate = kio::Producer::new(true);
	let registry = stats::Registry::new(stats::Config::new());
	let session = (registry.tier(stats::Tier::default())).session(stats::SessionInfo::new(Path::from_static("b")));
	let pair = counted_peer(&a, &b, &gate, session).await;
	kio::clock::sim::idle().await;

	*gate.write().ok().unwrap() = false;
	churn(&a, &pair).await;
	assert_eq!(pair.client_transport.close_reason(), None);
	kio::clock::sleep(Duration::from_secs(15)).await;
	let (_, reason) = pair
		.client_transport
		.close_reason()
		.expect("`A` closed the stalled link");
	assert!(reason.to_lowercase().ends_with("stream stalled"), "{reason}");
	let mut report = stats::Report::default();
	registry.report(&mut report, moq_net::clock::Instant::now());
	let closed = report.sessions[0].presence.routes.closed;
	assert_eq!((closed.stalled, closed.total()), (1, 1), "{closed:?}");
}

over_a_link!(
	a_backpressured_routing_link_stays_open_and_converges,
	a_silent_routing_peer_still_stalls_out,
);
