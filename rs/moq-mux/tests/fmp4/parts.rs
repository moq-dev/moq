use crate::support::fmp4_parts::*;
use ::hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use bytes::Bytes;
use moq_mux::container::Frame;
use moq_mux::container::fmp4::Muxer;
use moq_net::Timestamp;
use std::time::Duration;

fn vp8(framerate: f64) -> Muxer {
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(framerate);
	Muxer::video(&config).unwrap()
}

/// An in-band H.264 High profile 30 fps rendition, declaring `reorder` frames of reordering if any.
fn h264(reorder: Option<u8>) -> Muxer {
	h264_at(reorder, Some(30.0))
}

/// [`h264`] at `framerate`, which HLS export drops from the catalog.
fn h264_at(reorder: Option<u8>, framerate: Option<f64>) -> Muxer {
	let mut config = VideoConfig::new(VideoCodec::H264(::hang::catalog::H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x28,
		in_band: true,
	}));
	config.coded_width = Some(640);
	config.coded_height = Some(360);
	config.framerate = framerate;
	config.reorder = reorder;
	Muxer::video(&config).unwrap()
}

/// A 30 fps stream of `count` frames from `start`, keyed every `gop` frames.
fn constant(start: u64, count: u64, gop: u64) -> Vec<Frame> {
	(0..count)
		.map(|i| frame(start + i * 1_000_000 / 30, i % gop == 0, i as u8))
		.collect()
}

/// IBBP in decode order at 30 fps: each P presents three slots on, its two Bs between.
fn reordered(count: u64, gop: u64) -> Vec<Frame> {
	let slot = |i: u64| i * 1_000_000 / 30;
	let mut frames = Vec::new();
	let mut decode = 0;
	while decode < count {
		let base = decode;
		frames.push(frame(slot(base), true, decode as u8));
		decode += 1;
		let mut p = base;
		while decode < count && decode - base < gop {
			let next = p + 3;
			frames.push(frame(slot(next), false, decode as u8));
			for b in 1..3 {
				frames.push(frame(slot(p + b), false, (decode + b) as u8));
			}
			decode += 3;
			p = next;
		}
	}
	frames.truncate(count as usize);
	frames
}

/// A 2 s segment of 30 fps video cuts into four 500 ms parts, the first one independent, whose
/// samples back to back are the segment's as one fragment carries them.
#[test]
fn a_two_second_segment_cuts_into_four_parts() {
	let muxer = vp8(30.0);
	let frames = constant(10_000_000, 60, 60);
	let end = Some(at(12_000_000));
	let parts = cut(&muxer, &frames, end);
	assert_eq!(parts.len(), 4);
	for (index, part) in parts.iter().enumerate() {
		assert_eq!(part.duration, STEP, "part {index}");
		assert_eq!(part.independent, index == 0, "part {index}");
		assert_eq!(samples(&part.bytes).len(), 15, "part {index}");
	}
	let whole = muxer.fragment(7, &frames, end).unwrap();
	assert_eq!(samples(&joined(&parts)), samples(&whole));
}

/// At 5 fps no 500 ms part fits whole frames, so every part but the last runs a frame long, at
/// 600 ms, rather than alternating 600 and 400 ms.
#[test]
fn a_low_frame_rate_keeps_its_parts_uniform() {
	let muxer = vp8(5.0);
	let frames: Vec<Frame> = (0..10).map(|i| frame(i * 200_000, i == 0, i as u8)).collect();
	let parts = cut(&muxer, &frames, Some(at(2_000_000)));
	let durations: Vec<_> = parts.iter().map(|part| part.duration.as_millis()).collect();
	assert_eq!(durations, [600, 600, 600, 200]);
}

/// Timing a stream carries itself, or one whose frames present in decode order, reads the same
/// cut into parts as whole: dropped frames, packets timed by their codec, and declared reordering.
#[test]
fn parts_decode_as_the_whole_segment() {
	// Dropped frames leave gaps longer than the cadence.
	let mut dropped = constant(0, 60, 30);
	dropped.retain(|frame| !matches!(frame.payload[0], 7 | 8 | 20 | 41..=44));
	// Two GOPs in one segment, the second starting mid-part.
	let gops = constant(0, 60, 25);
	let stated: Vec<Frame> = constant(0, 60, 60)
		.into_iter()
		.map(|frame| frame.with_duration(Timestamp::from_scale(1, 30).unwrap()))
		.collect();
	let opus = Muxer::audio(&AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
	// 20 ms of 48 kHz Opus per packet, each its own group.
	let packets: Vec<Frame> = (0..100)
		.map(|i| Frame::new(at(i * 20_000), Bytes::from_static(&[0x78, 0x00, 0x00, 0x00])).with_keyframe(true))
		.collect();
	let declared = reordered(60, 30);
	let cases: Vec<(&str, Muxer, Vec<Frame>, u64)> = vec![
		("dropped frames", vp8(30.0), dropped, 2_000_000),
		("two GOPs", vp8(30.0), gops, 2_000_000),
		("stated durations", vp8(30.0), stated, 2_000_000),
		("opus", opus, packets, 2_000_000),
		("declared reordering", h264(Some(2)), declared.clone(), 2_000_000),
		("H.264 in decode order", h264(None), constant(0, 60, 60), 2_000_000),
	];
	for (name, muxer, frames, end) in cases {
		let parts = cut(&muxer, &frames, Some(at(end)));
		assert!(parts.len() > 1, "{name}: {} parts", parts.len());
		let whole = muxer.fragment(7, &frames, Some(at(end))).unwrap();
		assert_eq!(samples(&joined(&parts)), samples(&whole), "{name}");
	}
}

/// Reordered video with no declared depth can't tell a GOP reorders until its B-frames arrive,
/// so a part never times a sample past the cadence: every sample still presents where the whole
/// segment presents it.
#[test]
fn undeclared_reordering_stays_on_the_cadence() {
	let muxer = h264(None);
	let frames = reordered(60, 30);
	let parts = cut(&muxer, &frames, Some(at(2_000_000)));
	let whole = samples(&muxer.fragment(7, &frames, Some(at(2_000_000))).unwrap());
	let split = samples(&joined(&parts));
	assert_eq!(split.len(), whole.len());
	for (part, whole) in split.iter().zip(&whole) {
		assert_eq!(part.1, whole.1, "presentation");
		assert_eq!(part.2, Some(1_000), "the 30 fps cadence");
	}
}

/// H.264 that may reorder but presents in decode order, with no framerate to fall back on, times
/// each sample until the next presents rather than at a guessed cadence, and cuts its parts while
/// the GOP is still arriving.
#[test]
fn monotonic_video_keeps_its_own_cadence() {
	// Video that may reorder times a sample once the two frames after it arrive, so a part closes
	// two frames after its last.
	for (fps, early, durations) in [(25, 3, [520, 520, 520, 440]), (5, 2, [600, 600, 600, 200])] {
		let muxer = h264_at(None, None);
		let interval = 1_000_000 / fps;
		let frames: Vec<Frame> = (0..2 * fps).map(|i| frame(i * interval, i == 0, i as u8)).collect();
		let end = Some(at(2_000_000));
		let mut parts = muxer.parts(7, STEP).unwrap();
		let mut cut = Vec::new();
		for frame in &frames {
			cut.extend(parts.push(frame.clone()).unwrap());
		}
		assert_eq!(cut.len(), early, "{fps} fps: cut before the segment ends");
		cut.extend(parts.finish(end).unwrap());
		let millis: Vec<_> = cut.iter().map(|part| part.duration.as_millis()).collect();
		assert_eq!(millis, durations, "{fps} fps");
		let whole = muxer.fragment(7, &frames, end).unwrap();
		assert_eq!(samples(&joined(&cut)), samples(&whole), "{fps} fps");
	}
}

/// A declared clock cuts on the durations samples state, as the encoded decode timeline runs,
/// rather than on the decode times the clock reserves: 30 fps samples cut 500 ms parts of 15.
#[test]
fn declared_parts_cut_on_stated_durations() {
	let muxer = h264(Some(2));
	let frames: Vec<Frame> = reordered(60, 60)
		.into_iter()
		.map(|frame| frame.with_duration(Timestamp::from_scale(1, 30).unwrap()))
		.collect();
	let end = Some(at(2_000_000));
	let parts = cut(&muxer, &frames, end);
	for (index, part) in parts.iter().enumerate() {
		assert_eq!(samples(&part.bytes).len(), 15, "part {index}");
		assert_eq!(part.duration, STEP, "part {index}");
	}
	let whole = muxer.fragment(7, &frames, end).unwrap();
	assert_eq!(samples(&joined(&parts)), samples(&whole));
}

/// Every audio sample is a sync sample, so a part of audio is independent wherever its group is cut.
#[test]
fn audio_parts_are_independent() {
	let opus = Muxer::audio(&AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
	let packets: Vec<Frame> = (0..100)
		.map(|i| Frame::new(at(i * 20_000), Bytes::from_static(&[0x78, 0x00, 0x00, 0x00])).with_keyframe(i == 0))
		.collect();
	let parts = cut(&opus, &packets, Some(at(2_000_000)));
	assert_eq!(parts.len(), 4);
	assert!(parts.iter().all(|part| part.independent));
}

/// Short audio groups (such as 100 ms groups alongside a 2 s video GOP) merge up to the part step.
#[test]
fn short_audio_groups_merge_to_the_part_step() {
	let opus = Muxer::audio(&AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
	// Twenty 100 ms audio groups (five 20 ms Opus packets each) inside a 2 s segment with a 500 ms step.
	let packets: Vec<Frame> = (0..100)
		.map(|i| Frame::new(at(i * 20_000), Bytes::from_static(&[0x78, 0x00, 0x00, 0x00])).with_keyframe(i % 5 == 0))
		.collect();
	let parts = cut(&opus, &packets, Some(at(2_000_000)));
	assert_eq!(parts.len(), 4);
	assert!(parts.iter().all(|part| part.independent));
	assert!(parts.iter().all(|part| part.duration == Duration::from_millis(500)));
	let whole = opus.fragment(7, &packets, Some(at(2_000_000))).unwrap();
	assert_eq!(samples(&joined(&parts)), samples(&whole));
}

/// A small LCG, so the cases are the same on every run.
struct Lcg(u64);

impl Lcg {
	fn below(&mut self, below: u64) -> u64 {
		self.0 = self
			.0
			.wrapping_mul(6364136223846793005)
			.wrapping_add(1442695040888963407);
		(self.0 >> 33) % below.max(1)
	}
}

/// A part is final once cut: a segment cut short after any frame, as a reader that has yet to
/// see the rest cuts it, shares every part but its last with the whole segment, byte for byte.
#[test]
fn a_part_never_changes_once_cut() {
	let mut lcg = Lcg(0x9a27);
	for case in 0..50 {
		let (muxer, frames) = match case % 5 {
			// Jittered 30 fps with keyframes anywhere.
			0 | 1 => {
				let mut time = lcg.below(1_000_000);
				let frames: Vec<Frame> = (0..70)
					.map(|i| {
						time += 20_000 + lcg.below(40_000);
						frame(time, i == 0 || lcg.below(20) == 0, i as u8)
					})
					.collect();
				(vp8(30.0), frames)
			}
			2 => (h264(Some(2)), reordered(70, 10 + lcg.below(30))),
			3 => (h264(None), reordered(70, 10 + lcg.below(30))),
			// Some samples state their durations, so they are timed before the frames after them
			// arrive, which must not change how the rest are timed.
			_ => {
				let frames = reordered(70, 10 + lcg.below(30))
					.into_iter()
					.map(|frame| match lcg.below(3) {
						0 => frame.with_duration(Timestamp::from_scale(1, 30).unwrap()),
						_ => frame,
					})
					.collect();
				(h264(None), frames)
			}
		};
		let end = frames
			.iter()
			.map(|frame| frame.timestamp.as_micros().unwrap())
			.max()
			.unwrap() as u64
			+ 33_333;
		let whole = cut(&muxer, &frames, Some(at(end)));
		for len in 1..frames.len() {
			let mut parts = muxer.parts(7, STEP).unwrap();
			let mut early = Vec::new();
			for frame in &frames[..len] {
				early.extend(parts.push(frame.clone()).unwrap());
			}
			assert!(early.len() < whole.len(), "case {case}: {len} frames");
			for (index, (early, whole)) in early.iter().zip(&whole).enumerate() {
				assert_eq!(early.bytes, whole.bytes, "case {case}: part {index} after {len} frames");
			}
		}
	}
}

/// Each part's decode timeline starts where the one before it ends, a step after it starts, plus
/// the ticks a declared clock reserves for leading pictures.
#[test]
fn parts_continue_one_decode_timeline() {
	for (muxer, frames) in [(vp8(30.0), constant(5_000, 60, 60)), (h264(Some(2)), reordered(60, 30))] {
		let parts = cut(&muxer, &frames, Some(at(2_005_000)));
		assert_eq!(parts.len(), 4);
		let mut next = None;
		for part in &parts[..3] {
			assert!(
				part.duration >= STEP && part.duration < STEP + Duration::from_millis(1),
				"{:?}",
				part.duration
			);
		}
		for part in &parts {
			let samples = samples(&part.bytes);
			if let Some(next) = next {
				assert_eq!(samples[0].0, next);
			}
			let last = samples.last().unwrap();
			next = Some(last.0 + i128::from(last.2.unwrap()));
		}
	}
}

/// Reading a group into parts cuts what reading it whole and feeding its frames does, each part
/// going out once the frame after it arrives: a duration marker read after its frame went into the
/// parts still times it, and a GROUP_END times its group's last frame.
#[tokio::test]
async fn groups_read_into_the_parts_their_frames_cut() {
	use moq_mux::catalog::hang::Wire;
	use std::task::Poll;

	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("v", info)
		.unwrap();
	let mut subscriber = track.subscribe(None).ordered();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Video));
	let picture = |micros, keyframe| Frame::new(at(micros), Bytes::from_static(&[0xDE, 0xAD])).with_keyframe(keyframe);
	producer.write(picture(10_000_000, true)).unwrap();
	producer.write(picture(10_033_000, false)).unwrap();

	// A step under a frame cuts a part per frame.
	let step = Duration::from_millis(1);
	let mut muxer = vp8(30.0);
	let mut parts = muxer.parts(7, step).unwrap();
	let mut unread = Vec::new();
	let mut read = Vec::new();
	let waiter = kio::Waiter::noop();
	let mut group = subscriber.next_group().await.unwrap().expect("a group");
	unread.push(group.clone());
	let Poll::Ready(Ok(Some(cut))) = muxer.poll_read_parts(&waiter, &mut group, &mut parts) else {
		panic!("the frame at 33 ms closes the first part");
	};
	read.extend(cut);
	assert!(muxer.poll_read_parts(&waiter, &mut group, &mut parts).is_pending());

	// The marker times the frame at 33 ms, which went into the parts before it arrived. A group
	// holding a marker leaves its last frame to the cadence, as reading it whole does.
	producer.write(Frame::new(at(10_060_000), Bytes::new())).unwrap();
	assert!(muxer.poll_read_parts(&waiter, &mut group, &mut parts).is_pending());
	producer.write(picture(10_066_000, false)).unwrap();
	let Poll::Ready(Ok(Some(cut))) = muxer.poll_read_parts(&waiter, &mut group, &mut parts) else {
		panic!("the frame at 66 ms closes the second part");
	};
	read.extend(cut);
	producer.cut(Some(at(10_100_000))).unwrap();
	assert!(matches!(
		muxer.poll_read_parts(&waiter, &mut group, &mut parts),
		Poll::Ready(Ok(None))
	));

	// The next group's keyframe closes the part holding the last group's last frame.
	producer.write(picture(10_100_000, true)).unwrap();
	let mut group = subscriber.next_group().await.unwrap().expect("a group");
	unread.push(group.clone());
	let Poll::Ready(Ok(Some(cut))) = muxer.poll_read_parts(&waiter, &mut group, &mut parts) else {
		panic!("the keyframe at 100 ms closes the third part");
	};
	read.extend(cut);
	producer.write(picture(10_133_000, false)).unwrap();
	producer.cut(Some(at(10_170_000))).unwrap();
	let _finished = producer.finish().unwrap();
	while let Poll::Ready(Ok(Some(cut))) = muxer.poll_read_parts(&waiter, &mut group, &mut parts) {
		read.extend(cut);
	}
	read.extend(parts.finish(None).unwrap());

	let [_, fed] = read_both(|| vp8(30.0), &unread, step).await;
	assert_eq!(joined(&read), joined(&fed));
	let durations: Vec<_> = samples(&joined(&read)).iter().map(|sample| sample.2.unwrap()).collect();
	// Ticks a millisecond.
	let ms = durations[0] / 33;
	assert_eq!(read.len(), 5);
	assert_eq!(
		durations,
		[33 * ms, 27 * ms, 1_000 * ms / 30, 33 * ms, 37 * ms],
		"timed by the next frame, the marker, the cadence, the next frame, and the GROUP_END"
	);
}
