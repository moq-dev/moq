//! What cutting an open segment asks of its publisher: every group from its first on, until it is
//! listed or cut short.

use super::continuity::{Edge, write_group};
use super::*;

/// Where the reads of the segment starting at `start` end, one for each: `None` with no end.
fn ends(edge: &Edge, start: u64) -> Vec<Option<u64>> {
	let ranges = edge.track.subscription().map(|asked| asked.ranges).unwrap_or_default();
	ranges
		.iter()
		.filter(|range| range.start == moq_net::track::Start::Time(start))
		.map(|range| range.end)
		.collect()
}

/// Wait until the reads of the segment starting at `start` end as `want`.
async fn until(edge: &Edge, start: u64, want: &[Option<u64>]) {
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	while ends(edge, start) != want {
		assert!(
			kio::clock::now() < deadline,
			"wanted {want:?}, got {:?}",
			edge.track.subscription()
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
}

/// An edge whose second segment is open.
async fn open() -> Edge {
	let mut edge = Edge::new();
	write_group(&mut edge.track, &[0, 500, 1_000, 1_500], Some(2_000));
	write_group(&mut edge.track, &[2_000, 2_500], Some(3_000));
	write_group(&mut edge.track, &[3_000, 3_200], Some(3_500));
	// The manifest reads no media, unlike a playlist, whose parts would cut the segment.
	let manifest = async || {
		let response = request(&edge.app, "/live/manifest.mpd").await;
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		String::from_utf8_lossy(&body).contains("<S t=\"0\"")
	};
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	while !manifest().await {
		assert!(kio::clock::now() < deadline, "segment 0 was never listed");
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	kio::clock::sleep(Duration::from_millis(500)).await;
	edge
}

/// Cut segment 1 of an [`open`] edge as the background index does, one group short: the group at
/// 3 s was indexed, then lost from the cache, and its refill waits. Returns the edge, the refill,
/// and the segment, `None` when it is unavailable.
async fn owed() -> (Edge, moq_net::track::FillGroups, tokio::task::JoinHandle<Option<Bytes>>) {
	let edge = open().await;
	let requests = edge.track.requests();
	edge.track.evict(3_000);

	let rendition = edge.rendition().await;
	let id = segments::Id {
		generation: None,
		tag: rendition.resolved_tag().to_string(),
		at: segments::At::Sequence(1),
	};
	let mut parts = rendition.parts_unmetered(&id).unwrap().expect("segment 1 is open");
	let cut = tokio::spawn(async move {
		loop {
			match kio::wait(|waiter| parts.poll_cut(waiter)).await.unwrap() {
				Cutting::Part(_) => continue,
				Cutting::Whole(body) => return Some(body),
				Cutting::Unavailable => return None,
			}
		}
	});
	let fill = kio::clock::timeout(TIMEOUT, requests.requested_fill())
		.await
		.expect("the lost group is asked for")
		.unwrap()
		.unwrap();
	assert_eq!(fill.start().group, 3_000);
	until(&edge, 2_000, &[None]).await;
	(edge, fill, cut)
}

async fn request(app: &axum::Router, uri: &str) -> axum::http::Response<axum::body::Body> {
	use tower::ServiceExt;
	let request = axum::extract::Request::builder().uri(uri);
	app.clone()
		.oneshot(request.body(axum::body::Body::empty()).unwrap())
		.await
		.unwrap()
}

// Listed with a group still owed, a segment stops asking for the groups of those after it, and is
// served whole once the group lands.
#[tokio::test(start_paused = true)]
async fn a_segment_listed_short_of_a_group_asks_for_none_past_its_end() {
	let (mut edge, fill, cut) = owed().await;
	write_group(&mut edge.track, &[3_500, 3_700], Some(4_000));
	write_group(&mut edge.track, &[4_000, 4_500], Some(5_000));
	until(&edge, 2_000, &[Some(3_500)]).await;

	let mut group = fill.accept(3_000, None).unwrap().expect("still wanted");
	for ms in [3_000, 3_200] {
		group
			.write_frame(super::continuity::legacy_vp8(ms, ms == 3_000))
			.unwrap();
	}
	group.finish_at(3_500).unwrap();
	drop(fill);
	let served = kio::clock::timeout(TIMEOUT, cut)
		.await
		.unwrap()
		.unwrap()
		.expect("whole");
	let listed = request(&edge.app, &Edge::segment_uri(&edge.rendition().await.resolved_tag(), 1)).await;
	let listed = axum::body::to_bytes(listed.into_body(), usize::MAX).await.unwrap();
	assert_eq!(served, listed);
	until(&edge, 2_000, &[]).await;
}

// Cut short with a group still owed, a segment asks for nothing more rather than wait on it.
#[tokio::test(start_paused = true)]
async fn a_segment_cut_short_asks_for_nothing_more() {
	let (edge, _fill, cut) = owed().await;
	edge.server.broadcaster("live").await.unwrap().replaced();
	until(&edge, 2_000, &[]).await;
	let whole = kio::clock::timeout(TIMEOUT, cut).await.unwrap().unwrap();
	assert!(whole.is_none(), "a cut segment is never whole");
}

// A client that stops reading its body cuts nothing more, so it can't hold a request with no end.
#[tokio::test(start_paused = true)]
async fn a_stalled_client_asks_for_none_past_the_segment() {
	let mut edge = open().await;
	let uri = Edge::segment_uri(&edge.rendition().await.resolved_tag(), 1);
	let stalled = request(&edge.app, &uri).await;
	assert_eq!(stalled.status(), StatusCode::OK);
	write_group(&mut edge.track, &[3_500, 3_700], Some(4_000));
	write_group(&mut edge.track, &[4_000, 4_500], Some(5_000));
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(ends(&edge, 2_000), []);
	let body = axum::body::to_bytes(stalled.into_body(), usize::MAX).await.unwrap();
	assert!(!body.is_empty(), "it reads on");
}
