//! Differential continuity, sibling-tag, named-policy, and short-audio-part tests across the
//! real exporter and HTTP serving paths.

mod live_edge;

use super::*;

/// A request for `uri`, with an optional `Range` header.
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

/// The body's next data chunk, `None` on clean EOF, or `Some(Err(_))` when aborted mid-stream.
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

/// Encode a single VP8 Legacy frame at `ms` milliseconds.
pub(super) fn legacy_vp8(ms: u64, keyframe: bool) -> moq_net::frame::Frame {
	let frame = vp8_frame(ms * 1_000, keyframe);
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: frame.timestamp,
		payload: frame.payload,
	}
	.encode(&mut buf)
	.unwrap();
	moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), buf.freeze())
}

/// Encode a VP8 keyframe at `ms` milliseconds declaring a 640x480 picture in band.
fn legacy_vp8_resized(ms: u64) -> moq_net::frame::Frame {
	let mut frame = vp8_frame(ms * 1_000, true);
	let mut payload = frame.payload.to_vec();
	payload[6..8].copy_from_slice(&640u16.to_le_bytes());
	payload[8..10].copy_from_slice(&480u16.to_le_bytes());
	frame.payload = payload.into();
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: frame.timestamp,
		payload: frame.payload,
	}
	.encode(&mut buf)
	.unwrap();
	moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), buf.freeze())
}

/// Encode a single 20 ms Opus Legacy frame at `ms` milliseconds.
fn legacy_opus(ms: u64) -> moq_net::frame::Frame {
	let mut buf = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
		payload: Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
	}
	.encode(&mut buf)
	.unwrap();
	moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), buf.freeze())
}

/// Write a VP8 group starting at `frames[0]` ms with optional declared `GROUP_END` (in ms).
pub(super) fn write_group(track: &mut moq_net::track::Producer, frames: &[u64], end: Option<u64>) {
	let mut group = track.append_group(legacy_vp8(frames[0], true)).unwrap();
	for &ms in &frames[1..] {
		group.write_frame(legacy_vp8(ms, false)).unwrap();
	}
	match end {
		Some(end) => drop(group.finish_at(end).unwrap()),
		None => drop(group.finish().unwrap()),
	}
}

/// One edge serving `/live/@{AT}/...` with direct control over the media track's groups and drops.
pub(super) struct Edge {
	_origin: moq_net::origin::Producer,
	_broadcast: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer,
	pub(super) track: moq_net::track::Producer,
	pub(super) server: Server,
	pub(super) app: axum::Router,
}

impl Edge {
	pub(super) fn new() -> Self {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).expect("publish");
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), hls_config()).unwrap();
		let track = broadcast.broadcast().create_track("video0", timed()).unwrap();
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.insert("video0".into(), video_config());
				},
				None,
			)
			.unwrap();
		let server = Server::spawned(origin.consume(), low_latency());
		let app = server.router();
		Self {
			_origin: origin,
			_broadcast: broadcast,
			catalog,
			track,
			server,
			app,
		}
	}

	pub(super) async fn rendition(&self) -> Arc<Rendition> {
		self.server
			.broadcaster("live")
			.await
			.unwrap()
			.rendition(Kind::Video, "video0")
			.unwrap()
	}

	async fn playlist(&self) -> String {
		let response = oneshot(self.app.clone(), &format!("/live/@{AT}/video/video0/media.m3u8")).await;
		assert_eq!(response.status(), StatusCode::OK);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		String::from_utf8(body.to_vec()).unwrap()
	}

	pub(super) async fn wait_playlist(&self, needle: &str) -> String {
		wait_listed(&self.app, &format!("/live/@{AT}/video/video0/media.m3u8"), needle).await;
		self.playlist().await
	}

	pub(super) fn segment_uri(tag: &str, segment: u64) -> String {
		format!("/live/@{AT}/video/video0/seg/{tag}.{segment}.m4s")
	}
}

/// Complete vs lossy edge differential check on the 2.0, 3.5, 3.9, 4.1 s fixture:
/// losing 3.9 aborts an active streaming GET on segment 1, refuses segments 1 and 2 as uncacheable
/// 404s (`Cache-Control: no-store`) and `EXT-X-GAP`, preserves completed byte ranges of already-cut
/// parts, and resumes open-segment streaming and byte-identical delivery at segment 3 (6.0 s).
#[tokio::test(start_paused = true)]
async fn complete_and_lossy_edges_never_diverge_on_sparse_timestamps_and_open_gets() {
	let mut complete = Edge::new();
	let mut lossy = Edge::new();
	// Hold a requests handle on the lossy edge so `drop_groups` is reported as an unproven gap.
	let lossy_requests = lossy.track.requests();

	// Segment 0 (0.0..2.0 s) and the start of segment 1 (2.0..3.0 s) arrive identically on both.
	let g0 = [0, 200, 400, 600, 800, 1_000, 1_200, 1_400, 1_600, 1_800];
	let g2 = [2_000, 2_200, 2_400, 2_600, 2_800];
	for edge in [&mut complete, &mut lossy] {
		write_group(&mut edge.track, &g0, Some(2_000));
		// Open group at 2.0 s with enough frames to cut part 0 (600 ms) while still open.
		let mut open = edge.track.append_group(legacy_vp8(g2[0], true)).unwrap();
		for &ms in &g2[1..] {
			open.write_frame(legacy_vp8(ms, false)).unwrap();
		}
		open.finish_at(3_500).unwrap();
	}
	complete.wait_playlist(".0.m4s").await;
	lossy.wait_playlist(".0.m4s").await;

	let tag = complete.rendition().await.resolved_tag().to_string();
	assert_eq!(tag, lossy.rendition().await.resolved_tag().as_ref());

	// Both edges stream part 0 of open segment 1 and answer identical completed byte ranges.
	let seg1 = Edge::segment_uri(&tag, 1);
	let resp_c = get(&complete.app, &seg1, None).await;
	let resp_l = get(&lossy.app, &seg1, None).await;
	assert_eq!(resp_c.status(), StatusCode::OK);
	assert_eq!(resp_l.status(), StatusCode::OK);
	let mut body_c = resp_c.into_body();
	let mut body_l = resp_l.into_body();
	let first_c = chunk(&mut body_c).await.unwrap().unwrap();
	let first_l = chunk(&mut body_l).await.unwrap().unwrap();
	assert_eq!(first_c, first_l, "open part 0 is byte-identical across edges");

	let range = format!("bytes=0-{}", first_c.len() - 1);
	let range_c = get(&complete.app, &seg1, Some(&range)).await;
	let range_l = get(&lossy.app, &seg1, Some(&range)).await;
	assert_eq!(range_c.status(), StatusCode::PARTIAL_CONTENT);
	assert_eq!(range_l.status(), StatusCode::PARTIAL_CONTENT);
	assert_eq!(
		axum::body::to_bytes(range_c.into_body(), usize::MAX).await.unwrap(),
		first_c
	);
	assert_eq!(
		axum::body::to_bytes(range_l.into_body(), usize::MAX).await.unwrap(),
		first_l
	);

	// 3.5 s arrives on both; 3.9 s arrives only on `complete` and is lost (unproven) on `lossy`.
	write_group(&mut complete.track, &[3_500, 3_700], Some(3_900));
	write_group(&mut lossy.track, &[3_500, 3_700], Some(3_900));

	write_group(&mut complete.track, &[3_900], Some(4_100));
	lossy_requests.drop_groups(3_900..4_100).unwrap();

	// 4.1 s (within slack past line 2) and 6.0 s (on line 3) and 8.0 s (on line 4).
	let g41 = [4_100, 4_500, 5_000, 5_500];
	let g60 = [6_000, 6_200, 6_400, 6_600, 6_800, 7_000, 7_200, 7_400, 7_600, 7_800];
	let g80 = [8_000, 8_500, 9_000, 9_500];
	for edge in [&mut complete, &mut lossy] {
		write_group(&mut edge.track, &g41, Some(6_000));
		write_group(&mut edge.track, &g60, Some(8_000));
		write_group(&mut edge.track, &g80, Some(10_000));
	}
	drop(lossy_requests);

	// The complete edge's streaming GET on segment 1 finishes cleanly with the whole segment.
	let mut streamed_c = first_c.to_vec();
	while let Some(part) = kio::clock::timeout(TIMEOUT, chunk(&mut body_c)).await.unwrap() {
		streamed_c.extend_from_slice(&part.unwrap());
	}
	// The lossy edge's streaming GET on segment 1 aborts instead of ending truncated.
	let abort_l = loop {
		match kio::clock::timeout(TIMEOUT, chunk(&mut body_l)).await.unwrap() {
			Some(Ok(_)) => continue,
			other => break other,
		}
	};
	assert!(
		matches!(abort_l, Some(Err(_))),
		"lossy open GET must abort rather than truncate: {abort_l:?}"
	);

	let playlist_c = complete.wait_playlist(".3.m4s").await;
	let playlist_l = lossy.wait_playlist(".3.m4s").await;

	// Complete lists segments 0, 1, 2, 3 as media.
	for seg in 0..=3 {
		assert!(
			playlist_c.contains(&format!("seg/{tag}.{seg}.m4s")),
			"complete missing seg {seg}: {playlist_c}"
		);
	}
	// Lossy lists segments 1 and 2 as EXT-X-GAP and recovers at segment 3.
	let snap_l = lossy.rendition().await.snapshot();
	let gaps_l: Vec<(u64, bool)> = snap_l.segments.iter().map(|s| (s.segment, s.gap)).collect();
	assert!(gaps_l.contains(&(0, false)), "{gaps_l:?}");
	assert!(gaps_l.contains(&(1, true)), "seg 1 must be EXT-X-GAP: {gaps_l:?}");
	assert!(gaps_l.contains(&(2, true)), "seg 2 must be EXT-X-GAP: {gaps_l:?}");
	assert!(gaps_l.contains(&(3, false)), "seg 3 must recover: {gaps_l:?}");
	assert!(playlist_l.contains("#EXT-X-GAP"), "{playlist_l}");

	// Fresh GETs for broken segments 1 and 2 on the lossy edge answer uncacheable 404.
	for broken_seg in [1, 2] {
		let resp = get(&lossy.app, &Edge::segment_uri(&tag, broken_seg), None).await;
		assert_eq!(resp.status(), StatusCode::NOT_FOUND, "seg {broken_seg}");
		assert_eq!(header_of(&resp, header::CACHE_CONTROL), Some("no-store"));
	}

	// Segment 1 bytes on complete match its streamed GET.
	let whole1_c = axum::body::to_bytes(get(&complete.app, &seg1, None).await.into_body(), usize::MAX)
		.await
		.unwrap();
	assert_eq!(streamed_c, whole1_c);

	// Segment 3 is byte-identical across complete and lossy edges (and still streams open on seg 4!).
	let seg3 = Edge::segment_uri(&tag, 3);
	let whole3_c = axum::body::to_bytes(get(&complete.app, &seg3, None).await.into_body(), usize::MAX)
		.await
		.unwrap();
	let whole3_l = axum::body::to_bytes(get(&lossy.app, &seg3, None).await.into_body(), usize::MAX)
		.await
		.unwrap();
	assert_eq!(whole3_c, whole3_l, "recovered segment 3 must be byte-identical");

	// Open-segment streaming still works after mid-stream loss: open segment 5 at 10.0 s.
	let mut open10 = lossy.track.append_group(legacy_vp8(10_000, true)).unwrap();
	for ms in [10_200, 10_400, 10_600, 10_800] {
		open10.write_frame(legacy_vp8(ms, false)).unwrap();
	}
	let seg5 = Edge::segment_uri(&tag, 5);
	let resp5 = kio::clock::timeout(TIMEOUT, get(&lossy.app, &seg5, None))
		.await
		.unwrap();
	assert_eq!(
		resp5.status(),
		StatusCode::OK,
		"open-segment streaming must remain enabled after a mid-stream loss"
	);
	let mut body5 = resp5.into_body();
	assert!(chunk(&mut body5).await.unwrap().is_ok());
	drop(open10);
}

/// An early unproven gap before the first whole segment does not lock later segments into
/// `EXT-X-GAP`, and a recovered group whose first frame fails turns into a gap rather than failing
/// the whole rendition.
#[tokio::test(start_paused = true)]
async fn early_gap_and_failed_recovery_group_keep_the_rendition_serving() {
	let mut edge = Edge::new();
	let requests = edge.track.requests();

	// Unproven gap before any segment is listed, followed by a clean segment at 2.0 s.
	requests.drop_groups(0..2_000).unwrap();
	write_group(&mut edge.track, &[2_000, 2_500, 3_000, 3_500], Some(4_000));
	write_group(&mut edge.track, &[4_000, 4_500], Some(5_000));

	let playlist = edge.wait_playlist(".1.m4s").await;
	assert!(
		playlist.contains(".1.m4s"),
		"segment 1 must list after early loss: {playlist}"
	);

	// Append and immediately evict group 5000 before the watcher reads it so the live reader asks
	// for a fill. Refuse the first fill so the live reader emits an unproven gap after grace and
	// enters `Step::Recover`, then accept 5000 on the recovery fill and abort it before its first
	// frame so `Step::First` handles the recovery Err without failing the rendition.
	let fill_requests = requests.clone();
	let recovery_aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let recovery_aborted_bg = recovery_aborted.clone();
	let filler = tokio::spawn(async move {
		let mut refused_live = false;
		while let Ok(Some(fill)) = fill_requests.requested_fill().await {
			if fill.start().group <= 5_000 && fill.end() > 5_000 {
				if !refused_live {
					refused_live = true;
					fill.refuse_groups(
						fill.start().group..fill.end(),
						moq_net::Error::Stream(moq_net::StreamError::NotSupported),
					);
				} else {
					if let Ok(Some(group)) = fill.accept(5_000, None) {
						group.abort();
						recovery_aborted_bg.store(true, std::sync::atomic::Ordering::SeqCst);
					}
					fill.drop_groups(fill.start().group..fill.end());
				}
			} else {
				fill.drop_groups(fill.start().group..fill.end());
			}
		}
	});
	write_group(&mut edge.track, &[5_000, 5_500], Some(6_000));
	edge.track.evict(5_000);
	write_group(&mut edge.track, &[6_000, 6_500, 7_000, 7_500], Some(8_000));
	write_group(&mut edge.track, &[8_000, 8_500], Some(10_000));

	let playlist = edge.wait_playlist(".3.m4s").await;
	assert!(
		recovery_aborted.load(std::sync::atomic::Ordering::SeqCst),
		"recovery fill must have served and aborted group 5000"
	);
	assert!(
		playlist.contains("#EXT-X-GAP"),
		"aborted recovery group becomes a gap: {playlist}"
	);
	assert!(
		playlist.contains(".3.m4s"),
		"rendition recovers cleanly at seg 3: {playlist}"
	);
	filler.abort();
	drop(requests);
}

/// Both `GROUP_END` spans and late `SUBSCRIBE_SKIP` records prove intervening holes empty without
/// breaking continuity, matching a complete edge byte-for-byte.
#[tokio::test(start_paused = true)]
async fn group_end_and_late_skip_prove_continuity_without_gaps() {
	let mut complete = Edge::new();
	let mut sparse = Edge::new();
	let sparse_req = sparse.track.requests();

	// 1. GROUP_END proof: inter-group hole 1..2000 is dropped (no skip), but group 0 declares
	//    GROUP_END = 2000, proving 1..2000 empty.
	write_group(&mut complete.track, &[0, 500, 1_000, 1_500], Some(2_000));
	write_group(&mut sparse.track, &[0, 500, 1_000, 1_500], Some(2_000));
	sparse_req.drop_groups(1..2_000).unwrap();

	// 2. Late SUBSCRIBE_SKIP proof: group at 2000 ends at 3000, then 3000..3500 is initially
	//    dropped (no skip yet) so the watcher enters recovery and records a pending gap; a late
	//    skip for 3000..3500 arrives before group 3500, proving continuity whole!
	write_group(&mut complete.track, &[2_000, 2_500], Some(3_000));
	write_group(&mut sparse.track, &[2_000, 2_500], Some(3_000));
	complete.track.requests().skip_groups(3_000..3_500);
	sparse_req.drop_groups(3_000..3_500).unwrap();

	// Let the sparse watcher observe the drop and settle recovery into `pending_gap`.
	for _ in 0..20 {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	// Late skip arrives before the next group at 3500.
	sparse_req.skip_groups(3_000..3_500);
	for _ in 0..10 {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}

	write_group(&mut complete.track, &[3_500], Some(4_000));
	write_group(&mut sparse.track, &[3_500], Some(4_000));
	write_group(&mut complete.track, &[4_000, 4_500, 5_000, 5_500], Some(6_000));
	write_group(&mut sparse.track, &[4_000, 4_500, 5_000, 5_500], Some(6_000));
	drop(sparse_req);

	let playlist_c = complete.wait_playlist(".2.m4s").await;
	let playlist_s = sparse.wait_playlist(".2.m4s").await;
	assert!(!playlist_s.contains("#EXT-X-GAP"), "no gaps expected: {playlist_s}");
	assert_eq!(playlist_c, playlist_s, "playlists must match identically");

	let tag = complete.rendition().await.resolved_tag().to_string();
	for seg in 0..=2 {
		let uri = Edge::segment_uri(&tag, seg);
		let a = axum::body::to_bytes(get(&complete.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		let b = axum::body::to_bytes(get(&sparse.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		assert_eq!(a, b, "segment {seg} bytes must match");
	}
}

/// Complete vs lossy resize cut: an edge that loses a group before an in-band resize aborts its
/// open GET and lists the broken slot as a gap rather than serving a divergent cut, while both
/// edges agree byte-for-byte on the replacement rendition after the resize.
#[tokio::test(start_paused = true)]
async fn complete_and_lossy_resize_cuts_never_diverge() {
	let mut complete = Edge::new();
	let mut lossy = Edge::new();
	let lossy_req = lossy.track.requests();

	let g0 = [0, 200, 400, 600, 800, 1_000, 1_200, 1_400, 1_600, 1_800];
	let g2 = [2_000, 2_200, 2_400, 2_600];
	for edge in [&mut complete, &mut lossy] {
		write_group(&mut edge.track, &g0, Some(2_000));
		write_group(&mut edge.track, &g2, Some(2_800));
	}
	complete.wait_playlist(".0.m4s").await;
	lossy.wait_playlist(".0.m4s").await;

	let tag = complete.rendition().await.resolved_tag().to_string();
	let seg1 = Edge::segment_uri(&tag, 1);
	let mut body_c = get(&complete.app, &seg1, None).await.into_body();
	let mut body_l = get(&lossy.app, &seg1, None).await.into_body();
	let part0_c = chunk(&mut body_c).await.unwrap().unwrap();
	let part0_l = chunk(&mut body_l).await.unwrap().unwrap();
	assert_eq!(part0_c, part0_l);

	// 2.8 s arrives on complete, is lost on lossy; then both resize to 640x480 at 3.2 s.
	write_group(&mut complete.track, &[2_800, 3_000], Some(3_200));
	lossy_req.drop_groups(2_800..3_200).unwrap();

	for edge in [&mut complete, &mut lossy] {
		let mut resized = edge.track.append_group(legacy_vp8_resized(3_200)).unwrap();
		resized.write_frame(legacy_vp8(3_600, false)).unwrap();
		resized.finish_at(4_000).unwrap();
	}
	kio::clock::sleep(Duration::from_millis(100)).await;
	for edge in [&mut complete, &mut lossy] {
		edge.catalog
			.mutate(
				|catalog| {
					let config = catalog.video.renditions.get_mut("video0").unwrap();
					config.coded_width = Some(640);
					config.coded_height = Some(480);
				},
				None,
			)
			.unwrap();
		let mut g4 = edge.track.append_group(legacy_vp8_resized(4_000)).unwrap();
		for ms in [4_200, 4_400, 4_600, 4_800] {
			g4.write_frame(legacy_vp8(ms, false)).unwrap();
		}
		g4.finish_at(6_000).unwrap();
	}
	drop(lossy_req);

	// Both open GETs abort (complete due to resize cut, lossy due to continuity break).
	for (label, body) in [("complete", &mut body_c), ("lossy", &mut body_l)] {
		let end = loop {
			match kio::clock::timeout(TIMEOUT, chunk(body)).await.unwrap() {
				Some(Ok(_)) => continue,
				other => break other,
			}
		};
		assert!(matches!(end, Some(Err(_))), "{label} open GET must abort: {end:?}");
	}

	complete.wait_playlist(".2.m4s").await;
	lossy.wait_playlist(".2.m4s").await;

	// Complete listed a cut for seg 1; lossy listed seg 1 as EXT-X-GAP (never serving a truncated cut).
	let snap_c = complete.rendition().await.snapshot();
	let snap_l = lossy.rendition().await.snapshot();
	let row1_c = snap_c.segments.iter().find(|s| s.segment == 1).unwrap();
	let row1_l = snap_l.segments.iter().find(|s| s.segment == 1).unwrap();
	assert!(!row1_c.gap, "complete lists seg 1 cut");
	assert!(row1_l.gap, "lossy refuses broken seg 1 as gap");

	// The cut URL from complete answers 404 no-store on lossy, and seg 2 after the resize is
	// byte-identical across both edges.
	let cut_resp = get(&lossy.app, &Edge::segment_uri(&row1_c.tag, 1), None).await;
	assert_eq!(cut_resp.status(), StatusCode::NOT_FOUND);
	assert_eq!(header_of(&cut_resp, header::CACHE_CONTROL), Some("no-store"));

	let row2_c = snap_c.segments.iter().find(|s| s.segment == 2).unwrap();
	let row2_l = snap_l.segments.iter().find(|s| s.segment == 2).unwrap();
	assert_eq!(row2_c.tag, row2_l.tag);
	let seg2_uri = Edge::segment_uri(&row2_c.tag, 2);
	let b_c = axum::body::to_bytes(get(&complete.app, &seg2_uri, None).await.into_body(), usize::MAX)
		.await
		.unwrap();
	let b_l = axum::body::to_bytes(get(&lossy.app, &seg2_uri, None).await.into_body(), usize::MAX)
		.await
		.unwrap();
	assert_eq!(b_c, b_l, "post-resize segment 2 bytes must match");
}

/// Sibling tags unify HLS and DASH independent of `Config::named`:
/// - Non-minted siblings hash their identity into HLS open/listed rows, DASH SegmentTemplate, and
///   `listed_segment_at`, so two edges bound to different named siblings never share a URL.
/// - Minted siblings keep the plain tag in both HLS and DASH when `Config::named == false`, so
///   edges over transports that mint per-session identities agree and DASH never 404s.
/// - `Config::named == true` refuses minted siblings inside the binding opener before requesting
///   metadata (during `wait` without `sync.interval`) or media tracks.
#[tokio::test(start_paused = true)]
async fn sibling_tags_unify_hls_and_dash_and_named_policy_enforces_at_bind_time() {
	// 1. Default Config::named = false with two distinct named siblings under the same catalog ID.
	let mut tags = Vec::new();
	for sibling_id in [
		"01920000-0000-7000-8000-000000000001",
		"01920000-0000-7000-8000-000000000002",
	] {
		let origin = moq_tokio::origin::spawn();
		let catalog_route = origin.route("room/live", run()).unwrap();
		let sibling_route = origin
			.route(
				"room/media",
				moq_net::origin::RouteOptions::default().with_identity(sibling_id.parse().unwrap(), 0),
			)
			.unwrap();
		let mut catalog =
			moq_mux::catalog::Producer::new(&mut catalog_route.broadcast().clone(), hls_config()).unwrap();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./media").unwrap());
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".into(), config);
				},
				None,
			)
			.unwrap();
		let mut track = sibling_route.broadcast().create_track("video0", timed()).unwrap();
		write_group(&mut track, &[0, 500, 1_000, 1_500], Some(2_000));
		write_group(&mut track, &[2_000, 2_500], Some(4_000));

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		wait_listed(&app, &format!("/room/live/@{AT}/video/video0/media.m3u8"), ".0.m4s").await;

		let rendition = server
			.broadcaster("room/live")
			.await
			.unwrap()
			.rendition(Kind::Video, "video0")
			.unwrap();
		let tag = rendition.resolved_tag().to_string();
		assert_ne!(
			tag,
			rendition.tag(),
			"named sibling hashes its identity even when named=false"
		);

		// HLS playlist and DASH MPD advertise the exact same tag and both serve 200 OK.
		let m3u8 = axum::body::to_bytes(
			oneshot(app.clone(), &format!("/room/live/@{AT}/video/video0/media.m3u8"))
				.await
				.into_body(),
			usize::MAX,
		)
		.await
		.unwrap();
		let m3u8 = String::from_utf8(m3u8.to_vec()).unwrap();
		assert!(m3u8.contains(&format!("seg/{tag}.0.m4s")), "{m3u8}");

		let mpd = axum::body::to_bytes(
			oneshot(app.clone(), "/room/live/manifest.mpd").await.into_body(),
			usize::MAX,
		)
		.await
		.unwrap();
		let mpd = String::from_utf8(mpd.to_vec()).unwrap();
		assert!(mpd.contains(&format!("seg/{tag}.t$Time$.m4s")), "{mpd}");

		assert_eq!(
			oneshot(app.clone(), &format!("/room/live/@{AT}/video/video0/seg/{tag}.t0.m4s"))
				.await
				.status(),
			StatusCode::OK,
			"DASH segment URL must serve 200 OK"
		);
		assert!(
			rendition.listed_segment_at(0).await.unwrap().is_some(),
			"listed_segment_at must resolve named sibling tag"
		);
		tags.push(tag);
	}
	assert_ne!(tags[0], tags[1], "different named siblings never share a segment tag");

	// 2. Default Config::named = false with minted siblings: HLS and DASH both use the plain tag
	//    so two edges with distinct session-minted identities derive the exact same URL.
	let mut minted_tags = Vec::new();
	for _ in 0..2 {
		let origin = moq_tokio::origin::spawn();
		let catalog_route = origin.route("room/live", run()).unwrap();
		let sibling_route = origin
			.route(
				"room/media",
				moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0),
			)
			.unwrap();
		let mut catalog =
			moq_mux::catalog::Producer::new(&mut catalog_route.broadcast().clone(), hls_config()).unwrap();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./media").unwrap());
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".into(), config);
				},
				None,
			)
			.unwrap();
		let mut track = sibling_route.broadcast().create_track("video0", timed()).unwrap();
		write_group(&mut track, &[0, 500, 1_000, 1_500], Some(2_000));
		write_group(&mut track, &[2_000, 2_500], Some(4_000));

		let server = Server::spawned(origin.consume(), Default::default());
		let app = server.router();
		wait_listed(&app, &format!("/room/live/@{AT}/video/video0/media.m3u8"), ".0.m4s").await;

		let rendition = server
			.broadcaster("room/live")
			.await
			.unwrap()
			.rendition(Kind::Video, "video0")
			.unwrap();
		let tag = rendition.resolved_tag().to_string();
		assert_eq!(tag, rendition.tag(), "minted sibling keeps plain tag");

		let mpd = axum::body::to_bytes(
			oneshot(app.clone(), "/room/live/manifest.mpd").await.into_body(),
			usize::MAX,
		)
		.await
		.unwrap();
		let mpd = String::from_utf8(mpd.to_vec()).unwrap();
		assert!(mpd.contains(&format!("seg/{tag}.t$Time$.m4s")), "{mpd}");
		assert_eq!(
			oneshot(app.clone(), &format!("/room/live/@{AT}/video/video0/seg/{tag}.t0.m4s"))
				.await
				.status(),
			StatusCode::OK,
			"DASH segment URL for minted sibling must not 404"
		);
		minted_tags.push(tag);
	}
	assert_eq!(
		minted_tags[0], minted_tags[1],
		"minted siblings derive the same tag across edges"
	);

	// 3. Config::named = true refuses minted siblings before subscribing to metadata during `wait`
	//    (catalog without `sync.interval`) and before requesting media tracks.
	{
		let origin = moq_tokio::origin::spawn();
		let catalog_route = origin.route("room/live", run()).unwrap();
		let sibling_route = origin
			.route(
				"room/media",
				moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0),
			)
			.unwrap();
		// Catalog with NO sync.interval triggers `renditions::Producer::wait`.
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./media").unwrap());
		let mut catalog = moq_mux::catalog::Producer::new(
			&mut catalog_route.broadcast().clone(),
			moq_mux::catalog::Config::default(),
		)
		.unwrap();
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".into(), config);
				},
				None,
			)
			.unwrap();
		let mut sibling_requests = sibling_route.broadcast().requests();

		let server = Server::spawned(
			origin.consume(),
			crate::server::Config {
				named: true,
				..Default::default()
			},
		);
		let _broadcaster = server.broadcaster("room/live").await.unwrap();
		kio::clock::sleep(Duration::from_millis(200)).await;
		assert!(
			sibling_requests.poll_requested_track(&kio::Waiter::noop()).is_pending(),
			"named server must not request sibling metadata while waiting for sync.interval"
		);
	}

	// 4. Config::named = true preserves Unauthorized (403 no-store) on denied sibling bindings
	//    instead of ending the playlist with EXT-X-ENDLIST.
	{
		let origin = moq_tokio::origin::spawn();
		let catalog_route = origin.route("room/live", run()).unwrap();
		let secret_route = origin
			.route(
				"room/secret",
				moq_net::origin::RouteOptions::default()
					.with_identity("01920000-0000-7000-8000-000000000009".parse().unwrap(), 0),
			)
			.unwrap();
		let mut catalog =
			moq_mux::catalog::Producer::new(&mut catalog_route.broadcast().clone(), hls_config()).unwrap();
		let mut config = video_config();
		config.broadcast = Some(moq_net::path::Relative::new("./secret").unwrap());
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".into(), config);
				},
				None,
			)
			.unwrap();
		let mut track = secret_route.broadcast().create_track("video0", timed()).unwrap();
		write_group(&mut track, &[0, 500, 1_000, 1_500], Some(2_000));

		let restricted = origin
			.consume()
			.scope(
				"",
				&[
					"room/live".parse::<moq_net::Prefix>().unwrap(),
					"room/minted".parse::<moq_net::Prefix>().unwrap(),
				]
				.into_iter()
				.collect::<moq_net::Prefixes>(),
			)
			.unwrap();
		let server = Server::spawned(
			restricted,
			crate::server::Config {
				named: true,
				..Default::default()
			},
		);
		server.broadcaster("room/live").await.unwrap().ready().await;
		let resp = oneshot(server.router(), &format!("/room/live/@{AT}/video/video0/media.m3u8")).await;
		assert_eq!(resp.status(), StatusCode::FORBIDDEN);
		assert_eq!(header_of(&resp, header::CACHE_CONTROL), Some("no-store"));

		// A sibling refused as minted must not mask another sibling's Unauthorized refusal on the
		// DASH manifest when no listable rendition exists.
		let _minted_route = origin
			.route(
				"room/minted",
				moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0),
			)
			.unwrap();
		let mut minted_config = video_config();
		minted_config.broadcast = Some(moq_net::path::Relative::new("./minted").unwrap());
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video1".into(), minted_config);
				},
				None,
			)
			.unwrap();
		kio::clock::sleep(Duration::from_millis(50)).await;
		let broadcaster = server.broadcaster("room/live").await.unwrap();
		let minted = broadcaster.rendition(Kind::Video, "video1").unwrap();
		assert!(minted.is_minted(), "video1 must resolve as minted, not unauthorized");
		let mpd = oneshot(server.router(), "/room/live/manifest.mpd").await;
		assert_eq!(mpd.status(), StatusCode::FORBIDDEN);
		assert_eq!(header_of(&mpd, header::CACHE_CONTROL), Some("no-store"));
	}
}

/// On a mixed broadcast with a 2 s video GOP and 100 ms audio groups, audio packs into 2 s
/// segments while its LL-HLS parts use the shared decode-step boundaries.
#[tokio::test(start_paused = true)]
async fn mixed_broadcast_aligns_audio_parts_to_decode_step() {
	let origin = moq_tokio::origin::spawn();
	let broadcast = origin.route("live", run()).expect("publish");
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), hls_config()).unwrap();
	let mut video = broadcast.broadcast().create_track("video0", timed()).unwrap();
	let audio = broadcast.broadcast().create_track("audio0", timed()).unwrap();
	catalog
		.mutate(
			|c| {
				c.video.renditions.insert("video0".into(), video_config());
				c.audio.renditions.insert(
					"audio0".into(),
					hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
				);
			},
			None,
		)
		.unwrap();

	write_group(&mut video, &[0, 500, 1_000, 1_500], Some(2_000));
	write_group(&mut video, &[2_000, 2_500], Some(4_000));

	// Twenty 100 ms audio groups (five 20 ms Opus frames each) across segment 0, then segment 1.
	for g in 0..25u64 {
		let start = g * 100;
		let mut group = audio.append_group(legacy_opus(start)).unwrap();
		for f in 1..5u64 {
			group.write_frame(legacy_opus(start + f * 20)).unwrap();
		}
		group.finish_at(start + 100).unwrap();
	}

	let server = Server::spawned(origin.consume(), Default::default());
	let app = server.router();
	wait_listed(&app, &format!("/live/@{AT}/audio/audio0/media.m3u8"), ".0.m4s").await;

	let rendition = server
		.broadcaster("live")
		.await
		.unwrap()
		.rendition(Kind::Audio, "audio0")
		.unwrap();
	let id = segments::Id {
		generation: None,
		tag: rendition.resolved_tag().to_string(),
		at: segments::At::Sequence(0),
	};
	let mut parts = rendition.parts(&id).unwrap().expect("segment 0 served");
	let mut cut = Vec::new();
	while let Some(part) = parts.next().await.unwrap() {
		cut.push(part);
	}
	assert_eq!(cut.len(), 4, "audio parts close at the decode step");
	assert!(cut.iter().all(|part| part.duration == Duration::from_millis(500)));
	assert!(cut.iter().all(|part| part.independent));

	let whole = rendition.segment(&id).await.unwrap().expect("segment 0 bytes");
	let joined: Vec<u8> = cut.iter().flat_map(|part| part.bytes.iter().copied()).collect();
	assert_eq!(joined, whole);
}

/// Recovering a group across a skipped pause stops a pending off-grid group at its declared
/// `GROUP_END` identically to the live read path, so recovered and complete edges agree
/// byte-for-byte on every listed segment.
#[tokio::test(start_paused = true)]
async fn recovery_stops_pending_off_grid_group_at_group_end_before_skipped_pause() {
	let mut complete = Edge::new();
	let mut recovered = Edge::new();
	let recovered_req = recovered.track.requests();

	// Segment 0 (0..2.0 s) and an off-grid group at 2.5 s (GROUP_END = 3.0 s) that stays pending
	// in `Grid` until the next group arrives.
	for edge in [&mut complete, &mut recovered] {
		write_group(&mut edge.track, &[0, 500, 1_000, 1_500], Some(2_000));
		write_group(&mut edge.track, &[2_500, 2_750], Some(3_000));
	}
	complete.wait_playlist(".0.m4s").await;
	recovered.wait_playlist(".0.m4s").await;

	// Complete observes the skipped pause 3.0..4.5 s and live group 4.5 s directly.
	complete.track.requests().skip_groups(3_000..4_500);
	write_group(&mut complete.track, &[4_500, 5_000, 5_500], Some(6_000));

	// Recovered appends 4.5 s (skipping 3.0..4.5 s) and immediately evicts 4.5 s before the live
	// subscription reads it: the first fill is refused so the live subscription emits an unproven
	// gap after grace and enters `Step::Recover`, and the recovery fill delivers group 4.5 s
	// (GROUP_END = 6.0 s) while 2.5 s is still pending in `Grid`.
	let fill_req = recovered_req.clone();
	let recovered_4500 = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let recovered_4500_bg = recovered_4500.clone();
	let filler = tokio::spawn(async move {
		let mut refused_live = false;
		while let Ok(Some(fill)) = fill_req.requested_fill().await {
			if fill.start().group <= 4_500 && fill.end() > 4_500 {
				if !refused_live {
					refused_live = true;
					fill.refuse_groups(
						fill.start().group..fill.end(),
						moq_net::Error::Stream(moq_net::StreamError::NotSupported),
					);
				} else {
					if let Ok(Some(mut group)) = fill.accept(4_500, None) {
						group.write_frame(legacy_vp8(4_500, true)).unwrap();
						group.write_frame(legacy_vp8(5_000, false)).unwrap();
						group.write_frame(legacy_vp8(5_500, false)).unwrap();
						group.finish_at(6_000).unwrap();
						recovered_4500_bg.store(true, std::sync::atomic::Ordering::SeqCst);
					}
					fill_req.skip_groups(4_501..fill.end());
				}
			} else {
				fill_req.skip_groups(fill.start().group..fill.end());
			}
		}
	});
	write_group(&mut recovered.track, &[4_500, 5_000, 5_500], Some(6_000));
	recovered.track.evict(4_500);

	for edge in [&mut complete, &mut recovered] {
		write_group(&mut edge.track, &[6_000, 6_500, 7_000, 7_500], Some(8_000));
		write_group(&mut edge.track, &[8_000, 8_500], Some(10_000));
	}

	let playlist_c = complete.wait_playlist(".3.m4s").await;
	let playlist_r = recovered.wait_playlist(".3.m4s").await;
	filler.abort();
	drop(recovered_req);

	assert!(
		recovered_4500.load(std::sync::atomic::Ordering::SeqCst),
		"recovery fill must have delivered group 4500"
	);
	assert!(!playlist_r.contains("#EXT-X-GAP"), "no gaps expected: {playlist_r}");
	assert_eq!(playlist_c, playlist_r, "recovered playlist must match complete");

	let tag = complete.rendition().await.resolved_tag().to_string();
	for seg in 0..=3 {
		let uri = Edge::segment_uri(&tag, seg);
		let a = axum::body::to_bytes(get(&complete.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		let b = axum::body::to_bytes(get(&recovered.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		assert_eq!(a, b, "segment {seg} bytes must match across live and recovery");
	}
}

/// Under `Config::named = true`, a catalog with `sync.interval` that references a minted sibling
/// omits the sibling from `master.m3u8`, refuses direct `media.m3u8` with `409 Conflict`
/// (`Cache-Control: no-store`) instead of an ended playlist, fails `segments().next()` with a
/// refusal error, and never subscribes to the sibling's media tracks.
#[tokio::test(start_paused = true)]
async fn named_server_refuses_minted_sibling_without_ending_or_advertising_it() {
	let origin = moq_tokio::origin::spawn();
	let catalog_route = origin.route("room/live", run()).unwrap();
	let sibling_route = origin
		.route(
			"room/minted",
			moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0),
		)
		.unwrap();
	let mut catalog = moq_mux::catalog::Producer::new(&mut catalog_route.broadcast().clone(), hls_config()).unwrap();
	let mut local_track = catalog_route.broadcast().create_track("video0", timed()).unwrap();
	let mut sibling_config = video_config();
	sibling_config.broadcast = Some(moq_net::path::Relative::new("./minted").unwrap());
	catalog
		.mutate(
			|c| {
				c.video.renditions.insert("video0".into(), video_config());
				c.video.renditions.insert("video1".into(), sibling_config);
			},
			None,
		)
		.unwrap();
	write_group(&mut local_track, &[0, 500, 1_000, 1_500], Some(2_000));
	write_group(&mut local_track, &[2_000, 2_500], Some(4_000));
	let mut sibling_requests = sibling_route.broadcast().requests();

	let server = Server::spawned(
		origin.consume(),
		crate::server::Config {
			named: true,
			..Default::default()
		},
	);
	let app = server.router();
	wait_listed(&app, &format!("/room/live/@{AT}/video/video0/media.m3u8"), ".0.m4s").await;

	let broadcaster = server.broadcaster("room/live").await.unwrap();
	let minted = broadcaster.rendition(Kind::Video, "video1").unwrap();
	assert_eq!(minted.poll_resolved(&kio::Waiter::noop()), Poll::Ready(false));

	// master.m3u8 advertises the named local rendition and omits the minted sibling.
	let master_resp = oneshot(app.clone(), "/room/live/master.m3u8").await;
	assert_eq!(master_resp.status(), StatusCode::OK);
	let master = String::from_utf8(
		axum::body::to_bytes(master_resp.into_body(), usize::MAX)
			.await
			.unwrap()
			.to_vec(),
	)
	.unwrap();
	assert!(master.contains("video/video0/media.m3u8"), "{master}");
	assert!(!master.contains("video/video1/media.m3u8"), "{master}");

	// Direct media.m3u8, init, whole segment, and ranged segment requests all answer uncacheable
	// 409 Conflict (`Unserved::Minted`), never 200 OK EXT-X-ENDLIST or 404.
	let tag = minted.tag().to_string();
	for (uri, range) in [
		(format!("/room/live/@{AT}/video/video1/media.m3u8"), None),
		(format!("/room/live/@{AT}/video/video1/init.0000000000000000.mp4"), None),
		(format!("/room/live/@{AT}/video/video1/seg/{tag}.0.m4s"), None),
		(
			format!("/room/live/@{AT}/video/video1/seg/{tag}.0.m4s"),
			Some("bytes=0-3"),
		),
	] {
		let resp = get(&app, &uri, range).await;
		assert_eq!(resp.status(), StatusCode::CONFLICT, "{uri} ({range:?})");
		assert_eq!(header_of(&resp, header::CACHE_CONTROL), Some("no-store"), "{uri}");
		let body = String::from_utf8(
			axum::body::to_bytes(resp.into_body(), usize::MAX)
				.await
				.unwrap()
				.to_vec(),
		)
		.unwrap();
		assert!(!body.contains("#EXT-X-ENDLIST"), "{uri}: {body}");
	}

	// Recording / segments cursor reports IncompleteRecording rather than clean EOF.
	let mut cursor = minted.segments();
	assert!(
		matches!(cursor.next().await, Err(crate::Error::IncompleteRecording)),
		"minted sibling segments cursor must return IncompleteRecording"
	);
	assert!(
		sibling_requests.poll_requested_track(&kio::Waiter::noop()).is_pending(),
		"named server must never subscribe to a minted sibling's media track"
	);
}

/// An unended `moq-net` track (no declared `GROUP_END`) whose inter-group holes are proven solely
/// by `SUBSCRIBE_SKIP` lists every segment complete and matches a complete edge byte-for-byte.
#[tokio::test(start_paused = true)]
async fn unended_track_proven_solely_by_skip_groups_lists_complete_segments() {
	let mut complete = Edge::new();
	let mut skipped = Edge::new();
	let skip_req = skipped.track.requests();

	// Publish groups WITHOUT GROUP_END on `skipped` and prove every inter-group hole with
	// `skip_groups` (mirroring what a v3 archive consumer delivers on replay).
	for (frames, next) in [
		(&[0, 500, 1_000, 1_500][..], Some(2_000u64)),
		(&[2_000, 2_500, 3_000, 3_500][..], Some(4_000)),
		(&[4_000, 4_500, 5_000, 5_500][..], Some(6_000)),
		(&[6_000, 6_500][..], None),
	] {
		write_group(&mut complete.track, frames, None);
		write_group(&mut skipped.track, frames, None);
		if let Some(next) = next {
			skip_req.drop_groups((frames[0] + 1)..next).unwrap();
			skip_req.skip_groups((frames[0] + 1)..next);
		}
	}
	drop(skip_req);

	let playlist_c = complete.wait_playlist(".2.m4s").await;
	let playlist_s = skipped.wait_playlist(".2.m4s").await;
	assert!(!playlist_s.contains("#EXT-X-GAP"), "no gaps expected: {playlist_s}");
	assert_eq!(
		playlist_c, playlist_s,
		"skip-proven unended playlist must match complete"
	);

	let tag = complete.rendition().await.resolved_tag().to_string();
	for seg in 0..=2 {
		let uri = Edge::segment_uri(&tag, seg);
		let a = axum::body::to_bytes(get(&complete.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		let b = axum::body::to_bytes(get(&skipped.app, &uri, None).await.into_body(), usize::MAX)
			.await
			.unwrap();
		assert_eq!(a, b, "segment {seg} bytes must match");
	}
}

/// A replaced track's last group outlives the rendition, so the playlist must not end before listing
/// its segment: a player stops reloading at `EXT-X-ENDLIST`.
#[tokio::test(start_paused = true)]
async fn a_removed_replacement_ends_after_its_predecessors_last_segment() {
	let mut edge = Edge::new();
	write_group(&mut edge.track, &[0, 500, 1_000, 1_500], Some(2_000));
	let mut open = edge.track.append_group(legacy_vp8(2_000, true)).unwrap();
	open.write_frame(legacy_vp8(3_000, false)).unwrap();
	edge.wait_playlist(".0.m4s").await;

	let _next = edge._broadcast.broadcast().create_track("next", timed()).unwrap();
	let replace = |catalog: &mut moq_mux::catalog::hang::Catalog| {
		catalog.video.renditions.get_mut("video0").unwrap().track = Some("next".into());
	};
	edge.catalog.mutate(replace, None).unwrap();
	kio::clock::sleep(Duration::from_millis(200)).await;
	edge.catalog
		.mutate(|catalog| catalog.video.renditions.clear(), None)
		.unwrap();
	edge.catalog.finish().unwrap();
	kio::clock::sleep(Duration::from_millis(200)).await;
	let playlist = edge.playlist().await;
	assert!(!playlist.contains("#EXT-X-ENDLIST"), "{playlist}");

	drop(open.finish_at(4_000).unwrap());
	let playlist = edge.wait_playlist("#EXT-X-ENDLIST").await;
	assert!(playlist.contains(".1.m4s\n#EXT-X-ENDLIST\n"), "{playlist}");
}
