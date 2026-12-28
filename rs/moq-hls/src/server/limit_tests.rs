//! What one broadcast and its includes can make a server hold and write.

use std::time::Duration;

use axum::http::StatusCode;
use hang::catalog::{Include, VideoCodec, VideoConfig};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Identity, Timestamp};

use super::Server;
use super::include_tests::{Published, frames, publish, request};

/// A catalog of `count` renditions of one track, each named after `prefix`.
fn ladder(prefix: &str, count: usize) -> Catalog {
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	for index in 0..count {
		let mut video = VideoConfig::new(VideoCodec::VP8);
		video.coded_width = Some(320);
		video.coded_height = Some(240);
		video.track = Some("same".into());
		catalog.video.renditions.insert(format!("{prefix}{index}"), video);
	}
	catalog
}

fn include(catalog: &mut Catalog, ids: impl IntoIterator<Item = String>, to: &str) {
	let to = moq_net::path::Relative::new(to).unwrap();
	(catalog.include).extend(ids.into_iter().map(|id| (id, Include::new(to.clone()))));
}

fn update(published: &mut Published, catalog: &Catalog, at: u64) {
	let at = Timestamp::from_secs(at).unwrap();
	published.catalog.update(catalog, at).unwrap();
}

/// How many renditions the master lists for each of `prefixes`, once it lists what `want` says.
async fn lists<const N: usize>(server: &Server, prefixes: [&str; N], want: [usize; N]) {
	let deadline = kio::clock::now().saturating_add(Duration::from_secs(20));
	loop {
		let (_, body) = request(server, "/room/live/master.m3u8").await;
		let count = |prefix: &&str| {
			let name = format!("/video/{prefix}");
			body.lines().filter(|line| line.contains(&name)).count()
		};
		let got = prefixes.each_ref().map(count);
		if got == want {
			return;
		}
		assert!(kio::clock::now() < deadline, "{got:?} listed, not {want:?}");
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
}

#[tokio::test(start_paused = true)]
async fn includes_share_the_broadcasts_limit() {
	let origin = moq_tokio::origin::spawn();
	let mut big = publish(&origin, "room/big", &Identity::random(), &ladder("b", 65));
	let _small = publish(&origin, "room/small", &Identity::random(), &ladder("s", 1));
	let mut root = ladder("own", 1);
	include(&mut root, ["big".into()], "./big");
	let mut few = root.clone();
	include(&mut root, (0..63).map(|at| format!("s{at}")), "./small");
	include(&mut few, (0..15).map(|at| format!("s{at}")), "./small");
	let mut live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());

	// Each of 64 includes may list 64. One over that is left out alone.
	let each = ["own", "b", "s"];
	lists(&server, each, [1, 0, 63]).await;
	update(&mut big, &ladder("b", 64), 1);
	lists(&server, each, [1, 64, 63]).await;
	update(&mut big, &ladder("b", 65), 2);
	lists(&server, each, [1, 0, 63]).await;
	// It returns when fewer includes share the limit, and leaves when more do.
	update(&mut live, &few, 3);
	lists(&server, each, [1, 65, 15]).await;
	update(&mut live, &root, 4);
	lists(&server, each, [1, 0, 63]).await;
}

/// Includes of one broadcast share its renditions.
#[tokio::test(start_paused = true)]
async fn a_broadcast_including_itself_is_not_multiplied() {
	let origin = moq_tokio::origin::spawn();
	let mut root = ladder("v", 32);
	include(&mut root, (0..256).map(|at| format!("i{at}")), "./live");
	let live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	lists(&server, ["v"], [32]).await;
	assert_eq!(broadcaster.siblings().len(), 32);
}

#[tokio::test(start_paused = true)]
async fn an_include_over_the_limit_does_not_hold_up_the_master() {
	let origin = moq_tokio::origin::spawn();
	let big = publish(&origin, "room/big", &Identity::random(), &ladder("b", 200));
	let mut root = ladder("own", 1);
	include(&mut root, (0..32).map(|at| format!("b{at}")), "./big");
	let mut live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	let start = kio::clock::now();
	let (status, _) = request(&server, "/room/live/master.m3u8").await;
	assert_eq!(status, StatusCode::OK);
	assert!(start.elapsed() < super::READY_TIMEOUT);
	// Nor does one that ended, whose catalog could be looked up in its history again.
	let _finished = big.catalog.finish().unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	lists(&server, ["own", "b"], [1, 0]).await;
	// It is still listed once it fits.
	root.include.retain(|id, _| id == "b0");
	update(&mut live, &root, 1);
	lists(&server, ["own", "b"], [1, 200]).await;
}

/// However its reference is spelled, a broadcast included again adds URLs but no state.
#[tokio::test(start_paused = true)]
async fn includes_of_one_broadcast_share_its_renditions() {
	let origin = moq_tokio::origin::spawn();
	let ladder_ = publish(&origin, "room/ladder", &Identity::random(), &ladder("b", 2));
	frames(&ladder_.video, 0);
	let mut root = ladder("own", 1);
	include(&mut root, ["one".into()], "./ladder");
	include(&mut root, ["two".into()], "../room/ladder");
	let mut live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	let broadcaster = server.broadcaster("room/live").await.unwrap();
	lists(&server, ["own", "b"], [1, 4]).await;
	let shared = |id: &str| {
		let siblings = broadcaster.siblings().into_iter();
		let of = siblings.filter(|(_, at)| at.as_ref().is_some_and(|at| at.id == id));
		of.map(|(rendition, _)| std::sync::Arc::as_ptr(&rendition))
			.collect::<Vec<_>>()
	};
	let one = shared("one");
	assert_eq!(one.len(), 2);
	assert_eq!(one, shared("two"));
	let (_, body) = request(&server, "/room/live/master.m3u8").await;
	for line in body.lines().filter(|line| line.contains("/include/")) {
		assert_eq!(
			request(&server, &format!("/room/live/{line}")).await.0,
			StatusCode::OK,
			"{line}"
		);
	}
	// The one that stays keeps them.
	root.include.remove("one");
	update(&mut live, &root, 1);
	lists(&server, ["own", "b"], [1, 2]).await;
	assert_eq!(one, shared("two"));
}

/// An include whose catalog ended keeps its renditions, but they are listed only within its share.
#[tokio::test(start_paused = true)]
async fn an_ended_include_is_listed_within_its_share() {
	let origin = moq_tokio::origin::spawn();
	let ended = publish(&origin, "room/big", &Identity::random(), &ladder("b", 256));
	let _finished = ended.catalog.finish().unwrap();
	let mut root = ladder("own", 1);
	include(&mut root, ["i0".into()], "./big");
	let mut live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	lists(&server, ["own", "b"], [1, 256]).await;
	include(&mut root, (1..16).map(|at| format!("i{at}")), "./big");
	update(&mut live, &root, 1);
	lists(&server, ["own", "b"], [1, 4_096]).await;
	include(&mut root, ["i16".into()], "./big");
	update(&mut live, &root, 2);
	lists(&server, ["own", "b"], [1, 0]).await;
}

/// An include is weighed again as more join, by its catalog's size as well as by what it lists.
#[tokio::test(start_paused = true)]
async fn a_listed_include_is_left_out_once_its_share_shrinks_below_its_size() {
	let origin = moq_tokio::origin::spawn();
	let mut big = ladder("b", 1);
	for video in big.video.renditions.values_mut() {
		// Written as hex, so 900 KB of the catalog's JSON.
		video.description = Some(vec![0; 450_000].into());
	}
	let _big = publish(&origin, "room/big", &Identity::random(), &big);
	let mut root = ladder("own", 1);
	include(&mut root, ["i0".into()], "./big");
	let mut live = publish(&origin, "room/live", &Identity::random(), &root);
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	lists(&server, ["own", "b"], [1, 1]).await;
	// 16 catalogs of 2 MiB, shared by 40.
	let few = root.clone();
	include(&mut root, (1..40).map(|at| format!("i{at}")), "./big");
	update(&mut live, &root, 1);
	lists(&server, ["own", "b"], [1, 0]).await;
	update(&mut live, &few, 2);
	lists(&server, ["own", "b"], [1, 1]).await;
}

#[tokio::test(start_paused = true)]
async fn only_a_playlist_refuses_a_long_query() {
	let origin = moq_tokio::origin::spawn();
	let live = publish(&origin, "room/live", &Identity::random(), &ladder("v", 1));
	frames(&live.video, 0);
	let server = Server::spawned(origin.consume(), Default::default());
	lists(&server, ["v"], [1]).await;
	let query = |len: usize| format!("jwt={}", "q".repeat(len - 4));
	let (_, body) = request(&server, "/room/live/master.m3u8").await;
	let media = body.lines().find(|line| line.starts_with('@')).unwrap();
	let media = format!("/room/live/{media}");
	let (_, body) = request(&server, &media).await;
	let segment = body.lines().find(|line| line.starts_with("seg/")).unwrap();
	let segment = media.replace("media.m3u8", segment);
	for playlist in ["/room/live/master.m3u8", "/room/live/manifest.mpd", &media] {
		let at = async |query: String| request(&server, &format!("{playlist}?{query}")).await.0;
		assert_eq!(at(query(8_000)).await, StatusCode::OK, "{playlist}");
		assert_eq!(at(query(8_001)).await, StatusCode::URI_TOO_LONG, "{playlist}");
		// Directives aren't repeated.
		assert_eq!(at(query(8_000) + "&_HLS_skip=YES").await, StatusCode::OK, "{playlist}");
	}
	let (status, _) = request(&server, &format!("{segment}?{}", query(8_001))).await;
	assert_eq!(status, StatusCode::OK);
}
