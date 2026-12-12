#![cfg(feature = "async")]

//! A session answered through, or feeding, a handle limited to exact `room` carries `room` on
//! every version, never the broadcasts beneath it, and a reader past the session cannot reach
//! them.

use crate::support;
use support::AppendNext;

use std::time::Duration;

use moq_net::{Path, Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TEST_TIMEOUT: Duration = Duration::from_secs(600);

const PUBLISHED: [&str; 3] = ["room", "room/private", "room2"];

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// Publish a broadcast at `path` whose `video` track carries the path.
fn publish(origin: &origin::Producer, path: &str) -> (origin::Route, track::Producer) {
	let route = origin.route(path, origin::RouteOptions::default()).unwrap();
	let track = route
		.broadcast()
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let group = track.append_next(path.as_bytes().to_vec()).unwrap();
	group.finish().unwrap();
	(route, track)
}

fn room() -> Vec<Path> {
	vec![Path::new("room").unwrap()]
}

/// Have `to` read `from` through a session.
async fn link(version: Version, from: origin::Consumer, to: &origin::Producer) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from);
	options.client_subscribe = Some(to.clone());
	connect_mock(options).await
}

/// Every route started so far, sorted.
async fn listed(routes: &mut origin::Routes) -> Vec<String> {
	let mut listed = Vec::new();
	while let Ok(event) = kio::clock::timeout(Duration::from_secs(1), routes.next()).await {
		if let origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce,
			..
		} = event.expect("announce ended")
		{
			listed.push(announce.prefix.to_string());
		}
	}
	listed.sort();
	listed
}

/// The first frame of `video` at `path` through `origin`.
async fn watch(origin: &origin::Producer, path: &str) -> String {
	let broadcast = origin.consume().request(path, None).await.unwrap();
	let mut subscription = broadcast.track("video").unwrap().subscribe(None).await.unwrap();
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung")
		.expect("the subscription was reset")
		.expect("a group");
	let frame = group.read_frame().await.unwrap().expect("a frame");
	String::from_utf8(frame.payload.to_vec()).unwrap()
}

/// What a reader of `video` at `path` through `origin` gets: the request or the subscription
/// refused, or the first frame. A route claims capability, not inventory, so a request through a
/// peer's claim may resolve and its tracks fail.
async fn read(origin: &origin::Producer, path: &str) -> Result<String, moq_net::Error> {
	let read = async {
		let broadcast = origin.consume().request(path, None).await?;
		let mut subscription = broadcast.track("video")?.subscribe(None).await?;
		let mut group = subscription.recv_group().await?.ok_or(moq_net::Error::Closed)?;
		let frame = group.read_frame().await?.ok_or(moq_net::Error::Closed)?;
		Ok(String::from_utf8(frame.payload.to_vec()).unwrap())
	};
	kio::clock::timeout(Duration::from_secs(10), read)
		.await
		.unwrap_or_else(|_| panic!("reading {path} hung"))
}

/// The source answers its peer through a handle limited to exact `room`.
async fn published(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let _published: Vec<_> = PUBLISHED.into_iter().map(|path| publish(&source, path)).collect();
	let exact = source.consume().scope_exact("", &room()).unwrap();
	let _pair = link(version, exact, &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	assert_eq!(listed(&mut routes).await, ["room"], "{version}");
	assert_eq!(watch(&viewer, "room").await, "room", "{version}");
	for path in ["room/private", "room2"] {
		let read = read(&viewer, path).await;
		assert!(read.is_err(), "{version}: {path} read {read:?}");
	}

	// Through the prefix `room`, the same reader reaches beneath it.
	let prefixed = produce_origin(3);
	let scoped = source
		.consume()
		.scope("", &"room".parse::<moq_net::Prefix>().unwrap().into())
		.unwrap();
	let _prefixed = link(version, scoped, &prefixed).await;
	kio::clock::sleep(Duration::from_millis(500)).await;
	assert_eq!(
		read(&prefixed, "room/private").await.unwrap(),
		"room/private",
		"{version}"
	);
}

/// The viewer takes what its peer announces into a handle limited to exact `room`.
async fn subscribed(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let _published: Vec<_> = PUBLISHED.into_iter().map(|path| publish(&source, path)).collect();
	let exact = viewer.scope_exact("", &room()).unwrap();
	let _pair = link(version, source.consume(), &exact).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	assert_eq!(listed(&mut routes).await, ["room"], "{version}");
	assert_eq!(watch(&viewer, "room").await, "room", "{version}");
	for path in ["room/private", "room2"] {
		let read = read(&viewer, path).await;
		assert!(read.is_err(), "{version}: {path} read {read:?}");
	}
}

/// A peer's claim between two nested exact paths of the viewer's handle is filed at the deeper
/// exact path, where the viewer lists it and reads through it.
async fn nested(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let claim = source.claim("room/a", origin::RouteOptions::default()).unwrap();
	let nested = vec![Path::new("room").unwrap(), Path::new("room/a/b").unwrap()];
	let exact = viewer.scope_exact("", &nested).unwrap();
	let _pair = link(version, source.consume(), &exact).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	assert_eq!(listed(&mut routes).await, ["room/a/b"], "{version}");
	drop(claim);
}

macro_rules! exact_tests {
	($($name:ident: $test:ident($($arg:expr),*),)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, $test($($arg),*))
					.await
					.expect("timed out");
			}
		)*
	};
}

exact_tests! {
	published_lite06: published("moq-lite-06"),
	published_lite07: published("moq-lite-07"),
	published_ietf22: published("moq-transport-22"),
	subscribed_lite06: subscribed("moq-lite-06"),
	subscribed_lite07: subscribed("moq-lite-07"),
	subscribed_ietf22: subscribed("moq-transport-22"),
	nested_lite06: nested("moq-lite-06"),
	nested_lite07: nested("moq-lite-07"),
	nested_ietf22: nested("moq-transport-22"),
}
