use super::*;

#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn recording_reports_an_open_group_once_and_drains_after_close() {
	let (origin, broadcast, _catalog, _video0) = inline_pair("video1").await;
	let (_media, open) = open_tail(broadcast.broadcast(), "video1", 3);
	let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, Config::default());
	broadcaster.ready().await;
	let rendition = broadcaster.rendition(Kind::Video, "video1").unwrap();
	until_listed(&rendition, 1).await;
	let mut cursor = rendition.segments();
	let status = cursor.status();
	assert!(status.waiting().is_none());
	let waiter = kio::Waiter::noop();
	assert!(cursor.poll_peek(&waiter).is_pending());
	let wait = status.waiting().expect("sizing waits for the open group");
	assert_eq!(
		(wait.kind, wait.rendition.as_str(), wait.segment, wait.group),
		(Kind::Video, "video1", 3, 6000)
	);
	assert!(cursor.poll_next(&waiter).is_pending());
	assert!(cursor.poll_next(&waiter).is_pending());
	rendition.cut();
	assert_eq!(status.waiting().unwrap().group, 6000);
	open.finish().unwrap();
	let segment = cursor.next().await.unwrap().unwrap();
	assert!(status.waiting().is_none());
	assert_eq!(segment.segment, 3);
	assert!(!segment.media.unwrap().is_empty());
	assert!(cursor.next().await.unwrap().is_none());
	logs_assert(|lines| {
		let warnings: Vec<_> = lines
			.iter()
			.filter(|line| line.contains("recording waits for an open group"))
			.collect();
		assert_eq!(warnings.len(), 1);
		for field in ["WARN", "rendition=video1", "kind=\"video\"", "segment=3", "group=6000"] {
			assert!(warnings[0].contains(field), "missing {field} in {warnings:?}");
		}
		Ok(())
	});
}
