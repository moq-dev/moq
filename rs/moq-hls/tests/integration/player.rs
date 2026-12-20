//! Play the conformance ladder through hls.js on a link between the two video rates.

use std::time::Duration;

use axum::body::Body;
use axum::response::{Html, Response};
use futures::{SinkExt, channel::mpsc};

use crate::{conformance, support::Pair};

#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn playback() {
	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	// Constant transport rate (including null packets) gives each packet a send time.
	let ts = conformance::encode(
		dir.path(),
		// Play through two complete 3s GOPs after the resize at 12s.
		18,
		&["-b:v", "400k", "-maxrate", "400k", "-bufsize", "400k"],
		&[
			"-b:v:0",
			"2M",
			"-maxrate:v:0",
			"2M",
			"-bufsize:v:0",
			"2M",
			"-nal-hrd:v:0",
			"cbr",
		],
		&["-muxrate", "4000000"],
	)
	.await;
	let pair = Pair::connect().await;
	let (_publication, mut catalog, mut import) = conformance::publish(&pair);
	let server = pair.server();
	let mut chunks = ts.chunks(125_000_usize.next_multiple_of(188));
	for chunk in chunks.by_ref().take(4) {
		import.decode(chunk).unwrap();
	}
	{
		let mut current = catalog.modify(None).unwrap();
		assert_eq!(current.video.renditions.len(), 2, "{:?}", current.video);
		for video in current.video.renditions.values_mut() {
			video.bitrate = Some(match video.coded_width {
				Some(640) => 2_000_000,
				Some(320) => 400_000,
				_ => panic!("unexpected rendition {video:?}"),
			});
		}
	}
	let broadcaster = server.broadcaster("live").await.unwrap();
	let mut renditions = broadcaster.renditions();
	for _ in 0..3 {
		renditions.next().await.unwrap().unwrap();
	}
	// Give the player a live window at startup, then grow it at the mux rate.
	for chunk in chunks.by_ref().take(28) {
		import.decode(chunk).unwrap();
	}

	let connected = std::sync::Arc::new(tokio::sync::Notify::new());
	let ready = connected.clone();
	let app = server.router().layer(axum::middleware::map_response(shape)).route(
		"/",
		axum::routing::get(move || async move {
			ready.notify_one();
			Html("<link rel=icon href=data:,><video muted></video>")
		}),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let mut player = tokio::process::Command::new("bun")
		.current_dir("../../test/video")
		.args(["run", "hls", &url])
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let feed = async {
		connected.notified().await;
		let start = kio::clock::now();
		for (i, chunk) in chunks.enumerate() {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(250 * (i as u64 + 1)))).await;
			import.decode(chunk).unwrap();
		}
		let finished = import.finish().unwrap();
		catalog.finish().unwrap();
		finished
	};
	let _finished = tokio::select! {
		status = player.wait() => panic!("player exited before publication finished: {status:?}"),
		finished = feed => finished,
	};
	assert!(player.wait().await.unwrap().success());
	http.abort();
}

// A deep, finite FIFO per HTTP response. Once full, backpressure reaches the server.
// Drain at 1 Mbit/s, so a 2 Mbit/s fragment builds up seconds of queueing delay.
async fn shape(response: Response) -> Response {
	use futures::StreamExt;
	let (parts, body) = response.into_parts();
	let (mut tx, rx) = mpsc::channel(128);
	tokio::spawn(async move {
		let mut stream = body.into_data_stream();
		while let Some(data) = stream.next().await {
			let mut data = data.unwrap();
			while !data.is_empty() {
				let chunk = data.split_to(data.len().min(8192));
				if tx.send(chunk).await.is_err() {
					return;
				}
			}
		}
	});
	Response::from_parts(
		parts,
		Body::from_stream(rx.then(|chunk| async move {
			kio::clock::sleep(Duration::from_secs_f64(chunk.len() as f64 / 125_000.0)).await;
			Ok::<_, std::convert::Infallible>(chunk)
		})),
	)
}
