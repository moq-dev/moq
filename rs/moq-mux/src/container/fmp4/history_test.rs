//! Tests for an fMP4 export that replays the catalog's history.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::Bytes;
use mp4_atom::DecodeMaybe;

use super::{Error, Export};
use crate::container::export::Delay;
use crate::container::test_util::{Moving, Recording, SPS, Track, runs};

/// The runs of samples each track holds, by track id: see [`runs`].
type Tracks = BTreeMap<u32, Vec<(u8, u64, u64)>>;

const V: u8 = 0xa1;
const W: u8 = 0xb1;
const A: u8 = 0xc1;
const B: u8 = 0xd1;

/// Everything `export` writes without waiting for more input: the init and the fragments.
struct Written {
	init: Bytes,
	fragments: Vec<Bytes>,
}

impl Written {
	async fn read(export: &mut Export<crate::catalog::Consumer>) -> Self {
		let mut written = Self {
			init: Bytes::new(),
			fragments: Vec::new(),
		};
		assert!(written.extend(export).await.is_ok(), "the export failed");
		written
	}

	/// Read on, returning the error the export failed with.
	async fn extend(&mut self, export: &mut Export<crate::catalog::Consumer>) -> Result<(), crate::Error> {
		while let Ok(next) = kio::clock::timeout(Duration::from_millis(1), export.next_chunk()).await {
			match next? {
				Some(super::Chunk::Init(init)) => self.init = init,
				Some(super::Chunk::Fragment(fragment)) => self.fragments.push(fragment.data),
				None => break,
			}
		}
		Ok(())
	}

	/// The handler and timescale of every track the init declares, by id.
	fn declared(&self) -> BTreeMap<u32, (String, u64)> {
		let mut cursor = std::io::Cursor::new(self.init.as_ref());
		let mut declared = BTreeMap::new();
		while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
			let mp4_atom::Any::Moov(moov) = atom else { continue };
			for trak in &moov.trak {
				let handler = trak.mdia.hdlr.handler.to_string();
				declared.insert(trak.tkhd.track_id, (handler, trak.mdia.mdhd.timescale.into()));
			}
		}
		declared
	}

	fn tracks(&self) -> Tracks {
		let declared = self.declared();
		let mut samples: BTreeMap<u32, Vec<(u8, u64, u64)>> = BTreeMap::new();
		for fragment in &self.fragments {
			let id = super::first_traf(fragment).tfhd.track_id;
			let (handler, timescale) = &declared[&id];
			let kind = match handler.as_str() {
				"vide" => super::Kind::Video,
				_ => super::Kind::Audio,
			};
			let track = super::Track::new(moq_net::Timescale::new(*timescale).unwrap(), kind);
			for frame in super::decode(fragment.clone(), None, track).unwrap() {
				let millis = |time: moq_net::Timestamp| (time.as_micros().unwrap() as u64 + 500) / 1_000;
				let start = millis(frame.timestamp);
				let end = start + millis(frame.duration.expect("a sample duration"));
				samples
					.entry(id)
					.or_default()
					.push((*frame.payload.last().unwrap(), start, end));
			}
		}
		samples.into_iter().map(|(id, samples)| (id, runs(samples))).collect()
	}
}

/// Export `recording` from the start.
async fn export(recording: &Recording) -> Export<crate::catalog::Consumer> {
	Export::new(recording.source().await, recording.history().await).with_delay(Delay::Unbounded)
}

fn finish<const N: usize>(tracks: [Track; N]) -> [impl Sized; N] {
	tracks.map(|track| track.finish().unwrap())
}

/// A track removed partway is written up to there: audio to the packet, video through its open GOP,
/// each with its last sample's whole duration. The other goes on to the end.
#[tokio::test(start_paused = true)]
async fn a_removed_track_is_written_up_to_its_removal() {
	for (removed, video_end, audio_end) in [("a", 5_000, 2_500), ("v", 3_000, 5_000)] {
		let mut recording = Recording::new();
		let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
		recording.at(0, |catalog| {
			let video = Recording::video_config("v", SPS);
			catalog.video.renditions.insert("v".into(), video);
			let audio = Recording::audio_config("a");
			catalog.audio.renditions.insert("a".into(), audio);
		});
		// Both tracks go on past the removal, unlisted.
		Recording::film(&mut video, 0..5_000, V);
		Recording::speak(&mut audio, 0..5_000, A);
		recording.at(2_500, |catalog| {
			catalog.video.renditions.remove(removed);
			catalog.audio.renditions.remove(removed);
		});
		let _tracks = finish([video, audio]);
		recording.catalog.finish().unwrap();

		let written = Written::read(&mut export(&recording).await).await;
		assert_eq!(
			written.tracks(),
			Tracks::from([(1, vec![(V, 0, video_end)]), (2, vec![(A, 0, audio_end)])]),
			"without {removed}"
		);
	}
}

/// A rendition replaced partway is written up to the swap and its replacement from there, under one
/// declared track, whether it keeps its name or not. A GOP open at the swap is finished first.
#[tokio::test(start_paused = true)]
async fn a_replaced_track_goes_on_with_its_replacement() {
	for name in ["v", "w"] {
		for (swap, first) in [(3_000, 0), (3_000, 3_000), (2_500, 0), (2_001, 0)] {
			let mut recording = Recording::new();
			let (mut old, mut new) = (recording.video("old"), recording.video("new"));
			recording.at(0, |catalog| {
				let config = Recording::video_config("old", SPS);
				catalog.video.renditions.insert("v".into(), config);
			});
			Recording::film(&mut old, 0..3_000, V);
			Recording::film(&mut new, first..6_000, W);
			recording.at(swap, |catalog| {
				catalog.video.renditions.clear();
				let config = Recording::video_config("new", SPS);
				catalog.video.renditions.insert(name.into(), config);
			});
			let _tracks = finish([old, new]);
			recording.catalog.finish().unwrap();

			let written = Written::read(&mut export(&recording).await).await;
			assert_eq!(
				written.tracks(),
				Tracks::from([(1, vec![(V, 0, 3_000), (W, 3_000, 6_000)])]),
				"to {name} at {swap}, whose track starts at {first}"
			);
		}
	}
}

/// A track the catalog adds partway is declared up front and written from there, not from its own
/// start.
#[tokio::test(start_paused = true)]
async fn a_track_added_in_history_is_declared_up_front() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	recording.at(0, |catalog| {
		let config = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), config);
	});
	Recording::film(&mut video, 0..4_000, V);
	Recording::speak(&mut audio, 0..4_000, A);
	recording.at(2_000, |catalog| {
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	let _tracks = finish([video, audio]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks(),
		Tracks::from([(1, vec![(V, 0, 4_000)]), (2, vec![(A, 2_000, 4_000)])])
	);
}

/// A track that joins a live export after its init went out still fails it.
#[tokio::test(start_paused = true)]
async fn a_track_added_live_after_the_init_fails() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	recording.at(0, |catalog| {
		let config = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), config);
	});
	Recording::film(&mut video, 0..2_000, V);
	let mut export = export(&recording).await;
	let mut written = Written::read(&mut export).await;
	assert_eq!(written.declared().len(), 1);

	recording.at(2_000, |catalog| {
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	Recording::film(&mut video, 2_000..4_000, V);
	Recording::speak(&mut audio, 2_000..4_000, A);
	let err = written.extend(&mut export).await.unwrap_err();
	assert!(matches!(&err, crate::Error::Cmaf(Error::TrackAdded(..))), "{err:?}");
	assert_eq!(written.tracks(), Tracks::from([(1, vec![(V, 0, 1_000)])]));
}

/// A rendition replaced by one with another sample entry goes on under a track of its own, from the
/// first group the old one didn't reach even when the catalog changes a little late.
#[tokio::test(start_paused = true)]
async fn an_incompatible_replacement_in_history_is_declared_apart() {
	for name in ["v", "w"] {
		for swap in [2_000, 2_008] {
			let mut recording = Recording::new();
			let (mut old, mut new) = (recording.video("v/0"), recording.video("v/1"));
			recording.at(0, |catalog| {
				let config = Recording::video_config("v/0", SPS);
				catalog.video.renditions.insert("v".into(), config);
			});
			Recording::film(&mut old, 0..2_000, V);
			Recording::film(&mut new, 2_000..4_000, W);
			recording.at(swap, |catalog| {
				catalog.video.renditions.clear();
				let config = Recording::video_config("v/1", Moving::MAIN_SPS);
				catalog.video.renditions.insert(name.into(), config);
			});
			let _tracks = finish([old, new]);
			recording.catalog.finish().unwrap();

			let written = Written::read(&mut export(&recording).await).await;
			assert_eq!(
				written.tracks(),
				Tracks::from([(1, vec![(V, 0, 2_000)]), (2, vec![(W, 2_000, 4_000)])]),
				"to {name} at {swap}"
			);
		}
	}
}

/// Video doesn't run past the removal of audio into the snapshot after it.
#[tokio::test(start_paused = true)]
async fn each_snapshot_applies_in_turn() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("v"), recording.video("w"));
	let mut audio = recording.audio("a");
	recording.at(0, |catalog| {
		let video = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), video);
		let audio = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), audio);
	});
	Recording::film(&mut old, 0..6_000, V);
	Recording::film(&mut new, 0..6_000, W);
	Recording::speak(&mut audio, 0..6_000, A);
	recording.at(2_000, |catalog| {
		catalog.audio.renditions.clear();
	});
	recording.at(4_000, |catalog| {
		catalog.video.renditions.clear();
		let config = Recording::video_config("w", SPS);
		catalog.video.renditions.insert("w".into(), config);
	});
	let _tracks = finish([old, new, audio]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks(),
		Tracks::from([(1, vec![(V, 0, 4_000), (W, 4_000, 6_000)]), (2, vec![(A, 0, 2_000)])])
	);
}

/// What a track published while disabled isn't written.
#[tokio::test(start_paused = true)]
async fn a_disabled_interval_is_left_out() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	recording.at(0, |catalog| {
		let video = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), video);
		let audio = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), audio);
	});
	Recording::film(&mut video, 0..6_000, V);
	Recording::speak(&mut audio, 0..6_000, A);
	for (ms, enabled) in [(2_000, false), (4_000, true)] {
		recording.at(ms, |catalog| {
			catalog.video.renditions.get_mut("v").unwrap().enabled = enabled;
			catalog.audio.renditions.get_mut("a").unwrap().enabled = enabled;
		});
	}
	let _tracks = finish([video, audio]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks(),
		Tracks::from([
			(1, vec![(V, 0, 2_000), (V, 4_000, 6_000)]),
			(2, vec![(A, 0, 2_000), (A, 4_000, 6_000)])
		])
	);
}

/// A live track disabled where it stops, and left open, holds up neither the others nor its return,
/// and one that has published nothing for a while doesn't hold up a change to another.
#[tokio::test(start_paused = true)]
async fn an_idle_track_stalls_no_change() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	recording.at(0, |catalog| {
		let video = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), video);
		let audio = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), audio);
	});
	Recording::film(&mut video, 0..2_000, V);
	Recording::speak(&mut audio, 0..2_000, A);
	let mut export = export(&recording).await;
	let mut written = Written::read(&mut export).await;

	// Audio stops, its track left open.
	audio
		.cut(Some(moq_net::Timestamp::from_millis(2_000).unwrap()))
		.unwrap();
	let enable = |recording: &mut Recording, ms, enabled| {
		recording.at(ms, |catalog| {
			catalog.audio.renditions.get_mut("a").unwrap().enabled = enabled;
		});
	};
	enable(&mut recording, 2_010, false);
	Recording::film(&mut video, 2_000..4_000, V);
	written.extend(&mut export).await.unwrap();
	assert_eq!(
		written.tracks(),
		Tracks::from([(1, vec![(V, 0, 3_000)]), (2, vec![(A, 0, 2_000)])]),
		"video goes on, its last GOP still open"
	);

	// Video pauses while audio returns and leaves again.
	enable(&mut recording, 4_000, true);
	Recording::speak(&mut audio, 4_000..5_000, B);
	enable(&mut recording, 4_500, false);
	written.extend(&mut export).await.unwrap();
	assert_eq!(
		written.tracks()[&2],
		vec![(A, 0, 2_000), (B, 4_000, 4_500)],
		"audio follows the catalog without a video frame"
	);
}

/// A max delay applies each update as it arrives, however the catalog was read.
#[tokio::test(start_paused = true)]
async fn a_max_delay_applies_updates_on_arrival() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("v"), recording.video("w"));
	for (ms, name) in [(0, "v"), (2_000, "w")] {
		recording.at(ms, |catalog| {
			catalog.video.renditions.clear();
			let config = Recording::video_config(name, SPS);
			catalog.video.renditions.insert(name.into(), config);
		});
	}
	Recording::film(&mut old, 0..2_000, V);
	Recording::film(&mut new, 0..4_000, W);
	let _tracks = finish([old, new]);
	recording.catalog.finish().unwrap();

	let mut export = export(&recording)
		.await
		.with_delay(Delay::Fixed(Duration::from_secs(30)));
	let written = Written::read(&mut export).await;
	let marks: Vec<u8> = (written.tracks().values().flatten()).map(|(mark, ..)| *mark).collect();
	assert_eq!(marks, [W], "only the newest catalog is read");
}

/// Importing a file faster than it plays closes its tracks' windows at their own media times.
#[tokio::test(start_paused = true)]
async fn an_imported_track_finishes_at_its_media_time() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	recording.at(0, |catalog| {
		let config = Recording::video_config("v", SPS);
		catalog.video.renditions.insert("v".into(), config);
	});
	Recording::film(&mut video, 0..60_000, V);
	let _video = video.finish().unwrap();
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;

	for passthrough in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = super::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);
		import.decode(&written.init).unwrap();
		for fragment in &written.fragments {
			import.decode(fragment).unwrap();
		}
		drop(import.finish().unwrap());
		let snapshots = crate::container::test_util::snapshots(&consumer).await;
		assert_eq!(snapshots.last(), Some(&(59_901, 1)), "{passthrough}: {snapshots:?}");
		// The recording kept its last 30 s, from a keyframe.
		let snapshot = catalog.snapshot();
		let config = snapshot.video.renditions.values().next().unwrap();
		let micros = |at: Option<u64>| at.map(|at| at * 1_000_000 / u64::from(config.timescale));
		assert_eq!(
			(micros(config.start), micros(config.end)),
			(Some(29_000_000), Some(60_000_000)),
			"{passthrough}"
		);
	}
}

/// Holding a CMAF import's metadata-bearing finish does not pin a catalog-retained track past
/// history eviction. The track name becomes available while `finished` is still alive.
#[tokio::test(start_paused = true)]
async fn a_held_cmaf_finish_does_not_pin_catalog_eviction() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	recording.at(0, |catalog| {
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config("v", SPS));
	});
	Recording::film(&mut video, 0..60_000, V);
	let _video = video.finish().unwrap();
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let owner = broadcast.clone();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_max_age(Duration::from_secs(1)),
	)
	.unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve()).with_cmaf(true);
	import.decode(&written.init).unwrap();
	for fragment in &written.fragments {
		import.decode(fragment).unwrap();
	}
	let finished = import.finish().unwrap();
	assert!(finished.hold.is_none(), "the CMAF tracks have known ends");
	let name = catalog.snapshot().video.renditions.keys().next().unwrap().clone();
	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MICRO);
	assert!(owner.create_track(name.as_str(), info.clone()).is_none());

	let track = owner.create_track("evict", info.clone()).unwrap();
	let mut evict = catalog
		.reserve()
		.video(
			track,
			crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
			hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
		)
		.unwrap();
	evict
		.write(crate::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(62_000).unwrap(),
			decode: None,
			duration: Some(moq_net::Timestamp::from_millis(10).unwrap()),
			payload: Bytes::from_static(b"evict"),
			keyframe: true,
		})
		.unwrap();
	drop(evict.finish().unwrap());

	assert!(owner.create_track(name.as_str(), info).is_some());
	drop(finished);
}

/// A track added partway whose keyframe doesn't say how to declare it fails the export, as one
/// listed from the start does. One that held nothing by the time it was removed doesn't.
#[tokio::test(start_paused = true)]
async fn an_undescribed_track_in_history_fails() {
	for held in [true, false] {
		let mut recording = Recording::new();
		let (mut video, mut vague) = (recording.video("v"), recording.video("w"));
		recording.at(0, |catalog| {
			let config = Recording::video_config("v", SPS);
			catalog.video.renditions.insert("v".into(), config);
		});
		recording.at(1_000, |catalog| {
			let mut config = Recording::video_config("w", SPS);
			// Read as Annex-B, its keyframes carry no parameter sets to say how large they are.
			(config.description, config.coded_width, config.coded_height) = (None, None, None);
			catalog.video.renditions.insert("w".into(), config);
		});
		recording.at(2_000, |catalog| {
			catalog.video.renditions.remove("w");
		});
		Recording::film(&mut video, 0..3_000, V);
		if held {
			let at = moq_net::Timestamp::from_millis(1_000).unwrap();
			let frame = crate::container::Frame::new(at, Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, W]));
			vague.write(frame.with_keyframe(true)).unwrap();
		}
		let _tracks = finish([video, vague]);
		recording.catalog.finish().unwrap();

		let mut export = export(&recording).await;
		if held {
			let err = export.next().await.unwrap_err();
			assert!(
				matches!(&err, crate::Error::Cmaf(Error::TrackUndescribed(names)) if names == &["w"]),
				"{err:?}"
			);
		} else {
			let written = Written::read(&mut export).await;
			assert_eq!(written.tracks(), Tracks::from([(1, vec![(V, 0, 3_000)])]));
		}
	}
}

/// A catalog update that lands before a track's first keyframe doesn't keep that keyframe from saying
/// how to declare the track, whether or not the update touches it.
#[tokio::test(start_paused = true)]
async fn an_update_ahead_of_the_first_keyframe_waits_for_it() {
	for bitrate in [None, Some(1_000_000)] {
		let mut recording = Recording::new();
		let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
		let config = |bitrate| {
			let mut config = Recording::video_config("v", SPS);
			// Annex-B whose size only the keyframe's parameter sets say.
			(config.description, config.coded_width, config.coded_height) = (None, None, None);
			config.bitrate = bitrate;
			config
		};
		recording.at(0, |catalog| {
			catalog.video.renditions.insert("v".into(), config(None));
		});
		recording.at(50, |catalog| {
			catalog.video.renditions.insert("v".into(), config(bitrate));
			let audio = Recording::audio_config("a");
			catalog.audio.renditions.insert("a".into(), audio);
		});
		for index in 0..10 {
			let sps = crate::codec::h264::fixtures::SPS_ANAMORPHIC;
			let frame = crate::container::test_util::sps_frame(sps, 100_000 + index * 100_000, index == 0);
			video.write(frame).unwrap();
		}
		Recording::speak(&mut audio, 100..1_100, A);
		let _tracks = finish([video, audio]);
		recording.catalog.finish().unwrap();

		let written = Written::read(&mut export(&recording).await).await;
		let samples = |id: u32| {
			written.tracks()[&id]
				.iter()
				.map(|(_, start, end)| end - start)
				.sum::<u64>()
		};
		assert_eq!((samples(1), samples(2)), (1_000, 1_000), "{bitrate:?}");
	}
}

/// A replacement for a track that ended early starts with the group the change falls in, not with
/// what it published while the catalog still listed the other.
#[tokio::test(start_paused = true)]
async fn a_replacement_of_an_ended_track_starts_where_it_was_listed() {
	for (name, finished) in [("v", true), ("w", true), ("v", false), ("w", false)] {
		for (written_to, from) in [(2_000, 4_000), (0, 5_000)] {
			let mut recording = Recording::new();
			let (mut old, mut new) = (recording.video("old"), recording.video("new"));
			recording.at(0, |catalog| {
				let config = Recording::video_config("old", SPS);
				catalog.video.renditions.insert("v".into(), config);
			});
			Recording::film(&mut old, 0..written_to, V);
			Recording::film(&mut new, 0..7_000, W);
			recording.at(4_200, |catalog| {
				catalog.video.renditions.clear();
				let config = Recording::video_config("new", SPS);
				catalog.video.renditions.insert(name.into(), config);
			});
			let _old = old.finish().unwrap();
			let _new = match finished {
				true => (Some(new.finish().unwrap()), None),
				false => (None, Some(new)),
			};
			recording.catalog.finish().unwrap();

			let written = Written::read(&mut export(&recording).await).await;
			let starts: Vec<_> = (written.tracks().into_values().flatten())
				.map(|(mark, start, _)| (mark, start))
				.collect();
			let expected = [(V, 0), (W, from)];
			let expected = &expected[usize::from(written_to == 0)..];
			assert_eq!(starts, expected, "to {name} after {written_to}, finished: {finished}");
		}
	}
}

/// Audio replaced in the middle of a group goes on with the packet the old track was cut at.
#[tokio::test(start_paused = true)]
async fn replaced_audio_loses_no_packet() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.audio("a"), recording.audio("b"));
	Recording::speak(&mut old, 0..4_000, A);
	Recording::speak(&mut new, 0..4_000, B);
	recording.at(0, |catalog| {
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	recording.at(2_040, |catalog| {
		catalog.audio.renditions.clear();
		let mut config = Recording::audio_config("b");
		config.channel_count = 1;
		catalog.audio.renditions.insert("b".into(), config);
	});
	let _tracks = finish([old, new]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks(),
		Tracks::from([(1, vec![(A, 0, 2_040)]), (2, vec![(B, 2_040, 4_000)])])
	);
}

/// A rendition that moves goes on from where its own track got, not where one leaving beside it did.
#[tokio::test(start_paused = true)]
async fn a_move_ignores_how_far_another_track_got() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("v/0"), recording.video("v/1"));
	let mut other = recording.video("x");
	recording.at(0, |catalog| {
		for (name, track) in [("v", "v/0"), ("x", "x")] {
			let config = Recording::video_config(track, SPS);
			catalog.video.renditions.insert(name.into(), config);
		}
	});
	Recording::film(&mut old, 0..2_000, V);
	Recording::film(&mut other, 0..4_000, A);
	Recording::film(&mut new, 0..4_000, W);
	recording.at(2_500, |catalog| {
		catalog.video.renditions.clear();
		let config = Recording::video_config("v/1", Moving::MAIN_SPS);
		catalog.video.renditions.insert("v".into(), config);
	});
	let _tracks = finish([old, new, other]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks(),
		Tracks::from([
			(1, vec![(V, 0, 2_000)]),
			(2, vec![(A, 0, 3_000)]),
			(3, vec![(W, 2_000, 4_000)])
		])
	);
}

/// A live track disabled where it stops doesn't hold up the one still playing while another, still
/// listed, is silent.
#[tokio::test(start_paused = true)]
async fn a_silent_track_holds_up_no_other() {
	let mut recording = Recording::new();
	let (mut camera, mut screen) = (recording.video("camera"), recording.video("screen"));
	let mut audio = recording.audio("a");
	recording.at(0, |catalog| {
		for name in ["camera", "screen"] {
			let config = Recording::video_config(name, SPS);
			catalog.video.renditions.insert(name.into(), config);
		}
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	Recording::film(&mut camera, 0..2_000, V);
	Recording::film(&mut screen, 0..2_000, W);
	Recording::speak(&mut audio, 0..1_000, A);
	let mut export = export(&recording).await;
	let mut written = Written::read(&mut export).await;

	for track in [&mut camera, &mut audio] {
		track
			.cut(Some(moq_net::Timestamp::from_millis(2_000).unwrap()))
			.unwrap();
	}
	recording.at(2_010, |catalog| {
		catalog.video.renditions.get_mut("camera").unwrap().enabled = false;
	});
	Recording::film(&mut screen, 2_000..5_000, W);
	written.extend(&mut export).await.unwrap();
	let screen = written.tracks().into_values().find(|runs| runs[0].0 == W);
	assert_eq!(screen, Some(vec![(W, 0, 4_000)]), "its last GOP is still open");
}

/// A rendition with nothing to write until the catalog changes it is written from its first frame.
#[tokio::test(start_paused = true)]
async fn a_track_described_by_a_later_update_is_written() {
	let mut recording = Recording::new();
	let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
	recording.at(0, |catalog| {
		let config = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), config);
	});
	for (ms, framerate) in [(500, 10.0), (600, 20.0)] {
		recording.at(ms, |catalog| {
			let mut config = Recording::video_config("v", SPS);
			(config.description, config.coded_width, config.coded_height) = (None, None, None);
			config.framerate = Some(framerate);
			catalog.video.renditions.insert("v".into(), config);
		});
	}
	for index in 0..10 {
		let sps = crate::codec::h264::fixtures::SPS_ANAMORPHIC;
		let frame = crate::container::test_util::sps_frame(sps, 1_000_000 + index * 100_000, index == 0);
		video.write(frame).unwrap();
	}
	Recording::speak(&mut audio, 0..2_000, A);
	let _tracks = finish([video, audio]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(written.declared().len(), 2);
	let tracks = written.tracks();
	let video = tracks.values().find(|runs| runs[0].0 != A).expect("the video track");
	assert_eq!((video[0].1, video.last().unwrap().2), (1_000, 2_000));
}

/// The same goes for one that goes on under a track already declared, its own or a replaced one's.
#[tokio::test(start_paused = true)]
async fn a_track_described_by_a_later_update_continues_another() {
	for first in ["x", "v"] {
		continues_another(first).await;
	}
}

async fn continues_another(first: &str) {
	let sps = crate::codec::h264::fixtures::SPS_ANAMORPHIC;
	let config = |track, framerate| {
		let mut config = Recording::video_config(track, sps);
		(config.description, config.coded_width, config.coded_height) = (None, None, None);
		config.framerate = Some(framerate);
		config
	};
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("x"), recording.video("v"));
	recording.at(0, |catalog| {
		catalog.video.renditions.insert(first.into(), config("x", 10.0));
	});
	for (ms, framerate) in [(500, 10.0), (600, 20.0)] {
		recording.at(ms, |catalog| {
			catalog.video.renditions.clear();
			catalog.video.renditions.insert("v".into(), config("v", framerate));
		});
	}
	for index in 0..10u64 {
		let frame = |start| crate::container::test_util::sps_frame(sps, start + index * 100_000, index == 0);
		if index < 5 {
			old.write(frame(0)).unwrap();
		}
		new.write(frame(1_000_000)).unwrap();
	}
	let _tracks = finish([old, new]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	let tracks = written.tracks();
	let video: Vec<_> = tracks.values().flatten().collect();
	assert_eq!(video.last().expect("the video track").2, 2_000, "{first}: {tracks:?}");
}

/// An undescribed track that ends empty while a later catalog update keeps it and adds audio still
/// lets that update apply and write the audio.
#[tokio::test(start_paused = true)]
async fn an_empty_undescribed_track_does_not_drop_a_later_track() {
	let mut recording = Recording::new();
	let video = recording.video("v");
	let mut audio = recording.audio("a");
	let empty_video = || {
		let mut config = Recording::video_config("v", SPS);
		(config.description, config.coded_width, config.coded_height) = (None, None, None);
		config
	};
	recording.at(0, |catalog| {
		catalog.video.renditions.insert("v".into(), empty_video());
	});
	recording.at(2_000, |catalog| {
		catalog.video.renditions.insert("v".into(), empty_video());
		catalog
			.audio
			.renditions
			.insert("a".into(), Recording::audio_config("a"));
	});
	Recording::speak(&mut audio, 2_000..4_000, A);
	let _tracks = finish([video, audio]);
	recording.catalog.finish().unwrap();

	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(written.tracks(), Tracks::from([(2, vec![(A, 2_000, 4_000)])]));
}

/// Where a video track the publisher has yet to write is first listed.
#[derive(Clone, Copy, Debug)]
enum Silent {
	/// From the first snapshot.
	First,
	/// Partway through the history.
	Later,
}

/// List audio throughout and video "v" from where `silent` says, `described` or by its keyframes alone.
fn list_silent(recording: &mut Recording, silent: Silent, described: bool) {
	let mut config = Recording::video_config("v", SPS);
	if !described {
		(config.description, config.coded_width, config.coded_height) = (None, None, None);
	}
	recording.at(0, |catalog| {
		let audio = Recording::audio_config("a");
		catalog.audio.renditions.insert("a".into(), audio);
		if let Silent::First = silent {
			catalog.video.renditions.insert("v".into(), config.clone());
		}
	});
	if let Silent::Later = silent {
		recording.at(1_000, |catalog| {
			catalog.video.renditions.insert("v".into(), config);
		});
	}
}

/// A track listed and then removed or disabled without ever getting a group, though left open, doesn't
/// hold the audio beside it at the change, whether or not the change is there before the init.
#[tokio::test(start_paused = true)]
async fn an_open_track_never_written_stalls_no_change() {
	for relayed in [false, true] {
		for silent in [Silent::First, Silent::Later] {
			for (described, before_init, remove) in [
				(true, true, true),
				(true, true, false),
				(true, false, true),
				(true, false, false),
				// Nothing declares it but its keyframe, so the init waits for the change.
				(false, true, true),
				(false, true, false),
				(false, false, true),
			] {
				let case = format!(
					"{silent:?}, relayed {relayed}, described {described}, before {before_init}, remove {remove}"
				);
				let mut recording = Recording::new();
				if relayed {
					recording.relay().await;
				}
				let (_video, mut audio) = (recording.video("v"), recording.audio("a"));
				let leave = |recording: &mut Recording| {
					recording.at(2_000, |catalog| match remove {
						true => drop(catalog.video.renditions.remove("v")),
						false => catalog.video.renditions.get_mut("v").unwrap().enabled = false,
					});
				};
				list_silent(&mut recording, silent, described);
				Recording::speak(&mut audio, 0..2_000, A);
				if before_init {
					leave(&mut recording);
				}
				let mut export = export(&recording).await;
				let mut written = Written::read(&mut export).await;
				if !before_init {
					assert_eq!(!written.init.is_empty(), described, "{case}");
					leave(&mut recording);
				}
				Recording::speak(&mut audio, 2_000..4_000, A);
				if let Err(err) = written.extend(&mut export).await {
					panic!("{case}: {err:?}");
				}
				let tracks: Vec<_> = written.tracks().into_values().collect();
				// The last group is still open.
				assert_eq!(tracks, [[(A, 0, 3_900)]], "{case}");
			}
		}
	}
}

/// A track whose copy can't say yet whether it holds anything, as an archive's before it lists its store,
/// holds the change that removes it, so what the store holds is written.
#[tokio::test(start_paused = true)]
async fn a_track_yet_to_find_its_edge_holds_its_removal() {
	for silent in [Silent::First, Silent::Later] {
		for held in [true, false] {
			let mut recording = Recording::new();
			let (mut video, mut audio) = (recording.video("v"), recording.audio("a"));
			let requests = video.track().requests();
			requests.await_edge();
			list_silent(&mut recording, silent, true);
			recording.at(2_000, |catalog| {
				catalog.video.renditions.clear();
			});
			Recording::speak(&mut audio, 0..4_000, A);
			let mut export = export(&recording).await;
			let mut written = Written::read(&mut export).await;
			let ends = |written: &Written| {
				let tracks = written.tracks().into_values().flatten();
				tracks.map(|(mark, _, end)| (mark, end)).collect::<BTreeMap<_, _>>()
			};
			let end = ends(&written).get(&A).copied();
			assert!(
				end <= Some(2_000),
				"{silent:?}: audio went past the removal, to {end:?}"
			);

			if held {
				Recording::film(&mut video, 1_000..3_000, V);
			}
			requests.settle_edge();
			written.extend(&mut export).await.unwrap();
			let mut expected = BTreeMap::from([(A, 3_900)]);
			if held {
				expected.insert(V, 2_000);
			}
			assert_eq!(ends(&written), expected, "{silent:?}, held {held}");
		}
	}
}

/// Nor does one that returned from an earlier removal, still never written.
#[tokio::test(start_paused = true)]
async fn a_returned_track_never_written_stalls_no_change() {
	for relayed in [false, true] {
		for silent in [Silent::First, Silent::Later] {
			for live in [false, true] {
				let mut recording = Recording::new();
				if relayed {
					recording.relay().await;
				}
				let (_video, mut audio) = (recording.video("v"), recording.audio("a"));
				list_silent(&mut recording, silent, true);
				Recording::speak(&mut audio, 0..2_000, A);
				let mut export = export(&recording).await;
				let mut written = match live {
					true => Written::read(&mut export).await,
					false => Written {
						init: Bytes::new(),
						fragments: Vec::new(),
					},
				};
				for (ms, enabled) in [(2_000, false), (3_000, true), (4_000, false)] {
					recording.at(ms, |catalog| {
						catalog.video.renditions.get_mut("v").unwrap().enabled = enabled;
					});
					Recording::speak(&mut audio, ms..ms + 1_000, A);
					if live {
						written.extend(&mut export).await.unwrap();
					}
				}
				written.extend(&mut export).await.unwrap();
				let tracks: Vec<_> = written.tracks().into_values().collect();
				assert_eq!(tracks, [[(A, 0, 4_900)]], "{silent:?}, relayed {relayed}, live {live}");
			}
		}
	}
}

/// Nor does another update between its listing and its removal hold up the removal.
#[tokio::test(start_paused = true)]
async fn an_update_before_the_removal_of_a_track_never_written_stalls_nothing() {
	for relayed in [false, true] {
		for silent in [Silent::First, Silent::Later] {
			for described in [true, false] {
				for live in [false, true] {
					for touched in [false, true] {
						let mut recording = Recording::new();
						if relayed {
							recording.relay().await;
						}
						let (_video, mut audio) = (recording.video("v"), recording.audio("a"));
						list_silent(&mut recording, silent, described);
						Recording::speak(&mut audio, 0..2_000, A);
						let change = |recording: &mut Recording| {
							recording.at(1_500, |catalog| match touched {
								true => catalog.video.renditions.get_mut("v").unwrap().framerate = Some(20.0),
								false => {
									let config = Recording::video_config("w", SPS);
									catalog.video.renditions.insert("w".into(), config);
								}
							});
							recording.at(1_600, |catalog| {
								catalog.video.renditions.remove("w");
							});
							recording.at(2_000, |catalog| {
								catalog.video.renditions.remove("v");
							});
						};
						let _other = recording.video("w");
						if !live {
							change(&mut recording);
						}
						let mut export = export(&recording).await;
						let mut written = Written::read(&mut export).await;
						if live {
							change(&mut recording);
						}
						Recording::speak(&mut audio, 2_000..4_000, A);
						let result = written.extend(&mut export).await;
						let tracks: Vec<_> = written.tracks().into_values().collect();
						// A track added after the init fails the export.
						let added = live && described && !touched;
						if added {
							continue;
						}
						let case = format!(
							"{silent:?}, relayed {relayed}, described {described}, live {live}, touched {touched}"
						);
						assert!(result.is_ok(), "{case}: {result:?}");
						assert_eq!(tracks, [[(A, 0, 3_900)]], "{case}");
					}
				}
			}
		}
	}
}

fn captions(lang: &str) -> hang::catalog::TextConfig {
	let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
	config.container = hang::catalog::Container::Legacy;
	config.lang = Some(lang.into());
	config
}

#[tokio::test(start_paused = true)]
async fn captions_follow_leading_pictures_after_a_catalog_boundary() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	let mut text = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		let mut config = Recording::video_config("v", SPS);
		config.reorder = Some(1);
		catalog.video.renditions.insert("v".into(), config);
		catalog.text.renditions.insert("en".into(), captions("en"));
	});
	recording.at(500, |catalog| {
		catalog.video.renditions.get_mut("v").unwrap().framerate = Some(25.0);
	});
	Recording::film(&mut video, 1000..1100, V);
	Recording::film(&mut video, 960..1000, V);
	text.write(
		crate::container::Frame::new(
			Recording::ms(960),
			Bytes::from_static(b"WEBVTT\n\n00:00:00.960 --> 00:00:01.000\nA\n"),
		)
		.with_keyframe(true),
	)
	.unwrap();
	let _finished = finish([text, video]);
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(written.tracks()[&2], [(b'A', 960, 1000)]);
}

#[tokio::test(start_paused = true)]
async fn a_marker_cannot_settle_captions_past_removal() {
	let mut recording = Recording::new();
	let mut text = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		let mut config = captions("en");
		config.format = hang::catalog::TextFormat::Utf8;
		catalog.text.renditions.insert("en".into(), config);
	});
	recording.at(2000, |catalog| catalog.text.renditions.clear());
	text.write(crate::container::Frame::new(Recording::ms(1000), Bytes::from_static(b"A")).with_keyframe(true))
		.unwrap();
	text.cut(Some(Recording::ms(4000))).unwrap();
	text.discontinuity().unwrap();
	let _finished = finish([text]);
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(written.tracks()[&1], [(b'A', 1000, 2000)]);
}

#[tokio::test(start_paused = true)]
async fn a_relabel_in_history_preserves_a_cue_spanning_the_update() {
	let mut recording = Recording::new();
	let mut text = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		catalog.text.renditions.insert("en".into(), captions("en"));
	});
	recording.at(5000, |catalog| {
		catalog.text.renditions.get_mut("en").unwrap().label = Some("English CC".into());
	});
	text.write(
		crate::container::Frame::new(
			Recording::ms(0),
			Bytes::from_static(b"WEBVTT\n\n00:00:00.000 --> 00:00:10.000\nhello\n"),
		)
		.with_keyframe(true),
	)
	.unwrap();
	let _finished = finish([text]);
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(
		written.tracks().into_values().collect::<Vec<_>>(),
		[vec![(b'o', 0, 10_000)]]
	);
}

#[tokio::test(start_paused = true)]
async fn a_caption_relabel_before_the_first_keyframe_cannot_set_the_recording_origin() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	let mut text = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config("v", SPS));
		catalog.text.renditions.insert("en".into(), captions("en"));
	});
	recording.at(1000, |catalog| {
		catalog.text.renditions.get_mut("en").unwrap().label = Some("English CC".into());
	});
	text.write(
		crate::container::Frame::new(
			Recording::ms(2000),
			Bytes::from_static(
				b"WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nold\n\n00:00:04.000 --> 00:10:01.000\nstill\n",
			),
		)
		.with_keyframe(true),
	)
	.unwrap();
	Recording::film(&mut video, 600_000..601_000, V);
	let _finished = finish([text, video]);
	recording.catalog.finish().unwrap();
	let written = Written::read(&mut export(&recording).await).await;
	let tracks = written.tracks();
	assert_eq!(tracks.len(), 2);
	assert!(tracks.values().any(|runs| runs == &[(b'l', 600_000, 601_000)]));
}

#[tokio::test(start_paused = true)]
async fn a_caption_removed_behind_an_open_gop_keeps_both_intervals() {
	let mut recording = Recording::new();
	let mut video = recording.video("v");
	let mut text = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config("v", SPS));
		catalog.text.renditions.insert("en".into(), captions("en"));
	});
	recording.at(2500, |catalog| catalog.text.renditions.clear());
	Recording::film(&mut video, 0..500, V);
	video.cut(Some(Recording::ms(4000))).unwrap();
	for (ms, doc) in [
		(1000, "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nA\n"),
		(2000, "WEBVTT\n\n00:00:02.000 --> 00:00:05.000\nB\n"),
	] {
		text.write(
			crate::container::Frame::new(Recording::ms(ms), Bytes::from_static(doc.as_bytes())).with_keyframe(true),
		)
		.unwrap();
	}
	let written = Written::read(&mut export(&recording).await).await;
	assert_eq!(written.tracks()[&2], [(b'A', 1000, 2000), (b'B', 2000, 2500)]);
}

#[tokio::test(start_paused = true)]
async fn a_silent_caption_does_not_block_a_camera_move() {
	let mut recording = Recording::new();
	let (mut old, mut new) = (recording.video("old"), recording.video("new"));
	let _silent = recording.track("en", crate::container::Kind::Data, 0);
	recording.at(0, |catalog| {
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config("old", SPS));
		catalog.text.renditions.insert("en".into(), captions("en"));
	});
	Recording::film(&mut old, 0..1000, V);
	old.cut(Some(Recording::ms(1000))).unwrap();
	let mut export = export(&recording).await;
	let mut written = Written::read(&mut export).await;
	recording.at(1000, |catalog| {
		catalog
			.video
			.renditions
			.insert("v".into(), Recording::video_config("new", SPS));
	});
	Recording::film(&mut new, 1000..3000, W);
	written.extend(&mut export).await.unwrap();
	assert_eq!(written.tracks()[&1], [(V, 0, 1000), (W, 1000, 2000)]);
}

#[tokio::test(start_paused = true)]
async fn a_caption_switch_clips_the_old_cue_and_declares_each_language() {
	for name in ["en", "es"] {
		let mut recording = Recording::new();
		let mut english = recording.track("en", crate::container::Kind::Data, 0);
		let mut spanish = recording.track("es", crate::container::Kind::Data, 0);
		recording.at(0, |catalog| {
			catalog.text.renditions.insert("en".into(), captions("en"));
		});
		recording.at(2000, |catalog| {
			catalog.text.renditions.clear();
			let mut config = captions("es");
			config.track = Some("es".into());
			catalog.text.renditions.insert(name.into(), config);
		});
		english
			.write(
				crate::container::Frame::new(
					Recording::ms(1000),
					Bytes::from_static(b"WEBVTT\n\n00:00:01.000 --> 00:10:00.000\none\n"),
				)
				.with_keyframe(true),
			)
			.unwrap();
		spanish
			.write(
				crate::container::Frame::new(
					Recording::ms(2000),
					Bytes::from_static(b"WEBVTT\n\n00:00:02.000 --> 00:00:03.000\ndos\n"),
				)
				.with_keyframe(true),
			)
			.unwrap();
		let _tracks = finish([english, spanish]);
		recording.catalog.finish().unwrap();
		let written = Written::read(&mut export(&recording).await).await;
		assert_eq!(written.declared().len(), 2);
		assert_eq!(
			written.tracks(),
			Tracks::from([(1, vec![(b'e', 1000, 2000)]), (2, vec![(b's', 2000, 3000)])])
		);
	}
}

/// An unbounded fMP4 export reading a pre-lite-07 (scale-less) catalog track over the wire must
/// not stall media fragments when sparse catalog updates leave unproven gaps between keys.
#[tokio::test(start_paused = true)]
async fn scaleless_sparse_catalog_updates_do_not_stall_unbounded_export() {
	for wire in ["moq-lite-02", "moq-lite-05"] {
		let version: moq_net::Version = wire.parse().unwrap();
		let origin = crate::test_support::produce_origin();
		let route = origin.route("live", Default::default()).unwrap();
		let broadcast = route.broadcast().clone();
		let catalog_track = broadcast
			.create_track(
				hang::Catalog::DEFAULT_NAME,
				moq_net::track::Info::default().with_max_age(Duration::from_secs(30)),
			)
			.unwrap();
		let catalog_requests = catalog_track.requests();
		let video_track = broadcast
			.create_track("v", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let audio_track = broadcast
			.create_track("a", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut video = Track::new(
			video_track,
			crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
		);
		let mut audio = Track::new(
			audio_track,
			crate::catalog::hang::Wire::legacy(crate::container::Kind::Audio),
		);

		let publish_catalog = |key: u64, with_audio: bool, bitrate: Option<u64>| {
			let mut catalog = hang::Catalog::<()>::default();
			let mut v = Recording::video_config("v", SPS);
			v.bitrate = bitrate;
			catalog.video.renditions.insert("v".into(), v);
			if with_audio {
				let mut a = Recording::audio_config("a");
				a.bitrate = bitrate;
				catalog.audio.renditions.insert("a".into(), a);
			}
			catalog_requests
				.create_group(moq_net::frame::Frame::new(
					moq_net::Timestamp::unscaled(key),
					catalog.to_json().unwrap(),
				))
				.unwrap()
				.finish()
				.unwrap();
		};
		publish_catalog(0, false, None);
		publish_catalog(1, true, None);

		let viewer = crate::test_support::produce_origin();
		let mut transport = moq_net::transport::memory::Config::default();
		transport.protocol = Some(version.alpn().to_string());
		let (near, far) = moq_net::transport::memory::pair(transport);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(viewer.clone());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(origin.consume());
		route.announce().unwrap();
		let now = kio::clock::now();
		let (_client, _server) = tokio::join!(
			async {
				let (session, driver) = client.connect(now, near).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server.accept(now, far).await.unwrap();
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		);

		let source = crate::test_support::resolved(&viewer, "live").await;
		let catalog = source
			.catalog_history::<()>(crate::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export = Export::new(source, catalog).with_delay(Delay::Unbounded);

		Recording::film(&mut video, 0..1_000, V);
		Recording::speak(&mut audio, 0..100, A);
		video.cut(Some(Recording::ms(1_000))).unwrap();
		audio.cut(Some(Recording::ms(100))).unwrap();

		// Sparse bitrate updates land right as GOP 0 finishes, opening an unproven gap 2..750.
		publish_catalog(750, true, Some(100_000));
		publish_catalog(751, true, Some(128_000));

		// With paused time, Written::read only advances by 1ms, so waiting on Ledger::GRACE (1s)
		// or max_age (30s) stalls the export and fails this assertion.
		let written = Written::read(&mut export).await;
		assert_eq!(written.declared().len(), 2, "{wire}: both video and audio declared");
		assert_eq!(
			written.tracks(),
			Tracks::from([(1, vec![(V, 0, 1_000)]), (2, vec![(A, 0, 100)])]),
			"{wire}: sparse scale-less catalog updates must not stall audio behind video"
		);
	}
}
