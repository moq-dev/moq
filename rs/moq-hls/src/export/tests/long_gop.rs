use super::*;

// A GROUP_END can close a GOP before we know how much of the next slot is a pause.
#[tokio::test(start_paused = true)]
async fn a_long_gop_only_leaves_uncovered_time_as_a_gap() {
	for resume in [3_000, 3_500] {
		let mut test = Groups::with(&["video0"], &[]);
		test.catalog.sync.clock = Some(hang::catalog::Clock::new(moq_net::Timestamp::ZERO).unwrap());
		let test = test.join();
		let mut media = test.publish("video0");
		media.open(0).finish_at(3_000).unwrap();
		let first = test.listed("video0", 0).await;
		assert_eq!(first.segments[0].duration, Duration::from_secs(3));

		media.at(resume);
		media.at(6_000);
		let snapshot = test.listed("video0", 2).await;
		assert_eq!(numbers(&snapshot), [0, 1, 2]);
		assert_eq!(gaps(&snapshot), [1]);
		let mut cursor = test.rendition("video0").segments();
		cursor.next().await.unwrap().unwrap();
		let gap = Some(moq_net::clock::EPOCH + Duration::from_secs(3));
		assert_eq!(cursor.peek().await.unwrap().unwrap().program_date_time, gap);
		assert_eq!(cursor.next().await.unwrap().unwrap().program_date_time, gap);
		let durations: Vec<_> = snapshot.segments.iter().map(|s| s.duration.as_millis()).collect();
		assert_eq!(
			durations,
			[3_000, u128::from(resume - 3_000), u128::from(6_000 - resume)]
		);
	}
}

#[tokio::test(start_paused = true)]
async fn a_resize_after_a_long_gop_keeps_its_credited_time() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	media.open(0).finish_at(3_000).unwrap();
	test.listed("video0", 0).await;
	resize(&mut test, 1280);
	media.at(3_000);
	media.at(4_000);
	let snapshot = test.listed("video0", 1).await;
	assert_eq!(numbers(&snapshot), [0, 1]);
	assert_eq!(snapshot.segments[1].duration, Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn another_track_after_a_long_gop_keeps_the_playlist_timeline() {
	for end in [3_000, 4_000] {
		let mut test = Groups::with(&["video0"], &[]);
		let mut media = test.publish("video0");
		media.open(0).finish_at(end).unwrap();
		test.listed("video0", 0).await;
		test.catalog.video.renditions.get_mut("video0").unwrap().track = Some("video0b".into());
		test.sync();
		media.finish();
		let mut fresh = test.publish("video0b");
		fresh.at(2_000);
		fresh.at(4_000);
		fresh.at(6_000);
		let snapshot = test.listed("video0", 2).await;
		assert_eq!(numbers(&snapshot), [0, 1, 2]);
		assert_eq!(snapshot.segments[1].duration.as_millis(), u128::from(4_000 - end));
		assert_eq!(gaps(&snapshot), if end == 4_000 { vec![1] } else { vec![] });
		assert_eq!(snapshot.segments[2].duration, Duration::from_secs(2));
	}
}

#[tokio::test(start_paused = true)]
async fn a_successor_alone_does_not_prove_a_long_gop() {
	let test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	media.at(0);
	media.at(3_500);
	media.at(6_000);
	let snapshot = test.listed("video0", 2).await;
	assert_eq!(gaps(&snapshot), [1]);
	assert_eq!(snapshot.segments[1].duration, Duration::from_millis(1_500));
}

#[tokio::test(start_paused = true)]
async fn a_covered_replacement_keeps_the_inherited_playlist_playable() {
	let mut test = Groups::with(&["video0"], &[]);
	let mut media = test.publish("video0");
	media.open(0).finish_at(4_000).unwrap();
	test.listed("video0", 0).await;
	let old = test.rendition("video0");
	let inherited = old.playlist(None).await.unwrap().unwrap();

	// The replacement needs a keyframe of its own to build its init.
	let config = test.catalog.video.renditions.get_mut("video0").unwrap();
	config.track = Some("video0b".into());
	config.coded_width = None;
	config.coded_height = None;
	test.sync();
	media.finish();
	let new = test.rendition("video0");
	let mut fresh = test.publish("video0b");
	fresh.at(2_000);
	fresh.at(4_000);

	// The recorder sees the covered slot before the playlist publishes it.
	let gap = new.segments().next().await.unwrap().unwrap();
	assert_eq!(gap.segment, 1);
	assert_eq!(new.playlist(None).await.unwrap(), Some(inherited));

	fresh.at(6_000);
	test.listed("video0", 2).await;
	let playlist = new.playlist(None).await.unwrap().unwrap();
	assert!(playlist.contains(&format!("seg/{}.2.m4s", new.tag())), "{playlist}");
}
