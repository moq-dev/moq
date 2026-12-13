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
