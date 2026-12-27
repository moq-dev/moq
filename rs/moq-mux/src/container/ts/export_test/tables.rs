//! The PAT and PMT an export writes, and how often it repeats them.

use super::*;

/// The counter-case, and why the fix keys on the discontinuity counter rather than on a
/// backwards slot: video is emitted in decode order, so a reordered (B-frame) PTS steps
/// backwards constantly. Re-emitting on every backwards step was measured at 25x the
/// intended PSI rate, and none of those steps is a rewind.
#[tokio::test(start_paused = true)]
async fn reordered_video_keeps_the_table_cadence() {
	let (out, discontinuities) = export_reordered_with_sdt(SPS).await;
	assert_eq!(discontinuities, 0, "a reorder is not a rewind");
	assert_eq!(
		count_pid(&out, 0x0000),
		56,
		"PAT once per slot and period, not per reorder"
	);
	assert_eq!(count_pid(&out, 0x0011), 5, "SDT once per 1s slot, not per reorder");
	// The SPS declares no reorder depth, so the first B-frame grows the reorder delay. It is
	// read a delay ahead of the first PCR, so the clock starts on the grown delay and never
	// steps back.
	assert_eq!(count_discontinuity(&out), 0, "a reorder does not restart the clock");
}

/// The tables stay inside TR 101 290's repetition limits on the wire, not only on the media
/// timeline: PAT and PMT within 500ms, the SDT within 2s. A repeat is decided on a frame's
/// presentation time but goes out at the frame's place in decode order.
#[tokio::test(start_paused = true)]
async fn table_repeats_keep_inside_their_limits_on_the_wire() {
	let (out, _) = export_reordered_with_sdt(SPS).await;
	let spread = export_spread_with_sdt().await;
	for (name, out, sdt) in [("reordered", &out, 2_000), ("spread", &spread, SPREAD_SDT_LIMIT)] {
		for (pid, limit) in [(0x0000, 500), (0x1000, 500), (0x0011, sdt)] {
			let gap = longest_wire_gap(out, pid);
			assert!(
				gap < Duration::from_millis(limit),
				"{name}: PID {pid:#06x} repeats {gap:?} apart on the wire, over its {limit}ms limit"
			);
		}
	}
}

/// The SDT's declared limit in [`export_spread_with_sdt`], tight enough that the spread between
/// its frames' send-ahead is well past half of it.
const SPREAD_SDT_LIMIT: u64 = 1_000;

/// Video going out about a second ahead of its decode time, then audio alone going out
/// barely ahead of its own, with an SDT beside them: a copy of the SDT that rode the last video
/// frame leaves that far ahead of the first audio frame's.
async fn export_spread_with_sdt() -> Vec<Frame> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let video_track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let audio_track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut video = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		video.container = Container::Legacy;
		video.description = Some(avcc);
		guard.video.renditions.insert(video_track.name().to_string(), video);
		let mut audio = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		audio.description = Some(Bytes::from_static(&[0x11, 0x90]));
		audio.container = Container::Legacy;
		guard.audio.renditions.insert(audio_track.name().to_string(), audio);
	}
	let _sdt = publish_sdt_within(&mut broadcast, &mut catalog, Duration::from_millis(SPREAD_SDT_LIMIT));

	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 300));
	let mut slice = vec![0x41u8];
	slice.extend(std::iter::repeat_n(0xCD, 20));
	let mut video = Producer::new(video_track, HangWire::legacy(crate::container::Kind::Video));
	let mut audio = Producer::new(audio_track, HangWire::legacy(crate::container::Kind::Audio));
	// Small video frames reach their decoder buffer seconds ahead; video stops at 4s and the
	// audio runs on to 8s.
	for index in 0..100u64 {
		video
			.write(Frame {
				timestamp: Timestamp::from_micros(index * 40_000).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[if index == 0 { idr.as_slice() } else { slice.as_slice() }]),
				keyframe: index == 0,
			})
			.unwrap();
	}
	video.cut(None).unwrap();
	for index in 0..375u64 {
		audio
			.write(Frame {
				timestamp: Timestamp::from_micros(index * 21_333).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from_iter((0..180u16).map(|b| (b ^ index as u16) as u8)),
				keyframe: index % 47 == 0,
			})
			.unwrap();
	}
	audio.cut(None).unwrap();

	let mut export = export_of(&consumer).await;
	drain_frames(&mut export).await
}

/// The longest gap on the wire between two sections starting on `pid`, or from the last to the
/// last PCR, each packet timed by the PCRs either side of it, as an analyser reads arrival on a
/// PCR-paced stream.
fn longest_wire_gap(frames: &[Frame], pid: u16) -> Duration {
	let ts: Vec<u8> = frames.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let pcrs = pcr_positions(&ts);
	let at = |index: usize| {
		let after = pcrs.partition_point(|&(at, _)| at <= index).clamp(1, pcrs.len() - 1);
		let ((i0, p0), (i1, p1)) = (pcrs[after - 1], pcrs[after]);
		let ticks = p0 as f64 + (p1 - p0) as f64 * (index as f64 - i0 as f64) / (i1 - i0) as f64;
		Duration::from_secs_f64(ticks / 27_000_000.0)
	};
	let mut starts: Vec<Duration> = ts
		.chunks(188)
		.enumerate()
		.filter(|(_, p)| p[1] & 0x40 != 0 && ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == pid)
		.map(|(index, _)| at(index))
		.collect();
	assert!(starts.len() > 1, "PID {pid:#06x} repeats");
	starts.push(at(pcrs.last().unwrap().0));
	starts
		.windows(2)
		.map(|pair| pair[1].saturating_sub(pair[0]))
		.max()
		.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_large_pmt_is_split_across_packets() {
	assert_eq!(large_pmt(24, None).await, 2);
}

/// A PMT spanning three packets at 20 Mb/s goes out at TBsys's rate: the PAT and PMT share its
/// 512 bytes, which drain at Rxsys into Bsys's 1,536 (ISO 13818-1 2.4.2.3).
#[tokio::test(start_paused = true)]
async fn a_large_pmt_keeps_within_the_system_buffer() {
	assert_eq!(large_pmt(48, Some(20_000_000)).await, 3);
}

/// Export `streams` language-tagged AAC streams, check the PMT reassembles across its packets
/// and keeps within TBsys and Bsys at `mux_rate`, and return how many packets it spans.
async fn large_pmt(streams: u16, mux_rate: Option<u64>) -> usize {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast.clone(),
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut config = tscat::Mpegts::default();
	let mut producers = Vec::new();
	for index in 0..streams {
		let name = format!("audio{index:02}");
		let track = broadcast
			.create_track(
				name.as_str(),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(name.clone(), crate::codec::aac::config(&[0x11, 0x90]).unwrap());
		let mut entry = tscat::Track::new(0x1001 + index);
		entry.descriptors = vec![tscat::Descriptor {
			tag: 0x0a,
			data: Bytes::from_static(b"eng\0"),
		}];
		config.tracks.insert(name, entry);
		let mut producer = Producer::new(track, HangWire::legacy(Kind::Data));
		producer
			.write(Frame {
				timestamp: Timestamp::ZERO,
				decode: None,
				duration: None,
				keyframe: true,
				payload: Bytes::from_static(b"aac"),
			})
			.unwrap();
		let producer = producer.finish().unwrap();
		producers.push(producer);
	}
	catalog.modify(None).unwrap().ext.mpegts = config;
	let mut exporter = open_ts(
		crate::source::announced(&broadcast.consume()).await,
		Default::default(),
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap();
	if let Some(mux_rate) = mux_rate {
		exporter = exporter.with_mux_rate(mux_rate).unwrap();
	}
	let ts = drain_with(exporter).await;
	let packets = ts.as_chunks::<188>().0;
	let pid = |packet: &[u8; 188]| (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
	if let Some(mux_rate) = mux_rate {
		// A table packet's bytes leave TBsys at Rxsys once those ahead have, never before they
		// arrive, into Bsys, which drains at Rsys (ISO 13818-1 2.4.2.3).
		let wire = 1504.0 / mux_rate as f64;
		let rsys = (mux_rate as f64 / 500.0).max(80_000.0);
		let (mut leave, mut empty, mut tbsys, mut bsys) = (f64::MIN, f64::MIN, 0.0f64, 0.0f64);
		for (k, _) in packets
			.iter()
			.enumerate()
			.filter(|(_, packet)| [0, 0x1000].contains(&pid(packet)))
		{
			let start = k as f64 * wire;
			let free = leave.max(start);
			leave = (start + wire).max(free + 1504.0 / 1_000_000.0);
			tbsys = tbsys.max((leave - start - wire) * 125_000.0);
			empty = empty.max(free) + 1504.0 / rsys;
			bsys = bsys.max((empty - leave) * rsys / 8.0);
		}
		assert!(tbsys <= 512.001, "TBsys peak {tbsys:.0} B");
		assert!(bsys <= 1536.001, "Bsys peak {bsys:.0} B");
	}
	let mut section = Vec::new();
	let mut counters = Vec::new();
	for packet in packets {
		if pid(packet) != 0x1000 {
			continue;
		}
		counters.push(packet[3] & 0x0f);
		let offset = if packet[3] & 0x20 != 0 {
			5 + usize::from(packet[4])
		} else {
			4
		};
		if packet[1] & 0x40 != 0 {
			assert!(section.is_empty());
			assert_eq!(packet[offset], 0);
			section.extend_from_slice(&packet[offset + 1..]);
		} else {
			section.extend_from_slice(&packet[offset..]);
		}
		let length = 3 + (((usize::from(section[1]) & 0x0f) << 8) | usize::from(section[2]));
		if section.len() >= length {
			section.truncate(length);
			break;
		}
	}
	for pair in counters.windows(2) {
		assert_eq!(pair[1], (pair[0] + 1) & 0x0f);
	}
	assert!(super::super::psi::crc_ok(&section));
	let pmt = super::super::psi::Pmt::parse(&section).unwrap();
	assert_eq!(pmt.streams.len(), usize::from(streams));
	for (index, stream) in pmt.streams.iter().enumerate() {
		assert_eq!(stream.pid.as_u16(), 0x1001 + index as u16);
		assert_eq!(stream.stream_type, 0x0f);
		assert_eq!(stream.descriptors[0].data.as_ref(), b"eng\0");
	}
	counters.len()
}

#[test]
fn mpegts_catalog_rejects_invalid_pids_before_assignment() {
	for pid in [0, 8191, 8192] {
		let mut catalog = hang::Catalog::<tscat::Ext>::default();
		catalog.ext.mpegts.tracks.insert("data".into(), tscat::Track::new(pid));
		assert!(
			catalog
				.ext
				.mpegts
				.validate_catalog(&catalog, &moq_net::Path::new("a/pub").unwrap())
				.is_err()
		);
	}
}

#[test]
fn mpegts_catalog_matches_hang_validation() {
	let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("../test_data/catalog.json")).unwrap();
	for case in cases {
		let catalog = serde_json::from_value::<hang::Catalog<tscat::Ext>>(case["catalog"].clone());
		let base = moq_net::Path::new(case["base"].as_str().unwrap_or("a/pub")).unwrap();
		let valid = catalog.is_ok_and(|catalog| catalog.ext.mpegts.validate_catalog(&catalog, &base).is_ok());
		assert_eq!(valid, case["valid"], "{case}");
	}
}
