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
