//! The program clock, its discontinuities, and its cadence.

use super::*;

/// #2937: the PCR must be a uniform bounded-interval ramp, not a sample of the
/// per-unit decode clock. On a reordered (B-frame) capture the authored DTS is a
/// saw (reference frames leap a reorder span, B-frames nudge one tick), so a PCR
/// taken from it froze and jumped: most intervals landed within microseconds of
/// each other, the rest collected into gaps far over TR 101 290's 40 ms gate.
#[tokio::test(start_paused = true)]
async fn export_pcr_is_a_uniform_ramp() {
	let data = include_bytes!("../test_data/scte35/kyrion_dirtystart.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	// Walk the output in transport order: PCR values (90 kHz) as they appear, and
	// every PES unit's effective decode time against the clock preceding it.
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut pcr_pid = None;
	let mut pcr_pids = Vec::new();
	let mut pcrs: Vec<u64> = Vec::new();
	let mut units = 0usize;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(pcr) = packet.adaptation_field.as_ref().and_then(|af| af.pcr) {
			// The clock leads the stream, so the first PCR precedes the PMT that
			// names its PID; collect and check at the end.
			pcr_pids.push(packet.header.pid);
			assert!(packet.payload.is_none(), "PCR rides adaptation-field-only packets");
			pcrs.push(pcr.as_u64() / 300);
		}
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) if pcr_pid.is_none() => pcr_pid = pmt.pcr_pid,
			Some(TsPayload::PesStart(pes)) => {
				units += 1;
				let pts = pes.header.pts.expect("PES carried no PTS").as_u64();
				let decode = pes.header.dts.map(|t| t.as_u64()).unwrap_or(pts);
				if let Some(&pcr) = pcrs.last() {
					assert!(decode >= pcr, "unit decodes at {decode}, before the clock at {pcr}");
				}
			}
			_ => {}
		}
	}

	assert!(units > 50, "expected the full feed, got {units} PES units");
	assert!(pcrs.len() > 50, "expected a dense clock, got {} PCRs", pcrs.len());
	let pcr_pid = pcr_pid.expect("PMT must announce a PCR PID");
	assert!(
		pcr_pids.iter().all(|&pid| pid == pcr_pid),
		"PCR must ride the announced PID"
	);
	// One grid step apart, exactly: uniform, monotonic, and far under the 40 ms gate.
	let step = Duration::from_millis(25).as_micros() as u64 * 90 / 1_000;
	for (i, w) in pcrs.windows(2).enumerate() {
		assert_eq!(w[1] - w[0], step, "PCR interval off the grid at {i}: {w:?}");
	}
}

/// Every rendition decodes after the clock, not just the PCR track, whatever reorder
/// depth each declares.
#[tokio::test(start_paused = true)]
async fn export_pcr_respects_every_rendition() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let mut make = |name: &str, sps: &'static [u8]| {
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description =
			Some(crate::codec::h264::build_avcc(&[Bytes::from_static(sps)], &[Bytes::from_static(PPS)]).unwrap());
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(name.to_string(), cfg);
		Producer::new(track, HangWire::legacy(crate::container::Kind::Data))
	};
	// "a" gets the lowest PID and so carries the PCR; "b" decodes two 25 fps frames early.
	let mut a = make("a.avc1", SPS);
	let mut b = make("b.avc1", SPS_PYRAMID);

	let idr = [0x65u8; 32];
	for i in 0..25u64 {
		let timestamp = Timestamp::from_millis(10_000 + i * 40).unwrap();
		for video in [&mut a, &mut b] {
			video
				.write(Frame {
					timestamp,
					decode: None,
					duration: None,
					payload: length_prefixed(&[&idr]),
					keyframe: true,
				})
				.unwrap();
		}
	}
	let _finished = a.finish().unwrap();
	let _finished = b.finish().unwrap();

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	// In transport order, every PES unit (either rendition) decodes at or after
	// the last PCR preceding it.
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut last_pcr = None;
	let mut units = 0usize;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(pcr) = packet.adaptation_field.as_ref().and_then(|af| af.pcr) {
			last_pcr = Some(pcr.as_u64() / 300);
		}
		if let Some(TsPayload::PesStart(pes)) = packet.payload {
			units += 1;
			let pts = pes.header.pts.expect("PES carried no PTS").as_u64();
			let decode = pes.header.dts.map(|t| t.as_u64()).unwrap_or(pts);
			// The clock starts a delay ahead of the timeline, so it may sit below zero.
			if let Some(pcr) = last_pcr {
				let ahead = decode.wrapping_sub(pcr) & ((1 << 33) - 1);
				assert!(ahead < 1 << 32, "unit decodes at {decode}, before the clock at {pcr}");
			}
		}
	}
	assert!(units >= 50, "expected both renditions' units, got {units}");
}

/// A frame cadence coarser than the grid backfills every missed slot: low-rate
/// video-only content (here 2.5 fps, 16 slots per frame) still asserts a uniform
/// 25 ms ramp. A tight backfill cap would skip slots on every frame and re-create
/// the clock jumps this grid exists to eliminate.
#[tokio::test(start_paused = true)]
async fn export_pcr_backfills_a_coarse_cadence() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	{
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
	}
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));

	let idr = [0x65u8; 32];
	for i in 0..10u64 {
		producer
			.write(Frame {
				timestamp: Timestamp::from_millis(10_000 + i * 400).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&idr]),
				keyframe: true,
			})
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut pcrs: Vec<u64> = Vec::new();
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(pcr) = packet.adaptation_field.as_ref().and_then(|af| af.pcr) {
			pcrs.push(pcr.as_u64() / 300);
		}
	}

	// 9 inter-frame spans of 400 ms, 16 slots each: every one backfilled.
	assert!(
		pcrs.len() > 100,
		"expected a dense backfilled clock, got {}",
		pcrs.len()
	);
	for (i, w) in pcrs.windows(2).enumerate() {
		let step = w[1].wrapping_sub(w[0]) & ((1 << 33) - 1);
		assert_eq!(step, 2250, "PCR interval off the grid at {i}: {w:?}");
	}
}

/// A declared marker restarts the program clock and table cadence. An audio-only
/// program is the worst case: the PSI has no keyframe to recover at, and the PCR-only
/// packet is the only adaptation field it ever writes.
#[tokio::test(start_paused = true)]
async fn discontinuity_re_emits_tables_and_resumes_the_clock() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		guard.audio.renditions.insert(name, cfg);
	}
	let _sdt = publish_sdt(&mut broadcast, &mut catalog);

	// 100ms frames in one-second groups.
	let write = |producer: &mut Producer<HangWire>, count: u64, offset: u64| {
		for i in 0..count {
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(offset + i * 100_000).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
					keyframe: i % 10 == 0,
				})
				.unwrap();
			if i % 10 == 9 {
				producer.cut(None).unwrap();
			}
		}
	};

	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Audio));
	let mut export = export_of(&consumer).await;

	// A ten-minute offset exercises the long rewind from the controlled stimulus
	// campaign. Drain five seconds before restarting at zero.
	write(&mut producer, 50, 600_000_000);
	let before = drain_frames(&mut export).await;
	assert_eq!(export.discontinuity(), 0, "no rewind yet");
	// Ten on the media's 500ms cadence, and the grid's copy in the 100ms periods between, a
	// slot laying each version once.
	assert_eq!(count_pid(&before, 0x0000), 50, "PAT on its cadence and the grid's");
	assert_eq!(count_pid(&before, 0x0011), 5, "SDT every second, half its 2s limit");

	// A forward marker must flush the last old frame instead of discarding it.
	producer.discontinuity().unwrap();
	write(&mut producer, 20, 605_000_000);
	producer.cut(None).unwrap();
	let marked = drain_frames(&mut export).await;
	let tail: Vec<_> = before
		.iter()
		.chain(&marked)
		.flat_map(|f| f.payload.iter().copied())
		.collect();
	let (_, audio_pts) = collect_pes_pts(&tail);
	// The carried tail may precede the refreshed PMT, so inspect all PES starts.
	let mut reader = TsPacketReader::new(Cursor::new(tail));
	let mut preserved = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::PesStart(pes)) = packet.payload {
			preserved |= pes.header.pts.unwrap().as_u64() == 604_900_000 * 90 / 1000;
		}
	}
	assert!(preserved, "forward marker discarded the pre-boundary tail");
	assert!(!audio_pts.is_empty());
	assert_eq!(export.discontinuity(), 1, "the marker was observed");

	let resume = marked
		.iter()
		.position(|f| f.timestamp.as_micros().unwrap() >= 605_000_000);
	let resume = resume.unwrap_or_else(|| {
		panic!(
			"resumed media missing, marked timestamps {:?}",
			marked
				.iter()
				.map(|f| f.timestamp.as_micros().unwrap())
				.collect::<Vec<_>>()
		)
	});
	assert_eq!(
		marked[resume].payload[3] & 0x30,
		0x20,
		"the new timeline leads with its clock"
	);
	let pcrs = collect_pcrs(&marked[resume..]);
	assert!(!pcrs.is_empty(), "clock resumed promptly");
	for pair in pcrs.windows(2) {
		assert_eq!(pair[1].1.wrapping_sub(pair[0].1) & ((1 << 33) - 1), 2250);
	}

	// Tables come back on cadence rather than waiting for the old 10-minute clock.
	assert!(
		count_pid(&marked[resume..], 0x0000) >= 1,
		"PAT re-emitted after the marker"
	);
	assert_eq!(count_discontinuity(&before), 0);
	assert_eq!(count_discontinuity(&marked), 1, "the break is flagged exactly once");
}

/// A program with more than one track marks the break once, not once per track. A
/// declared marker joins every rendition; no track is fenced across it.
#[tokio::test(start_paused = true)]
async fn discontinuity_flags_the_break_once_across_tracks() {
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

	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 300));
	let mut video = Producer::new(video_track, HangWire::legacy(crate::container::Kind::Video));
	let mut audio = Producer::new(audio_track, HangWire::legacy(crate::container::Kind::Audio));

	// One keyframe-led second per group on video, 100ms audio frames alongside it, a minute
	// in so a frame can go out the whole recording delay ahead of it.
	const MINUTE: u64 = 60_000_000;
	let write = |video: &mut Producer<HangWire>, audio: &mut Producer<HangWire>, start: u64, seconds: u64| {
		for sec in start..start + seconds {
			video
				.write(Frame {
					timestamp: Timestamp::from_micros(MINUTE + sec * 1_000_000).unwrap(),
					decode: None,
					duration: None,
					payload: length_prefixed(&[idr.as_slice()]),
					keyframe: true,
				})
				.unwrap();
			video.cut(None).unwrap();
			for tenth in 0..10u64 {
				audio
					.write(Frame {
						timestamp: Timestamp::from_micros(MINUTE + sec * 1_000_000 + tenth * 100_000).unwrap(),
						decode: None,
						duration: None,
						payload: Bytes::from_iter((0..180u16).map(|b| (b ^ tenth as u16) as u8)),
						keyframe: tenth == 0,
					})
					.unwrap();
			}
			audio.cut(None).unwrap();
		}
	};

	let mut export = export_of(&consumer).await;
	write(&mut video, &mut audio, 0, 4);
	let before = drain_frames(&mut export).await;
	assert_eq!(export.discontinuity(), 0);
	assert_eq!(count_discontinuity(&before), 0);

	// Independent counters can differ before the shared rewind. Forward markers
	// affect only video; audio must not be fenced out of a continuous timeline.
	for _ in 0..3 {
		video.discontinuity().unwrap();
	}
	video
		.write(Frame {
			timestamp: Timestamp::from_micros(MINUTE + 4_000_000).unwrap(),
			decode: None,
			duration: None,
			payload: length_prefixed(&[idr.as_slice()]),
			keyframe: true,
		})
		.unwrap();
	video.cut(None).unwrap();
	video
		.write(Frame {
			timestamp: Timestamp::from_micros(MINUTE + 4_100_000).unwrap(),
			decode: None,
			duration: None,
			payload: length_prefixed(&[idr.as_slice()]),
			keyframe: true,
		})
		.unwrap();
	video.cut(None).unwrap();
	// Audio stays quiet through the marker, so video waits for it and then goes
	// out around it once the wait lapses. The rewind restarts that wait for the new
	// generation, so it lapses twice.
	let mut marked = drain_frames(&mut export).await;
	for _ in 0..2 {
		kio::clock::sleep(RECORDING_MAX_AGE).await;
		marked.extend(drain_frames(&mut export).await);
	}
	assert_eq!(export.discontinuity(), 1, "local marker counts are not program epochs");
	let epoch = export.discontinuity();

	// Both tracks declare the same break and continue forward. Neither is fenced.
	video.discontinuity().unwrap();
	audio.discontinuity().unwrap();
	write(&mut video, &mut audio, 5, 2);
	// #3533: a content join on a continuous timeline, audio stepping only a sub-frame
	// (already re-anchored forward), arriving live behind the break.
	write(&mut video, &mut audio, 7, 2);
	let after = drain_frames(&mut export).await;

	assert_eq!(
		export.discontinuity(),
		epoch + 1,
		"one break, however many tracks saw it"
	);
	assert_eq!(
		after[0].payload[3] & 0x30,
		0x20,
		"the new timeline leads with its clock"
	);
	assert_eq!(count_discontinuity(&after), 1, "the break is flagged exactly once");
	let bytes: Vec<_> = after.iter().flat_map(|f| f.payload.iter().copied()).collect();
	// The old generation's last frame spreads up to its decode time, so its tail leads
	// `after`; read from the new generation's tables.
	let tables = bytes.chunks(188).position(|p| p[1] & 0x1f == 0 && p[2] == 0).unwrap() * 188;
	let bytes = bytes[tables..].to_vec();
	let (video_pts, audio_pts) = collect_pes_pts(&bytes);
	assert!(!video_pts.is_empty(), "video resumed");
	assert!(!audio_pts.is_empty(), "audio resumed");
	let mut reader = TsPacketReader::new(Cursor::new(bytes));
	let mut video_pid = None;
	let mut video_frames = 0;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) => {
				video_pid = pmt
					.es_info
					.iter()
					.find(|es| es.stream_type == StreamType::H264)
					.map(|es| es.elementary_pid.as_u16());
			}
			Some(TsPayload::PesStart(pes)) if Some(packet.header.pid.as_u16()) == video_pid => {
				let pts = pes.header.pts.unwrap().as_u64();
				assert!(
					pes.header.dts.is_none_or(|dts| dts.as_u64() <= pts),
					"DTS retained the old epoch"
				);
				video_frames += 1;
			}
			_ => {}
		}
	}
	assert!(video_frames > 0);
	video_pid.expect("video PID in PMT");

	// Both tracks keep emitting across the join; no fence.
	let joined = Timestamp::from_micros(MINUTE + 7_000_000).unwrap();
	assert!(
		video_timing(&after, joined..).len() >= 2,
		"video was not fenced across the join"
	);
	let mut counters = std::collections::HashMap::new();
	for frame in before.iter().chain(&marked).chain(&after) {
		for packet in frame.payload.as_chunks::<188>().0.iter() {
			let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
			let cc = packet[3] & 15;
			if let Some(prev) = counters.insert(pid, cc) {
				let expected = (prev + u8::from(packet[3] & 0x10 != 0)) & 15;
				assert_eq!(cc, expected, "counter gap on PID {pid}");
			}
		}
	}
}

/// Only skipped schedule slots flag the PCR, keeping the program and release clock.
/// Short holes keep the grid continuous; long ones exceed the scheduler's backfill window, and
/// with no delay each flags its resume. With a delay the export waits the whole of it for the
/// missing group, so the group after it is read right at its deadline, and a long hole may be
/// backfilled instead.
#[tokio::test(start_paused = true)]
async fn a_skipped_group_flags_the_clock() {
	let cases = [Duration::ZERO, Duration::from_millis(500)]
		.into_iter()
		.flat_map(|delay| [None, Some(1_000_000)].map(|rate| (delay, rate)));
	for (delay, rate) in cases {
		for missing in [0, 1, 60u64] {
			println!("delay {delay:?}, mux rate {rate:?}, missing {missing} groups per hole");
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
			let track = broadcast
				.create_track("a.aac", hang::container::track_info(hang::catalog::PRIORITY.audio))
				.unwrap();
			{
				let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
				cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
				cfg.container = Container::Legacy;
				catalog
					.modify(None)
					.unwrap()
					.audio
					.renditions
					.insert("a.aac".to_string(), cfg);
			}

			let mut export = open_export(crate::source::announced(&consumer).await, delay)
				.await
				.unwrap();
			if let Some(rate) = rate {
				export = export.with_mux_rate(rate).unwrap();
			}
			let start = kio::clock::now();
			let mut out = Vec::new();
			// 100 ms groups of five 20 ms frames, a minute in, with two short or long holes.
			for sequence in 0..80 + 2 * missing {
				let at = start.saturating_add(Duration::from_millis(sequence * 100));
				while let Ok(frame) = kio::clock::timeout_at(at, export.next()).await {
					out.push(frame.unwrap().expect("the source is still open"));
				}
				if !(20..20 + missing).contains(&sequence) && !(40 + missing..40 + 2 * missing).contains(&sequence) {
					let mut group = Lazy::new(&track);
					for k in 0..5u64 {
						let frame = Frame {
							timestamp: Timestamp::from_millis(60_000 + sequence * 100 + k * 20).unwrap(),
							decode: None,
							duration: None,
							payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
							keyframe: k == 0,
						};
						HangWire::legacy(crate::container::Kind::Audio)
							.write(&mut group.writer(), &[frame])
							.unwrap();
					}
					group.finish().unwrap();
				}
				out.extend(poll_frames(&mut export));
			}
			let _track = track.finish().unwrap();
			out.extend(drain_frames(&mut export).await);

			assert_eq!(export.discontinuity(), 0, "a skipped group is not a new program clock");
			let resumes: Vec<u64> = [20 + missing, 40 + 2 * missing]
				.into_iter()
				.filter(|_| missing == 60)
				.map(|sequence| (60_000 + sequence * 100) * 90)
				.collect();
			let flags = count_discontinuity(&out);
			match delay.is_zero() {
				true => assert_eq!(flags, resumes.len(), "each long hole flags its resume"),
				false => assert!(flags <= resumes.len(), "{flags} flags for {} long holes", resumes.len()),
			}
			assert_skip_discontinuity(&out, flags);
			let ts: Vec<u8> = out.iter().flat_map(|f| f.payload.iter().copied()).collect();
			let max_interval = rate.map_or(PCR_INTERVAL.as_micros(), |rate| {
				let packets = u128::from(rate.div_ceil(kodecs_mpegts::schedule::PACKET));
				(packets * 188 * 8 * 1_000_000).div_ceil(u128::from(rate))
			});
			for pair in out.windows(2) {
				let jumped =
					pair[1].timestamp.as_micros().unwrap() > pair[0].timestamp.as_micros().unwrap() + max_interval;
				assert_eq!(count_discontinuity(&pair[1..]), usize::from(jumped));
			}
			// Each flag lands right before the audio that resumes after its hole.
			let mut reader = TsPacketReader::new(Cursor::new(&ts));
			let (mut flagged, mut after) = (false, Vec::new());
			while let Some(packet) = reader.read_ts_packet().unwrap() {
				flagged |= packet
					.adaptation_field
					.is_some_and(|field| field.discontinuity_indicator);
				if let Some(TsPayload::PesStart(pes)) = packet.payload
					&& std::mem::take(&mut flagged)
				{
					after.extend(pes.header.pts.map(|pts| pts.as_u64()));
				}
			}
			assert_eq!(after.len(), flags);
			assert!(
				after.iter().all(|pts| resumes.contains(pts)),
				"the first PES after each flag resumes its hole: {after:?}, holes resume at {resumes:?}"
			);
			let (_, audio) = collect_pes_pts(&ts);
			assert!(
				audio.iter().any(|&pts| pts >= (60_000 + (70 + 2 * missing) * 100) * 90),
				"the audio after the skip went out"
			);
			assert_on_time(&out);
		}
	}
}

/// Timestamps restarting within one broadcast are a publisher bug, since a name always
/// means the same content: the export fails rather than rewind its clock.
#[tokio::test(start_paused = true)]
async fn a_timeline_restarting_at_zero_fails_the_export() {
	use crate::container::Container as _;

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("a.aac", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	{
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert("a.aac".to_string(), cfg);
	}

	let mut export = open_export(crate::source::announced(&consumer).await, Duration::from_millis(500))
		.await
		.unwrap();
	let start = kio::clock::now();
	// One-second groups of 20 ms frames for 10 s, then a group back at zero. The track refuses
	// a group whose first frame doesn't pass every previous frame, so the new keyframe
	// precedes the restart in the payload.
	for sequence in 0..11u64 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_secs(sequence))).await;
		let base = if sequence < 10 { sequence * 1_000 } else { 0 };
		let mut group = Lazy::new(&track);
		for k in 0..50u64 {
			let millis = if sequence == 10 && k == 0 {
				10_000
			} else {
				base + k * 20
			};
			let frame = Frame {
				timestamp: Timestamp::from_millis(millis).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
				keyframe: k == 0,
			};
			HangWire::legacy(crate::container::Kind::Audio)
				.write(&mut group.writer(), &[frame])
				.unwrap();
		}
		group.finish().unwrap();
		if sequence < 10 {
			poll_frames(&mut export);
		}
	}
	let (_, end) = drain_to_end(&mut export).await;
	assert!(
		matches!(end, Err(crate::Error::TimestampRewind(_))),
		"a restart at zero fails the export: {end:?}"
	);
}
