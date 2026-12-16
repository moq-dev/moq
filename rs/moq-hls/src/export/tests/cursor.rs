use super::*;

#[tokio::test(start_paused = true)]
async fn a_late_cursor_yields_across_missing_rows() {
	let mut test = Groups::with(&["video0"], &[]);
	test.renditions = renditions::Producer::spawned(INTERVAL * segments::MAX_SEGMENTS as u32);
	test.sync();
	let mut video = test.publish("video0");
	let fresh = segments::MAX_SEGMENTS as u64 - 1;
	// Let the live watcher keep up with a window longer than its 30-second feed.
	let mut lost = Vec::new();
	for i in 0..fresh {
		lost.push(video.open(i * INTERVAL.as_millis() as u64).finish().unwrap());
		if i % 10 == 9 {
			test.listed("video0", i - 1).await;
		}
	}
	video.gop(fresh);
	video.finish();
	let snapshot = test.finished("video0").await;
	assert_eq!(snapshot.segments.len(), segments::MAX_SEGMENTS);
	for group in lost {
		video.track.evict(group.start);
	}

	let rendition = test.rendition("video0");
	// Each cursor must reach fresh media within the simulator's ready-poll limit per turn.
	for peek in [false, true] {
		let mut cursor = rendition.segments();
		kio::clock::sim::run(async {
			if peek {
				assert_eq!(cursor.peek().await.unwrap().unwrap().segment, fresh);
			}
			let segment = cursor.next().await.unwrap().unwrap();
			assert_eq!(segment.segment, fresh);
			assert!(segment.media.is_some());
			assert!(cursor.next().await.unwrap().is_none());
		});
	}
}
