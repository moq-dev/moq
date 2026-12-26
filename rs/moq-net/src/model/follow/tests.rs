use std::time::Duration;

use super::super::ProduceTest;
use super::*;
use crate::{
	Error, Hop, Identity, Prefix, Prefixes,
	origin::{Cost, RouteInfo, RouteOptions},
};

/// The follower's next event, which must arrive within a second, and the cost of the route
/// it names, which tells the tests' routes apart.
async fn followed(follow: &mut Follow) -> (&'static str, u64) {
	let event = kio::clock::timeout(Duration::from_secs(1), follow.next())
		.await
		.expect("no event")
		.expect("the origin closed");
	let kind = match event.kind {
		RouteKind::Start => "start",
		RouteKind::Update => "update",
		RouteKind::Restart => "restart",
		RouteKind::End => "end",
		RouteKind::Offline => "offline",
	};
	(kind, event.announce.route.cost.value())
}

/// The follower stays quiet for a second.
async fn quiet(follow: &mut Follow) {
	if let Ok(event) = kio::clock::timeout(Duration::from_secs(1), follow.next()).await {
		panic!("expected nothing, got {event:?}");
	}
}

fn route(identity: &Identity) -> RouteInfo {
	RouteInfo::new().with_identity(identity.clone(), 0)
}

fn options(identity: &Identity) -> RouteOptions {
	RouteOptions::default().with_identity(identity.clone(), 0)
}

#[kio::test]
async fn follow_reports_the_route_serving_the_path() {
	let origin = Hop::new(1).unwrap().produce();
	let mut follow = origin.consume().path_routes("pool/job").unwrap();
	let identity = Identity::random();

	// A prefix above the path covers it.
	let pool = origin.forward("pool", route(&identity).with_cost(1)).unwrap();
	assert_eq!(followed(&mut follow).await, ("start", 1));

	// A route beneath the path serves another broadcast.
	let _beneath = origin.route("pool/job/thumbnail", RouteOptions::default()).unwrap();
	quiet(&mut follow).await;

	// The path itself, from the same identity, takes over without a restart.
	let exact = origin.route("pool/job", options(&identity).with_cost(2)).unwrap();
	assert_eq!(followed(&mut follow).await, ("update", 2));

	// The covering prefix no longer serves the path, so its changes are not seen.
	pool.update(pool.route().unwrap().with_cost(5)).unwrap();
	quiet(&mut follow).await;

	// Another identity at the path.
	exact.announce_info(route(&Identity::random()).with_cost(2)).unwrap();
	assert_eq!(followed(&mut follow).await, ("restart", 2));

	// It goes, so the prefix serves the path again: another identity.
	drop(exact);
	assert_eq!(followed(&mut follow).await, ("restart", 5));

	pool.update(pool.route().unwrap().with_cost(9)).unwrap();
	assert_eq!(followed(&mut follow).await, ("update", 9));

	drop(pool);
	assert_eq!(followed(&mut follow).await, ("offline", 9));
}

/// A follower that joins late starts on the route serving the path, not on whichever
/// covering route the replay happened to reach first.
#[kio::test]
async fn follow_starts_on_the_serving_route_when_joining_late() {
	let origin = Hop::new(1).unwrap().produce();
	let _pool = origin.forward("pool", RouteInfo::new().with_cost(1)).unwrap();
	let _exact = origin.route("pool/job", RouteOptions::default().with_cost(2)).unwrap();

	let mut follow = origin.consume().path_routes("pool/job").unwrap();
	assert_eq!(followed(&mut follow).await, ("start", 2));
	quiet(&mut follow).await;
}

/// A gap with nothing serving the path ends any request on it, so a covering route that
/// arrives after it is a start of its own, even under the same identity.
#[kio::test]
async fn follow_keeps_a_gap_between_routes_of_one_identity() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let exact = origin.route("pool/job", options(&identity).with_cost(2)).unwrap();
	let mut follow = origin.consume().path_routes("pool/job").unwrap();
	assert_eq!(followed(&mut follow).await, ("start", 2));

	// Both land before the follower reads again, but the path went unserved in between.
	drop(exact);
	let _pool = origin.forward("pool", route(&identity).with_cost(1)).unwrap();
	assert_eq!(followed(&mut follow).await, ("end", 2));
	assert_eq!(followed(&mut follow).await, ("start", 1));

	// A prefix standing while the path's route goes takes over in place.
	let exact = origin.route("pool/job", options(&identity).with_cost(2)).unwrap();
	assert_eq!(followed(&mut follow).await, ("update", 2));
	drop(exact);
	assert_eq!(followed(&mut follow).await, ("update", 1));
}

/// A prefix that started before the serving route's last change stood before the route's
/// end, so it takes over in place even when the follower never read in between.
#[kio::test]
async fn follow_hands_over_to_a_prefix_that_started_before_the_last_change() {
	let origin = Hop::new(1).unwrap().produce();
	let exact = origin.route("pool/job", RouteOptions::default().with_cost(2)).unwrap();
	let mut follow = origin.consume().path_routes("pool/job").unwrap();
	assert_eq!(followed(&mut follow).await, ("start", 2));

	let identity = Identity::random();
	let _pool = origin.forward("pool", route(&identity).with_cost(1)).unwrap();
	exact.announce_info(route(&identity).with_cost(2)).unwrap();
	assert_eq!(followed(&mut follow).await, ("restart", 2));

	drop(exact);
	assert_eq!(followed(&mut follow).await, ("update", 1));
}

/// Under another identity nothing says two routes serve the same bytes.
#[kio::test]
async fn follow_restarts_onto_a_more_specific_route_under_another_identity() {
	let origin = Hop::new(1).unwrap().produce();
	let mut follow = origin.consume().path_routes("pool/job").unwrap();

	let _pool = origin.forward("pool", RouteInfo::new().with_cost(1)).unwrap();
	assert_eq!(followed(&mut follow).await, ("start", 1));

	let _exact = origin.route("pool/job", RouteOptions::default().with_cost(2)).unwrap();
	assert_eq!(followed(&mut follow).await, ("restart", 2));
}

/// A route whose claim covers only paths beneath the followed one never serves it, so it
/// cannot mask the route that does, even when it would win the prefix on cost.
#[kio::test]
async fn follow_ignores_a_route_scoped_beneath_the_path() {
	let origin = Hop::new(1).unwrap().produce();
	let chat = Prefixes::from(Prefix::try_from("room/alice/chat").unwrap());
	let _chat = origin
		.scope("", &chat)
		.unwrap()
		.forward("room/alice", RouteInfo::new())
		.unwrap();
	let mut follow = origin.consume().path_routes("room/alice").unwrap();

	let first = origin
		.route("room/alice", RouteOptions::default().with_cost(5))
		.unwrap();
	let event = kio::clock::timeout(Duration::from_secs(1), follow.next())
		.await
		.unwrap()
		.unwrap();
	assert!(
		matches!(&event, RouteEvent { kind: RouteKind::Start, announce } if announce.route.cost == Cost::new(5)),
		"{event:?}"
	);

	// A republish is another identity of the route that serves the path.
	let _second = origin
		.route("room/alice", RouteOptions::default().with_cost(5))
		.unwrap();
	drop(first);
	let event = kio::clock::timeout(Duration::from_secs(1), follow.next())
		.await
		.unwrap()
		.unwrap();
	assert!(
		matches!(&event, RouteEvent { kind: RouteKind::Restart, announce } if announce.route.cost == Cost::new(5)),
		"{event:?}"
	);
}

/// The next change handed out, which must arrive within a second.
async fn changed(announced: &mut Following) -> Option<broadcast::Consumer> {
	kio::clock::timeout(Duration::from_secs(1), announced.available())
		.await
		.expect("no change")
		.expect("the wait failed")
}

/// The next identity handed out, which must arrive within a second.
async fn available(announced: &mut Following) -> broadcast::Consumer {
	changed(announced).await.expect("an end, not an identity")
}

/// The broadcast handed out last stops serving, with nothing in its place.
async fn ended(announced: &mut Following) {
	if let Some(broadcast) = changed(announced).await {
		panic!("expected an end, got {:?}", broadcast.info().identity);
	}
}

/// Nothing more is handed out for a second.
async fn none(announced: &mut Following) {
	if let Ok(result) = kio::clock::timeout(Duration::from_secs(1), announced.available()).await {
		panic!(
			"expected nothing, got {:?}",
			result.map(|broadcast| broadcast.map(|broadcast| broadcast.info().identity.clone()))
		);
	}
}

/// The next request a dynamic route receives for its path.
async fn requested(dynamic: &crate::origin::Claim) -> crate::origin::Request {
	kio::clock::timeout(Duration::from_secs(1), dynamic.requested())
		.await
		.expect("never asked")
		.expect("the route closed")
}

/// Another identity taking over while a wait resolves is the one it hands out, so the
/// restart that announced it must not hand it out again while the caller holds it.
/// `dynamic_at` is where the route the wait first resolves through covers the path: above
/// it, the takeover's restart lands while resolving; at it, the origin holds that restart.
async fn hands_out_a_takeover_once(dynamic_at: &str) {
	let origin = Hop::new(1).unwrap().produce();
	let dynamic = origin.claim(dynamic_at, RouteOptions::default()).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();

	// The wait is on the dynamic route's answer when the exact path takes over under another identity.
	let (_takeover, _publish) = futures_util::future::join(available(&mut announced), async {
		let _unanswered = requested(&dynamic).await;
		origin.route("live", RouteOptions::default()).unwrap()
	})
	.await;
	none(&mut announced).await;
}

#[kio::test]
async fn announced_hands_out_a_takeover_once_while_resolving() {
	hands_out_a_takeover_once("").await;
}

#[kio::test]
async fn announced_hands_out_a_held_takeover_once() {
	hands_out_a_takeover_once("live").await;
}

/// Dropping a handed-out takeover changes nothing about the path, so the follower hands
/// out nothing until another identity takes over. The takeover's restart reached the
/// follower before its resolution handed it out, so no restart is owed.
#[kio::test]
async fn announced_waits_for_another_identity_after_a_dropped_takeover() {
	let origin = Hop::new(1).unwrap().produce();
	let dynamic = origin.claim("live", RouteOptions::default()).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();

	let (takeover, _publish) = futures_util::future::join(available(&mut announced), async {
		let _unanswered = requested(&dynamic).await;
		origin.route("live", RouteOptions::default()).unwrap()
	})
	.await;
	drop(takeover);
	none(&mut announced).await;

	let next = origin.route("live", RouteOptions::default()).unwrap();
	assert_eq!(available(&mut announced).await.info().identity, Some(next.identity()));
}

/// The route a wait resolves through leaving, and another identity arriving before it
/// resolves, reach the follower as an end and a start alongside the answer. That start must
/// not hand the newcomer out again.
#[kio::test]
async fn announced_hands_out_a_gap_while_resolving_once() {
	let origin = Hop::new(1).unwrap().produce();
	let dynamic = origin.claim("", RouteOptions::default()).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();

	let (_arrival, _publish) = futures_util::future::join(available(&mut announced), async {
		let _unanswered = requested(&dynamic).await;
		drop(dynamic);
		// A gap, well inside the second `available` waits.
		kio::clock::sleep(Duration::from_millis(600)).await;
		origin.route("live", RouteOptions::default()).unwrap()
	})
	.await;
	none(&mut announced).await;
}

/// An end is a gap that ended every request on the old route, even when a route above the
/// path with the same identity carries the identity on. So the identity serving the path
/// afterwards is handed out again, though it is the one the caller still holds.
#[kio::test]
async fn announced_hands_out_the_identity_again_after_an_end() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let mut announced = origin.consume().follow("live", None).unwrap();
	let exact = origin.route("live", options(&identity)).unwrap();
	let first = available(&mut announced).await;

	exact.withdraw();
	ended(&mut announced).await;
	let dynamic = origin.forward("", route(&identity)).unwrap();
	let served = broadcast::Info::new().produce();
	let (again, ()) = futures_util::future::join(available(&mut announced), async {
		requested(&dynamic).await.serve(&served);
	})
	.await;
	assert!(again.is_clone(&first), "the route above did not carry the identity on");
}

#[kio::test]
async fn synced_when_only_another_identity_is_announced() {
	let origin = Hop::new(1).unwrap().produce();
	let _other = origin.route("live", RouteOptions::default()).unwrap();
	let mut following = origin.consume().follow("live", Identity::random()).unwrap();
	let waiter = kio::Waiter::noop();
	assert!(following.poll_available(&waiter).is_pending());
	assert!(following.poll_synced(&waiter).is_ready());
}

/// An announced request that pins an identity ends when another identity takes over instead of
/// following it.
#[kio::test]
async fn announced_pinned_refuses_another_identity() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let _first = origin.route("live", options(&identity)).unwrap();
	let mut announced = origin.consume().follow("live", identity.clone()).unwrap();
	let pinned = available(&mut announced).await;
	assert_eq!(pinned.info().identity.as_ref(), Some(&identity));

	let second = origin.route("live", RouteOptions::default()).unwrap();
	ended(&mut announced).await;
	none(&mut announced).await;

	// Unpinned, the same takeover is followed.
	let mut unpinned = origin.consume().follow("live", None).unwrap();
	let current = available(&mut unpinned).await;
	assert_ne!(current.info().identity.as_ref(), Some(&identity));

	// The pinned identity serves again once the other goes, and is handed out again.
	drop(second);
	assert_eq!(
		available(&mut announced).await.info().identity.as_ref(),
		Some(&identity)
	);
	assert_eq!(available(&mut unpinned).await.info().identity.as_ref(), Some(&identity));
}

/// A follower started before anything serves the path waits for it, reports its end, and
/// hands out what serves it next.
#[kio::test]
async fn announced_reports_the_path_going_offline() {
	let origin = Hop::new(1).unwrap().produce();
	let mut announced = origin.consume().follow("live", None).unwrap();
	none(&mut announced).await;

	let first = origin.route("live", RouteOptions::default()).unwrap();
	let started = available(&mut announced).await;
	drop(first);
	ended(&mut announced).await;
	none(&mut announced).await;

	let _second = origin.route("live", RouteOptions::default()).unwrap();
	assert!(!available(&mut announced).await.is_clone(&started));
}

#[kio::test]
async fn announced_pinned_hands_out_its_identity_after_a_gap() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let first = origin.route("live", options(&identity)).unwrap();
	let mut announced = origin.consume().follow("live", identity.clone()).unwrap();
	assert_eq!(
		available(&mut announced).await.info().identity.as_ref(),
		Some(&identity)
	);
	first.withdraw();
	ended(&mut announced).await;
	none(&mut announced).await;
	first.announce().unwrap();
	assert_eq!(
		available(&mut announced).await.info().identity.as_ref(),
		Some(&identity)
	);
}

#[kio::test]
async fn announced_reports_a_dropped_prepared_answer() {
	let origin = Hop::new(1).unwrap().produce();
	let claim = origin.claim("live", RouteOptions::default()).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();
	let (result, ()) = futures_util::future::join(
		kio::clock::timeout(Duration::from_secs(1), announced.available()),
		async {
			let prepared = requested(&claim).await.route(RouteOptions::hidden()).unwrap();
			drop(prepared);
		},
	)
	.await;
	assert!(matches!(
		result.expect("the selected refusal must answer"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	// The refusing route is not asked again, and the next announcement is handed out.
	let ((), again) = futures_util::future::join(
		none(&mut announced),
		kio::clock::timeout(Duration::from_secs(1), claim.requested()),
	)
	.await;
	assert!(again.is_err(), "the refusing route was asked again");
	drop(claim);
	let identity = Identity::random();
	let _published = origin.route("live", options(&identity)).unwrap();
	assert_eq!(
		available(&mut announced).await.info().identity.as_ref(),
		Some(&identity)
	);
}

async fn refuse(announced: &mut Following, claim: &crate::origin::Claim) {
	let (result, ()) = futures_util::future::join(
		kio::clock::timeout(Duration::from_secs(1), announced.available()),
		async {
			requested(claim)
				.await
				.reject(Error::Stream(crate::StreamError::Unroutable));
		},
	)
	.await;
	assert!(matches!(
		result.expect("the refusal must answer"),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

/// A refusal is asked again once the same identity serves the path over another route.
#[kio::test]
async fn announced_retries_a_refusal_on_another_route_of_the_identity() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let claim = origin.claim("", options(&identity)).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();
	refuse(&mut announced, &claim).await;
	let _exact = origin.route("live", options(&identity)).unwrap();
	assert_eq!(
		available(&mut announced).await.info().identity.as_ref(),
		Some(&identity)
	);
}

/// A refusal is asked again once a covering claim takes over from the refusing one, even when
/// the two announce alike.
#[kio::test]
async fn announced_retries_a_refusal_on_a_covering_claim_announced_alike() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let above = origin.claim("", options(&identity)).unwrap();
	let exact = origin.claim("live", options(&identity)).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();
	refuse(&mut announced, &exact).await;

	drop(exact);
	let served = broadcast::Info::new().produce();
	let (_again, ()) = futures_util::future::join(available(&mut announced), async {
		requested(&above).await.serve(&served);
	})
	.await;
}

/// A refusal is asked again once another handler at the same filing takes over, even when the
/// two announce alike.
#[kio::test]
async fn announced_retries_a_refusal_on_another_handler_announced_alike() {
	let origin = Hop::new(1).unwrap().produce();
	let identity = Identity::random();
	let first = origin.claim("live", options(&identity)).unwrap();
	let mut routes = origin.consume().routes();
	assert_eq!(routes.next().await.unwrap().kind, RouteKind::Start);
	let mut announced = origin.consume().follow("live", None).unwrap();
	refuse(&mut announced, &first).await;
	// The new claim wins while the refusing one still covers the path.
	let second = origin.claim("live", options(&identity)).unwrap();
	refuse(&mut announced, &second).await;
	// Public route listeners see one continuous announcement.
	assert!(
		kio::clock::timeout(Duration::from_secs(1), routes.next())
			.await
			.is_err()
	);

	// Removing the winner selects the first handler again.
	drop(second);
	let served = broadcast::Info::new().produce();
	let (_again, ()) = futures_util::future::join(available(&mut announced), async {
		requested(&first).await.serve(&served);
	})
	.await;
}

/// A refusal is reported once, and the follower then waits for the serving route to change
/// rather than asking the refusing handler again.
#[kio::test]
async fn announced_waits_for_a_route_change_after_a_refusal() {
	let origin = Hop::new(1).unwrap().produce();
	let claim = origin.claim("live", RouteOptions::default()).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();
	let (result, ()) = futures_util::future::join(
		kio::clock::timeout(Duration::from_secs(1), announced.available()),
		async {
			requested(&claim)
				.await
				.reject(Error::Stream(crate::StreamError::NotFound))
		},
	)
	.await;
	assert!(matches!(
		result.expect("the refusal answers"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	none(&mut announced).await;
	let again = kio::clock::timeout(Duration::from_secs(1), claim.requested()).await;
	assert!(again.is_err(), "the refusing handler was asked again");

	// A covering route changes the table but leaves the exact claim selected.
	let _above = origin.claim("", RouteOptions::default()).unwrap();
	none(&mut announced).await;
	let again = kio::clock::timeout(Duration::from_secs(1), claim.requested()).await;
	assert!(again.is_err(), "a lower-ranked claim triggered a retry");

	// A publisher takes the path over from the claim, and is handed out.
	let _publisher = origin.route("live", options(&Identity::random())).unwrap();
	let _served = available(&mut announced).await;
}

/// A refusal by the route that took over from a closed broadcast is not retried when that
/// broadcast's movement is seen: the follower waits for the serving route to change, and
/// still reports the end of what it handed out once the path goes offline.
#[kio::test]
async fn announced_does_not_retry_a_refusal_after_a_takeover() {
	let origin = Hop::new(1).unwrap().produce();
	let dynamic = origin.claim("", options(&Identity::random())).unwrap();
	let exact = origin.route("live", options(&Identity::random())).unwrap();
	let mut announced = origin.consume().follow("live", None).unwrap();
	let _first = available(&mut announced).await;

	drop(exact);
	let (result, ()) = futures_util::future::join(
		kio::clock::timeout(Duration::from_secs(1), announced.available()),
		async {
			requested(&dynamic)
				.await
				.reject(Error::Stream(crate::StreamError::NotFound))
		},
	)
	.await;
	assert!(matches!(
		result.expect("the refusal answers"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	none(&mut announced).await;
	let again = kio::clock::timeout(Duration::from_secs(1), dynamic.requested()).await;
	assert!(again.is_err(), "the refusing handler was asked again");

	// The broadcast handed out before the refusal is still owed its end once the path goes
	// offline.
	drop(dynamic);
	ended(&mut announced).await;
}

/// A path the consumer's scope can never cover fails at once instead of waiting forever.
#[test]
fn follow_refuses_a_path_outside_the_scope() {
	let origin = Hop::new(1).unwrap().produce();
	let scope = Prefixes::from(Prefix::try_from("pool/job/cam").unwrap());
	let scoped = origin.consume().scope("", &scope).unwrap();
	assert!(matches!(
		scoped.path_routes("pool/job"),
		Err(Error::Stream(crate::StreamError::Unauthorized))
	));
}
