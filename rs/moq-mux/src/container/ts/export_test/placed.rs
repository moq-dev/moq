//! PES and sections placed at the byte position their source had.

use super::*;

/// A program carrying a `pesPacket` track, for [`export_placed`].
struct Placed {
	/// The PTS in ms of each video frame, the first a keyframe; none leaves AAC to clock it.
	video: Vec<u64>,
	/// The private data track's `mpegts.tracks` entry.
	entry: tscat::Track,
	/// Each frame's placement in ms, and its bytes: one PES packet.
	pes: Vec<(u64, Vec<u8>)>,
	/// Also describe the private data track as an AAC rendition.
	rendition: bool,
	mux_rate: Option<u64>,
}

impl Placed {
	fn new(pes: Vec<(u64, Vec<u8>)>) -> Self {
		let mut entry = tscat::Track::new(PLACED_PID);
		entry.pes_packet = Some(tscat::PesPacket::new(0x06));
		Self {
			video: Vec::new(),
			entry,
			pes,
			rendition: false,
			mux_rate: None,
		}
	}
}

/// Export `placed` beside an AAC rendition running past its last PES, returning every slice.
async fn export_placed(placed: Placed) -> crate::Result<Vec<Frame>> {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast.clone(),
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let mut video = None;
	if !placed.video.is_empty() {
		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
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
		video = Some(Producer::new(track, HangWire::legacy(crate::container::Kind::Video)));
	}

	let mut aac = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);

	aac.description = Some(Bytes::from_static(&[0x11, 0x90]));
	aac.container = Container::Legacy;
	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(track.name().to_string(), aac.clone());
	let mut audio = Producer::new(track, HangWire::legacy(crate::container::Kind::Audio));

	let track = broadcast
		.create_track(
			broadcast.unique_name(".ts"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	{
		let mut guard = catalog.modify(None).unwrap();
		guard.ext.mpegts.tracks.insert(track.name().to_string(), placed.entry);
		if placed.rendition {
			guard.audio.renditions.insert(track.name().to_string(), aac);
		}
	}
	let mut data = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));

	for (k, &pts) in placed.video.iter().enumerate() {
		let slice = vec![if k == 0 { 0x65u8 } else { 0x41 }; 400];
		video
			.as_mut()
			.unwrap()
			.write(Frame {
				timestamp: Timestamp::from_millis(pts).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&slice]),
				keyframe: k == 0,
			})
			.unwrap();
	}
	let end = placed
		.pes
		.iter()
		.map(|&(ms, _)| ms)
		.chain(placed.video.iter().copied())
		.max();
	let end = (end.unwrap_or(0) + 500) * 1_000;
	let mut index = 0;
	while index * AUDIO_US < end {
		audio
			.write(Frame {
				timestamp: Timestamp::from_micros(index * AUDIO_US).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from(vec![index as u8; 180]),
				keyframe: index.is_multiple_of(AUDIO_GROUP),
			})
			.unwrap();
		index += 1;
	}
	for (ms, pes) in placed.pes {
		data.write(Frame {
			timestamp: Timestamp::from_millis(ms).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from(pes),
			keyframe: true,
		})
		.unwrap();
	}
	if let Some(video) = video.as_mut() {
		video.finish_in_place().unwrap();
	}
	let _finished = audio.finish().unwrap();
	let _finished = data.finish().unwrap();

	let mut exporter = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await?
	.with_replay();
	if let Some(rate) = placed.mux_rate {
		exporter = exporter.with_mux_rate(rate)?;
	}
	let mut out = Vec::new();
	while let Ok(next) = kio::clock::timeout(DRAIN, exporter.next()).await {
		match next? {
			Some(frame) => out.push(frame),
			None => break,
		}
	}
	Ok(super::super::fixture::slots(&out))
}

/// Each whole PES goes out exactly as written, whatever its header holds: PTS 0 or none, a
/// DTS apart from its PTS, every optional field, `data_alignment_indicator` clear, the
/// stream IDs without an optional header, and sizes on either side of a packet's payload.
#[tokio::test(start_paused = true)]
async fn placed_pes_goes_out_byte_for_byte() {
	let mut extension = vec![0x80 | 0x10 | 0x01];
	extension.extend_from_slice(&[0x5a; 16]);
	extension.extend_from_slice(&[0x60, 0x20]);
	extension.extend_from_slice(&[0x80 | 3, 1, 2, 3]);
	let mut optional = clock_field(0b0010, 90_000).to_vec();
	optional.extend_from_slice(&[0x80, 0x01, 0x01]);
	optional.push(0x1f);
	optional.push(0xa5);
	optional.extend_from_slice(&[0x12, 0x34]);
	optional.extend_from_slice(&extension);
	let mut both = clock_field(0b0011, 180_000).to_vec();
	both.extend_from_slice(&clock_field(0b0001, 171_000));

	let packets = vec![
		pes_with(0xbd, 0x84, 0x80, &clock_field(0b0010, 0), 0, b"pts zero"),
		pes_with(0xbd, 0x84, 0x00, &[], 0, b"no pts"),
		pes_with(0xbd, 0x84, 0xc0, &both, 0, b"pts and dts"),
		pes_with(0xbd, 0x84, 0x80 | 0x1f, &optional, 4, b"every optional field"),
		pes_with(0xbd, 0x80, 0x80, &clock_field(0b0010, 1), 0, b"unaligned"),
		pes_bare(0xbf, b"private_stream_2"),
		pes_bare(0xbe, &[0xff; 40]),
		pes_with(0xbd, 0x84, 0x00, &[], 0, &[0x33; 500]),
		// Exactly one packet's payload, and one byte short of it.
		pes_with(0xbd, 0x84, 0x00, &[], 0, &[0x44; 184 - 9]),
		pes_with(0xbd, 0x84, 0x00, &[], 0, &[0x55; 183 - 9]),
	];
	let pes = packets
		.iter()
		.enumerate()
		.map(|(k, pes)| (1_000 + 100 * k as u64, pes.clone()))
		.collect();
	let out = placed_out(&export_placed(Placed::new(pes)).await.unwrap());
	let bytes: Vec<&Vec<u8>> = out.iter().map(|pes| &pes.bytes).collect();
	assert_eq!(bytes, packets.iter().collect::<Vec<_>>());
}

/// A PES placed further ahead of its PTS than a receiver may hold it, by a little or by hours,
/// goes out as it was, and holds up none after it.
#[tokio::test(start_paused = true)]
async fn placed_pes_far_ahead_of_its_pts_goes_out() {
	let early = |pts: u64| pes_with(0xbd, 0x84, 0x80, &clock_field(0b0010, pts), 0, b"early");
	let pes = [
		(1_000, early(90 * 1_100)),
		(1_200, early(90 * 3_700)),
		(1_400, early(90 * 3_600_000)),
		(1_600, early(90 * 1_700)),
	];
	let out = placed_out(&export_placed(Placed::new(pes.to_vec())).await.unwrap());
	let bytes: Vec<_> = out.iter().map(|pes| &pes.bytes).collect();
	assert_eq!(bytes, pes.iter().map(|(_, pes)| pes).collect::<Vec<_>>());
}

/// An MPEG-2 picture may wait up to a minute, as a still does, so the clock runs on until the
/// last one decodes.
#[tokio::test(start_paused = true)]
async fn a_placed_still_picture_keeps_its_decode_time() {
	let mut still = Placed::new(vec![(
		1_000,
		pes_with(0xe0, 0x84, 0x80, &clock_field(0b0010, 90 * 3_000), 0, b"still"),
	)]);
	still.entry.pes_packet = Some(tscat::PesPacket::new(0x02));
	let slices = export_placed(still).await.unwrap();
	assert_eq!(placed_out(&slices).len(), 1);
	let end = slice_pcr(slices.last().unwrap());
	let decode = Duration::from_secs(3);
	assert!(
		end + 2 * PCR_INTERVAL.as_nanos() >= decode.as_nanos(),
		"the clock ends at {end} ns"
	);
}

/// The PCR, in nanoseconds, that opens a slice: in its first packet's adaptation field.
fn slice_pcr(frame: &Frame) -> u128 {
	let packet = &frame.payload[..188];
	assert!(
		packet[3] & 0x20 != 0 && packet[5] & 0x10 != 0,
		"the slice opens with its PCR"
	);
	let b = &packet[6..12];
	let base = u64::from(b[0]) << 25
		| u64::from(b[1]) << 17
		| u64::from(b[2]) << 9
		| u64::from(b[3]) << 1
		| u64::from(b[4] >> 7);
	let extension = u64::from(b[4] & 1) << 8 | u64::from(b[5]);
	u128::from(base * 300 + extension) * 1_000 / 27
}

/// A PES goes out at its placement, never earlier: at a multiplex rate, whose byte
/// positions keep time, its first byte lands at the first position past it, with the TS
/// header just ahead; unpadded, in the first slot that opens at or after it.
#[tokio::test(start_paused = true)]
async fn placed_pes_goes_out_at_its_placement() {
	const RATE: u64 = 2_000_000;
	let pes = pes_with(0xbd, 0x84, 0x00, &[], 0, b"placed");
	// Off the 25 ms grid, so neither slot edge lines up with it.
	let placements = [1_010, 1_533, 2_017];
	let written = || placements.iter().map(|&ms| (ms, pes.clone())).collect();

	let slices = export_placed(Placed {
		mux_rate: Some(RATE),
		..Placed::new(written())
	})
	.await
	.unwrap();
	let out = placed_out(&slices);
	assert_eq!(out.len(), placements.len());
	let packet = 188 * 8 * 1_000_000_000 / u128::from(RATE);
	for (pes, &ms) in out.iter().zip(&placements) {
		let first = slice_pcr(&slices[pes.slice]) + pes.offset as u128 * 8 * 1_000_000_000 / u128::from(RATE);
		let place = u128::from(ms) * 1_000_000;
		assert!(
			first >= place,
			"{ms} ms: first byte at {first} ns, ahead of its placement"
		);
		assert!(
			first < place + packet,
			"{ms} ms: first byte at {first} ns, a packet past its placement"
		);
	}

	let slices = export_placed(Placed::new(written())).await.unwrap();
	let out = placed_out(&slices);
	assert_eq!(out.len(), placements.len());
	for (pes, &ms) in out.iter().zip(&placements) {
		let opens = slice_pcr(&slices[pes.slice]);
		let place = u128::from(ms) * 1_000_000;
		assert!(opens >= place, "{ms} ms: the slot opening at {opens} ns is ahead of it");
		assert!(
			opens < place + PCR_INTERVAL.as_nanos(),
			"{ms} ms: the slot opening at {opens} ns is a slot late"
		);
	}
}

/// Tune-in drops a PES placed before the keyframe departs, and keeps one placed beside it,
/// after it departs but before its PTS, as well as one placed after it among the media,
/// each in the slot of its placement. Comparing placement with the keyframe's PTS would drop
/// the one beside it.
#[tokio::test(start_paused = true)]
async fn placed_pes_survives_tune_in_beside_the_keyframe() {
	// Level 3.1 without an HRD reaches a second ahead, so the keyframe at 2 s departs at 1 s.
	let video: Vec<u64> = (0..25).map(|k| 2_000 + 40 * k).collect();
	let before = pes_with(0xbd, 0x84, 0x00, &[], 0, b"before");
	let beside = pes_with(0xbd, 0x84, 0x00, &[], 0, b"beside");
	let after = pes_with(0xbd, 0x84, 0x00, &[], 0, b"after");
	let slices = export_placed(Placed {
		video,
		..Placed::new(vec![(500, before), (1_500, beside.clone()), (2_500, after.clone())])
	})
	.await
	.unwrap();
	let out = placed_out(&slices);
	let bytes: Vec<&Vec<u8>> = out.iter().map(|pes| &pes.bytes).collect();
	assert_eq!(
		bytes,
		vec![&beside, &after],
		"only the PES before the keyframe departs is dropped"
	);
	for (pes, ms) in out.iter().zip([1_500u128, 2_500]) {
		assert_eq!(
			slices[pes.slice].timestamp.as_micros().unwrap(),
			(ms * 1_000).div_ceil(PCR_INTERVAL.as_micros()) * PCR_INTERVAL.as_micros() + PCR_INTERVAL.as_micros(),
			"{ms} ms: rides the first slot opening after its placement"
		);
	}
	// The keyframe is the first video PES out.
	let keyframe = slices
		.iter()
		.position(|slice| {
			slice.payload.as_chunks::<188>().0.iter().any(|packet| {
				let start = 4 + if packet[3] & 0x20 != 0 {
					usize::from(packet[4]) + 1
				} else {
					0
				};
				packet[1] & 0x40 != 0 && packet[start..].starts_with(&[0, 0, 1, 0xe0])
			})
		})
		.expect("the keyframe went out");
	assert!(keyframe < out[0].slice, "the keyframe leads the PES beside it");
}

/// A frame that is not exactly one well-formed PES packet fails the export.
#[tokio::test(start_paused = true)]
async fn placed_pes_refuses_a_malformed_frame() {
	let mut short = pes_with(0xbd, 0x84, 0x00, &[], 0, b"payload");
	short.pop();
	let err = export_placed(Placed::new(vec![(1_000, short)])).await.unwrap_err();
	assert!(err.to_string().contains("malformed PES packet"), "{err}");
}

/// An entry naming both carriages, or carrying a track that is also a media rendition, has
/// two ways to write one PID, so the export refuses it.
#[tokio::test(start_paused = true)]
async fn placed_pes_refuses_an_ambiguous_entry() {
	let pes = || vec![(1_000, pes_with(0xbd, 0x84, 0x00, &[], 0, b"payload"))];
	let mut both = Placed::new(pes());
	both.entry.verbatim = Some(tscat::Verbatim::new(0x06, tscat::Framing::Section));
	let err = export_placed(both).await.unwrap_err();
	assert!(err.to_string().contains("names both"), "{err}");

	let err = export_placed(Placed {
		rendition: true,
		..Placed::new(pes())
	})
	.await
	.unwrap_err();
	assert!(err.to_string().contains("media rendition"), "{err}");
}

/// DVB AC-3 carried whole, as imports before it was decoded wrote it, keeps every sync frame of a
/// PES in it, unsplit.
#[tokio::test(start_paused = true)]
async fn placed_ac3_pes_keeps_its_sync_frames_together() {
	let payload: Vec<u8> = (0..3).flat_map(ac3_frame).collect();
	let pes = pes_with(0xbd, 0x84, 0x80, &clock_field(0b0010, 90 * 1_100), 0, &payload);
	let mut placed = Placed::new(vec![(1_000, pes.clone())]);
	placed.entry.descriptors = vec![tscat::Descriptor {
		tag: 0x6a,
		data: Bytes::from_static(&[0x00]),
	}];
	let out = placed_out(&export_placed(placed).await.unwrap());
	assert_eq!(out.len(), 1);
	assert_eq!(out[0].bytes, pes);
}

/// Section placement is an arrival, so cues beside the tune-in keyframe precede its PTS.
#[tokio::test(start_paused = true)]
async fn placed_section_survives_tune_in_beside_the_keyframe() {
	let mut input = Placed::new(vec![(500, CUE.to_vec()), (1_500, CUE.to_vec()), (2_500, CUE.to_vec())]);
	input.video = (0..25).map(|k| 2_000 + 40 * k).collect();
	input.entry.pes_packet = None;
	input.entry.verbatim = Some(tscat::Verbatim::new(0x86, tscat::Framing::Section));
	let slices = export_placed(input).await.unwrap();
	let starts: Vec<_> = slices
		.iter()
		.filter(|slice| {
			slice.payload.as_chunks::<188>().0.iter().any(|packet| {
				(u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])) == PLACED_PID && packet[1] & 0x40 != 0
			})
		})
		.map(slice_pcr)
		.collect();
	assert_eq!(
		starts,
		vec![1_500_000_000, 2_500_000_000],
		"only the cue before the keyframe departs is dropped"
	);
}

/// A cue's first section byte keeps its source position when remuxed onto a new constant rate.
#[tokio::test(start_paused = true)]
async fn placed_sections_keep_their_source_positions() {
	const RATE: u64 = 2_000_000;
	const PID: u16 = 0x21;
	let data = include_bytes!("../test_data/scte35/ffmpeg.ts");
	let mut clocks = Vec::new();
	let mut starts = Vec::new();
	for (k, packet) in data.as_chunks::<188>().0.iter().enumerate() {
		if let Some(pcr) = kodecs_mpegts::packet::pcr(packet) {
			clocks.push(((k * 188 + 10) as u64, pcr));
		}
		let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		if pid == PID && packet[1] & 0x40 != 0 {
			let payload = 4 + if packet[3] & 0x20 != 0 {
				1 + usize::from(packet[4])
			} else {
				0
			};
			starts.push((k * 188 + payload + 1 + usize::from(packet[payload])) as u64);
		}
	}
	let source: Vec<_> = starts
		.iter()
		.map(|&at| {
			let before = clocks.iter().rposition(|&(byte, _)| byte <= at).unwrap();
			let (a, b) = match clocks.get(before + 1) {
				Some(&after) => (clocks[before], after),
				None => (clocks[before - 1], clocks[before]),
			};
			(a.1 + (at - a.0) * (b.1 - a.1) / (b.0 - a.0)) / 27
		})
		.collect();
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
	let name = scte_track(&catalog.snapshot()).unwrap();
	let cues = read_cues(&consumer, &name).await;
	assert_eq!(
		cues.iter()
			.map(|(_, time)| time.as_micros().unwrap() as u64)
			.collect::<Vec<_>>(),
		source
	);
	let mut exporter = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap()
	.with_replay()
	.with_mux_rate(RATE)
	.unwrap();
	let mut output = Vec::new();
	let frames = drain_frames(&mut exporter).await;
	for slice in super::super::fixture::slots(&frames) {
		for (k, packet) in slice.payload.as_chunks::<188>().0.iter().enumerate() {
			let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
			if pid == PID && packet[1] & 0x40 != 0 {
				let payload = 4 + if packet[3] & 0x20 != 0 {
					1 + usize::from(packet[4])
				} else {
					0
				};
				let byte = k * 188 + payload + 1 + usize::from(packet[payload]);
				output.push(slice_pcr(&slice) + byte as u128 * 8 * 1_000_000_000 / u128::from(RATE));
			}
		}
	}
	assert_eq!(output.len(), source.len());
	let packet = 188 * 8 * 1_000_000_000 / u128::from(RATE);
	for (&first, &source) in output.iter().zip(&source) {
		let place = u128::from(source) * 1_000;
		assert!(
			first >= place && first < place + packet,
			"source first byte at {place} ns, export at {first} ns"
		);
	}
}
