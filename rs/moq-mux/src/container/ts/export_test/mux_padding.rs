//! Null packets, the recorded mux rate, and the decoder buffers it has to fit.

use super::*;

/// Every PCR packet in transport order: its packet index in the stream, its value
/// (90 kHz), and the media timestamp of the frame carrying it.
/// [`collect_pcrs`] up to the last packet that carries media: past it, the clock runs on alone
/// to the last decode time, the media having gone out up to a delay ahead of it.
fn media_pcrs(frames: &[Frame]) -> Vec<(usize, u64, u128)> {
	let last = frames
		.iter()
		.flat_map(|frame| frame.payload.chunks(188))
		.enumerate()
		.filter(|(_, packet)| packet[3] & 0x10 != 0 && (packet[1] & 0x1f, packet[2]) != (0x1f, 0xff))
		.map(|(at, _)| at)
		.last()
		.unwrap_or_default();
	let mut pcrs = collect_pcrs(frames);
	// The clock packet after the last media closes its slot.
	let end = pcrs.partition_point(|&(at, ..)| at < last) + 1;
	pcrs.truncate(end);
	pcrs
}

/// A 4 s CBR-ish single-rendition H.264 feed at 25 fps, one second per group: the
/// shape of a broadcast contribution capture, and the one #3334 measured.
async fn export_cbr_video() -> Vec<Frame> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".h264"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	{
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
	}
	let mut video = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	for i in 0..100u64 {
		let keyframe = i % 25 == 0;
		let mut nal = vec![if keyframe { 0x65u8 } else { 0x41 }];
		nal.extend(std::iter::repeat_n(0xAB, 7_000));
		if keyframe && i > 0 {
			video.cut(None).unwrap();
		}
		video
			.write(Frame {
				decode: None,
				// A minute in, so a frame can go out the whole delay ahead of it.
				timestamp: Timestamp::from_micros(60_000_000 + i * 40_000).unwrap(),
				duration: None,
				payload: if keyframe {
					annexb(&[SPS, PPS, &nal])
				} else {
					annexb(&[&nal])
				},
				keyframe,
			})
			.unwrap();
	}
	let _finished = video.finish().unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_mux_rate(20_000_000)
		.unwrap()
		.with_replay();
	drain_frames(&mut exporter).await
}

/// A frame whose DTS sits on a PCR slot boundary still arrives in time to decode. A source
/// publishing its own 25 fps timestamps puts every fifth frame there, and an unpadded slot's
/// last packet is timed right up to the boundary. A receiver still has to drain that packet
/// into the decoder buffer, at the level's Rbx (16.8 Mb/s for level 3.1), so the frame has to
/// finish one packet's drain before it decodes.
#[tokio::test(start_paused = true)]
async fn a_frame_on_a_slot_boundary_finishes_before_it_decodes() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".h264"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	{
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert(track.name().to_string(), cfg);
	}
	let mut video = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	for i in 0..50u64 {
		let keyframe = i % 25 == 0;
		let mut nal = vec![if keyframe { 0x65u8 } else { 0x41 }];
		nal.extend(std::iter::repeat_n(0xAB, 2_000));
		if keyframe && i > 0 {
			video.cut(None).unwrap();
		}
		video
			.write(Frame {
				decode: None,
				// ffmpeg's 1.4 s start, on a slot boundary like every fifth frame after it.
				timestamp: Timestamp::from_micros(1_400_000 + i * 40_000).unwrap(),
				duration: None,
				// Each DTS is an earlier frame's PTS.
				payload: if keyframe {
					annexb(&[SPS_PYRAMID, PPS, &nal])
				} else {
					annexb(&[&nal])
				},
				keyframe,
			})
			.unwrap();
	}
	let _finished = video.finish().unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await, std::time::Duration::ZERO)
		.await
		.unwrap();
	let frames = drain_frames(&mut exporter).await;
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	let packets: Vec<&[u8]> = ts.chunks(188).collect();
	let pcrs: Vec<(usize, f64)> = collect_pcrs(&frames)
		.into_iter()
		.map(|(at, base, _)| (at, base as f64))
		.collect();
	// The time a receiver assigns the start of packet `at`, interpolated between PCRs.
	let time = |at: usize| {
		let k = pcrs.partition_point(|&(index, _)| index <= at).checked_sub(1)?;
		let (&(a, ta), &(b, tb)) = (pcrs.get(k)?, pcrs.get(k + 1)?);
		Some(ta + (tb - ta) * (at - a) as f64 / (b - a) as f64)
	};

	// Each video PES: its DTS (else PTS), and the packet it ends on.
	let mut units: Vec<(u64, usize)> = Vec::new();
	let mut video_pid = None;
	let mut reader = TsPacketReader::new(Cursor::new(ts.clone()));
	let mut at = 0;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		let pid = packet.header.pid.as_u16();
		match packet.payload {
			Some(TsPayload::Pmt(pmt)) => video_pid = pmt.es_info.first().map(|es| es.elementary_pid.as_u16()),
			Some(TsPayload::PesStart(pes)) if Some(pid) == video_pid => {
				let decode = pes.header.dts.or(pes.header.pts).unwrap().as_u64();
				units.push((decode, at));
			}
			Some(TsPayload::PesContinuation(_)) if Some(pid) == video_pid => units.last_mut().unwrap().1 = at,
			_ => {}
		}
		at += 1;
	}
	assert_eq!(packets.len(), at);

	// One packet at 16.8 Mb/s is 89.5 us, a little over 8 ticks of 90 kHz.
	let drain = 188.0 * 8.0 / 16_800_000.0 * 90_000.0;
	let mut on_boundary = 0;
	for &(decode, last) in &units {
		let Some(end) = time(last + 1) else { continue };
		on_boundary += usize::from(decode % 2_250 == 0);
		assert!(
			decode as f64 - end >= drain,
			"the unit decoding at {decode} finishes at {end:.1}, less than a packet's drain before it"
		);
	}
	assert!(
		on_boundary >= 5,
		"too few units on a slot boundary to judge: {on_boundary}"
	);
}

/// #3334: the clock a receiver recovers from *byte position* has to agree with the
/// values, because a byte stream carries no other timing. Emitting each media frame
/// whole put every PCR between two frames instead of among the bytes it labels, so
/// the grid #2967 made exact could not be read off the wire: consecutive clock
/// packets sat one packet apart with the media they described heaped between the
/// clusters, and a downstream stage re-deriving PCR from position regenerated the
/// original clustered distribution.
#[tokio::test(start_paused = true)]
async fn pcr_rides_the_bytes_it_labels() {
	let frames = export_cbr_video().await;
	let pcrs = media_pcrs(&frames);
	assert!(pcrs.len() > 100, "expected the full feed, got {} PCRs", pcrs.len());

	// Every step is one grid slot, to within the packet a PCR's byte position rounds it by
	// (75 us at 20 Mb/s), so every gap should carry the same span of media and therefore a
	// comparable number of packets.
	let step = PCR_INTERVAL.as_micros() as u64 * 90 / 1_000;
	for (i, w) in pcrs.windows(2).enumerate() {
		let value = w[1].1.wrapping_sub(w[0].1) & ((1 << 33) - 1);
		assert!(value.abs_diff(step) <= 7, "value step at {i}: {value}");
	}

	let gaps: Vec<usize> = pcrs.windows(2).map(|w| w[1].0 - w[0].0).collect();
	assert_eq!(
		gaps.iter().filter(|&&gap| gap == 1).count(),
		0,
		"no clock packet may sit adjacent to the previous one: {gaps:?}"
	);
	let mut sorted = gaps.clone();
	sorted.sort_unstable();
	let median = sorted[sorted.len() / 2];
	// The leading group carries the parameter sets and program tables on top of its
	// media, so allow generous headroom; what this rules out is the bimodal
	// distribution (one packet, then hundreds) that made the clock unrecoverable.
	assert!(
		sorted[0] * 3 >= median && sorted[sorted.len() - 1] <= median * 3,
		"packet gaps must track the interval the values assert, got {sorted:?}"
	);
}

/// The other half of #3334: a PCR's release stamp tracks the byte interval its
/// value asserts, including the difference between short and long padded slots.
#[tokio::test(start_paused = true)]
async fn padded_pcr_stamps_track_the_byte_clock() {
	let frames = export_cbr_video().await;
	let pcrs = collect_pcrs(&frames);
	assert_pcr_byte_stamps(&pcrs);
}

fn assert_pcr_byte_stamps(pcrs: &[(usize, u64, u128)]) {
	for (i, pair) in pcrs.windows(2).enumerate() {
		let packets = (pair[1].0 - pair[0].0) as u128;
		let expected = packets * 188 * 8 * 1_000_000 / 20_000_000;
		let actual = pair[1].2 - pair[0].2;
		assert!(
			actual.abs_diff(expected) <= 1,
			"PCR {i}: {actual} µs for {packets} packets"
		);
	}
}

/// The same positional property on a real reordered (B-frame) capture with a second
/// rendition, where the exporter has no uniform cadence to lean on: frames arrive in
/// decode order, and the two tracks advance the media clock at different rates. The
/// clock still lands among the bytes it labels rather than clustering.
#[tokio::test(start_paused = true)]
async fn pcr_stays_among_the_bytes_across_reordered_tracks() {
	let data = include_bytes!("../test_data/scte35/kyrion_dirtystart.ts");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_mux_rate(20_000_000)
		.unwrap();
	let frames = drain_frames(&mut exporter).await;
	let pcrs = media_pcrs(&frames);
	assert_eq!(exporter.dropped(), 0, "expected the full feed");
	// The joiner reads the newest group, 400 ms of video sent at most its 375 ms reach early.
	assert!(
		pcrs.len() > 15,
		"expected a clock across the group, got {} PCRs",
		pcrs.len()
	);

	let gaps: Vec<usize> = pcrs.windows(2).map(|w| w[1].0 - w[0].0).collect();
	assert_eq!(
		gaps.iter().filter(|&&gap| gap == 1).count(),
		0,
		"no clock packet may sit adjacent to the previous one: {gaps:?}"
	);

	assert_pcr_byte_stamps(&pcrs);
}

/// A clock packet carries no payload, so ISO 13818-1 2.4.3.3 says it must repeat
/// the continuity counter of whatever preceded it on its PID rather than advance
/// it. The clock rides a PID that also carries media, and slicing on the grid puts
/// clock packets *inside* a frame's packet run, whose counters were assigned when
/// the frame was muxed rather than when the bytes go out. Numbering the clock
/// packet from the counter's current value there lands it a whole frame ahead, and
/// an analyzer reports a discontinuity on it and another on the payload packet
/// after it.
#[tokio::test(start_paused = true)]
async fn payload_less_clock_packets_repeat_the_counter() {
	let frames = export_cbr_video().await;
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	assert_packet_aligned(&ts);

	let mut last: std::collections::HashMap<u16, u8> = std::collections::HashMap::new();
	let mut advanced = 0;
	let mut discontinuities = 0;
	for (i, packet) in ts.chunks(188).enumerate() {
		let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		let cc = packet[3] & 0x0f;
		let payload = packet[3] & 0x10 != 0;
		// A null packet's counter is undefined.
		if pid == 0x1fff {
			continue;
		}
		if let Some(&prev) = last.get(&pid) {
			if payload && cc != (prev + 1) & 0x0f {
				discontinuities += 1;
				eprintln!("discontinuity at packet {i} on pid {pid}: {prev} -> {cc}");
			} else if !payload && cc != prev {
				advanced += 1;
				eprintln!("payload-less packet {i} on pid {pid} advanced: {prev} -> {cc}");
			}
		}
		last.insert(pid, cc);
	}
	assert_eq!(advanced, 0, "payload-less packets must repeat the counter");
	assert_eq!(discontinuities, 0, "the counter must be continuous on every PID");
}

/// What a constant-rate receiver would measure of `ts`: the packets between its
/// first and last clock packet over the PCR ticks they span, how much of that was
/// null stuffing, and the widest PCR gap.
/// A heavy passage whose frames outrun the multiplex rate for longer than the delay, after a
/// light one with room to spare, fits when its units go out as early as the receiver's
/// buffers admit. Sent as late as the rate allows, the light passage's spare slots go out
/// empty and the heavy one misses its deadlines.
#[tokio::test(start_paused = true)]
async fn a_heavy_passage_fills_the_slots_before_it() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	{
		// Level 4.0: a 25 Mbit CPB, room for the whole passage sent early.
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 40,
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
	}
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	// 2 Mb/s carries 32 media packets a 25 ms slot, 51 a 40 ms frame. Two seconds of light
	// frames, then 0.8 s of frames half as big again as the rate carries, then light again.
	for i in 0..100u64 {
		let size = match i {
			50..70 => 77 * 184,
			_ => 1_000,
		};
		producer
			.write(Frame {
				timestamp: Timestamp::from_millis(10_000 + i * 40).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&vec![if i == 0 { 0x65 } else { 0x41 }; size]]),
				keyframe: i == 0,
			})
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let mut export = open_export(crate::source::announced(&consumer).await, Duration::from_millis(500))
		.await
		.unwrap()
		.with_mux_rate(2_000_000)
		.unwrap()
		.with_replay();
	let frames = drain_frames(&mut export).await;
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	assert_eq!(video_pes_timing(&ts).len(), 100, "every frame went out");
}

/// The output from its first null packet on, which marks the switch to a rate on the wire.
fn padded(ts: &[u8]) -> &[u8] {
	let first = ts
		.as_chunks::<188>()
		.0
		.iter()
		.position(|packet| *packet == super::super::export::NULL_PACKET)
		.expect("padding began");
	&ts[first * 188..]
}

/// Import a fixture into a broadcast whose catalog carries the `mpegts` section,
/// then export it. The producers live until the export drains.
async fn export_fixture(data: &[u8], mux_rate: Option<u64>) -> crate::Result<BytesMut> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(data, None).unwrap();
	let _finished = import.finish().unwrap();

	let mut export = export_of(&consumer).await;
	if let Some(mux_rate) = mux_rate {
		export = export.with_mux_rate(mux_rate)?;
	}
	let ts = drain_with(export).await;
	assert_packet_aligned(&ts);
	Ok(ts)
}

/// `BBB_CBR` is a 400 kb/s multiplex carrying 167 kb/s of media, which import
/// records as such, so export pads the media back to the recorded rate, and a packet a slot
/// more for its own clock and framing.
#[tokio::test(start_paused = true)]
async fn export_pads_to_the_recorded_mux_rate() {
	let ts = export_fixture(super::super::fixture::BBB_CBR, None).await.unwrap();
	let clocked = Clocked::of(&ts);
	assert!(clocked.nulls > 0, "no null stuffing was emitted");
	let rate = clocked.rate();
	assert!(
		rate.abs_diff(460_160) * 100 <= 460_160,
		"output runs at {rate} b/s, not the recorded 400 kb/s and 60,160 b/s"
	);
	assert!(
		clocked.max_gap <= 40 * 27_000,
		"PCR gap of {} ticks exceeds 40 ms",
		clocked.max_gap
	);
}

/// The builder override wins over the catalog's recorded rate.
#[tokio::test(start_paused = true)]
async fn export_mux_rate_override_beats_the_catalog() {
	let ts = export_fixture(super::super::fixture::BBB_CBR, Some(1_000_000))
		.await
		.unwrap();
	let rate = Clocked::of(&ts).rate();
	assert!(
		rate.abs_diff(1_000_000) * 100 <= 1_000_000,
		"output runs at {rate} b/s, not the 1 Mb/s override"
	);
}

#[tokio::test(start_paused = true)]
async fn zero_override_disables_padding() {
	let ts = export_fixture(super::super::fixture::BBB_CBR, Some(0)).await.unwrap();
	assert_eq!(Clocked::of(&ts).nulls, 0);
}

#[tokio::test(start_paused = true)]
async fn export_mux_rate_override_is_bounded() {
	for rate in [1, 60_160, 1_000_000_001, u64::MAX] {
		let err = export_fixture(super::super::fixture::BBB_CBR, Some(rate))
			.await
			.unwrap_err();
		assert!(err.to_string().contains("multiplex rate"), "{err}");
	}
}

/// A catalog rate above the host ceiling leaves the export unpadded.
#[tokio::test(start_paused = true)]
async fn export_refuses_an_absurd_catalog_mux_rate() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(u64::MAX);

	let mut export = export_of(&consumer).await;
	assert!(
		kio::clock::timeout(Duration::from_millis(10), export.next())
			.await
			.is_err()
	);

	let mut unpadded = export_of(&consumer).await.with_mux_rate(0).unwrap();
	assert!(
		kio::clock::timeout(Duration::from_millis(10), unpadded.next())
			.await
			.is_err()
	);
}

/// A VBR source records no rate, and without one nothing is padded.
#[tokio::test(start_paused = true)]
async fn export_without_a_mux_rate_is_unpadded() {
	let ts = export_fixture(include_bytes!("../test_data/scte35/bbb5s.ts"), None)
		.await
		.unwrap();
	assert_eq!(Clocked::of(&ts).nulls, 0, "null packets in an unpadded export");
}

/// 1 Mb/s is 16.62 packets per 25 ms slot. The fractional remainder carries across slots
/// instead of rounding each one, and each PCR is the time of its own byte at the rate, so
/// every PCR is within a system clock tick of its byte position: far inside the ±500 ns
/// PCR accuracy a TR 101 290 probe holds it to. Also the override supplying a rate to a
/// catalog that has none.
#[tokio::test(start_paused = true)]
async fn export_pcr_is_its_byte_position_at_the_rate() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let name = broadcast.unique_name(".aac");
	let mut producer = aac_rendition(&mut broadcast, &mut catalog, &name);
	// Ten seconds of small frames: a few kb/s of media under a 1 Mb/s rate.
	for i in 0..500u64 {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(i * 20_000).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from(vec![i as u8; 16]),
				keyframe: i % 50 == 0,
			})
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_mux_rate(1_000_000)
		.unwrap();
	let ts = drain_with(export).await;
	assert_packet_aligned(&ts);

	let clocked = Clocked::of(&ts);
	assert!(clocked.nulls > 0, "no null stuffing was emitted");
	let pcrs = pcr_positions(&ts);
	assert!(pcrs.len() > 300, "expected a long run of slots, got {}", pcrs.len());
	let (first, base) = pcrs[0];
	for &(index, pcr) in &pcrs {
		let at = (index - first) as u128 * 188 * 8 * 27_000_000 / 1_000_000;
		let off = (u128::from(pcr - base)).abs_diff(at);
		assert!(
			off <= 1,
			"the PCR at packet {index} is {off} ticks off its byte position"
		);
	}
}

/// An FFmpeg TS of audio alone, packed as it does by default, exports with the CLI's 1 s delay and
/// the rate the source recorded, whatever the codec and however its frames peak: the rate it pads to
/// carries what the audio sends, its tables and its clock, though the source recorded one with no
/// room beyond its own packing. So it does whether the export joins with the rate recorded,
/// takes it up mid-stream, or is given it.
#[tokio::test(start_paused = true)]
async fn an_ffmpeg_audio_source_exports_at_its_recorded_rate() {
	for (name, data) in [
		("aac", &include_bytes!("../test_data/ffmpeg_aac.ts")[..]),
		("aac_pulse", include_bytes!("../test_data/ffmpeg_aac_pulse.ts")),
		("ac3", include_bytes!("../test_data/ffmpeg_ac3.ts")),
		("eac3", include_bytes!("../test_data/ffmpeg_eac3.ts")),
		("mp2", include_bytes!("../test_data/ffmpeg_mp2.ts")),
		("opus", include_bytes!("../test_data/ffmpeg_opus.ts")),
	] {
		let recorded = Clocked::of(data).rate();
		let padded = recorded + kodecs_mpegts::schedule::PACKET;
		for rate in [Rate::Recorded, Rate::Measured, Rate::Given(padded)] {
			let (ts, dropped) = paced_export(data, rate, Duration::from_secs(1)).await;
			assert_packet_aligned(&ts);
			assert_eq!(dropped, 0, "{name}, {rate:?}: every frame made its deadline");
			let out = Clocked::of(&ts).rate();
			match rate {
				Rate::Given(_) => assert!(out.abs_diff(padded) <= 1, "{name}: padded to {out} b/s, not {padded}"),
				_ => assert!(
					out > recorded,
					"{name}, {rate:?}: padded to {out} b/s, no more than the recorded {recorded}"
				),
			}
		}
	}
	// With too little delay to send it ahead, AAC still finds room in each slot it decodes in,
	// sized from the frames read since the catalog declares no bitrate. Frames that arrive after
	// their decode time drop, but none misses a deadline once scheduled.
	let data = include_bytes!("../test_data/ffmpeg_aac.ts");
	for delay in [Duration::ZERO, Duration::from_millis(25)] {
		let (ts, _dropped) = paced_export(data, Rate::Recorded, delay).await;
		assert!(
			Clocked::of(&ts).rate() > Clocked::of(data).rate() + kodecs_mpegts::schedule::PACKET,
			"{delay:?}"
		);
	}
}

/// The input and output PES cadences drift across each other. At short delays even
/// one shared release key can cost a frame when the rate arrives after the anchor.
/// Longer delays cover learning the rate during acquisition.
#[tokio::test(start_paused = true)]
async fn an_ffmpeg_audio_source_keeps_its_audio_when_the_rate_arrives() {
	for (name, data) in [
		("aac", &include_bytes!("../test_data/ffmpeg_aac.ts")[..]),
		("aac_pulse", include_bytes!("../test_data/ffmpeg_aac_pulse.ts")),
		("ac3", include_bytes!("../test_data/ffmpeg_ac3.ts")),
		("eac3", include_bytes!("../test_data/ffmpeg_eac3.ts")),
		("mp2", include_bytes!("../test_data/ffmpeg_mp2.ts")),
		("opus", include_bytes!("../test_data/ffmpeg_opus.ts")),
	] {
		let recorded = Clocked::of(data).rate();
		for delay in (200..=500).step_by(25).chain([2000, 3000]).map(Duration::from_millis) {
			// A 186 ms PES leaves less than one transport slot at 200 ms.
			let rates: &[_] = if delay == Duration::from_millis(200) {
				&[Rate::Recorded, Rate::Given(recorded + kodecs_mpegts::schedule::PACKET)]
			} else {
				&[Rate::Measured]
			};
			for &rate in rates {
				let (ts, dropped) = paced_export(data, rate, delay).await;
				assert_eq!(dropped, 0, "{name}, {rate:?}, {delay:?}: every frame made its deadline");
				let out = Clocked::of(&ts).rate();
				assert!(
					out > recorded,
					"{name}, {rate:?}, {delay:?}: padded to {out} b/s, no more than the recorded {recorded}"
				);
			}
		}
	}
}

/// FFmpeg packs 186 ms of audio per PES, which a 100 ms delay cannot send ahead at the source's
/// rate. The rate arriving mid-stream costs a running export nothing: it goes on unpadded.
#[tokio::test(start_paused = true)]
async fn a_rate_measured_at_a_delay_shorter_than_the_source_sends_ahead_leaves_the_output_unpadded() {
	let data = include_bytes!("../test_data/ffmpeg_ac3.ts");
	let delay = Duration::from_millis(100);
	let (unpadded, dropped) = paced_export(data, Rate::Given(0), delay).await;
	let (measured, measured_dropped) = paced_export(data, Rate::Measured, delay).await;
	assert_eq!(Clocked::of(&measured).nulls, 0);
	assert_eq!(measured_dropped, dropped);
	assert_eq!(measured, unpadded);
}

/// A single stall is not a sustained shortfall, whether it lands within the
/// first measurement window, across its end or after it.
#[tokio::test(start_paused = true)]
async fn a_rate_measured_after_a_stall_does_not_refuse_the_delay() {
	for (name, data) in [
		("aac", &include_bytes!("../test_data/ffmpeg_aac.ts")[..]),
		("ac3", include_bytes!("../test_data/ffmpeg_ac3.ts")),
		("eac3", include_bytes!("../test_data/ffmpeg_eac3.ts")),
		("mp2", include_bytes!("../test_data/ffmpeg_mp2.ts")),
	] {
		let recorded = Clocked::of(data).rate();
		for from in [300, 600, 900, 1_100].map(Duration::from_millis) {
			let stall = Some((from, Duration::from_millis(900)));
			let (ts, _dropped) = try_stalled_export(data, Rate::Measured, Duration::from_secs(1), stall)
				.await
				.unwrap_or_else(|err| panic!("{name}, stalled at {from:?}: {err}"));
			let out = Clocked::of(&ts).rate();
			assert!(
				out > recorded,
				"{name}, stalled at {from:?}: padded to {out} b/s, not past {recorded}"
			);
		}
	}
}

/// Where [`paced_export`] takes its multiplex rate from.
#[derive(Clone, Copy, Debug)]
enum Rate {
	/// The catalog, which records the source's own from the start, as a restarted import's does.
	Recorded,
	/// The catalog, joining before the import has measured it and taking it up from there.
	Measured,
	/// The builder, from the start.
	Given(u64),
}

/// Import `data` live, each stretch to a PCR on PID 0x100 arriving when its clock says, and export
/// it at `rate` and `delay` from the first stretch on until 4 s of media. Returns the output and the frames it
/// dropped.
async fn paced_export(data: &[u8], rate: Rate, delay: Duration) -> (BytesMut, u64) {
	try_paced_export(data, rate, delay).await.expect("exporter error")
}

/// [`paced_export`], returning the export's error rather than failing on it.
async fn try_paced_export(data: &[u8], rate: Rate, delay: Duration) -> Result<(BytesMut, u64), crate::Error> {
	try_stalled_export(data, rate, delay, None).await
}

/// [`try_paced_export`], its import held up once by a `stall` from `at` into the source: what
/// the source sends meanwhile arrives at once as it ends, and the rest on time.
async fn try_stalled_export(
	data: &[u8],
	rate: Rate,
	delay: Duration,
	stall: Option<(Duration, Duration)>,
) -> Result<(BytesMut, u64), crate::Error> {
	let mut initial = crate::catalog::hang::Catalog::<tscat::Ext>::default();
	if let Rate::Recorded = rate {
		initial.ext.mpegts.mux_rate = Some(Clocked::of(data).rate());
	}
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog =
		crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default().with_catalog(initial)).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());

	let chunks = pcr_chunks(data, 0x100);
	assert!(chunks.len() > 10, "{} PCRs", chunks.len());
	let (mut at, first) = (0, chunks[0].1);
	let start = kio::clock::now();
	let mut export = None;
	for (end, pcr) in chunks {
		let mut due = Duration::from_nanos(pcr.saturating_sub(first) * 1000 / 27);
		if let Some((from, stall)) = stall
			&& (from..from + stall).contains(&due)
		{
			due = from + stall;
		}
		kio::clock::sleep(due.saturating_sub(start.elapsed())).await;
		import.decode_at(&data[at * 188..end * 188], None).unwrap();
		at = end;
		if export.is_none() {
			let source = crate::source::announced(&consumer).await;
			let catalog = source
				.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
				.await
				.unwrap();
			export = Some(tokio::spawn(async move {
				let export = Export::new(source, catalog)
					.with_delay(crate::container::export::Delay::Fixed(delay))
					.unwrap();
				let mut export = match rate {
					Rate::Recorded | Rate::Measured => export,
					Rate::Given(rate) => export.with_mux_rate(rate).unwrap(),
				};
				let mut ts = BytesMut::new();
				// The catalog stays open, so the export pads on: stop with the media.
				while let Some(frame) = export.next().await? {
					ts.extend_from_slice(&frame.payload);
					if frame.timestamp >= Timestamp::from_secs(4).unwrap() {
						break;
					}
				}
				Ok((ts, export.dropped()))
			}));
		}
	}
	import.decode_at(&data[at * 188..], None).unwrap();
	let _finished = import.finish().unwrap();
	export.unwrap().await.unwrap()
}

/// Unpadded MP2, packed as many frames a PES as its 3,584-byte B leaves room for, keeps within B
/// (ISO 13818-1 2.4.2.6) as a receiver times each packet: between the PCRs around it. The
/// schedule times a slot's packets only to the slot, so a PES filling B whole would go out before
/// the last frames of the PES ahead of it leave.
#[tokio::test(start_paused = true)]
async fn unpadded_mp2_keeps_within_its_decoder_buffer() {
	// 96 kb/s stereo at 48 kHz: 1,152 samples, 24 ms and 288 bytes a frame.
	const FRAME: u64 = 24_000;
	const LEN: usize = 288;
	const B: i128 = 3_584;
	const WRAP: i128 = (1 << 33) * 300;

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".mp2"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let mut config = AudioConfig::new(AudioCodec::Mp2, 48_000, 2);
	config.container = Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(track.name().to_string(), config);
	let mut producer = Producer::new(track, HangWire::legacy(Kind::Audio));
	let mut payload = vec![0; LEN];
	payload[..4].copy_from_slice(&[0xff, 0xfd, 0x64, 0x00]);
	for i in 0..250u64 {
		if i > 0 && i.is_multiple_of(25) {
			producer.cut(None).unwrap();
		}
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(i * FRAME).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from(payload.clone()),
				keyframe: i.is_multiple_of(25),
			})
			.unwrap();
	}
	let _finished = producer.finish().unwrap();
	let ts = drain(consumer).await;

	// Each PCR (27 MHz, unwrapped) by packet index, and each packet on the audio PID with the
	// PES bytes it carries.
	let mut pcrs: Vec<(usize, i128)> = Vec::new();
	let mut audio: Vec<(usize, i128)> = Vec::new();
	// Each PES's PTS (27 MHz, its 33 bits as carried), header bytes and first packet.
	let mut starts: Vec<(i128, i128, usize)> = Vec::new();
	let mut audio_pid = None;
	for (index, packet) in ts.chunks(188).enumerate() {
		let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
		let mut offset = 4;
		if packet[3] & 0x20 != 0 {
			if packet[4] >= 7 && packet[5] & 0x10 != 0 {
				let b = &packet[6..12];
				let base = (i128::from(b[0]) << 25)
					| (i128::from(b[1]) << 17)
					| (i128::from(b[2]) << 9)
					| (i128::from(b[3]) << 1)
					| (i128::from(b[4]) >> 7);
				let mut ticks = base * 300 + ((i128::from(b[4] & 1) << 8) | i128::from(b[5]));
				if let Some(&(_, last)) = pcrs.last() {
					ticks += (last - ticks + WRAP / 2).div_euclid(WRAP) * WRAP;
				}
				pcrs.push((index, ticks));
			}
			offset += 1 + usize::from(packet[4]);
		}
		if packet[3] & 0x10 == 0 || offset >= 188 {
			continue;
		}
		let body = &packet[offset..];
		if packet[1] & 0x40 != 0 && body.starts_with(&[0, 0, 1, 0xc0]) {
			let q = &body[9..14];
			let pts = (i128::from((q[0] >> 1) & 7) << 30)
				| (i128::from(q[1]) << 22)
				| (i128::from(q[2] >> 1) << 15)
				| (i128::from(q[3]) << 7)
				| (i128::from(q[4]) >> 1);
			starts.push((pts * 300, 9 + i128::from(body[8]), audio.len()));
			audio_pid = Some(pid);
		}
		if audio_pid == Some(pid) {
			audio.push((index, body.len() as i128));
		}
	}
	assert!(pcrs.len() > 10, "too few PCRs: {}", pcrs.len());
	// A packet arrives where the PCRs around it put it, at the edge segment's slope past them.
	let at = |index: usize| -> i128 {
		let k = pcrs.partition_point(|&(i, _)| i <= index).clamp(1, pcrs.len() - 1);
		let ((i0, t0), (i1, t1)) = (pcrs[k - 1], pcrs[k]);
		t0 + (t1 - t0) * (index as i128 - i0 as i128) / (i1 as i128 - i0 as i128)
	};

	// Bytes enter B as each packet arrives; each frame leaves at its decode time, the PES header
	// with the first.
	let mut removals: Vec<(i128, i128)> = Vec::new();
	for (n, &(pts, header, first)) in starts.iter().enumerate() {
		let end = starts.get(n + 1).map_or(audio.len(), |next| next.2);
		let bytes: i128 = audio[first..end].iter().map(|&(_, bytes)| bytes).sum();
		let frames = (bytes - header) / LEN as i128;
		assert_eq!(frames * LEN as i128 + header, bytes, "PES {n} carries whole frames");
		let time = at(audio[first].0);
		let pts = pts + (time - pts + WRAP / 2).div_euclid(WRAP) * WRAP;
		for k in 0..frames {
			let size = LEN as i128 + if k == 0 { header } else { 0 };
			removals.push((pts + k * i128::from(FRAME) * 27, size));
		}
	}
	removals.sort();
	assert!(removals.len() >= 200, "too few frames decoded: {}", removals.len());

	let (mut arrived, mut removed, mut next, mut peak) = (0, 0, 0, 0);
	for &(index, bytes) in &audio {
		let time = at(index);
		while next < removals.len() && removals[next].0 <= time {
			removed += removals[next].1;
			next += 1;
		}
		arrived += bytes;
		peak = peak.max(arrived - removed);
	}
	assert!(peak <= B, "B peaked at {peak} of its {B} bytes");
}

/// At both packet phases the last slot holds only four of the five packets an 800-byte AAC frame needs.
/// A backlog arriving in its last slot loses that frame, not the whole export.
#[tokio::test(start_paused = true)]
async fn audio_too_late_to_fit_does_not_stop_a_padded_export() {
	for rate in [4 * kodecs_mpegts::schedule::PACKET, 242_000] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
		let mut export = open_export(crate::source::announced(&consumer).await, Duration::from_millis(500))
			.await
			.unwrap()
			.with_mux_rate(rate)
			.unwrap();
		let start = kio::clock::now();
		let mut out = Vec::new();
		for ms in (0..=2000).step_by(20) {
			let arrival = if ms >= 1000 { ms.max(1590) } else { ms };
			let until = start.saturating_add(Duration::from_millis(arrival));
			while let Ok(next) = kio::clock::timeout_at(until, export.next()).await {
				out.push(next.unwrap().unwrap());
			}
			if ms == 1000 {
				audio
					.write(Frame {
						decode: None,
						timestamp: Timestamp::from_millis(60_005 + ms).unwrap(),
						duration: None,
						payload: Bytes::from(vec![0x21; 800]),
						keyframe: true,
					})
					.unwrap();
				audio.cut(None).unwrap();
			} else {
				write_aac(&mut audio, ms);
			}
			out.extend(poll_frames(&mut export));
		}
		assert!(export.dropped() > 0);
		let _finished = audio.finish().unwrap();
		catalog.finish().unwrap();
		out.extend(drain_frames(&mut export).await);
		assert_eq!(access_units(&out), 101 - export.dropped() as usize);
	}
}

/// A stall consumes the spare just before a slow rate arrives. Each AAC unit
/// needs five packets and the new rate carries only four per slot.
#[tokio::test(start_paused = true)]
async fn a_late_rate_waits_for_fresh_audio_spare() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.program_descriptors
		.push(tscat::Descriptor {
			tag: 0x80,
			data: Bytes::from_static(&[1]),
		});
	let source = crate::source::announced(&consumer).await;
	let stream = source
		.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut measured = Export::new(source, stream)
		.with_delay(crate::container::export::Delay::Fixed(Duration::from_millis(500)))
		.unwrap();
	assert!(poll_frames(&mut measured).is_empty());
	let start = kio::clock::now();
	let mut out = Vec::new();
	for ms in (0..6000).step_by(60) {
		let arrival = if ms >= 600 { ms.max(1090) } else { ms };
		let until = start.saturating_add(Duration::from_millis(arrival));
		while let Ok(next) = kio::clock::timeout_at(until, measured.next()).await {
			out.push(next.unwrap().unwrap());
		}
		if ms == 1140 {
			assert!(!out.is_empty());
			assert!(
				measured.stats().release.margin.is_some_and(|ms| ms < 25),
				"{:?}",
				measured.stats().release.margin
			);
			catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(3 * kodecs_mpegts::schedule::PACKET);
		}
		audio
			.write(Frame {
				decode: None,
				timestamp: Timestamp::from_millis(60_005 + ms).unwrap(),
				duration: None,
				payload: Bytes::from(vec![0x21; 800]),
				keyframe: true,
			})
			.unwrap();
		audio.cut(None).unwrap();
		out.extend(poll_frames(&mut measured));
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	out.extend(drain_frames(&mut measured).await);
	assert_eq!(access_units(&out), 100 - measured.dropped() as usize);
	let bytes: Vec<_> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let padded = padded(&bytes);
	assert_eq!(Clocked::of(padded).rate(), 240_640);
	for pair in pcr_positions(padded).windows(2) {
		assert_eq!(pair[1].0 - pair[0].0, 4);
	}
}

/// Export 128 kb/s of E-AC-3 at `delay`, each frame but the first arriving `spare` before its
/// deadline, with `rate` recorded a second in, beside a TDT if `tdt`. Returns how long after that the output padded, if it
/// did, having checked that no frame dropped or went out late.
async fn late_rate_with_spare(rate: u64, delay: Duration, spare: Duration, tdt: bool) -> Option<Duration> {
	const FRAME: u64 = 32;
	const RATE_AT: u64 = 1_024;
	// 512 bytes of independent substream 0: six blocks of 48 kHz stereo.
	let mut payload = vec![0; 512];
	payload[..6].copy_from_slice(&[0x0b, 0x77, 0x00, 0xff, 0x34, 0x80]);
	let payload = Bytes::from(payload);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let track = broadcast
		.create_track("a.eac3", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut config = AudioConfig::new(AudioCodec::Ec3, 48_000, 2);
	config.container = Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert("a.eac3".into(), config);
	if tdt {
		let entry = tscat::SiEntry {
			track: "tdt".into(),
			..Default::default()
		};
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.ext.mpegts.si.entry(0x14).or_default().insert(0x70, entry);
	}
	let mut audio = Producer::new(track, HangWire::legacy(Kind::Audio));
	let source = crate::source::announced(&consumer).await;
	let stream = source
		.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut export = Export::new(source, stream)
		.with_delay(crate::container::export::Delay::Fixed(delay))
		.unwrap();

	let start = kio::clock::now();
	let late = delay - spare;
	let mut out = Vec::new();
	let mut padded = None;
	for ms in (0..8_000).step_by(FRAME as usize) {
		// The first frame anchors the clock, which every later one then runs behind.
		let arrival = Duration::from_millis(ms) + if ms == 0 { Duration::ZERO } else { late };
		while let Ok(next) = kio::clock::timeout_at(start.saturating_add(arrival), export.next()).await {
			let frame = next.unwrap().unwrap();
			if padded.is_none() && (frame.payload.as_chunks::<188>().0).contains(&super::super::export::NULL_PACKET) {
				padded = Some(start.elapsed() - Duration::from_millis(RATE_AT) - late);
			}
			out.push(frame);
		}
		if ms == RATE_AT {
			catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(rate);
		}
		audio
			.write(Frame {
				decode: None,
				timestamp: Timestamp::from_millis(60_000 + ms).unwrap(),
				duration: None,
				payload: payload.clone(),
				keyframe: true,
			})
			.unwrap();
		audio.cut(None).unwrap();
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	out.extend(drain_frames(&mut export).await);
	assert_eq!(export.dropped(), 0, "{rate} b/s, {delay:?}");
	assert!(assert_on_time(&out) > 0, "{rate} b/s, {delay:?}");
	padded
}

/// Too little of a tight delay is left to send audio further ahead, but the late rate has room for it
/// in every slot as it goes out already: the output pads without the lead rather than wait for
/// spare that never comes.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn a_late_rate_with_room_pads_without_audio_spare() {
	for delay in [200, 250, 300].map(Duration::from_millis) {
		let padded = late_rate_with_spare(400_000, delay, Duration::from_millis(25), false).await;
		// The window under way, then two whole ones without progress.
		assert!(
			padded.is_some_and(|after| after < Duration::from_secs(4)),
			"{delay:?}: padded after {padded:?}"
		);
	}
	assert!(!logs_contain("the output is not padded yet"));
}

/// Without room in every slot the same handoff keeps waiting, its audio on time, and says so once.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn a_late_rate_without_room_waits_for_audio_spare_and_warns() {
	let padded = late_rate_with_spare(200_000, Duration::from_millis(200), Duration::from_millis(25), false).await;
	assert_eq!(padded, None);
	logs_assert(|lines| {
		match lines
			.iter()
			.filter(|line| line.contains("the output is not padded yet"))
			.count()
		{
			1 => Ok(()),
			count => Err(format!("warned {count} times")),
		}
	});
}

/// A TDT goes out on its own clock, which the room check does not count, so the output waits.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn a_late_rate_beside_a_tdt_waits_for_audio_spare_and_warns() {
	let padded = late_rate_with_spare(400_000, Duration::from_millis(200), Duration::from_millis(25), true).await;
	assert_eq!(padded, None);
	assert!(logs_contain("the output is not padded yet"));
}

/// An absent rate must cost no more latency than explicit unpadded output. A
/// later rate still takes effect.
#[tokio::test(start_paused = true)]
async fn an_absent_rate_keeps_unpadded_latency_until_the_rate_arrives() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.program_descriptors
		.push(tscat::Descriptor {
			tag: 0x80,
			data: Bytes::from_static(&[1]),
		});
	let source = crate::source::announced(&consumer).await;
	let open = || async {
		let stream = source
			.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		Export::new(source.clone(), stream)
			.with_delay(crate::container::export::Delay::Fixed(Duration::from_millis(500)))
			.unwrap()
	};
	let mut measured = open().await;
	assert!(poll_frames(&mut measured).is_empty());
	let mut unpadded = open().await.with_mux_rate(0).unwrap();
	let start = kio::clock::now();
	let mut padded = false;
	for ms in (0..4000).step_by(20) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
		if ms == 2000 {
			catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(4 * kodecs_mpegts::schedule::PACKET);
		}
		write_aac(&mut audio, ms);
		let actual = poll_frames(&mut measured);
		let reference = poll_frames(&mut unpadded);
		if ms < 2000 {
			assert_eq!(
				actual.last().map(|f| f.timestamp),
				reference.last().map(|f| f.timestamp),
				"at {ms} ms"
			);
		} else {
			padded |= actual.iter().any(|frame| {
				frame
					.payload
					.as_chunks::<188>()
					.0
					.contains(&super::super::export::NULL_PACKET)
			});
		}
	}
	assert!(padded);
	assert_eq!(measured.dropped(), 0);
}
