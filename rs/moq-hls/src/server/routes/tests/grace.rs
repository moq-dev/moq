//! Segments a live playlist dropped, fetched by a player still working through an older one.

use super::continuity::write_group;
use super::*;

/// A default live track serves a removed segment by its HLS and DASH URLs until its max age
/// passes, then answers an uncacheable 404, without ever listing it again.
#[tokio::test(start_paused = true)]
async fn a_removed_segment_is_served_until_its_track_expires_it() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("live", run()).expect("publish");
	let info = timed().with_max_age(Duration::from_secs(30));
	let (_catalog, _registration, mut track, _media) =
		publish_video(&mut broadcast.broadcast().clone(), video_config(), info);
	let server = Server::spawned(origin.consume(), Default::default());
	let app = server.router();
	let playlist = format!("/live/@{AT}/video/video0/media.m3u8");
	let publish = async |track: &mut moq_net::track::Producer, gop: u64| {
		let start = gop * 2_000;
		write_group(track, &[start, start + 1_000], Some(start + 2_000));
		kio::clock::sleep(Duration::from_secs(2)).await;
	};
	for gop in 0..3 {
		publish(&mut track, gop).await;
	}
	wait_listed(&app, &playlist, ".0.m4s").await;
	let broadcaster = server.broadcaster("live").await.expect("broadcaster");
	let tag = broadcaster.rendition(Kind::Video, "video0").unwrap().tag().to_string();
	let urls = ["0", "t0"].map(|at| format!("/live/@{AT}/video/video0/seg/{tag}.{at}.m4s"));

	let mut graced = 0;
	for gop in 3..20 {
		publish(&mut track, gop).await;
		let body = axum::body::to_bytes(oneshot(app.clone(), &playlist).await.into_body(), usize::MAX);
		let listed = String::from_utf8(body.await.unwrap().to_vec())
			.unwrap()
			.contains(".0.m4s");
		let [sequence, start] = [status(&app, &urls[0]).await, status(&app, &urls[1]).await];
		assert_eq!(sequence, start, "after GOP {gop}");
		match (listed, start) {
			(true, StatusCode::OK) => assert_eq!(graced, 0, "listed again after GOP {gop}"),
			(false, StatusCode::OK) => graced += 1,
			(false, StatusCode::NOT_FOUND) => assert!(graced >= 5, "gone {graced} GOPs after its removal"),
			_ => panic!("after GOP {gop}: listed {listed}, answered {start}"),
		}
	}
	assert!(graced < 9, "served past its max age");
	let missing = oneshot(app, &urls[1]).await;
	assert_eq!(missing.status(), StatusCode::NOT_FOUND);
	assert_eq!(missing.headers()[header::CACHE_CONTROL], "no-store");
}
