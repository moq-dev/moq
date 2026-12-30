//! Decode times for pictures that present out of order.

use super::*;

/// A real broadcast contribution feed (Ateme Kyrion, H.264 1080i with ~86 B-frames)
/// must come out of the exporter with an authored decode timeline. The exporter authors one from
/// the reordering the SPS declares and the stream shows, so the video PES carry a DTS that is both strictly increasing and never after the PTS in
/// decode order. Also assert the reorder was real (non-monotonic PTS in the source).
#[tokio::test(start_paused = true)]
async fn export_bframe_video_authors_dts() {
	let data = include_bytes!("../test_data/scte35/kyrion_dirtystart.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	// `import` and `catalog` stay alive: retained tracks the exporter subscribes to.
	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	// Collect (pts, dts) for the H.264 video PID in transport (decode) order.
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut video_pid = None;
	let mut pts = Vec::new();
	let mut authored = 0usize;
	let mut effective = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) if video_pid.is_none() => {
				video_pid = pmt
					.es_info
					.iter()
					.find(|e| e.stream_type == StreamType::H264)
					.map(|e| e.elementary_pid);
			}
			Some(TsPayload::PesStart(pes)) if Some(packet.header.pid) == video_pid => {
				let p = pes.header.pts.expect("video PES carried no PTS").as_u64();
				let d = pes.header.dts.map(|t| t.as_u64());
				if d.is_some() {
					authored += 1;
				}
				effective.push(d.unwrap_or(p));
				pts.push(p);
			}
			_ => {}
		}
	}

	assert!(video_pid.is_some(), "missing H.264 video PMT entry");
	assert!(pts.len() > 50, "expected the full feed, got {} frames", pts.len());
	// The source is genuinely reordered: PTS dips in decode order (B-frames).
	assert!(
		pts.windows(2).any(|w| w[1] < w[0]),
		"fixture must carry reordered B-frames"
	);
	// The exporter authored a decode timeline (the decode clock trails the PTS).
	assert!(authored > 0, "no DTS authored for a B-frame stream");
	// Strictly increasing (removes the `+igndts` requirement) and never after presentation
	// (the SPS's depth bounds how far ahead the decode clock looks).
	for (i, win) in effective.windows(2).enumerate() {
		assert!(win[1] > win[0], "DTS not strictly increasing at frame {i}: {win:?}");
	}
	for (i, (&d, &p)) in effective.iter().zip(pts.iter()).enumerate() {
		assert!(d <= p, "DTS {d} after PTS {p} at frame {i}");
	}
}

/// A rendition whose catalog declares no reorder, presenting from PTS zero with an SPS declaring
/// a reorder depth of one, decodes its leading frame a frame period before zero and every later
/// one a frame period apart, each unit arriving before it decodes.
#[tokio::test(start_paused = true)]
async fn export_inferred_reorder_starts_before_zero() {
	let (frames, _) = export_reordered_with_sdt(crate::codec::h264::fixtures::SPS_IPB).await;
	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let timing = video_pes_timing(&bytes);
	// The track never finishes, so the clock still holds the frames its last reorder span covers.
	assert_eq!(timing.len(), 122);
	// The first frame presents at the timeline's zero; read every DTS signed from it.
	let zero = timing[0].0;
	let decode: Vec<i64> = timing
		.iter()
		.map(|&(_, dts)| ((dts.wrapping_sub(zero) << 31) as i64) >> 31)
		.collect();
	let cadence: Vec<i64> = (-1..121).map(|frame| frame * 40 * 90).collect();
	assert_eq!(decode, cadence);
	// Every unit but the last, which no PCR follows.
	assert_eq!(assert_on_time(&frames), timing.len() - 1);
}

#[tokio::test(start_paused = true)]
async fn export_trims_leading_pictures_after_each_delivery_break() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	catalog.modify(None).unwrap().video.renditions.insert(
		"video".into(),
		VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		}),
	);
	let format = HangWire::legacy(Kind::Video);
	// Appended groups follow on with nothing between; the last is created past a lost run, which
	// the fill handler held here leaves a hole rather than skipped.
	let requests = track.requests();
	for (appended, stamps) in [
		(true, vec![100, 80, 90, 110]),
		(true, vec![200, 180, 190, 210]),
		(false, vec![400, 380, 390, 410]),
	] {
		let mut group = match appended {
			true => Lazy::new(&track),
			false => {
				let from = track.largest().map_or(0, |largest| largest.group + 1);
				let key = crate::start::key(&track, Timestamp::from_millis(stamps[0]).unwrap()).unwrap();
				requests.drop_groups(from..key).unwrap();
				Lazy::creating(&track, &requests)
			}
		};
		let frames: Vec<_> = stamps
			.into_iter()
			.enumerate()
			.map(|(index, ms)| Frame {
				timestamp: Timestamp::from_millis(ms).unwrap(),
				decode: None,
				duration: None,
				keyframe: index == 0,
				payload: if index == 0 {
					annexb(&[SPS, PPS, &[0x65, 0xab, 0xcd]])
				} else {
					annexb(&[&[0x41, 0xab, 0xcd]])
				},
			})
			.collect();
		format.write(&mut group.writer(), &frames).unwrap();
		group.finish().unwrap();
	}
	let _track = track.finish().unwrap();
	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let bytes: Vec<u8> = drain_frames(&mut export)
		.await
		.iter()
		.flat_map(|frame| frame.payload.iter().copied())
		.collect();
	let (video, _) = collect_pes_pts(&bytes);
	let expected: Vec<_> = [100, 110, 200, 180, 190, 210, 400, 410]
		.into_iter()
		.map(|ms| ms * 90)
		.collect();
	assert_eq!(
		video, expected,
		"continuous leading pictures survive; only join and later-hole orphans are trimmed"
	);
	let stats = export.stats().release;
	assert_eq!(
		(stats.dropped, stats.trimmed),
		(2, 2),
		"the join's orphans precede the output; the hole's are lost in it"
	);
}

/// A frame dropped for missing its deadline takes the leading pictures of the keyframe the
/// track resumes at with it, though nothing was lost upstream.
#[tokio::test(start_paused = true)]
async fn export_trims_leading_pictures_after_a_late_drop() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	catalog.modify(None).unwrap().video.renditions.insert(
		"video".into(),
		VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		}),
	);
	let mut video = Producer::new(track, HangWire::legacy(Kind::Video));
	let mut export = open_export(crate::source::announced(&consumer).await, Duration::from_millis(500))
		.await
		.unwrap();
	let start = kio::clock::now();
	let mut out = Vec::new();
	// (arrival, PTS) in milliseconds, in decode order. The second group acquires the clock.
	// Its 160 ms picture stalls past its deadline, before the next group exists for the
	// source to skip to. That group arrives on time with its 1920 and 1960 ms leading pictures.
	for (at, pts, keyframe) in [
		(0, 0, true),
		(40, 40, false),
		(80, 80, true),
		(120, 120, false),
		(1000, 160, false),
		(2000, 2000, true),
		(2000, 1920, false),
		(2000, 1960, false),
		(2040, 2040, false),
		(2080, 2080, true),
		(2080, 2060, false),
		(2120, 2120, false),
	] {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(at))).await;
		// Finding the source empty dates the next frame's arrival.
		out.extend(poll_frames(&mut export));
		video
			.write(Frame {
				timestamp: Timestamp::from_millis(pts).unwrap(),
				decode: None,
				duration: None,
				keyframe,
				payload: if keyframe {
					annexb(&[SPS, PPS, &[0x65, 0xab, 0xcd]])
				} else {
					annexb(&[&[0x41, 0xab, 0xcd]])
				},
			})
			.unwrap();
		out.extend(poll_frames(&mut export));
	}
	let _finished = video.finish().unwrap();
	out.extend(drain_frames(&mut export).await);
	let bytes: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let (pts, _) = collect_pes_pts(&bytes);
	let expected: Vec<_> = [0, 40, 80, 120, 2000, 2040, 2080, 2060, 2120]
		.into_iter()
		.map(|ms| ms * 90)
		.collect();
	assert_eq!(pts, expected, "only the resumed keyframe's leading pictures go");
	assert_eq!(export.dropped(), 3, "the late picture and the two it orphaned");
}

/// MPEG-2 video carried whole resumes after a late picture at its next sequence header, not
/// at the next picture, which references the dropped one.
#[tokio::test(start_paused = true)]
async fn export_resumes_whole_mpeg2_video_at_a_sequence_header() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut aac = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
	aac.description = Some(Bytes::from_static(&[0x11, 0x90]));
	aac.container = Container::Legacy;
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert("audio".into(), aac);
	let mut audio = Producer::new(track, HangWire::legacy(Kind::Audio));
	let track = broadcast
		.create_track("video.ts", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut entry = tscat::Track::new(PLACED_PID);
	entry.pes_packet = Some(tscat::PesPacket::new(0x02));
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert("video.ts".into(), entry);
	let mut video = Producer::new(track, HangWire::legacy(Kind::Data));
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		Duration::from_millis(500),
	)
	.await
	.unwrap();

	// (arrival, PTS) in milliseconds, and whether a sequence header opens a group. The 120 ms
	// picture stalls past its deadline; the two pictures after it still reference it.
	let pictures = [
		(0, 0, true),
		(40, 40, false),
		(80, 80, false),
		(1000, 120, false),
		(2000, 2000, false),
		(2040, 2040, false),
		(2080, 2080, true),
		(2120, 2120, false),
	];
	let start = kio::clock::now();
	let (mut out, mut sample) = (Vec::new(), 0);
	for (index, (at, pts, sequence)) in pictures.into_iter().enumerate() {
		// The audio arrives on time throughout, so only the video is late.
		while sample * AUDIO_US <= at * 1_000 {
			kio::clock::sleep_until(start.saturating_add(Duration::from_micros(sample * AUDIO_US))).await;
			out.extend(poll_frames(&mut export));
			audio
				.write(Frame {
					timestamp: Timestamp::from_micros(sample * AUDIO_US).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from(vec![sample as u8; 180]),
					keyframe: sample.is_multiple_of(AUDIO_GROUP),
				})
				.unwrap();
			sample += 1;
		}
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(at))).await;
		out.extend(poll_frames(&mut export));
		let mut payload = if sequence { vec![0, 0, 1, 0xb3] } else { Vec::new() };
		payload.extend_from_slice(&[0, 0, 1, 0x00, index as u8]);
		video
			.write(Frame {
				timestamp: Timestamp::from_millis(pts).unwrap(),
				decode: None,
				duration: None,
				keyframe: sequence,
				payload: Bytes::from(pes_with(0xe0, 0x80, 0x80, &clock_field(2, pts * 90), 0, &payload)),
			})
			.unwrap();
		out.extend(poll_frames(&mut export));
	}
	let _finished = audio.finish().unwrap();
	let _finished = video.finish().unwrap();
	out.extend(drain_frames(&mut export).await);

	// Each picture's last byte is its index.
	let sent: Vec<u8> = placed_out(&out).iter().map(|pes| *pes.bytes.last().unwrap()).collect();
	assert_eq!(sent, [0, 1, 2, 6, 7]);
}

/// The export decodes a broadcast feed exactly where its encoder did. The Kyrion capture is
/// field-coded 1080i, two fields a frame, with B-frames: the decode clock steps a field at a
/// time, so a held-back picture count would decode it half as early as a frame-coded stream,
/// and its leading pictures would bunch one tick apart.
#[tokio::test(start_paused = true)]
async fn export_decodes_where_the_source_did() {
	let data = include_bytes!("../test_data/scte35/kyrion_dirtystart.ts");
	let source: std::collections::BTreeMap<u64, u64> = video_pes_timing(data).into_iter().collect();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();
	let ts = drain(consumer).await;

	let exported = video_pes_timing(&ts);
	assert!(
		exported.len() > 100,
		"expected the full feed, got {} frames",
		exported.len()
	);
	// The capture ends mid-reorder, so the last frame's slot is one the encoder filled with a
	// picture past the end. Timestamps cross MoQ in microseconds, so each is within a tick.
	for (i, &(pts, dts)) in exported[..exported.len() - 1].iter().enumerate() {
		let (_, &want) = source
			.range(pts - 1..=pts + 1)
			.next()
			.unwrap_or_else(|| panic!("frame {i} presented at {pts} is not in the source"));
		assert!(
			dts.abs_diff(want) <= 2,
			"frame {i} decodes at {dts}, the source at {want}"
		);
	}
}

/// A rendition that declares its reorder depth decodes each group from that group's frames: its
/// first frames a frame period apart below its earliest presentation, wrapping the 33-bit DTS
/// below the timeline's zero, and the rest at its presentation slots. The first group, presenting
/// from zero, steps that way too, its leading frames decoding before the timeline's zero.
#[tokio::test(start_paused = true)]
async fn export_declared_reorder_decodes_each_group_from_its_frames() {
	let (mut export, _keep) = export_declared(2, &[&[0, 160, 80, 40, 120], &[400, 560, 480, 440, 520]]).await;
	let bytes: Vec<u8> = drain_frames(&mut export)
		.await
		.iter()
		.flat_map(|frame| frame.payload.iter().copied())
		.collect();
	let wrap = 1 << 33;
	let ms = |ms: u64| ms * 90;
	assert_eq!(
		video_pes_timing(&bytes),
		[
			(ms(0), wrap - ms(160)),
			(ms(160), wrap - ms(80)),
			(ms(80), 0),
			(ms(40), ms(40)),
			(ms(120), ms(80)),
			(ms(400), ms(320)),
			(ms(560), ms(360)),
			(ms(480), ms(400)),
			(ms(440), ms(440)),
			(ms(520), ms(480)),
		]
	);
}

/// H.264 with B-frames whose SPS declares neither a reorder depth nor a picture rate, under a
/// catalog declaring no `reorder`, `jitter` or `framerate`, still decodes every picture at or
/// before it is presented: the clock holds as many pictures as the level reorders at its size,
/// and decodes each that many of its picture period early. So exports agree on every DTS
/// whichever group they start at.
#[tokio::test(start_paused = true)]
async fn export_undeclared_bframes_decode_before_they_present() {
	// I P B B in decode order, 40 ms pictures, a second in. Level 3.1 holds five 720p frames.
	let group = |start: u64| -> Vec<u64> {
		[0, 3, 1, 2, 6, 4, 5, 9, 7, 8]
			.iter()
			.map(|f| 1_000 + 40 * (start + f))
			.collect()
	};
	let groups: Vec<Vec<u64>> = (0..3).map(|g| group(10 * g)).collect();
	let groups: Vec<&[u64]> = groups.iter().map(Vec::as_slice).collect();
	let mut config = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
		in_band: true,
	});
	config.coded_width = Some(1280);
	config.coded_height = Some(720);
	let mut timings = Vec::new();
	for from in [0, 1] {
		let (mut export, _keep) = export_video(config.clone(), &groups[from..]).await;
		let bytes: Vec<u8> = drain_frames(&mut export)
			.await
			.iter()
			.flat_map(|frame| frame.payload.iter().copied())
			.collect();
		let timing = video_pes_timing(&bytes);
		assert_eq!(timing.len(), 10 * groups[from..].len());
		for pair in timing.windows(2) {
			assert!(pair[0].1 < pair[1].1, "{timing:?}");
		}
		for &(pts, dts) in &timing {
			assert!(dts <= pts, "{timing:?}");
		}
		// Each picture decodes at its presentation slot, five pictures early.
		let mut slots: Vec<u64> = timing.iter().map(|&(pts, _)| pts).collect();
		slots.sort();
		let dts: Vec<u64> = timing.iter().map(|&(_, dts)| dts).collect();
		let want: Vec<u64> = slots.iter().map(|slot| slot - 5 * 40 * 90).collect();
		assert_eq!(dts, want, "starting at group {from}");
		timings.push(timing);
	}
	assert_eq!(timings[0][10..], timings[1][..]);
}

/// An H.264 rendition at level 3.0 under an SPS declaring no VUI, omitting the coded size, which
/// only its avcC or, when `in_band`, its first keyframe carries.
fn unsized_config(in_band: bool) -> VideoConfig {
	use crate::codec::h264::fixtures::{PPS, SPS_NO_VUI};

	let mut config = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1e,
		in_band,
	});
	if !in_band {
		let (sps, pps) = (Bytes::from_static(SPS_NO_VUI), Bytes::from_static(PPS));
		config.description = Some(crate::codec::h264::build_avcc(&[sps], &[pps]).unwrap());
	}
	config
}

/// Export one group of B-frames under an SPS declaring no VUI, with a catalog that omits the coded
/// size, checking that each decodes at or before it presents. The opening pictures reorder nothing
/// and are read before the catalog `update`, so only the level bounds the B-frames after it.
async fn unsized_decodes_before_it_presents(in_band: bool, update: impl FnOnce(&mut VideoConfig)) {
	use crate::codec::h264::fixtures::{PPS, SPS_NO_VUI};

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = unsized_config(in_band);
	let mut publish = |config: &VideoConfig| {
		let mut guard = catalog.modify(None).unwrap();
		guard.video.renditions.insert("video".into(), config.clone());
	};
	publish(&config);

	let mut video = Producer::new(track, HangWire::legacy(Kind::Video));
	// 40 ms pictures, a second in.
	let mut write = |index: u64| {
		let nals: &[&[u8]] = match (index, in_band) {
			(0, true) => &[SPS_NO_VUI, PPS, &[0x65, 0xab, 0xcd]],
			(0, false) => &[&[0x65, 0xab, 0xcd]],
			_ => &[&[0x41, 0xab, 0xcd]],
		};
		let payload = if in_band { annexb(nals) } else { length_prefixed(nals) };
		video
			.write(Frame {
				timestamp: Timestamp::from_millis(1_000 + 40 * index).unwrap(),
				decode: None,
				duration: None,
				payload,
				keyframe: index == 0,
			})
			.unwrap();
	};

	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	(0..8).for_each(&mut write);
	let mut frames = drain_frames(&mut export).await;
	update(&mut config);
	publish(&config);
	frames.extend(drain_frames(&mut export).await);
	// P B B in decode order.
	for next in (8..23).step_by(3) {
		[next + 2, next, next + 1].into_iter().for_each(&mut write);
	}
	video.finish_in_place().unwrap();
	catalog.finish().unwrap();
	frames.extend(drain_frames(&mut export).await);

	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let timing = video_pes_timing(&bytes);
	assert_eq!(timing.len(), 23, "every picture went out");
	for &(pts, dts) in &timing {
		assert!(dts <= pts, "{timing:?}");
	}
}

/// A catalog that omits the coded size still bounds the reordering by the level, at the size in
/// the catalog's avcC.
#[tokio::test(start_paused = true)]
async fn an_unsized_avc1_decodes_before_it_presents() {
	unsized_decodes_before_it_presents(false, |_| {}).await;
}

/// An in-band track learns its size only from its first keyframe, after the catalog was read.
#[tokio::test(start_paused = true)]
async fn an_unsized_avc3_decodes_before_it_presents() {
	unsized_decodes_before_it_presents(true, |_| {}).await;
}

/// A catalog update after the first keyframe, still omitting the size, keeps the one it carried.
#[tokio::test(start_paused = true)]
async fn a_catalog_update_keeps_the_resolved_size() {
	for in_band in [false, true] {
		let jitter = |config: &mut VideoConfig| config.jitter = Some(Duration::from_millis(80));
		unsized_decodes_before_it_presents(in_band, jitter).await;
	}
}

/// Export, padded, a rendition declaring a reorder depth of two whose two [`PYRAMID`] groups of
/// `frame` ms frames present from `start`, in ms, with [`Export::clock`] after each frame.
async fn export_declared_pyramid(start: u64, frame: u64) -> (Vec<Frame>, Vec<Timestamp>) {
	let duration = frame;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
		in_band: true,
	});
	config.reorder = Some(2);
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("video".into(), config);
	let mut producer = Producer::new(track, HangWire::legacy(Kind::Video));
	for group in 0..2 {
		for (at, &frame) in PYRAMID.iter().enumerate() {
			producer
				.write(Frame {
					timestamp: Timestamp::from_millis(start + (group * GOP + frame) * duration).unwrap(),
					decode: None,
					duration: None,
					keyframe: at == 0,
					payload: match at {
						0 => annexb(&[SPS, PPS, &[0x65; 3_000]]),
						_ => annexb(&[&[0x41; 400]]),
					},
				})
				.unwrap();
		}
	}
	producer.finish_in_place().unwrap();
	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay()
		.with_mux_rate(1_000_000)
		.unwrap();
	// As `drain_frames` does, reading the clock after each frame.
	let mut frames = Vec::new();
	let mut clocks = Vec::new();
	loop {
		if let Some(deadline) = export.next_due() {
			kio::clock::sleep_until(deadline).await;
		}
		match kio::clock::timeout(Duration::from_millis(10), export.next()).await {
			Ok(Ok(Some(next))) => {
				frames.push(next);
				clocks.push(export.clock().expect("the clock of a frame out"));
			}
			Ok(Ok(None)) => break,
			Err(_) if export.next_due().is_none() => break,
			Err(_) => {}
			Ok(Err(err)) => panic!("exporter error: {err}"),
		}
	}
	assert_eq!(export.dropped(), 0, "starting at {start} ms");
	(frames, clocks)
}

/// Each video unit's DTS less its PTS, in ticks, through the 33-bit wrap.
fn decode_offsets(frames: &[Frame]) -> Vec<i64> {
	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	video_pes_timing(&bytes)
		.into_iter()
		.map(|(pts, dts)| ((dts.wrapping_sub(pts) << 31) as i64) >> 31)
		.collect()
}

/// A declared group presenting from the timeline's zero decodes as it would presenting from
/// later on: its leading frames step the frame period its first frames show, decoding before the
/// zero, and padded, each unit finishes arriving before it decodes on the clock the PCRs recover,
/// which starts below the zero with them.
#[tokio::test(start_paused = true)]
async fn declared_leading_frames_decode_before_the_timelines_zero() {
	let (zero, clocks) = export_declared_pyramid(0, 40).await;
	let (later, later_clocks) = export_declared_pyramid(10_000, 40).await;
	// The output before the media's zero stamps there, while the clock it paces on keeps counting
	// through it, one origin ahead of the media's timeline from the zero on.
	let nanos = |timestamp: Timestamp| timestamp.as_nanos().unwrap();
	let ahead = |(frame, clock): (&Frame, &Timestamp)| nanos(*clock) - nanos(frame.timestamp);
	let origin = ahead((zero.last().unwrap(), clocks.last().unwrap()));
	assert!(clocks.is_sorted() && later_clocks.is_sorted());
	assert!(
		nanos(clocks[0]) + Duration::from_secs(1).as_nanos() < origin,
		"the output opens a second before zero"
	);
	for pair in zero.iter().zip(&clocks) {
		match nanos(pair.0.timestamp) == 0 {
			true => assert!(ahead(pair) <= origin),
			false => assert_eq!(ahead(pair), origin),
		}
	}
	assert!(later.iter().zip(&later_clocks).all(|pair| ahead(pair) == origin));
	let offsets = decode_offsets(&zero);
	assert_eq!(offsets.len(), 2 * GOP as usize);
	assert_eq!(
		offsets,
		decode_offsets(&later),
		"the start at zero decodes like any other"
	);
	// The first frames held present at 0, 160 and 80 ms, so the two leading ones step 80 ms.
	assert_eq!(offsets[..3], [-160 * 90, -240 * 90, -80 * 90], "{offsets:?}");
	assert!(assert_on_time(&zero) >= offsets.len());
	assert!(assert_on_time(&later) >= offsets.len());
}

/// Leading frames decoding the longest reorder span before the timeline's zero still go out as far
/// ahead as the delay lets them, rather than the schedule's own zero holding them late.
#[tokio::test(start_paused = true)]
async fn declared_leading_frames_at_the_longest_reorder_go_out_ahead() {
	let (frames, _) = export_declared_pyramid(0, 500).await;
	let offsets = decode_offsets(&frames);
	assert_eq!(offsets[..3], [-2_000 * 90, -3_000 * 90, -1_000 * 90], "{offsets:?}");
	assert!(assert_on_time(&frames) >= offsets.len());
}

/// A declared rendition the catalog renames onto the PID of one it dropped decodes its first group
/// after the dropped one's last frame, though that group's leading frames would otherwise step two
/// frames apart: DTS never steps back on the PID.
#[tokio::test(start_paused = true)]
async fn a_track_taking_over_a_pid_decodes_after_the_one_before() {
	pid_takeover(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_pid_takeover_reads_the_new_group_before_the_old_tail() {
	pid_takeover(true).await;
}

async fn pid_takeover(backpressured: bool) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut rendition = |name: &str| {
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: true,
		});
		config.reorder = Some(2);
		let mut guard = catalog.modify(None).unwrap();
		guard.video.renditions.retain(|_, _| false);
		guard.video.renditions.insert(name.into(), config);
		guard.ext.mpegts.tracks.insert(name.into(), tscat::Track::new(0x101));
		track
	};
	let write = |track: &moq_net::track::Producer, stamps: &[u64]| {
		let mut group = Lazy::new(track);
		let frames: Vec<_> = (stamps.iter().enumerate())
			.map(|(index, &ms)| Frame {
				timestamp: Timestamp::from_millis(ms).unwrap(),
				decode: None,
				duration: None,
				keyframe: index == 0,
				payload: match index {
					0 => annexb(&[SPS, PPS, &[0x65, 0xab, 0xcd]]),
					_ => annexb(&[&[0x41, 0xab, 0xcd]]),
				},
			})
			.collect();
		HangWire::legacy(Kind::Video)
			.write(&mut group.writer(), &frames)
			.unwrap();
		group.finish().unwrap();
	};

	let old = rendition("a");
	write(&old, &[0, 160, 80, 40, 120]);
	let tail = &[200, 360, 280, 240, 320];
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap();
	let mut frames = poll_frames(&mut export);
	let mut replace = || {
		let new = rendition("b");
		write(&new, &[400, 560, 480, 440, 520]);
		new
	};
	let (new, _old) = if backpressured {
		// Read the replacement before the old track can supply its tail, without advancing
		// to the replacement's departure (which would retire the old track).
		let new = replace();
		frames.extend(poll_frames(&mut export));
		write(&old, tail);
		(new, old.finish().unwrap())
	} else {
		write(&old, tail);
		let finished = old.finish().unwrap();
		frames.extend(poll_frames(&mut export));
		let new = replace();
		frames.extend(poll_frames(&mut export));
		(new, finished)
	};
	write(&new, &[600, 760, 680, 640, 720]);
	let _new = new.finish().unwrap();
	catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	end.unwrap();
	frames.extend(rest);

	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let timing = video_pes_timing(&bytes);
	assert_eq!(timing.len(), 20, "both renditions went out whole");
	// Signed, so the first group's leading frames, wrapped below zero, sort first.
	let dts: Vec<i64> = (timing.iter()).map(|&(_, dts)| ((dts << 31) as i64) >> 31).collect();
	assert!(dts.is_sorted_by(|a, b| a < b), "DTS stepped back on the PID: {dts:?}");
	if backpressured {
		assert_eq!(&dts[10..13], &[35998, 35999, 36000]);
	} else {
		assert_eq!(&dts[10..13], &[25202, 30601, 36000]);
	}
	assert_eq!(&dts[15..18], &[46800, 50400, 54000]);
}

/// Open-GOP leading pictures an export trims, because it started at their group, still take
/// their slots: the group's other frames decode where they do on an export that read the group
/// before and kept them.
#[tokio::test(start_paused = true)]
async fn trimmed_leading_pictures_keep_their_slots() {
	async fn timing(groups: &[&[u64]]) -> Vec<(u64, u64)> {
		let (mut export, _keep) = export_declared(2, groups).await;
		let bytes: Vec<u8> = drain_frames(&mut export)
			.await
			.iter()
			.flat_map(|frame| frame.payload.iter().copied())
			.collect();
		video_pes_timing(&bytes)
	}
	let open: &[u64] = &[400, 320, 360, 560, 480, 440, 520];
	let kept = timing(&[&[0, 160, 80, 40, 120], open]).await;
	let joined = timing(&[open]).await;
	let ms = |ms: u64| ms * 90;
	assert_eq!(
		kept[5..],
		[
			(ms(400), ms(240)),
			(ms(320), ms(280)),
			(ms(360), ms(320)),
			(ms(560), ms(360)),
			(ms(480), ms(400)),
			(ms(440), ms(440)),
			(ms(520), ms(480)),
		]
	);
	let shared: Vec<_> = kept[5..]
		.iter()
		.filter(|(pts, _)| ![ms(320), ms(360)].contains(pts))
		.collect();
	assert_eq!(joined.iter().collect::<Vec<_>>(), shared);
}

/// A declared depth of zero decodes every frame at its presentation. A regression proves a
/// timeline step and starts a new clock period instead of inferring a decode delay.
#[tokio::test(start_paused = true)]
async fn export_declared_zero_reorder_decodes_at_presentation() {
	let (mut export, _keep) = export_declared(0, &[&[0, 40, 40, 120]]).await;
	let bytes: Vec<u8> = drain_frames(&mut export)
		.await
		.iter()
		.flat_map(|frame| frame.payload.iter().copied())
		.collect();
	let timing = video_pes_timing(&bytes);
	assert_eq!(timing, [0, 3600, 3601, 10800].map(|tick| (tick, tick)));

	let (mut export, _keep) = export_declared(0, &[&[0, 80, 40, 120, 80, 160], &[200, 240]]).await;
	let frames = drain_frames(&mut export).await;
	let bytes: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let timing = video_pes_timing(&bytes);
	assert_eq!(timing, [0, 80, 40, 120, 80, 160, 200, 240].map(|ms| (ms * 90, ms * 90)));
	assert_eq!(count_discontinuity(&frames), 2, "each step opens a clock period");
}

// The decode clock follows the stream's reordering: its delay comes from the depth the SPS
// declares and the reordering muxed so far, never from the catalog `jitter`, and it keeps
// following both after the program tables are written.

/// Display offsets within a group, in decode order: a closed GOP with one B-frame per reference.
/// A B-frame lands one frame below the high-water mark.
const IPB: [u64; GOP as usize] = [0, 2, 1, 4, 3, 6, 5, 8, 7, 10, 9, 12, 11, 14, 13];
/// A three-B pyramid: the outer B-frames sit under the middle one, so one lands three frames
/// below the high-water mark while the SPS can declare a depth of two.
const PYRAMID: [u64; GOP as usize] = [0, 4, 2, 1, 3, 8, 6, 5, 7, 12, 10, 9, 11, 14, 13];
/// Where the [`Reordered`] timeline starts, in frames: whole groups, and far enough in that
/// the PCR's back-off never wraps below zero.
const REORDERED_BASE: u64 = 20 * GOP;
/// One 25 fps frame in 90 kHz ticks.
const FRAME_TICKS: u64 = 3_600;

/// The start of video frame `frame` of a [`Reordered`] broadcast, in display order.
fn reordered_at(frame: u64) -> Timestamp {
	Timestamp::from_micros((REORDERED_BASE + frame) * VIDEO_US).unwrap()
}

/// A reordered H.264 rendition and an AAC one, on the late-join fixture's cadence.
struct Reordered {
	_broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer,
	video: Producer<HangWire>,
	audio: Producer<HangWire>,
	source: crate::Source,
	name: String,
	/// Groups laid out as [`PYRAMID`]; every other group is [`IPB`].
	pyramid: &'static [u64],
	audio_index: u64,
}

impl Reordered {
	async fn new(sps: &'static [u8], pps: &'static [u8], pyramid: &'static [u64]) -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let name = track.name().to_string();
		let mut cfg = VideoConfig::new(H264 {
			profile: sps[1],
			constraints: sps[2],
			level: sps[3],
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(pps)]).unwrap());
		catalog.modify(None).unwrap().video.renditions.insert(name.clone(), cfg);
		let video = Producer::new(track, HangWire::legacy(crate::container::Kind::Video));

		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);
		let audio = Producer::new(track, HangWire::legacy(crate::container::Kind::Audio));

		Self {
			source: crate::source::announced(&consumer).await,
			_broadcast: broadcast,
			catalog,
			video,
			audio,
			name,
			pyramid,
			audio_index: 0,
		}
	}

	/// An exporter with its subscriptions resolved, so later polls need no runtime.
	async fn export(&self, max_age: Duration) -> Export<crate::catalog::Consumer> {
		let mut export = open_export(self.source.clone(), max_age).await.unwrap();
		assert!(drain_frames(&mut export).await.is_empty());
		export
	}

	/// Write the video frame `tick`-th in decode order.
	fn video(&mut self, tick: u64) {
		let (group, at) = (tick / GOP, (tick % GOP) as usize);
		let layout = if self.pyramid.contains(&group) { &PYRAMID } else { &IPB };
		let keyframe = at == 0;
		let slice = if keyframe {
			vec![0x65u8; 3_000]
		} else {
			vec![0x41u8; 400]
		};
		self.video
			.write(Frame {
				timestamp: reordered_at(group * GOP + layout[at]),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe,
			})
			.unwrap();
	}

	/// Write the next audio frame if it starts before video frame `frame`.
	fn audio_before(&mut self, frame: u64) -> bool {
		let index = self.audio_index;
		let timestamp = Timestamp::from_micros(REORDERED_BASE * VIDEO_US + index * AUDIO_US).unwrap();
		if timestamp >= reordered_at(frame) {
			return false;
		}
		self.audio
			.write(Frame {
				timestamp,
				decode: None,
				duration: None,
				payload: Bytes::from_iter((0..180u16).map(|i| (i ^ index as u16) as u8)),
				keyframe: index.is_multiple_of(AUDIO_GROUP),
			})
			.unwrap();
		self.audio_index += 1;
		true
	}

	fn publish_jitter(&mut self, jitter: Duration) {
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.video.renditions.get_mut(&self.name).unwrap().jitter = Some(jitter);
	}

	fn finish(&mut self) {
		self.video.finish_in_place().unwrap();
		self.audio.finish_in_place().unwrap();
	}
}

/// Export a [`Reordered`] broadcast twice, like [`export_twice`]: the second exporter joins at
/// [`JOIN`]. Ticks run on the paused clock as a live source's would, and both exporters hold
/// frames for a fixed delay. `jitter` is published at its tick when given.
async fn export_reordered(
	sps: &'static [u8],
	pps: &'static [u8],
	pyramid: &'static [u64],
	jitter: Option<(u64, Duration)>,
) -> (Vec<Frame>, Vec<Frame>) {
	let delay = Duration::from_millis(500);
	let mut rig = Reordered::new(sps, pps, pyramid).await;
	let mut a = rig.export(delay).await;
	let start = kio::clock::now();
	let mut b = None;
	let (mut out_a, mut out_b) = (Vec::new(), Vec::new());
	for tick in 0..TICKS {
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(tick * VIDEO_US))).await;
		if let Some((at, jitter)) = jitter
			&& at == tick
		{
			rig.publish_jitter(jitter);
		}
		rig.video(tick);
		while rig.audio_before(tick + 1) {}

		out_a.extend(poll_frames(&mut a));
		if let Some(b) = b.as_mut() {
			out_b.extend(poll_frames(b));
		}
		if tick + 1 == JOIN {
			b = Some(open_export(rig.source.clone(), delay).await.unwrap());
		}
	}
	rig.finish();
	let mut b = b.unwrap();
	// Side by side: one left unread while the other drains would be a blocked sink.
	while let Some(deadline) = [a.next_due(), b.next_due()].into_iter().flatten().min() {
		kio::clock::sleep_until(deadline).await;
		out_a.extend(poll_frames(&mut a));
		out_b.extend(poll_frames(&mut b));
	}
	out_a.extend(drain_frames(&mut a).await);
	out_b.extend(drain_frames(&mut b).await);
	(out_a, out_b)
}

/// Every video frame decodes at or before it is presented.
fn assert_decodes_before_presenting(timing: &[(u64, Option<u64>)]) {
	assert!(timing.len() > 20, "too few video frames to judge: {}", timing.len());
	for (i, &(pts, dts)) in timing.iter().enumerate() {
		let dts = dts.unwrap_or(pts);
		assert!(dts <= pts, "frame {i} decodes at {dts}, after it is presented at {pts}");
	}
}

/// An SPS that declares its reorder depth at a fixed frame rate sizes the
/// reorder delay from the first keyframe: every B-frame decodes at or before it is presented
/// from the start, and an exporter whose B-frames arrive behind the audio covering them renders
/// the same bytes as one that sees each tick whole.
#[tokio::test(start_paused = true)]
async fn declared_reorder_sizes_the_decode_clock_from_the_first_frame() {
	// Leave room for replay send-ahead before the logical clock's zero origin.
	tokio::time::advance(Duration::from_secs(1)).await;
	let mut rig = Reordered::new(
		crate::codec::h264::fixtures::SPS_IPB,
		crate::codec::h264::fixtures::PPS,
		&[],
	)
	.await;
	let max_age = Duration::from_millis(500);
	// Written as fast as it is read, so the broadcast is all there at once.
	let (mut late, mut whole) = (
		rig.export(max_age).await.with_replay(),
		rig.export(max_age).await.with_replay(),
	);
	let (mut out_late, mut out_whole) = (Vec::new(), Vec::new());
	for tick in 0..TICKS / 2 {
		while rig.audio_before(tick + 2) {
			out_late.extend(poll_frames(&mut late));
		}
		rig.video(tick);
		out_late.extend(poll_frames(&mut late));
		out_whole.extend(poll_frames(&mut whole));
	}
	rig.finish();
	out_late.extend(drain_frames(&mut late).await);
	out_whole.extend(drain_frames(&mut whole).await);

	let late: Vec<u8> = out_late.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let whole: Vec<u8> = out_whole.iter().flat_map(|f| f.payload.iter().copied()).collect();
	assert!(late.len() > 100 * 188, "too little output to compare: {}", late.len());
	assert!(late == whole, "arrival order changed the rendering");

	let timing = video_timing(&out_late, ..);
	assert_decodes_before_presenting(&timing);
	// Depth 1 at 25 fps: every frame decodes one period after the last, in the slot of the
	// next presentation time a period early.
	let (pts, dts) = timing[1];
	assert_eq!(
		pts,
		(REORDERED_BASE + 2) * FRAME_TICKS,
		"the first P-frame follows the keyframe"
	);
	assert_eq!(
		dts,
		Some(REORDERED_BASE * FRAME_TICKS),
		"the first P-frame already runs on the declared depth"
	);
	let decode: Vec<u64> = timing.iter().map(|&(pts, dts)| dts.unwrap_or(pts)).collect();
	for (i, step) in decode.windows(2).map(|w| w[1] - w[0]).enumerate() {
		assert_eq!(
			step, FRAME_TICKS,
			"frame {i} does not decode one period after the last: {decode:?}"
		);
	}
	assert_decodes_after_the_clock(&out_late);
}

/// Reordered video (each pyramid in decode order: PTS 0, 160, 80, 40, 120 ms) loses nothing on
/// a clean path. The deadline is on decode time, so no B-frame is stranded behind its
/// reference or sent ahead of it, and every unit arrives before it decodes.
#[tokio::test(start_paused = true)]
async fn reordered_video_loses_nothing_on_a_clean_path() {
	let delay = Duration::from_millis(500);
	let mut rig = Reordered::new(SPS, PPS, &[0, 1, 2, 3, 4]).await;
	let mut export = rig.export(delay).await;
	let start = kio::clock::now();
	let mut out = Vec::new();
	for tick in 0..TICKS / 2 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(tick * VIDEO_US))).await;
		rig.video(tick);
		while rig.audio_before(tick + 1) {}
		out.extend(poll_frames(&mut export));
	}
	rig.finish();
	out.extend(drain_frames(&mut export).await);

	assert_eq!(export.dropped(), 0, "a clean path drops nothing");
	assert_eq!(
		video_timing(&out, ..).len() as u64,
		TICKS / 2,
		"every video frame went out"
	);
	// The SPS declares no reorder depth, but the first pyramid is read a delay ahead of
	// the first PCR, so the reorder delay it grows never steps the clock back.
	assert_eq!(
		count_discontinuity(&out),
		0,
		"the reorder delay settled before the clock started"
	);
	assert_on_time(&out);
}

/// Padded video whose HRD declares a longer buffer delay than the export's fails with its
/// first picture, naming the delay it needs, rather than once the source fills its CPB and a
/// picture misses its deadline. At that delay it runs.
#[tokio::test(start_paused = true)]
async fn padded_video_needs_the_delay_its_hrd_declares() {
	use crate::codec::h264::fixtures::{PPS, SPS_HRD};

	let waiter = kio::Waiter::noop();
	for (delay, refused) in [(Duration::from_millis(500), true), (Duration::from_secs(1), false)] {
		let mut rig = Reordered::new(SPS_HRD, PPS, &[]).await;
		let mut export = rig.export(delay).await.with_mux_rate(2_000_000).unwrap();
		let start = kio::clock::now();
		let mut out = Vec::new();
		let mut failed = None;
		'run: for tick in 0..TICKS / 2 {
			kio::clock::sleep_until(start.saturating_add(Duration::from_micros(tick * VIDEO_US))).await;
			rig.video(tick);
			while rig.audio_before(tick + 1) {}
			while let std::task::Poll::Ready(frame) = export.poll_next(&waiter) {
				match frame {
					Ok(Some(frame)) => out.push(frame),
					Ok(None) => break,
					Err(err) => {
						failed = Some(err.to_string());
						break 'run;
					}
				}
			}
		}
		if refused {
			let err = failed.expect("a 500 ms delay cannot send a 1 s CPB far enough ahead");
			assert!(err.contains("raise the delay to 1s"), "{err}");
			continue;
		}
		assert_eq!(failed, None, "a 1 s delay sends a 1 s CPB far enough ahead");
		rig.finish();
		out.extend(drain_frames(&mut export).await);
		assert_eq!(export.dropped(), 0, "a clean path drops nothing");
		assert_eq!(
			video_timing(&out, ..).len() as u64,
			TICKS / 2,
			"every video frame went out"
		);
		assert_on_time(&out);
	}
}

/// A rate the catalog records once the output is going, at a delay shorter than the video's HRD
/// declares, leaves it unpadded rather than ending it, through every later snapshot. At a delay
/// that covers the HRD, the output pads.
#[tokio::test(start_paused = true)]
async fn a_rate_recorded_at_a_delay_shorter_than_the_hrd_leaves_the_output_unpadded() {
	for (delay, pads) in [(Duration::from_millis(500), false), (Duration::from_secs(1), true)] {
		let origin = crate::source::produce_origin();
		let mut leg = HrdLeg::new(&origin, moq_net::origin::RouteOptions::default(), None);
		let source = crate::source::resolved(&origin, "live").await;
		let stream = source
			.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export = Export::new(source, stream)
			.with_delay(crate::container::export::Delay::Fixed(delay))
			.unwrap();
		let start = kio::clock::now();
		let mut out = Vec::new();
		for ms in (0..8_000).step_by(20) {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
			if ms == 2_000 {
				leg.catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(2_000_000);
			}
			if ms == 4_000 {
				leg.catalog
					.modify(None)
					.unwrap()
					.ext
					.mpegts
					.program_descriptors
					.push(tscat::Descriptor {
						tag: 0x80,
						data: Bytes::from_static(&[1]),
					});
			}
			leg.write(ms);
			tokio::task::yield_now().await;
			out.extend(poll_frames(&mut export));
		}
		let ts: Vec<u8> = out.iter().flat_map(|frame| frame.payload.to_vec()).collect();
		assert_eq!(Clocked::of(&ts).nulls > 0, pads, "at {delay:?}");
		assert_eq!(export.dropped(), 0, "at {delay:?}");
		let last = out.last().unwrap().timestamp;
		assert!(
			last > Timestamp::from_millis(65_000).unwrap(),
			"at {delay:?}: the output stopped at {last:?}"
		);
	}
}

/// With nothing declared, the reorder delay grows to the deepest reordering muxed so far. This
/// is the one path where it depends on when an exporter joined: a joiner that has muxed only
/// shallow groups runs a shallower clock than a runner that saw a deep one before the join,
/// until the deep structure recurs. From then on the two render the same bytes.
#[tokio::test(start_paused = true)]
async fn undeclared_reorder_converges_after_its_deepest_reorder() {
	// The runner sees a pyramid in group 2; the joiner, arriving at group 5, first in group 7.
	// Group 9 repeats it on the settled delay.
	let (runner, joiner) = export_reordered(SPS, PPS, &[2, 7, 9], None).await;
	let keyframes: Vec<Timestamp> = joiner.iter().filter(|f| f.keyframe).map(|f| f.timestamp).collect();
	let deepest = reordered_at(8 * GOP);
	assert!(
		keyframes[1] < deepest,
		"the joiner must render shallow groups before the deep one"
	);

	assert_ne!(
		video_timing(&runner, keyframes[1]..deepest),
		video_timing(&joiner, keyframes[1]..deepest),
		"a joiner that has not muxed the deepest reordering runs the runner's clock"
	);
	super::super::fixture::assert_same_packets(&runner, &joiner, deepest);

	for frames in [&runner, &joiner] {
		assert_decodes_before_presenting(&video_timing(frames, deepest..));
		// Growth steps the reserve up mid-stream; the clock must still never overtake a decode.
		assert_decodes_after_the_clock(frames);
	}
}

/// A `jitter` as long as a source's 2 s fragments, on video that declares no `reorder`, says
/// nothing of how it reorders: published after the program tables, it leaves the encoder's spacing
/// alone, no frame is held for it past the export's 500 ms delay, and the running exporter renders
/// what a joiner that found it in its first catalog renders.
#[tokio::test(start_paused = true)]
async fn a_batch_jitter_leaves_the_decode_clock_alone() {
	let jitter = Duration::from_secs(2);
	let (runner, joiner) = export_reordered(SPS, PPS, &[], Some((2 * GOP, jitter))).await;
	let keyframes: Vec<Timestamp> = joiner.iter().filter(|f| f.keyframe).map(|f| f.timestamp).collect();
	super::super::fixture::assert_same_packets(&runner, &joiner, keyframes[1]);

	// One B-frame per reference: every frame decodes a period after the last, a period early.
	let timing = video_timing(&runner, reordered_at(3 * GOP)..);
	assert_decodes_before_presenting(&timing);
	let decode: Vec<u64> = timing.iter().map(|&(pts, dts)| dts.unwrap_or(pts)).collect();
	for (i, step) in decode.windows(2).map(|w| w[1] - w[0]).enumerate() {
		assert_eq!(step, FRAME_TICKS, "frame {i} does not decode one period after the last");
	}
	for (pts, dts) in timing
		.into_iter()
		.filter(|(pts, _)| (pts / FRAME_TICKS).is_multiple_of(GOP))
	{
		assert_eq!(dts, Some(pts - FRAME_TICKS), "a keyframe decodes a period early");
	}
	assert_decodes_after_the_clock(&runner);
}
