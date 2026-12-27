//! An exporter joining late against one already running.

use super::*;

/// Produce one broadcast and export it twice, the second exporter joining partway in, and
/// return what each rendered.
///
/// Media drains after each write so neither exporter skips a group. Clock-table revisions
/// arrive between the two drains, before their stamped media position: each leg sees the same
/// snapshot at a different media position. The SDT's unchanged repeats and TDT/TOT revisions
/// must still land on the same frames.
/// The zero-delay exports request no superseded history; queued bursts need an explicit
/// delay budget, as in `queued_clock_revisions_follow_the_exporters_freshness_budgets`.
async fn export_twice(with_video: bool, late_clock: bool) -> (Vec<Frame>, Vec<Frame>) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let _sdt = publish_sdt(&mut broadcast, &mut catalog);
	let mut clocks = [0x70, 0x73].map(|table_id| {
		let mut track = broadcast.create_track(format!("clock-{table_id}"), timed()).unwrap();
		write_si(&mut track, Bytes::from(make_short_section(table_id, &[0; 5])));
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.si
			.entry(0x0014)
			.or_default()
			.insert(
				table_id,
				tscat::SiEntry {
					track: track.name().to_string(),
					interval: Some(Duration::from_secs(30)),
					..Default::default()
				},
			);
		(table_id, track)
	});

	let mut video = with_video.then(|| {
		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		// Out-of-band parameter sets (avc1), so the export source takes the catalog
		// description as-is instead of parsing them out of the bitstream.
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap());
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
		Producer::new(track, HangWire::legacy(crate::container::Kind::Data))
	});

	let mut audio = {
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
		Producer::new(track, HangWire::legacy(crate::container::Kind::Data))
	};

	let source = crate::source::announced(&consumer).await;
	let export = || {
		open_ts(
			source.clone(),
			crate::catalog::CatalogFormat::Hang,
			std::time::Duration::ZERO,
		)
	};
	let mut a = export().await.unwrap();
	let mut b = None;
	let (mut out_a, mut out_b) = (Vec::new(), Vec::new());

	let mut audio_index = 0;
	for tick in 0..TICKS {
		if let Some(video) = video.as_mut() {
			let keyframe = tick % GOP == 0;
			let slice = if keyframe {
				vec![0x65u8; 3_000]
			} else {
				vec![0x41u8; 400]
			};
			video
				.write(Frame {
					timestamp: Timestamp::from_micros(tick * VIDEO_US).unwrap(),
					decode: None,
					duration: None,
					payload: length_prefixed(&[&slice]),
					keyframe,
				})
				.unwrap();
		}
		// Every audio frame that starts before the next video tick.
		while audio_index * AUDIO_US < (tick + 1) * VIDEO_US {
			audio
				.write(Frame {
					timestamp: Timestamp::from_micros(audio_index * AUDIO_US).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_iter((0..180u16).map(|i| (i ^ audio_index as u16) as u8)),
					keyframe: audio_index % AUDIO_GROUP == 0,
				})
				.unwrap();
			audio_index += 1;
		}

		out_a.extend(drain_frames(&mut a).await);
		if if late_clock { tick == 100 } else { tick % 30 == 10 } {
			for (table_id, track) in &mut clocks {
				track
					.write_frame(moq_net::frame::Frame::new(
						Timestamp::from_micros(if late_clock {
							(tick - 5) * VIDEO_US
						} else {
							(tick + 5) * VIDEO_US + 1_000
						})
						.unwrap(),
						Bytes::from(make_short_section(*table_id, &[tick as u8; 5])),
					))
					.unwrap();
			}
		}

		if let Some(b) = b.as_mut() {
			out_b.extend(drain_frames(b).await);
		}
		if tick + 1 == JOIN {
			b = Some(export().await.unwrap());
		}
	}

	(out_a, out_b)
}

#[tokio::test(start_paused = true)]
async fn late_join_matches_a_running_exporter() {
	let (a, b) = export_twice(true, false).await;

	// Skip to the joiner's second keyframe: its first group covers tune-in, where the two legs
	// legitimately differ because only the joiner has to lead with the program tables.
	let keyframes: Vec<Timestamp> = b.iter().filter(|f| f.keyframe).map(|f| f.timestamp).collect();
	super::super::fixture::assert_same_packets(&a, &b, keyframes[1]);
}

/// The same property for a program with no video track. Worth its own case because the program
/// tables are re-emitted at every video keyframe, a boundary both legs share, which hides a
/// drifting cadence. Audio-only has no such boundary, so the cadence has to come from the media
/// timeline on its own.
#[tokio::test(start_paused = true)]
async fn late_join_matches_a_running_exporter_without_video() {
	let (a, b) = export_twice(false, false).await;

	// The joiner's first frame leads with PAT/PMT, while the running exporter has no
	// reason to repeat them there, and its SDT waits for a PCR interval after them. They can
	// spread over several PCR slices, so compare from the next PAT/PMT refresh past that SDT,
	// which both exporters anchor to the media grid.
	let sdt = b
		.iter()
		.find(|frame| count_pid(std::slice::from_ref(*frame), 0x0011) > 0)
		.expect("the joiner's SDT")
		.timestamp;
	let from = b
		.iter()
		.find(|frame| frame.timestamp > sdt && count_pid(std::slice::from_ref(*frame), 0) > 0)
		.expect("a periodic PAT/PMT refresh")
		.timestamp;
	super::super::fixture::assert_same_packets(&a, &b, from);
}

/// A revision missing its stamped slot cannot be reconstructed there. It goes out at the
/// next grid slot each leg can still serve, and byte identity returns after both emit it.
#[tokio::test(start_paused = true)]
async fn a_late_clock_revision_remains_visible_between_exports() {
	let (a, b) = export_twice(true, true).await;
	let revision = make_short_section(0x70, &[100; 5]);
	let at = |frames: &[Frame]| {
		frames
			.iter()
			.find(|frame| frame.payload.windows(revision.len()).any(|w| w == revision))
			.unwrap()
			.timestamp
	};
	// This fixture sends each PES in the PCR slice before its decode boundary.
	// Pin both decisions to the media grid, including the late leg's next slot.
	assert_eq!(
		Duration::try_from(at(&b)).unwrap() + PCR_INTERVAL,
		Duration::from_secs(4)
	);
	assert_eq!(
		Duration::try_from(at(&a)).unwrap() + PCR_INTERVAL,
		Duration::from_secs(5)
	);
	super::super::fixture::assert_same_packets(&a, &b, Timestamp::from_millis(5_250).unwrap());
}

/// An export joining a source as its import starts, before anything could measure its rate, goes
/// out at once and loses none of its pictures. A constant-rate source is padded from when its
/// rate is measured.
#[tokio::test(start_paused = true)]
async fn a_fresh_join_keeps_the_start_of_the_source() {
	for (name, data, cbr) in [
		("cbr", super::super::fixture::BBB_CBR, true),
		("vbr", &include_bytes!("../test_data/scte35/bbb5s.ts")[..], false),
	] {
		let mut joined = Joined::new(data, 188 * 100).await;
		joined.run(70).await;
		let first = joined.first.expect("the export started");
		assert!(first < Duration::from_secs(1), "{name}: started {first:?} in");
		assert_packet_aligned(&joined.out);
		assert_eq!(joined.export.dropped(), 0, "{name}");
		// The import holds the last picture until it is finished.
		let sent = video_pts(data);
		assert_eq!(video_pts(&joined.out), sent[..sent.len() - 1], "{name}: every picture");
		assert_eq!(Clocked::of(&joined.out).nulls > 0, cbr, "{name}: padding");
	}
}

/// An exporter joining a live broadcast starts at its newest group, the live edge, not at
/// the oldest one its delay still reaches: otherwise its clock would carry that group's age,
/// up to the delay, as latency for as long as it runs.
#[tokio::test(start_paused = true)]
async fn a_late_join_starts_at_the_live_edge() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	let start = kio::clock::now();
	let mut export = None;
	let mut out = Vec::new();
	// One-second groups of 20 ms frames; the exporter joins 5.5 s in with a 2 s delay.
	for k in 0..400u64 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(k * 20))).await;
		if k % 50 == 0 && k > 0 {
			audio.cut(None).unwrap();
		}
		audio
			.write(Frame {
				timestamp: Timestamp::from_millis(60_000 + k * 20).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
				keyframe: k % 50 == 0,
			})
			.unwrap();
		if k == 275 {
			let joined = open_export(crate::source::announced(&consumer).await, Duration::from_secs(2))
				.await
				.unwrap();
			export = Some(joined);
		}
		if let Some(export) = export.as_mut() {
			out.extend(poll_frames(export));
		}
	}
	let _finished = audio.finish().unwrap();
	let mut export = export.unwrap();
	out.extend(drain_frames(&mut export).await);

	let ts: Vec<u8> = out.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let (_, pts) = collect_pes_pts(&ts);
	assert_eq!(
		pts.first().copied(),
		Some((60_000 + 5_000) * 90),
		"the export starts at the newest group"
	);
}

/// A viewer joining partway into a group counts only the payload it is sent: not the retained
/// frames the join trims, the frames before the next keyframe, nor what the delay and the
/// schedule still hold.
#[tokio::test(start_paused = true)]
async fn a_joiner_counts_only_the_payload_it_is_sent() {
	use crate::container::test_util::{Metered, video_frame};
	const PAD: usize = 1000;
	let frame = |index: u64| {
		let mut frame = video_frame(index * 33_333, index.is_multiple_of(60));
		let mut payload = BytesMut::from(frame.payload.as_ref());
		payload.extend_from_slice(&[0x55; PAD]);
		frame.payload = payload.freeze();
		frame
	};
	let mut metered = Metered::avc3();
	for index in 0..45 {
		metered.live.track.write(frame(index)).unwrap();
		tokio::time::advance(Duration::from_micros(33_333)).await;
	}
	let mut export = open_export(metered.source().await, Duration::from_millis(500))
		.await
		.unwrap();
	// The first poll reads the catalog and holds what it reads of the media for the delay.
	assert!(export.poll_next(&kio::Waiter::noop()).is_pending());
	let catalog = metered.billed();

	let mut out = Vec::new();
	let mut tick = kio::clock::interval(Duration::from_micros(33_333));
	tick.tick().await;
	let mut index = 45;
	while index < 165 {
		tokio::select! {
			chunk = export.next() => out.extend_from_slice(&chunk.unwrap().unwrap().payload),
			_ = tick.tick() => {
				metered.live.track.write(frame(index)).unwrap();
				index += 1;
			}
		}
	}

	// Account for complete slots only, as the last run commits the slot's charges.
	while export.spreading() {
		out.extend_from_slice(&export.next().await.unwrap().unwrap().payload);
	}
	// The video elementary stream that went out, and how many pictures it carries.
	let (mut sent, mut pictures) = (0, 0);
	let mut reader = TsPacketReader::new(Cursor::new(&out));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::PesStart(pes)) => {
				pictures += 1;
				sent += pes.data.len();
			}
			Some(TsPayload::PesContinuation(bytes)) => sent += bytes.len(),
			_ => {}
		}
	}
	assert!(
		pictures > 60,
		"the pictures from the second keyframe on go out: {pictures}"
	);
	let billed = metered.billed() - catalog;
	assert!(
		billed >= (pictures * PAD) as u64,
		"{billed} bytes billed for {pictures} pictures"
	);
	assert!(billed <= sent as u64, "{billed} bytes billed, {sent} sent");
}
