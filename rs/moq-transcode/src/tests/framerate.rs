//! Rungs capped below the source's frame rate, through a whole transcoder.

use super::*;

/// The time of frame `index` at `fps`, in microseconds.
fn at(fps: u32, index: u64) -> u64 {
	index * 1_000_000 / u64::from(fps)
}

/// `count` gray 320x240 frames at `fps` from index `first`, opening on a keyframe.
fn frames_at(fps: u32, first: u64, count: u64) -> Vec<hang::container::Frame> {
	frames_timed(first, count, |index| at(fps, index))
}

/// `count` gray 320x240 frames from index `first`, frame `index` at `time(index)` microseconds,
/// opening on a keyframe.
fn frames_timed(first: u64, count: u64, time: impl Fn(u64) -> u64) -> Vec<hang::container::Frame> {
	let mut encoder = moq_video::encode::Encoder::new(&{
		let mut config = moq_video::encode::Config::new(320, 240, moq_video::FrameRate::new(60, 1).unwrap());
		config.backend = moq_video::encode::Backend::Software;
		config
	})
	.unwrap();
	encoder.cut().unwrap();
	let gray = vec![0x80u8; 320 * 240 * 4];
	let mut frames = Vec::new();
	for index in first..first + count {
		let surface = moq_video::Surface::rgba(&gray, moq_video::Size::new(320, 240)).unwrap();
		let timestamp = moq_net::Timestamp::from_micros(time(index)).unwrap();
		encoder.encode(&moq_video::Frame::new(timestamp, surface)).unwrap();
	}
	encoder.flush().unwrap();
	while let Some(encoded) = encoder.receive().unwrap() {
		frames.push(hang::container::Frame {
			timestamp: encoded.timestamp,
			payload: encoded.payload,
		});
	}
	frames
}

/// A source advertising `fps`, holding `groups` finished groups of `frames` frames each.
fn source_at(fps: u32, groups: u64, frames: u64) -> Source {
	source_timed(f64::from(fps), groups, frames, |index| at(fps, index))
}

/// A source advertising `fps`, holding `groups` finished groups of `frames` frames each, frame
/// `index` at `time(index)` microseconds.
fn source_timed(fps: f64, groups: u64, frames: u64, time: impl Fn(u64) -> u64) -> Source {
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	video.coded_width = Some(320);
	video.coded_height = Some(240);
	video.bitrate = Some(1_000_000);
	video.framerate = Some(fps);
	catalog.modify(None).unwrap().video.insert("video", video).unwrap();

	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	for group in 0..groups {
		media_group(&track, Open::Append, frames_timed(group * frames, frames, &time))
			.finish()
			.unwrap();
	}
	Source {
		broadcast,
		catalog,
		_track: track,
		size: (320, 240),
	}
}

/// The timestamps of a rung group's frames, in microseconds, and whether the first opens on an IDR.
async fn read(mut group: moq_net::group::Consumer) -> (Vec<u64>, bool) {
	let mut timestamps = Vec::new();
	let mut idr = false;
	while let Some(payload) = group.read_frame().await.unwrap() {
		let frame = hang::container::Frame::decode(payload.payload).unwrap();
		if timestamps.is_empty() {
			idr = nal_types(&frame.payload).contains(&5);
		}
		timestamps.push(frame.timestamp.as_micros().unwrap() as u64);
	}
	(timestamps, idr)
}

/// A transcoder over a source at `fps` with a 120p rung capped at `max` and an uncapped 180p rung,
/// once its catalog lists both.
async fn transcode(
	source: &Source,
	max: moq_video::FrameRate,
) -> (
	moq_net::broadcast::Consumer,
	moq_mux::catalog::hang::Catalog,
	tokio::task::JoinHandle<Result<(), Error>>,
) {
	let mut capped = Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000));
	capped.max_framerate = Some(max);
	let config = Config {
		ladder: Ladder::new([capped, Rung::new(180, moq_net::bandwidth::Rate::from_bps(200_000))]).unwrap(),
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Software,
			..Default::default()
		},
		source: None,
		..Default::default()
	};
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let task = tokio::spawn(transcoder.run());
	let derived = await_catalog(&mut catalogs, |snapshot| snapshot.video.renditions.len() == 2).await;
	(consumer, derived, task)
}

/// A rung capped at a lower rate keeps one picture per slot of `divisor` source frames, slotted
/// by source time: each group opens on its first picture, standing in for the next slot's when
/// it falls between two, so the rate holds across groups of any length. A fetched group keeps
/// the very pictures the live session does, and the catalog advertises the divided rate. An
/// uncapped rung beside it keeps every picture.
#[tokio::test]
async fn a_capped_rung_keeps_one_picture_per_slot_across_groups() {
	// Native codec threads don't take part in tokio's idle detection, so the clock moves only
	// when the test moves it, and no live deadline drops a picture.
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	// Odd, so a divided group ends part-way through a slot.
	const FRAMES: u64 = 5;
	// The source indices each of three groups keeps. 60 to 30 and 50 to 25 fps halve, and 60 to
	// 24 divides by three; a cap the source already meets keeps every picture.
	let halved: [&[u64]; 3] = [&[0, 2, 4], &[5, 8], &[10, 12, 14]];
	let thirded: [&[u64]; 3] = [&[0, 3], &[5, 9], &[10]];
	let every: [&[u64]; 3] = [&[0, 1, 2, 3, 4], &[5, 6, 7, 8, 9], &[10, 11, 12, 13, 14]];
	for (fps, max, divisor, expected) in [
		(60u32, 30, 2u32, halved),
		(50, 30, 2, halved),
		(50, 25, 2, halved),
		(60, 24, 3, thirded),
		(30, 30, 1, every),
	] {
		let case = format!("{fps} fps capped at {max}");
		let source = source_at(fps, 2, FRAMES);
		let times = |indices: &[u64]| -> Vec<u64> { indices.iter().map(|index| at(fps, *index)).collect() };

		// Fetched: nothing serves live, so each group is a fresh pipeline's.
		let cap = moq_video::FrameRate::new(max, 1).unwrap();
		let (consumer, derived, task) = transcode(&source, cap).await;
		let framerate = |name: &str| derived.video.renditions[name].framerate;
		let output = moq_video::FrameRate::new(fps, divisor).unwrap();
		assert_eq!(framerate("video/120p"), Some(output.as_f64()), "{case}");
		assert_eq!(framerate("video/180p"), Some(f64::from(fps)), "{case}");
		let mut fetched = Vec::new();
		for group in 0..2 {
			let key = at(fps, group * FRAMES);
			let fetch = |name| consumer.track(name).unwrap().fetch_group(key, None);
			let capped = read(fetch("video/120p").await.unwrap()).await;
			assert_eq!(
				capped,
				(times(expected[group as usize]), true),
				"{case}: fetched group {group}"
			);
			fetched.push(capped);
			let uncapped = read(fetch("video/180p").await.unwrap()).await;
			assert_eq!(
				uncapped,
				(times(every[group as usize]), true),
				"{case}: uncapped group {group}"
			);
		}
		task.abort();

		// Live: the shared decode's pictures, slotted the same way. It joins at the newest group,
		// which must match its fetch, then carries the cadence into a group appended after.
		let (consumer, _, task) = transcode(&source, cap).await;
		let mut live = subscribe(&consumer, "video/120p").await.ordered();
		let mut appended = false;
		loop {
			let group = live.next_group().await.unwrap().unwrap();
			let index = (0..3)
				.find(|index| at(fps, index * FRAMES) == group.start)
				.expect("the live group mirrors a source group");
			let served = read(group).await;
			assert_eq!(
				served,
				(times(expected[index as usize]), true),
				"{case}: live group {index}"
			);
			if let Some(fetched) = fetched.get(index as usize) {
				assert_eq!(&served, fetched, "{case}: live and fetched group {index} differ");
			}
			if index == 2 {
				break;
			}
			if !appended {
				media_group(&source._track, Open::Append, frames_at(fps, 2 * FRAMES, FRAMES))
					.finish()
					.unwrap();
				appended = true;
			}
		}
		task.abort();
	}
}

/// Millisecond timestamps half a frame off a grid anchored at zero place every group the same way
/// for each fetch and the live session, since all of them measure from one pinned picture.
#[tokio::test]
async fn coarse_timestamps_keep_one_grid_across_fetches_and_live() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	const FRAMES: u64 = 5;
	let ntsc = moq_video::FrameRate::new(60_000, 1_001).unwrap();
	let cap = moq_video::FrameRate::new(30_000, 1_001).unwrap();
	let source = source_timed(ntsc.as_f64(), 2, FRAMES, ntsc_millis);
	let (consumer, derived, task) = transcode(&source, cap).await;
	assert_eq!(derived.video.renditions["video/120p"].framerate, Some(cap.as_f64()));
	let expected: [&[u64]; 3] = [&[0, 2, 4], &[5, 8], &[10, 12, 14]];
	let times = |indices: &[u64]| -> Vec<u64> { indices.iter().map(|index| ntsc_millis(*index)).collect() };

	// The first fetch pins frame 0 at 15.52 frames, so frame 16. Group 1's first frame alone sits
	// at 20.4995 frames, which a grid of its own would round to 20 and keep three of five.
	for group in 0..2 {
		let fetch = consumer
			.track("video/120p")
			.unwrap()
			.fetch_group(ntsc_millis(group * FRAMES), None);
		let fetched = read(fetch.await.unwrap()).await;
		assert_eq!(
			fetched,
			(times(expected[group as usize]), true),
			"fetched group {group}"
		);
	}

	// Live joins at the newest group, then carries the grid into a group appended after.
	let mut live = subscribe(&consumer, "video/120p").await.ordered();
	media_group(
		&source._track,
		Open::Append,
		frames_timed(2 * FRAMES, FRAMES, ntsc_millis),
	)
	.finish()
	.unwrap();
	loop {
		let group = live.next_group().await.unwrap().unwrap();
		let index = (0..3)
			.find(|index| ntsc_millis(index * FRAMES) == group.start)
			.expect("the live group mirrors a source group");
		assert_eq!(
			read(group).await,
			(times(expected[index as usize]), true),
			"live group {index}"
		);
		if index == 2 {
			break;
		}
	}
	task.abort();
}

/// Each group's first picture is placed on the source frame grid by its distance from one pinned
/// picture, so timestamps too coarse to place a picture alone never put two kept pictures in
/// one slot.
#[test]
fn coarse_timestamps_keep_the_capped_rate() {
	let divided = |fps, divisor| {
		crate::rung::Decimate::new(
			crate::catalog::Cadence::Divided {
				source: moq_video::FrameRate::new(fps, 1).unwrap(),
				divisor: std::num::NonZeroU32::new(divisor).unwrap(),
			},
			Default::default(),
		)
	};
	let count = |decimate: &mut crate::rung::Decimate, pictures: std::ops::Range<u64>, at: &dyn Fn(u64) -> u64| {
		decimate.restart();
		pictures
			.filter(|index| {
				decimate
					.keep(moq_net::Timestamp::from_micros(at(*index)).unwrap())
					.unwrap()
			})
			.count()
	};

	// 60 fps from two and a half frames in, truncated to whole milliseconds as FLV carries them
	// (41, 58, 75, 91 ms), in 30-picture groups: the first of one group and the last of the one
	// before round to neighbouring frames, yet each group keeps exactly half.
	let flv = |index: u64| (2 * index + 5) * 1_000 / 120 * 1_000;
	let mut decimate = divided(60, 2);
	let kept: Vec<_> = (0..4)
		.map(|group| count(&mut decimate, group * 30..group * 30 + 30, &flv))
		.collect();
	assert_eq!(kept, [15; 4]);

	// 25-picture groups at 50 fps capped at 25: an off-grid group opens on its keyframe in place
	// of the picture due next, so the groups alternate 13 and 12 and hold 25 fps.
	let exact = |index: u64| index * 20_000;
	let mut decimate = divided(50, 2);
	let kept: Vec<_> = (0..4)
		.map(|group| count(&mut decimate, group * 25..group * 25 + 25, &exact))
		.collect();
	assert_eq!(kept, [13, 12, 13, 12]);
}

/// Groups of every length that spans the divisor keep exactly one picture in `divisor` over time,
/// whatever their phase on the source frame grid and however coarse their timestamps.
#[test]
fn every_group_length_holds_the_cap() {
	// The pictures `rate` capped by `divisor` keeps from groups of `sizes`, repeated, and how many
	// pictures that was in all, with each picture at `at(index)` microseconds.
	let keep = |rate: moq_video::FrameRate, divisor: u32, sizes: &[u64], at: &dyn Fn(u64) -> u64| {
		let mut decimate = crate::rung::Decimate::new(
			crate::catalog::Cadence::Divided {
				source: rate,
				divisor: std::num::NonZeroU32::new(divisor).unwrap(),
			},
			Default::default(),
		);
		let (mut kept, mut index) = (0, 0);
		for size in sizes.iter().cycle().take(sizes.len() * 30) {
			decimate.restart();
			for _ in 0..*size {
				let timestamp = moq_net::Timestamp::from_micros(at(index)).unwrap();
				kept += u64::from(decimate.keep(timestamp).unwrap());
				index += 1;
			}
		}
		(kept, index)
	};
	let fps = |fps| moq_video::FrameRate::new(fps, 1).unwrap();
	let exact = |index: u64| index * 1_000_000 / 60;
	// Two and a half frames in, truncated to whole milliseconds as FLV carries them: a lone
	// timestamp rounds either way on a grid anchored at zero.
	let flv = |index: u64| (2 * index + 5) * 1_000 / 120 * 1_000;

	// Five-picture groups at 60 fps capped at 20: placing each group by its first picture alone
	// kept two of every five, 24 fps.
	assert_eq!(keep(fps(60), 3, &[5], &flv), (50, 150));
	// Alternating five and seven pictures at 60 capped at 30.
	assert_eq!(keep(fps(60), 2, &[5, 7], &exact), (180, 360));
	assert_eq!(keep(fps(60), 2, &[5, 7], &flv), (180, 360));
	for sizes in [&[4][..], &[6], &[7], &[3, 4], &[30]] {
		let (kept, total) = keep(fps(60), 3, sizes, &flv);
		assert_eq!(kept * 3, total, "groups of {sizes:?}");
	}
	// 59.94 capped at 29.97, in groups of mixed lengths, at whole microseconds and milliseconds.
	let ntsc = moq_video::FrameRate::new(60_000, 1_001).unwrap();
	let micros = |index: u64| index * 1_001_000 / 60;
	let millis = |index: u64| index * 1_001 / 60 * 1_000;
	assert_eq!(keep(ntsc, 2, &[5, 7, 30, 3], &micros), (675, 1_350));
	assert_eq!(keep(ntsc, 2, &[5, 7, 30, 3], &millis), (675, 1_350));
	// Half a frame off a grid anchored at zero, in whole milliseconds, 15-picture groups: placing
	// each group from its own timestamps kept 31 pictures in 60.
	assert_eq!(keep(ntsc, 2, &[15], &ntsc_millis), (225, 450));
}

/// 59.94 fps from 259 ms, truncated to whole milliseconds: every frame sits about half a frame
/// off a grid anchored at zero, rounding either way.
fn ntsc_millis(index: u64) -> u64 {
	(259 + index * 1_001 / 60) * 1_000
}

/// Fetches of a stream's groups in any order, and a live session after them, keep the same
/// pictures of each group, since they place every group from one pinned picture: whichever they
/// decode first.
#[test]
fn fetches_in_any_order_keep_the_live_pictures() {
	let cadence = crate::catalog::Cadence::Divided {
		source: moq_video::FrameRate::new(60_000, 1_001).unwrap(),
		divisor: std::num::NonZeroU32::new(2).unwrap(),
	};
	let anchor = crate::rung::Anchor::default();
	let group = |decimate: &mut crate::rung::Decimate, group: u64| -> Vec<u64> {
		decimate.restart();
		(group * 15..group * 15 + 15)
			.filter(|index| {
				let timestamp = moq_net::Timestamp::from_micros(ntsc_millis(*index)).unwrap();
				decimate.keep(timestamp).unwrap()
			})
			.collect()
	};
	// Each fetch decodes its one group with a decimator of its own.
	let fetched: std::collections::BTreeMap<_, _> = [5, 2, 7, 0, 3, 1, 6, 4]
		.into_iter()
		.map(|index| {
			let mut decimate = crate::rung::Decimate::new(cadence, anchor.clone());
			(index, group(&mut decimate, index))
		})
		.collect();
	let mut live = crate::rung::Decimate::new(cadence, anchor);
	for (index, kept) in &fetched {
		assert_eq!(&group(&mut live, *index), kept, "group {index}");
	}
	// Half of the 120 pictures, 29.97 fps.
	assert_eq!(fetched.values().map(Vec::len).sum::<usize>(), 60);
}

/// Every group keeps its keyframe, so groups shorter than the divisor run above the cap: the
/// reason a source whose longest group is that short leaves the rung out.
#[test]
fn groups_shorter_than_the_divisor_run_above_the_cap() {
	let mut decimate = crate::rung::Decimate::new(
		crate::catalog::Cadence::Divided {
			source: moq_video::FrameRate::new(60, 1).unwrap(),
			divisor: std::num::NonZeroU32::new(2).unwrap(),
		},
		Default::default(),
	);
	for index in 0..6u64 {
		decimate.restart();
		let timestamp = moq_net::Timestamp::from_micros(index * 1_000_000 / 60).unwrap();
		assert!(decimate.keep(timestamp).unwrap(), "single-picture group {index}");
	}

	// Two-picture groups capped at a third keep only their keyframes: one in two, not three.
	let mut decimate = crate::rung::Decimate::new(
		crate::catalog::Cadence::Divided {
			source: moq_video::FrameRate::new(60, 1).unwrap(),
			divisor: std::num::NonZeroU32::new(3).unwrap(),
		},
		Default::default(),
	);
	let kept: Vec<_> = (0..6u64)
		.filter(|index| {
			if index % 2 == 0 {
				decimate.restart();
			}
			let timestamp = moq_net::Timestamp::from_micros(index * 1_000_000 / 60).unwrap();
			decimate.keep(timestamp).unwrap()
		})
		.collect();
	assert_eq!(kept, [0, 2, 4]);
}
