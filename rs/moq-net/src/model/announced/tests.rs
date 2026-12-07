use std::time::Duration;

use super::super::ProduceTest;
use super::*;
use crate::{
	Hop, Identity,
	origin::{Cost, RouteInfo, RouteOptions},
};

/// The listing's next event as `present path` or `absent path`, within the update hold.
async fn listed(announced: &mut AnnounceConsumer) -> String {
	let event = kio::clock::timeout(Duration::from_secs(1), announced.next())
		.await
		.expect("no event")
		.expect("the origin closed");
	match event {
		AnnounceEvent::Present(announce) => format!("present {}", announce.prefix),
		AnnounceEvent::Absent(announce) => format!("absent {}", announce.prefix),
	}
}

/// The listing stays quiet past the origin's update hold.
async fn quiet(announced: &mut AnnounceConsumer) {
	if let Ok(event) = kio::clock::timeout(Duration::from_secs(1), announced.next()).await {
		panic!("expected nothing, got {event:?}");
	}
}

fn route(identity: &Identity) -> RouteOptions {
	RouteOptions::default().with_identity(identity.clone(), 0)
}

/// A path stays present while another identity takes it over or its route changes, and is
/// absent only once nothing covers it.
#[kio::test]
async fn a_path_stays_present_across_identities() {
	let origin = Hop::new(1).unwrap().produce();
	let mut announced = origin.consume().announced();
	let mut routes = origin.consume().routes();

	let first = origin.route("live", route(&Identity::random())).unwrap();
	assert_eq!(listed(&mut announced).await, "present live");
	assert!(matches!(
		routes.next().await,
		Some(RouteEvent {
			kind: RouteKind::Start,
			..
		})
	));

	first
		.announce_info(
			RouteInfo::new()
				.with_identity(Identity::random(), 0)
				.with_cost(Cost::new(5)),
		)
		.unwrap();
	quiet(&mut announced).await;
	// The relay-level stream still reports the replacement.
	assert!(matches!(
		routes.next().await,
		Some(RouteEvent {
			kind: RouteKind::Restart,
			..
		})
	));

	let second = origin.route("live", route(&Identity::random())).unwrap();
	drop(first);
	quiet(&mut announced).await;

	drop(second);
	assert_eq!(listed(&mut announced).await, "absent live");
}

/// A held route keeps its path present and quiet as its availability flips; a session
/// letting go of a route and a peer withdrawing it both leave the path absent.
#[kio::test]
async fn availability_is_quiet_and_offline_is_absent() {
	let origin = Hop::new(1).unwrap().produce();
	let mut announced = origin.consume().announced();
	let identity = Identity::random();
	let held = RouteInfo::new()
		.with_identity(identity.clone(), 0)
		.with_available(false);

	let lost = origin.forward("lost", held.clone()).unwrap();
	assert_eq!(listed(&mut announced).await, "present lost");
	lost.update(held.clone().with_cost(Cost::new(3))).unwrap();
	quiet(&mut announced).await;
	lost.update(held.clone().with_available(true)).unwrap();
	quiet(&mut announced).await;
	lost.update(held.clone()).unwrap();
	quiet(&mut announced).await;
	drop(lost);
	assert_eq!(listed(&mut announced).await, "absent lost");

	let ended = origin.forward("ended", held.with_available(true)).unwrap();
	assert_eq!(listed(&mut announced).await, "present ended");
	ended.withdrawn();
	assert_eq!(listed(&mut announced).await, "absent ended");

	// A route published here ends with its handle.
	let local = origin.route("local", route(&identity)).unwrap();
	assert_eq!(listed(&mut announced).await, "present local");
	drop(local);
	assert_eq!(listed(&mut announced).await, "absent local");
}
