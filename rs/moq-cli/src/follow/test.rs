use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::Follower;

/// A claim refusing the path before its publisher starts is waited out: the publisher starting
/// afterwards is handed out.
#[tokio::test(start_paused = true)]
async fn a_refusal_waits_for_the_publisher() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("demo", moq_net::origin::RouteOptions::default()).unwrap();
	let mut follower = Follower::new(
		&origin.consume(),
		moq_net::Path::from_static("demo"),
		std::future::pending(),
	)
	.unwrap();
	let next = tokio::spawn(async move { follower.next().await });

	let request = kio::clock::timeout(Duration::from_secs(10), claim.requested())
		.await
		.expect("the follower asks the claim")
		.unwrap();
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	// Idle until the follower took the refusal and waits for a route change.
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!next.is_finished(), "a refusal ended the wait");

	let route = origin.route("demo", moq_net::origin::RouteOptions::default()).unwrap();
	route.announce().unwrap();
	let broadcast = kio::clock::timeout(Duration::from_secs(10), next)
		.await
		.expect("the publisher is handed out")
		.unwrap()
		.expect("the follower was not stopped");
	assert_eq!(broadcast.info().identity, Some(route.identity()));
}

/// Stopping ends a wait for a path nothing serves, and every later call.
#[tokio::test(start_paused = true)]
async fn stopping_ends_the_wait() {
	let origin = moq_tokio::origin::spawn();
	let stop = CancellationToken::new();
	let mut follower = Follower::new(
		&origin.consume(),
		moq_net::Path::from_static("demo"),
		stop.clone().cancelled_owned(),
	)
	.unwrap();
	let next = tokio::spawn(async move {
		let first = follower.next().await;
		(first, follower.next().await)
	});
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!next.is_finished());

	stop.cancel();
	let (first, second) = kio::clock::timeout(Duration::from_secs(10), next)
		.await
		.expect("stopping ends the wait")
		.unwrap();
	assert!(first.is_none() && second.is_none());
}

/// Over a session, a relay's claim covering the path is handed out as a broadcast whose catalog
/// it refuses before the publisher starts: the source waits for the publisher taking over.
#[tokio::test(start_paused = true)]
async fn a_relayed_refusal_waits_for_the_publisher() {
	let relay = moq_tokio::origin::spawn();
	let claim = relay.claim("demo", moq_net::origin::RouteOptions::default()).unwrap();
	let (local, _sessions) = relayed(&relay).await;

	let consumer = local.consume();
	let format = moq_mux::catalog::CatalogFormat::Hang;
	let serving = tokio::spawn(async move {
		super::serving(
			&consumer,
			moq_net::Path::from_static("demo"),
			format,
			std::future::pending(),
		)
		.await
	});
	let request = kio::clock::timeout(Duration::from_secs(10), claim.requested())
		.await
		.expect("the catalog reaches the claim")
		.unwrap();
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	// Idle until the refusal reached the follower and it waits for the next identity.
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!serving.is_finished(), "a refusal ended the wait");

	let route = relay.route("demo", moq_net::origin::RouteOptions::default()).unwrap();
	let _catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	route.announce().unwrap();
	let source = kio::clock::timeout(Duration::from_secs(10), serving)
		.await
		.expect("the publisher is served")
		.unwrap()
		.unwrap()
		.expect("the wait was not stopped");
	kio::clock::timeout(Duration::from_secs(10), source.catalog::<()>(format))
		.await
		.expect("the catalog answers")
		.expect("the publisher serves its catalog");
}

/// A path is judged only once the first session is up: before that the origin has no sources, so
/// it reads as synced with nothing announced.
#[tokio::test(start_paused = true)]
async fn a_dial_is_awaited_before_a_path_is_missing() {
	let relay = moq_tokio::origin::spawn();
	let _routes: Vec<_> = ["cam.hang", "other", ".cam"]
		.map(|path| announced(&relay, path))
		.into_iter()
		.collect();
	let (connected, connection) = tokio::sync::oneshot::channel::<()>();
	let (local, _sessions) = relayed(&relay).await;
	let consumer = local.consume();
	let missing = tokio::spawn(async move {
		let path = moq_net::Path::from_static("cam");
		super::missing(&consumer, &path, connection, super::nearby(&consumer, &path)).await
	});
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert!(!missing.is_finished(), "judged the path while still dialing");

	connected.send(()).unwrap();
	let nearby = kio::clock::timeout(Duration::from_secs(1), missing)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(nearby, Some(vec!["cam.hang".to_string()]));
}

/// A route at or above the path serves it, so it is not missing, and nothing is listed. One
/// beneath it does not.
#[tokio::test(start_paused = true)]
async fn a_covering_route_is_not_missing() {
	let relay = moq_tokio::origin::spawn();
	let _routes = [announced(&relay, "room"), announced(&relay, ".stats/node")];
	let (local, _sessions) = relayed(&relay).await;
	for (path, covered) in [("room", true), ("room/cam", true), ("roomy", false)] {
		let path = moq_net::Path::new(path).unwrap();
		let listed = std::cell::Cell::new(false);
		let suggest = async {
			listed.set(true);
			Vec::new()
		};
		let connected = std::future::ready(Ok::<_, ()>(()));
		let missing = super::missing(&local.consume(), &path, connected, suggest)
			.await
			.unwrap();
		assert_eq!(missing.is_none(), covered, "{path}");
		assert_eq!(listed.get(), !covered, "{path}");
	}
}

#[test]
fn names_are_nearby_by_extension_directory_or_typo() {
	for (wanted, name, near) in [
		("cam", "cam.hang", true),
		("cam", "demo/cam", true),
		("cam", "cam/hd", true),
		("demo/cam.hang", "cam.hang", true),
		("cam.hang", "cam", true),
		("bbb.hagn", "bbb.hang", true),
		("cam", "camera", false),
		("cam", "bbb", false),
		("cam", "", false),
		("", "cam", true),
	] {
		assert_eq!(super::distance(wanted, name).is_some(), near, "{wanted} vs {name}");
	}
	assert_eq!(super::distance("kitten1", "kittens"), Some(1));
	assert_eq!(super::distance("kitten", "itten"), Some(1));
}

fn announced(origin: &moq_net::origin::Producer, path: &str) -> moq_net::origin::Route {
	let route = origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
	route.announce().unwrap();
	route
}

/// A local origin fed by a moq-lite session from `relay`, as a CLI dialing a relay sees it, and
/// the sessions that keep it fed.
pub(crate) async fn relayed(
	relay: &moq_net::origin::Producer,
) -> (moq_net::origin::Producer, (moq_net::Session, moq_net::Session)) {
	let mut config = moq_net::transport::memory::Config::default();
	config.protocol = Some("moq-lite-06".into());
	let (client, server) = moq_net::transport::memory::pair(config);
	let published = relay.consume();
	let accepting = tokio::spawn(async move {
		let (session, driver) = moq_net::Server::new()
			.with_publisher(published)
			.accept(moq_net::clock::Instant::now(), server)
			.await
			.unwrap();
		tokio::spawn(moq_net::clock::run(driver));
		session
	});
	let local = moq_tokio::origin::spawn();
	let (session, driver) = moq_net::Client::new()
		.with_subscriber(local.clone())
		.connect(moq_net::clock::Instant::now(), client)
		.await
		.unwrap();
	tokio::spawn(moq_net::clock::run(driver));
	(local, (session, accepting.await.unwrap()))
}
