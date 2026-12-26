use bytes::Bytes;

use super::*;
use crate::container::test_util::Live;

/// A well-formed source cannot publish overlapping groups. Inject the malformed batch
/// where the exporter sees it, before any adjustment to its decode time.
#[tokio::test(start_paused = true)]
async fn a_keyframe_before_the_latest_presentation_is_refused() {
	let live = Live::avc3();
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	let listing = Listing::new(&export.source, live.catalog.snapshot());
	let update = Update {
		value: listing,
		at: None,
		since: None,
	};
	export.update_catalog(update).unwrap();
	let name = live.track.name();
	let track = export.tracks.get_mut(name).unwrap();
	track.observe(name, ts(0), true).unwrap();
	track.observe(name, ts(40_000), false).unwrap();
	assert!(track.observe(name, ts(30_000), true).is_err());
}

fn ts(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

fn duration_micros(frame: &Frame) -> u128 {
	frame.duration.unwrap().as_micros().unwrap()
}

fn frame(timestamp_us: u64, duration_us: Option<u64>) -> Frame {
	Frame {
		timestamp: ts(timestamp_us),
		decode: None,
		duration: duration_us.map(ts),
		payload: Bytes::from_static(&[0xDE, 0xAD]),
		keyframe: false,
	}
}

// A rendition moving off a track whose group already closed keeps that fragment.
#[test]
fn closing_a_closed_buffer_keeps_its_frames() {
	let mut buffer = Buffer::Empty;
	buffer.push(group_start(0));
	buffer.close();
	buffer.close();
	assert!(buffer.is_closed());
	assert_eq!(buffer.take().map(|batch| batch.frames.len()), Some(1));
}

/// A frame that opens a group. Every group starts with a keyframe, so this is what
/// the far side of a group boundary looks like to `infer_missing_durations`.
fn group_start(timestamp_us: u64) -> Frame {
	Frame {
		keyframe: true,
		..frame(timestamp_us, None)
	}
}

#[test]
fn infer_missing_durations_uses_default_for_trailing_sample() {
	let mut frames = vec![frame(0, Some(0)), frame(41_667, None), frame(83_334, None)];
	infer_missing_durations(
		&mut frames,
		None,
		Duration::from_millis(33),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(41_667)));
	assert_eq!(frames[1].duration, Some(ts(41_667)));
	assert_eq!(frames[2].duration, Some(ts(33_000)));
	assert_eq!(
		fragment_duration(
			&frames,
			Duration::from_millis(33),
			frames[0].duration.unwrap().scale().unwrap()
		)
		.unwrap(),
		Duration::from_micros(116_334)
	);
}

#[test]
fn infer_missing_duration_uses_default_for_single_frame() {
	let mut frames = vec![frame(83_333, Some(0))];
	infer_missing_durations(
		&mut frames,
		None,
		Duration::from_millis(40),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(40_000)));
	assert_eq!(
		fragment_duration(
			&frames,
			Duration::from_millis(40),
			frames[0].duration.unwrap().scale().unwrap()
		)
		.unwrap(),
		Duration::from_millis(40)
	);
}

/// The duration cap splits a GOP across fragments, so the successor is a delta frame
/// in the SAME group. In video that presents in decode order that one is a real bound
/// and is still used.
#[test]
fn infer_trailing_duration_from_successor_frame() {
	let successor = frame(83_334, None);
	let mut frames = vec![frame(41_667, None)];
	infer_missing_durations(
		&mut frames,
		Some(&successor),
		Duration::from_millis(33),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(41_667)));
	assert_eq!(
		fragment_duration(
			&frames,
			Duration::from_millis(33),
			frames[0].duration.unwrap().scale().unwrap()
		)
		.unwrap(),
		Duration::from_micros(41_667)
	);
}

/// Video that may reorder, cut inside a GOP, cannot tell a reference frame's gap to the
/// B-frames decoded after it from a duration, so no inferred duration there exceeds the
/// cadence. A shorter gap still times its frame, and a stated duration is kept.
#[test]
fn a_partial_gop_caps_inferred_durations_at_the_cadence() {
	let successor = frame(100_000, None);
	let mut frames = vec![frame(0, Some(50_000)), frame(10_000, None), frame(20_000, None)];
	infer_missing_durations(
		&mut frames,
		Some(&successor),
		Duration::from_millis(33),
		moq_net::Timescale::MICRO,
		Run::PartialGop,
	)
	.unwrap();

	let durations: Vec<_> = frames.iter().map(duration_micros).collect();
	assert_eq!(durations, vec![50_000, 10_000, 33_000]);
}

/// The last frame lands 11 us after its predecessor, the one-tick 90 kHz bump ffmpeg gives
/// a repeated DTS. Both quantize to one output tick, so the earlier frame falls back to
/// the cadence, as it does for a repeated timestamp.
#[test]
fn inferred_microsecond_clock_carries_fractional_ticks_forward() {
	let timescale = moq_net::Timescale::new(30_000).unwrap();
	let mut frames = vec![
		frame(0, None),
		frame(33_333, None),
		frame(66_667, None),
		frame(66_678, None),
	];
	infer_missing_durations(
		&mut frames,
		None,
		Duration::from_nanos(33_333_333),
		timescale,
		Run::Whole,
	)
	.unwrap();

	let durations: Vec<_> = frames
		.iter()
		.map(|frame| {
			let duration = frame.duration.unwrap();
			(duration.value(), duration.scale())
		})
		.collect();
	assert_eq!(durations, vec![(1_000, Some(timescale)); 4]);
}

/// The regression for the stalled HLS player: a subscriber that got a stale cached group
/// and then jumped to live sees a huge gap across the boundary. That gap is a
/// discontinuity, not a duration, so the frame before it must NOT swallow it -- it
/// takes `default_frame` and the fragment stays one frame long.
#[test]
fn infer_stops_at_a_group_boundary() {
	let next_group = group_start(2_405_070_000);
	let mut frames = vec![frame(63_244, None)];
	infer_missing_durations(
		&mut frames,
		Some(&next_group),
		Duration::from_millis(33),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(33_000)));
	assert_eq!(
		fragment_duration(
			&frames,
			Duration::from_millis(33),
			frames[0].duration.unwrap().scale().unwrap()
		)
		.unwrap(),
		Duration::from_millis(33)
	);
}

/// The HLS fetch origin concatenates a segment's groups into one fragment, so a
/// boundary can sit interior to `frames`. It bounds the frame before it just the
/// same.
#[test]
fn infer_stops_at_an_interior_group_boundary() {
	let mut frames = vec![frame(0, None), frame(21_333, None), group_start(600_000_000)];
	infer_missing_durations(
		&mut frames,
		None,
		Duration::from_millis(21),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(21_333)), "same group, real delta");
	assert_eq!(duration_micros(&frames[1]), 21_000, "bounded by the next group");
	assert_eq!(duration_micros(&frames[2]), 21_000, "nothing after it at all");
}

/// The HLS fetch origin concatenates a segment's groups, and for audio those are often
/// one packet each -- so EVERY packet sits at a boundary and none of them may be timed
/// by the next. Opus states its own duration, which is what keeps that exact instead of
/// dropping each packet onto the ~21.3 ms `1024/sample_rate` fallback.
#[test]
fn codec_durations_keep_one_packet_groups_exact() {
	// 20 ms of 48 kHz stereo Opus: TOC config 15 (SILK/WB 20 ms), one frame.
	let packet = Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]);
	let mut frames: Vec<Frame> = (0..3)
		.map(|i| Frame {
			payload: packet.clone(),
			..group_start(i * 20_000)
		})
		.collect();

	apply_codec_durations(&mut frames, true);
	infer_missing_durations(
		&mut frames,
		None,
		Duration::from_micros(21_333),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	for f in &frames {
		assert_eq!(
			f.duration.unwrap().as_micros().unwrap(),
			20_000,
			"TOC duration, not the fallback"
		);
	}
}

/// A rewind across a group boundary bounds nothing here, so it must not veto
/// inference for the frames that do have an in-group successor.
#[test]
fn infer_ignores_a_rewound_group_boundary() {
	let next_group = group_start(0);
	let mut frames = vec![frame(1_000_000, None), frame(1_033_000, None)];
	infer_missing_durations(
		&mut frames,
		Some(&next_group),
		Duration::from_millis(50),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(
		frames[0].duration,
		Some(ts(33_000)),
		"in-group delta survives the rewind"
	);
	assert_eq!(duration_micros(&frames[1]), 50_000, "last in group falls back");
}

#[test]
fn infer_missing_durations_avoids_non_monotonic_pts() {
	let successor = frame(66_000, None);
	let mut frames = vec![frame(0, None), frame(99_000, None), frame(33_000, None)];
	infer_missing_durations(
		&mut frames,
		Some(&successor),
		Duration::from_millis(33),
		moq_net::Timescale::MICRO,
		Run::Whole,
	)
	.unwrap();

	assert_eq!(frames[0].duration, Some(ts(33_000)));
	assert_eq!(frames[1].duration, Some(ts(33_000)));
	assert_eq!(frames[2].duration, Some(ts(33_000)));
	assert_eq!(
		fragment_duration(
			&frames,
			Duration::from_millis(33),
			frames[0].duration.unwrap().scale().unwrap()
		)
		.unwrap(),
		Duration::from_micros(99_000)
	);
}

// Import already applied the source edit to Hang timestamps. Export must discard it
// before encode_init rebuilds any codec-specific presentation shift.
#[test]
fn extract_init_strips_edit_lists() {
	use mp4_atom::Encode;

	let trak = mp4_atom::Trak {
		edts: Some(mp4_atom::Edts {
			elst: Some(mp4_atom::Elst {
				entries: vec![mp4_atom::ElstEntry::default()],
			}),
		}),
		..Default::default()
	};
	let moov = mp4_atom::Moov {
		trak: vec![trak],
		..Default::default()
	};
	let mut init = Vec::new();
	moov.encode(&mut init).unwrap();

	let mut traks = Vec::new();
	let mut trexs = Vec::new();
	let mut ftyp = None;
	extract_init(&Bytes::from(init), 1, None, &mut ftyp, &mut traks, &mut trexs).unwrap();

	assert_eq!(traks.len(), 1);
	assert!(traks[0].edts.is_none(), "the source edit must not be applied twice");
}

// tkhd.duration is in the movie timescale, which the merged moov replaces with its own. A
// duration carried over from the source is then read at a scale it wasn't written in: a 30
// second track authored at a 1 kHz movie scale reads as 0.625s once the moov says 48 kHz.
#[test]
fn extract_init_clears_a_stale_track_duration() {
	use mp4_atom::Encode;

	let moov = mp4_atom::Moov {
		mvhd: mp4_atom::Mvhd {
			timescale: 1_000,
			..Default::default()
		},
		trak: vec![mp4_atom::Trak {
			tkhd: mp4_atom::Tkhd {
				duration: Some(30_000), // 30s at the source's 1 kHz movie scale
				..Default::default()
			},
			mdia: mp4_atom::Mdia {
				mdhd: mp4_atom::Mdhd {
					timescale: 48_000,
					..Default::default()
				},
				..Default::default()
			},
			..Default::default()
		}],
		..Default::default()
	};
	let mut init = Vec::new();
	moov.encode(&mut init).unwrap();

	let mut traks = Vec::new();
	let mut trexs = Vec::new();
	let mut ftyp = None;
	extract_init(&Bytes::from(init), 1, None, &mut ftyp, &mut traks, &mut trexs).unwrap();

	assert_eq!(traks.len(), 1);
	assert_eq!(
		traks[0].tkhd.duration, None,
		"a live fragmented init declares an unknown duration"
	);
}
