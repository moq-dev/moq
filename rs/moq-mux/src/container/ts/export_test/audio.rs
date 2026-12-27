//! AAC, AC-3, MP2, and Opus frames through an export and back.

use super::*;

#[tokio::test(start_paused = true)]
async fn export_aac_roundtrip() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let name = broadcast.unique_name(".aac");
	let mut producer = aac_rendition(&mut broadcast, &mut catalog, &name);

	// The last frame is > 184 bytes to force PES splitting across TS packets.
	let frames: Vec<Bytes> = vec![
		Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]),
		Bytes::from_static(&[0x10, 0x11, 0x12, 0x13, 0x14]),
		Bytes::from(vec![0x20u8; 200]),
	];
	for (i, payload) in frames.iter().enumerate() {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(i as u64 * 20_000).unwrap(),
				decode: None,
				duration: None,
				payload: payload.clone(),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

	// The producers stay alive so the exporter can subscribe to the catalog and
	// the finished (retained) track; `drain` stops once all frames are emitted.
	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	// Pass 1: the program tables advertise exactly one ADTS AAC stream.
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut saw_pat = false;
	let mut saw_pmt = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pat(_)) => saw_pat = true,
			Some(TsPayload::Pmt(pmt)) => {
				saw_pmt = true;
				assert_eq!(pmt.es_info.len(), 1);
				assert_eq!(pmt.es_info[0].stream_type, StreamType::AdtsAac);
			}
			_ => {}
		}
	}
	assert!(saw_pat, "missing PAT");
	assert!(saw_pmt, "missing PMT");

	// Pass 2: reassemble PES packets and recover the original raw AAC frames.
	let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(ts.as_ref())));
	let mut recovered: Vec<(u64, Vec<u8>)> = Vec::new();
	while let Some(packet) = pes.read_pes_packet().unwrap() {
		let pts = packet.header.pts.expect("PES carried no PTS").as_u64();
		// Strip the 7-byte ADTS header we added on export.
		assert!(packet.data.len() >= 7, "PES payload shorter than an ADTS header");
		recovered.push((pts, packet.data[7..].to_vec()));
	}

	assert_eq!(recovered.len(), frames.len());
	for (i, payload) in frames.iter().enumerate() {
		let (pts, raw) = &recovered[i];
		assert_eq!(*pts, i as u64 * 20 * 90, "PTS should be ms * 90 (90 kHz)");
		assert_eq!(raw.as_slice(), payload.as_ref(), "raw AAC payload mismatch");
	}
}

/// AAC frames that run on from each other share a PES, as many as B holds with its header
/// (ISO 13818-1 2.4.2.3), each frame whole and in order, though none lasts whole microseconds.
#[tokio::test(start_paused = true)]
async fn export_packs_aac_frames_up_to_their_buffer() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let name = broadcast.unique_name(".aac");
	let mut producer = aac_rendition(&mut broadcast, &mut catalog, &name);
	// 1,024 samples at 48 kHz: 21.33 ms each, 307 bytes with ADTS, 11 to B's 3,584.
	let frames: Vec<Bytes> = (0..48u8).map(|k| Bytes::from(vec![k; 300])).collect();
	for (i, payload) in frames.iter().enumerate() {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(i as u64 * 1_024 * 1_000_000 / 48_000).unwrap(),
				decode: None,
				duration: None,
				payload: payload.clone(),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();
	let ts = drain(consumer).await;

	let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(ts.as_ref())));
	let (mut count, mut recovered) = (0, Vec::new());
	while let Some(packet) = pes.read_pes_packet().unwrap() {
		count += 1;
		assert!(
			14 + packet.data.len() <= 3_584,
			"a {}-byte PES overflows B",
			packet.data.len()
		);
		let mut pts = packet.header.pts.expect("PES carried no PTS").as_u64();
		let mut data = &packet.data[..];
		while !data.is_empty() {
			let len = usize::from(data[3] & 3) << 11 | usize::from(data[4]) << 3 | usize::from(data[5] >> 5);
			recovered.push((pts, data[7..len].to_vec()));
			data = &data[len..];
			pts += 1_920;
		}
	}
	assert!(
		count <= frames.len().div_ceil(11) + 1,
		"{count} PES for {} frames",
		frames.len()
	);
	assert_eq!(recovered.len(), frames.len());
	for (i, (pts, raw)) in recovered.iter().enumerate() {
		assert!(pts.abs_diff(i as u64 * 1_920) <= 1, "frame {i} at {pts}");
		assert_eq!(raw.as_slice(), frames[i].as_ref(), "frame {i}");
	}
}

#[tokio::test(start_paused = true)]
async fn zero_delay_96khz_aac_single_frame_groups_keep_every_frame() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let name = broadcast.unique_name(".aac");
	let track = broadcast
		.create_track(
			name.as_str(),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let mut cfg = AudioConfig::new(AAC { profile: 2 }, 96_000, 2);
	cfg.description = Some(Bytes::from_static(&[0x10, 0x10]));
	cfg.container = Container::Legacy;
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.insert(name.to_string(), cfg);
		snapshot.ext.mpegts.mux_rate = Some(4_000_000);
	}
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let source = crate::source::announced(&consumer).await;
	let stream = source
		.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut exporter = Export::new(source, stream, Duration::ZERO);
	assert!(poll_frames(&mut exporter).is_empty());
	let start = kio::clock::now();
	let mut out = Vec::new();
	for i in 0..200u64 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(i * 1024 * 1_000_000 / 96_000))).await;
		producer
			.write(Frame {
				timestamp: Timestamp::from_scale(i * 1024, 96_000).unwrap(),
				decode: None,
				duration: None,
				payload: Bytes::from(vec![0x21; 540]),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
		out.extend(poll_frames(&mut exporter));
	}
	let _finished = producer.finish().unwrap();
	out.extend(drain_frames(&mut exporter).await);
	let ts: Vec<u8> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let stats = exporter.stats();
	assert!(
		!ts.is_empty(),
		"stats={stats:?}, buffered={}, dropped={}",
		exporter.buffered(),
		exporter.dropped()
	);
	assert_eq!(stats.release.dropped, 0, "{stats:?}");
	assert_eq!(access_units(&out), 200, "{stats:?}");
	assert_eq!(assert_on_time(&out), 200, "{stats:?}");
}

/// DVB AC-3 (private data named by its AC-3 descriptor) imports as a decoded `.ac3` rendition
/// whose entry keeps the descriptor, so the export re-announces it as DVB private data rather than
/// under ATSC's 0x81, and a re-import reads back every sync frame.
#[tokio::test(start_paused = true)]
async fn dvb_ac3_roundtrips_as_private_data() {
	const PMT_PID: u16 = 0x20;
	const AUDIO_PID: u16 = 0x101;
	let mut mux = super::super::fixture::Mux::default();
	mux.pat(&[(1, PMT_PID)])
		.pmt_with(PMT_PID, 1, AUDIO_PID, &[(0x06, AUDIO_PID, &[0x6a, 0x01, 0x00])], 0);
	// Three 32 ms frames (1536 samples at 48 kHz) to a PES, each PES behind a PCR.
	for i in 0..8u64 {
		let pts = 90_000 + i * 3 * 2_880;
		mux.packet(AUDIO_PID, super::super::fixture::Flags::pcr((pts - 9_000) * 300));
		let payload: Vec<u8> = (0..3).flat_map(|k| ac3_frame((i * 3 + k) as u8)).collect();
		mux.whole(
			AUDIO_PID,
			&pes_with(0xbd, 0x84, 0x80, &clock_field(0b0010, pts), 0, &payload),
		);
	}

	let import = |data: &[u8]| {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(data, None).unwrap();
		import.finish_in_place().unwrap();
		(consumer, catalog, import)
	};
	let frames = async |consumer: &moq_net::broadcast::Consumer, catalog: &crate::catalog::Producer<tscat::Ext>| {
		let snapshot = catalog.snapshot();
		let (name, config) = snapshot.audio.renditions.iter().next().expect("an AC-3 rendition");
		assert_eq!(config.codec.to_string(), "ac-3");
		read_frames(consumer, name, Kind::Audio).await
	};

	let (consumer, catalog, _import) = import(&mux.bytes());
	let ingested = frames(&consumer, &catalog).await;
	assert_eq!(ingested.len(), 24, "every sync frame");
	assert!(
		ingested
			.iter()
			.enumerate()
			.all(|(k, frame)| *frame == ac3_frame(k as u8))
	);

	let ts = drain_with(
		open_ts(
			crate::source::announced(&consumer).await,
			crate::catalog::CatalogFormat::Hang,
			RECORDING_MAX_AGE,
		)
		.await
		.unwrap(),
	)
	.await;
	assert_packet_aligned(&ts);
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let pmt = loop {
		let packet = reader.read_ts_packet().unwrap().expect("a PMT");
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			break pmt;
		}
	};
	assert_eq!(pmt.es_info.len(), 1);
	assert_eq!(pmt.es_info[0].stream_type, StreamType::Mpeg2PacketizedData);
	assert!(pmt.es_info[0].descriptors.iter().any(|d| d.tag == 0x6a));

	let (consumer, catalog, _import) = import(&ts);
	assert_eq!(frames(&consumer, &catalog).await, ingested, "every sync frame survives");
}

/// Both real Kyrion MP2 programs must survive TS -> MoQ -> TS byte-for-byte, and
/// the PMT must re-announce them as MPEG-1 audio (0x03): the capture is 48 kHz,
/// so the half-rate type (0x04) would be unfaithful. This capture is a dirty start
/// (begins mid-GOP), so the export's keyframe alignment drops the MP2 ahead of the
/// first video keyframe; what remains is a byte-exact suffix of each program.
#[tokio::test(start_paused = true)]
async fn mp2_kyrion_roundtrip_byte_exact() {
	let data = include_bytes!("../test_data/scte35/kyrion_dirtystart.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let names: Vec<String> = catalog.snapshot().audio.renditions.keys().cloned().collect();
	assert_eq!(names.len(), 2, "both Kyrion MP2 programs");
	let mut ingested = Vec::new();
	for name in &names {
		let frames = read_frames(&consumer, name, Kind::Audio).await;
		assert!(!frames.is_empty(), "{name}: no MP2 frames");
		assert!(
			frames.iter().all(|f| f[0] == 0xFF && f[1] & 0xE0 == 0xE0),
			"{name}: whole-frame carriage starts at the Layer II sync word"
		);
		ingested.push(frames);
	}

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			let mp2 = pmt
				.es_info
				.iter()
				.filter(|e| e.stream_type == StreamType::Mpeg1Audio)
				.count();
			assert_eq!(mp2, 2, "PMT must re-announce both MP2 streams as 0x03");
			break;
		}
	}

	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(&mut broadcast2, crate::catalog::Config::default()).unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let names2: Vec<String> = catalog2.snapshot().audio.renditions.keys().cloned().collect();
	assert_eq!(names2.len(), 2, "round-trip lost an MP2 track");
	let mut roundtripped = Vec::new();
	for name in &names2 {
		roundtripped.push(read_frames(&consumer2, name, Kind::Audio).await);
	}

	// Keyframe alignment drops the MP2 ahead of the first video keyframe (the dirty-start
	// lead), so each program's surviving frames are a byte-exact suffix of what was
	// ingested. Track discovery order is not stable across imports, so match by content.
	for rt in &roundtripped {
		assert!(!rt.is_empty(), "a program lost all of its MP2 frames");
		assert!(
			ingested.iter().any(|ing| ing.ends_with(rt)),
			"round-tripped MP2 must be a byte-exact suffix of an ingested program"
		);
	}
}

/// The ffmpeg AC-3 fixture must survive TS -> MoQ -> TS byte-for-byte in an
/// audio-only program: the PCR falls to the audio track and the PMT re-announces
/// ATSC 0x81 with the 'AC-3' registration descriptor.
#[tokio::test(start_paused = true)]
async fn ac3_roundtrip_byte_exact() {
	let data = include_bytes!("../test_data/ac3.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let name = catalog
		.snapshot()
		.audio
		.renditions
		.keys()
		.next()
		.expect("an AC-3 track")
		.clone();
	let ingested = read_frames(&consumer, &name, Kind::Audio).await;
	assert!(!ingested.is_empty(), "no AC-3 frames");
	assert!(
		ingested.iter().all(|f| f[0] == 0x0B && f[1] == 0x77),
		"whole-frame carriage starts at the AC-3 sync word"
	);

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut checked_pmt = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			assert_eq!(pmt.es_info.len(), 1);
			assert_eq!(pmt.es_info[0].stream_type, StreamType::DolbyDigitalUpToSixChannelAudio);
			assert!(
				pmt.es_info[0]
					.descriptors
					.iter()
					.any(|d| d.tag == 0x05 && d.data.as_slice() == b"AC-3"),
				"PMT missing the ES-level 'AC-3' registration descriptor"
			);
			checked_pmt = true;
			break;
		}
	}
	assert!(checked_pmt, "missing PMT");

	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(&mut broadcast2, crate::catalog::Config::default()).unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let name2 = catalog2
		.snapshot()
		.audio
		.renditions
		.keys()
		.next()
		.expect("round-trip lost the AC-3 track")
		.clone();
	let roundtripped = read_frames(&consumer2, &name2, Kind::Audio).await;
	assert_eq!(roundtripped, ingested, "AC-3 frames must survive byte-for-byte");
}

/// The first ADTS frame of the first AAC PES: its header and raw data block.
fn first_adts_frame(ts: &[u8]) -> (super::super::adts::Header, Vec<u8>) {
	let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(ts)));
	let packet = pes.read_pes_packet().unwrap().expect("an AAC PES");
	let header = super::super::adts::Header::parse(&packet.data).unwrap();
	(header, packet.data[header.header_len..header.frame_len].to_vec())
}

/// ffmpeg's quad AAC fixture has no channelConfiguration, so its layout rides in a program
/// config element. Import moves it into the description and export puts it back: channel_config
/// 0 in ADTS and the element leading the first raw data block, exactly as ffmpeg wrote it.
#[tokio::test(start_paused = true)]
async fn aac_program_config_roundtrip() {
	let data = include_bytes!("../test_data/aac_quad.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = catalog.snapshot();
	let (name, audio) = snapshot.audio.renditions.iter().next().expect("an AAC track");
	assert_eq!(audio.channel_count, 4);
	let ingested = read_frames(&consumer, name, Kind::Audio).await;
	assert!(!ingested.is_empty(), "no AAC frames");

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let (header, block) = first_adts_frame(&ts);
	assert_eq!(header.channel_config, 0, "the layout is not a channelConfiguration");
	assert_eq!(
		block,
		first_adts_frame(data).1,
		"the first raw data block, element and all"
	);

	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(&mut broadcast2, crate::catalog::Config::default()).unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let snapshot2 = catalog2.snapshot();
	let (name2, audio2) = snapshot2
		.audio
		.renditions
		.iter()
		.next()
		.expect("round-trip lost the AAC track");
	assert_eq!(audio2.channel_count, 4);
	assert_eq!(audio2.description, audio.description);
	let roundtripped = read_frames(&consumer2, name2, Kind::Audio).await;
	assert_eq!(roundtripped, ingested, "the element leaves the frames on import");
}

/// For each AAC PES, whether it follows a PAT and whether a program config element leads its
/// first raw data block.
fn aac_program_configs(ts: &[u8]) -> Vec<(bool, bool)> {
	let mut reader = TsPacketReader::new(Cursor::new(ts));
	let mut out = Vec::new();
	let mut after_pat = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		match packet.payload {
			Some(TsPayload::Pat(_)) => after_pat = true,
			Some(TsPayload::PesStart(pes)) => {
				let header = super::super::adts::Header::parse(&pes.data).unwrap();
				assert_eq!(header.channel_config, 0);
				// ID_PCE in the first three bits of the raw data block.
				out.push((std::mem::take(&mut after_pat), pes.data[header.header_len] >> 5 == 5));
			}
			_ => {}
		}
	}
	out
}

/// A receiver tunes in at a PAT/PMT, so the program config element follows each one rather
/// than riding the first frame only, including after a marker restarts the program clock. The
/// output cut at a later PAT imports as the same quad track.
#[tokio::test(start_paused = true)]
async fn aac_program_config_follows_each_table() {
	let mut quad = vec![0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C];
	quad.extend_from_slice(b"Lavc63.1.101");
	let payload = Bytes::from_static(&[0x20; 10]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let track = broadcast
		.create_track("a.aac", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 4);
	cfg.container = Container::Legacy;
	cfg.description = Some(Bytes::from(quad.clone()));
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert("a.aac".to_string(), cfg);
	let mut producer = Producer::new(track, HangWire::legacy(Kind::Audio));
	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();

	let write = |producer: &mut Producer<HangWire>, ms: std::ops::Range<u64>| {
		for ms in ms.step_by(100) {
			producer
				.write(Frame {
					timestamp: Timestamp::from_millis(ms).unwrap(),
					decode: None,
					duration: None,
					payload: payload.clone(),
					keyframe: true,
				})
				.unwrap();
			producer.cut(None).unwrap();
		}
	};
	write(&mut producer, 0..2_000);
	producer.discontinuity().unwrap();
	write(&mut producer, 2_000..3_000);
	let _finished = producer.finish().unwrap();
	let frames = drain_frames(&mut export).await;
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
	assert_packet_aligned(&ts);

	let units = aac_program_configs(&ts);
	assert_eq!(units.len(), 30);
	for (i, (after_pat, pce)) in units.iter().enumerate() {
		assert!(!pce || *after_pat, "unit {i}: the element rides only with the tables");
	}
	// The tables the media leads, on its cadence and at the marker; the copies the grid
	// repeats between them lead no media.
	assert_eq!(
		units.iter().filter(|(_, pce)| *pce).count(),
		6,
		"the element follows each table the media leads"
	);
	assert!(units[20].1, "the restarted clock re-sends the element");

	// Join at the second PAT.
	let pats: Vec<usize> = ts
		.chunks(188)
		.enumerate()
		.filter(|(_, p)| p[1] & 0x1f == 0 && p[2] == 0)
		.map(|(i, _)| i * 188)
		.collect();
	assert!(pats.len() > 2, "PAT on its cadence");
	let mut joined = moq_net::broadcast::Info::new().produce();
	let joined_consumer = joined.consume();
	let joined_catalog = crate::catalog::Producer::new(&mut joined, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(joined, joined_catalog.reserve());
	import.decode_at(&BytesMut::from(&ts[pats[1]..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = joined_catalog.snapshot();
	let (name, audio) = snapshot
		.audio
		.renditions
		.iter()
		.next()
		.expect("the late join lost the AAC track");
	assert_eq!(audio.channel_count, 4);
	assert_eq!(audio.description.as_deref(), Some(quad.as_slice()));
	let imported = read_frames(&joined_consumer, name, Kind::Audio).await;
	assert!(!imported.is_empty());
	assert!(
		imported.iter().all(|frame| frame[..] == payload[..]),
		"the repeated element leaves every frame"
	);
}

/// AAC frames that run on share a PES, but every PID's frame repeating the program config
/// element after the tables starts one, whichever PID's frame the tables rode on.
#[tokio::test(start_paused = true)]
async fn aac_program_config_leads_a_packed_pes() {
	let mut quad = vec![0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C];
	quad.extend_from_slice(b"Lavc63.1.101");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	// Offset, so the tables ride one PID's frame while the other's PES is open.
	let mut producers = Vec::new();
	for (name, bytes, offset) in [("a.aac", 10, 0), ("b.aac", 40, 7_000)] {
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 4);
		cfg.container = Container::Legacy;
		cfg.description = Some(Bytes::from(quad.clone()));
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(name.to_string(), cfg);
		producers.push((Producer::new(track, HangWire::legacy(Kind::Audio)), bytes, offset));
	}
	// 1,024 samples at 48 kHz: 21.33 ms each, so the 500 ms table cadence lands mid-PES.
	for (producer, bytes, offset) in &mut producers {
		for i in 0..96u64 {
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(*offset + i * 1_024 * 1_000_000 / 48_000).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from(vec![0x20; *bytes]),
					keyframe: true,
				})
				.unwrap();
			producer.cut(None).unwrap();
		}
		producer.finish_in_place().unwrap();
	}
	let ts = drain(consumer).await;

	// Each PID's PESs, and each PES's frames: whether the element leads its raw data block.
	let mut pes: std::collections::HashMap<u16, Vec<Vec<u8>>> = Default::default();
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		let pid = packet.header.pid.as_u16();
		match packet.payload {
			Some(TsPayload::PesStart(start)) => pes.entry(pid).or_default().push(start.data.to_vec()),
			Some(TsPayload::PesContinuation(rest)) => {
				pes.get_mut(&pid).unwrap().last_mut().unwrap().extend_from_slice(&rest)
			}
			_ => {}
		}
	}
	assert_eq!(pes.len(), 2);
	for (pid, pes) in pes {
		let frames: Vec<Vec<bool>> = pes
			.iter()
			.map(|data| {
				let (mut data, mut frames) = (&data[..], Vec::new());
				while !data.is_empty() {
					let header = super::super::adts::Header::parse(data).unwrap();
					// ID_PCE in the first three bits of the raw data block.
					frames.push(data[header.header_len] >> 5 == 5);
					data = &data[header.frame_len..];
				}
				frames
			})
			.collect();
		assert_eq!(frames.iter().map(Vec::len).sum::<usize>(), 96, "PID {pid}");
		assert!(frames.len() < 96, "PID {pid}: the frames share PESs");
		assert!(
			frames.iter().filter(|frames| frames[0]).count() > 2,
			"PID {pid}: the element repeats after the tables"
		);
		assert!(
			frames.iter().all(|frames| !frames[1..].contains(&true)),
			"PID {pid}: a PES carries the element after older raw blocks: {frames:?}"
		);
	}
}

/// A stream added mid-stream revises the tables off their cadence, and a receiver tunes in
/// there too: each AAC PID's next PES after any PAT leads with its program config element, the
/// one already open when the revision came included.
#[tokio::test(start_paused = true)]
async fn aac_program_config_follows_a_revision() {
	let mut quad = vec![0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C];
	quad.extend_from_slice(b"Lavc63.1.101");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut add = |name: &str| {
		let track = broadcast
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 4);
		cfg.container = Container::Legacy;
		cfg.description = Some(Bytes::from(quad.clone()));
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(name.to_string(), cfg);
		Producer::new(track, HangWire::legacy(Kind::Audio))
	};
	// 1,024 samples at 48 kHz, so the frames run on and share PESs, a few to each so one starts
	// between the revision and the next repeat.
	let write = |producer: &mut Producer<HangWire>, offset: u64, frames: std::ops::Range<u64>| {
		for i in frames {
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(offset + i * 1_024 * 1_000_000 / 48_000).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from(vec![0x20; 400]),
					keyframe: true,
				})
				.unwrap();
			producer.cut(None).unwrap();
		}
	};
	let mut a = add("a.aac");
	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	write(&mut a, 0, 0..58);
	let mut frames = poll_frames(&mut export);
	// The second stream joins 1.25 s in, halfway between table repeats.
	let mut b = add("b.aac");
	frames.extend(poll_frames(&mut export));
	write(&mut a, 0, 58..96);
	write(&mut b, 1_250_000, 0..40);
	let _finished = a.finish().unwrap();
	let _finished = b.finish().unwrap();
	catalog.finish().unwrap();
	frames.extend(drain_frames(&mut export).await);
	let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();

	// Whether each PES start, per PID, is the first on its PID since a version of the tables went
	// out, and leads with the element. The copies the grid repeats in between lead no media.
	let mut tuned: std::collections::HashSet<u16> = Default::default();
	let mut version = None;
	let mut starts: Vec<(u16, bool, bool)> = Vec::new();
	let mut reader = TsPacketReader::new(Cursor::new(&ts[..]));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		let pid = packet.header.pid.as_u16();
		match packet.payload {
			Some(TsPayload::Pmt(pmt))
				if version.replace(pmt.version_number.as_u8()) != Some(pmt.version_number.as_u8()) =>
			{
				tuned.clear()
			}
			Some(TsPayload::PesStart(pes)) => {
				let header = super::super::adts::Header::parse(&pes.data).unwrap();
				// ID_PCE in the first three bits of the raw data block.
				starts.push((pid, tuned.insert(pid), pes.data[header.header_len] >> 5 == 5));
			}
			_ => {}
		}
	}
	assert_eq!(
		starts
			.iter()
			.map(|(pid, ..)| pid)
			.collect::<std::collections::HashSet<_>>()
			.len(),
		2
	);
	for (i, (pid, first, pce)) in starts.iter().enumerate() {
		assert!(
			!first || *pce,
			"PES {i} on PID {pid}: the first since the tables changed lacks the element"
		);
	}
}

/// GStreamer 1.28 `fdkaacenc` output, 48 kHz stereo, remuxed to FLV by ffmpeg 9.0.1. Its
/// AudioSpecificConfig signals SBR (and PS for v2) explicitly: object type 5 or 29 over an LC core
/// at 24 kHz, stereo for v1 and mono for v2. ADTS has two bits for the object type, so export
/// labels the LC core at its own rate and layout and leaves SBR and PS to implicit signaling, the
/// header ffmpeg's ADTS muxer writes too. ffprobe reads the result back as HE-AAC or HE-AACv2 at
/// 48 kHz stereo, like the source.
#[tokio::test(start_paused = true)]
async fn aac_explicit_sbr_exports_its_lc_core() {
	let fixtures: [(&[u8], u8); 2] = [
		(include_bytes!("../test_data/he_aac.flv"), 2),
		(include_bytes!("../test_data/he_aac_v2.flv"), 1),
	];
	for (data, channel_config) in fixtures {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		let mut import = crate::container::flv::Import::new(broadcast, catalog.reserve());
		import.decode(data).unwrap();
		let _finished = import.finish().unwrap();

		let snapshot = catalog.snapshot();
		let (name, _) = snapshot.audio.renditions.iter().next().expect("an AAC track");
		let ingested = read_frames(&consumer, name, Kind::Audio).await;
		assert!(!ingested.is_empty(), "no AAC frames");

		let ts = drain(consumer).await;
		assert_packet_aligned(&ts);

		let (header, block) = first_adts_frame(&ts);
		assert_eq!(header.object_type, 2, "the LC core, not a masked SBR or PS");
		assert_eq!(header.sample_rate, 24_000, "the core rate, not the output rate");
		assert_eq!(header.channel_config, channel_config);
		assert_eq!(block, ingested[0], "the raw data block is untouched");
	}
}

/// The ffmpeg E-AC-3 fixture must survive TS -> MoQ -> TS byte-for-byte in an
/// audio-only program; the PMT re-announces ATSC 0x87 with the 'EAC3'
/// registration descriptor.
#[tokio::test(start_paused = true)]
async fn eac3_roundtrip_byte_exact() {
	let data = include_bytes!("../test_data/eac3.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let name = catalog
		.snapshot()
		.audio
		.renditions
		.keys()
		.next()
		.expect("an E-AC-3 track")
		.clone();
	let ingested = read_frames(&consumer, &name, Kind::Audio).await;
	assert!(!ingested.is_empty(), "no E-AC-3 frames");
	assert!(
		ingested.iter().all(|f| f[0] == 0x0B && f[1] == 0x77),
		"whole-frame carriage starts at the E-AC-3 sync word"
	);

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut checked_pmt = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			assert_eq!(pmt.es_info.len(), 1);
			assert_eq!(
				pmt.es_info[0].stream_type,
				StreamType::DolbyDigitalPlusUpTo16ChannelAudioForAtsc
			);
			assert!(
				pmt.es_info[0]
					.descriptors
					.iter()
					.any(|d| d.tag == 0x05 && d.data.as_slice() == b"EAC3"),
				"PMT missing the ES-level 'EAC3' registration descriptor"
			);
			checked_pmt = true;
			break;
		}
	}
	assert!(checked_pmt, "missing PMT");

	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(&mut broadcast2, crate::catalog::Config::default()).unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let name2 = catalog2
		.snapshot()
		.audio
		.renditions
		.keys()
		.next()
		.expect("round-trip lost the E-AC-3 track")
		.clone();
	let roundtripped = read_frames(&consumer2, &name2, Kind::Audio).await;
	assert_eq!(roundtripped, ingested, "E-AC-3 frames must survive byte-for-byte");
}

/// Read every audio rendition's retained frames, keyed by codec string.
async fn read_audio_by_codec(
	consumer: &moq_net::broadcast::Consumer,
	catalog: &crate::catalog::Producer,
) -> std::collections::BTreeMap<String, Vec<Vec<u8>>> {
	let mut out = std::collections::BTreeMap::new();
	for (name, config) in &catalog.snapshot().audio.renditions {
		out.insert(config.codec.to_string(), read_frames(consumer, name, Kind::Audio).await);
	}
	out
}

/// The ATSC-compliance Kyrion capture (MPEG-2 video + AC-3 + MP2) must round-trip
/// both real audio streams byte-for-byte. The video is clock-only, so the
/// re-exported program is audio-only with the PCR on an audio PID, and the PMT
/// re-announces 0x81 (with the 'AC-3' registration descriptor, which the Kyrion
/// itself also emits) and 0x03.
#[tokio::test(start_paused = true)]
async fn kyrion_ac3_mp2_roundtrip_byte_exact() {
	let data = include_bytes!("../test_data/kyrion_mpeg2av_ac3.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let ingested = read_audio_by_codec(&consumer, &catalog).await;
	assert_eq!(
		ingested.keys().cloned().collect::<Vec<_>>(),
		["ac-3", "mp2"],
		"both real audio codecs cataloged"
	);
	assert!(
		ingested["ac-3"].iter().all(|f| f[0] == 0x0B && f[1] == 0x77),
		"AC-3 whole-frame carriage"
	);
	assert!(
		ingested["mp2"].iter().all(|f| f[0] == 0xFF && f[1] & 0xE0 == 0xE0),
		"MP2 whole-frame carriage"
	);

	let ts = drain(consumer).await;
	assert_packet_aligned(&ts);

	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			assert_eq!(pmt.es_info.len(), 2, "audio-only program: AC-3 + MP2");
			let ac3 = pmt
				.es_info
				.iter()
				.find(|e| e.stream_type == StreamType::DolbyDigitalUpToSixChannelAudio)
				.expect("AC-3 ES re-announced as 0x81");
			assert!(
				ac3.descriptors
					.iter()
					.any(|d| d.tag == 0x05 && d.data.as_slice() == b"AC-3"),
				"AC-3 registration descriptor"
			);
			assert!(
				pmt.es_info.iter().any(|e| e.stream_type == StreamType::Mpeg1Audio),
				"MP2 re-announced as 0x03 (48 kHz is an MPEG-1 rate)"
			);
			break;
		}
	}

	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(&mut broadcast2, crate::catalog::Config::default()).unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let roundtripped = read_audio_by_codec(&consumer2, &catalog2).await;
	assert_eq!(roundtripped, ingested, "both audio streams survive byte-for-byte");
}

/// A raw Opus packet: a one-byte TOC (config 1 = SILK NB 20 ms, stereo, code 0) plus
/// `len` filler bytes, so it parses as one 20 ms frame.
fn opus_packet(fill: u8, len: usize) -> Bytes {
	let mut p = vec![(1 << 3) | (1 << 2)]; // TOC: config=1, s=1 (stereo), c=0
	p.extend(std::iter::repeat_n(fill, len));
	Bytes::from(p)
}

/// Round-trip an Opus broadcast through TS and back: export, re-import, and confirm the
/// catalog surfaces one 48 kHz Opus track whose frames recover the original packets.
#[tokio::test(start_paused = true)]
async fn opus_export_import_roundtrip() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".opus"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut cfg = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		cfg.container = Container::Legacy;
		catalog.modify(None).unwrap().audio.renditions.insert(name.clone(), cfg);
	}
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));

	// The last packet is > 184 bytes to force PES splitting across TS packets.
	let packets: Vec<Bytes> = (0..4).map(|i| opus_packet(0x40 + i as u8, 24 + 60 * i)).collect();
	for (i, payload) in packets.iter().enumerate() {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(i as u64 * 20_000).unwrap(),
				decode: None,
				duration: None,
				payload: payload.clone(),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

	let ts = drain(consumer).await;

	// Opus rides private_stream_1, a PES per packet on the 90 kHz clock.
	let mut pes = PesPacketReader::new(TsPacketReader::new(Cursor::new(ts.as_ref())));
	let mut pts = Vec::new();
	while let Some(packet) = pes.read_pes_packet().unwrap() {
		assert_eq!(packet.header.stream_id.as_u8(), mpeg2ts::es::StreamId::PRIVATE_STREAM_1);
		pts.push(packet.header.pts.expect("PES carried no PTS").as_u64());
	}
	assert_eq!(pts, (0..4).map(|i| i * 20 * 90).collect::<Vec<u64>>());

	// Re-import the TS we just produced.
	let mut imported = moq_net::broadcast::Info::new().produce();
	let imported_consumer = imported.consume();
	let import_catalog = crate::catalog::Producer::new(&mut imported, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(imported, import_catalog.reserve());
	import.decode_at(&ts, None).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = import_catalog.snapshot();
	assert_eq!(snapshot.audio.renditions.len(), 1, "expected one Opus track");
	let (opus_name, audio) = snapshot.audio.renditions.iter().next().unwrap();
	assert_eq!(audio.codec.to_string(), "opus");
	assert_eq!(audio.sample_rate, 48_000);
	assert_eq!(audio.channel_count, 2);

	// The imported packets must match what we published.
	let recovered = read_frames(&imported_consumer, opus_name, Kind::Audio).await;
	assert_eq!(recovered.len(), packets.len(), "frame count");
	for (orig, got) in packets.iter().zip(&recovered) {
		assert_eq!(got.as_slice(), orig.as_ref(), "Opus packet survived the round-trip");
	}
}

/// An OpusHead for `channels` channels. `pre_skip` is libopus's usual 6.5 ms, so the
/// bytes are a real head rather than a channel count with the magic glued on.
fn opus_head(channels: u32, mapping: Option<crate::codec::opus::Mapping>) -> Bytes {
	let mut config = crate::codec::opus::Config::new(48_000, channels);
	config.pre_skip = 312;
	config.mapping = mapping;
	config.encode().expect("a real OpusHead")
}

fn opus_mapping(family: u8, streams: u8, coupled: u8, table: &[u8]) -> crate::codec::opus::Mapping {
	crate::codec::opus::Mapping::new(crate::codec::opus::mapping::Config {
		family,
		streams,
		coupled,
		table,
	})
	.expect("mapping")
}

/// Publish one Opus frame and export it. `Err` is the exporter's refusal.
async fn export_opus_track(channel_count: u32, description: Option<Bytes>) -> Result<BytesMut, String> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".opus"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let mut cfg = AudioConfig::new(AudioCodec::Opus, 48_000, channel_count);
	cfg.container = Container::Legacy;
	cfg.description = description;
	catalog
		.modify(None)
		.unwrap()
		.audio
		.renditions
		.insert(track.name().to_string(), cfg);

	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	producer
		.write(Frame {
			timestamp: Timestamp::ZERO,
			decode: None,
			duration: None,
			payload: opus_packet(0x01, 8),
			keyframe: true,
		})
		.unwrap();
	let _finished = producer.finish().unwrap();

	let mut exporter = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let mut out = BytesMut::new();
	loop {
		match kio::clock::timeout(DRAIN, exporter.next()).await {
			Ok(Ok(Some(frame))) => out.extend_from_slice(&frame.payload),
			Ok(Ok(None)) => return Ok(out),
			Ok(Err(err)) => return Err(err.to_string()),
			Err(_) => return Ok(out),
		}
	}
}

/// The plain `channel_config_code` on the first PMT.
fn opus_config_code(ts: &[u8]) -> u8 {
	let mut reader = TsPacketReader::new(Cursor::new(ts));
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			let ext = pmt.es_info[0]
				.descriptors
				.iter()
				.find(|d| d.tag == 0x7f)
				.expect("extension descriptor");
			assert_eq!(ext.data[0], 0x80, "extension_descriptor_tag");
			return ext.data[1];
		}
	}
	panic!("missing PMT");
}

/// Channel count ffprobe reads from the descriptor. ffmpeg's demuxer is what a plain
/// code has to agree with; a clamped or guessed code shows up here as the wrong count.
fn ffprobe_opus_channels(ts: &[u8]) -> u32 {
	let mut child = std::process::Command::new("ffprobe")
		.args([
			"-v",
			"error",
			"-select_streams",
			"a:0",
			"-show_entries",
			"stream=codec_name,channels",
			"-of",
			"csv=p=0",
			"-i",
			"pipe:0",
		])
		.stdin(std::process::Stdio::piped())
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.expect("ffprobe is in the dev shell");
	child.stdin.take().unwrap().write_all(ts).unwrap();
	let output = child.wait_with_output().unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(output.status.success(), "ffprobe failed: {stderr} stdout={stdout}");
	let line = stdout.lines().next().unwrap_or("").trim();
	let (codec, channels) = line.split_once(',').unwrap_or_else(|| panic!("ffprobe: {line}"));
	assert_eq!(codec, "opus", "ffprobe: {line} ({stderr})");
	channels
		.trim()
		.parse()
		.unwrap_or_else(|_| panic!("ffprobe channels in {line}"))
}

/// A head the extension descriptor can name keeps the plain channel code, and
/// ffprobe reads that count. A family 255 or ambisonic head, a family 1 table that
/// is not Vorbis, a head that contradicts the catalog, or more than stereo with no
/// head is refused rather than labeled with a clamped count.
#[tokio::test(start_paused = true)]
async fn opus_export_refuses_a_head_it_cannot_label() {
	for channels in 1..=2 {
		let ts = export_opus_track(channels, Some(opus_head(channels, None)))
			.await
			.expect("family 0");
		assert_eq!(opus_config_code(&ts), channels as u8);
		assert_eq!(ffprobe_opus_channels(&ts), channels);
		let ts = export_opus_track(channels, None).await.expect("no head");
		assert_eq!(opus_config_code(&ts), channels as u8);
		assert_eq!(ffprobe_opus_channels(&ts), channels);
	}
	for channels in 1..=8u32 {
		let mapping = crate::codec::opus::Mapping::vorbis(channels as u8).unwrap();
		let ts = export_opus_track(channels, Some(opus_head(channels, Some(mapping))))
			.await
			.unwrap_or_else(|err| panic!("{channels} channel Vorbis head: {err}"));
		assert_eq!(opus_config_code(&ts), channels as u8, "{channels} channels");
		assert_eq!(ffprobe_opus_channels(&ts), channels, "{channels} channels");
	}

	// 5.1 with the center and LFE swapped, still four streams and two coupled.
	let swapped = opus_mapping(1, 4, 2, &[0, 4, 1, 2, 5, 3]);
	// The uncoupled identity table ffmpeg writes as `0x80 | channels`, which its demuxer does not read.
	let identity = opus_mapping(1, 6, 0, &[0, 1, 2, 3, 4, 5]);
	let ambisonic = opus_mapping(2, 4, 0, &[0, 1, 2, 3]);
	let family_255 = opus_mapping(255, 2, 0, &[0, 1]);
	let wide = opus_mapping(255, 9, 0, &[0, 1, 2, 3, 4, 5, 6, 7, 8]);

	// A zero channel count never reaches the exporter: the catalog refuses it.
	let refused: [(u32, Option<Bytes>, &str); 8] = [
		(6, None, "no OpusHead"),
		(9, None, "no OpusHead"),
		(6, Some(opus_head(6, Some(swapped))), "not the Vorbis layout"),
		(6, Some(opus_head(6, Some(identity))), "not the Vorbis layout"),
		(4, Some(opus_head(4, Some(ambisonic))), "not the Vorbis layout"),
		(2, Some(opus_head(2, Some(family_255))), "not the Vorbis layout"),
		(9, Some(opus_head(9, Some(wide))), "not the Vorbis layout"),
		(6, Some(opus_head(2, None)), "catalog declares"),
	];
	for (channels, description, needle) in refused {
		let err = export_opus_track(channels, description)
			.await
			.expect_err("a guessed channel_config_code");
		assert!(err.contains(needle), "expected {needle} in {err}");
	}

	let err = export_opus_track(2, Some(Bytes::from_static(b"not-an-opus-head")))
		.await
		.expect_err("a head that does not parse");
	assert!(err.contains("cannot read the OpusHead"), "{err}");
}

/// A zero-delay export joining a padded multiplex sizes the AAC floor from the frames it reads, as
/// the catalog declares no bitrate. A loud frame read in the same batch as the silence ahead of it
/// raises the rate from the next slot laid, so every slot carrying it already has room for it:
/// the raise rides no tables, which an older copy still queued could undo.
#[tokio::test(start_paused = true)]
async fn a_zero_delay_aac_floor_rises_before_a_loud_frame_read_beside_silence() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(160_000);
	let source = crate::source::announced(&consumer).await;
	let stream = source
		.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut export = Export::new(source, stream, Duration::ZERO);
	let start = kio::clock::now();
	let mut out = Vec::new();
	// A silent frame and a loud one arrive together, then loud frames on time.
	for frame in 1..60u64 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(frame * 21))).await;
		for at in if frame == 1 { 0..=1 } else { frame..=frame } {
			let len = if at == 0 { 6 } else { 800 };
			audio
				.write(Frame {
					decode: None,
					timestamp: Timestamp::from_millis(60_000 + at * 21).unwrap(),
					duration: None,
					payload: Bytes::from(vec![0x21; len]),
					keyframe: at + 1 == frame || at == frame && frame > 1,
				})
				.unwrap();
		}
		audio.cut(None).unwrap();
		out.extend(poll_frames(&mut export));
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	out.extend(drain_frames(&mut export).await);
	assert_eq!(access_units(&out), 60 - export.dropped() as usize);
	assert_eq!(export.dropped(), 0);
	assert_on_time(&out);

	// Each slot's packets, from one PCR to the next, and whether a loud frame's PES rides it.
	let bytes: Vec<_> = out.iter().flat_map(|frame| frame.payload.iter().copied()).collect();
	let pcrs: Vec<usize> = pcr_positions(&bytes).into_iter().map(|(index, _)| index).collect();
	let mut loud = false;
	let mut carrying = std::collections::HashSet::new();
	for (index, packet) in bytes.as_chunks::<188>().0.iter().enumerate() {
		let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		if pid == 0x1fff || packet[3] & 0x10 == 0 {
			continue;
		}
		let payload = match packet[3] & 0x20 {
			0 => &packet[4..],
			_ => &packet[5 + usize::from(packet[4])..],
		};
		if packet[1] & 0x40 != 0 {
			loud = false;
			if payload.starts_with(&[0, 0, 1]) && payload.len() > 9 {
				let es = &payload[9 + usize::from(payload[8])..];
				if es.len() > 6 && es[0] == 0xff && es[1] & 0xf0 == 0xf0 {
					let len = usize::from(es[3] & 3) << 11 | usize::from(es[4]) << 3 | usize::from(es[5] >> 5);
					loud = len > 100;
				}
			}
		}
		if loud && let Some(slot) = pcrs.iter().rposition(|&pcr| pcr <= index) {
			carrying.insert(slot);
		}
	}
	let sizes: Vec<usize> = pcrs.windows(2).map(|pair| pair[1] - pair[0]).collect();
	let raised = *sizes.last().unwrap();
	assert!(raised > 4, "{sizes:?}");
	for slot in carrying.into_iter().filter(|&slot| slot < sizes.len()) {
		assert_eq!(sizes[slot], raised, "slot {slot} of {sizes:?}");
	}
}

/// A zero-delay export of 96 kHz AAC on a padded 480 kb/s multiplex, whose catalog declares a
/// bitrate well below its loud frames: a slot spans three frames, each its own PES with its own
/// headers, and the floor sized from the frames read still carries every one on time.
#[tokio::test(start_paused = true)]
async fn a_zero_delay_aac_floor_fits_96_khz_frames_past_the_declared_bitrate() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let track = broadcast
		.create_track("a.aac", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut cfg = AudioConfig::new(AAC { profile: 2 }, 96_000, 2);
	// AAC-LC at 96 kHz, stereo.
	cfg.description = Some(Bytes::from_static(&[0x10, 0x10]));
	cfg.container = Container::Legacy;
	cfg.bitrate = Some(128_000);
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.insert("a.aac".to_string(), cfg);
		snapshot.ext.mpegts.mux_rate = Some(480_000);
	}
	let mut audio = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let source = crate::source::announced(&consumer).await;
	let stream = source
		.catalog::<tscat::Ext>(crate::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut export = Export::new(source, stream, Duration::ZERO);
	let start = kio::clock::now();
	let mut out = Vec::new();
	const FRAMES: u64 = 200;
	let period = |frame: u64| frame * 1024 * 1_000_000 / 96_000;
	// A silent frame and a loud one arrive together, then loud frames past the declared
	// bitrate's average, on time.
	for frame in 1..FRAMES {
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(period(frame)))).await;
		for at in if frame == 1 { 0..=1 } else { frame..=frame } {
			let len = if at == 0 { 6 } else { 540 };
			audio
				.write(Frame {
					decode: None,
					timestamp: Timestamp::from_micros(60_000_000 + period(at)).unwrap(),
					duration: None,
					payload: Bytes::from(vec![0x21; len]),
					keyframe: at + 1 == frame || at == frame && frame > 1,
				})
				.unwrap();
		}
		audio.cut(None).unwrap();
		out.extend(poll_frames(&mut export));
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();
	out.extend(drain_frames(&mut export).await);
	assert_eq!(export.dropped(), 0);
	assert_eq!(access_units(&out), FRAMES as usize);
	assert!(assert_on_time(&out) > 100, "too little output to judge");
}
