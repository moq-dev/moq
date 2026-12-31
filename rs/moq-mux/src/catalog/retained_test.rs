//! Finished renditions stay listed, with their window, under the catalog's history cutoff.

use std::time::Duration;

use hang::catalog::{JsonConfig, Mode, VideoCodec, VideoConfig};
use moq_net::Timestamp;

use super::retained::MAX_RETAINED;
use crate::container::{Frame, Kind};

type Video = crate::container::Producer<super::hang::Wire, VideoConfig>;

const MAX_AGE: Duration = Duration::from_secs(30);

fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

fn vp8() -> VideoConfig {
	VideoConfig::new(VideoCodec::VP8)
}

fn producer(max_age: Option<Duration>) -> (moq_net::broadcast::Producer, super::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = super::Config::default().with_max_age(max_age);
	let catalog = super::Producer::new(&mut broadcast, config).unwrap();
	(broadcast, catalog)
}

fn try_video(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &super::Producer,
	name: &str,
	config: VideoConfig,
) -> crate::Result<Video> {
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO);
	let track = (broadcast.create_track(name, info)).ok_or_else(|| hang::Error::Duplicate(name.to_string()))?;
	let wire = super::hang::Wire::legacy(Kind::Video);
	catalog.reserve().video(track, wire, config)
}

fn video(broadcast: &moq_net::broadcast::Producer, catalog: &super::Producer, name: &str) -> Video {
	try_video(broadcast, catalog, name, vp8()).unwrap()
}

/// Write one keyframe at `at`, lasting `duration` when known.
fn write(track: &mut Video, at: u64, duration: Option<u64>) {
	track
		.write(Frame {
			timestamp: ms(at),
			duration: duration.map(ms),
			decode: None,
			payload: bytes::Bytes::from_static(b"frame"),
			keyframe: true,
		})
		.unwrap();
}

/// Publish `name` over `[at, at + 10)` ms and finish it.
fn finished(broadcast: &moq_net::broadcast::Producer, catalog: &super::Producer, name: &str, at: u64) {
	let mut track = video(broadcast, catalog, name);
	write(&mut track, at, Some(10));
	drop(track.finish().unwrap());
}

fn listed(catalog: &super::Producer) -> Vec<String> {
	catalog.snapshot().video.renditions.into_keys().collect()
}

fn window(catalog: &super::Producer, name: &str) -> (Option<u64>, Option<u64>) {
	let config = catalog.snapshot().video.renditions[name].clone();
	(config.start, config.end)
}

#[test]
fn a_clean_finish_lists_the_window_and_serves_the_track() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let mut track = video(&broadcast, &catalog, "v");
	write(&mut track, 1_000, None);
	write(&mut track, 1_040, Some(40));
	drop(track.finish().unwrap());

	assert_eq!(window(&catalog, "v"), (Some(1_000), Some(1_080)));
	broadcast.consume().track("v").expect("still served");
}

#[test]
fn a_track_that_did_not_finish_leaves() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);

	let mut dropped = video(&broadcast, &catalog, "dropped");
	write(&mut dropped, 0, Some(10));
	drop(dropped);
	assert!(listed(&catalog).is_empty());

	let mut failed = video(&broadcast, &catalog, "failed");
	write(&mut failed, 0, Some(10));
	failed.fail();
	assert!(listed(&catalog).is_empty());

	// Nothing says how long the last frame lasts.
	let mut unknown = video(&broadcast, &catalog, "unknown");
	write(&mut unknown, 0, None);
	drop(unknown.finish().unwrap());
	assert!(listed(&catalog).is_empty());
}

/// Finishing a rendition that never published a config releases its reservation and track name
/// without returning a hold that could keep an unpublished gate armed.
#[test]
fn an_unpublished_finish_returns_no_hold() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let track = broadcast
		.create_track(
			"unpublished",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let reserved = catalog.reserve();
	let producer = reserved
		.video(track, super::hang::Wire::legacy(Kind::Video), None)
		.unwrap();
	drop(reserved);
	let finished = producer.finish().unwrap();
	assert!(finished.hold.is_none());
	drop(finished);
	assert!(!catalog.snapshot().video.renditions.contains_key("unpublished"));
}

#[test]
fn a_declared_end_stands() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let mut config = vp8();
	config.end = Some(500);
	let mut track = try_video(&broadcast, &catalog, "v", config).unwrap();
	write(&mut track, 0, Some(900));
	drop(track.finish().unwrap());
	assert_eq!(window(&catalog, "v"), (Some(0), Some(500)));
}

/// The media it wrote past its declared end doesn't hold it in the history.
#[test]
fn the_cutoff_counts_from_the_declared_end() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(Some(MAX_AGE));
	let mut config = vp8();
	config.end = Some(500);
	let mut track = try_video(&broadcast, &catalog, "cut", config).unwrap();
	write(&mut track, 0, Some(10_000));
	drop(track.finish().unwrap());
	finished(&broadcast, &catalog, "whole", 9_990);

	let mut live = video(&broadcast, &catalog, "live");
	write(&mut live, 30_500, Some(10));
	write(&mut live, 30_510, Some(10));
	assert_eq!(listed(&catalog), ["live", "whole"]);
}

/// Data alone moves the media timeline on.
#[test]
fn data_writes_reach_the_cutoff() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(Some(MAX_AGE));
	let track = |name: &str| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		broadcast.create_track(name, info).unwrap()
	};
	let mut log = catalog
		.json_stream::<u32>(track("log"), JsonConfig::new(Mode::Stream))
		.unwrap();
	let mut state = catalog
		.json_snapshot::<u32>(track("state"), JsonConfig::new(Mode::Snapshot))
		.unwrap();
	finished(&broadcast, &catalog, "a", 0);
	log.append(&1, ms(30_009)).unwrap();
	assert_eq!(listed(&catalog), ["a"]);
	log.append(&2, ms(30_010)).unwrap();
	assert!(listed(&catalog).is_empty());

	finished(&broadcast, &catalog, "b", 30_000);
	state.update(&1, ms(60_010)).unwrap();
	assert!(listed(&catalog).is_empty());
}

/// A rendition too large to list even without the history leaves the history alone.
#[test]
fn a_refused_rendition_evicts_nothing() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let sized = |bytes: usize| {
		let mut config = vp8();
		// Hex doubles it.
		config.description = Some(vec![0xab; bytes].into());
		config
	};
	let third = super::producer::MAX_BYTES / 6;
	let _live = try_video(&broadcast, &catalog, "live", sized(third)).unwrap();
	finished(&broadcast, &catalog, "old", 0);
	assert!(try_video(&broadcast, &catalog, "large", sized(third * 5 / 2)).is_err());
	assert_eq!(listed(&catalog), ["live", "old"]);
}

#[test]
fn a_data_track_finishes_where_its_caller_says() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let track = |name: &str| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		broadcast.create_track(name, info).unwrap()
	};
	let mut told = catalog
		.json_stream::<u32>(track("told"), JsonConfig::new(Mode::Stream))
		.unwrap();
	told.append(&1, ms(100)).unwrap();
	told.append(&2, ms(200)).unwrap();
	told.finish(ms(250)).unwrap();

	let mut untold = catalog
		.json_snapshot::<u32>(track("untold"), JsonConfig::new(Mode::Snapshot))
		.unwrap();
	untold.update(&1, ms(100)).unwrap();
	untold.finish(None).unwrap();

	let tracks = catalog.snapshot().json.tracks;
	assert_eq!(tracks.keys().collect::<Vec<_>>(), ["told"]);
	assert_eq!((tracks["told"].start, tracks["told"].end), (Some(100), Some(250)));
}

#[test]
fn a_name_is_free_once_live_media_passes_the_cutoff() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(Some(MAX_AGE));
	finished(&broadcast, &catalog, "old", 0);
	let mut live = video(&broadcast, &catalog, "live");
	write(&mut live, 30_009, None);
	write(&mut live, 30_010, None);
	assert_eq!(listed(&catalog), ["live", "old"]);
	assert!(
		try_video(&broadcast, &catalog, "old", vp8()).is_err(),
		"the name is taken"
	);

	// Closing the group that reached it.
	write(&mut live, 30_020, None);
	assert_eq!(listed(&catalog), ["live"]);
	video(&broadcast, &catalog, "old");
}

#[tokio::test(start_paused = true)]
async fn wall_time_reaches_the_cutoff_without_media() {
	let (broadcast, catalog) = producer(Some(MAX_AGE));
	finished(&broadcast, &catalog, "old", 0);
	kio::clock::sleep(MAX_AGE).await;
	assert_eq!(listed(&catalog), ["old"], "nothing happened since");
	let _next = video(&broadcast, &catalog, "next");
	assert_eq!(listed(&catalog), ["next"]);
}

#[test]
fn the_oldest_leaves_past_the_count() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	for index in 0..MAX_RETAINED + 2 {
		finished(&broadcast, &catalog, &format!("v{index:02}"), index as u64 * 10);
	}
	let listed = listed(&catalog);
	assert_eq!(listed.len(), MAX_RETAINED);
	assert_eq!(listed[0], "v02");
}

/// History never refuses a live rendition a place: neither its count nor its size.
#[test]
fn finished_renditions_make_way_for_live_ones() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	for index in 0..MAX_RETAINED {
		finished(&broadcast, &catalog, &format!("a{index:02}"), index as u64 * 10);
	}
	let live: Vec<_> = (0..super::MAX_RENDITIONS)
		.map(|index| video(&broadcast, &catalog, &format!("b{index}")))
		.collect();
	assert_eq!(live.len(), super::MAX_RENDITIONS);
	assert!(listed(&catalog).iter().all(|name| name.starts_with('b')));

	let (broadcast, catalog) = producer(None);
	let mut large = vp8();
	// Hex doubles it, so two don't fit.
	large.description = Some(vec![0xab; super::producer::MAX_BYTES / 3].into());
	let mut old = try_video(&broadcast, &catalog, "old", large.clone()).unwrap();
	write(&mut old, 0, Some(10));
	drop(old.finish().unwrap());
	let _new = try_video(&broadcast, &catalog, "new", large).unwrap();
	assert_eq!(listed(&catalog), ["new"]);
}

/// A late reader of a catalog with no windows finds the last tracks, until live ones replace them.
#[test]
fn msf_lists_a_finished_track_until_a_live_one_replaces_it() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer(None);
	let msf = |catalog: &super::Producer| -> Vec<String> {
		let msf = super::to_msf(&catalog.snapshot(), &moq_net::Path::empty(), &|_, _| true);
		msf.tracks.into_iter().map(|track| track.name).collect()
	};
	finished(&broadcast, &catalog, "old", 0);
	assert_eq!(msf(&catalog), ["old"]);
	let _live = video(&broadcast, &catalog, "live");
	assert_eq!(msf(&catalog), ["live"]);
}

/// One demuxer can finish both a timed track and a track without an end. Even if the
/// timed one is already evicted by catalog history, only the unknown end needs parking.
#[tokio::test(start_paused = true)]
async fn a_mixed_container_hands_off_only_unknown_ends() {
	let (broadcast, catalog) = producer(Some(MAX_AGE));
	let reserved = catalog.reserve();
	let finish = |name: &str, duration| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = broadcast.create_track(name, info).unwrap();
		let wire = super::hang::Wire::legacy(Kind::Video);
		let mut track = reserved.video(track, wire, vp8()).unwrap();
		write(&mut track, 0, duration);
		track.finish().unwrap()
	};
	let known = finish("known", Some(10));
	let mut unknown = finish("unknown", None);
	drop(reserved);
	let mut timed = known.demand();
	let mut untimed = unknown.demand();
	finished(&broadcast, &catalog, "later", 31_000);
	assert_eq!(listed(&catalog), ["later", "unknown"]);
	let kept = unknown.hold.take();
	drop(known);
	drop(unknown);
	assert!(kept.is_some());
	assert!(timed.wanted_changed().await.is_err());
	assert!(untimed.wanted_changed().await.is_ok());
	drop(kept);
	assert!(untimed.wanted_changed().await.is_err());
	assert_eq!(listed(&catalog), ["later"]);
}

/// How a source left its last group before finishing.
#[derive(Clone, Copy, Debug)]
enum Last {
	/// The group is still open.
	Open,
	/// Closed without an end.
	Cut,
	/// Closed for a break in the timeline.
	Discontinuity,
}

const LASTS: [Last; 3] = [Last::Open, Last::Cut, Last::Discontinuity];

fn leave(track: &mut Video, last: Last) {
	match last {
		Last::Open => Ok(()),
		Last::Cut => track.cut(None),
		Last::Discontinuity => track.discontinuity(),
	}
	.unwrap();
}

fn refused<T>(result: crate::Result<T>) -> bool {
	matches!(result, Err(crate::Error::InvalidEnd(_)))
}

/// Frames of unknown duration end where the caller says, whether or not a group is still open. An
/// end no later than the last frame would list media outside the window, so it drops the track.
#[tokio::test(start_paused = true)]
async fn an_explicit_end_has_to_pass_the_last_frame() {
	for last in LASTS {
		for end in [900, 1_000, 1_039, 1_040] {
			let (broadcast, catalog) = producer(None);
			let mut track = video(&broadcast, &catalog, "v");
			let mut reader = broadcast.consume().track("v").unwrap().subscribe(None).await.unwrap();
			write(&mut track, 1_000, None);
			write(&mut track, 1_040, None);
			leave(&mut track, last);
			assert!(refused(track.finish_at(Some(ms(end)))), "{last:?} at {end}");
			assert!(listed(&catalog).is_empty(), "{last:?} at {end}");
			let err = loop {
				match reader.recv_group().await {
					Ok(Some(_)) => {}
					Ok(None) => panic!("{last:?} at {end}: a refused track read as complete"),
					Err(err) => break err,
				}
			};
			assert!(matches!(err, moq_net::Error::Dropped), "{last:?} at {end}: {err}");
		}

		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		write(&mut track, 1_000, None);
		write(&mut track, 1_040, None);
		leave(&mut track, last);
		assert!(track.finish_at(Some(ms(1_041))).unwrap().hold.is_none(), "{last:?}");
		assert_eq!(window(&catalog, "v"), (Some(1_000), Some(1_041)), "{last:?}");
		broadcast.consume().track("v").expect("history serves it");
	}
}

/// Without an end nothing guesses one, however steady the cadence.
#[test]
fn an_omitted_end_stays_unknown() {
	let _clock = crate::clock::mock();
	for last in LASTS {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		for index in 0..5 {
			write(&mut track, index * 40, None);
		}
		leave(&mut track, last);
		let hold = track.finish_at(None).unwrap().hold;
		assert!(hold.is_some(), "{last:?}");
		assert_eq!(window(&catalog, "v").1, None, "{last:?}");
	}
}

/// A duration, or a cut past the last frame, already ends the media, so the finish may repeat that
/// end or omit it, but not take it back.
#[test]
fn a_declared_reach_accepts_its_own_end() {
	let _clock = crate::clock::mock();
	for by_cut in [false, true] {
		for (end, accepted) in [
			(None, true),
			(Some(1_040), true),
			(Some(1_050), true),
			(Some(1_039), false),
		] {
			let (broadcast, catalog) = producer(None);
			let mut track = video(&broadcast, &catalog, "v");
			write(&mut track, 1_000, (!by_cut).then_some(40));
			if by_cut {
				track.cut(Some(ms(1_040))).unwrap();
			}
			let finished = track.finish_at(end.map(ms));
			if !accepted {
				assert!(refused(finished), "{by_cut} {end:?}");
				assert!(listed(&catalog).is_empty(), "{by_cut} {end:?}");
				continue;
			}
			assert!(finished.unwrap().hold.is_none(), "{by_cut} {end:?}");
			assert_eq!(window(&catalog, "v"), (Some(1_000), Some(end.unwrap_or(1_040))));
		}
	}
}

/// A cut right at the newest frame's start closes the group but doesn't say how long that frame
/// lasts, so the track's end is still unknown.
#[test]
fn a_cut_at_the_last_frame_leaves_the_end_unknown() {
	let _clock = crate::clock::mock();
	let cut = || {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		write(&mut track, 1_000, None);
		track.cut(Some(ms(1_000))).unwrap();
		(broadcast, catalog, track)
	};
	let (_broadcast, catalog, track) = cut();
	let hold = track.finish_at(None).unwrap().hold;
	assert!(hold.is_some());
	assert_eq!(window(&catalog, "v").1, None);

	let (_broadcast, catalog, track) = cut();
	assert!(refused(track.finish_at(Some(ms(1_000)))));
	assert!(listed(&catalog).is_empty());

	let (_broadcast, catalog, track) = cut();
	assert!(track.finish_at(Some(ms(1_001))).unwrap().hold.is_none());
	assert_eq!(window(&catalog, "v"), (Some(1_000), Some(1_001)));
}

/// A keyframe moved past the group before it counts where it was published, though its source
/// timestamp is lower.
#[test]
fn an_explicit_end_has_to_pass_a_moved_keyframe() {
	let _clock = crate::clock::mock();
	for (end, accepted) in [(1_095, false), (1_100, false), (1_101, true)] {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		write(&mut track, 1_000, None);
		track.cut(Some(ms(1_100))).unwrap();
		// Published at 1100 ms, where the cut ended the group before it.
		write(&mut track, 1_090, None);
		match accepted {
			true => {
				assert!(track.finish_at(Some(ms(end))).unwrap().hold.is_none());
				assert_eq!(window(&catalog, "v"), (Some(1_000), Some(end)));
			}
			false => assert!(refused(track.finish_at(Some(ms(end)))), "{end}"),
		}
	}
}

/// Frames still buffered are media too: an end inside them is refused rather than flushed past.
#[test]
fn an_explicit_end_has_to_pass_buffered_frames() {
	let _clock = crate::clock::mock();
	for (end, accepted) in [(1_020, false), (1_040, false), (1_080, true)] {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v").with_buffer(Duration::from_secs(1));
		write(&mut track, 1_000, None);
		write(&mut track, 1_040, None);
		match accepted {
			true => {
				assert!(track.finish_at(Some(ms(end))).unwrap().hold.is_none());
				assert_eq!(window(&catalog, "v"), (Some(1_000), Some(end)));
			}
			false => assert!(refused(track.finish_at(Some(ms(end)))), "{end}"),
		}
	}
}

/// An unscaled end has no time to compare on a timed track, even one with no frames.
#[test]
fn an_unscaled_end_is_refused() {
	let _clock = crate::clock::mock();
	for frames in [0, 1] {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		for at in 0..frames {
			write(&mut track, at, None);
		}
		assert!(refused(track.finish_at(Some(Timestamp::unscaled(u64::MAX >> 3)))));
		assert!(listed(&catalog).is_empty());
	}
}

/// A track that ended with no frames has nothing for history to serve, so its entry and its name
/// go at once, however long the caller keeps the finished handle. Without an end it stays parked.
#[test]
fn an_empty_track_with_an_end_leaves_at_once() {
	let _clock = crate::clock::mock();
	for last in LASTS {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		assert_eq!(listed(&catalog), ["v"]);
		leave(&mut track, last);
		let finished = track.finish_at(Some(ms(1_000))).unwrap();
		assert!(finished.hold.is_none(), "{last:?}");
		assert!(listed(&catalog).is_empty(), "{last:?}");
		let _again = video(&broadcast, &catalog, "v");
		drop(finished);
		assert_eq!(listed(&catalog), ["v"], "{last:?}: the old handle took the new entry");
	}

	let (broadcast, catalog) = producer(None);
	let finished = video(&broadcast, &catalog, "v").finish_at(None).unwrap();
	assert!(finished.hold.is_some());
	assert_eq!(listed(&catalog), ["v"]);
	assert!(try_video(&broadcast, &catalog, "v", vp8()).is_err());
}

/// A duration counts whole when its scale differs from its timestamp's: 1/3 s + 1/2 s ends at 5/6 s,
/// not at the 2/3 s that thirds would round it down to.
#[test]
fn an_explicit_end_covers_a_duration_at_another_scale() {
	let _clock = crate::clock::mock();
	let seconds = |value, scale| Timestamp::from_scale(value, scale).unwrap();
	for (end, accepted) in [(seconds(2, 3), false), (seconds(5, 6), true)] {
		let (broadcast, catalog) = producer(None);
		let mut track = video(&broadcast, &catalog, "v");
		track
			.write(Frame {
				timestamp: seconds(1, 3),
				duration: Some(seconds(1, 2)),
				decode: None,
				payload: bytes::Bytes::from_static(b"frame"),
				keyframe: true,
			})
			.unwrap();
		let result = track.finish_at(Some(end));
		if accepted {
			assert!(result.unwrap().hold.is_none());
			assert_eq!(window(&catalog, "v"), (Some(333), Some(834)));
		} else {
			assert!(refused(result));
			assert!(listed(&catalog).is_empty());
		}
	}
}

/// Check `finish_at` against the rule stated over the whole history rather than the furthest point:
/// the end is after every frame of unknown duration, and at or after every end a duration or a cut
/// declared. Each step is the gap before a frame, its duration, and how far past its start a cut
/// ends its group.
fn check_finish_at(
	steps: Vec<(u64, Option<u64>, Option<u64>)>,
	last: Last,
	offset: i64,
) -> proptest::test_runner::TestCaseResult {
	use proptest::prelude::*;

	let (broadcast, catalog) = producer(None);
	let mut track = video(&broadcast, &catalog, "v");
	let (mut at, mut starts, mut ends) = (1_000, Vec::new(), Vec::new());
	let mut keyframe = true;
	for (gap, duration, cut) in steps {
		// At or past the last cut, so no keyframe moves and the oracle needs no published times.
		at = (at + gap).max(ends.iter().copied().max().unwrap_or(0));
		track
			.write(Frame {
				timestamp: ms(at),
				duration: duration.map(ms),
				decode: None,
				payload: bytes::Bytes::from_static(b"frame"),
				keyframe,
			})
			.unwrap();
		keyframe = false;
		match duration {
			Some(duration) => ends.push(at + duration),
			None => starts.push(at),
		}
		if let Some(cut) = cut {
			track.cut(Some(ms(at + cut))).unwrap();
			ends.push(at + cut);
			keyframe = true;
		}
	}
	leave(&mut track, last);

	let known = ends.iter().max().copied();
	let furthest = known.max(starts.iter().max().copied()).unwrap();
	let end = furthest.saturating_add_signed(offset);
	let valid = starts.iter().all(|start| *start < end) && ends.iter().all(|known| *known <= end);
	let result = track.finish_at(Some(ms(end)));
	if valid {
		prop_assert!(result.unwrap().hold.is_none());
		prop_assert_eq!(window(&catalog, "v").1, Some(end));
	} else {
		prop_assert!(refused(result), "{} was accepted past {:?} {:?}", end, starts, ends);
		prop_assert!(listed(&catalog).is_empty());
	}
	Ok(())
}

#[test]
fn an_explicit_end_agrees_with_the_whole_history() {
	use proptest::prelude::*;

	let _clock = crate::clock::mock();
	let step = (
		1..50u64,
		proptest::option::of(1..60u64),
		proptest::option::weighted(0.3, 0..60u64),
	);
	let last = prop_oneof![Just(Last::Open), Just(Last::Cut), Just(Last::Discontinuity)];
	proptest!(|(steps in proptest::collection::vec(step, 1..8), last in last, offset in -3..4i64)| {
		check_finish_at(steps, last, offset)?;
	});
}
