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
use futures_channel::mpsc;
use futures_util::{SinkExt, TryStreamExt};
use moq_hls::export::{Kind, Resource, Route};

use crate::{
	conformance,
	support::{Pair, TIMEOUT, get},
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
	use futures_util::StreamExt;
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

/// Archives recorded in memory from a source, each republished over one session.
struct Archives {
	memory: Arc<object_store::memory::InMemory>,
	pair: Pair,
	served: Vec<(moq_net::origin::Route, tokio::task::JoinHandle<moq_archive::Result<()>>)>,
}

type Recorder = tokio::task::JoinHandle<moq_archive::Result<moq_archive::producer::Summary>>;

impl Archives {
	async fn new() -> Self {
		Self {
			memory: Default::default(),
			pair: Pair::connect().await,
			served: Vec::new(),
		}
	}

	fn store(&self, name: &str) -> moq_archive::Store<Arc<object_store::memory::InMemory>> {
		moq_archive::Store::new(self.memory.clone(), name)
	}

	/// Record `publication` as `name`, an object to a group with enough payload.
	fn record(&self, name: &str, publication: &moq_net::origin::Route) -> Recorder {
		let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(2));
		let recorder = moq_archive::Producer::new(self.store(name), publication.broadcast().consume(), config);
		tokio::spawn(recorder.run())
	}

	/// The media objects of the rendition whose archived name is `track`, oldest first.
	async fn objects(&self, name: &str, track: &str) -> Vec<object_store::path::Path> {
		use object_store::ObjectStore;

		let objects: Vec<_> = self.memory.list(None).try_collect().await.unwrap();
		let mut objects: Vec<_> = objects.into_iter().map(|object| object.location).collect();
		objects.retain(|path| path.as_ref().starts_with(&format!("{name}/{track}/0")));
		objects.sort();
		objects
	}

	async fn damage(&self, object: &object_store::path::Path) {
		use object_store::ObjectStoreExt;

		self.memory.put(object, "damaged".into()).await.unwrap();
	}

	/// Republish the archive recorded as `name`.
	async fn serve(&mut self, name: &str) {
		let options = moq_net::origin::RouteOptions::default();
		let replay = self.pair.publisher.route(name, options).unwrap();
		let broadcast = replay.broadcast().clone();
		let consumer = moq_archive::Consumer::open(self.store(name), broadcast, Default::default());
		let consumer = tokio::spawn(consumer.await.unwrap().run());
		replay.announce().unwrap();
		self.served.push((replay, consumer));
	}

	/// Run the browser half `script` against what is served.
	async fn play(&self, script: &str) {
		let app = self.pair.server().router().route(
			"/",
			axum::routing::get(|| async { Html("<link rel=icon href=data:,><video muted></video>") }),
		);
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		let mut player = tokio::process::Command::new("bun")
			.current_dir("../../test/video")
			.args(["run", script, &url])
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		assert!(player.wait().await.unwrap().success());
		http.abort();
	}
}

impl Drop for Archives {
	fn drop(&mut self) {
		for (_, consumer) in &self.served {
			consumer.abort();
		}
	}
}

async fn stored(recorder: Recorder) {
	let recorded = kio::clock::timeout(TIMEOUT, recorder).await;
	recorded.expect("the recorder ends with its source").unwrap().unwrap();
}

/// A finished archive, republished over the session, plays whole and by range: through a resize the
/// catalog recorded, and across an object the store can't read.
#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn recorded() {
	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	// Keep each of the resizing rendition's groups above the producer's payload target.
	let rate = ["-b:v", "1M", "-maxrate", "1M", "-bufsize", "1M", "-nal-hrd", "cbr"];
	let ts = conformance::encode(dir.path(), 18, &rate, &[], &[]).await;

	let mut archives = Archives::new().await;
	let source = Pair::connect().await;
	let (publication, mut catalog, mut import) = conformance::publish(&source);
	let recorder = archives.record("live", &publication);
	for chunk in ts.chunks(125_000_usize.next_multiple_of(188)) {
		import.decode(chunk).unwrap();
		// The recorder keeps up, as it would with a live source.
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
	let finished = import.finish().unwrap();
	catalog.finish().unwrap();
	drop((finished, catalog, publication));
	stored(recorder).await;

	// Damage the resizing rendition's groups at 6 s and 9 s, each an object of its own.
	let objects = archives.objects("live", "1%2Eavc3").await;
	assert_eq!(objects.len(), 6, "{objects:?}");
	for lost in &objects[2..4] {
		archives.damage(lost).await;
	}
	archives.serve("live").await;
	archives.play("vod").await;
}

/// Encode `args`, an ffmpeg output each of 30 fps test pictures (`[0:v]`) and a tone (`1:a`).
async fn encode(filter: &str, args: &[&[&str]]) {
	conformance::ffmpeg([
		&["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"],
		&["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"],
		&["-filter_complex", filter],
		&args.concat(),
	])
	.await;
}

/// Encode video at `rate`, a keyframe every `gop` seconds.
fn x264(gop: usize, rate: &str) -> Vec<String> {
	let frames = gop * 30;
	let params = format!("keyint={frames}:min-keyint={frames}:scenecut=0");
	let args = ["-c:v", "libx264", "-preset", "veryfast", "-x264-params", &params];
	let rates = ["-b:v", rate, "-maxrate", rate, "-bufsize", rate];
	args.into_iter().chain(rates).map(str::to_string).collect()
}

/// Broadcasts of transport streams, each imported at its own timestamps.
struct Ladders {
	source: Pair,
	clock: moq_mux::Clock,
	broadcasts: Vec<Ladder>,
	/// How long each stream's media lasts from zero, in seconds.
	seconds: usize,
}

struct Ladder {
	publication: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	/// Each stream and the second it starts at.
	imports: Vec<(Vec<u8>, usize, moq_mux::import::Demuxer)>,
}

impl Ladders {
	/// How much of each stream one [`feed`](Self::feed) imports.
	const STEP: Duration = Duration::from_millis(250);

	async fn new(seconds: usize) -> Self {
		Self {
			source: Pair::connect().await,
			clock: moq_mux::Clock::new(),
			broadcasts: Vec::new(),
			seconds,
		}
	}

	/// Publish `streams`, each starting at a second of its own, as `path`.
	fn publish(&mut self, path: &str, include: Option<&str>, streams: &[(&[u8], usize)]) -> &moq_net::origin::Route {
		self.publish_with_interval(path, include, streams, Duration::from_secs(2))
	}

	fn publish_with_interval(
		&mut self,
		path: &str,
		include: Option<&str>,
		streams: &[(&[u8], usize)],
		interval: Duration,
	) -> &moq_net::origin::Route {
		let publication = self.source.publisher.route(path, Default::default()).unwrap();
		let mut broadcast = publication.broadcast().clone();
		let mut seeded = moq_mux::catalog::hang::Catalog::<()>::default();
		seeded.sync.interval = Some(interval);
		if let Some(include) = include {
			let include = hang::catalog::Include::new(moq_net::path::Relative::new(include).unwrap());
			seeded.include.insert("late".into(), include);
		}
		let config = moq_mux::catalog::Config::default()
			.with_catalog(seeded)
			.with_clock(self.clock.clone())
			// A range of a live broadcast lists what it still holds.
			.with_max_age(Duration::from_secs(60));
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let imports = streams.iter().map(|(stream, start)| {
			let timebase = catalog.timebase();
			let zero = moq_net::Timestamp::from_micros(0).unwrap();
			timebase.place(zero, self.clock.wall_clock(zero).unwrap()).unwrap();
			let format = moq_mux::import::ContainerFormat::Ts;
			let init = moq_mux::import::ContainerInit::new(format, bytes::Bytes::new()).with_timebase(timebase);
			let import = moq_mux::import::Demuxer::new(broadcast.clone(), catalog.reserve(), &init).unwrap();
			(stream.to_vec(), *start, import)
		});
		let imports = imports.collect();
		self.broadcasts.push(Ladder {
			publication,
			catalog,
			imports,
		});
		&self.broadcasts.last().unwrap().publication
	}

	fn steps(&self) -> usize {
		self.seconds * 1_000 / Self::STEP.as_millis() as usize
	}

	/// Import the media of `step`.
	fn feed(&mut self, step: usize) {
		let steps = self.steps();
		for (stream, start, import) in self.broadcasts.iter_mut().flat_map(|ladder| &mut ladder.imports) {
			let first = *start * 1_000 / Self::STEP.as_millis() as usize;
			let packets = stream.len() / 188;
			let at = |step: usize| packets * step.saturating_sub(first) / (steps - first) * 188;
			import.decode(&stream[at(step)..at(step + 1)]).unwrap();
		}
	}

	/// End every broadcast, each served until what this returns drops.
	fn finish(self) -> (Pair, Vec<impl Sized>) {
		let finished = self.broadcasts.into_iter().map(|mut ladder| {
			let imports = ladder.imports.into_iter();
			let finished: Vec<_> = imports.map(|(.., import)| import.finish().unwrap()).collect();
			ladder.catalog.finish().unwrap();
			(finished, ladder.catalog, ladder.publication)
		});
		(self.source, finished.collect())
	}
}

/// Finished archives of 3 s GOPs on the 2 s grid play to the end from either initial level: whole
/// ones, and ones whose high rendition starts late because its oldest object is damaged, its source
/// was added late, or it is included from a broadcast that started late.
#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn recorded_ladders() {
	/// Where the late high rendition starts, on a GOP of the low one.
	const LATE: usize = 6;
	const SECONDS: usize = 18;

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let paths = ["low.ts", "high.ts", "late.ts"].map(|name| dir.path().join(name));
	let [low, high, late] = paths.each_ref().map(|path| path.to_str().unwrap());
	let end = SECONDS.to_string();
	let (slow, fast) = (x264(3, "300k"), x264(3, "1M"));
	let [slow, fast] = [&slow, &fast].map(|args| args.iter().map(String::as_str).collect::<Vec<_>>());
	encode(
		&format!("[0:v]split=3[high][copy][scaled];[scaled]scale=320:180[low];[copy]trim=start={LATE}[late]"),
		&[
			&["-map", "[low]", "-map", "1:a", "-c:a", "aac", "-b:a", "96k"],
			&slow,
			&["-to", &end, low, "-map", "[high]"],
			&fast,
			&["-to", &end, high, "-map", "[late]"],
			&fast,
			&["-to", &end, late],
		],
	)
	.await;
	let [low, high, late] = paths.map(|path| std::fs::read(path).unwrap());

	let mut archives = Archives::new().await;
	let mut ladders = Ladders::new(SECONDS).await;
	let recorders = [
		("healthy", None, vec![(&*low, 0), (&*high, 0)]),
		("damaged", None, vec![(&*low, 0), (&*high, 0)]),
		("added", None, vec![(&*low, 0), (&*late, LATE)]),
		("root", Some("./child"), vec![(&*low, 0)]),
		("child", None, vec![(&*late, LATE)]),
	]
	.map(|(name, include, streams)| archives.record(name, ladders.publish(name, include, &streams)));
	for step in 0..ladders.steps() {
		ladders.feed(step);
		// The recorders keep up, as they would with a live source.
		kio::clock::sleep(Duration::from_millis(25)).await;
	}
	let damaged = ladders.broadcasts[1].catalog.snapshot().video.renditions;
	let (high, _) = (damaged.iter())
		.find(|(_, video)| video.coded_width == Some(640))
		.expect("the high rendition");
	let high = high.replace('.', "%2E");
	let (_source, finished) = ladders.finish();
	drop(finished);
	for recorder in recorders {
		stored(recorder).await;
	}

	// The two groups the high rendition opens with.
	let objects = archives.objects("damaged", &high).await;
	for object in &objects[..2] {
		archives.damage(object).await;
	}
	for name in ["healthy", "damaged", "added", "root", "child"] {
		archives.serve(name).await;
	}
	archives.play("ladders").await;
}

/// At the 6 s grid line both video segments start with the same GOP, and audio starts
/// with the group containing the line. FFmpeg can pack a different number of AAC frames
/// into each PES, so read those first samples from the publisher before asking HLS.
async fn long_gop_offset(ladder: &Ladder, seconds: u64) -> Duration {
	let source = ladder.publication.broadcast().consume();
	let catalog = ladder.catalog.snapshot();
	let at = moq_net::Timestamp::from_secs(seconds).unwrap();
	let first = async |name: &str| {
		let track = source.track(name).unwrap();
		let key = track.info().await.unwrap().rescale(at).unwrap().value();
		let start = moq_net::track::Start::Time(key);
		let mut groups = track.subscribe(start).await.unwrap().ordered();
		let sample = groups.read_frame().await.unwrap().expect("seeded media");
		assert!(sample.group <= key, "{name} has no group covering {seconds} s");
		Duration::try_from(sample.frame.timestamp).unwrap()
	};
	let mut videos = catalog.video.renditions.keys();
	let video = first(videos.next().unwrap()).await;
	assert_eq!(video, first(videos.next().unwrap()).await);
	let audio = first(catalog.audio.renditions.keys().next().unwrap()).await;
	audio - video
}

/// Live broadcasts, one of 3 s GOPs on the 2 s grid, one declaring its 3 s interval, and one with
/// 2 s GOPs, followed live and by a range that grows until they end.
#[tokio::test]
#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]
async fn long_gops() {
	const SECONDS: usize = 24;
	const START: u64 = 6;
	/// Enough for players to start three target durations behind the live edge.
	const SEED: usize = 14;

	kio::clock::host_time();
	let dir = tempfile::tempdir().unwrap();
	let mut ladders = Ladders::new(SECONDS).await;
	for (name, gop) in [("long", 3), ("raised", 3), ("even", 2)] {
		let paths = ["low", "high"].map(|rung| dir.path().join(format!("{name}.{rung}.ts")));
		let [low, high] = paths.each_ref().map(|path| path.to_str().unwrap());
		let end = SECONDS.to_string();
		let (slow, fast) = (x264(gop, "300k"), x264(gop, "1M"));
		let [slow, fast] = [&slow, &fast].map(|args| args.iter().map(String::as_str).collect::<Vec<_>>());
		encode(
			"[0:v]split[high][scaled];[scaled]scale=320:180[low]",
			&[
				&["-map", "[low]", "-map", "1:a", "-c:a", "aac", "-b:a", "96k"],
				&slow,
				&["-to", &end, low, "-map", "[high]"],
				&fast,
				&["-to", &end, high],
			],
		)
		.await;
		let [low, high] = paths.map(|path| std::fs::read(path).unwrap());
		let streams = [(&low[..], 0), (&high[..], 0)];
		let route = if name == "raised" {
			ladders.publish_with_interval(name, None, &streams, Duration::from_secs(3))
		} else {
			ladders.publish(name, None, &streams)
		};
		route.announce().unwrap();
	}
	let seeded = SEED * 1_000 / Ladders::STEP.as_millis() as usize;
	// Join a second exporter one GOP later. Compare the media sequence of the same
	// segment by URI, even if the two playlists start at different points.
	let early = seeded - 3_000 / Ladders::STEP.as_millis() as usize;
	for step in 0..early {
		ladders.feed(step);
	}
	let first_server = ladders.source.server();
	let first = raised_playlist(&first_server.router()).await;
	for step in early..seeded {
		ladders.feed(step);
	}
	let second_server = ladders.source.server();
	let second = raised_playlist(&second_server.router()).await;
	let server = ladders.source.server();
	let long = ladders
		.broadcasts
		.iter()
		.find(|ladder| ladder.publication.broadcast().info().path.as_str() == "long")
		.unwrap();
	let offset = long_gop_offset(long, START).await;
	let range_master = get(&server.router(), &format!("/long/master.m3u8?start={START}")).await;
	let range_master = String::from_utf8_lossy(range_master.body());
	let offsets: Vec<_> = range_master
		.lines()
		.filter_map(|line| line.strip_prefix("#EXT-X-START:TIME-OFFSET="))
		.collect();
	assert_eq!(
		offsets,
		[format!("{:.5},PRECISE=YES", offset.as_secs_f64())],
		"{range_master}"
	);
	let shared = first.segments.last().unwrap();
	let index = second.segments.iter().position(|s| s.uri == shared.uri).unwrap();
	assert_eq!(
		first.media_sequence + first.segments.len() as u64 - 1,
		second.media_sequence + index as u64
	);

	let connected = Arc::new(tokio::sync::Notify::new());
	let ready = connected.clone();
	let app = server.router().route(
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
		.args(["run", "long-gops", &url])
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	connected.notified().await;
	let start = kio::clock::now();
	for step in seeded..ladders.steps() {
		let due = start.saturating_add(Ladders::STEP * (step - seeded + 1) as u32);
		kio::clock::sleep_until(due).await;
		ladders.feed(step);
	}
	let _finished = ladders.finish();
	assert!(player.wait().await.unwrap().success());
	http.abort();
}

async fn raised_playlist(app: &axum::Router) -> m3u8_rs::MediaPlaylist {
	let master = get(app, "/raised/master.m3u8").await;
	let master = m3u8_rs::parse_master_playlist_res(master.body()).unwrap();
	let high = master
		.variants
		.iter()
		.find(|variant| variant.resolution.as_ref().is_some_and(|size| size.width == 640))
		.expect("the high rendition");
	let media = get(app, &format!("/raised/{}", high.uri)).await;
	assert!(!String::from_utf8_lossy(media.body()).contains("#EXT-X-GAP"));
	m3u8_rs::parse_media_playlist_res(media.body()).unwrap()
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
		let listed = self.part.is_some_and(|part| {
			let part = format!(".{}.{part}.m4s", self.msn);
			(self.body.lines()).any(|line| line.starts_with("#EXT-X-PART:") && line.contains(&part))
		});
		let whole = self
			.body
			.lines()
			.any(|line| line.starts_with("seg/") && line.contains(&segment));
		let ended = self.body.ends_with("#EXT-X-ENDLIST\n");
		self.status == StatusCode::OK && (whole || ended || listed)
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
