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

use crate::container::Delay;
use crate::container::test_util::{Moving, Recording, SPS, marks};

const V: u8 = 0xa1;
const W: u8 = 0xb1;

/// The marks `$export` writes without waiting for more input, as `(mark, count)` runs.
macro_rules! written {
	($export:expr) => {{
		let export = &mut $export;
		let mut runs: Vec<(u8, usize)> = Vec::new();
		while let Ok(next) = kio::clock::timeout(std::time::Duration::from_millis(1), export.next()).await {
			let Some(bytes) = next.unwrap() else { break };
			let mark = *bytes.last().unwrap();
			match runs.last_mut() {
				Some((last, count)) if *last == mark => *count += 1,
				_ => runs.push((mark, 1)),
			}
		}
		runs
	}};
}

async fn from_start(recording: &Recording) -> Export<crate::catalog::Consumer> {
	Export::new(recording.source().await, recording.history().await).with_delay(Delay::default().with_max(None))
}

/// List `name`, reading `track`, as the only video rendition from `ms` on.
fn only(recording: &mut Recording, ms: u64, name: &str, track: &str, sps: &'static [u8]) {
	recording.at(ms, |catalog| {
		catalog.video.renditions.clear();
		let config = Recording::video_config(track, sps);
		catalog.video.renditions.insert(name.into(), config);
	});
}

/// A rendition removed partway is written through the GOP open there, though its track goes on.
#[tokio::test(start_paused = true)]
async fn a_removed_rendition_ends_at_its_open_gop() {
	for (removed, frames) in [(2_000, 20), (2_500, 30)] {
		let mut recording = Recording::new();
		let mut video = recording.video("v");
		only(&mut recording, 0, "v", "v", SPS);
		Recording::film(&mut video, 0..5_000, V);
		recording.at(removed, |catalog| catalog.video.renditions.clear());
		let _video = video.finish().unwrap();
		recording.catalog.finish().unwrap();
		assert_eq!(
			written!(from_start(&recording).await),
			[(V, frames)],
			"removed at {removed}"
		);
	}
}

/// A rendition that moves to another track, or gives way to another one, is written up to there and
/// what follows it from there on, even with other parameter sets.
#[tokio::test(start_paused = true)]
async fn a_replaced_rendition_goes_on_with_its_replacement() {
	for name in ["v", "w"] {
		for (swap, kept) in [(3_000, 30), (3_500, 40)] {
			let mut recording = Recording::new();
			let (mut old, mut new) = (recording.video("old"), recording.video("new"));
			only(&mut recording, 0, "v", "old", SPS);
			Recording::film(&mut old, 0..6_000, V);
			Recording::film(&mut new, 0..6_000, W);
			only(&mut recording, swap, name, "new", Moving::MAIN_SPS);
			let _tracks = (old.finish().unwrap(), new.finish().unwrap());
			recording.catalog.finish().unwrap();

			let mut export = from_start(&recording).await;
			let mut out = Vec::new();
			while let Some(bytes) = export.next().await.unwrap() {
				out.extend_from_slice(&bytes);
			}
			let marks = marks(&out);
			let mut expected = vec![V; kept];
			expected.resize(60, W);
			assert_eq!(marks, expected, "to {name} at {swap}");
			let sps = |sps: &[u8]| out.windows(sps.len()).filter(|found| *found == sps).count();
			assert_eq!((sps(SPS), sps(Moving::MAIN_SPS)), (kept / 10, 6 - kept / 10));
		}
	}
}

/// A better ranked rendition takes over from where the catalog lists it, not from the start.
#[tokio::test(start_paused = true)]
async fn a_better_rendition_takes_over_once_listed() {
	let mut recording = Recording::new();
	let (mut small, mut large) = (recording.video("small"), recording.video("large"));
	only(&mut recording, 0, "small", "small", SPS);
	Recording::film(&mut small, 0..15_000, V);
	Recording::film(&mut large, 0..15_000, W);
	recording.at(10_000, |catalog| {
		let mut config = Recording::video_config("large", SPS);
		(config.coded_width, config.coded_height) = (Some(1920), Some(1080));
		catalog.video.renditions.insert("large".into(), config);
	});
	let _tracks = (small.finish().unwrap(), large.finish().unwrap());
	recording.catalog.finish().unwrap();
	assert_eq!(written!(from_start(&recording).await), [(V, 100), (W, 50)]);
}

/// A live rendition disabled where it stops, its track left open, gives way at once, and is read again
/// from its return without what it published meanwhile.
#[tokio::test(start_paused = true)]
async fn a_disabled_rendition_is_left_out_until_it_returns() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	only(&mut recording, 0, "v", "v", SPS);
	Recording::film(&mut video, 0..2_000, V);
	let mut export = from_start(&recording).await;
	assert_eq!(written!(export), [(V, 20)]);

	let enable = |recording: &mut Recording, ms, enabled| {
		recording.at(ms, |catalog| {
			catalog.video.renditions.get_mut("v").unwrap().enabled = enabled;
		});
	};
	enable(&mut recording, 2_010, false);
	assert_eq!(written!(export), []);
	Recording::film(&mut video, 3_000..5_000, 0xee);
	enable(&mut recording, 5_000, true);
	Recording::film(&mut video, 5_000..7_000, W);
	assert_eq!(written!(export), [(W, 20)]);
}

/// A track that failed doesn't end a recording whose catalog goes on to replace it.
#[tokio::test(start_paused = true)]
async fn a_lost_track_waits_for_its_replacement() {
	for replaced in [true, false] {
		let mut recording = Recording::new();
		let (mut old, mut new) = (recording.video("old"), recording.video("new"));
		only(&mut recording, 0, "v", "old", SPS);
		Recording::film(&mut old, 0..2_000, V);
		old.cut(Some(moq_net::Timestamp::from_millis(2_000).unwrap())).unwrap();
		Recording::film(&mut new, 2_000..4_000, W);
		if replaced {
			only(&mut recording, 2_000, "v", "new", SPS);
		}
		let mut export = from_start(&recording).await;
		assert!(export.next().await.unwrap().is_some());
		drop(old);
		let _new = new.finish().unwrap();
		if replaced {
			assert_eq!(written!(export), [(V, 19), (W, 20)]);
		} else {
			while let Ok(next) = export.next().await {
				assert!(next.is_some(), "the loss must surface");
			}
		}
	}
}

/// A rendition whose open track never got a group gives way to its replacement, also once it returned
/// from an earlier removal.
#[tokio::test(start_paused = true)]
async fn a_rendition_never_written_gives_way() {
	for relayed in [false, true] {
		for returns in [false, true] {
			for live in [false, true] {
				let mut recording = Recording::new();
				if relayed {
					recording.relay().await;
				}
				let (_old, mut new) = (recording.video("old"), recording.video("new"));
				only(&mut recording, 0, "v", "old", SPS);
				let mut export = from_start(&recording).await;
				if live {
					assert_eq!(written!(export), []);
				}
				if returns {
					recording.at(500, |catalog| catalog.video.renditions.clear());
					if live {
						assert_eq!(written!(export), []);
					}
					only(&mut recording, 1_000, "v", "old", SPS);
					if live {
						assert_eq!(written!(export), []);
					}
				}
				only(&mut recording, 2_000, "w", "new", SPS);
				Recording::film(&mut new, 2_000..4_000, W);
				assert_eq!(
					written!(export),
					[(W, 20)],
					"relayed {relayed}, returns {returns}, live {live}"
				);
			}
		}
	}
}

/// H.265 replays the catalog's history the same way.
#[tokio::test(start_paused = true)]
async fn h265_follows_the_catalog_history() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("old"), recording.video("new"));
	let config = |track: &str| {
		let mut config = Recording::video_config(track, SPS);
		config.codec = hang::catalog::H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		}
		.into();
		config.description = None;
		config
	};
	for (track, mark) in [(&mut old, V), (&mut new, W)] {
		for index in 0..60 {
			let keyframe = index % 10 == 0;
			let nal = if keyframe { 0x26 } else { 0x02 };
			let frame = crate::container::Frame::new(
				moq_net::Timestamp::from_millis(index * 100).unwrap(),
				Bytes::copy_from_slice(&[0, 0, 0, 1, nal, 0x01, mark]),
			);
			track.write(frame.with_keyframe(keyframe)).unwrap();
		}
	}
	for (ms, track) in [(0, Some("old")), (2_000, Some("new")), (4_000, None)] {
		recording.at(ms, |catalog| {
			catalog.video.renditions.clear();
			if let Some(track) = track {
				catalog.video.renditions.insert("v".into(), config(track));
			}
		});
	}
	let _tracks = (old.finish().unwrap(), new.finish().unwrap());
	recording.catalog.finish().unwrap();

	let mut export = crate::codec::h265::Export::new(recording.source().await, recording.history().await)
		.with_delay(Delay::default().with_max(None));
	assert_eq!(written!(export), [(V, 20), (W, 20)]);
}

/// An unbounded export waits for an in-flight catalog update rather than reading the old track past
/// where that update swaps it out.
#[tokio::test(start_paused = true)]
async fn an_in_flight_catalog_update_holds_back_media_reads() {
	use std::collections::VecDeque;
	use std::sync::{Arc, Mutex};
	use std::task::Poll;

	struct Gated {
		updates: Arc<Mutex<(VecDeque<moq_json::Timed<hang::Catalog>>, bool)>>,
	}

	impl crate::catalog::Stream for Gated {
		type Ext = ();

		fn poll_next(&mut self, _waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<hang::Catalog>>>> {
			let mut state = self.updates.lock().unwrap();
			match state.0.pop_front() {
				Some(next) => Poll::Ready(Ok(Some(next))),
				None if state.1 => Poll::Ready(Ok(None)),
				None => Poll::Pending,
			}
		}

		fn poll_caught_up(&mut self, _waiter: &kio::Waiter) -> Poll<()> {
			let state = self.updates.lock().unwrap();
			match state.1 && state.0.is_empty() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}
	}

	let recording = Recording::new();
	let (mut old, mut new) = (recording.video("old"), recording.video("new"));
	Recording::film(&mut old, 0..4_000, V);
	Recording::film(&mut new, 0..4_000, W);
	let _tracks = (old.finish().unwrap(), new.finish().unwrap());
	let snapshot = |ms, track| {
		let mut catalog = hang::Catalog::default();
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config(track, SPS));
		moq_json::Timed::new(catalog, moq_net::Timestamp::from_millis(ms).unwrap())
	};
	let updates = Arc::new(Mutex::new((VecDeque::from([snapshot(0, "old")]), false)));
	let mut export = Export::new(
		recording.source().await,
		Gated {
			updates: updates.clone(),
		},
	)
	.with_delay(Delay::default().with_max(None));
	// S1 is still in flight, so no media from the old track may be read past it.
	assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
	{
		let mut state = updates.lock().unwrap();
		state.0.push_back(snapshot(2_000, "new"));
		state.1 = true;
	}
	assert_eq!(written!(export), [(V, 20), (W, 20)]);
}

/// A replacement for a rendition that ended early starts with the GOP the change falls in, and one
/// for a rendition that wrote nothing at its first keyframe from there.
#[tokio::test(start_paused = true)]
async fn a_replacement_of_an_ended_rendition_starts_where_it_was_listed() {
	for name in ["v", "w"] {
		for (written_to, expected) in [(2_000, vec![(V, 20), (W, 20)]), (0, vec![(W, 10)])] {
			let mut recording = Recording::new();
			let (mut old, mut new) = (recording.video("old"), recording.video("new"));
			only(&mut recording, 0, "v", "old", SPS);
			Recording::film(&mut old, 0..written_to, V);
			Recording::film(&mut new, 0..6_000, W);
			only(&mut recording, 4_200, name, "new", SPS);
			let _tracks = (old.finish().unwrap(), new.finish().unwrap());
			recording.catalog.finish().unwrap();
			assert_eq!(
				written!(from_start(&recording).await),
				expected,
				"to {name} after {written_to}"
			);
		}
	}
}
