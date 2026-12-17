use moq_net::frame::Frame;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hang::catalog::{AudioCodec, AudioConfig, Include, VideoCodec, VideoConfig};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Identity, Timestamp, track};
use tower::ServiceExt;

use super::{READY_TIMEOUT, Server};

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
	let catalog = moq_json::snapshot::Producer::new(track, Default::default());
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
	child.catalog.update(&catalog(), Timestamp::ZERO).unwrap();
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
	parent.catalog.update(&value, Timestamp::ZERO).unwrap();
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
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let published = kio::clock::now();
	frames(&include.video, 0);
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	let (status, playlist) = request(&server, &uri).await;
	assert_eq!(status, StatusCode::OK);
	let segment = playlist.lines().find(|line| line.ends_with(".1.m4s")).unwrap();
	let old_url = uri.replace("media.m3u8", segment);
	let bytes = async || {
		let response = server
			.router()
			.oneshot(Request::builder().uri(&old_url).body(Body::empty()).unwrap())
			.await
			.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap()
	};
	let original = bytes().await;
	let mut old = include.video.demand();
	while old.wanted_changed().await.unwrap() {}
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
	// The replacement can immediately start even though its predecessor had an open slot.
	let held = server
		.router()
		.oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
		.await
		.unwrap();
	assert_eq!(held.status(), StatusCode::OK);
	let mut demand = next.demand();
	kio::clock::timeout(Duration::from_secs(1), async {
		while !demand.wanted_changed().await.unwrap() {}
	})
	.await
	.expect("the requested replacement must start after the idle predecessor releases");
	assert!(!include.video.demand().wanted());
	frames(&next, 3);
	drop(held);
	assert!(published.elapsed() < hang::container::MAX_AGE);
	assert_eq!(bytes().await, original);
	let mut released = next.demand();
	while released.wanted_changed().await.unwrap() {}
	assert!(next.subscription().is_none());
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
#[tracing_test::traced_test]
async fn lazy_responses_release_demand_and_replay_the_window() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let root_url = crate::export::token(&root);
	let child = Identity::random();
	let child_url = crate::export::token(&child);
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let mut value = catalog();
	let config = value.video.renditions.get_mut("same").unwrap();
	config.coded_width = None;
	config.coded_height = None;
	let include = publish(&origin, "room/ladder", &child, &value);
	let publication = include.route.broadcast();
	publication.serve_timestamps();
	let mut requests = publication.requests();
	// No encoded frames exist yet. Neither the playlist nor its inline init URL
	// can depend on the payload or on a known number of frames.
	let timing = |track: &track::Producer, first: u64| {
		for number in first..first + 3 {
			track
				.append_metadata(Timestamp::from_secs(number * 2).unwrap())
				.unwrap()
				.finish()
				.unwrap();
		}
	};
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!("/room/live/@{root_url}/include/rung%2Fa/video/same/@{child_url}/media.m3u8");
	let get = async |uri: &str| {
		let response = server
			.router()
			.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
			.await
			.unwrap();
		assert_eq!(response.status(), StatusCode::OK, "{uri}");
		response.into_body()
	};
	let read = async |body| axum::body::to_bytes(body, usize::MAX).await.unwrap();
	let mut first = Box::pin(get(&uri));
	assert!(futures::poll!(&mut first).is_pending());
	let request_meta = kio::clock::timeout(READY_TIMEOUT, requests.requested_track())
		.await
		.expect("no metadata request")
		.unwrap();
	assert!(request_meta.meta());
	let mut metadata = request_meta.accept(hang::container::track_info(1));
	timing(&metadata, 0);
	let first = first.await;
	let second = get(&uri).await;
	assert!(metadata.subscription().is_some());
	assert!(include.video.subscription().is_none());
	let playlist = String::from_utf8(read(first).await.to_vec()).unwrap();
	assert!(metadata.subscription().is_some());
	let segment = playlist.lines().find(|line| line.ends_with(".1.m4s")).unwrap();
	let url = uri.replace("media.m3u8", segment);
	drop(second);
	assert!(include.video.subscription().is_none());
	assert_eq!(
		request(&server, &uri.replace("media.m3u8", "init.unknown.mp4")).await.0,
		StatusCode::NOT_FOUND
	);
	assert!(include.video.subscription().is_none());
	let _fills = include.video.requests();
	let mut media = include.video.clone();
	let mut segment_one = Box::pin(get(&url));
	assert!(futures::poll!(&mut segment_one).is_pending());
	while media.subscription_changed().await.unwrap().is_none() {}
	frames(&include.video, 0);
	let segment_one = segment_one.await;
	let segment_two = get(&url).await;
	let original = read(segment_one).await;
	kio::clock::sleep(Duration::from_secs(6)).await;
	assert!(
		media.subscription().is_some(),
		"the second segment response is still open"
	);
	drop(segment_two);
	let cancelled = kio::clock::now();
	frames(&include.video, 3);
	timing(&metadata, 3);
	kio::clock::sleep(Duration::from_secs(4)).await;
	assert!(
		media.subscription().is_some(),
		"the cache stays warm through a target duration"
	);
	let reload = String::from_utf8(read(get(&uri).await).await.to_vec()).unwrap();
	assert!(reload.contains("#EXT-X-MEDIA-SEQUENCE:0"), "{reload}");
	assert!(reload.contains(segment), "{reload}");
	assert!(reload.contains(".2.m4s") && reload.contains(".4.m4s"), "{reload}");
	assert!(
		!reload.contains("#EXT-X-GAP") && !reload.contains("#EXT-X-DISCONTINUITY"),
		"{reload}"
	);
	while media.subscription_changed().await.unwrap().is_some() {}
	assert_eq!(
		cancelled.elapsed(),
		Duration::from_secs(5),
		"the reload did not renew the hold"
	);
	assert!(include.catalog.demand().wanted());
	assert!(metadata.subscription().is_some());
	let init = playlist
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""))
		.unwrap()
		.trim_end_matches('"');
	let init = kio::clock::timeout(READY_TIMEOUT, get(&uri.replace("media.m3u8", init)))
		.await
		.unwrap();
	assert!(media.subscription().is_none());
	assert!(!read(init).await.is_empty());
	timing(&metadata, 6);
	kio::clock::sleep(Duration::from_secs(2)).await;
	let advanced = String::from_utf8(read(get(&uri).await).await.to_vec()).unwrap();
	assert!(advanced.contains(".7.m4s"), "{advanced}");
	assert!(media.subscription().is_none());
	let after_init = String::from_utf8(read(get(&uri).await).await.to_vec()).unwrap();
	assert_eq!(
		playlist.lines().find(|line| line.starts_with("#EXT-X-MAP")),
		after_init.lines().find(|line| line.starts_with("#EXT-X-MAP"))
	);
	let retained = get(&url).await;
	assert_eq!(read(retained).await, original);
	// The time-addressed URL selects the same bytes on the original media timeline.
	assert_eq!(read(get(&url.replace(".1.m4s", ".t2000.m4s")).await).await, original);
	let finished = kio::clock::now();
	while media.subscription_changed().await.unwrap().is_some() {}
	assert_eq!(finished.elapsed(), Duration::from_secs(5));
	// The reload kept only the metadata subscription, for twenty seconds total.
	kio::clock::sleep(Duration::from_secs(14)).await;
	assert!(metadata.subscription().is_some());
	while kio::clock::timeout(READY_TIMEOUT, metadata.subscription_changed())
		.await
		.expect("no metadata expiry")
		.unwrap()
		.is_some()
	{}
	assert_eq!(finished.elapsed(), super::PLAYLIST_HOLD);
	// Past both the live replay horizon and the playlist window, but still on the same path.
	master(&server, "include/", true).await;
	kio::clock::sleep(Duration::from_secs(15)).await;
	frames(&include.video, 24);
	assert!(metadata.subscription().is_none());
	drop(metadata);
	let mut later = Box::pin(request(&server, &uri));
	assert!(futures::poll!(&mut later).is_pending());
	let request_meta = kio::clock::timeout(READY_TIMEOUT, requests.requested_track())
		.await
		.expect("no metadata request")
		.unwrap();
	assert!(request_meta.meta());
	let resumed = request_meta.accept(hang::container::track_info(1));
	timing(&resumed, 24);
	let (status, later) = later.await;
	assert_eq!(status, StatusCode::OK);
	let sequence: usize = later
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
		.unwrap()
		.parse()
		.unwrap();
	assert!(sequence > 4);
	for (number, line) in (sequence..).zip(later.lines().filter(|line| line.starts_with("seg/"))) {
		assert!(line.ends_with(&format!(".{number}.m4s")), "{later}");
	}
	assert!(!later.contains(segment), "{later}");
	assert!(later.contains(".24.m4s") && later.contains(".25.m4s"), "{later}");
	// Downloading media renews only its five-second hold, not the catalog's.
	kio::clock::sleep(Duration::from_secs(10)).await;
	let recent = later.lines().find(|line| line.ends_with(".25.m4s")).unwrap();
	assert!(!read(get(&uri.replace("media.m3u8", recent)).await).await.is_empty());
	kio::clock::sleep(Duration::from_secs(19)).await;
	assert!(media.subscription().is_none());
	assert!(include.catalog.demand().wanted());
	let mut catalog = include.catalog.demand();
	kio::clock::timeout(Duration::from_secs(2), async {
		while catalog.wanted_changed().await.unwrap() {}
	})
	.await
	.expect("the idle catalog is released after 30 seconds");
}

#[tokio::test(start_paused = true)]
async fn a_lazy_replay_waits_for_new_rows_and_hands_over_the_open_slot() {
	let origin = moq_tokio::origin::spawn();
	let root = Identity::random();
	let child = Identity::random();
	let parent = publish(&origin, "room/live", &root, &parent_catalog());
	frames(&parent.video, 0);
	let mut value = catalog();
	let mut include = publish(&origin, "room/ladder", &child, &value);
	frames(&include.video, 0);
	let server = Server::new(origin.consume(), Default::default());
	master(&server, "include/", true).await;
	let uri = format!(
		"/room/live/@{}/include/rung%2Fa/video/same/@{}/media.m3u8",
		crate::export::token(&root),
		crate::export::token(&child)
	);
	let first = request(&server, &uri).await.1;
	assert!(first.contains(".1.m4s") && !first.contains(".2.m4s"), "{first}");
	// Let the metadata hold expire, leaving the catalog and its window intact.
	kio::clock::sleep(super::PLAYLIST_HOLD + Duration::from_millis(1)).await;
	// The old groups are cached, but the rest of the replay has yet to arrive.
	let mut reload = Box::pin(request(&server, &uri));
	assert!(
		kio::clock::timeout(Duration::from_millis(150), &mut reload)
			.await
			.is_err()
	);
	assert!(include.video.demand().wanted());
	frames(&include.video, 3);
	let updated = reload.await.1;
	assert!(updated.contains(".4.m4s"), "{updated}");

	// The last unlisted group and the next one straddle a same-track catalog change.
	value.video.renditions.get_mut("same").unwrap().coded_width = Some(640);
	include.catalog.update(&value, Timestamp::ZERO).unwrap();
	master(&server, "RESOLUTION=640x240", true).await;
	frames(&include.video, 6);
	let updated = request(&server, &uri).await.1;
	assert!(updated.contains(".5.m4s") && updated.contains(".7.m4s"), "{updated}");
	assert!(
		updated.contains("#EXT-X-DISCONTINUITY") && !updated.contains("#EXT-X-GAP"),
		"{updated}"
	);

	// A stop marker supersedes the last media group too. Replaying it must
	// neither spend the entire readiness timeout nor refresh expired media.
	let at = Timestamp::from_secs(18).unwrap();
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: at,
		payload: bytes::Bytes::new(),
	}
	.encode(&mut buf)
	.unwrap();
	include
		.video
		.append_group(Frame::new(at, buf.freeze()))
		.unwrap()
		.finish()
		.unwrap();
	let before = kio::clock::now();
	let paused = request(&server, &uri).await.1;
	assert!(paused.contains(".7.m4s"), "{paused}");
	assert_eq!(before.elapsed(), Duration::ZERO);
	assert_eq!(request(&server, &uri).await.1, paused);
	assert_eq!(before.elapsed(), Duration::ZERO);
	tokio::time::advance(hang::container::MAX_AGE).await;
	let mut resumed = Box::pin(request(&server, &uri));
	assert!(
		kio::clock::timeout(Duration::from_millis(150), &mut resumed)
			.await
			.is_err()
	);
	frames(&include.video, 25);
	let resumed = resumed.await.1;
	assert!(resumed.contains(".25.m4s") && !resumed.contains(".7.m4s"), "{resumed}");
}

#[tokio::test(start_paused = true)]
async fn an_ended_lazy_playlist_keeps_its_inherited_segments() {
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
	tokio::time::advance(Duration::from_secs(21)).await;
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
	// The first encode takes longer than an entire playlist window.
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
	while demand.wanted_changed().await.unwrap() {}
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
	include.catalog.update(&value, Timestamp::ZERO).unwrap();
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
