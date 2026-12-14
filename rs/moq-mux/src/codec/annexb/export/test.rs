use crate::catalog::Stream;
use crate::codec::h264::Export;
use bytes::Bytes;

async fn next<S: Stream>(export: &mut Export<S>) -> Bytes {
	kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
		.await
		.expect("a frame is ready")
		.unwrap()
		.expect("the export continues")
}

#[tokio::test(start_paused = true)]
async fn follows_same_id_track_and_broadcast_moves() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};
	for (track, broadcast) in [("b", None), ("a", Some("other"))] {
		let mut moving = Moving::new();
		let mut export = Export::new(moving.source().await, moving.catalog_stream().await);
		moving.a.write(marked_frame(0, 0xa1)).unwrap();
		assert_eq!(marks(&next(&mut export).await), [0xa1]);
		moving.point(track, broadcast, SPS);
		moving.a.write(marked_frame(30, 0xa2)).unwrap();
		let target = if broadcast.is_some() {
			&mut moving.other
		} else {
			&mut moving.b
		};
		target.write(marked_frame(30, 0xb1)).unwrap();
		assert_eq!(marks(&next(&mut export).await), [0xb1]);
	}
}

#[tokio::test(start_paused = true)]
async fn moved_rendition_joins_the_live_edge_with_a_delay_budget() {
	use crate::container::test_util::{Moving, SPS, marked_frame, marks};
	for finished in [false, true] {
		let mut moving = Moving::new();
		let mut export = Export::new(moving.source().await, moving.catalog_stream().await)
			.with_delay(crate::container::Delay::default().with_max(std::time::Duration::from_secs(10)));
		moving.a.write(marked_frame(0, 0xa1)).unwrap();
		assert_eq!(marks(&next(&mut export).await), [0xa1]);
		if finished {
			moving.a.finish_in_place().unwrap();
			assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
		}
		moving.b.write(marked_frame(30, 0xb1)).unwrap();
		moving.b.write(marked_frame(60, 0xb2)).unwrap();
		moving.point("b", None, SPS);
		assert_eq!(marks(&next(&mut export).await), [0xb2]);
		moving.b.finish_in_place().unwrap();
		moving.catalog.finish().unwrap();
		assert!(export.next().await.unwrap().is_none());
	}
}

#[tokio::test(start_paused = true)]
async fn moved_rendition_refuses_a_rewound_second_group() {
	use crate::container::test_util::{Moving, SPS, marked_frame};
	let mut moving = Moving::new();
	let mut export = Export::new(moving.source().await, moving.catalog_stream().await);
	moving.a.write(marked_frame(60, 0xa1)).unwrap();
	next(&mut export).await;
	moving.point("b", None, SPS);
	moving.b.write(marked_frame(0, 0xb1)).unwrap();
	assert!(
		kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
			.await
			.is_err()
	);
	moving.b.write(marked_frame(30, 0xb2)).unwrap();
	assert!(matches!(
		kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
			.await
			.unwrap(),
		Err(crate::Error::RenditionRewound { .. })
	));
}

#[tokio::test(start_paused = true)]
async fn metadata_update_keeps_reading_the_group() {
	use crate::container::test_util::{Moving, marked_frame, marks};
	let mut moving = Moving::new();
	let mut export = Export::new(moving.source().await, moving.catalog_stream().await);
	moving.a.write(marked_frame(0, 0xa1)).unwrap();
	assert_eq!(marks(&next(&mut export).await), [0xa1]);

	// A periodic bitrate estimate changes the entry but not the track it reads.
	{
		let mut catalog = moving.catalog.modify(None).unwrap();
		catalog.video.renditions.get_mut(Moving::RENDITION).unwrap().bitrate = Some(2_000_000);
	}
	moving.a.write(marked_frame(1, 0xa2)).unwrap();
	moving.a.write(marked_frame(2, 0xa3)).unwrap();
	assert_eq!(marks(&next(&mut export).await), [0xa2]);
	assert_eq!(marks(&next(&mut export).await), [0xa3]);
}
