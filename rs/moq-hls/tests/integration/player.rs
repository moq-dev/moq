//! Play broadcasts through hls.js: the conformance ladder as classic HLS on a link between the two
//! video rates, a ladder cut on the segment grid at low latency on an unshaped link, and a
//! recording.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{Html, Response};
use futures::{SinkExt, TryStreamExt, channel::mpsc};
use moq_hls::export::{Kind, Resource, Route};

use crate::{
	conformance,
	support::{Pair, TIMEOUT},
};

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

/// A finished archive, republished over the session, plays whole and by range: through a resize the
/// catalog recorded, and across an object the store can't read.
#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn recorded() {
	use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory};

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let ts = conformance::encode(dir.path(), 18, &[], &[], &[]).await;

	let memory = Arc::new(InMemory::new());
	let store = moq_archive::Store::new(memory.clone(), "rec");
	let source = Pair::connect().await;
	let (publication, mut catalog, mut import) = conformance::publish(&source);
	let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(2));
	let recorder = moq_archive::Producer::new(store.clone(), publication.broadcast().consume(), config);
	let recorder = tokio::spawn(recorder.run());
	for chunk in ts.chunks(125_000_usize.next_multiple_of(188)) {
		import.decode(chunk).unwrap();
		// The recorder keeps up, as it would with a live source.
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	let finished = import.finish().unwrap();
	catalog.finish().unwrap();
	drop((finished, catalog, publication));
	let recorded = kio::clock::timeout(TIMEOUT, recorder).await;
	recorded.expect("the recorder ends with its source").unwrap().unwrap();

	// Damage the resizing rendition's third group: an object each, after the one opening the track.
	let objects: Vec<_> = memory.list(None).try_collect().await.unwrap();
	let mut objects: Vec<_> = objects.into_iter().map(|object| object.location).collect();
	objects.retain(|path| path.as_ref().starts_with("rec/1%2Eavc3/0"));
	objects.sort();
	memory.put(&objects[3], "damaged".into()).await.unwrap();

	let pair = Pair::connect().await;
	let replay = (pair.publisher)
		.route("live", moq_net::origin::RouteOptions::default())
		.unwrap();
	let consumer = moq_archive::Consumer::open(store, replay.broadcast().clone(), Default::default());
	let consumer = tokio::spawn(consumer.await.unwrap().run());
	replay.announce().unwrap();

	let app = pair.server().router().route(
		"/",
		axum::routing::get(|| async { Html("<link rel=icon href=data:,><video muted></video>") }),
	);
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let mut player = tokio::process::Command::new("bun")
		.current_dir("../../test/video")
		.args(["run", "vod", &url])
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	assert!(player.wait().await.unwrap().success());
	http.abort();
	consumer.abort();
}

/// hls.js defaults play part by part near the live edge, ahead of a `lowLatencyMode: false` player
/// of the same broadcast. The browser half checks playback; this half, what the server answered.
#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn low_latency() {
	const SECONDS: usize = 24;
	/// Enough for the classic player to start three target durations behind the live edge.
	const SEED: usize = 14;
	const CHUNK: Duration = Duration::from_millis(100);
	const CHUNKS_PER_SECOND: usize = 10;

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let ts = dir.path().join("grid.ts");
	// Every GOP fits the declared 2s join interval, as low-latency playback requires. The constant
	// transport rate (including null packets) gives each packet a send time.
	conformance::ffmpeg([
		&["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"],
		&["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"],
		&["-t", &SECONDS.to_string()],
		&["-filter_complex", "[0:v]split[high][scaled];[scaled]scale=320:180[low]"],
		&["-map", "[high]", "-map", "[low]", "-map", "1:a"],
		&["-c:v", "libx264", "-preset", "veryfast"],
		&["-x264-params", "keyint=60:min-keyint=60:scenecut=0"],
		&["-b:v:0", "1M", "-maxrate:v:0", "1M", "-bufsize:v:0", "1M"],
		&["-b:v:1", "300k", "-maxrate:v:1", "300k", "-bufsize:v:1", "300k"],
		&["-c:a", "aac", "-b:a", "96k"],
		&["-muxrate", "4M", "-f", "mpegts", ts.to_str().unwrap()],
	])
	.await;
	let ts = std::fs::read(ts).unwrap();

	let pair = Pair::connect().await;
	let (_publication, mut catalog, mut import) = conformance::publish(&pair);
	let server = pair.low_latency();
	let mut chunks = ts.chunks((4_000_000 / 8 / CHUNKS_PER_SECOND).next_multiple_of(188));
	for chunk in chunks.by_ref().take(SEED * CHUNKS_PER_SECOND) {
		import.decode(chunk).unwrap();
	}

	let reloads = Arc::new(Mutex::new(Vec::new()));
	let connected = Arc::new(tokio::sync::Notify::new());
	let ready = connected.clone();
	let app = server
		.router()
		.layer(axum::middleware::from_fn_with_state(reloads.clone(), record))
		.route(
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
		.args(["run", "ll-hls", &url])
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let feed = async {
		connected.notified().await;
		let start = kio::clock::now();
		for (i, chunk) in chunks.enumerate() {
			kio::clock::sleep_until(start.saturating_add(CHUNK * (i as u32 + 1))).await;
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

	// Each part the low-latency player's reloads asked for, by segment. With `lowLatencyMode` off,
	// hls.js still sends `_HLS_part`, but once per segment and for its last part.
	let mut asked = BTreeMap::<Kind, BTreeMap<u64, BTreeSet<usize>>>::new();
	for reload in reloads.lock().unwrap().iter() {
		assert!(reload.answered(), "{reload:?}");
		if let (LOW_LATENCY, Some(part)) = (reload.player.as_str(), reload.part) {
			let segments = asked.entry(reload.kind).or_default();
			segments.entry(reload.msn).or_default().insert(part);
		}
	}
	for kind in [Kind::Video, Kind::Audio] {
		let segments = asked.get(&kind).expect("blocking part reloads");
		let (first, last) = (*segments.keys().next().unwrap(), *segments.keys().last().unwrap());
		assert!(last > first + 1, "{kind:?} never advanced: {segments:?}");
		// The first and last segments are only partly live while the player watches.
		for msn in first + 1..last {
			let parts = segments.get(&msn).map_or(0, BTreeSet::len);
			assert!(
				parts > 1,
				"{kind:?} segment {msn} was not reloaded by part: {segments:?}"
			);
		}
	}
}

/// The player running hls.js defaults, as its page names it.
const LOW_LATENCY: &str = "low-latency";

/// A blocking playlist reload the server finished answering.
#[derive(Debug)]
struct Reload {
	/// The `player` query the page put on the master playlist, which every child URL carries.
	player: String,
	kind: Kind,
	msn: u64,
	part: Option<usize>,
	status: StatusCode,
	body: String,
}

impl Reload {
	/// Whether it was answered with a playlist listing the part asked for, its whole segment, or the
	/// end of the broadcast.
	fn answered(&self) -> bool {
		let segment = format!(".{}.m4s", self.msn);
		let parts = self
			.body
			.lines()
			.filter(|line| line.starts_with("#EXT-X-PART:") && line.contains(&segment))
			.count();
		let whole = self
			.body
			.lines()
			.any(|line| line.starts_with("seg/") && line.contains(&segment));
		let ended = self.body.ends_with("#EXT-X-ENDLIST\n");
		self.status == StatusCode::OK && (whole || ended || self.part.is_some_and(|part| parts > part))
	}
}

/// Record each blocking reload once its whole playlist is rendered. A reload the player abandons
/// drops this future, so it is never recorded.
async fn record(
	State(reloads): State<Arc<Mutex<Vec<Reload>>>>,
	Query(query): Query<BTreeMap<String, String>>,
	request: Request,
	next: Next,
) -> Response {
	let route = Route::parse(request.uri().path());
	let response = next.run(request).await;
	let (Some(msn), Some(Resource::Media { kind, .. })) = (query.get("_HLS_msn"), route.map(|route| route.resource))
	else {
		return response;
	};
	let (parts, body) = response.into_parts();
	let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
	reloads.lock().unwrap().push(Reload {
		player: query["player"].clone(),
		kind,
		msn: msn.parse().unwrap(),
		part: query.get("_HLS_part").map(|part| part.parse().unwrap()),
		status: parts.status,
		body: String::from_utf8(body.to_vec()).unwrap(),
	});
	Response::from_parts(parts, Body::from(body))
}
