//! Segments served part by part: streamed while open, by byte range, and cut short.

use super::*;

type Media = moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>;

/// A request for `uri`, with a `Range` header when given.
async fn get(app: &axum::Router, uri: &str, range: Option<&str>) -> axum::http::Response<axum::body::Body> {
	use tower::ServiceExt;
	let mut request = axum::extract::Request::builder().uri(uri);
	if let Some(range) = range {
		request = request.header(header::RANGE, range);
	}
	app.clone()
		.oneshot(request.body(axum::body::Body::empty()).unwrap())
		.await
		.unwrap()
}

/// The body's next chunk, `None` once it ended cleanly, or the error that aborted it.
async fn chunk(body: &mut axum::body::Body) -> Option<Result<Bytes, axum::Error>> {
	use http_body::Body as _;
	loop {
		let frame = std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await?;
		match frame {
			Ok(frame) => match frame.into_data() {
				Ok(data) => return Some(Ok(data)),
				Err(_) => continue,
			},
			Err(err) => return Some(Err(err)),
		}
	}
}

fn header_of(response: &axum::http::Response<axum::body::Body>, name: header::HeaderName) -> Option<&str> {
	response.headers().get(name).map(|value| value.to_str().unwrap())
}

/// Five frames a second from `from` ms through `to` ms, a keyframe opening each group.
fn frames(media: &mut Media, from: u64, to: u64) {
	for ms in (from..=to).step_by(200) {
		media.write(vp8_frame(ms * 1_000, ms % 2_000 == 0)).unwrap();
	}
}

/// A keyframe at `ms` declaring a 640x480 picture in band.
fn sized(ms: u64) -> moq_mux::container::Frame {
	let mut keyframe = vp8_frame(ms * 1_000, true);
	let mut payload = keyframe.payload.to_vec();
	payload[6..8].copy_from_slice(&640u16.to_le_bytes());
	payload[8..10].copy_from_slice(&480u16.to_le_bytes());
	keyframe.payload = payload.into();
	keyframe
}

struct Live {
	_origin: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	media: Media,
	server: Server,
	app: axum::Router,
	tag: String,
}

impl Live {
	/// Segment 0 listed, and segment 1 open with its first part cut.
	async fn new() -> Self {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let (catalog, _, _track, mut media) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		frames(&mut media, 0, 2_800);
		let server = Server::spawned(origin.consume(), low_latency());
		let app = server.router();
		wait_listed(&app, &format!("/live/@{AT}/video/video0/media.m3u8"), ".0.m4s").await;
		let tag = server
			.broadcaster("live")
			.await
			.unwrap()
			.rendition(Kind::Video, "video0")
			.unwrap()
			.tag()
			.to_string();
		Self {
			_origin: origin,
			_broadcast: broadcast,
			catalog,
			media,
			server,
			app,
			tag,
		}
	}

	fn segment(&self, segment: u64) -> String {
		self.segment_at(&self.tag, segment)
	}

	fn segment_at(&self, tag: &str, segment: u64) -> String {
		format!("/live/@{AT}/video/video0/seg/{tag}.{segment}.m4s")
	}

	async fn rendition(&self) -> Arc<Rendition> {
		let broadcaster = self.server.broadcaster("live").await.unwrap();
		broadcaster.rendition(Kind::Video, "video0").unwrap()
	}

	/// The parts of segment `segment` as the export cuts them, once it is listed.
	async fn parts(&self, segment: u64) -> Vec<Bytes> {
		let rendition = self.rendition().await;
		let id = segments::Id::parse(&format!("{}.{segment}", self.tag)).unwrap();
		let mut parts = rendition.parts(&id).unwrap().expect("served");
		let mut cut = Vec::new();
		while let Some(part) = parts.next().await.unwrap() {
			cut.push(part.bytes);
		}
		cut
	}
}

// A takeover stops cutting the replaced run's segments, so it wakes a reload held for the last one.
// Nothing here awaits after the window ends, so its last segment stays uncut.
#[tokio::test(start_paused = true)]
async fn a_takeover_wakes_a_held_final_reload() {
	struct Woken(std::sync::atomic::AtomicBool);
	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::Relaxed);
		}
	}

	let live = Live::new().await;
	let rendition = live.rendition().await;
	let _demand = rendition.request(true);
	kio::clock::sleep(Duration::from_millis(100)).await;
	// As a track that ends cleanly leaves its window.
	rendition.end();
	rendition.close();
	let woken = Arc::new(Woken(Default::default()));
	let waker = woken.clone().into();
	let mut context = Context::from_waker(&waker);
	let mut held = std::pin::pin!(rendition.last_cut());
	assert!(held.as_mut().poll(&mut context).is_pending(), "held for the last cut");
	rendition.cut();
	assert!(woken.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(held.as_mut().poll(&mut context).is_ready());
}

// The last segment's bytes may never arrive. The final playlist then answers without its parts,
// rather than failing the reload that was held as the track ended or holding a later one.
#[tokio::test(start_paused = true)]
async fn a_stalled_last_cut_still_answers_the_final_playlist() {
	let live = Live::new().await;
	let media = format!("/live/@{AT}/video/video0/media.m3u8");
	let rendition = live.rendition().await;
	let _demand = rendition.request(true);
	let next = format!("{media}?_HLS_msn=1");
	let mut held = std::pin::pin!(oneshot(live.app.clone(), &next));
	assert!(futures_util::poll!(held.as_mut()).is_pending());
	// End it just before the reload's own deadline, which must not turn the answer into a 503.
	let target = Duration::from_secs(rendition.target_duration());
	kio::clock::sleep(target * 3 - Duration::from_millis(100)).await;
	assert!(futures_util::poll!(held.as_mut()).is_pending());
	rendition.stall_cuts();
	rendition.end();
	rendition.close();
	let start = kio::clock::now();
	let held = held.await;
	assert!(start.elapsed() <= Duration::from_millis(100), "{:?}", start.elapsed());
	let start = kio::clock::now();
	let later = oneshot(live.app.clone(), &media).await;
	assert_eq!(start.elapsed(), target);
	for response in [held, later] {
		assert_eq!(response.status(), StatusCode::OK);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert!(body.ends_with(b"#EXT-X-ENDLIST\n"));
	}
}

// Labeling a run after its track ended keeps the listed rows, and their parts with them, so its
// reloads still answer at once.
#[tokio::test(start_paused = true)]
async fn a_generation_after_the_end_keeps_the_final_parts() {
	let live = Live::new().await;
	let broadcaster = live.server.broadcaster("live").await.unwrap();
	broadcaster.set_generation(Some("run-1")).unwrap();
	let mut media = live.media;
	frames(&mut media, 3_000, 5_800);
	let rendition = broadcaster.rendition(Kind::Video, "video0").unwrap();
	let _demand = rendition.request(true);
	let _finished = media.finish().unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	let parts = || {
		assert!(rendition.poll_last_cut(&kio::Waiter::noop()).is_ready());
		let low_latency = rendition
			.known_playlist_target()
			.map(|hold_back| LowLatency { hold_back, skip: false });
		let (body, _) = rendition.render_playlist(None, low_latency).unwrap().unwrap();
		assert!(body.ends_with("#EXT-X-ENDLIST\n"), "{body}");
		body.lines().filter(|line| line.starts_with("#EXT-X-PART:")).count()
	};
	let before = parts();
	assert!(before > 0);
	broadcaster.set_generation(Some("run-2")).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert_eq!(parts(), before);
}

// A segment still open streams each part as it is cut, and its stream is the segment once listed.
#[tokio::test(start_paused = true)]
async fn an_open_segment_streams_part_by_part() {
	let mut live = Live::new().await;
	let response = get(&live.app, &live.segment(1), None).await;
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(
		header_of(&response, header::CONTENT_LENGTH),
		None,
		"its length is unknown"
	);
	assert_eq!(header_of(&response, header::CONTENT_TYPE), Some(MP4));
	let mut body = response.into_body();
	let first = chunk(&mut body).await.unwrap().unwrap();
	let mut streamed = vec![first];
	{
		let mut next = std::pin::pin!(chunk(&mut body));
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert!(
			futures_util::poll!(next.as_mut()).is_pending(),
			"the next part isn't cut yet"
		);
		frames(&mut live.media, 3_000, 4_200);
		streamed.push(next.await.unwrap().unwrap());
	}
	while let Some(chunk) = chunk(&mut body).await {
		streamed.push(chunk.unwrap());
	}
	assert_eq!(streamed, live.parts(1).await, "one chunk a part");
	let whole = get(&live.app, &live.segment(1), None).await;
	assert_eq!(header_of(&whole, header::ACCEPT_RANGES), Some("bytes"));
	let whole = axum::body::to_bytes(whole.into_body(), usize::MAX).await.unwrap();
	assert_eq!(whole, streamed.concat(), "listed, the segment is the stream");
}

// A range waits for the parts holding its bytes. An open-ended one on an open segment answers
// the part holding its start, its length still unknown. AVPlayer asks a preload hint's
// open-ended range with the RFC-recommended end of 2^53 - 1, which has the same behavior.
#[tokio::test(start_paused = true)]
async fn a_range_waits_for_its_parts() {
	let mut live = Live::new().await;
	let rendition = live.rendition().await;
	let id = segments::Id::parse(&format!("{}.1", live.tag)).unwrap();
	let first = rendition
		.parts(&id)
		.unwrap()
		.unwrap()
		.next()
		.await
		.unwrap()
		.unwrap()
		.bytes;
	let len = first.len() as u64;

	// The first part is cut, the second not yet.
	let response = get(&live.app, &live.segment(1), Some(&format!("bytes=1-{}", len - 1))).await;
	assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
	assert_eq!(
		header_of(&response, header::CONTENT_RANGE),
		Some(format!("bytes 1-{}/*", len - 1).as_str())
	);
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	assert_eq!(body, first.slice(1..));

	let request = |range: String| {
		let app = live.app.clone();
		let uri = live.segment(1);
		tokio::spawn(async move { get(&app, &uri, Some(&range)).await })
	};
	let hinted = request(format!("bytes={len}-"));
	let closed = request(format!("bytes={}-{}", len - 5, len + 9));
	let avplayer = [0; 2].map(|_| request(format!("bytes={len}-9007199254740991")));
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(
		!hinted.is_finished() && !closed.is_finished() && avplayer.iter().all(|request| !request.is_finished()),
		"the second part isn't cut yet"
	);

	// The frame at 3.2 s cuts the second part, the segment still growing.
	frames(&mut live.media, 3_000, 3_200);
	let response = hinted.await.unwrap();
	assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
	let content_range = header_of(&response, header::CONTENT_RANGE).unwrap().to_string();
	let second = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	let end = len + second.len() as u64 - 1;
	assert_eq!(content_range, format!("bytes {len}-{end}/*"), "the hinted part alone");
	let response = closed.await.unwrap();
	assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
	assert_eq!(
		header_of(&response, header::CONTENT_RANGE),
		Some(format!("bytes {}-{}/*", len - 5, len + 9).as_str()),
		"across both parts"
	);
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	assert_eq!(body, [&first[first.len() - 5..], &second[..10]].concat());

	for request in avplayer {
		let response = request.await.unwrap();
		assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
		assert_eq!(
			header_of(&response, header::CONTENT_RANGE),
			Some(format!("bytes {len}-{}/*", len + second.len() as u64 - 1).as_str()),
			"the recommended open range answers the hinted part"
		);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(body, second);
	}

	frames(&mut live.media, 3_400, 4_200);
	let parts = live.parts(1).await;
	let whole = parts.concat();
	let total = whole.len() as u64;

	// Listed, every range knows the length.
	for (range, first, last) in [
		("bytes=0-9", 0, 9),
		(&format!("bytes=10-{}", total + 100) as &str, 10, total - 1),
		(&format!("bytes={}-", total - 3), total - 3, total - 1),
		("bytes=-4", total - 4, total - 1),
	] {
		let response = get(&live.app, &live.segment(1), Some(range)).await;
		assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{range}");
		assert_eq!(
			header_of(&response, header::CONTENT_RANGE),
			Some(format!("bytes {first}-{last}/{total}").as_str()),
			"{range}"
		);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		assert_eq!(body, whole[first as usize..=last as usize], "{range}");
	}
	for range in [
		format!("bytes={total}-"),
		format!("bytes={total}-{}", total + 5),
		"bytes=-0".to_string(),
	] {
		let response = get(&live.app, &live.segment(1), Some(&range)).await;
		assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
		assert_eq!(
			header_of(&response, header::CONTENT_RANGE),
			Some(format!("bytes */{total}").as_str())
		);
	}
	// Several ranges are ignored: the whole segment answers, in one field or several.
	let response = get(&live.app, &live.segment(1), Some("bytes=0-1,4-5")).await;
	assert_eq!(response.status(), StatusCode::OK);
	let response = {
		use tower::ServiceExt;
		let request = axum::extract::Request::builder()
			.uri(live.segment(1))
			.header(header::RANGE, "bytes=0-1")
			.header(header::RANGE, "bytes=4-5")
			.body(axum::body::Body::empty())
			.unwrap();
		live.app.clone().oneshot(request).await.unwrap()
	};
	assert_eq!(response.status(), StatusCode::OK, "two Range fields");
	assert_eq!(
		axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
		whole
	);
}

// A URL naming segments cut by another build's rules never names one here, so it answers at
// once; one under this build's rules may name a segment the index has yet to reach.
#[tokio::test(start_paused = true)]
async fn another_rules_segment_url_answers_at_once() {
	let live = Live::new().await;
	let hash = live.tag.split_once('-').unwrap().1;
	let rules = crate::export::RULES;
	for tag in [
		hash.to_string(),
		format!("r{}-{hash}", rules - 1),
		format!("r{}-{hash}", rules + 1),
	] {
		let start = kio::clock::now();
		let response = get(&live.app, &live.segment_at(&tag, 0), None).await;
		assert_eq!(response.status(), StatusCode::NOT_FOUND, "{tag}");
		assert_eq!(start.elapsed(), Duration::ZERO, "{tag} waited");
	}
	let start = kio::clock::now();
	let response = get(&live.app, &live.segment_at(&format!("r{rules}-00000000"), 0), None).await;
	assert_eq!(response.status(), StatusCode::NOT_FOUND);
	assert!(
		start.elapsed() >= READY_TIMEOUT,
		"an unknown tag of these rules waits for the index"
	);
}

// A publisher taking the broadcast over cuts the segment streaming short: the body fails rather
// than ending, so no cache stores the part streamed as the whole segment.
#[tokio::test(start_paused = true)]
async fn a_takeover_aborts_a_growing_segment() {
	let live = Live::new().await;
	let response = get(&live.app, &live.segment(1), None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let mut body = response.into_body();
	chunk(&mut body).await.unwrap().unwrap();
	live.server.broadcaster("live").await.unwrap().replaced();
	let end = kio::clock::timeout(TIMEOUT, chunk(&mut body)).await.unwrap();
	assert!(matches!(end, Some(Err(_))), "the body aborts");
}

// A resize the catalog follows cuts the open segment short under a URL of its own. The part
// already cut stays at the original URL, which never serves the segment whole, while the cut
// segment serves whole only at its own URL.
#[tokio::test(start_paused = true)]
async fn a_resize_keeps_the_parts_cut_at_the_original_url() {
	let mut live = Live::new().await;
	let rendition = live.rendition().await;
	let id = segments::Id::parse(&format!("{}.1", live.tag)).unwrap();
	let first = rendition
		.parts(&id)
		.unwrap()
		.unwrap()
		.next()
		.await
		.unwrap()
		.unwrap()
		.bytes;
	let response = get(&live.app, &live.segment(1), None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let mut body = response.into_body();
	assert_eq!(chunk(&mut body).await.unwrap().unwrap(), first);

	// The group at 3s declares 640x480 in band, then the catalog follows.
	live.media.write(sized(3_000)).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	live.catalog
		.mutate(
			|catalog| {
				let config = catalog.video.renditions.get_mut("video0").unwrap();
				config.coded_width = Some(640);
				config.coded_height = Some(480);
			},
			None,
		)
		.unwrap();
	// The retired identity lists its cut once the next segment starts.
	live.media.write(sized(4_000)).unwrap();
	live.media.write(vp8_frame(4_200_000, false)).unwrap();
	let end = kio::clock::timeout(TIMEOUT, chunk(&mut body)).await.unwrap();
	assert!(matches!(end, Some(Err(_))), "the growing body aborts");

	let cut = segments::cut(&live.tag, Some(2_000), Duration::from_secs(3)).to_string();
	let response = get(&live.app, &live.segment_at(&cut, 1), None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let whole = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	assert_eq!(
		whole.slice(..first.len()),
		first,
		"the cut starts with the part already cut"
	);
	let range = format!("bytes=0-{}", first.len() - 1);
	let response = get(&live.app, &live.segment(1), Some(&range)).await;
	assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
	assert_eq!(
		axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
		first,
		"the part already cut stays at its URL"
	);
	let response = get(&live.app, &live.segment(1), None).await;
	let mut body = response.into_body();
	assert_eq!(chunk(&mut body).await.unwrap().unwrap(), first);
	assert!(
		matches!(chunk(&mut body).await, Some(Err(_))),
		"never whole at the original URL"
	);
}

// A new run's generation ends a segment streaming under the old one: the body fails rather than
// carrying the new run's media, and the old URL answers 404 before any header.
#[tokio::test(start_paused = true)]
async fn a_new_generation_aborts_a_growing_segment() {
	let mut live = Live::new().await;
	let broadcaster = live.server.broadcaster("live").await.unwrap();
	broadcaster.set_generation(Some("run-1")).unwrap();
	let uri = format!("/live/@{AT}/video/video0/seg/run-1.{}.1.m4s", live.tag);
	let response = get(&live.app, &uri, None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let mut body = response.into_body();
	chunk(&mut body).await.unwrap().unwrap();
	broadcaster.set_generation(Some("run-2")).unwrap();
	frames(&mut live.media, 3_000, 4_200);
	let end = kio::clock::timeout(TIMEOUT, chunk(&mut body)).await.unwrap();
	assert!(matches!(end, Some(Err(_))), "the body aborts");
	let start = kio::clock::now();
	let response = get(&live.app, &uri, Some("bytes=0-9")).await;
	assert_eq!(response.status(), StatusCode::NOT_FOUND);
	assert_eq!(start.elapsed(), Duration::ZERO, "a stale URL never waits");
}

// A server that just started following a broadcast streams the first segment's first part once
// it is cut, before any segment is listed for a playlist, and refuses another rules' URL before
// looking anything up.
#[tokio::test(start_paused = true)]
async fn a_cold_server_serves_the_first_part_at_once() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("live", run()).expect("publish");
	let (_catalog, _, _track, mut media) = publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
	let server = Server::spawned(origin.consume(), Default::default());
	let app = server.router();
	let stale = format!(
		"/live/@{AT}/video/video0/seg/r{}-00000000.0.m4s",
		crate::export::RULES - 1
	);
	let start = kio::clock::now();
	assert_eq!(get(&app, &stale, None).await.status(), StatusCode::NOT_FOUND);
	assert_eq!(start.elapsed(), Duration::ZERO, "another rules' URL never waits");

	frames(&mut media, 0, 800);
	let broadcaster = server.broadcaster("live").await.unwrap();
	let rendition = kio::clock::timeout(TIMEOUT, async {
		loop {
			if let Some(rendition) = broadcaster.rendition(Kind::Video, "video0") {
				return rendition;
			}
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap();
	assert!(rendition.rows().is_empty(), "nothing is listed yet");
	let start = kio::clock::now();
	let uri = format!("/live/@{AT}/video/video0/seg/{}.0.m4s", rendition.tag());
	let response = get(&app, &uri, None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let first = chunk(&mut response.into_body()).await.unwrap().unwrap();
	assert!(!first.is_empty());
	assert!(
		start.elapsed() < READY_TIMEOUT,
		"waited {:?} for a part already cut",
		start.elapsed()
	);
}

// A request answered from parts already cut leaves the fetch another request waits on parked, so
// the streaming body still gets the next part once it is cut. Each runs in its own task, as each
// connection does, so no wake for one reaches the other.
#[tokio::test(start_paused = true)]
async fn a_cached_part_keeps_a_waiting_stream_parked() {
	let mut live = Live::new().await;
	let response = get(&live.app, &live.segment(1), None).await;
	assert_eq!(response.status(), StatusCode::OK);
	let mut body = response.into_body();
	chunk(&mut body).await.unwrap().unwrap();
	let next = tokio::spawn(async move { chunk(&mut body).await });
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(!next.is_finished(), "the next part isn't cut yet");
	let app = live.app.clone();
	let uri = live.segment(1);
	let ranged = tokio::spawn(async move { get(&app, &uri, Some("bytes=0-9")).await });
	assert_eq!(ranged.await.unwrap().status(), StatusCode::PARTIAL_CONTENT);
	frames(&mut live.media, 3_000, 4_200);
	let part = kio::clock::timeout(TIMEOUT, next)
		.await
		.expect("the stream wakes")
		.unwrap();
	assert!(part.unwrap().is_ok());
}

// A segment URL naming a rendition the catalog lacks answers 404 at once.
#[tokio::test(start_paused = true)]
async fn an_unknown_rendition_answers_at_once() {
	let live = Live::new().await;
	let start = kio::clock::now();
	let uri = format!("/live/@{AT}/video/video9/seg/{}.0.m4s", live.tag);
	assert_eq!(get(&live.app, &uri, None).await.status(), StatusCode::NOT_FOUND);
	assert_eq!(start.elapsed(), Duration::ZERO, "waited for a rendition never listed");
}
