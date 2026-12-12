use moq_net::frame::Frame;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hang::catalog::{AudioCodec, AudioConfig, Include, VideoCodec, VideoConfig};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Identity, Timestamp, track};
use tower::ServiceExt;

use super::Server;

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
	let mut catalog = moq_json::snapshot::Producer::new(track, Default::default());
	catalog.update(value, Timestamp::ZERO).unwrap();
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
	assert!(
		broadcaster
			.include(&at, crate::export::Kind::Video, "same")
			.await
			.unwrap()
			.is_some()
	);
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
	include.catalog.update(&value, Timestamp::ZERO).unwrap();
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
	include.catalog.update(&value, Timestamp::ZERO).unwrap();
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
	let rendition = broadcaster
		.include(&at, crate::export::Kind::Video, "same")
		.await
		.unwrap()
		.unwrap();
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
	assert!(
		broadcaster
			.include(&at, crate::export::Kind::Video, "same")
			.await
			.unwrap()
			.is_some()
	);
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
	let listed = master(&server, &format!("@{root_url}/video/same"), true).await;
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
	let server = Server::new(origin.consume(), Default::default());
	let prefix = format!("@{root_url}/include/rung%2Fa");
	let listed = master(&server, &prefix, true).await;
	assert!(listed.contains(&format!("@{root_url}/video/same/media.m3u8?jwt=viewer")));
	assert!(listed.contains(&format!("{prefix}/video/same/@{child_url}/media.m3u8?jwt=viewer")));
	assert!(listed.contains("NAME=\"rung/a/sound\""));
	assert!(!include.video.demand().wanted());
	assert!(!include.audio.demand().wanted());
	assert!(include.catalog.demand().wanted());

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
	frames(&include.video, 0);
	let (status, playlist) = pending.await;
	assert_eq!(status, StatusCode::OK, "{playlist}");
	assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:0"));
	assert!(playlist.contains("#EXT-X-TARGETDURATION:4"));
	assert!(!playlist.contains("#EXT-X-ENDLIST"));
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
	let old = publish(&origin, "room/ladder", &first, &catalog());
	let old_uri = format!("include/rung%2Fa/video/same/@{first_url}");
	master(&server, &old_uri, true).await;
	assert!(!old.video.demand().wanted());
	let new = publish(&origin, "room/ladder", &second, &catalog());
	let listed = master(&server, &format!("include/rung%2Fa/video/same/@{second_url}"), true).await;
	assert!(!listed.contains(&old_uri));
	assert!(!new.video.demand().wanted());
	assert_eq!(
		request(&server, &format!("/room/live/@{root_url}/{old_uri}/media.m3u8"))
			.await
			.0,
		StatusCode::NOT_FOUND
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
	for resource in ["media.m3u8", "init.abcd.mp4", "seg/abcd.0.m4s"] {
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
	let refuse = async {
		let request = kio::clock::timeout(Duration::from_secs(5), claim.requested())
			.await
			.expect("never asked")
			.unwrap();
		drop(request.route(moq_net::origin::RouteOptions::hidden()).unwrap());
	};
	let own = format!("@{root_url}/video/same");
	let (listed, ()) = futures::join!(master(&server, &own, true), refuse);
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

// A broadcast first read from MSF, because its hang catalog came later, switches to hang once
// it is there: the master lists hang's include, and the media playlist gets hang's clock.
#[tokio::test(start_paused = true)]
async fn a_late_hang_catalog_brings_its_includes_and_clock() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let route = origin
		.route(
			"room/live",
			moq_net::origin::RouteOptions::hidden().with_identity(root.clone(), 0),
		)
		.unwrap();
	let publication = route.broadcast();
	let msf = publication
		.create_track("catalog", hang::Catalog::default_track_info())
		.unwrap();
	let json = r#"{"version":"draft-01","tracks":[{"name":"same","packaging":"legacy","isLive":true,
		"role":"video","codec":"vp8","width":320,"height":240,"maxGroupDuration":2000}]}"#;
	let _group = msf
		.append_group(Frame::new(Timestamp::ZERO, bytes::Bytes::from(json)))
		.unwrap();
	let video = publication
		.create_track("same", hang::container::track_info(1))
		.unwrap();
	frames(&video, 0);
	route.announce().unwrap();
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let _include = publish(&origin, "room/ladder", &child, &catalog());
	let server = Server::new(origin.consume(), Default::default());

	// Read from MSF: the own video, no include, no clock.
	let media = format!("/room/live/@{root_url}/video/same/media.m3u8?jwt=viewer");
	let listed = master(&server, &format!("@{root_url}/video/same"), true).await;
	assert!(!listed.contains("include/"), "{listed}");
	let (_, playlist) = request(&server, &media).await;
	assert!(!playlist.contains("PROGRAM-DATE-TIME"), "{playlist}");

	// The hang catalog appears, with the include and a clock.
	let mut value = parent_catalog();
	value.audio.renditions.clear();
	value.sync.clock = Some(hang::catalog::Clock::new(Timestamp::from_millis(175_184_640_000).unwrap()).unwrap());
	let track = publication
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut hang = moq_json::snapshot::Producer::new(track, Default::default());
	hang.update(&value, Timestamp::ZERO).unwrap();
	frames(&video, 3);

	master(&server, &format!("include/rung%2Fa/video/same/@{child_url}"), true).await;
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(10));
	loop {
		let (status, playlist) = request(&server, &media).await;
		if status == StatusCode::OK && playlist.contains("#EXT-X-PROGRAM-DATE-TIME:") {
			break;
		}
		assert!(
			kio::clock::now() < deadline,
			"no PROGRAM-DATE-TIME: {status} {playlist}"
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
}
