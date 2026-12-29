//! Cold requests share one upstream resolution, with an independent lease per response.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::poll;
use moq_net::origin::RouteOptions;

use super::{RESOLVE_TIMEOUT, Server, Unserved};

const NAME: &str = "live/show";

#[tokio::test(start_paused = true)]
async fn cold_requests_share_the_resolution_but_not_their_leases() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.current(NAME, false));
	let mut second = Box::pin(server.current(NAME, true));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	assert!(poll!(&mut second).is_pending());
	// The origin itself coalesces requests, so counting claim requests alone would miss
	// duplicate resolvers and catalog probes.
	assert_eq!(server.inner.broadcasts.lock().unwrap().pending[NAME].strong_count(), 2);
	let route = request.route(RouteOptions::default()).unwrap();
	let first = first.await.unwrap();
	assert!(server.inner.broadcasts.lock().unwrap().pending.is_empty());
	let followed = first.lease.followed.upgrade().unwrap();
	assert_eq!(first.broadcaster.token(), &crate::export::token(&route.identity()));
	drop(first.used());
	// Even after the first response drops and its idle deadline has elapsed, the waiter
	// that has yet to poll the shared result must keep this very follower installed.
	assert!(!server.inner.forget_idle(NAME, &followed, Duration::ZERO));
	let second = second.await.unwrap();
	assert!(followed.current().0.is_clone(&second.broadcaster));
	assert!(!second.lease.served.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn the_second_waiter_finishes_after_the_first_cancels() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.broadcaster(NAME));
	let mut second = Box::pin(server.broadcaster(NAME));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	assert!(poll!(&mut second).is_pending());
	drop(first);
	assert!(request.poll_unwanted(&kio::Waiter::noop()).is_pending());
	let route = request.route(RouteOptions::default()).unwrap();
	let served = second.await.unwrap();
	assert_eq!(served.token(), &crate::export::token(&route.identity()));
	assert!(served.is_watching());
	assert!(server.inner.broadcasts.lock().unwrap().pending.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_last_cancellation_releases_the_upstream_request() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.broadcaster(NAME));
	let mut second = Box::pin(server.broadcaster(NAME));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	assert!(poll!(&mut second).is_pending());
	drop(second);
	assert!(request.poll_unwanted(&kio::Waiter::noop()).is_pending());
	drop(first);
	request.unwanted().await;
	assert!(server.inner.broadcasts.lock().unwrap().pending.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_late_waiter_shares_the_original_deadline() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.broadcaster(NAME));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	tokio::time::advance(RESOLVE_TIMEOUT / 2).await;
	let mut second = Box::pin(server.broadcaster(NAME));
	assert!(poll!(&mut second).is_pending());
	assert!(first.await.is_none());
	assert!(server.inner.broadcasts.lock().unwrap().pending.is_empty());
	request.unwanted().await;
	assert!(poll!(&mut second).is_ready());
}

#[tokio::test(start_paused = true)]
async fn a_late_drop_after_refusal_keeps_the_new_resolution() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.current(NAME, false));
	let mut late = Box::pin(server.current(NAME, false));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	assert!(poll!(&mut late).is_pending());
	request.reject(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
	assert_eq!(first.await.err(), Some(Unserved::NotLive));
	assert!(server.inner.broadcasts.lock().unwrap().pending.is_empty());

	let mut next = Box::pin(server.broadcaster(NAME));
	assert!(poll!(&mut next).is_pending());
	let next_request = claim.requested().await.unwrap();
	drop(late);
	assert!(server.inner.broadcasts.lock().unwrap().pending.contains_key(NAME));
	let route = next_request.route(RouteOptions::default()).unwrap();
	assert_eq!(next.await.unwrap().token(), &crate::export::token(&route.identity()));
}

#[tokio::test(start_paused = true)]
async fn a_takeover_during_a_shared_catalog_probe_is_resolved_again() {
	let origin = moq_tokio::origin::spawn();
	let old = origin.route(NAME, RouteOptions::default()).unwrap();
	let mut requests = old.broadcast().requests();
	let server = Server::spawned(origin.consume(), Default::default());
	let first = Box::pin(server.current(NAME, true));
	let probe = Box::pin(requests.requested_track());
	let futures_util::future::Either::Left((probe, first)) = futures_util::future::select(probe, first).await else {
		panic!("resolved before the catalog probe");
	};
	let probe = probe.unwrap();
	assert_eq!(probe.name(), hang::Catalog::DEFAULT_NAME);

	// A replacement takes over while the first probe is outstanding. A second
	// request joins that probe before the old publisher answers it.
	let new = origin.route(NAME, RouteOptions::default()).unwrap();
	let mut second = Box::pin(server.current(NAME, true));
	assert!(poll!(&mut second).is_pending());
	let _catalog = probe.accept(hang::Catalog::default_track_info());
	let first = first.await.unwrap();
	assert_eq!(first.broadcaster.token(), &crate::export::token(&old.identity()));

	// Wait for the follower to end the first identity before polling the other waiter.
	assert!(first.broadcaster.renditions().next().await.unwrap().is_none());
	assert_eq!(
		second.await.unwrap().broadcaster.token(),
		&crate::export::token(&new.identity())
	);
}

#[tokio::test(start_paused = true)]
async fn handoff_protects_the_path_without_starting_its_linger() {
	let origin = moq_tokio::origin::spawn();
	let claim = origin.claim("live", Default::default()).unwrap();
	let server = Server::spawned(origin.consume(), Default::default());
	let mut first = Box::pin(server.followed(NAME));
	let mut late = Box::pin(server.followed(NAME));
	assert!(poll!(&mut first).is_pending());
	let request = claim.requested().await.unwrap();
	assert!(poll!(&mut late).is_pending());
	let route = request.route(RouteOptions::hidden()).unwrap();
	let track = route
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut listing = moq_json::snapshot::Producer::new(track, Default::default());
	let mut catalog: hang::Catalog = Default::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	catalog.video.renditions.insert(
		"video".into(),
		hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
	);
	listing.update(&catalog, moq_net::Timestamp::ZERO).unwrap();
	route.announce().unwrap();
	let first = first.await.unwrap();
	let followed = first.followed.clone();
	assert!(followed.current().0.renditions().next().await.unwrap().is_some());
	assert!(followed.current().0.is_catalogued());
	drop(late);
	assert!(followed.identities.lock().unwrap().used.is_none());
	assert_eq!(*followed.leases.read(), 1);
	assert!(Arc::ptr_eq(
		&server.inner.broadcasts.lock().unwrap().followed[NAME],
		&followed
	));
	drop(first);
	assert!(followed.identities.lock().unwrap().used.is_some());
}
