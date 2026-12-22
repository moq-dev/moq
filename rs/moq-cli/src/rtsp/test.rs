use moq_rtsp::fake::{self, Media, Server};

use super::*;

/// A pull publishes under the ingest's `live_edges` in place of the caller's budget, which `None`
/// keeps.
#[tokio::test]
async fn a_pull_applies_its_live_edge_limit() {
	kio::clock::host_time(); // real sockets
	for limit in [moq_mux::Ingest::default().live_edges, None] {
		let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
		let origin = moq_tokio::origin::spawn().with_live_edges(Some(0));
		let consumer = origin.consume();
		let mut ingest = moq_mux::Ingest::default();
		ingest.live_edges = limit;
		let target = ImportTarget {
			origin,
			name: "camera".to_string(),
			ingest,
		};
		let pull = tokio::spawn(connect_import(target, server.url()));
		let mut session = server.accept(0).await;
		// At a live pace with a sender report, so the import's startup hold releases.
		let camera = async {
			for at in 0..1_000 {
				let nal = if at % 10 == 0 { fake::H264_IDR } else { fake::H264_SLICE };
				session.video(0, at * 3000, &[nal]).await;
				if at == 0 {
					session.rtcp(0, 0).await;
				}
				kio::clock::sleep(Duration::from_millis(33)).await;
			}
		};
		let wait = Duration::from_secs(if limit.is_some() { 10 } else { 2 });
		tokio::select! {
			() = camera => panic!("the probe never settled"),
			kept = crate::moq::test::cached(&consumer, "camera", wait) => assert_eq!(kept, limit.is_some()),
		}
		pull.abort();
	}
}
