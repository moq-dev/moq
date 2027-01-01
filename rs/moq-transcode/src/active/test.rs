use std::time::Duration;

use super::*;

fn resolved(name: &str, height: u32) -> Resolved {
	Resolved {
		name: name.to_string(),
		short_side: height,
		size: moq_video::Size::new(height * 16 / 9, height),
		bitrate: moq_net::bandwidth::Rate::from_bps(100_000),
		ceiling: None,
		codec: moq_video::encode::Codec::H264,
		framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
		cadence: crate::catalog::Cadence::All,
		fallback: false,
		color: None,
	}
}

#[kio::test]
async fn reports_the_ladder_then_each_edge() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	let mut cursor = active.consume();
	assert!(cursor.try_next().is_none());

	// The ladder lands before anything encodes, so a caller holds the handle
	// even if the first pipeline is too short to be an edge.
	active.publish(std::slice::from_ref(&rung), []);
	let update = cursor.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/360p");
	assert_eq!(update.rendition.size().height, 360);
	assert!(!update.encoding);
	assert!(cursor.try_next().is_none());

	let guard = active.attach(&active.rendition(&rung));
	guard.produced(1, 1_000, None);
	assert!(cursor.next().await.unwrap().encoding);
	assert!(cursor.try_next().is_none());

	drop(guard);
	assert!(!cursor.next().await.unwrap().encoding);
}

/// A pipeline is billable when it produces, not when it attaches: a viewer
/// subscribing to a rung whose source never sends a frame costs nothing, and
/// a transcoder that encodes nothing must not look like one saturating a GPU.
#[kio::test]
async fn attaching_without_producing_is_not_encoding() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	active.publish(std::slice::from_ref(&rung), []);

	let mut cursor = active.consume();
	let rendition = cursor.next().await.unwrap().rendition;

	let guard = active.attach(&active.rendition(&rung));
	kio::clock::sleep(Duration::from_millis(20)).await;
	assert!(cursor.try_next().is_none(), "attaching reported an edge");
	assert_eq!(rendition.frames(), 0);

	// The first frame is what makes it encoding.
	guard.produced(1, 1_000, None);
	assert!(cursor.next().await.unwrap().encoding);
	assert_eq!(rendition.frames(), 1);

	drop(guard);
	assert!(!cursor.next().await.unwrap().encoding);
}

/// A fetch overlapping the live session is one rendition, not two: a second
/// pipeline is not an edge. Its output still counts, because it really did
/// encode those frames.
#[kio::test]
async fn concurrent_pipelines_are_one_rendition() {
	let active = Producer::default();
	let low = resolved("video/240p", 240);
	let high = resolved("video/360p", 360);
	let mut cursor = active.consume();

	let live = active.attach(&active.rendition(&high));
	live.produced(2, 2_000, None);
	let rendition = cursor.next().await.unwrap().rendition;

	let fetch = active.attach(&active.rendition(&high));
	fetch.produced(1, 500, None);
	let other = active.attach(&active.rendition(&low));
	other.produced(1, 400, None);
	// Only the second NAME is an edge.
	let update = cursor.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/240p");
	assert!(update.encoding);
	assert!(cursor.try_next().is_none());

	drop(fetch);
	// Still live, so the release is not an edge either.
	assert!(cursor.try_next().is_none());

	drop(live);
	let update = cursor.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/360p");
	assert!(!update.encoding);
	drop(other);
	assert!(!cursor.next().await.unwrap().encoding);

	// The handle outlives the encode, and both pipelines counted their output.
	assert_eq!(rendition.frames(), 3);
	assert_eq!(rendition.bytes(), 2_500);
}

/// A fresh cursor must report what is already encoding, or a caller that only
/// ever awaits `next` never learns about a rendition that started first.
#[kio::test]
async fn a_fresh_cursor_reports_the_current_set() {
	let active = Producer::default();
	let rung = resolved("video/480p", 480);
	let guard = active.attach(&active.rendition(&rung));
	guard.produced(1, 1_000, None);

	let mut cursor = active.consume();
	let update = cursor.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/480p");
	assert!(update.encoding);
	// Caught up: it waits for a real change rather than spinning.
	assert!(cursor.try_next().is_none());
	assert!(
		kio::clock::timeout(Duration::from_millis(50), cursor.next())
			.await
			.is_err()
	);
}

/// The whole point of splitting the counters from the cursor: a pipeline that
/// starts and stops between two reads is invisible as an edge, but it still
/// encoded, so it still bills. This is the group-fetch path, which lives for
/// milliseconds. The caller can only bill it because the ladder handed it the
/// handle up front.
#[kio::test]
async fn a_transient_pipeline_is_metered_without_an_edge() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	active.publish(std::slice::from_ref(&rung), []);

	let mut cursor = active.consume();
	let rendition = cursor.next().await.unwrap().rendition;
	assert_eq!(rendition.frames(), 0);

	let guard = active.attach(&active.rendition(&rung));
	guard.produced(30, 30_000, None);
	drop(guard);

	// The cursor converged without ever reporting the start or the stop.
	assert!(cursor.try_next().is_none());
	// The counters did not miss it.
	assert_eq!(rendition.frames(), 30);
	assert_eq!(rendition.bytes(), 30_000);
}

/// A caller bills by subtracting two reads, so the counters have to keep
/// their totals across an idle gap rather than restarting with the next
/// pipeline.
#[kio::test]
async fn the_counters_survive_an_idle_gap() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	let mut cursor = active.consume();

	let guard = active.attach(&active.rendition(&rung));
	guard.produced(10, 10_000, None);
	let rendition = cursor.next().await.unwrap().rendition;

	drop(guard);
	cursor.next().await;
	assert_eq!(rendition.frames(), 10, "the totals reset when the rendition went idle");

	// A second session keeps accumulating rather than restarting at zero.
	let guard = active.attach(&active.rendition(&rung));
	guard.produced(5, 5_000, None);
	assert!(cursor.next().await.unwrap().encoding);
	assert_eq!(rendition.frames(), 15);
	assert_eq!(rendition.bytes(), 15_000);
	drop(guard);
}

/// A cursor has to be able to tell "nothing is encoding" from "the transcoder
/// is gone", or a metering loop parks forever on a dead transcode.
#[kio::test]
async fn the_cursor_closes_with_the_producer() {
	let active = Producer::default();
	let mut cursor = active.consume();
	assert!(!cursor.is_closed());

	drop(active);
	assert!(cursor.is_closed());
	assert!(cursor.next().await.is_none());
}

/// A source that keeps resizing mints a name per resize. One retired before
/// it encoded anything owes nothing, so once each cursor has reported its
/// retirement it leaves the ladder and every cursor's position rather than
/// accumulating; one that encoded stays, unpublished.
#[tokio::test]
async fn a_retired_rendition_that_never_encoded_is_pruned() {
	let active = Producer::default();
	let idle = resolved("video/360p", 360);
	let busy = resolved("video/240p", 240);
	active.publish([&idle, &busy], []);

	let mut cursor = active.consume();
	assert!(cursor.try_next().unwrap().published);
	assert!(cursor.try_next().unwrap().published);
	let guard = active.attach(&active.rendition(&busy));
	guard.produced(1, 100, None);
	assert!(cursor.next().await.unwrap().encoding);
	drop(guard);
	assert!(!cursor.next().await.unwrap().encoding);

	active.publish([], [idle.name.as_str()]);
	active.publish([], [busy.name.as_str()]);
	// Each retirement is one edge, the pruned one included.
	let mut retired = [cursor.try_next().unwrap(), cursor.try_next().unwrap()];
	retired.sort_by(|a, b| a.rendition.name().cmp(b.rendition.name()));
	assert_eq!(
		retired.map(|update| (update.rendition.name().to_string(), update.encoding, update.published)),
		[
			("video/240p".to_string(), false, false),
			("video/360p".to_string(), false, false),
		]
	);
	assert!(cursor.try_next().is_none());
	assert_eq!(cursor.seen.names.keys().collect::<Vec<_>>(), [&busy.name]);

	// A fresh cursor reports only what is still owed, already retired.
	let mut fresh = active.consume();
	let update = fresh.try_next().unwrap();
	assert_eq!(update.rendition.name(), "video/240p");
	assert!(!update.published);
	assert!(!update.rendition.published());
	assert!(fresh.try_next().is_none());
}

/// A caller pricing the ladder it serves needs to see a rung that already
/// encoded leave it, even though its handle stays for the bill.
#[kio::test]
async fn retiring_an_encoded_rendition_is_one_edge() {
	let active = Producer::default();
	let high = resolved("video/720p", 720);
	let low = resolved("video/480p", 480);
	active.publish([&high, &low], []);
	let mut cursor = active.consume();
	assert_eq!(cursor.next().await.unwrap().rendition.name(), "video/480p");
	let handle = cursor.next().await.unwrap().rendition;
	assert_eq!(handle.name(), "video/720p");

	let guard = active.attach(&active.rendition(&high));
	guard.produced(5, 500, None);
	assert!(cursor.next().await.unwrap().encoding);

	// Retired while still encoding: the edge carries both.
	active.publish([], [high.name.as_str()]);
	let update = cursor.next().await.unwrap();
	assert_eq!(update.rendition.name(), "video/720p");
	assert!(update.encoding);
	assert!(!update.published);
	assert!(!handle.published());
	assert!(cursor.try_next().is_none(), "retirement is reported once");

	drop(guard);
	let update = cursor.next().await.unwrap();
	assert!(!update.encoding);
	assert!(!update.published);
	assert_eq!(handle.frames(), 5, "the retired handle keeps its bill");
}

/// A cursor that never reported a rendition has no retirement to report when
/// it is pruned before the cursor catches up.
#[kio::test]
async fn a_rendition_pruned_before_it_was_reported_is_silent() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	let mut cursor = active.consume();
	active.publish(std::slice::from_ref(&rung), []);
	active.publish([], [rung.name.as_str()]);
	assert!(cursor.try_next().is_none());
	assert!(cursor.seen.names.is_empty());
}

/// A fetch that beat retirement can still encode after the entry is pruned.
/// It counts on the handle the cursor was handed when published, and reports its
/// start, so a caller billing that handle sees the work.
#[tokio::test]
async fn a_pruned_rendition_that_encodes_comes_back_under_its_handle() {
	let active = Producer::default();
	let rung = resolved("video/360p", 360);
	active.publish(std::slice::from_ref(&rung), []);
	let mut cursor = active.consume();
	let reported = cursor.try_next().unwrap().rendition;

	let rendition = active.rendition(&rung);
	active.publish([], [rung.name.as_str()]);
	let guard = active.attach(&rendition);
	guard.produced(3, 300, None);

	// One edge: the cursor still held it published and idle.
	let update = cursor.next().await.unwrap();
	assert!(update.encoding);
	assert!(!update.published);
	assert_eq!(update.rendition.name(), "video/360p");
	assert_eq!(reported.frames(), 3);
	drop(guard);
	assert!(!cursor.next().await.unwrap().encoding);
}

#[test]
fn decoded_counters_are_shared_monotonic() {
	let active = Producer::default();
	let consumer = active.consume();
	let first = consumer.decoded();
	let second = first.clone();

	assert_eq!(first.frames(), 0);
	assert_eq!(first.pixels(), 0);
	first.record(moq_video::Size::new(320, 240));
	assert_eq!(second.frames(), 1);
	assert_eq!(second.pixels(), 320 * 240);
	first.record(moq_video::Size::new(640, 360));
	assert_eq!(second.frames(), 2);
	assert_eq!(second.pixels(), 320 * 240 + 640 * 360);
}
