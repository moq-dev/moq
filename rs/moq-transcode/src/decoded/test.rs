use super::*;
use crate::rung::until_wanted;
use crate::testing::video_feed;

fn picture(index: u64) -> Arc<moq_video::Frame> {
	let gray = vec![0x80u8; 16 * 16 * 4];
	let surface = moq_video::Surface::rgba(&gray, moq_video::Size::new(16, 16)).unwrap();
	let timestamp = moq_net::Timestamp::from_micros(index).unwrap();
	Arc::new(moq_video::Frame::new(timestamp, surface))
}

fn micros(frame: &moq_video::Frame) -> u128 {
	frame.timestamp.as_micros().unwrap()
}

/// A feed bound to the slot, over an idle source track.
struct Bound {
	_source: moq_net::broadcast::Producer,
	_track: moq_net::track::Producer,
	wanted: moq_net::track::Demand,
	_feed: Feed,
	writer: Writer,
}

fn bind(slot: &Producer) -> Bound {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	writer.bind(&feed);
	Bound {
		_source: source,
		wanted: track.demand(),
		_track: track,
		_feed: feed,
		writer,
	}
}

/// A reader slower than the decode is handed the newest picture, and every one it
/// skipped is released the moment its successor lands rather than queued behind it.
#[tokio::test]
async fn a_slow_reader_skips_to_the_newest_and_frees_the_rest() {
	let slot = Producer::default();
	let mut reader = slot.consume();
	let bound = bind(&slot);
	assert!(reader.try_next().is_none());

	let first = picture(1);
	bound.writer.write(&first);
	assert!(Arc::ptr_eq(&reader.next().await.unwrap(), &first));
	assert!(reader.try_next().is_none(), "a picture is handed over once");

	let superseded: Vec<_> = (2..10)
		.map(|index| {
			let frame = picture(index);
			bound.writer.write(&frame);
			Arc::downgrade(&frame)
		})
		.collect();
	let newest = picture(10);
	bound.writer.write(&newest);
	assert!(
		superseded.iter().all(|frame| frame.strong_count() == 0),
		"the slot pinned a superseded picture"
	);
	assert!(Arc::ptr_eq(&reader.next().await.unwrap(), &newest));
	assert!(reader.try_next().is_none());
}

/// Every handle reads the same slot at its own pace, and one opened late starts with the
/// picture already there.
#[tokio::test]
async fn handles_read_independently() {
	let slot = Producer::default();
	let mut early = slot.consume();
	let bound = bind(&slot);
	bound.writer.write(&picture(1));
	assert_eq!(micros(&early.next().await.unwrap()), 1);

	let mut late = slot.consume();
	assert_eq!(micros(&late.next().await.unwrap()), 1);
	bound.writer.write(&picture(2));
	assert_eq!(micros(&late.next().await.unwrap()), 2);
	assert_eq!(micros(&early.next().await.unwrap()), 2);
}

/// The last handle to go releases the picture it left and the decode it held, and the feed's
/// later pictures are stored nowhere, so an unread slot never pins a decoder surface or a source.
#[tokio::test]
async fn the_last_handle_releases_the_picture_and_decode() {
	let slot = Producer::default();
	let reader = slot.consume();
	let bound = bind(&slot);
	until_wanted(&bound.wanted, true).await.unwrap();
	let unread = picture(1);
	bound.writer.write(&unread);
	assert_eq!(Arc::strong_count(&unread), 2);

	drop(reader);
	assert_eq!(Arc::strong_count(&unread), 1, "the last handle left its picture pinned");
	until_wanted(&bound.wanted, false).await.unwrap();
	bound.writer.write(&unread);
	assert_eq!(Arc::strong_count(&unread), 1, "stored with nobody reading");
}

/// A handle that goes before the ladder binds a feed leaves nothing for the binding to hold.
#[tokio::test]
async fn a_handle_gone_before_the_ladder_binds_holds_nothing() {
	let slot = Producer::default();
	drop(slot.consume());
	let bound = bind(&slot);
	assert!(!bound.wanted.wanted());
	assert!(!slot.state.read().is_closed());
}

/// Once the ladder moves onto another feed, the old one may keep decoding for a retiring rung,
/// but only the new one's pictures reach the handles, and the old one's hold is released.
#[tokio::test]
async fn a_rebound_slot_takes_only_the_new_feeds_pictures() {
	let slot = Producer::default();
	let mut reader = slot.consume();
	let old = bind(&slot);
	until_wanted(&old.wanted, true).await.unwrap();
	let unread = picture(1);
	old.writer.write(&unread);

	let new = bind(&slot);
	assert_eq!(
		Arc::strong_count(&unread),
		1,
		"the old source's picture outlived the move"
	);
	until_wanted(&old.wanted, false).await.unwrap();
	until_wanted(&new.wanted, true).await.unwrap();
	let stale = picture(2);
	old.writer.write(&stale);
	assert_eq!(Arc::strong_count(&stale), 1, "the old feed wrote after the move");
	assert!(reader.try_next().is_none());

	new.writer.write(&picture(3));
	assert_eq!(micros(&reader.next().await.unwrap()), 3);
	// A stale feed finishing says nothing of the current one.
	old.writer.finished();
	new.writer.write(&picture(4));
	assert_eq!(micros(&reader.next().await.unwrap()), 4);
}

/// A source track that finishes releases the slot's hold and picture, but the handles wait for
/// the ladder's next source rather than ending.
#[tokio::test]
async fn a_finished_track_leaves_the_handles_for_the_next_source() {
	let slot = Producer::default();
	let mut reader = slot.consume();
	let first = bind(&slot);
	until_wanted(&first.wanted, true).await.unwrap();
	let unread = picture(1);
	first.writer.write(&unread);

	first.writer.finished();
	assert_eq!(Arc::strong_count(&unread), 1, "a finished source pinned its picture");
	until_wanted(&first.wanted, false).await.unwrap();
	assert!(!reader.is_closed());
	first.writer.write(&picture(2));
	assert!(reader.try_next().is_none(), "a finished feed still wrote");

	let second = bind(&slot);
	until_wanted(&second.wanted, true).await.unwrap();
	second.writer.write(&picture(3));
	assert_eq!(micros(&reader.next().await.unwrap()), 3);
}

/// The transcoder going away ends every handle, releasing the picture and decode in the slot.
#[tokio::test]
async fn closing_ends_every_handle() {
	let slot = Producer::default();
	let mut reader = slot.consume();
	let bound = bind(&slot);
	until_wanted(&bound.wanted, true).await.unwrap();
	let unread = picture(1);
	bound.writer.write(&unread);
	slot.close();
	assert_eq!(Arc::strong_count(&unread), 1);
	assert!(reader.is_closed());
	assert!(reader.next().await.is_none());
	until_wanted(&bound.wanted, false).await.unwrap();
	bound.writer.write(&unread);
	assert_eq!(Arc::strong_count(&unread), 1, "stored after close");
}
