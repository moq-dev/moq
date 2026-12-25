//! Tests for an MP4 recording that replays the catalog's history.

use std::time::Duration;

use super::Export;
use super::tests::{atoms, moov, samples};
use crate::container::Delay;
use crate::container::test_util::{Moving, Recording, SPS, Track};

const V: u8 = 0xa1;
const W: u8 = 0xb1;
const A: u8 = 0xc1;

/// Record `recording` whole, returning the finished file's tracks by id: each one's handler and its
/// samples' marks, as `(mark, count)` runs.
async fn record(recording: &Recording) -> Vec<(String, Vec<(u8, usize)>)> {
	let mut export =
		Export::new(recording.source().await, recording.history().await).with_delay(Delay::default().with_max(None));
	let mut file = Vec::new();
	loop {
		let next = kio::clock::timeout(Duration::from_millis(1), export.next()).await;
		match next.expect("the recording stalled").expect("the recording failed") {
			Some(data) => file.extend_from_slice(&data),
			None => break,
		}
	}
	let finish = export.finish(&[]).unwrap().expect("something was written");
	finish.write_to(&mut file).unwrap();

	let mut traks = moov(atoms(&file)).trak;
	traks.sort_by_key(|trak| trak.tkhd.track_id);
	(traks.iter())
		.map(|trak| {
			let mut marks: Vec<(u8, usize)> = Vec::new();
			for sample in samples(&file, trak) {
				let mark = *sample.last().unwrap();
				match marks.last_mut() {
					Some((last, count)) if *last == mark => *count += 1,
					_ => marks.push((mark, 1)),
				}
			}
			(trak.mdia.hdlr.handler.to_string(), marks)
		})
		.collect()
}

fn finish<const N: usize>(tracks: [Track; N]) -> [impl Sized; N] {
	tracks.map(|track| track.finish().unwrap())
}

/// A rendition that moves to a track with another codec config, as a publisher restarting its encoder
/// under `<id>/<n>` does, is recorded as a second track instead of failing, as is one of a new name.
/// Neither loses its first group to a catalog that changes a little late.
#[tokio::test(start_paused = true)]
async fn an_incompatible_replacement_records_a_second_track() {
	for (name, until, swap) in [("v", 3_000, 2_000), ("v", 2_000, 2_008), ("w", 2_000, 2_008)] {
		let mut recording = Recording::new();
		let (mut old, mut new) = (recording.video("v/0"), recording.video("v/1"));
		recording.at(0, |catalog| {
			let config = Recording::video_config("v/0", SPS);
			catalog.video.renditions.insert("v".into(), config);
		});
		Recording::film(&mut old, 0..until, V);
		Recording::film(&mut new, 0..5_000, W);
		recording.at(swap, |catalog| {
			catalog.video.renditions.clear();
			let config = Recording::video_config("v/1", Moving::MAIN_SPS);
			catalog.video.renditions.insert(name.into(), config);
		});
		let _tracks = finish([old, new]);
		recording.catalog.finish().unwrap();

		assert_eq!(
			record(&recording).await,
			[("vide".into(), vec![(V, 20)]), ("vide".into(), vec![(W, 30)])],
			"to {name} at {swap}"
		);
	}
}

/// Tracks that come and go are each recorded for as long as the catalog listed them.
#[tokio::test(start_paused = true)]
async fn tracks_are_recorded_while_listed() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("v"), recording.video("w"));
	let mut audio = recording.audio("a");
	Recording::film(&mut old, 0..6_000, V);
	Recording::film(&mut new, 0..6_000, W);
	Recording::speak(&mut audio, 0..6_000, A);
	recording.at(0, |catalog| {
		let config = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), config);
	});
	recording.at(1_000, |catalog| {
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	recording.at(2_500, |catalog| {
		catalog.audio.renditions.clear();
	});
	recording.at(4_000, |catalog| {
		catalog.video.renditions.clear();
		let config = Recording::video_config("w", SPS);
		catalog.video.renditions.insert("w".into(), config);
	});
	let _tracks = finish([old, new, audio]);
	recording.catalog.finish().unwrap();

	let recorded = record(&recording).await;
	let total = |mark: u8| -> usize {
		(recorded.iter().flat_map(|(_, marks)| marks))
			.filter(|(found, _)| *found == mark)
			.map(|(_, count)| count)
			.sum()
	};
	assert_eq!((total(V), total(A), total(W)), (40, 75, 20), "{recorded:?}");
}

/// A rendition name that leaves and later returns as the other medium opens a new MP4 track instead
/// of failing `TrackChanged`.
#[tokio::test(start_paused = true)]
async fn a_departed_rendition_returning_as_the_other_medium_opens_a_new_track() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	Recording::film(&mut video, 0..2_000, V);
	Recording::speak(&mut audio, 4_000..6_000, A);
	recording.at(0, |catalog| {
		catalog
			.video
			.renditions
			.insert("main".into(), Recording::video_config("v", SPS));
	});
	recording.at(2_000, |catalog| {
		catalog.video.renditions.clear();
	});
	recording.at(4_000, |catalog| {
		catalog
			.audio
			.renditions
			.insert("main".into(), Recording::audio_config("a"));
	});
	let _tracks = finish([video, audio]);
	recording.catalog.finish().unwrap();

	assert_eq!(
		record(&recording).await,
		[("vide".into(), vec![(V, 20)]), ("soun".into(), vec![(A, 100)])]
	);
}

/// A track removed without ever getting a group, though left open, doesn't hold up the audio beside it.
#[tokio::test(start_paused = true)]
async fn an_open_track_never_written_stalls_no_recording() {
	for relayed in [false, true] {
		for listed in [1, 1_000] {
			for described in [true, false] {
				let mut recording = Recording::new();
				if relayed {
					recording.relay().await;
				}
				let (_video, mut audio) = (recording.video("v"), recording.audio("a"));
				recording.at(0, |catalog| {
					let config = Recording::audio_config("a");
					catalog.audio.renditions.insert("a".into(), config);
				});
				recording.at(listed, |catalog| {
					let mut config = Recording::video_config("v", SPS);
					if !described {
						(config.description, config.coded_width, config.coded_height) = (None, None, None);
					}
					catalog.video.renditions.insert("v".into(), config);
				});
				// Another rendition comes in between, whose track is never written either.
				let _other = recording.video("w");
				recording.at(1_500, |catalog| {
					let config = Recording::video_config("w", SPS);
					catalog.video.renditions.insert("w".into(), config);
				});
				recording.at(2_000, |catalog| catalog.video.renditions.clear());
				Recording::speak(&mut audio, 0..4_000, A);
				let _audio = audio.finish().unwrap();
				recording.catalog.finish().unwrap();

				let recorded = record(&recording).await;
				let written: Vec<_> = (recorded.iter()).filter(|(_, marks)| !marks.is_empty()).collect();
				assert_eq!(
					written,
					[&("soun".to_string(), vec![(A, 200)])],
					"relayed {relayed}, listed at {listed}, described {described}"
				);
			}
		}
	}
}
