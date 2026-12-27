//! The HTTP serve path and the export's lookups, through the public API.

#[path = "../fixtures/avc.rs"]
mod avc;

use std::time::Duration;

use axum::http::StatusCode;
use moq_hls::export::{Broadcaster, Route, renditions};

use crate::support::*;

/// The caller drives both HTTP export and publisher takeovers without a Tokio runtime.
#[kio::test]
async fn caller_drives_the_server() {
	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	kio::clock::sim::spawn(moq_net::clock::run(driver));
	let mut publisher = Publisher::new(&origin, "live", Default::default());
	publisher.write(0, 5, 1);
	let server = moq_hls::Server::new(origin.consume(), Default::default());

	let driving = kio::clock::sim::spawn(server.take_driver().unwrap().run());
	assert!(server.clone().take_driver().is_none());
	let app = server.router();
	let media = media_uri(&app, "live").await;
	let playlist = get(&app, &media).await;
	assert_eq!(playlist.status(), StatusCode::OK);
	let uri = media.replace("media.m3u8", &segment(std::str::from_utf8(playlist.body()).unwrap(), 0));
	let first = get(&app, &uri).await;
	assert_eq!(first.status(), StatusCode::OK);
	assert!(!first.body().is_empty());

	kio::clock::sleep(Duration::from_millis(1279)).await;
	assert_eq!(get(&app, &media).await.status(), StatusCode::OK);
	let warm = get(&app, &uri).await;
	assert_eq!(warm.status(), StatusCode::OK);
	assert_eq!(warm.body(), first.body());

	// Observe eviction without renewing the lease. Demand must last a full window plus
	// the idle grace from the warm GET, past the original deadline.
	let used = kio::clock::now();
	let mut demand = publisher.route.broadcast().demand();
	assert!(demand.wanted_changed().await.unwrap());
	assert!(!demand.wanted_changed().await.unwrap());
	assert_eq!(
		used.elapsed(),
		moq_hls::export::Config::default().window + moq_hls::server::IDLE_GRACE
	);
	drop(app);

	let current = server.broadcaster("live").await.expect("announced");
	let mut events = current.renditions();
	assert!(matches!(
		events.next().await.unwrap(),
		Some(renditions::Event::Added(_))
	));
	let mut replacement = Publisher::new(&origin, "live", Default::default());
	while events.next().await.unwrap().is_some() {}

	drop((events, current));

	// A recording outlives the server. Its media still advances until the cursor drops.
	let mut cursor = rendition(&server, "live").await.segments();
	drop(server);
	replacement.write(0, 5, 2);
	let segment = cursor.next().await.unwrap().expect("recorded segment");
	assert!(!segment.media.expect("media, not a gap").is_empty());
	drop(cursor);
	driving.await.unwrap();
}

/// A fixed identity pins the URLs. Follow the master to each rendition and hash the actual
/// HTTP bodies, including the init and media, so a muxer change also invalidates cache keys.
#[kio::test]
async fn packaging_version_tracks_served_bytes() {
	use moq_mux::catalog::hang::Wire;
	use moq_mux::container::{Frame, Kind};

	async fn packaged(hash: &mut rind::digest::Context, app: &axum::Router, uri: &str) -> bytes::Bytes {
		let response = get(app, uri).await;
		assert_eq!(response.status(), StatusCode::OK, "{uri}");
		let body = response.into_body();
		hash.update(&(body.len() as u64).to_be_bytes());
		hash.update(&body);
		body
	}

	let (origin, driver) = moq_net::origin::Producer::new(Default::default());
	kio::clock::sim::spawn(moq_net::clock::run(driver));
	let identity = "01920000-0000-7000-8000-000000000000".parse().unwrap();
	let options = moq_net::origin::RouteOptions::default().with_identity(identity, 0);
	let mut publisher = Publisher::with_video(&origin, "live", options, avc::avc1());
	let track = |name| publisher.route.broadcast().create_track(name, timed()).unwrap();
	let mut vp8 = publisher
		.catalog
		.video(track("video1"), Wire::legacy(Kind::Video), video_config())
		.unwrap();
	let mut aac = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 32_000, 2);
	aac.description = Some(bytes::Bytes::from_static(&[0x12, 0x90]));
	let mut audio = publisher
		.catalog
		.audio(track("audio"), Wire::legacy(Kind::Audio), aac)
		.unwrap();

	// Sixteen complete four-second segments, enough for a delta playlist to skip some.
	for second in 0..=64 {
		publisher.media.as_mut().unwrap().write(avc_frame(second)).unwrap();
		vp8.write(frame(second, 1)).unwrap();
	}
	// AAC-LC frames of 1024 samples at 32 kHz span 32 ms.
	for ms in (0..=64_000).step_by(32) {
		let sample = Frame::new(
			moq_net::Timestamp::from_millis(ms).unwrap(),
			vec![0x21, 0x10, 0x04, 0x60],
		);
		audio.write(sample.with_keyframe(ms % 4000 == 0)).unwrap();
	}

	let serve = |config| {
		let server = moq_hls::Server::new(origin.consume(), config);
		kio::clock::sim::spawn(server.take_driver().unwrap().run());
		server.router()
	};
	let app = serve(Default::default());
	let mut hash = rind::digest::Context::new(&rind::digest::SHA256);
	let master = packaged(&mut hash, &app, "/live/master.m3u8").await;
	let master = m3u8_rs::parse_master_playlist_res(&master).unwrap();
	assert_eq!((master.variants.len(), master.alternatives.len()), (2, 1));
	let video = master.variants.iter().map(|v| &v.uri);
	let audio = master.alternatives.iter().map(|a| a.uri.as_ref().unwrap());
	for uri in video.chain(audio) {
		let media = format!("/live/{uri}");
		let playlist = packaged(&mut hash, &app, &media).await;
		let parsed = m3u8_rs::parse_media_playlist_res(&playlist).unwrap();
		let segment = &parsed.segments[0];
		for child in [&segment.map.as_ref().unwrap().uri, &segment.uri] {
			packaged(&mut hash, &app, &media.replace("media.m3u8", child)).await;
		}
	}

	let mut export = moq_hls::export::Config::default();
	export.window = Duration::from_secs(64);
	let ll = serve(low_latency(export));
	let media = media_uri(&ll, "live").await;
	let delta = packaged(&mut hash, &ll, &format!("{media}?_HLS_skip=YES")).await;
	let delta = std::str::from_utf8(&delta).unwrap();
	assert!(
		delta.contains("#EXT-X-SKIP:") && delta.contains("#EXT-X-PART:"),
		"{delta}"
	);
	let digest: String = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
	assert_eq!(
		(moq_hls::PACKAGING_VERSION, digest.as_str()),
		("1", "dc8f29beaa286f8670a5e488149ab716757bea07c1367bca863822ddf06834a1"),
		"if the packaging change is intentional, bump PACKAGING_VERSION and update this golden digest"
	);
}

/// An embedder parses the path, rewrites the broadcast into its own scope, and answers through
/// `respond` with the query propagated to every child URL.
#[tokio::test(start_paused = true)]
async fn respond_serves_a_route_rewritten_into_scope() {
	let pair = Pair::connect().await;
	let mut publisher = Publisher::new(&pair.publisher, "live", Default::default());
	publisher.write(0, 5, 1);

	let server = pair.server();
	let media = media_uri(&server.router(), "live").await;
	let mut route = Route::parse(&format!("/tenant{media}")).expect("media route");
	route.broadcast = moq_net::Path::new(route.broadcast.as_str().strip_prefix("tenant/").expect("scoped")).unwrap();

	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	let body = loop {
		let response = server
			.respond(&route, moq_hls::server::Request::new(Some("jwt=abc")))
			.await;
		if response.status() == StatusCode::OK {
			let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
			let body = String::from_utf8(body.to_vec()).unwrap();
			if body.contains(".0.m4s") {
				break body;
			}
		}
		assert!(kio::clock::now() < deadline, "media playlist never listed a segment");
		kio::clock::sleep(std::time::Duration::from_millis(50)).await;
	};
	assert!(body.contains(".mp4?jwt=abc\""), "{body}");
	assert!(body.contains(".0.m4s?jwt=abc"), "{body}");
}

/// A recorder's cursor gets the media of a publisher whose moq-lite has no FETCH: the cursor's
/// own subscription carries every group to the subscriber's cache.
///
/// moq-lite-01 to 04 can't say the starts between two groups were skipped, so the reader waits
/// out its feed budget at each gap before it records past one.
#[tokio::test(start_paused = true)]
async fn a_cursor_records_a_publisher_without_fetch() {
	const HOLELESS: std::time::Duration = std::time::Duration::from_secs(45);
	for (version, wait) in [
		("moq-lite-01", HOLELESS),
		("moq-lite-02", HOLELESS),
		("moq-lite-03", HOLELESS),
		("moq-lite-04", HOLELESS),
	] {
		let pair = Pair::new(version.parse().unwrap(), Default::default()).await;
		let mut publisher = Publisher::new(&pair.publisher, "live", Default::default());

		let origin = pair.subscriber.consume();
		let remote = kio::clock::timeout(TIMEOUT, origin.follow("live", None).unwrap().available())
			.await
			.expect("request timed out")
			.expect("remote broadcast")
			.unwrap();
		let (broadcaster, driver) = Broadcaster::new(moq_mux::Source::new(origin, remote), Default::default());
		tokio::spawn(driver.run());
		// Recorded as soon as the catalog lists it with its records, as a recorder does.
		let mut renditions = broadcaster.renditions();
		let rendition = match kio::clock::timeout(TIMEOUT, renditions.next()).await {
			Ok(Ok(Some(renditions::Event::Added(rendition)))) => rendition,
			_ => panic!("{version}: the catalog never listed the rendition"),
		};
		let mut cursor = rendition.segments();
		let mut next = std::pin::pin!(cursor.next());
		// Waiting for its first segment, the cursor subscribes before any media exists.
		let mut demand = publisher.media.as_ref().expect("open").demand();
		let wanted = async {
			while !demand.wanted_changed().await? {}
			moq_net::Result::Ok(())
		};
		kio::clock::timeout(TIMEOUT, async {
			tokio::select! {
				_ = next.as_mut() => panic!("{version}: a segment before any media"),
				wanted = wanted => wanted.expect("track open"),
			}
		})
		.await
		.unwrap_or_else(|_| panic!("{version}: the cursor never subscribed"));

		publisher.write(0, 5, 1);
		let segment = kio::clock::timeout(wait, next)
			.await
			.unwrap_or_else(|_| panic!("{version}: no segment recorded"))
			.unwrap_or_else(|err| panic!("{version}: {err}"))
			.expect("a segment");
		assert_eq!(segment.segment, 0, "{version}");
		assert!(!segment.media.expect("media, not a gap").is_empty(), "{version}");
	}
}

/// How a publisher ends its broadcast.
enum End {
	/// Its route goes with the catalog still listing the rendition, as on a disconnect.
	Route,
	/// Its track writers go before its route, emptying the catalog on the way out.
	TracksFirst,
}

#[tokio::test(start_paused = true)]
async fn a_disconnected_publisher_serves_its_tail_until_idle() {
	serves_its_tail_until_idle(End::Route).await;
}

#[tokio::test(start_paused = true)]
async fn a_publisher_dropping_its_tracks_first_serves_its_tail_until_idle() {
	serves_its_tail_until_idle(End::TracksFirst).await;
}

// A payload subscription would warm every segment before the first GET.
fn avc_frame(second: u64) -> moq_mux::container::Frame {
	let key = second.is_multiple_of(2);
	let nal = if key { 0x65 } else { 0x41 };
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_secs(second).unwrap(),
		vec![0, 0, 0, 2, nal, 0x88],
	)
	.with_keyframe(key)
}

/// A live playlist is classic HLS by default: it reads no media, lists no Low-Latency tag, and
/// ignores a player's reload directives, however malformed. Opting in brings all of them back.
#[tokio::test(start_paused = true)]
async fn a_live_playlist_is_classic_unless_low_latency() {
	const TAGS: [&str; 6] = [
		"#EXT-X-PART:",
		"#EXT-X-PART-INF:",
		"#EXT-X-PRELOAD-HINT:",
		"#EXT-X-SERVER-CONTROL:",
		"#EXT-X-RENDITION-REPORT:",
		"#EXT-X-SKIP:",
	];
	for opted in [false, true] {
		let pair = Pair::connect().await;
		// Listed from metadata alone, unlike an inline codec, whose every group is read for its init.
		let mut publisher = Publisher::with_video(&pair.publisher, "live", Default::default(), avc::avc1());
		let track = publisher.route.broadcast().create_track("video1", timed()).unwrap();
		let mut sibling = publisher
			.catalog
			.reserve()
			.video(
				track,
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				avc::avc1(),
			)
			.unwrap();
		// Enough whole segments that a delta update would skip some.
		for second in 0..67 {
			publisher.media.as_mut().unwrap().write(avc_frame(second)).unwrap();
			sibling.write(avc_frame(second)).unwrap();
		}
		let mut export = moq_hls::export::Config::default();
		export.window = Duration::from_secs(64);
		let mut config = moq_hls::server::Config::from(export);
		config.low_latency = opted;
		let app = moq_hls::Server::new(pair.subscriber.consume(), config).router();
		let media = media_uri(&app, "live").await;
		// The manifest lists the grid without reading a segment.
		listed(&app, "/live/manifest.mpd", "<S t=\"60000\"").await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		let before = pair.served();

		let plain = get(&app, &format!("{media}?jwt=viewer")).await;
		// Index the sibling too, so a report has a part to name.
		get(&app, &media.replace(TRACK, "video1")).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		let after = pair.served();
		assert_eq!(plain.status(), StatusCode::OK);
		let read = after.subscriptions_started + after.fetches - before.subscriptions_started - before.fetches;
		assert_eq!(
			read > 0,
			opted,
			"low latency {opted}: the playlists read media {read} times"
		);

		let skip = get(&app, &format!("{media}?jwt=viewer&_HLS_skip=YES")).await;
		let skip = String::from_utf8(skip.into_body().to_vec()).unwrap();
		let plain = String::from_utf8(plain.into_body().to_vec()).unwrap();
		if opted {
			for tag in TAGS {
				assert!(skip.contains(tag), "{tag} is missing: {skip}");
			}
			continue;
		}
		assert!(plain.contains("#EXT-X-VERSION:6\n"), "{plain}");
		assert_eq!(numbers(&plain.replace("?jwt=viewer", "")), (0..16).collect::<Vec<_>>());
		for tag in TAGS {
			assert!(!plain.contains(tag), "{tag} is listed: {plain}");
		}
		assert_eq!(skip, plain);
		for directives in ["_HLS_msn=16&_HLS_part=0", "_HLS_msn=99", "_HLS_part=bad"] {
			let start = kio::clock::now();
			let reload = get(&app, &format!("{media}?jwt=viewer&{directives}")).await;
			assert_eq!(start.elapsed(), Duration::ZERO, "{directives} was held");
			assert_eq!(reload.status(), StatusCode::OK, "{directives}");
			assert_eq!(reload.body(), plain.as_bytes(), "{directives}");
		}
	}
}

/// The LL-HLS index warms the last three target durations (24 s). Keep one
/// older segment cold and explicitly request one the index also reads.
struct Tail {
	cached: String,
	bytes: bytes::Bytes,
	cold: String,
}

impl Tail {
	fn router(pair: &Pair) -> axum::Router {
		let mut config = moq_hls::export::Config::default();
		config.window = Duration::from_secs(28);
		moq_hls::Server::new(pair.subscriber.consume(), low_latency(config)).router()
	}

	async fn load(app: &axum::Router, media: &str) -> Self {
		// Wait for the grid through the metadata-only manifest. An early HTTP
		// media playlist would start cutting before segment zero left the horizon.
		let (path, _) = media.split_once("/@").unwrap();
		listed(app, &format!("{path}/manifest.mpd"), "<S t=\"24000\"").await;
		let playlist = String::from_utf8(get(app, media).await.into_body().to_vec()).unwrap();
		assert!(playlist.contains(".6.m4s"), "{playlist}");
		let cached = media.replace("media.m3u8", &segment(&playlist, 1));
		let cold = media.replace("media.m3u8", &segment(&playlist, 0));
		let response = get(app, &cached).await;
		assert_eq!(response.status(), StatusCode::OK);
		assert!(!response.body().is_empty());
		Self {
			cached,
			bytes: response.into_body(),
			cold,
		}
	}

	async fn assert_cached_only(&self, app: &axum::Router) {
		let response = get(app, &self.cached).await;
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(response.body(), &self.bytes);
		assert_missing(&get(app, &self.cold).await);
	}
}

/// An ended broadcast serves cached media until the path goes idle.
async fn serves_its_tail_until_idle(end: End) {
	let pair = Pair::connect().await;
	let mut publisher = Publisher::with_video(&pair.publisher, "live", Default::default(), avc::avc1());
	let video = publisher.media.as_mut().unwrap();
	for second in 0..29 {
		video.write(avc_frame(second)).unwrap();
	}

	let app = Tail::router(&pair);
	let media = media_uri(&app, "live").await;
	let tail = Tail::load(&app, &media).await;

	let remote = kio::clock::timeout(TIMEOUT, pair.subscriber.consume().request("live", None))
		.await
		.expect("remote resolve timed out")
		.expect("remote broadcast");
	// A cached segment asked for once the catalog emptied waits for the ended tail to serve it.
	let mut waiting = None;
	if let End::TracksFirst = end {
		drop(publisher.media.take());
		// The emptied catalog reaches the export before the route ends.
		let deadline = kio::clock::now().saturating_add(TIMEOUT);
		while get(&app, "/live/master.m3u8").await.status() == StatusCode::OK {
			assert!(
				kio::clock::now() < deadline,
				"the emptied catalog never reached the export"
			);
			kio::clock::sleep(std::time::Duration::from_millis(50)).await;
		}
		let (app, cached) = (app.clone(), tail.cached.clone());
		let request = tokio::spawn(async move { get(&app, &cached).await });
		kio::clock::sleep(std::time::Duration::from_millis(100)).await;
		assert!(!request.is_finished(), "the emptied rendition waits for the tail");
		waiting = Some(request);
	}
	drop(publisher);
	kio::clock::timeout(TIMEOUT, remote.closed())
		.await
		.expect("publisher close timed out");
	if let Some(request) = waiting {
		let response = request.await.unwrap();
		assert_eq!(response.status(), StatusCode::OK, "the tail serves it");
		assert_eq!(response.body(), &tail.bytes);
	}

	tail.assert_cached_only(&app).await;
	let master = listed(&app, "/live/master.m3u8", TRACK).await;
	assert_eq!(
		media_uri(&app, "live").await,
		media,
		"the tail lists another identity: {master}"
	);

	kio::clock::sleep(std::time::Duration::from_secs(60)).await;
	assert_missing(&get(&app, &tail.cached).await);
}

/// The server watches its whole scope, so a lookup rides one request to the peer rather than
/// opening its own for every path an HTTP client names.
#[tokio::test(start_paused = true)]
async fn lookups_ride_the_servers_scope_watch() {
	let pair = Pair::connect().await;
	let _other = pair
		.publisher
		.route("room/other", moq_net::origin::RouteOptions::default())
		.expect("other");

	let server = pair.server();
	let missing = kio::clock::timeout(TIMEOUT, server.broadcaster("room/missing"))
		.await
		.expect("lookup timed out");
	assert!(missing.is_none());

	// Nothing watches `room/other` on its own, yet the synced lookup already discovered it.
	pair.subscriber
		.consume()
		.request("room/other", None)
		.await
		.expect("discovered through the scope watch");
}

/// A client asks its peer only about watched paths, so a sibling no listing covers is asked about
/// before it is requested, on every lite version, including those whose announce stream marks no
/// initial set.
#[tokio::test(start_paused = true)]
async fn a_sibling_resolves_through_a_client_session() {
	for version in [
		"moq-lite-01",
		"moq-lite-02",
		"moq-lite-03",
		"moq-lite-04",
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
	] {
		let pair = Pair::new(version.parse().unwrap(), Default::default()).await;
		let _catalog = pair
			.publisher
			.route("room/live", moq_net::origin::RouteOptions::default())
			.expect("catalog");
		let _media = pair
			.publisher
			.route("room/source", moq_net::origin::RouteOptions::default())
			.expect("media");

		let origin = pair.subscriber.consume();
		let broadcast = kio::clock::timeout(TIMEOUT, origin.follow("room/live", None).unwrap().available())
			.await
			.expect("catalog resolve timed out")
			.expect("catalog broadcast")
			.unwrap();
		let source = moq_mux::Source::new(origin, broadcast);
		let sibling = kio::clock::timeout(
			TIMEOUT,
			source.resolve(Some(&moq_net::path::Relative::new("./source").unwrap())),
		)
		.await
		.expect("sibling resolve timed out")
		.unwrap_or_else(|err| panic!("{version}: sibling broadcast: {err}"));
		assert!(!sibling.is_closed(), "{version}");
	}
}

/// A sibling's media the rendition already read stays servable after its publisher disconnects,
/// and its playlist ends there rather than failing.
#[tokio::test(start_paused = true)]
async fn a_disconnected_sibling_publisher_ends_the_playlist() {
	let pair = Pair::connect().await;
	let catalog_broadcast = pair
		.publisher
		.route("room/live", moq_net::origin::RouteOptions::default())
		.expect("catalog");
	let media_broadcast = pair
		.publisher
		.route("room/source", moq_net::origin::RouteOptions::default())
		.expect("media");

	let catalog =
		moq_mux::catalog::Producer::new(&mut catalog_broadcast.broadcast().clone(), catalog_config()).unwrap();
	let reserved = catalog.reserve();
	let mut config = avc::avc1();
	config.broadcast = Some(moq_net::path::Relative::new("./source").unwrap());
	let track = media_broadcast.broadcast().create_track(TRACK, timed()).unwrap();
	let mut media = reserved
		.video(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
			config,
		)
		.unwrap();
	drop(reserved);
	for second in 0..29 {
		media.write(avc_frame(second)).unwrap();
	}

	let app = Tail::router(&pair);
	let uri = media_uri(&app, "room/live").await;
	let tail = Tail::load(&app, &uri).await;

	// Waited on rather than requested once: a client only asks about what it watches.
	let remote_media = kio::clock::timeout(
		TIMEOUT,
		pair.subscriber
			.consume()
			.follow("room/source", None)
			.unwrap()
			.available(),
	)
	.await
	.expect("sibling resolve timed out")
	.expect("sibling broadcast")
	.unwrap();
	// Only the sibling goes: the catalog keeps listing the rendition, so the request reaches the
	// media fetch rather than missing the rendition.
	media_broadcast.broadcast().close();
	kio::clock::timeout(TIMEOUT, remote_media.closed())
		.await
		.expect("sibling close timed out");

	let playlist = listed(&app, &uri, "#EXT-X-ENDLIST").await;
	assert_eq!(uri.replace("media.m3u8", &segment(&playlist, 1)), tail.cached);
	assert_eq!(uri.replace("media.m3u8", &segment(&playlist, 0)), tail.cold);
	tail.assert_cached_only(&app).await;
	// Every segment whose parts are listed was read to cut them, so it is held too.
	for number in 1..7 {
		let read = get(&app, &uri.replace("media.m3u8", &segment(&playlist, number))).await;
		assert_eq!(read.status(), StatusCode::OK, "segment {number}");
	}
	drop((catalog, catalog_broadcast, media));
}

/// A fallback interval serves a catalog that declares no join interval yet over HTTP, and keeps
/// that grid once the publisher declares the interval it measured, so no listed segment is
/// renumbered.
#[tokio::test(start_paused = true)]
async fn a_fallback_grid_outlives_a_later_declared_interval() {
	let pair = Pair::connect().await;
	let mut publisher = Publisher::measured(&pair.publisher, "live");
	let mut config = moq_hls::export::Config::default();
	config.fallback_interval = Some(Duration::from_secs(4));
	let server = moq_hls::Server::new(pair.subscriber.consume(), config.into());
	let app = server.router();

	// Listed before any media measures an interval: on the fallback grid.
	let listed = rendition(&server, "live").await;
	assert_eq!(listed.target_duration(), 8, "4s segments");

	// Two-second GOPs: the catalog declares a 2s interval once the first one closes.
	publisher.write(0, 13, 1);
	assert_eq!(publisher.catalog.snapshot().sync.interval, Some(Duration::from_secs(2)));
	let media = media_uri(&app, "live").await;
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	let playlist = loop {
		let playlist = get(&app, &media).await;
		let body = String::from_utf8(playlist.body().to_vec()).unwrap();
		if body.contains(".2.m4s\n") {
			break body;
		}
		assert!(kio::clock::now() < deadline, "segment 2 was never listed: {body}");
		kio::clock::sleep(Duration::from_millis(50)).await;
	};
	assert!(playlist.contains("#EXT-X-TARGETDURATION:8\n"), "{playlist}");
	for n in 0..3 {
		assert_eq!(
			get(&app, &media.replace("media.m3u8", &segment(&playlist, n)))
				.await
				.status(),
			StatusCode::OK
		);
	}
	let current = server.broadcaster("live").await.expect("announced");
	let kept = current.rendition(moq_hls::export::Kind::Video, TRACK).expect("listed");
	assert!(
		std::sync::Arc::ptr_eq(&listed, &kept),
		"the rendition was rebuilt on another grid"
	);
}

/// 2 s GOPs on a millisecond track key their groups 0, 2000, 4000, and moq-lite-05 and 06 name the
/// keys between as they would a lost group. An export lists every whole segment all the same,
/// whether its cursor opens before the media or after it.
#[tokio::test(start_paused = true)]
async fn sparse_group_keys_list_every_segment() {
	for (version, late, first) in [
		("moq-lite-05", false, 0),
		("moq-lite-06", false, 0),
		("moq-lite-07", false, 0),
		// A moq-lite-05 join starts at the live edge, the group at 12 s.
		("moq-lite-05", true, 3),
		("moq-lite-06", true, 0),
		("moq-lite-07", true, 0),
	] {
		let context = format!("{version}, late {late}");
		let pair = Pair::new(version.parse().unwrap(), Default::default()).await;
		let mut publisher = Publisher::new(&pair.publisher, "live", Default::default());
		let written = if late { 13 } else { 0 };
		publisher.write(0, written, 1);
		let server = pair.server();
		let mut cursor = rendition(&server, "live").await.segments();
		let mut demand = publisher.media.as_ref().expect("open").demand();
		let publish = async {
			while !demand.wanted_changed().await.expect("track open") {}
			// Segments are cut on a 4 s grid, so the frame at 24 s completes segment 5.
			for second in written..25 {
				publisher.write(second, second + 1, 1);
				kio::clock::sleep(Duration::from_secs(1)).await;
			}
		};
		let read = async {
			for number in first..6 {
				let segment = kio::clock::timeout(2 * TIMEOUT, cursor.next())
					.await
					.unwrap_or_else(|_| panic!("{context}: segment {number} was never listed"))
					.unwrap_or_else(|err| panic!("{context}: segment {number}: {err}"))
					.expect("a segment");
				assert_eq!(segment.segment, number, "{context}");
				assert!(segment.media.is_some(), "{context}: segment {number} is a gap");
			}
		};
		tokio::join!(publish, read);
	}
}
