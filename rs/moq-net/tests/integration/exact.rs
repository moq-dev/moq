#![cfg(feature = "async")]

//! A session answered through, or feeding, a handle limited to exact `room` carries `room` on
//! every version, also through a relay hop on mixed versions, never the broadcasts beneath it,
//! and a reader past the session cannot reach them. An exact mount through a session shows its
//! target at its point and nothing beneath.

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

/// Serve every request under `claim` a broadcast whose `video` track carries `claimed`, until the
/// returned task is aborted, which drops the claim.
fn serve(claim: origin::Claim) -> kio::clock::sim::JoinHandle<()> {
	kio::clock::sim::spawn(async move {
		let mut served = Vec::new();
		while let Some(request) = claim.requested().await {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast
				.create_track(
					"video",
					track::Info::default().with_timescale(moq_net::Timescale::MILLI),
				)
				.unwrap();
			let group = track.append_next(b"claimed".to_vec()).unwrap();
			group.finish().unwrap();
			request.serve(&broadcast);
			served.push((broadcast, track));
		}
	})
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
	let broadcast = kio::clock::timeout(Duration::from_secs(10), origin.consume().request(path, None))
		.await
		.unwrap_or_else(|_| panic!("requesting {path} hung"))
		.unwrap();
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

/// As [`read`], without the limit: the caller bounds it.
async fn read_quietly(origin: &origin::Producer, path: &str) -> Result<String, moq_net::Error> {
	let broadcast = origin.consume().request(path, None).await?;
	let mut subscription = broadcast.track("video")?.subscribe(None).await?;
	let mut group = subscription.recv_group().await?.ok_or(moq_net::Error::Closed)?;
	let frame = group.read_frame().await?.ok_or(moq_net::Error::Closed)?;
	Ok(String::from_utf8(frame.payload.to_vec()).unwrap())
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

/// The source's claim through a handle limited to exact `room` and `room/a/b` stays listed at
/// `room/a/b`, one and two hops away, when the source publishes `room` after they connected, and
/// withdraws and announces it again, and serves both paths in between; it leaves with the claim.
async fn taken_over(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let nested = vec![Path::new("room").unwrap(), Path::new("room/a/b").unwrap()];
	let exact = source.scope_exact("", &nested).unwrap();
	let claim = serve(exact.claim("", origin::RouteOptions::default()).unwrap());
	let _inbound = link(version, source.consume(), &relay).await;
	let _outbound = link(version, relay.consume(), &viewer).await;
	let listed = async |step: &str, expected: &[&str]| {
		// Past the debounce a lost claim waits out.
		kio::clock::sleep(Duration::from_secs(2)).await;
		for origin in [&relay, &viewer] {
			let listed = listed(&mut origin.consume().routes()).await;
			assert_eq!(listed, expected, "{version}: {step}");
		}
	};

	listed("claimed", &["room", "room/a/b"]).await;
	let (room, _track) = publish(&source, "room");
	// The path goes to the broadcast at once, not after the lost claim's debounce.
	kio::clock::sleep(Duration::from_millis(100)).await;
	for origin in [&viewer, &relay] {
		let read = kio::clock::timeout(Duration::from_millis(500), watch(origin, "room")).await;
		assert_eq!(read.expect("the broadcast waited"), "room", "{version}");
	}
	listed("published", &["room", "room/a/b"]).await;
	room.withdraw();
	listed("withdrawn", &["room", "room/a/b"]).await;
	for origin in [&viewer, &relay] {
		for path in ["room", "room/a/b"] {
			assert_eq!(read(origin, path).await.unwrap(), "claimed", "{version}: {path}");
		}
	}
	room.announce().unwrap();
	listed("announced again", &["room", "room/a/b"]).await;
	claim.abort();
	listed("claim dropped", &["room"]).await;
}

/// A relay takes a peer's claim between two nested exact paths of its handle and serves it at the
/// deeper exact path, which is all that filing serves. The next hop learns it there, not where the
/// peer made it, on every version, beside a broader claim from another source.
async fn nested_relayed(first: &str, second: &str) {
	let (first, second): (Version, Version) = (first.parse().unwrap(), second.parse().unwrap());
	let source = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let broad = produce_origin(4);
	let claim = serve(source.claim("room/a", origin::RouteOptions::default()).unwrap());
	let _broad = serve(broad.claim("room", origin::RouteOptions::default()).unwrap());
	let nested = vec![Path::new("room").unwrap(), Path::new("room/a/b").unwrap()];
	let exact = relay.scope_exact("", &nested).unwrap();
	let _inbound = link(first, source.consume(), &exact).await;
	let _outbound = link(second, relay.consume(), &viewer).await;
	let _beside = link(second, broad.consume(), &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let case = format!("{first} then {second}");
	assert_eq!(listed(&mut relay.consume().routes()).await, ["room/a/b"], "{case}");
	assert_eq!(read(&relay, "room/a/b").await.unwrap(), "claimed", "{case}");
	assert_eq!(
		listed(&mut viewer.consume().routes()).await,
		["room", "room/a/b"],
		"{case}"
	);
	assert_eq!(read(&viewer, "room/a/b").await.unwrap(), "claimed", "{case}");

	// Withdrawn at the source, it leaves the relay and the viewer, past the debounce a lost claim
	// waits out.
	claim.abort();
	kio::clock::sleep(Duration::from_secs(2)).await;
	assert!(listed(&mut relay.consume().routes()).await.is_empty(), "{case}");
	assert_eq!(listed(&mut viewer.consume().routes()).await, ["room"], "{case}");
}

/// The source publishes `room` through a handle limited to exact `room` and `room/a/b`, beside a
/// claim of everything: a viewer one or two hops away reads `room/a/b` from that claim. Not on
/// moq-lite-07, where the viewer asks for the identity of the `room` it was shown.
async fn falls_through(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let claim = source.claim("", origin::RouteOptions::default()).unwrap();
	let _serving = serve(claim);
	let nested = vec![Path::new("room").unwrap(), Path::new("room/a/b").unwrap()];
	let exact = source.scope_exact("", &nested).unwrap();
	let _room = publish(&exact, "room");
	let _inbound = link(version, source.consume(), &relay).await;
	let _outbound = link(version, relay.consume(), &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	for origin in [&viewer, &relay] {
		assert_eq!(watch(origin, "room").await, "room", "{version}");
		assert_eq!(read(origin, "room/a/b").await.unwrap(), "claimed", "{version}");
	}
}

/// The source claims everything through a handle limited to exact `room`, and answers its peer
/// through a handle limited to exact `room/y`: the claim serves nothing the peer may ask for,
/// so the peer is told nothing, and a read of `room/y` there fails.
async fn disjoint(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let claim = source
		.scope_exact("", &room())
		.unwrap()
		.claim("", origin::RouteOptions::default())
		.unwrap();
	let _serving = serve(claim);
	let answered = source
		.consume()
		.scope_exact("", &[Path::new("room/y").unwrap()])
		.unwrap();
	let _link = link(version, answered, &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	assert_eq!(listed(&mut routes).await, Vec::<String>::new(), "{version}");
	let read = read(&viewer, "room/y").await;
	assert!(read.is_err(), "{version}: read {read:?}");
}

/// The peer may ask only for `room/a/b`, which a claim filed at exact `room/a` alone never serves:
/// it is told of the path while a copy of the same identity covering `room` serves it, and loses
/// it with the copy, though the more specific claim, which it is told by, never changes.
#[kio::test]
async fn a_lite07_peer_is_told_an_exact_claim_only_while_a_copy_serves_it() {
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let options = || origin::RouteOptions::default().with_identity("shared".parse().unwrap(), 0);
	let at = |path: &str| vec![Path::new(path).unwrap()];
	let _alone = source
		.scope_exact("", &at("room/a"))
		.unwrap()
		.claim("room/a", options())
		.unwrap();
	let answered = source.consume().scope_exact("", &at("room/a/b")).unwrap();
	let _link = link("moq-lite-07".parse().unwrap(), answered, &viewer).await;
	let listed = async || {
		// Past the debounce a lost claim waits out.
		kio::clock::sleep(Duration::from_secs(2)).await;
		listed(&mut viewer.consume().routes()).await
	};
	assert!(listed().await.is_empty());
	for _ in 0..2 {
		let copy = source.claim("room", options()).unwrap();
		assert_eq!(listed().await, ["room/a/b"]);
		drop(copy);
		assert!(listed().await.is_empty());
	}
}

/// The viewer reads through a relay that takes the source through a handle limited to exact
/// `room`, each hop on its own version.
async fn relayed(first: &str, second: &str) {
	let (first, second): (Version, Version) = (first.parse().unwrap(), second.parse().unwrap());
	let source = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let _published: Vec<_> = PUBLISHED.into_iter().map(|path| publish(&source, path)).collect();
	let exact = source.consume().scope_exact("", &room()).unwrap();
	let _inbound = link(first, exact, &relay).await;
	let _outbound = link(second, relay.consume(), &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	assert_eq!(listed(&mut routes).await, ["room"], "{first} then {second}");
	assert_eq!(watch(&viewer, "room").await, "room", "{first} then {second}");
	for path in ["room/private", "room2"] {
		let read = read(&viewer, path).await;
		assert!(read.is_err(), "{first} then {second}: {path} read {read:?}");
	}
}

/// A relay takes what its source announces through a subscribe handle limited to exact `room`,
/// and the viewer lists and reads `room` through it, nothing else, on every pair of versions. A
/// broadcast a peer announces through such a handle serves only its own path, so a lite-07 viewer
/// is told it, as one published on the relay itself.
#[kio::test]
async fn a_broadcast_taken_through_an_exact_handle_is_relayed_on_every_version() {
	let versions = [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	];
	let run = async {
		for first in versions {
			for second in versions {
				let (first, second): (Version, Version) = (first.parse().unwrap(), second.parse().unwrap());
				let case = format!("{first} then {second}");
				let (source, relay, viewer) = (produce_origin(1), produce_origin(2), produce_origin(3));
				let _published: Vec<_> = PUBLISHED.into_iter().map(|path| publish(&source, path)).collect();
				let exact = relay.scope_exact("", &room()).unwrap();
				let _inbound = link(first, source.consume(), &exact).await;
				let _outbound = link(second, relay.consume(), &viewer).await;
				kio::clock::sleep(Duration::from_millis(500)).await;

				let mut routes = viewer.consume().routes();
				assert_eq!(listed(&mut routes).await, ["room"], "{case}");
				assert_eq!(watch(&viewer, "room").await, "room", "{case}");
				// Not served, whether refused or, where a lite-07 viewer was told `room` as a claim
				// covering its subtree, as on main for any broadcast, left waiting.
				for path in ["room/private", "room2"] {
					let read = kio::clock::timeout(Duration::from_secs(5), read_quietly(&viewer, path)).await;
					if read.is_err() {
						eprintln!("{case}: {path} waits");
					}
					assert!(!matches!(read, Ok(Ok(_))), "{case}: {path} read {read:?}");
				}
			}
		}
	};
	kio::clock::timeout(TEST_TIMEOUT, run).await.expect("timed out");
}

/// The source answers its peer through an exact mount of `room` at `view`: the peer reads `room`
/// as `view`, and nothing beneath it.
async fn mounted(version: &str) {
	let version: Version = version.parse().unwrap();
	let source = produce_origin(1);
	let viewer = produce_origin(2);
	let _published: Vec<_> = PUBLISHED.into_iter().map(|path| publish(&source, path)).collect();
	let mounted = source.mount_exact("view", "room").unwrap();
	let _pair = link(version, mounted.consume(), &viewer).await;
	kio::clock::sleep(Duration::from_millis(500)).await;

	let mut routes = viewer.consume().routes();
	let listed = listed(&mut routes).await;
	assert!(listed.contains(&"view".to_string()), "{version}: {listed:?}");
	assert!(
		!listed.iter().any(|path| path.starts_with("view/")),
		"{version}: {listed:?}"
	);
	assert_eq!(watch(&viewer, "view").await, "room", "{version}");
	let read = read(&viewer, "view/private").await;
	assert!(read.is_err(), "{version}: view/private read {read:?}");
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
	published_ietf18: published("moq-transport-18"),
	published_ietf23: published("moq-transport-23"),
	subscribed_ietf18: subscribed("moq-transport-18"),
	subscribed_ietf23: subscribed("moq-transport-23"),
	nested_ietf18: nested("moq-transport-18"),
	nested_ietf23: nested("moq-transport-23"),
	taken_over_lite06: taken_over("moq-lite-06"),
	taken_over_lite07: taken_over("moq-lite-07"),
	taken_over_ietf18: taken_over("moq-transport-18"),
	taken_over_ietf22: taken_over("moq-transport-22"),
	taken_over_ietf23: taken_over("moq-transport-23"),
	falls_through_lite06: falls_through("moq-lite-06"),
	falls_through_ietf18: falls_through("moq-transport-18"),
	falls_through_ietf22: falls_through("moq-transport-22"),
	falls_through_ietf23: falls_through("moq-transport-23"),
	relayed_lite07_lite07: relayed("moq-lite-07", "moq-lite-07"),
	relayed_lite07_ietf22: relayed("moq-lite-07", "moq-transport-22"),
	relayed_ietf18_lite06: relayed("moq-transport-18", "moq-lite-06"),
	relayed_ietf23_ietf18: relayed("moq-transport-23", "moq-transport-18"),
	nested_relayed_lite07_lite07: nested_relayed("moq-lite-07", "moq-lite-07"),
	nested_relayed_lite06_lite07: nested_relayed("moq-lite-06", "moq-lite-07"),
	nested_relayed_lite07_lite06: nested_relayed("moq-lite-07", "moq-lite-06"),
	nested_relayed_lite07_ietf22: nested_relayed("moq-lite-07", "moq-transport-22"),
	mounted_lite06: mounted("moq-lite-06"),
	mounted_lite07: mounted("moq-lite-07"),
	mounted_ietf18: mounted("moq-transport-18"),
	mounted_ietf22: mounted("moq-transport-22"),
	mounted_ietf23: mounted("moq-transport-23"),
	disjoint_lite05: disjoint("moq-lite-05"),
	disjoint_lite06: disjoint("moq-lite-06"),
	disjoint_lite07: disjoint("moq-lite-07"),
	disjoint_ietf18: disjoint("moq-transport-18"),
	disjoint_ietf22: disjoint("moq-transport-22"),
	disjoint_ietf23: disjoint("moq-transport-23"),
}

/// With exact `room` and `room/a/b`, a claim on `room` itself reaches a peer that asks for the
/// prefix between them, also while the handle's own broadcast holds `room`, and a peer that takes
/// it through the same two exact paths, which files what it is told at each, on every version.
#[kio::test]
async fn a_claim_reaches_a_peer_between_its_exact_paths() {
	let run = async {
		for version in [
			"moq-lite-05",
			"moq-lite-06",
			"moq-lite-07",
			"moq-transport-18",
			"moq-transport-22",
			"moq-transport-23",
		] {
			for (published, exact_viewer) in [(false, false), (true, false), (false, true), (true, true)] {
				let version: Version = version.parse().unwrap();
				let (source, viewer) = (produce_origin(1), produce_origin(2));
				let paths = ["room", "room/a/b"].map(|path| Path::new(path).unwrap());
				let exact = source.scope_exact("", &paths).unwrap();
				let _serving = serve(exact.claim("room", origin::RouteOptions::default()).unwrap());
				let _room = published.then(|| publish(&exact, "room"));
				let asking = match exact_viewer {
					true => viewer.scope_exact("", &paths).unwrap(),
					false => {
						let between = "room/a".parse::<moq_net::Prefix>().unwrap();
						viewer.scope("", &moq_net::Prefixes::from(between)).unwrap()
					}
				};
				let _link = link(version, source.consume(), &asking).await;
				kio::clock::sleep(Duration::from_secs(1)).await;
				let case = format!("{version}, published {published}, exact viewer {exact_viewer}");
				assert_eq!(watch(&viewer, "room/a/b").await, "claimed", "{case}");
			}
		}
	};
	kio::clock::timeout(TEST_TIMEOUT, run).await.expect("timed out");
}

/// A claim through a handle limited to exact paths is told and read at those paths on every
/// version, also two hops away through a relay on mixed versions, and never beneath them: a read
/// of `room/x` gets nothing, whether refused or left waiting where the peer was told `room` as a
/// claim covering its subtree.
#[kio::test]
async fn a_claim_through_exact_paths_is_read_on_every_version() {
	let versions = [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-22",
		"moq-transport-23",
	];
	let run = async {
		for first in versions {
			for second in ["moq-lite-06", "moq-lite-07", "moq-transport-22"] {
				let (first, second): (Version, Version) = (first.parse().unwrap(), second.parse().unwrap());
				let case = format!("{first} then {second}");
				let (source, relay, viewer) = (produce_origin(1), produce_origin(2), produce_origin(3));
				let nested = vec![Path::new("room").unwrap(), Path::new("room/a/b").unwrap()];
				let exact = source.scope_exact("", &nested).unwrap();
				let _claim = serve(exact.claim("", origin::RouteOptions::default()).unwrap());
				let _inbound = link(first, source.consume(), &relay).await;
				let _outbound = link(second, relay.consume(), &viewer).await;
				kio::clock::sleep(Duration::from_secs(1)).await;
				for origin in [&relay, &viewer] {
					assert_eq!(
						listed(&mut origin.consume().routes()).await,
						["room", "room/a/b"],
						"{case}"
					);
					for path in ["room", "room/a/b"] {
						assert_eq!(read(origin, path).await.unwrap(), "claimed", "{case}: {path}");
					}
					for path in ["room/x", "room/a/b/x"] {
						let read = kio::clock::timeout(Duration::from_secs(5), read_quietly(origin, path)).await;
						assert!(!matches!(read, Ok(Ok(_))), "{case}: {path} read {read:?}");
					}
				}
			}
		}
	};
	kio::clock::timeout(TEST_TIMEOUT, run).await.expect("timed out");
}

/// A Kixel link's grants cannot say an exact path, so a handle limited to one runs on no link.
#[kio::test]
async fn a_link_refuses_an_exact_handle() {
	let origin = produce_origin(1);
	let exact = origin.scope_exact("", &[moq_net::Path::from_static("a")]).unwrap();
	let service = moq_net::link::Service::new();
	assert!(service.clone().with_subscriber(origin).config().is_ok());
	let handles = [
		service.clone().with_publisher(&exact),
		service.with_subscriber(exact.clone()),
	];
	for service in handles {
		assert!(matches!(service.config(), Err(moq_net::link::Error::Exact)));
	}
}
