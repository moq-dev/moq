use super::*;

/// A B-pyramid (`max_num_reorder_frames` 2) in decode order, in 40 ms frames.
const PYRAMID: [u64; 9] = [0, 4, 2, 1, 3, 8, 6, 5, 7];
const FRAME: u64 = 3_600;

/// A source timestamp exactly on 90 kHz tick `pts`.
fn at(pts: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_scale(pts, 90_000).unwrap()
}

/// A flush before the group's first depth + 1 frames fixes its earliest slot by force; one
/// after them, or a release as it reads, does not.
#[test]
fn a_flush_before_the_lookahead_forces_the_earliest_slot() {
	let mut early = DeclaredClock::new(2);
	early.push((), PYRAMID[0], at(PYRAMID[0])).unwrap();
	while early.pop(true).unwrap().is_some() {}
	assert!(early.forced());

	let mut late = DeclaredClock::new(2);
	for &pts in &PYRAMID[..3] {
		late.push((), pts, at(pts)).unwrap();
	}
	while late.pop(true).unwrap().is_some() {}
	assert!(!late.forced());
}

/// The DTS of one group read through a declared clock of `depth`, released as each frame is
/// read, checking it never holds more than `depth` frames between reads.
fn declared_dts(depth: usize, read: &[u64]) -> Vec<i128> {
	let mut clock = DeclaredClock::new(depth);
	let mut out = Vec::new();
	for &pts in read {
		clock.push((), pts, at(pts)).unwrap();
		while let Some(((), dts, _)) = clock.pop(false).unwrap() {
			out.push(dts);
		}
		assert!(clock.len() <= depth);
	}
	while let Some(((), dts, _)) = clock.pop(true).unwrap() {
		out.push(dts);
	}
	out
}

/// A first group's leading frames step by the least spacing of the frames held, before zero.
#[test]
fn declared_slots_shift_by_count_and_start_before_zero() {
	let ticks = |frames: &[i128]| frames.iter().map(|i| i * FRAME as i128).collect::<Vec<_>>();
	assert_eq!(
		declared_dts(2, &PYRAMID.map(|i| i * FRAME)),
		ticks(&[-4, -2, 0, 1, 2, 3, 4, 5, 6])
	);
	// References spaced wider than any frame period still take their slots by count.
	let far = [0, 6, 10, 1, 2, 3, 4, 5, 7, 8, 9].map(|i| i * FRAME);
	assert_eq!(declared_dts(2, &far), ticks(&[-8, -4, 0, 1, 2, 3, 4, 5, 6, 7, 8]));
}

/// Open-GOP leading pictures present before the keyframe that starts their group, so the
/// group's first frames decode below its earliest slot, not the keyframe's.
#[test]
fn leading_pictures_decode_before_the_keyframe() {
	let read = [10, 8, 9, 14, 12, 11, 13];
	assert_eq!(declared_dts(2, &read), [6, 7, 8, 9, 10, 11, 12]);
	// A group that ends before the lookahead fills still takes its earliest slot.
	assert_eq!(declared_dts(2, &read[..2]), [4, 6]);
}

/// Each group's DTS, read one after another on a track at `depth`, restarting the timeline
/// before the groups at `restarts`.
fn track_dts(depth: usize, groups: &[Vec<u64>], restarts: &[usize]) -> Vec<Vec<i128>> {
	let mut prior: Option<DeclaredClock<()>> = None;
	let groups = groups.iter().enumerate().map(|(index, read)| {
		let restarted = prior.take().map(|clock| match restarts.contains(&index) {
			true => clock.restart(),
			false => clock,
		});
		let mut clock = DeclaredClock::after(restarted, depth);
		let mut out = Vec::new();
		for &pts in read {
			clock.push((), pts, at(pts)).unwrap();
			while let Some(((), dts, _)) = clock.pop(false).unwrap() {
				out.push(dts);
			}
		}
		while let Some(((), dts, _)) = clock.pop(true).unwrap() {
			out.push(dts);
		}
		prior = Some(clock);
		out
	});
	groups.collect()
}

/// A group in decode `order`, frames `period` ticks apart, from tick `at`.
fn group(order: &[u64], at: u64, period: u64) -> Vec<u64> {
	order.iter().map(|place| at + place * period).collect()
}

/// The step between each group's leading frames and up to its earliest slot, checking DTS only
/// ever increase across the track.
fn leading_steps(depth: usize, groups: &[Vec<u64>], restarts: &[usize]) -> Vec<i128> {
	let dts = track_dts(depth, groups, restarts);
	let flat: Vec<_> = dts
		.iter()
		.enumerate()
		.flat_map(|(index, group)| group.iter().map(move |&dts| (index, dts)))
		.collect();
	for pair in flat.windows(2) {
		let restarted = pair[0].0 != pair[1].0 && restarts.contains(&pair[1].0);
		assert!(restarted || pair[0].1 < pair[1].1, "{dts:?}");
	}
	dts.iter().map(|group| group[1] - group[0]).collect()
}

/// Leading frames step by the frame period the group before released, in a B-pyramid whose
/// first frames present two apart and in IBBP alike, never at or below the last DTS before.
#[test]
fn leading_frames_step_by_the_frame_period() {
	let frame = FRAME as i128;
	let pyramid: Vec<_> = (0..3).map(|index| group(&PYRAMID, index * 9 * FRAME, FRAME)).collect();
	assert_eq!(leading_steps(2, &pyramid, &[]), [2 * frame, frame, frame]);
	assert_eq!(track_dts(2, &pyramid, &[])[1][..3], [7 * frame, 8 * frame, 9 * frame]);
	let ibbp: Vec<_> = (0..3)
		.map(|index| group(&[0, 3, 1, 2, 6, 4, 5], index * 7 * FRAME, FRAME))
		.collect();
	assert_eq!(leading_steps(1, &ibbp, &[]), [3 * frame, frame, frame]);
}

/// A frame period that changes between groups narrows the step so the leading frames still
/// fit after the group before, and a stall between groups never widens it.
#[test]
fn leading_frames_fit_a_changing_cadence() {
	let frame = FRAME as i128;
	let fast = |at: u64| group(&PYRAMID, at, FRAME / 2);
	let slow = |at: u64| group(&PYRAMID, at, FRAME);
	// 50 fps to 25: the gap after the fast group is a fast frame and a half per leading frame.
	assert_eq!(
		leading_steps(2, &[fast(0), slow(9 * FRAME / 2)], &[]),
		[frame, frame / 2]
	);
	// 25 fps to 50: the slow cadence fits, so the fast group's leading frames keep it.
	assert_eq!(leading_steps(2, &[slow(0), fast(9 * FRAME)], &[]), [2 * frame, frame]);
	// A stall of a hundred frames still steps a frame apart.
	let stalled = track_dts(2, &[slow(0), slow(109 * FRAME)], &[]);
	assert_eq!(stalled[1][..3], [107 * frame, 108 * frame, 109 * frame]);
}

/// A group of no more than depth + 1 frames shows no cadence, so the next one's leading frames
/// step a tick apart, and exports that read the short group differently agree from there.
#[test]
fn a_short_group_leaves_a_tick_and_joiners_converge() {
	let groups: Vec<_> = [
		vec![0, 4, 2, 1, 3, 8, 6, 5, 7],
		vec![9, 11],
		(12..21).collect(),
		(21..30).collect(),
	]
	.into_iter()
	.map(|order| group(&order, 0, FRAME))
	.collect();
	let early = track_dts(2, &groups, &[]);
	let late = track_dts(2, &groups[1..], &[]);
	assert_ne!(early[1], late[0]);
	let frame = FRAME as i128;
	assert_eq!(early[2][..3], [12 * frame - 2, 12 * frame - 1, 12 * frame]);
	assert_eq!(early[2..], late[1..]);
	// Joiners whose first groups are both whole agree from the second.
	let pyramid: Vec<_> = (0..4).map(|index| group(&PYRAMID, index * 9 * FRAME, FRAME)).collect();
	let (early, late) = (track_dts(2, &pyramid, &[]), track_dts(2, &pyramid[1..], &[]));
	assert_ne!(early[1], late[0]);
	assert_eq!(early[2..], late[1..]);
}

/// With no group before on the timeline, a restart or a group that steps back unmarked, the
/// leading frames keep the cadence from before rather than pile up a tick apart.
#[test]
fn a_new_timeline_keeps_the_cadence() {
	let frame = FRAME as i128;
	let groups = [group(&PYRAMID, 100 * FRAME, FRAME), group(&PYRAMID, 0, FRAME)];
	assert_eq!(leading_steps(2, &groups, &[1]), [2 * frame, frame]);
	let unmarked = track_dts(2, &groups, &[]);
	assert_eq!(unmarked[1][..3], [-2 * frame, -frame, 0]);
	// A gap of no more than a tick per leading frame steps back just as well.
	let close = [group(&PYRAMID, 0, FRAME), group(&PYRAMID, 6 * FRAME + 2, FRAME)];
	assert_eq!(
		track_dts(2, &close, &[])[1][..2],
		[2 - 2 * frame + 6 * frame, 2 - frame + 6 * frame]
	);
}

/// A floor narrows the step so the leading frames fit at or above it, down to a tick.
#[test]
fn a_floor_narrows_the_leading_step() {
	let read = |floor: i128| {
		let mut clock = DeclaredClock::new(2);
		clock.floor(Floor::At(floor));
		let mut out = Vec::new();
		for pts in PYRAMID.map(|place| 100 + place * FRAME) {
			clock.push((), pts, at(pts)).unwrap();
			while let Some(((), dts, _)) = clock.pop(false).unwrap() {
				out.push(dts);
			}
		}
		out[..2].to_vec()
	};
	assert_eq!(read(-1_000_000), [100 - 4 * FRAME as i128, 100 - 2 * FRAME as i128]);
	assert_eq!(read(0), [0, 50]);
	assert_eq!(read(99), [98, 99]);
}

#[test]
fn a_zero_depth_releases_each_frame_at_its_pts() {
	let mut clock = DeclaredClock::new(0);
	for (index, pts) in [0, 1, 90_000, u64::MAX].into_iter().enumerate() {
		let source = moq_net::Timestamp::from_nanos(index as u64).unwrap();
		clock.push(pts, pts, source).unwrap();
		assert_eq!(clock.pop(false).unwrap(), Some((pts, i128::from(pts), pts)));
		assert_eq!(clock.len(), 0);
	}
	clock.push(0, 0, at(0)).unwrap_err();
}

/// Distinct source timestamps that round onto one millisecond tick, as FLV clocks them, move
/// the later frame up to the next free tick, including an exact repeat.
#[test]
fn sub_tick_ties_move_to_the_next_free_tick() {
	let micros = |micros: u64| moq_net::Timestamp::from_micros(micros).unwrap();
	let released = |depth: usize, read: &[u64]| {
		let mut clock = DeclaredClock::new(depth);
		let mut out = Vec::new();
		for &source in read {
			let source = micros(source);
			clock.push((), source.as_millis().unwrap() as u64, source)?;
			while let Some(((), dts, pts)) = clock.pop(false)? {
				out.push((dts, pts));
			}
		}
		while let Some(((), dts, pts)) = clock.pop(true)? {
			out.push((dts, pts));
		}
		crate::Result::Ok(out)
	};
	// MPEG-TS can carry a repeated timestamp one 90 kHz tick (11 µs) later.
	assert_eq!(
		released(0, &[182_815_000, 182_856_000, 182_856_011, 182_897_000]).unwrap(),
		[
			(182_815, 182_815),
			(182_856, 182_856),
			(182_857, 182_857),
			(182_897, 182_897)
		]
	);
	// A tie moved onto the next frame's tick moves that frame up in turn, however many share
	// the tick.
	assert_eq!(
		released(0, &[10_000, 10_400, 11_000, 13_000]).unwrap(),
		[(10, 10), (11, 11), (12, 12), (13, 13)]
	);
	assert_eq!(
		released(0, &[40_000, 40_011, 40_022, 40_033, 80_000]).unwrap(),
		[(40, 40), (41, 41), (42, 42), (43, 43), (80, 80)]
	);
	// Reordered frames tie the same way: the later-presented one moves.
	assert_eq!(
		released(1, &[0, 3_000, 1_000, 1_400, 4_000]).unwrap(),
		[(-3, 0), (0, 3), (1, 1), (2, 2), (3, 4)]
	);
	assert_eq!(released(0, &[10_000, 10_000]).unwrap(), [(10, 10), (11, 11)]);
	// A frame presented below one already on its tick has nowhere to go.
	released(1, &[0, 10_400, 10_000]).unwrap_err();
}

/// Flat PTS releases on successive ticks. Backward PTS fails within depth + 1 frames.
/// Neither accumulates payloads.
#[test]
fn malformed_presentation_is_refused_without_retaining_its_payload() {
	for backwards in [false, true] {
		for count in [16, 128, 1024] {
			for size in [256, 16_384] {
				let mut clock = DeclaredClock::new(2);
				let refused = (0..count).position(|index| {
					let pts = 90_000 - if backwards { index } else { 0 };
					let refused = clock.push(vec![0u8; size], pts, at(pts)).is_err()
						|| std::iter::from_fn(|| clock.pop(false).transpose()).any(|popped| popped.is_err());
					assert!(clock.len() <= 2);
					refused
				});
				assert!(
					if backwards {
						refused.is_some_and(|index| index <= 3)
					} else {
						refused.is_none()
					},
					"backwards={backwards} count={count}"
				);
			}
		}
	}
}

#[test]
fn a_declared_depth_fits_the_codec_level() {
	use hang::catalog::{H264, VideoCodec};

	let config = |codec: VideoCodec, size: Option<(u32, u32)>, reorder: u8| {
		let mut config = VideoConfig::new(codec);
		config.coded_width = size.map(|(width, _)| width);
		config.coded_height = size.map(|(_, height)| height);
		config.reorder = Some(reorder);
		config
	};
	let h264 = |level| H264 {
		profile: 100,
		constraints: 0,
		level,
		in_band: false,
	};
	let h265: VideoCodec = "hvc1.1.6.L123.B0".parse().unwrap();
	let vp9: VideoCodec = "vp09.00.10.08".parse().unwrap();
	let cases = [
		// Level 4.0's 32768 macroblocks hold four 1920x1088 frames.
		(config(h264(40).into(), Some((1920, 1080)), 4), true),
		(config(h264(40).into(), Some((1920, 1080)), 5), false),
		// Without a size, the deepest buffer any picture of the level gets.
		(config(h264(40).into(), None, 16), true),
		(config(h264(40).into(), None, 17), false),
		// Level 4.1's MaxLumaPs holds six 1920x1080 pictures, one of them the current.
		(config(h265.clone(), Some((1920, 1080)), 5), true),
		(config(h265, Some((1920, 1080)), 6), false),
		(config(vp9.clone(), None, 0), true),
		(config(vp9, None, 1), false),
	];
	for (config, valid) in cases {
		assert_eq!(depth(&config).is_ok(), valid, "{config:?}");
	}
	assert_eq!(depth(&VideoConfig::new(VideoCodec::VP8)).unwrap(), None);
}
