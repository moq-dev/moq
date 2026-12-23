//! When a playlist is loaded again.

use super::*;

/// A live playlist with nothing new is loaded half a target duration after its last load
/// began, however long the origin took to answer (RFC 8216 6.3.4).
#[tokio::test(start_paused = true)]
async fn a_slow_origin_does_not_stretch_the_reload_interval() {
	const LOADS: usize = 6;

	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/media.m3u8", listener.local_addr().unwrap());
	let server = tokio::spawn(async move {
		// Gaps need no fetch of their own.
		let body = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-GAP\n#EXTINF:2.0,\n0.m4s\n";
		let response = http_response("200 OK", &[], body.as_bytes());
		let mut loads = Vec::new();
		while loads.len() < LOADS {
			let (mut stream, _) = listener.accept().await.unwrap();
			loads.push(kio::clock::now());
			let _ = stream.read(&mut [0; 4096]).await.unwrap();
			kio::clock::sleep(Duration::from_millis(900)).await;
			stream.write_all(&response).await.unwrap();
		}
		loads
	});

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog, Config::new(Url::parse(&url).unwrap())).unwrap();
	let importer = tokio::spawn(async move { import.run().await });
	let loads = server.await.unwrap();
	importer.abort();

	// The first step also reads the playlist to tell a master from a media one.
	let intervals: Vec<_> = loads[2..].windows(2).map(|pair| pair[1] - pair[0]).collect();
	// The timer rounds up to the millisecond.
	assert!(
		(intervals.iter()).all(|interval| interval.as_millis().abs_diff(1000) <= 2),
		"{intervals:?}"
	);
}
