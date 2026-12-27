//! Two includes of one broadcast. All 256 rungs join after a config switch at 4 s
//! followed by a bitrate measurement. Only segments 2 and later use the current init.

use std::time::Duration;

use hang::catalog::{AudioCodec, AudioConfig, Include};
use moq_hls::{
	Server,
	bench::{HISTORY_READS, HISTORY_UPDATES},
	export::{Route, token},
};
use moq_mux::catalog::hang::Catalog;
use moq_net::{Timestamp, origin::RouteOptions};

pub async fn join() {
	let origin = moq_tokio::origin::spawn();
	let root = moq_net::Identity::random();
	let child = moq_net::Identity::random();
	let route = |name, id| origin.route(name, RouteOptions::hidden().with_identity(id, 0)).unwrap();
	let parent = route("room/live", root.clone());
	let ladder = route("room/ladder", child.clone());
	let snapshots = |route: &moq_net::origin::Route| {
		let track = route
			.broadcast()
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false))
	};
	let mut parent_track = snapshots(&parent);
	let mut child_track = snapshots(&ladder);
	let mut master: Catalog = Catalog::default();
	master.sync.interval = Some(Duration::from_secs(2));
	for id in ["a", "b"] {
		master.include.insert(
			id.into(),
			Include::new(moq_net::path::Relative::new("./ladder").unwrap()),
		);
	}
	parent_track.update(&master, Timestamp::ZERO).unwrap();
	let mut catalog: Catalog = Catalog::default();
	for (at, channels, bitrate) in [(0, 1, 64_000), (4, 2, 128_000), (6, 2, 130_000)] {
		for i in 0..256 {
			let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, channels);
			audio.track = Some("audio".into());
			audio.bitrate = Some(bitrate);
			catalog.audio.renditions.insert(format!("r{i}"), audio);
		}
		child_track.update(&catalog, Timestamp::from_secs(at).unwrap()).unwrap();
	}
	let media = ladder
		.broadcast()
		.create_track("audio", hang::container::track_info(2))
		.unwrap();
	for second in (0..12).step_by(2) {
		let timestamp = Timestamp::from_secs(second).unwrap();
		let mut payload = bytes::BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]),
		}
		.encode(&mut payload)
		.unwrap();
		media
			.append_group(moq_net::frame::Frame::new(timestamp, payload.freeze()))
			.unwrap()
			.finish_at((second + 2) * 1_000_000)
			.unwrap();
	}
	ladder.announce().unwrap();
	parent.announce().unwrap();
	HISTORY_READS.set(0);
	HISTORY_UPDATES.set(0);
	let server = Server::new(origin.consume(), Default::default());
	let _broadcaster = server.broadcaster("room/live").await.unwrap();
	let requests = (0..256).map(|i| {
		let alias = ["a", "b"][i % 2];
		let uri = format!(
			"/room/live/@{}/include/{alias}/audio/r{i}/@{}/media.m3u8",
			token(&root),
			token(&child)
		);
		let server = &server;
		async move {
			let route = Route::parse(&uri).unwrap();
			let response = server.respond(&route, Default::default()).await;
			assert_eq!(response.status(), 200, "{uri}");
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let playlist = m3u8_rs::parse_media_playlist_res(&body).unwrap();
			assert_eq!(playlist.media_sequence, 2, "{uri}");
			assert!(!playlist.segments.is_empty());
		}
	});
	futures_util::future::join_all(requests).await;
	assert_eq!(HISTORY_READS.get(), 1);
	assert_eq!(HISTORY_UPDATES.get(), 3);
}
