#![cfg(feature = "async")]

//! A path's depth is judged where it is rooted, and one too deep there is left out alone.

use crate::support;

use std::time::Duration;

use futures::FutureExt;
use moq_net::{Path, Prefixes, Version, origin};
use support::harness::{MockConnectOptions, MockPair, connect_mock, peer};

const VERSIONS: [&str; 4] = ["moq-lite-05", "moq-lite-06", "moq-lite-07", "moq-transport-22"];

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn publish(origin: &origin::Producer, path: &str) -> origin::Route {
	origin.route(path, origin::RouteOptions::default()).unwrap()
}

/// Have `to` read `from` through a session.
async fn link(version: Version, from: origin::Consumer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from);
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// The prefixes `consumer` lists now.
async fn listed(consumer: origin::Consumer) -> Vec<String> {
	let mut routes = consumer.routes();
	let mut listed = Vec::new();
	while let Ok(event) = kio::clock::timeout(Duration::from_secs(1), routes.next()).await {
		listed.push(event.expect("the listing ended").announce.prefix.to_string());
	}
	listed.sort();
	listed
}

/// `pair` is still connected.
#[track_caller]
fn open(pair: &MockPair, what: &str) {
	let closed = (pair.client.closed().now_or_never(), pair.server.closed().now_or_never());
	assert!(matches!(closed, (None, None)), "{what} closed: {closed:?}");
}

/// Paths a session can only just name `depth` deep: by their segments, and by every `/`, escaped
/// or not.
fn deepest(depth: usize) -> [String; 2] {
	let escaped = vec![r"d\/d"; depth / 2].join("/");
	let escaped = match depth % 2 {
		0 => escaped,
		_ => format!("{escaped}/d"),
	};
	[vec!["d"; depth].join("/"), escaped]
}

/// Beneath the root of the session that carries it.
#[kio::test]
async fn a_claim_too_deep_beneath_the_session_root_is_refused_alone() {
	for version in VERSIONS {
		let source = produce_origin(1);
		let relay = produce_origin(2);
		let viewer = produce_origin(3);
		let other = produce_origin(4);
		let downstream = link(version.parse().unwrap(), relay.consume(), &viewer).await;
		let cluster = peer(version.parse().unwrap(), &relay, &other).await;
		let rooted = relay.scope("t", &Prefixes::all()).unwrap();
		let upstream = link(version.parse().unwrap(), source.consume(), &rooted).await;
		settle().await;

		let _deep = deepest(Path::MAX_PARTS).map(|path| publish(&source, &path));
		let _shallow = publish(&source, "cam");
		settle().await;
		open(&upstream, version);
		open(&downstream, version);
		open(&cluster, version);
		assert_eq!(listed(viewer.consume()).await, ["t/cam"], "{version}");
		assert_eq!(listed(other.consume()).await, ["t/cam"], "{version}");
	}
}

/// Beneath the mount point a reader names it by.
#[kio::test]
async fn a_claim_too_deep_beneath_a_mount_point_is_left_out_alone() {
	for version in VERSIONS {
		let source = produce_origin(1);
		let viewer = produce_origin(2);
		let mounted = source.mount("m/n", "t").unwrap().consume();
		let session = link(version.parse().unwrap(), mounted, &viewer).await;
		settle().await;

		let deep = deepest(Path::MAX_PARTS - 1).map(|path| format!("t/{path}"));
		let _deep = deep.each_ref().map(|path| publish(&source, path));
		let _shallow = publish(&source, "t/cam");
		settle().await;
		open(&session, version);
		let mut expected = vec!["m/n/cam".to_string(), "t/cam".to_string()];
		expected.extend(deep);
		expected.sort();
		assert_eq!(listed(viewer.consume()).await, expected, "{version}");
	}
}

over_a_link!(
	a_claim_too_deep_beneath_a_mount_point_is_left_out_alone,
	a_claim_too_deep_beneath_the_session_root_is_refused_alone,
);
