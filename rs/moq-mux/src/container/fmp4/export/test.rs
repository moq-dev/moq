use bytes::Bytes;

use super::*;
use crate::container::test_util::Live;

/// A well-formed source cannot publish overlapping groups. Inject the malformed batch
/// where the exporter sees it, before any adjustment to its decode time.
#[tokio::test(start_paused = true)]
async fn a_keyframe_before_the_latest_presentation_is_refused() {
	let live = Live::avc3();
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	let listing = Listing::new(&export.source, &mut export.names, live.catalog.snapshot());
	let update = Update {
		value: listing,
		at: None,
		since: None,
	};
	export.update_catalog(update).unwrap();
	let name = live.track.name();
	let key = Name {
		name: export.names.get(name).unwrap().clone(),
		text: false,
	};
	let track = export.tracks.get_mut(&key).unwrap();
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

#[test]
fn appending_a_departing_caption_keeps_a_closed_batch() {
	let mut buffer = Buffer::Empty;
	buffer.push(group_start(0));
	buffer.close();
	buffer.append(group_start(1));
	assert!(buffer.is_closed());
	assert_eq!(buffer.take().map(|batch| batch.frames.len()), Some(2));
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

fn measure_fmp4_fragments(
	count: usize,
	name_len: usize,
	frames: usize,
) -> (crate::allocation::Usage, super::super::stats::Export) {
	use crate::catalog::hang::Wire;
	use crate::container::Kind;
	use hang::catalog::{AAC, AudioConfig};

	let rt = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap();

	let (mut export, _keep) = rt.block_on(async {
		let (origin, driver) = moq_net::origin::Producer::new(Default::default());
		let driver = tokio::spawn(moq_net::clock::run(driver));
		let route = origin
			.route("alloc-test", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let mut catalog = crate::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		let stream = catalog.consume().unwrap();
		let reserved = catalog.reserve();
		let pad = "n".repeat(name_len - 5);
		let mut tracks = Vec::with_capacity(count);
		for index in 0..count {
			let info = catalog.track_info(hang::catalog::PRIORITY.audio);
			let track = route
				.broadcast()
				.create_track(format!("{pad}{index:05}"), info)
				.unwrap();
			let mut config = AudioConfig::new(AAC { profile: 2 }, 44100, 2);
			config.description = Some(Bytes::from_static(&[0x12, 0x10]));
			tracks.push(reserved.audio(track, Wire::legacy(Kind::Audio), config).unwrap());
		}
		drop(reserved);
		for index in 0..frames {
			for track in &mut tracks {
				let timestamp = Timestamp::from_millis(index as u64 * 20).unwrap();
				let frame = Frame::new(timestamp, Bytes::from_static(b"audio-frame"));
				track.write(frame.with_keyframe(index == 0)).unwrap();
			}
		}
		let ended: Vec<_> = tracks.into_iter().map(|track| track.finish().unwrap()).collect();
		catalog.finish().unwrap();
		route.announce().unwrap();
		let resolved = origin.consume().request("alloc-test", None).await.unwrap();
		let source = crate::Source::new(origin.consume(), resolved);
		let mut export = Export::new(source, stream).with_fragment_duration(Duration::ZERO);
		// Emit the init segment before measuring per-fragment heap traffic.
		let init = export.next_chunk().await.unwrap().expect("init segment");
		assert!(init.init().is_some());
		(export, (ended, catalog, route, origin, driver))
	});

	let (emitted, usage) = crate::allocation::measure(|| {
		rt.block_on(async {
			let mut fragments = 0usize;
			while let Some(chunk) = export.next_chunk().await.unwrap() {
				assert!(chunk.fragment().is_some());
				fragments += 1;
			}
			fragments
		})
	});
	assert_eq!(emitted, count * frames);
	let stats = export.stats();
	_keep.4.abort();
	(usage, stats)
}

#[test]
fn per_fragment_allocations_do_not_grow_with_rendition_name_length() {
	// Measure the marginal cost of 32 extra fragments per track so one-time catalog
	// end/update deserialization cancels out, isolating per-fragment exporter work.
	let marginal = |count: usize, name_len: usize, extra_frames: usize| {
		let (base, _) = measure_fmp4_fragments(count, name_len, 1);
		let (more, stats) = measure_fmp4_fragments(count, name_len, 1 + extra_frames);
		(more.allocated.saturating_sub(base.allocated), stats)
	};

	// Single track: 900 KiB name across 32 additional fragments must not copy the name per fragment.
	let (short_single, short_stats) = marginal(1, 16, 32);
	let (long_single, long_stats) = marginal(1, 900_000, 32);
	assert_eq!(short_stats.tracks[&1].samples, 33);
	assert_eq!(long_stats.tracks[&1].samples, 33);
	assert_eq!(long_stats.tracks[&1].rendition.len(), 900_000);
	assert!(
		long_single <= short_single + 16 * 1024,
		"single-track 900 KiB name marginal cost {long_single} B vs {short_single} B baseline",
	);

	// Multi-track: 32 x 25 KiB names across 128 additional fragments must stay O(1) in name length.
	let (short_multi, _) = marginal(32, 16, 4);
	let (long_multi, long_multi_stats) = marginal(32, 25_000, 4);
	assert_eq!(long_multi_stats.tracks.len(), 32);
	assert_eq!(
		long_multi_stats.tracks.values().map(|track| track.samples).sum::<u64>(),
		32 * 5
	);
	assert!(
		long_multi <= short_multi + 64 * 1024,
		"multi-track 32x25 KiB names marginal cost {long_multi} B vs {short_multi} B baseline",
	);
}

#[tokio::test(start_paused = true)]
async fn removed_renditions_are_pruned_from_interned_names_before_init() {
	let live = Live::avc3();
	let mut export = Export::new(live.source().await, live.catalog_stream().await);
	let listing = Listing::new(&export.source, &mut export.names, live.catalog.snapshot());
	export
		.update_catalog(Update {
			value: listing,
			at: None,
			since: None,
		})
		.unwrap();
	let name = live.track.name().to_string();
	assert!(export.names.get(&name).is_some());

	let empty = Listing::new(&export.source, &mut export.names, Catalog::default());
	export
		.update_catalog(Update {
			value: empty,
			at: None,
			since: None,
		})
		.unwrap();
	assert!(
		export.names.get(&name).is_none(),
		"unreferenced name should be pruned from the interning table"
	);
}

#[tokio::test(start_paused = true)]
async fn removing_a_failed_late_caption_releases_its_name() {
	use crate::test_support::fmp4_export::{chunk_now, drain_now};
	let mut live = Live::avc3();
	let mut export = Export::new(live.source().await, live.catalog_stream().await).with_late_tracks();
	chunk_now(&mut export).await.init().unwrap();
	let mut text = live.add_track(".late", |catalog, name| {
		let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Utf8);
		config.container = Container::Legacy;
		catalog.modify(None).unwrap().text.renditions.insert(name, config);
	});
	text.write(Frame::new(ts(0), Bytes::from_static(b"\xff")).with_keyframe(true))
		.unwrap();
	assert!(drain_now(&mut export).await.is_empty());
	assert!(export.tracks.values().any(Fmp4Track::lost));
	live.catalog.modify(None).unwrap().text.renditions.clear();
	assert!(drain_now(&mut export).await.is_empty());
	assert!(export.names.get(text.name()).is_none());
}
