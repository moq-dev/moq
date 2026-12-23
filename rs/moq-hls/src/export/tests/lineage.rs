use super::*;

// Listing the segment that slides a predecessor's last one out drops that identity, and closing its
// claim under the listing one's nests two locks of one class, which `KIO_LOCK_ORDER=1` (set by
// `just rs test`) refuses. Resized twice, since the first identity's claim is made elsewhere and so
// is another class.
#[tokio::test(start_paused = true)]
async fn listing_releases_a_replaced_replacement() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	for sequence in 0..3 {
		media.gop(sequence);
	}
	test.listed("video0", 1).await;
	resize(&mut test, 1280);
	for sequence in 3..6 {
		media.gop(sequence);
	}
	test.listed("video0", 4).await;
	let replaced = Arc::downgrade(&test.rendition("video0"));
	resize(&mut test, 1920);
	assert!(replaced.upgrade().is_some(), "its segments are still listed");

	// Nothing renders until it is gone: a snapshot would release it too, without the claim held.
	for sequence in 6..24 {
		media.gop(sequence);
	}
	for _ in 0..500 {
		if replaced.strong_count() == 0 {
			break;
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	assert_eq!(replaced.strong_count(), 0, "none of its segments is left to list");
	assert!(test.listed("video0", 22).await.media_sequence > 5);
}

// A new generation releases each replacement's predecessor while it holds the feed, often the last
// reference to it, whose drop must wait for the feed: it takes the claim a watcher holds to stamp.
#[tokio::test(start_paused = true)]
async fn a_new_generation_releases_the_last_hold_on_a_predecessor() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut records = test.publish("video0");
	for sequence in 0..3 {
		records.gop(sequence);
	}
	test.listed("video0", 1).await;
	test.renditions.fanout().set_generation(Some("run-1".into()));
	let old = Arc::downgrade(&test.rendition("video0"));
	test.catalog.video.renditions.get_mut("video0").unwrap().coded_width = Some(1280);
	test.sync();
	assert!(old.upgrade().is_some(), "the replacement still lists its predecessor");

	test.renditions.fanout().set_generation(Some("run-2".into()));
	assert!(old.upgrade().is_none(), "the new run kept the old one's rendition");
}
