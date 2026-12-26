use futures_util::FutureExt;
use moq_rtsp::fake::{self, Media, Server};

use super::*;

/// A pull publishes under the ingest's `live_edges` in place of the caller's budget, which `None`
/// keeps.
#[tokio::test]
async fn a_pull_applies_its_live_edge_limit() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	for limit in [moq_mux::Ingest::default().live_edges, None] {
		let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
		let config = moq_net::origin::Config::default();
		let pool = config.pool.clone();
		let origin = moq_tokio::origin::spawn_config(config).with_live_edges(Some(0));
		let consumer = origin.consume();
		let mut ingest = moq_mux::Ingest::default();
		ingest.live_edges = limit;
		let target = ImportTarget {
			origin,
			name: "camera".to_string(),
			ingest,
		};
		let stop = target.ingest.stop.clone();
		let pull = tokio::spawn(connect_import(target, server.url()));
		let mut session = server.accept(0).await;
		let mut routes = consumer.routes();
		// Drive a 2 fps camera past the sender-report hold. Stop advancing
		// once the importer writes media, bounded by its 30 s keyframe limit.
		let mut at = 0;
		while pool.charged() == 0 {
			assert!(at < 30 * 90_000, "camera never started publishing");
			let nal = if at == 0 { fake::H264_IDR } else { fake::H264_SLICE };
			session.video(0, at, &[nal]).await;
			tokio::task::yield_now().await;
			clock.advance(Duration::from_millis(500)).unwrap();
			at += 45_000;
		}

		// Both pulls must process another group, even when the zero budget
		// displaced the catalog before the pull could read it and announce.
		let before = pool.charged();
		session.video(0, at, &[fake::H264_IDR]).await;
		session.video(0, at + 45_000, &[fake::H264_SLICE]).await;
		pool.downgrade().charged(before + 1).await.unwrap();

		if limit.is_some() {
			routes.next().await.expect("camera announced");
			let broadcast = consumer.request("camera", None).await.unwrap();
			let mut catalogs = hang::catalog::Catalog::<()>::subscribe(&broadcast).await.unwrap();
			let catalog = catalogs.next().await.unwrap().unwrap().value;
			let name = catalog.video.renditions.keys().next().unwrap();
			let mut video = broadcast.track(name).unwrap().subscribe(None).await.unwrap();
			video
				.recv_group()
				.await
				.unwrap()
				.unwrap()
				.read_frame()
				.await
				.unwrap()
				.unwrap();
		} else {
			assert!(routes.next().now_or_never().is_none(), "zero budget announced a camera");
		}
		stop.stop();
		assert!(pull.await.unwrap().is_ok(), "stop should end the import cleanly");
	}
}
