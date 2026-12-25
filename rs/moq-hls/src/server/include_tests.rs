use moq_net::frame::Frame;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hang::catalog::{AudioCodec, AudioConfig, Include, VideoCodec, VideoConfig};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Identity, Timestamp, track};
use tower::ServiceExt;

use super::{Config, READY_TIMEOUT, Server};
use crate::export::{Kind, Route, include::Lookup};

struct Published {
	route: moq_net::origin::Route,
	catalog: moq_json::snapshot::Producer<Catalog>,
	video: track::Producer,
	audio: track::Producer,
}

fn catalog() -> Catalog {
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	let mut video = VideoConfig::new(VideoCodec::VP8);
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	video.bitrate = Some(500_000);
	catalog.video.renditions.insert("same".into(), video);
	let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	audio.track = Some("audio".into());
	catalog.audio.renditions.insert("sound".into(), audio);
	catalog
}

fn publish(origin: &moq_net::origin::Producer, path: &str, identity: &Identity, value: &Catalog) -> Published {
	let mut published = announce(origin, path, identity);
	published.catalog.update(value, Timestamp::ZERO).unwrap();
	published
}

fn announce(origin: &moq_net::origin::Producer, path: &str, identity: &Identity) -> Published {
	let route = origin
		.route(
			path,
			moq_net::origin::RouteOptions::hidden().with_identity(identity.clone(), 0),
		)
		.unwrap();
	let publication = route.broadcast();
	let track = publication
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let catalog = moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
	let video = publication
		.create_track("same", hang::container::track_info(1))
		.unwrap();
	// Separate tracks allow the test to observe exactly which rendition is requested.
	let audio = publication
		.create_track("audio", hang::container::track_info(2))
		.unwrap();
	route.announce().unwrap();
	Published {
		route,
		catalog,
		video,
		audio,
	}
}

fn frames(track: &track::Producer, first: u64) {
	for sequence in first..first + 3 {
		// Keyed by its first frame's pts.
		let timestamp = Timestamp::from_secs(sequence * 2).unwrap();
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: bytes::Bytes::from_static(if track.name() == "audio" {
				&[0xf8, 0xff, 0xfe]
			} else {
				&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]
			}),
		}
		.encode(&mut buf)
		.unwrap();
		track
			.append_group(Frame::new(timestamp, buf.freeze()))
			.unwrap()
			.finish()
			.unwrap();
	}
}

async fn request(server: &Server, uri: &str) -> (StatusCode, String) {
	let response = server
		.router()
		.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
		.await
		.unwrap();
	let status = response.status();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	(status, String::from_utf8_lossy(&body).into_owned())
}

async fn master(server: &Server, contains: &str, present: bool) -> String {
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(10));
	loop {
		let (status, body) = request(server, "/room/live/master.m3u8?jwt=viewer").await;
		if status == StatusCode::OK && body.contains(contains) == present {
			return body;
		}
		assert!(
			kio::clock::now() < deadline,
			"master never reached {contains:?} = {present}: {status} {body}"
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
}

fn parent_catalog() -> Catalog {
	let mut catalog = catalog();
	catalog.audio.renditions.get_mut("sound").unwrap().track = Some("audio".into());
	catalog.include.insert(
		"rung/a".into(),
		Include::new(moq_net::path::Relative::new("./ladder").unwrap()),
	);
	catalog
}

#[tokio::test(start_paused = true)]
async fn the_first_master_waits_for_the_included_catalog_without_demanding_media() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	let parent = publish(&origin, "room/live", &root, &value);
	frames(&parent.video, 0);
	let mut child = announce(&origin, "room/ladder", &Identity::random());
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	broadcaster.ready().await;
	let mut demand = child.catalog.demand();
	while !demand.wanted_changed().await.unwrap() {}

	let mut first = std::pin::pin!(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(&mut first).is_pending());
	child
		.catalog
		.update(&catalog(), Timestamp::from_secs(1).unwrap())
		.unwrap();
	let start = kio::clock::now();
	let (status, body) = first.await;
	assert!(start.elapsed() < READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(
		body.contains(&format!("@{}/video/same/", crate::export::token(&root))),
		"{body}"
	);
	assert!(body.contains("include/rung%2Fa/video/same/"), "{body}");
	assert!(!child.video.demand().wanted());
	assert!(!child.audio.demand().wanted());
}

#[tokio::test(start_paused = true)]
async fn the_first_master_waits_for_every_included_binding() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.video.renditions.clear();
	value.audio.renditions.clear();
	value.include.insert(
		"first".into(),
		Include::new(moq_net::path::Relative::new("./first").unwrap()),
	);
	let _parent = publish(&origin, "room/live", &Identity::random(), &value);
	let first = Identity::random();
	let _first = publish(&origin, "room/first", &first, &catalog());
	let other = origin.claim("room/other", Default::default()).unwrap();
	let mut value = catalog();
	value.video.renditions.get_mut("same").unwrap().broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	let _child = publish(&origin, "room/ladder", &Identity::random(), &value);
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "first".into(),
		token: crate::export::token(&first).to_string(),
	};
	broadcaster
		.include(&at, crate::export::Kind::Video, "same")
		.await
		.unwrap();
	let binding = other.requested().await.unwrap();
	let mut pending = std::pin::pin!(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(&mut pending).is_pending());
	binding.serve(moq_net::broadcast::Info::new().produce());
	let start = kio::clock::now();
	let (status, body) = pending.await;
	assert!(start.elapsed() < READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("include/first/video/same/"), "{body}");
	assert!(body.contains("include/rung%2Fa/video/same/"), "{body}");
}

/// An include that settled before is waited on again once its catalog adds an unresolved rung.
#[tokio::test(start_paused = true)]
async fn a_later_master_waits_for_a_rung_an_include_added() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.video.renditions.clear();
	value.audio.renditions.clear();
	let _parent = publish(&origin, "room/live", &Identity::random(), &value);
	let mut value = catalog();
	let mut child = publish(&origin, "room/ladder", &Identity::random(), &value);
	let other = origin.claim("room/other", Default::default()).unwrap();
	let server = Server::new(origin.consume(), Default::default());
	let (status, body) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("include/rung%2Fa/video/same/"), "{body}");

	let mut added = value.video.renditions["same"].clone();
	added.broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	value.video.renditions.insert("added".into(), added);
	child.catalog.update(&value, Timestamp::from_secs(1).unwrap()).unwrap();
	let binding = other.requested().await.unwrap();
	let mut later = std::pin::pin!(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(&mut later).is_pending());
	binding.serve(moq_net::broadcast::Info::new().produce());
	let start = kio::clock::now();
	let (status, body) = later.await;
	assert!(start.elapsed() < READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("include/rung%2Fa/video/added/"), "{body}");
}

#[tokio::test(start_paused = true)]
async fn an_offline_include_waits_only_when_it_could_supply_the_first_variant() {
	for own in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let mut value = parent_catalog();
		value.audio.renditions.clear();
		if !own {
			value.video.renditions.clear();
		}
		let parent = publish(&origin, "room/live", &Identity::random(), &value);
		frames(&parent.video, 0);
		let server = Server::new(origin.consume(), Default::default());
		let start = kio::clock::now();
		let (status, body) = request(&server, "/room/live/master.m3u8").await;
		if own {
			assert_eq!(status, StatusCode::OK, "{body}");
			assert!(start.elapsed() < READY_TIMEOUT);
		} else {
			assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
			assert_eq!(start.elapsed(), READY_TIMEOUT);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn a_denied_include_does_not_cut_short_the_wait_for_the_parents_interval() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	value.sync.interval = None;
	let mut parent = publish(&origin, "room/live", &Identity::random(), &value);
	let prefixes = moq_net::Prefixes::from("room/live".parse::<moq_net::Prefix>().unwrap());
	let server = Server::new(origin.consume().scope("", &prefixes).unwrap(), Default::default());
	let _broadcaster = server.broadcaster("room/live").await.unwrap();
	let mut demand = parent.video.demand();
	while !demand.wanted_changed().await.unwrap() {}
	let mut first = std::pin::pin!(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(&mut first).is_pending());
	frames(&parent.video, 0);
	value.sync.interval = Some(Duration::from_secs(2));
	parent.catalog.update(&value, Timestamp::from_secs(1).unwrap()).unwrap();
	let start = kio::clock::now();
	let (status, body) = first.await;
	assert!(start.elapsed() < READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("/video/same/media.m3u8"), "{body}");
}

#[tokio::test(start_paused = true)]
async fn an_empty_or_denied_include_settles_even_without_own_variants() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.video.renditions.clear();
	value.audio.renditions.clear();
	let _parent = publish(&origin, "room/live", &Identity::random(), &value);
	let _child = publish(&origin, "room/ladder", &Identity::random(), &Catalog::default());
	let prefixes = moq_net::Prefixes::from("room/live".parse::<moq_net::Prefix>().unwrap());
	for viewer in [origin.consume(), origin.consume().scope("", &prefixes).unwrap()] {
		let server = Server::new(viewer, Default::default());
		let start = kio::clock::now();
		let (status, body) = request(&server, "/room/live/master.m3u8").await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
		assert!(start.elapsed() < READY_TIMEOUT);
	}
}

#[tokio::test(start_paused = true)]
async fn an_include_does_not_hide_the_parents_first_variants() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	let _include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: child_url.to_string(),
	};
	assert!(matches!(
		broadcaster
			.include(&at, crate::export::Kind::Video, "same")
			.await
			.unwrap(),
		crate::export::include::Lookup::Found(_)
	));
	let mut pending = Box::pin(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(pending.as_mut()).is_pending());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let (status, body) = pending.await;
	assert_eq!(status, StatusCode::OK);
	assert!(body.contains(&format!("@{root_url}/video/same/media.m3u8")));
	assert!(body.contains(&format!("include/rung%2Fa/video/same/@{child_url}/media.m3u8")));
}

#[tokio::test(start_paused = true)]
async fn an_idle_predecessor_does_not_strand_a_requested_reconfigure() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let mut value = catalog();
	let mut include = publish(&origin, "room/ladder", &child, &value);
	frames(&include.video, 0);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	assert_eq!(request(&server, &uri).await.0, StatusCode::OK);
	let next = include
		.route
		.broadcast()
		.create_track("next", hang::container::track_info(1))
		.unwrap();
	let video = value.video.renditions.get_mut("same").unwrap();
	video.track = Some("next".into());
	video.coded_width = Some(640);
	include
		.catalog
		.update(&value, Timestamp::from_secs(1).unwrap())
		.unwrap();
	master(&server, "RESOLUTION=640x240", true).await;
	// The new response lists the predecessor's retained rows while waiting for its
	// last pending segment. Its body keeps the replacement requested past that idle window.
	let held = server
		.router()
		.oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
		.await
		.unwrap();
	assert_eq!(held.status(), StatusCode::OK);
	tokio::time::advance(Duration::from_secs(21)).await;
	let mut demand = next.demand();
	kio::clock::timeout(Duration::from_secs(1), async {
		while !demand.wanted_changed().await.unwrap() {}
	})
	.await
	.expect("the requested replacement must start after the idle predecessor releases");
	assert!(!include.video.demand().wanted());
	frames(&next, 3);
	drop(held);
}

#[tokio::test(start_paused = true)]
async fn a_finished_parent_catalog_keeps_its_includes() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let _include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(origin.consume(), Default::default());
	let listed = format!("include/rung%2Fa/video/same/@{child_url}");
	master(&server, &listed, true).await;
	// A clean end freezes the final catalog, entries included.
	let _finished = parent.catalog.finish().unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	master(&server, &listed, true).await;
}

#[tokio::test(start_paused = true)]
async fn a_dropped_parent_catalog_stops_its_includes() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let Published {
		route: _parent,
		catalog: parent_catalog_track,
		video,
		audio,
	} = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&video, 0);
	frames(&audio, 0);
	let include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	drop(parent_catalog_track);
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(10));
	// A live include's playlist waits for media this test never writes, so bound each request.
	while !matches!(
		kio::clock::timeout(Duration::from_secs(1), request(&server, &uri)).await,
		Ok((StatusCode::NOT_FOUND, _))
	) {
		assert!(kio::clock::now() < deadline, "the include outlived its parent catalog");
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	assert!(!request(&server, "/room/live/master.m3u8").await.1.contains("include/"));
	let mut catalog = include.catalog.demand();
	kio::clock::timeout(Duration::from_secs(1), async {
		while catalog.wanted_changed().await.unwrap() {}
	})
	.await
	.expect("the include catalog is released");
}

#[tokio::test(start_paused = true)]
async fn idle_release_waits_out_the_playlist_window() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let include = publish(&origin, "room/ladder", &child, &catalog());
	frames(&include.video, 0);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	assert_eq!(request(&server, &uri).await.0, StatusCode::OK);
	let settle = || kio::clock::sleep(Duration::from_millis(10));
	settle().await;
	// Three target durations (12 s) would forget rows the 16 s window still lists.
	tokio::time::advance(Duration::from_secs(13)).await;
	settle().await;
	assert!(include.video.demand().wanted());
	tokio::time::advance(Duration::from_secs(8)).await;
	settle().await;
	assert!(!include.video.demand().wanted());
}

#[tokio::test(start_paused = true)]
async fn idle_release_keeps_an_ended_playlists_inherited_segments() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let mut value = catalog();
	let mut include = publish(&origin, "room/ladder", &child, &value);
	frames(&include.video, 0);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	assert_eq!(request(&server, &uri).await.0, StatusCode::OK);
	// Reconfigure onto another track; the predecessor ends with its own track.
	let next = include
		.route
		.broadcast()
		.create_track("next", hang::container::track_info(1))
		.unwrap();
	let video = value.video.renditions.get_mut("same").unwrap();
	video.track = Some("next".into());
	video.coded_width = Some(640);
	include
		.catalog
		.update(&value, Timestamp::from_secs(1).unwrap())
		.unwrap();
	master(&server, "RESOLUTION=640x240", true).await;
	let _video = include.video.finish().unwrap();
	let held = server
		.router()
		.oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
		.await
		.unwrap();
	assert_eq!(held.status(), StatusCode::OK);
	frames(&next, 3);
	let _next = next.finish().unwrap();
	drop(held);
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(10));
	let ended = loop {
		let (status, playlist) = request(&server, &uri).await;
		if status == StatusCode::OK && playlist.contains("#EXT-X-ENDLIST") {
			break playlist;
		}
		assert!(
			kio::clock::now() < deadline,
			"the playlist never ended: {status} {playlist}"
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	};
	assert!(ended.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{ended}");
	assert!(ended.contains("#EXT-X-DISCONTINUITY"), "{ended}");
	// Past the idle window, the ended playlist still lists its predecessor's segments.
	// Let the idle task start its timer, and run once it fires, before a request renews demand.
	kio::clock::sleep(Duration::from_millis(10)).await;
	tokio::time::advance(Duration::from_secs(21)).await;
	kio::clock::sleep(Duration::from_millis(10)).await;
	let (status, after) = request(&server, &uri).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(after, ended);
	// The finished window keeps the track pin its retained groups are read through.
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: child_url.to_string(),
	};
	let crate::export::include::Lookup::Found(rendition) = broadcaster
		.include(&at, crate::export::Kind::Video, "same")
		.await
		.unwrap()
	else {
		panic!("expected include rendition to be found");
	};
	assert!(rendition.pinned());
}

#[tokio::test(start_paused = true)]
async fn an_include_rendition_whose_broadcast_failed_is_not_listed() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let other = origin
		.claim("room/other", moq_net::origin::RouteOptions::default())
		.unwrap();
	let child = Identity::random();
	let mut value = catalog();
	value.audio.renditions.clear();
	value.video.renditions.get_mut("same").unwrap().broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	let _include = publish(&origin, "room/ladder", &child, &value);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, &format!("@{root_url}/video/same"), true).await;
	// Not a denial, but its media still can't be read.
	kio::clock::timeout(Duration::from_secs(5), other.requested())
		.await
		.expect("the binding never asked")
		.unwrap()
		.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
	kio::clock::sleep(Duration::from_secs(1)).await;
	let listed = master(&server, &format!("@{root_url}/video/same"), true).await;
	assert!(!listed.contains("include/"), "{listed}");
}

#[tokio::test(start_paused = true)]
async fn an_include_answers_the_master_when_no_own_rendition_is_listable() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let mut value = parent_catalog();
	value.video.renditions.get_mut("same").unwrap().enabled = false;
	value.audio.renditions.get_mut("sound").unwrap().enabled = false;
	let _parent = publish(&origin, "room/live", &root, &value);
	let _include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: child_url.to_string(),
	};
	assert!(matches!(
		broadcaster
			.include(&at, crate::export::Kind::Video, "same")
			.await
			.unwrap(),
		crate::export::include::Lookup::Found(_)
	));
	// Disabled own renditions can't be listed, so the master needn't wait out its timeout.
	let start = kio::clock::now();
	let (status, body) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(
		body.contains(&format!("include/rung%2Fa/video/same/@{child_url}")),
		"{body}"
	);
	assert!(kio::clock::now() - start < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn an_include_rendition_is_listed_once_its_broadcast_resolves() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	// The include's only rendition reads a sibling whose route has not answered yet.
	let other = origin
		.claim("room/other", moq_net::origin::RouteOptions::default())
		.unwrap();
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let mut value = catalog();
	value.audio.renditions.clear();
	value.video.renditions.get_mut("same").unwrap().broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	let _include = publish(&origin, "room/ladder", &child, &value);
	let server = Server::new(origin.consume(), Default::default());
	let start = kio::clock::now();
	let (status, listed) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(start.elapsed(), READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{listed}");
	assert!(listed.contains(&format!("@{root_url}/video/same")), "{listed}");
	assert!(
		!listed.contains("include/"),
		"a pending binding may yet be denied: {listed}"
	);
	let request = kio::clock::timeout(Duration::from_secs(5), other.requested())
		.await
		.expect("the binding never asked")
		.unwrap();
	request.serve(moq_net::broadcast::Info::new().produce());
	master(&server, &format!("include/rung%2Fa/video/same/@{child_url}"), true).await;
}

// An include's first encode has no deadline, but its last segment's cut does.
#[tokio::test(start_paused = true)]
async fn an_ended_include_does_not_wait_forever_for_its_last_cut() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let (root_url, child_url) = (crate::export::token(&root), crate::export::token(&child));
	let _parent = publish(&origin, "room/live", &root, &parent_catalog());
	let include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(
		origin.consume(),
		Config {
			low_latency: true,
			..Default::default()
		},
	);
	let prefix = format!("@{root_url}/include/rung%2Fa/video/same/@{child_url}");
	master(&server, &prefix, true).await;
	frames(&include.video, 0);
	let uri = format!("/room/live/{prefix}/media.m3u8");
	assert_eq!(request(&server, &uri).await.0, StatusCode::OK);

	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = Route::parse(&uri).unwrap().include.unwrap();
	let found = broadcaster.include(&at, Kind::Video, "same").await.unwrap();
	let Lookup::Found(rendition) = found else {
		panic!("the include is listed")
	};
	let _demand = rendition.request(true);
	rendition.stall_cuts();
	rendition.end();
	rendition.close();
	let (status, playlist) = kio::clock::timeout(READY_TIMEOUT, request(&server, &uri))
		.await
		.expect("the final playlist stalled");
	assert_eq!(status, StatusCode::OK, "{playlist}");
	assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn listing_is_catalog_only_and_requests_own_the_lazy_media_lifetime() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let mut child_catalog = catalog();
	child_catalog.audio.renditions.get_mut("sound").unwrap().track = Some("audio".into());
	let include = publish(&origin, "room/ladder", &child, &child_catalog);
	let server = Server::new(
		origin.consume(),
		Config {
			low_latency: true,
			..Default::default()
		},
	);
	let prefix = format!("@{root_url}/include/rung%2Fa");
	let listed = master(&server, &prefix, true).await;
	assert!(listed.contains(&format!("@{root_url}/video/same/media.m3u8?jwt=viewer")));
	assert!(listed.contains(&format!("{prefix}/video/same/@{child_url}/media.m3u8?jwt=viewer")));
	assert!(listed.contains("NAME=\"rung/a/sound\""));
	assert!(!include.video.demand().wanted());
	assert!(!include.audio.demand().wanted());
	assert!(include.catalog.demand().wanted());

	let root_media = format!("/room/live/@{root_url}/video/same/media.m3u8?jwt=viewer&_HLS_skip=YES");
	let (status, root_playlist) = request(&server, &root_media).await;
	assert_eq!(status, StatusCode::OK, "{root_playlist}");
	assert!(!root_playlist.contains("RENDITION-REPORT"));
	assert!(!include.video.demand().wanted());
	assert!(!include.audio.demand().wanted());

	let uri = format!("/room/live/{prefix}/video/same/@{child_url}/media.m3u8");
	let mut pending = Box::pin(request(&server, &uri));
	assert!(futures::poll!(pending.as_mut()).is_pending());
	let mut demand = include.video.demand();
	while !demand.wanted_changed().await.unwrap() {}
	assert!(!include.audio.demand().wanted());
	// The idle window is 20 s (the 16 s playlist window plus TARGETDURATION 4), and this first
	// encode is slower than all of it.
	tokio::time::advance(Duration::from_secs(21)).await;
	assert!(futures::poll!(pending.as_mut()).is_pending());
	assert!(include.video.demand().wanted());
	// Renew the root after its index went idle. Reports may read an existing
	// index, but must never start the other included track.
	assert_eq!(request(&server, &root_media).await.0, StatusCode::OK);
	frames(&include.video, 0);
	let (status, playlist) = pending.await;
	assert_eq!(status, StatusCode::OK, "{playlist}");
	assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:0"));
	assert!(playlist.contains("#EXT-X-TARGETDURATION:4"));
	assert!(!playlist.contains("#EXT-X-ENDLIST"));
	assert!(
		playlist.contains(&format!(
			"#EXT-X-RENDITION-REPORT:URI=\"../../../../../../@{root_url}/video/same/media.m3u8\",LAST-MSN="
		)),
		"{playlist}"
	);
	let (_, root_playlist) = request(&server, &root_media).await;
	assert!(
		root_playlist.contains(&format!(
			"#EXT-X-RENDITION-REPORT:URI=\"../../../{prefix}/video/same/@{child_url}/media.m3u8?jwt=viewer\",LAST-MSN="
		)),
		"{root_playlist}"
	);
	assert!(!root_playlist.contains("_HLS_"));
	assert!(!include.audio.demand().wanted());
	let held = server
		.router()
		.oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
		.await
		.unwrap();
	assert_eq!(held.status(), StatusCode::OK);
	tokio::time::advance(Duration::from_secs(21)).await;
	assert!(include.video.demand().wanted(), "a slow body still holds demand");
	drop(held);
	// The reload window starts at completion, and another request renews it.
	tokio::time::advance(Duration::from_secs(19)).await;
	assert!(include.video.demand().wanted());
	assert_eq!(request(&server, &uri).await.0, StatusCode::OK);
	tokio::time::advance(Duration::from_secs(19)).await;
	assert!(include.video.demand().wanted());
	tokio::time::advance(Duration::from_secs(2)).await;
	while demand.wanted_changed().await.unwrap() {}
	assert!(!include.audio.demand().wanted());
	// A later request creates fresh demand and indexes later segments on the same grid.
	let mut resumed = Box::pin(request(&server, &uri));
	assert!(futures::poll!(resumed.as_mut()).is_pending());
	while !demand.wanted_changed().await.unwrap() {}
	frames(&include.video, 3);
	let (status, playlist) = resumed.await;
	assert_eq!(status, StatusCode::OK);
	assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:3"), "{playlist}");
	assert!(!include.audio.demand().wanted());
	// Neither the DASH manifest nor the recorder cursor expands the include.
	assert!(!request(&server, "/room/live/manifest.mpd").await.1.contains("include"));
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let mut recorder = broadcaster.renditions();
	for _ in 0..2 {
		assert!(recorder.next().await.unwrap().is_some());
	}
	assert!(futures::poll!(Box::pin(recorder.next()).as_mut()).is_pending());
	drop((broadcaster, server));
	while demand.wanted_changed().await.unwrap() {}
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn a_late_identity_replaces_an_include_entry() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let first = Identity::random();
	let first_url = crate::export::token(&first);
	let second = Identity::random();
	let second_url = crate::export::token(&second);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", false).await;
	// A cold lookup for a specific identity still waits for its first announcement.
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: first_url.to_string(),
	};
	let mut lookup = std::pin::pin!(broadcaster.include(&at, crate::export::Kind::Video, "same"));
	assert!(futures::poll!(&mut lookup).is_pending());
	let old = publish(&origin, "room/ladder", &first, &catalog());
	assert!(matches!(
		lookup.await.unwrap(),
		crate::export::include::Lookup::Found(_)
	));
	let old_uri = format!("include/rung%2Fa/video/same/@{first_url}");
	master(&server, &old_uri, true).await;
	assert!(!old.video.demand().wanted());
	let new = publish(&origin, "room/ladder", &second, &catalog());
	let new_uri = format!("include/rung%2Fa/video/same/@{second_url}");
	let listed = master(&server, &new_uri, true).await;
	assert!(!listed.contains(&old_uri));
	assert!(!new.video.demand().wanted());
	assert_eq!(
		request(&server, &format!("/room/live/@{root_url}/{old_uri}/media.m3u8")).await,
		(StatusCode::NOT_FOUND, "publisher identity not live".into())
	);
	assert_eq!(
		request(
			&server,
			&format!("/room/live/@{root_url}/include/rung%2Fa/video/missing/@{second_url}/media.m3u8")
		)
		.await,
		(StatusCode::NOT_FOUND, "unknown rendition".into())
	);
	assert_eq!(
		request(
			&server,
			&format!("/room/live/@{root_url}/include/missing/video/same/@{second_url}/media.m3u8")
		)
		.await,
		(StatusCode::NOT_FOUND, "unknown rendition".into())
	);
	drop((old, new));
	master(&server, "include/", false).await;
	assert_eq!(
		request(&server, &format!("/room/live/@{root_url}/{new_uri}/media.m3u8")).await,
		(StatusCode::NOT_FOUND, "publisher identity not live".into())
	);
}

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn includes_take_the_roots_grid_and_denied_ones_are_not_advertised() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	// The include declares its own interval, which HLS ignores for the root's.
	let mut value = catalog();
	value.sync.interval = Some(Duration::from_secs(1));
	let include = publish(&origin, "room/ladder", &child, &value);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let prefixes = moq_net::Prefixes::from("room/live".parse::<moq_net::Prefix>().unwrap());
	let denied = Server::new(origin.consume().scope("", &prefixes).unwrap(), Default::default());
	master(&denied, "include/", false).await;
	for (viewer, expected) in [(&server, vec![&child, &root]), (&denied, vec![&root])] {
		let broadcaster = viewer.broadcaster("room/live").await.unwrap();
		let (_, sources) = broadcaster.master_playlist_with_sources(None);
		assert!(sources.is_shareable());
		assert_eq!(sources.len(), expected.len());
		assert!(sources.clone().into_iter().eq((&sources).into_iter().cloned()));
		let ids: Vec<_> = sources.iter().map(|source| source.identity.as_ref().unwrap()).collect();
		assert_eq!(ids, expected);
	}
	// A segment URL of this build's rules, since another's answers 404 before anything is looked up.
	let segment = format!("seg/r{}-abcd.0.m4s", crate::export::RULES);
	for resource in ["media.m3u8", "init.abcd.mp4", &segment] {
		assert_eq!(
			request(
				&denied,
				&format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/{resource}")
			)
			.await
			.0,
			StatusCode::FORBIDDEN
		);
	}
	assert!(!include.video.demand().wanted());
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	let mut pending = Box::pin(request(&server, &uri));
	assert!(futures::poll!(pending.as_mut()).is_pending());
	let mut demand = include.video.demand();
	kio::clock::timeout(Duration::from_secs(10), async {
		while !demand.wanted_changed().await.unwrap() {}
	})
	.await
	.expect("the request never demanded the include's media");
	frames(&include.video, 0);
	let (status, playlist) = kio::clock::timeout(Duration::from_secs(10), pending)
		.await
		.expect("the include never listed a segment");
	assert_eq!(status, StatusCode::OK, "{playlist}");
	// Twice the root's 2 s interval; its own 1 s interval would give 2.
	assert!(playlist.contains("#EXT-X-TARGETDURATION:4"), "{playlist}");
}

#[tokio::test(start_paused = true)]
async fn a_refused_include_is_listed_once_announced() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	// An on-demand route that drops its prepared answer refuses the first resolution.
	let claim = origin
		.claim("room/ladder", moq_net::origin::RouteOptions::default())
		.unwrap();
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	broadcaster.ready().await;
	let answer = claim.requested().await.unwrap();
	let start = kio::clock::now();
	let mut first = std::pin::pin!(request(&server, "/room/live/master.m3u8"));
	assert!(futures::poll!(&mut first).is_pending());
	drop(answer.route(moq_net::origin::RouteOptions::hidden()).unwrap());
	let (status, listed) = first.await;
	assert!(start.elapsed() < READY_TIMEOUT);
	assert_eq!(status, StatusCode::OK, "{listed}");
	assert!(listed.contains(&format!("@{root_url}/video/same")), "{listed}");
	assert!(!listed.contains("include/"), "{listed}");
	// The refusing route is not asked again on a timer.
	assert!(
		kio::clock::timeout(Duration::from_secs(30), claim.requested())
			.await
			.is_err()
	);
	drop(claim);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let _include = publish(&origin, "room/ladder", &child, &catalog());
	master(&server, &format!("include/rung%2Fa/video/same/@{child_url}"), true).await;
}

/// A consumer of `origin` reaching only `prefixes`.
fn scoped(origin: &moq_net::origin::Producer, prefixes: &[&str]) -> moq_net::origin::Consumer {
	let prefixes: moq_net::Prefixes = (prefixes.iter())
		.map(|prefix| prefix.parse::<moq_net::Prefix>().unwrap())
		.collect();
	origin.consume().scope("", &prefixes).unwrap()
}

/// [`parent_catalog`] whose own video lives in `../source`.
fn referencing_catalog() -> Catalog {
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	value.video.renditions.get_mut("same").unwrap().broadcast =
		Some(moq_net::path::Relative::new("../source").unwrap());
	value
}

/// A server of one broadcast plays what its catalog names in others, and serves none of those.
#[tokio::test(start_paused = true)]
async fn references_resolve_beyond_what_is_served() {
	let origin = moq_tokio::origin::spawn();
	let _parent = publish(&origin, "room/live", &Identity::random(), &referencing_catalog());
	let source = publish(&origin, "source", &Identity::random(), &catalog());
	frames(&source.video, 0);
	let _ladder = publish(&origin, "room/ladder", &Identity::random(), &catalog());
	let config = super::Config {
		references: Some(origin.consume()),
		..Default::default()
	};
	let server = Server::new(scoped(&origin, &["room/live"]), config);

	let listed = master(&server, "/video/same/media.m3u8", true).await;
	assert!(listed.contains("include/rung%2Fa/video/same/"), "{listed}");
	let media = (listed.lines())
		.find(|line| line.contains("/video/same/") && !line.contains("include/"))
		.unwrap_or_else(|| panic!("the referenced rendition is not listed: {listed}"));
	let media = format!("/room/live/{media}");
	let (status, playlist) = request(&server, &media).await;
	assert_eq!(status, StatusCode::OK, "{playlist}");
	let segment = (playlist.lines())
		.find(|line| line.starts_with("seg/"))
		.unwrap_or_else(|| panic!("no segment listed: {playlist}"));
	let (base, _) = media.rsplit_once('/').unwrap();
	let (status, body) = request(&server, &format!("{base}/{segment}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("mdat"), "not a media segment");

	for path in ["source", "room/ladder"] {
		let (status, body) = request(&server, &format!("/{path}/master.m3u8")).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
	}
}

/// What the reference origin may not reach stays refused, and an include says which path.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn references_beyond_the_grant_are_refused() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let _parent = publish(&origin, "room/live", &root, &referencing_catalog());
	let source = publish(&origin, "source", &Identity::random(), &catalog());
	frames(&source.video, 0);
	let _ladder = publish(&origin, "room/ladder", &Identity::random(), &catalog());
	let config = super::Config {
		references: Some(scoped(&origin, &["room/live", "other"])),
		..Default::default()
	};
	let server = Server::new(scoped(&origin, &["room/live"]), config);

	let (status, body) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
	let media = format!("/room/live/@{}/video/same/media.m3u8", crate::export::token(&root));
	assert_eq!(request(&server, &media).await.0, StatusCode::FORBIDDEN);
	assert!(!source.video.demand().wanted());
	logs_assert(|lines| {
		let refused = |line: &&&str| line.contains("WARN") && line.contains("include refused");
		match lines.iter().filter(refused).collect::<Vec<_>>()[..] {
			[line] if line.contains("path=room/ladder") => Ok(()),
			ref lines => Err(format!("{lines:?}")),
		}
	});
}

/// A reference nothing announces, as a relay leaves one a session may not read, holds up neither
/// the listings of its siblings nor a cursor once the broadcast ends.
#[tokio::test(start_paused = true)]
async fn an_unannounced_reference_holds_nothing_up() {
	let origin = moq_tokio::origin::spawn();
	let mut value = catalog();
	value.audio.renditions.clear();
	let mut remote = value.video.renditions["same"].clone();
	remote.broadcast = Some(moq_net::path::Relative::new("../source").unwrap());
	// Listed ahead of its sibling.
	value.video.renditions.insert("remote".into(), remote);
	let parent = publish(&origin, "room/live", &Identity::random(), &value);
	frames(&parent.video, 0);
	let server = Server::new(origin.consume(), Default::default());

	for listing in ["master.m3u8", "manifest.mpd"] {
		let start = kio::clock::now();
		let (status, body) = request(&server, &format!("/room/live/{listing}")).await;
		assert_eq!(status, StatusCode::OK, "{listing}: {body}");
		assert!(body.contains("same") && !body.contains("remote"), "{listing}: {body}");
		assert!(start.elapsed() < READY_TIMEOUT, "{listing} waited for the reference");
	}

	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let remote = broadcaster.rendition(crate::export::Kind::Video, "remote").unwrap();
	let mut segments = remote.segments();
	let mut next = std::pin::pin!(segments.next());
	assert!(
		kio::clock::timeout(Duration::from_secs(1), next.as_mut())
			.await
			.is_err()
	);
	let _catalog = parent.catalog.finish().unwrap();
	let end = kio::clock::timeout(Duration::from_secs(1), next)
		.await
		.expect("the cursor outlived the broadcast");
	assert!(end.unwrap().is_none());

	// Its ended window is no variant a player could start, even if the broadcast shows up late.
	let _source = publish(&origin, "room/source", &Identity::random(), &catalog());
	kio::clock::sleep(Duration::from_secs(1)).await;
	for listing in ["master.m3u8", "manifest.mpd"] {
		let (status, body) = request(&server, &format!("/room/live/{listing}")).await;
		assert_eq!(status, StatusCode::OK, "{listing}: {body}");
		assert!(body.contains("same") && !body.contains("remote"), "{listing}: {body}");
	}
	assert!(!remote.is_advertised());
	assert!(remote.media_playlist(None).unwrap().is_none());
}

/// An own rendition nothing serves does not hold up the include that can play.
#[tokio::test(start_paused = true)]
async fn an_unannounced_reference_does_not_hold_up_an_include() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	for video in value.video.renditions.values_mut() {
		video.broadcast = Some(moq_net::path::Relative::new("../source").unwrap());
	}
	let _parent = publish(&origin, "room/live", &Identity::random(), &value);
	let child = publish(&origin, "room/ladder", &Identity::random(), &catalog());
	frames(&child.video, 0);
	let server = Server::new(origin.consume(), Default::default());

	let start = kio::clock::now();
	let (status, body) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body.contains("include/"), "{body}");
	assert!(start.elapsed() < READY_TIMEOUT, "the master waited for the reference");
}

/// A reference resolves against its catalog's path, which another root would misplace.
#[tokio::test]
#[should_panic(expected = "references need the served origin's root")]
async fn references_need_the_served_root() {
	let origin = moq_tokio::origin::spawn();
	let config = super::Config {
		references: Some(origin.consume()),
		..Default::default()
	};
	let rooted = origin
		.consume()
		.scope("room", &moq_net::Prefixes::from("".parse::<moq_net::Prefix>().unwrap()));
	Server::new(rooted.unwrap(), config);
}

/// A server for a fleet lists no include whose identity its session minted, which another edge
/// would list under other URLs, while it keeps the parent's own variants.
#[tokio::test(start_paused = true)]
async fn a_named_server_lists_no_minted_include() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let child = publish(&origin, "room/ladder", &moq_net::fuzz::minted_identity(), &catalog());
	frames(&child.video, 0);
	frames(&child.audio, 0);

	let plain = Server::new(origin.consume(), Default::default());
	master(&plain, "include/rung%2Fa/video/same/", true).await;

	let config = super::Config {
		named: true,
		..Default::default()
	};
	let named = Server::new(origin.consume(), config);
	master(&named, &format!("@{root_url}/video/same"), true).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	master(&named, "include/", false).await;
}

#[tokio::test(start_paused = true)]
async fn master_refreshes_included_audio_metadata_without_replacing_the_rendition() {
	let origin = moq_tokio::origin::spawn();
	let mut root = parent_catalog();
	let audio = root.audio.renditions.get_mut("sound").unwrap();
	audio.label = Some("  ".into());
	audio.lang = Some("en".into());
	let parent = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&parent.video, 0);
	frames(&parent.audio, 0);
	let child = Identity::random();
	let mut value = catalog();
	let audio = value.audio.renditions.get_mut("sound").unwrap();
	audio.label = Some("Commentary".into());
	audio.lang = Some("EN".into());
	let mut include = publish(&origin, "room/ladder", &child, &value);
	let server = Server::new(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: crate::export::token(&child).to_string(),
	};
	let crate::export::include::Lookup::Found(rendition) = broadcaster
		.include(&at, crate::export::Kind::Audio, "sound")
		.await
		.unwrap()
	else {
		panic!("expected included audio rendition");
	};
	let (status, body) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::OK);
	assert!(
		body.contains(r#"NAME="sound",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE="en""#),
		"{body}"
	);
	assert!(
		body.contains(r#"NAME="Commentary",DEFAULT=NO,AUTOSELECT=NO,LANGUAGE="EN""#),
		"{body}"
	);

	let audio = value.audio.renditions.get_mut("sound").unwrap();
	audio.label = Some("Français".into());
	audio.lang = Some("fr\"\n#INJECT".into());
	include
		.catalog
		.update(&value, Timestamp::from_secs(1).unwrap())
		.unwrap();
	let listed = master(&server, "Français", true).await;
	assert!(
		listed.contains(r#"AUTOSELECT=YES,LANGUAGE="fr%22%0A#INJECT""#),
		"{listed}"
	);
	assert_eq!(rendition.label().as_deref(), Some("Français"));
	assert_eq!(rendition.lang(), value.audio.renditions["sound"].lang);
	assert!(!include.audio.demand().wanted());
}

#[tokio::test(start_paused = true)]
async fn included_resources_name_both_catalog_and_referenced_media() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let media = Identity::random();
	let _parent = publish(&origin, "room/live", &root, &parent_catalog());
	let mut value = catalog();
	value.video.renditions.get_mut("same").unwrap().broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	let _include = publish(&origin, "room/ladder", &child, &value);
	let other = publish(&origin, "room/other", &media, &catalog());
	frames(&other.video, 0);
	let server = Server::new(origin.consume(), Default::default());
	let base = format!(
		"/room/live/@{}/include/rung%2Fa/video/same/@{}",
		crate::export::token(&root),
		crate::export::token(&child)
	);
	let get = async |resource: &str| {
		let uri = format!("{base}/{resource}");
		let response = server
			.router()
			.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
			.await
			.unwrap();
		assert_eq!(response.status(), StatusCode::OK, "{resource}");
		let sources = response.extensions().get::<crate::export::Sources>().unwrap();
		assert!(
			sources
				.iter()
				.map(|s| s.identity.as_ref())
				.eq([Some(&child), Some(&media)]),
			"{resource}: {sources:?}"
		);
		axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()
	};
	let playlist = String::from_utf8(get("media.m3u8").await.to_vec()).unwrap();
	let init = playlist
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""))
		.unwrap()
		.trim_end_matches('"');
	get(init).await;
	get(playlist.lines().find(|line| line.starts_with("seg/")).unwrap()).await;
}

/// An include named `.msf` is read from its MSF catalog alone, segmented on the root's grid.
#[tokio::test(start_paused = true)]
async fn an_msf_include_is_read_from_its_msf_catalog() {
	let origin = moq_tokio::origin::spawn();
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	value.include.clear();
	value.include.insert(
		"rung/a".into(),
		Include::new(moq_net::path::Relative::new("./ladder.msf").unwrap()),
	);
	let parent = publish(&origin, "room/live", &Identity::random(), &value);
	frames(&parent.video, 0);

	let route = origin
		.route(
			"room/ladder.msf",
			moq_net::origin::RouteOptions::hidden().with_identity(Identity::random(), 0),
		)
		.unwrap();
	let publication = route.broadcast();
	let mut requests = publication.requests();
	let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	let asking = asked.clone();
	tokio::spawn(async move {
		while let Ok(track) = requests.requested_track().await {
			asking.lock().unwrap().push(track.name().to_string());
		}
	});
	let mut track = moq_msf::Track::new("same", moq_msf::Packaging::Legacy);
	track.role = Some(moq_msf::Role::Video);
	track.codec = Some("vp8".into());
	track.width = Some(320);
	track.height = Some(240);
	// No maxGroupDuration: an include takes the root's grid whatever it declares.
	let json = moq_msf::Catalog::new(vec![track]).to_json().unwrap();
	let catalog = publication
		.create_track(moq_msf::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	catalog
		.append_group(Frame::new(Timestamp::ZERO, bytes::Bytes::from(json)))
		.unwrap()
		.finish()
		.unwrap();
	let video = publication
		.create_track("same", hang::container::track_info(1))
		.unwrap();
	frames(&video, 0);
	route.announce().unwrap();

	let server = Server::new(origin.consume(), Default::default());
	let body = master(&server, "include/rung%2Fa/video/same/", true).await;
	assert!(body.contains("include/rung%2Fa/video/same/"), "{body}");
	assert_eq!(
		*asked.lock().unwrap(),
		Vec::<String>::new(),
		"the Hang catalog is never asked for"
	);
}

/// A root listing only includes numbers them on its fallback grid, and keeps that grid once its
/// catalog lists its own media and declares another interval.
#[tokio::test(start_paused = true)]
async fn an_include_pins_the_fallback_grid() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let mut value = parent_catalog();
	value.sync.interval = None;
	value.video.renditions.clear();
	value.audio.renditions.clear();
	let mut parent = publish(&origin, "room/live", &root, &value);
	let ladder = Identity::random();
	let _child = publish(&origin, "room/ladder", &ladder, &catalog());
	let mut config = super::Config::default();
	config.export.fallback_interval = Some(Duration::from_secs(4));
	let server = Server::new(origin.consume(), config);
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: crate::export::token(&ladder).to_string(),
	};
	let lookup = async || {
		let crate::export::include::Lookup::Found(rendition) = broadcaster
			.include(&at, crate::export::Kind::Video, "same")
			.await
			.unwrap()
		else {
			panic!("the include lists its rendition");
		};
		rendition
	};
	let included = lookup().await;
	assert_eq!(included.target_duration(), 8, "4s segments");

	// The root now lists its own media and declares a 2s interval.
	parent
		.catalog
		.update(&parent_catalog(), Timestamp::from_secs(1).unwrap())
		.unwrap();
	frames(&parent.video, 0);
	master(&server, &format!("@{}/video/same/", crate::export::token(&root)), true).await;
	let own = broadcaster.rendition(crate::export::Kind::Video, "same").unwrap();
	assert_eq!(own.target_duration(), 8, "still 4s segments");
	let kept = lookup().await;
	assert!(
		std::sync::Arc::ptr_eq(&included, &kept),
		"the include was rebuilt on another grid"
	);
}

/// An include that has listed nothing yet leaves the fallback unpinned, so the interval the root
/// declares along with its own media still takes over, for the include as well.
#[tokio::test(start_paused = true)]
async fn a_pending_include_leaves_the_fallback_unpinned() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let mut value = parent_catalog();
	value.sync.interval = None;
	value.video.renditions.clear();
	value.audio.renditions.clear();
	let mut parent = publish(&origin, "room/live", &root, &value);
	let ladder = Identity::random();
	// Announced, but its catalog has not answered yet.
	let mut child = announce(&origin, "room/ladder", &ladder);
	let mut config = super::Config::default();
	config.export.fallback_interval = Some(Duration::from_secs(4));
	let server = Server::new(origin.consume(), config);
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	// The include's catalog is wanted only once the root watcher synced the first root catalog.
	let mut demand = child.catalog.demand();
	while !demand.wanted_changed().await.unwrap() {}

	// The root lists its own media and declares a 2s interval before the include answers.
	parent
		.catalog
		.update(&parent_catalog(), Timestamp::from_secs(1).unwrap())
		.unwrap();
	frames(&parent.video, 0);
	master(&server, &format!("@{}/video/same/", crate::export::token(&root)), true).await;
	let own = broadcaster.rendition(crate::export::Kind::Video, "same").unwrap();
	assert_eq!(own.target_duration(), 4, "2s segments");

	child
		.catalog
		.update(&catalog(), Timestamp::from_secs(1).unwrap())
		.unwrap();
	let at = crate::export::Include {
		id: "rung/a".into(),
		token: crate::export::token(&ladder).to_string(),
	};
	let crate::export::include::Lookup::Found(included) = broadcaster
		.include(&at, crate::export::Kind::Video, "same")
		.await
		.unwrap()
	else {
		panic!("the include lists its rendition");
	};
	assert_eq!(included.target_duration(), 4, "2s segments");
}

// An included rendition that goes idle releases its predecessors too, outside its own claim:
// closing theirs under it nests two locks of one class, which `KIO_LOCK_ORDER=1` refuses.
// Resized twice, since the first identity's claim is another class.
#[tokio::test(start_paused = true)]
async fn an_idle_include_releases_a_replaced_replacement() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let mut value = catalog();
	let mut include = publish(&origin, "room/ladder", &child, &value);
	let server = Server::new(origin.consume(), Default::default());
	let uri = format!(
		"/room/live/@{}/include/rung%2Fa/video/same/@{}/media.m3u8",
		crate::export::token(&root),
		crate::export::token(&child)
	);
	master(&server, "include/", true).await;
	let mut demand = include.video.demand();
	let mut pending = Box::pin(request(&server, &uri));
	assert!(futures::poll!(pending.as_mut()).is_pending());
	while !demand.wanted_changed().await.unwrap() {}
	frames(&include.video, 0);
	assert_eq!(pending.await.0, StatusCode::OK);
	for (width, first, last) in [(640, 3, 4), (1280, 6, 7)] {
		value.video.renditions.get_mut("same").unwrap().coded_width = Some(width);
		include
			.catalog
			.update(&value, Timestamp::from_secs(first * 2).unwrap())
			.unwrap();
		kio::clock::sleep(Duration::from_millis(100)).await;
		frames(&include.video, first);
		let listed = format!(".{last}.m4s");
		let deadline = kio::clock::now().saturating_add(Duration::from_secs(5));
		loop {
			let (status, playlist) = request(&server, &uri).await;
			if status == StatusCode::OK && playlist.contains(&listed) {
				assert!(playlist.contains(".0.m4s"), "the predecessors stay listed: {playlist}");
				break;
			}
			assert!(
				kio::clock::now() < deadline,
				"never listed {listed}: {status} {playlist}"
			);
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	}
	// No request for longer than the idle window.
	kio::clock::sleep(Duration::from_secs(30)).await;
	while demand.wanted_changed().await.unwrap() {}
}

/// An included broadcast that starts later than the root starts its recorded playlists where the
/// root does, with gaps up to its first media.
#[tokio::test(start_paused = true)]
async fn a_late_include_starts_with_the_root() {
	let origin = moq_tokio::origin::spawn();
	let parent = publish(&origin, "room/live", &Identity::random(), &parent_catalog());
	let child = publish(&origin, "room/ladder", &Identity::random(), &catalog());
	for (published, first, count) in [(&parent, 0, 15), (&child, 10, 5)] {
		for track in [&published.video, &published.audio] {
			for sequence in (first..first + count).step_by(3) {
				frames(track, sequence);
			}
			drop(track.clone().finish().unwrap());
		}
	}
	let server = Server::new(origin.consume(), Default::default());
	let (status, master) = request(&server, "/room/live/master.m3u8?start=0").await;
	assert_eq!(status, StatusCode::OK);
	let mut included = 0;
	for uri in master.split(['\n', '"']).filter(|uri| uri.contains("/media.m3u8?")) {
		assert!(uri.ends_with("?start=0&align=0"), "{master}");
		let (status, body) = request(&server, &format!("/room/live/{uri}")).await;
		assert_eq!(status, StatusCode::OK, "{uri}: {body}");
		assert!(body.ends_with("#EXT-X-ENDLIST\n"), "{body}");
		let gaps = body.matches("#EXT-X-GAP\n#EXTINF:2.00000,\n").count();
		let expected = if uri.contains("/include/") { 10 } else { 0 };
		included += u64::from(expected > 0);
		assert_eq!(gaps, expected, "{uri}: {body}");
		assert_eq!(body.matches("#EXT-X-GAP").count(), expected, "{uri}: {body}");
		assert!(body.contains("#EXT-X-MEDIA-SEQUENCE:0\n"), "{body}");
		let map = body.find("#EXT-X-MAP").unwrap();
		assert!(body.rfind("#EXT-X-GAP").is_none_or(|gap| gap < map), "{body}");
		assert!(!body.contains("#EXT-X-DISCONTINUITY"), "{body}");
	}
	assert!(included > 0, "{master}");
}
