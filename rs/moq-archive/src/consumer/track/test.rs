use super::*;
use crate::layout::{self, Entry};
use crate::mock::Mock;

fn index() -> Index {
	let info = Info::new(0, None).unwrap();
	Index::new(
		object_store::path::Path::from("rec/live"),
		object_store::path::Path::from("rec/.skips/live"),
		&info,
	)
	.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_caught_up_recovery_finishes_after_its_object_is_pruned() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let live = broadcast.reserve_track("live").unwrap();
	let mut live = Live::new(live, track::Info::default());
	let entry = Entry {
		sequence: 0,
		frames: vec![layout::Frame {
			timestamp: None,
			payload: "frame".into(),
		}],
		end: None,
	};
	let object = layout::Object {
		frame_start: 0,
		entries: vec![entry],
		skips: None,
	};
	let object = Object::whole(&object, 2, false);
	live.push(&[Update::Media(object)], 0, &mut index()).unwrap();
	let progress = live.reach.read().supplying(0, 0).unwrap().clone();
	live.close(None).unwrap();

	let track = broadcast.create_track("recovery", track::Info::default()).unwrap();
	let mut group = track
		.append_group(moq_net::frame::Frame::new(Timestamp::unscaled(0), "frame"))
		.unwrap();
	let shared = Shared {
		retention: None,
		store: crate::Store::new(Mock::memory(), "rec"),
		cache: quick_cache::sync::Cache::with_weighter(1, 0, object::Weight),
	};
	let index = Mutex::new(index());
	let end = replay_open(
		&shared,
		&index,
		&progress,
		&mut group,
		Vec::new().into_iter(),
		None,
		true,
	)
	.await
	.unwrap();
	assert_eq!(end, None);
	finish(group, end).unwrap();
}
