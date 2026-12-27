//! Opaque PES, section, and SCTE-35 tracks carried as they came.

use super::*;

/// Full SCTE-35 round-trip: import `bbb.ts` (real H.264 + AAC) into a broadcast
/// that also carries a `.scte35` cue track, export to TS, re-import, and assert
/// the splice_info_section came back byte-for-byte. The PMT must advertise the
/// SCTE-35 stream (0x86) and the program-level CUEI registration descriptor.
#[tokio::test(start_paused = true)]
async fn export_scte35_roundtrip() {
	let data = include_bytes!("../test_data/bbb.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	// Reserve before the hand-written track below, so its catalog edit is withheld and the
	// import still places the clock, keeping bbb's PTS that track is stamped against.
	let reserved = catalog.reserve();

	// Create and write the SCTE-35 cue track BEFORE moving `broadcast` into
	// `Import` (which consumes it); the producer stays alive so the exporter can
	// subscribe to the retained track.
	let scte = broadcast.unique_track(".scte35", hang::container::track_info(hang::catalog::PRIORITY.video));
	let scte_name = scte.name().to_string();
	{
		let track = tscat::Track {
			pid: 0x102,
			descriptors: Vec::new(),
			verbatim: Some(tscat::Verbatim::new(0x86, tscat::Framing::Section)),
			pes_packet: None,
		};
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(scte_name.clone(), track);
	}
	let mut scte_producer = Producer::new(scte, HangWire::legacy(crate::container::Kind::Data));
	// bbb's first video keyframe is at 1.4 s; stamp the cue just after it so it survives
	// the tune-in alignment (a cue before the first keyframe is dropped with the lead).
	scte_producer
		.write(Frame {
			timestamp: Timestamp::from_millis(1410).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from_static(CUE),
			keyframe: true,
		})
		.unwrap();
	scte_producer.cut(None).unwrap();
	let _finished = scte_producer.finish().unwrap();

	// Now add the real video/audio by importing bbb.ts (this moves `broadcast`).
	let mut import = crate::container::ts::Import::new(broadcast, reserved);
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	// `import`, `catalog`, and `scte_producer` stay alive: retained tracks. The
	// exporter must carry the extension to see the mpegts section.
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

	// The first PMT advertises the SCTE-35 ES (0x86) and the CUEI descriptor.
	// Stop at it: the raw reader would choke on the SCTE section packets that
	// follow (the very reason the importer intercepts them).
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut saw_scte_es = false;
	let mut saw_cuei = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pmt(pmt)) = packet.payload {
			saw_scte_es = pmt
				.es_info
				.iter()
				.any(|e| e.stream_type == StreamType::Dts8ChannelLosslessAudio);
			saw_cuei = pmt
				.program_info
				.iter()
				.any(|d| d.tag == 0x05 && d.data.len() >= 4 && &d.data[0..4] == b"CUEI");
			break;
		}
	}
	assert!(saw_scte_es, "PMT missing the SCTE-35 elementary stream (0x86)");
	assert!(saw_cuei, "PMT missing the program-level CUEI registration descriptor");

	// Re-import the exported TS and read the .scte35 frame back.
	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(
		&mut broadcast2,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let snapshot = catalog2.snapshot();
	let verbatim = snapshot
		.ext
		.mpegts
		.tracks
		.values()
		.filter(|t| t.verbatim.is_some())
		.count();
	assert_eq!(verbatim, 1, "round-trip lost the SCTE-35 track");
	let name = scte_track(&snapshot).expect("a scte35 track");

	let track = consumer2
		.track(&name)
		.unwrap()
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING_MAX_AGE),
				},
			)]),
		)
		.await
		.unwrap();
	let mut scte_reader = crate::container::Consumer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let frame = scte_reader
		.read_frame()
		.await
		.unwrap()
		.expect("no SCTE-35 frame after round-trip");
	assert_eq!(
		frame.payload.as_ref(),
		CUE,
		"SCTE-35 section did not round-trip byte-for-byte"
	);
}

/// An opaque PMT byte is signalling, not a codec the exporter must recognize.
#[tokio::test(start_paused = true)]
async fn export_unknown_pes_stream_type() {
	assert_unknown_stream_type(true).await;
}

#[tokio::test(start_paused = true)]
async fn export_unknown_section_stream_type() {
	assert_unknown_stream_type(false).await;
}

/// Export a track of stream type 0x99, carried as whole PES packets or as sections.
async fn assert_unknown_stream_type(pes: bool) {
	const PID: u16 = 0x104;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let reserved = catalog.reserve();
	let track = broadcast.unique_track(".opaque", hang::container::track_info(hang::catalog::PRIORITY.video));
	let mut entry = tscat::Track::new(PID);
	let payload = match pes {
		true => {
			entry.pes_packet = Some(tscat::PesPacket::new(0x99));
			Bytes::from(pes_with(0xbd, 0x84, 0x00, &[], 0, b"opaque"))
		}
		false => {
			entry.verbatim = Some(tscat::Verbatim::new(0x99, tscat::Framing::Section));
			Bytes::from_static(CUE)
		}
	};
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert(track.name().into(), entry);
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	producer
		.write(Frame {
			timestamp: Timestamp::from_millis(1410).unwrap(),
			decode: None,
			duration: None,
			payload,
			keyframe: true,
		})
		.unwrap();
	let _finished = producer.finish().unwrap();

	// Import real media to supply the program clock without interpreting the opaque track.
	let mut import = crate::container::ts::Import::new(broadcast, reserved);
	import
		.decode_at(&BytesMut::from(&include_bytes!("../test_data/bbb.ts")[..]), None)
		.unwrap();
	let _finished = import.finish().unwrap();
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
	let packet = ts
		.as_chunks::<188>()
		.0
		.iter()
		.find(|packet| packet[1] & 0x40 != 0 && packet[1] & 0x1f == 0x10 && packet[2] == 0)
		.expect("PMT on PID 0x1000");
	let payload = 4 + if packet[3] & 0x20 != 0 {
		1 + usize::from(packet[4])
	} else {
		0
	};
	let start = payload + 1 + usize::from(packet[payload]);
	let length = 3 + (usize::from(packet[start + 1] & 0x0f) << 8 | usize::from(packet[start + 2]));
	let section = &packet[start..start + length];
	assert!(super::super::psi::crc_ok(section));
	let pmt = super::super::psi::Pmt::parse(section).unwrap();
	assert_eq!(
		pmt.streams
			.iter()
			.find(|stream| stream.pid.as_u16() == PID)
			.unwrap()
			.stream_type,
		0x99
	);
	assert!(
		ts.as_chunks::<188>().0.iter().any(|packet| {
			(u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])) == PID && packet[3] & 0x10 != 0
		}),
		"opaque payload must also be emitted"
	);
}

/// Whole-PES round-trip: import `bbb.ts` (real H.264 + AAC, whose video supplies the media
/// clock the exporter needs) alongside a `pesPacket` track (stream_type 0x06), export to TS,
/// then re-import and assert the PID, stream type, and every PES byte survive.
#[tokio::test(start_paused = true)]
async fn export_pes_packet_roundtrip() {
	const DATA_PID: u16 = 0x104;
	let pes = pes_with(0xbd, 0x84, 0x00, &[], 0, &[0xde, 0xad, 0xbe, 0xef, 0x01, 0x02]);

	let data = include_bytes!("../test_data/bbb.ts");

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	// Reserve before the hand-written track below, so its catalog edit is withheld and the
	// import still places the clock, keeping bbb's PTS that track is stamped against.
	let reserved = catalog.reserve();

	// Build the PES track BEFORE moving `broadcast` into `Import`; the
	// producer stays alive so the exporter can subscribe to the retained track.
	let data_track = broadcast.unique_track(".data", hang::container::track_info(hang::catalog::PRIORITY.video));
	let data_name = data_track.name().to_string();
	{
		let mut track = tscat::Track::new(DATA_PID);
		track.pes_packet = Some(tscat::PesPacket::new(0x06));
		catalog
			.modify(None)
			.unwrap()
			.ext
			.mpegts
			.tracks
			.insert(data_name.clone(), track);
	}
	let mut data_producer = Producer::new(data_track, HangWire::legacy(crate::container::Kind::Data));
	// bbb's first video keyframe is at 1.4 s; stamp the PES just after it so it survives
	// the tune-in alignment (content before the first keyframe is dropped with the lead).
	data_producer
		.write(Frame {
			timestamp: Timestamp::from_millis(1410).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from(pes.clone()),
			keyframe: true,
		})
		.unwrap();
	data_producer.cut(None).unwrap();
	let _finished = data_producer.finish().unwrap();

	// Real video/audio supplies the media clock (moves `broadcast`).
	let mut import = crate::container::ts::Import::new(broadcast, reserved);
	import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	// `import`, `catalog`, and `data_producer` stay alive: retained tracks.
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

	// Re-import the exported TS and recover the PES stream.
	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let consumer2 = broadcast2.consume();
	let catalog2 = crate::catalog::Producer::new(
		&mut broadcast2,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let _finished = import2.finish().unwrap();

	let snapshot = catalog2.snapshot();
	let (name, track) = snapshot
		.ext
		.mpegts
		.tracks
		.iter()
		.find(|(_, t)| t.pes_packet.as_ref().is_some_and(|p| p.stream_type == 0x06))
		.expect("the PES track survived the round-trip");
	assert_eq!(track.pid, DATA_PID, "PES PID preserved");
	let name = name.clone();

	let track = consumer2
		.track(&name)
		.unwrap()
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING_MAX_AGE),
				},
			)]),
		)
		.await
		.unwrap();
	let mut reader = crate::container::Consumer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let frame = reader
		.read_frame()
		.await
		.unwrap()
		.expect("no PES frame after round-trip");
	assert_eq!(frame.payload.as_ref(), &pes[..], "the PES round-trips byte-for-byte");
}

/// Audio and opaque data use the same program clock; a data-only program has its own PCR PID.
#[tokio::test(start_paused = true)]
async fn programs_without_video_roundtrip_opaque_tracks() {
	use super::super::fixture::{Flags, MS, Mux};
	const DATA: u16 = 0x100;
	const AUDIO: u16 = 0x101;
	const CLOCK: u16 = 0x1ff;
	for audio in [false, true] {
		for pes in [false, true] {
			let mut mux = Mux::default();
			let mut streams = vec![(if pes { 0x06 } else { 0x05 }, DATA)];
			if audio {
				streams.push((0x04, AUDIO));
			}
			mux.pat(&[(1, 0x20)]).pmt(0x20, 1, CLOCK, &streams, 0);
			let opaque = if pes {
				pes_with(0xbd, 0x84, 0, &[], 0, b"opaque data")
			} else {
				CUE.to_vec()
			};
			for i in 0..8 {
				let ticks = 1_000 * MS + i * 72 * MS;
				mux.packet(CLOCK, Flags::pcr(ticks));
				if audio {
					let mut frame = vec![0xff, 0xf5, 0x18, 0xc0];
					frame.resize(72, 0xaa);
					let pts = ticks / 300 + 9_000;
					let field = [
						0x21 | ((pts >> 29) & 0x0e) as u8,
						(pts >> 22) as u8,
						1 | ((pts >> 14) & 0xfe) as u8,
						(pts >> 7) as u8,
						1 | ((pts << 1) & 0xfe) as u8,
					];
					mux.whole(AUDIO, &pes_with(0xc0, 0x80, 0x80, &field, 0, &frame));
				}
				if pes {
					mux.whole(DATA, &opaque);
				} else {
					mux.section(DATA, &opaque);
				}
			}
			mux.packet(CLOCK, Flags::pcr(1_000 * MS + 8 * 72 * MS));
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = crate::catalog::Producer::new(
				&mut broadcast,
				crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
			)
			.unwrap();
			let mut import = super::super::Import::new(broadcast, catalog.reserve());
			import.decode_at(&mux.bytes(), None).unwrap();
			let _finished = import.finish().unwrap();
			let original = catalog
				.snapshot()
				.ext
				.mpegts
				.tracks
				.into_iter()
				.find(|(_, t)| t.pid == DATA)
				.unwrap()
				.0;
			assert_eq!(
				read_frames(&consumer, &original, Kind::Data).await,
				vec![opaque.clone(); 8]
			);
			let output = drain_with(
				open_ts(
					crate::source::announced(&consumer).await,
					crate::catalog::CatalogFormat::Hang,
					RECORDING_MAX_AGE,
				)
				.await
				.unwrap(),
			)
			.await;
			assert_packet_aligned(&output);
			let tables: Vec<u8> = output
				.as_chunks::<188>()
				.0
				.iter()
				.filter(|packet| {
					let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
					pid == 0 || pid == 0x20
				})
				.flatten()
				.copied()
				.collect();
			let mut reader = TsPacketReader::new(Cursor::new(tables));
			let mut pmt = None;
			while let Some(packet) = reader.read_ts_packet().unwrap() {
				if let Some(TsPayload::Pmt(table)) = packet.payload {
					pmt = Some(table);
				}
			}
			let pmt = pmt.unwrap();
			let clock = pmt.pcr_pid.unwrap().as_u16();
			assert_ne!(clock, DATA);
			if audio {
				assert_eq!(clock, AUDIO);
			} else {
				assert!(pmt.es_info.iter().all(|es| es.elementary_pid.as_u16() != clock));
			}
			let mut clocks = Vec::new();
			for packet in output.as_chunks::<188>().0 {
				let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
				if pid == clock {
					if !audio {
						assert_eq!(packet[3] & 0x30, 0x20);
					}
					if let Some(ticks) = super::super::import::pcr(packet) {
						clocks.push(ticks);
					}
				}
			}
			assert!(clocks.len() > 1);
			assert!(
				clocks
					.windows(2)
					.all(|p| p[1] - p[0] <= PCR_INTERVAL.as_nanos() as u64 * 27 / 1_000)
			);
			let mut broadcast2 = moq_net::broadcast::Info::new().produce();
			let consumer2 = broadcast2.consume();
			let catalog2 = crate::catalog::Producer::new(
				&mut broadcast2,
				crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
			)
			.unwrap();
			let mut import2 = super::super::Import::new(broadcast2, catalog2.reserve());
			import2.decode_at(&output, None).unwrap();
			let _finished = import2.finish().unwrap();
			let restored = catalog2
				.snapshot()
				.ext
				.mpegts
				.tracks
				.into_iter()
				.find(|(_, t)| t.pid == DATA)
				.unwrap()
				.0;
			let track = consumer2
				.track(&restored)
				.unwrap()
				.subscribe(
					moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
						moq_net::track::Start::Live {
							min: None,
							max: Some(RECORDING_MAX_AGE),
						},
					)]),
				)
				.await
				.unwrap();
			let mut reader = crate::container::Consumer::new(track, HangWire::legacy(Kind::Data));
			let packets = output.as_chunks::<188>().0;
			let samples: Vec<_> = packets
				.iter()
				.enumerate()
				.filter_map(|(index, packet)| {
					super::super::import::pcr(packet).map(|ticks| (index as u64 * 188 + 10, ticks))
				})
				.collect();
			let mut count = 0;
			for (index, packet) in packets.iter().enumerate() {
				let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
				if pid != DATA || packet[1] & 0x40 == 0 {
					continue;
				}
				let payload = 4 + if packet[3] & 0x20 != 0 {
					1 + usize::from(packet[4])
				} else {
					0
				};
				let at = (index * 188 + payload + if pes { 0 } else { 1 + usize::from(packet[payload]) }) as u64;
				let before = samples
					.partition_point(|(offset, _)| *offset <= at)
					.saturating_sub(1)
					.min(samples.len() - 2);
				let ((a, ta), (b, tb)) = (samples[before], samples[before + 1]);
				let expected = (ta + (at - a) * (tb - ta) / (b - a)) / 27;
				let frame = reader.read_frame().await.unwrap().unwrap();
				assert_eq!(frame.payload.as_ref(), &opaque, "audio={audio}, pes={pes}");
				assert_eq!(frame.timestamp.as_micros().unwrap(), u128::from(expected));
				count += 1;
			}
			assert_eq!(count, 8);
			assert!(reader.read_frame().await.unwrap().is_none());
		}
	}
}

/// Full TS -> MoQ -> TS over fixtures carrying SCTE-35 cues; each section must survive the seam
/// byte-for-byte. Most are real-video clips with injected cues (regenerate via the `scte35_inject`
/// example); tsduck.ts is TSDuck-authored and kyrion_dirtystart.ts is a real-encoder capture. Add
/// a source by dropping a `.ts` in `test_data/scte35/` and listing it here.
///
/// The cues are independently valid SCTE-35: TSDuck (the authoritative toolkit) decodes every
/// section in every fixture with CRC32 OK. Check it via the `moq-tsduck` image (cue PID 0x21 for
/// the injected fixtures, 0x14d for the Kyrion capture):
/// `tsp -I file test_data/scte35/<fixture>.ts -P tables --pid <pid> -O drop`.
#[tokio::test(start_paused = true)]
async fn scte35_fixtures_survive_roundtrip() {
	// The corpus proves byte-exact survival across sources that each cover an axis no other does;
	// cue counts vary per fixture (five for the injected clips, ten on the wire for tsduck, six for
	// the Kyrion capture). For every cue we assert survival, a known splice_command_type, and that
	// the per-fixture distinct count holds (so a clip that lost variety to duplicates fails). Only
	// tsduck, whose cues we author, pins the exact command-type set.
	// (source, total cues, distinct cues, expected command-type set or empty, fixture bytes.)
	type Fixture = (&'static str, usize, usize, &'static [u8], &'static [u8]);
	let fixtures: &[Fixture] = &[
		// ffmpeg mpegts muxer, H.264 320x240 progressive, no audio: the baseline.
		("ffmpeg", 5, 5, &[], include_bytes!("../test_data/scte35/ffmpeg.ts")),
		// GStreamer mpegtsmux, H.264 720x480 interlaced (480i) + AAC: a second muxer, SD
		// interlaced framing, and an audio track.
		("gst480i", 5, 5, &[], include_bytes!("../test_data/scte35/gst480i.ts")),
		// Real BigBuckBunny frames, H.265 320x240 + Opus: a second video codec, real content,
		// and the WebCodec-friendly Opus path.
		("bbb5s", 5, 5, &[], include_bytes!("../test_data/scte35/bbb5s.ts")),
		// TSDuck-authored: splice_null, splice_insert, time_signal, and a private_command (custom),
		// each re-sent with an advancing CC so the importer emits 5 distinct x2 = 10. The only
		// fixture covering section repetition, distinct from the byte-identical same-CC transport
		// duplicate the reassembler drops.
		(
			"tsduck",
			10,
			5,
			&[0x00, 0x05, 0x06, 0xff],
			include_bytes!("../test_data/scte35/tsduck.ts"),
		),
		// Real Ateme Kyrion broadcast (H.264 1080i + MP2), captured mid-stream: a real
		// encoder's cues surviving the full round-trip, not a synthetic clip. Cues are external,
		// so the command-type set stays unpinned.
		(
			"kyrion_dirtystart",
			6,
			6,
			&[],
			include_bytes!("../test_data/scte35/kyrion_dirtystart.ts"),
		),
	];

	// SCTE-35 splice_command_type lives at byte 13 of the splice_info_section.
	const KNOWN_SPLICE_COMMANDS: [u8; 6] = [0x00, 0x04, 0x05, 0x06, 0x07, 0xff];

	for (source, total, distinct, command_types, data) in fixtures {
		// Ingest the fixture.
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(&BytesMut::from(&data[..]), None).unwrap();
		let _finished = import.finish().unwrap();

		let snap = catalog.snapshot();
		assert!(!snap.video.renditions.is_empty(), "{source}: video track from the clip");
		// Select the SCTE-35 stream by stream_type (0x86); a clip may also carry other
		// undecoded streams verbatim (e.g. Opus as private PES in bbb5s).
		let name = scte_track(&snap).expect("a scte35 track");
		let ingested = read_cues(&consumer, &name).await;
		assert_eq!(ingested.len(), *total, "{source}: {total} cues on ingest");
		assert!(
			ingested.iter().all(|(b, _)| b.first() == Some(&0xfc)),
			"{source}: every cue is a splice_info_section (table_id 0xFC)"
		);
		let unique: std::collections::HashSet<&Vec<u8>> = ingested.iter().map(|(b, _)| b).collect();
		assert_eq!(
			unique.len(),
			*distinct,
			"{source}: {distinct} distinct cue sections, not dups"
		);
		// Structural validity: every cue's splice_command_type is a known SCTE-35 command.
		assert!(
			ingested
				.iter()
				.all(|(b, _)| b.get(13).is_some_and(|t| KNOWN_SPLICE_COMMANDS.contains(t))),
			"{source}: every cue carries a known splice_command_type"
		);
		// For fixtures we author (tsduck), pin the exact set of command types present.
		if !command_types.is_empty() {
			let mut got: Vec<u8> = ingested.iter().filter_map(|(b, _)| b.get(13).copied()).collect();
			got.sort_unstable();
			got.dedup();
			assert_eq!(got.as_slice(), *command_types, "{source}: splice_command_type set");
		}
		assert!(
			ingested.iter().all(|(_, ts)| *ts != Timestamp::ZERO),
			"{source}: cues stamped with their PCR placement"
		);

		// Export and re-ingest.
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

		let mut broadcast2 = moq_net::broadcast::Info::new().produce();
		let consumer2 = broadcast2.consume();
		let catalog2 = crate::catalog::Producer::new(
			&mut broadcast2,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
		import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
		let _finished = import2.finish().unwrap();
		let name2 = scte_track(&catalog2.snapshot()).expect("a scte35 track");
		let roundtripped = read_cues(&consumer2, &name2).await;

		let before: Vec<&Vec<u8>> = ingested.iter().map(|(b, _)| b).collect();
		let after: Vec<&Vec<u8>> = roundtripped.iter().map(|(b, _)| b).collect();
		assert_eq!(
			after, before,
			"{source}: every section survived TS -> MoQ -> TS byte-for-byte"
		);
	}
}
