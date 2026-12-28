//! How long a path stays followed after its last request.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use moq_net::origin::RouteOptions;
use tower::ServiceExt;

use super::{Config, IDLE_GRACE, Server};

async fn settle() {
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
}

/// A path that never delivered a catalog is forgotten as soon as it is refused, while a request
/// under way still holds its own.
#[tokio::test(start_paused = true)]
async fn a_name_without_a_catalog_is_not_retained() {
	let origin = moq_tokio::origin::spawn();
	// Answers each path with a broadcast that never lists anything.
	let claim = origin.claim("live", Default::default()).unwrap();
	tokio::spawn(async move {
		let mut routes = Vec::new();
		while let Some(request) = claim.requested().await {
			let route = request.route(RouteOptions::hidden()).unwrap();
			route.announce().unwrap();
			routes.push((route.broadcast().requests(), route));
		}
	});
	let server = Server::spawned(origin.consume(), Config::default());

	for file in ["master.m3u8", "manifest.mpd", "@x/video/x/media.m3u8"] {
		for n in 0..4 {
			let uri = format!("/live/{n}/{file}");
			let request = Request::get(&uri).body(Body::empty()).unwrap();
			let response = server.router().oneshot(request);
			tokio::pin!(response);
			// Past the wait for its catalog, so the path is followed while the request waits on.
			if !file.starts_with('@') {
				let waiting = kio::clock::timeout(super::RESOLVE_TIMEOUT + Duration::from_secs(1), &mut response);
				assert!(waiting.await.is_err(), "{uri} answered early");
				assert_eq!(
					server.inner.broadcasts.lock().unwrap().followed.len(),
					1,
					"{uri} is not followed"
				);
			}
			assert_eq!(response.await.unwrap().status(), StatusCode::NOT_FOUND, "{uri}");
			settle().await;
			assert!(
				server.inner.broadcasts.lock().unwrap().followed.is_empty(),
				"{uri} was retained"
			);
		}
	}
}

/// A broadcast whose catalog arrived but whose media is not listable yet keeps warming up between
/// refused requests, though they never extend its one linger.
#[tokio::test(start_paused = true)]
async fn a_slow_broadcast_warms_up_between_requests() {
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("live", RouteOptions::default()).unwrap();
	let _requests = route.broadcast().requests();
	let track = route
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut listing = moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default());
	let mut catalog: hang::Catalog = hang::Catalog::default();
	let video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	catalog.video.renditions.insert("video".into(), video);
	listing.update(&catalog, moq_net::Timestamp::ZERO).unwrap();
	settle().await;
	let server = Server::spawned(origin.consume(), Config::default());
	let refused = async || {
		let request = Request::get("/live/master.m3u8").body(Body::empty()).unwrap();
		let response = server.router().oneshot(request).await.unwrap();
		assert_eq!(response.status(), StatusCode::NOT_FOUND);
		settle().await;
	};

	refused().await;
	let followed = std::sync::Arc::downgrade(&server.inner.broadcasts.lock().unwrap().followed["live"]);
	refused().await;
	assert_ne!(followed.strong_count(), 0, "the retry started over");

	let half = (Config::default().export.window + IDLE_GRACE) / 2;
	for _ in 0..3 {
		kio::clock::sleep(half).await;
		refused().await;
	}
	assert_eq!(followed.strong_count(), 0, "refused requests kept the path followed");
}

/// A replacement that never serves does not cost the players of the identity it replaced their
/// URLs, which last a linger from the replacement's request.
#[tokio::test(start_paused = true)]
async fn an_unserving_replacement_keeps_the_served_identity() {
	let origin = moq_tokio::origin::spawn();
	let server = Server::spawned(origin.consume(), Config::default());
	let old = origin.route("live", RouteOptions::default()).unwrap();
	let token = crate::export::token(&old.identity());
	settle().await;
	drop(server.broadcaster("live").await.expect("announced"));

	let new = origin.route("live", RouteOptions::default()).unwrap();
	let replacement = crate::export::token(&new.identity());
	loop {
		let current = server.current("live", false).await.expect("serving");
		if *current.broadcaster.token() == replacement {
			break;
		}
		drop(current);
		kio::clock::sleep(Duration::from_millis(100)).await;
	}
	settle().await;
	assert!(server.identity("live", &token, false).await.unwrap().is_some());

	kio::clock::sleep(Config::default().export.window + IDLE_GRACE + Duration::from_secs(1)).await;
	settle().await;
	assert!(server.inner.broadcasts.lock().unwrap().followed.is_empty());
}
