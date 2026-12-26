//! What `export hls` serves by request, and what its catalog may draw on.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use super::*;

/// Publish `name` with one VP8 rendition, whose track is in `reference` if set.
fn publish(
	origin: &moq_net::origin::Producer,
	name: &str,
	reference: Option<&str>,
) -> (moq_net::origin::Route, impl Sized) {
	let route = origin.route(name, moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut catalog: hang::Catalog = hang::Catalog::default();
	catalog.sync.interval = Some(std::time::Duration::from_secs(2));
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	video.broadcast = reference.map(|reference| moq_net::path::Relative::new(reference).unwrap());
	catalog.video.renditions.insert("video".into(), video);
	let track = route
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut listing = moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default());
	listing.update(&catalog, moq_net::Timestamp::ZERO).unwrap();

	let media = route
		.broadcast()
		.create_track("video", hang::container::track_info(1))
		.unwrap();
	for n in 0..3 {
		let timestamp = moq_net::Timestamp::from_secs(n * 2).unwrap();
		let mut buf = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: bytes::Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
		}
		.encode(&mut buf)
		.unwrap();
		media
			.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))
			.unwrap()
			.finish()
			.unwrap();
	}
	route.announce().unwrap();
	(route, (listing, media))
}

async fn get(server: &moq_hls::Server, path: &str) -> (StatusCode, String) {
	let request = Request::get(path).body(Body::empty()).unwrap();
	let response = server.router().oneshot(request).await.unwrap();
	let status = response.status();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	(status, String::from_utf8_lossy(&body).into_owned())
}

/// The listener serves the broadcast it names, whose rendition lives in a sibling, and answers for
/// no other: not beside it, not beneath it, and not one its catalog references.
#[tokio::test(start_paused = true)]
async fn only_the_named_broadcast_is_served() {
	let origin = moq_tokio::origin::spawn();
	let _event = publish(&origin, "room/event", Some("../source"));
	let others = [
		"room/event/nested",
		"room/event/.hidden",
		"room/eventful",
		"room",
		"source",
	];
	let _others = others.map(|name| publish(&origin, name, None));
	let name = moq_net::Path::from_static("room/event");
	let server = server(&origin.consume(), &name, Default::default(), false).unwrap();

	let (status, master) = get(&server, "/room/event/master.m3u8").await;
	assert_eq!(status, StatusCode::OK, "{master}");
	let media = (master.lines())
		.find(|line| line.ends_with("/video/video/media.m3u8"))
		.unwrap_or_else(|| panic!("the referenced rendition is not listed: {master}"));
	let (status, playlist) = get(&server, &format!("/room/event/{media}")).await;
	assert_eq!(status, StatusCode::OK, "{playlist}");
	assert!(playlist.contains("seg/"), "no segment listed: {playlist}");

	for other in others {
		for file in ["master.m3u8", "manifest.mpd"] {
			let (status, body) = get(&server, &format!("/{other}/{file}")).await;
			assert_eq!(status, StatusCode::NOT_FOUND, "{other}/{file}: {body}");
		}
	}
}

/// A catalog reaches no further than the root the session dialed, however it spells a reference.
#[tokio::test(start_paused = true)]
async fn references_stay_within_the_session_root() {
	let relay = moq_tokio::origin::spawn();
	let _outside = publish(&relay, "other/source", None);
	let session = relay.scope("tenant", &moq_net::Prefixes::all()).unwrap();
	let _event = publish(&session, "event", Some("../other/source"));
	let name = moq_net::Path::from_static("event");
	let server = server(&session.consume(), &name, Default::default(), false).unwrap();

	let (status, body) = get(&server, "/event/master.m3u8").await;
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Playlists are classic HLS unless `--low-latency` opts in.
#[tokio::test(start_paused = true)]
async fn low_latency_is_opt_in() {
	let origin = moq_tokio::origin::spawn();
	let _live = publish(&origin, "live", None);
	let name = moq_net::Path::from_static("live");
	for low_latency in [false, true] {
		let server = server(&origin.consume(), &name, Default::default(), low_latency).unwrap();
		let (status, master) = get(&server, "/live/master.m3u8").await;
		assert_eq!(status, StatusCode::OK, "{master}");
		let media = (master.lines())
			.find(|line| line.ends_with("/media.m3u8"))
			.expect("a variant");
		let (status, playlist) = get(&server, &format!("/live/{media}")).await;
		assert_eq!(status, StatusCode::OK, "{playlist}");
		assert_eq!(playlist.contains("#EXT-X-PART-INF:"), low_latency, "{playlist}");
	}
}
