//! Service information tables: capture, revision, and repetition.

use super::*;

/// The newest snapshot of an SI track, reduced to its sections.
async fn read_si_sections(consumer: &moq_net::broadcast::Consumer, name: &str) -> Vec<Bytes> {
	let (_, frames) = newest_si_group(consumer, name).await;
	frames
		.iter()
		.flat_map(crate::container::ts::si::split_sections)
		.collect()
}

/// Split a complete section across several 188-byte TS packets on `pid`: a PUSI packet
/// (pointer_field 0) carrying the head, then continuation packets (PUSI clear, continuity
/// counter advancing) for the rest, the last padded with 0xff stuffing. Unlike `si_packet`
/// this reaches the multi-packet reassembly path (PUSI + continuity across packets).
fn si_packets_multi(pid: u16, section: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	let mut cc = 0u8;
	// First packet: PUSI set, pointer_field 0, then as much of the section as fits.
	let mut first = vec![
		0x47,
		0x40 | ((pid >> 8) as u8 & 0x1f),
		(pid & 0xff) as u8,
		0x10 | cc,
		0x00,
	];
	let head = section.len().min(188 - first.len());
	first.extend_from_slice(&section[..head]);
	first.resize(188, 0xff);
	out.extend_from_slice(&first);

	// Continuation packets: PUSI clear, continuity counter incremented per payload packet.
	let mut pos = head;
	while pos < section.len() {
		cc = (cc + 1) & 0x0f;
		let mut p = vec![0x47, (pid >> 8) as u8 & 0x1f, (pid & 0xff) as u8, 0x10 | cc];
		let take = (section.len() - pos).min(188 - p.len());
		p.extend_from_slice(&section[pos..pos + take]);
		p.resize(188, 0xff);
		out.extend_from_slice(&p);
		pos += take;
	}
	out
}

/// Decode an SDT Actual section's first service: `(service_type, provider, name)` from the
/// service_descriptor (tag 0x48). Enough to prove the service identity survived, no more.
fn parse_sdt_service(sec: &[u8]) -> (u8, String, String) {
	// header(8) + first service loop entry: service_id(2), flags(1), running/free + desc_len(2).
	let desc_loop_len = (((sec[11 + 3] & 0x0f) as usize) << 8) | sec[11 + 4] as usize;
	let mut d = 11 + 5;
	let end = d + desc_loop_len;
	while d < end {
		let (tag, len) = (sec[d], sec[d + 1] as usize);
		let body = &sec[d + 2..d + 2 + len];
		if tag == 0x48 {
			let service_type = body[0];
			let prov_len = body[1] as usize;
			let provider = String::from_utf8_lossy(&body[2..2 + prov_len]).into_owned();
			let name_len = body[2 + prov_len] as usize;
			let name = String::from_utf8_lossy(&body[3 + prov_len..3 + prov_len + name_len]).into_owned();
			return (service_type, provider, name);
		}
		d += 2 + len;
	}
	panic!("SDT service_descriptor (0x48) not found");
}

/// The DVB service layer (SDT + NIT + transport/service identity) must survive
/// TS -> MoQ -> TS. `bbb.ts` carries a real ffmpeg SDT (service "Service01" / provider
/// "FFmpeg"); no fixture carries a NIT, so a synthetic one is injected on PID 0x0010.
/// After the round-trip the SDT and NIT are byte-identical and the identity is preserved.
#[tokio::test(start_paused = true)]
async fn service_layer_survives_roundtrip() {
	let data = include_bytes!("../test_data/bbb.ts");
	let nit = make_long_section(0x40, 0x1234, 1, 0, 0, &[0xff, 0x01]);

	// Append a synthetic NIT Actual packet (0x0010), past bbb's PCRs: SI before the
	// program clock can place it is dropped, which is where bbb's own SDT sits, so it is
	// repeated there too. The NIT goes twice, because real SI repeats every few seconds:
	// the repetition must collapse into the same single committed section rather than
	// cutting a second group. Each repeat advances the continuity counter so it reaches
	// the store (an identical packet would be dropped as a TS duplicate before reassembly).
	let mut input = data.to_vec();
	input.extend_from_slice(&si_packet(0x0010, &nit));
	input.extend_from_slice(&si_packet_cc(0x0010, &nit, 1));
	let mut sdt = data[..188].to_vec();
	sdt[3] = (sdt[3] & 0xf0) | ((sdt[3] + 1) & 0x0f);
	input.extend_from_slice(&sdt);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = import.finish().unwrap();

	let snapshot = catalog.snapshot();
	let program = snapshot.ext.mpegts.program.clone().expect("a program record");
	assert_eq!(program.transport_stream_id, 1, "TSID captured from the PAT");
	assert_eq!(program.program_number, 1, "program number captured from the PAT");
	assert_eq!(program.pmt_pid, 0x1000, "original PMT PID captured from the PAT");
	let si = snapshot.ext.mpegts.si.clone();
	let entry = |pid: u16, table_id: u8| {
		si.get(&pid)
			.and_then(|tables| tables.get(&table_id))
			.expect("an SI entry for the (PID, table_id)")
	};

	let sdt_entry = entry(0x0011, 0x42);
	assert_eq!(
		sdt_entry.interval,
		Some(Duration::from_secs(2)),
		"the DVB SDT interval was filled in"
	);
	let sdt_sections = read_si_sections(&consumer, &sdt_entry.track).await;
	assert_eq!(sdt_sections.len(), 1, "bbb.ts carries one SDT section");
	let sdt = sdt_sections[0].clone();
	assert_eq!(sdt.first(), Some(&0x42), "SDT Actual (table_id 0x42)");
	let (service_type, provider, name) = parse_sdt_service(&sdt);
	assert_eq!(
		(service_type, provider.as_str(), name.as_str()),
		(0x01, "FFmpeg", "Service01")
	);

	let nit_entry = entry(0x0010, 0x40);
	assert_eq!(
		nit_entry.interval,
		Some(Duration::from_secs(10)),
		"the DVB NIT interval was filled in"
	);
	// Both NIT packets and the SDT after them land at one program time. A group starts at its
	// time, and a second group at the same time would start a unit later, so the NIT's only group
	// starts where the SDT's does.
	let (nit_start, nit_frames) = newest_si_group(&consumer, &nit_entry.track).await;
	let (sdt_start, _) = newest_si_group(&consumer, &sdt_entry.track).await;
	assert_eq!(
		nit_start, sdt_start,
		"the repeated NIT committed once; a repetition cuts no group"
	);
	assert_eq!(
		nit_frames,
		vec![Bytes::from(nit.clone())],
		"the NIT snapshot is the section, byte-for-byte"
	);

	// `import` and `catalog` stay alive: retained tracks the exporter subscribes to.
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

	// The rebuilt PAT preserves the transport/service identity and PMT PID, and points at the
	// carried NIT through the network entry.
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	let mut checked_pat = false;
	while let Some(packet) = reader.read_ts_packet().unwrap() {
		if let Some(TsPayload::Pat(pat)) = packet.payload {
			assert_eq!(pat.transport_stream_id, 1, "TSID preserved in the rebuilt PAT");
			let table: Vec<_> = pat
				.table
				.iter()
				.map(|entry| (entry.program_num, entry.program_map_pid.as_u16()))
				.collect();
			assert_eq!(table, [(0, 0x0010), (1, 0x1000)], "network entry, then the service");
			checked_pat = true;
			break;
		}
	}
	assert!(checked_pat, "missing PAT");

	// The SDT and NIT go out byte-for-byte.
	assert_eq!(ts_sections(&ts, 0x0011), vec![sdt], "the SDT survived byte-for-byte");
	assert_eq!(
		ts_sections(&ts, 0x0010),
		vec![Bytes::from(nit)],
		"the NIT survived byte-for-byte"
	);

	// Re-import: the identity comes back.
	let mut broadcast2 = moq_net::broadcast::Info::new().produce();
	let catalog2 = crate::catalog::Producer::new(
		&mut broadcast2,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
	import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
	let import2 = import2.finish().unwrap();
	// Its row, if any, is the SI track's, never an unclaimed PID's.
	if let Some(nit) = import2.stats().streams.get(&0x0010) {
		assert_eq!(
			(nit.track.as_str(), nit.refused),
			(".si", 0),
			"the network entry names captured SI, not a PID to count: {nit:?}"
		);
	}

	let snapshot2 = catalog2.snapshot();
	let program2 = snapshot2
		.ext
		.mpegts
		.program
		.clone()
		.expect("a program record after round-trip");
	assert_eq!(
		program2.transport_stream_id, program.transport_stream_id,
		"TSID survived"
	);
	assert_eq!(
		program2.program_number, program.program_number,
		"program number survived"
	);
	assert_eq!(program2.pmt_pid, program.pmt_pid, "PMT PID survived");
}

/// An export leads with its PAT and PMT, then a PCR interval on the clock they name, before
/// its SI: a re-import places every SI table's first emission instead of dropping it until it
/// repeats, padded or not, and every PES with it.
#[tokio::test(start_paused = true)]
async fn a_reimport_keeps_the_first_si() {
	let data = include_bytes!("../test_data/bbb.ts");
	let nit = make_long_section(0x40, 0x1234, 1, 0, 0, &[0xf0, 0x00]);
	// Past bbb's PCRs, where its import keeps SI: bbb's own SDT precedes them.
	let mut input = data.to_vec();
	input.extend_from_slice(&si_packet(0x0010, &nit));
	let mut sdt = data[..188].to_vec();
	sdt[3] = (sdt[3] & 0xf0) | ((sdt[3] + 1) & 0x0f);
	input.extend_from_slice(&sdt);
	let sdt = ts_sections(&sdt, 0x0011);

	// Each export reads an import of its own.
	for rate in [None, Some(5_000_000)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
		let import = import.finish().unwrap();
		let units = |stats: super::super::stats::Snapshot| {
			stats
				.streams
				.iter()
				.filter(|(_, stream)| stream.units > 0)
				.map(|(pid, stream)| (*pid, stream.units))
				.collect::<Vec<_>>()
		};
		let imported = units(import.stats());

		let mut export = open_ts(
			crate::source::announced(&consumer).await,
			crate::catalog::CatalogFormat::Hang,
			RECORDING_MAX_AGE,
		)
		.await
		.unwrap();
		if let Some(rate) = rate {
			export = export.with_mux_rate(rate).unwrap();
		}
		let ts = drain_with(export).await;
		assert_packet_aligned(&ts);

		// No SI goes out before the PMT and two PCRs after it.
		let packets = ts.as_chunks::<188>().0;
		let pid = |packet: &[u8; 188]| u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		let pmt = packets.iter().position(|packet| pid(packet) == 0x1000).expect("a PMT");
		let clock = packets
			.iter()
			.enumerate()
			.skip(pmt)
			.filter(|(_, packet)| super::super::import::pcr(packet).is_some())
			.nth(1)
			.expect("two PCRs after the PMT")
			.0;
		let first = packets
			.iter()
			.position(|packet| [0x0010, 0x0011].contains(&pid(packet)))
			.expect("SI");
		assert!(
			first > clock,
			"{rate:?}: SI at packet {first}, the PMT at {pmt} and its second PCR at {clock}"
		);

		let mut broadcast2 = moq_net::broadcast::Info::new().produce();
		let consumer2 = broadcast2.consume();
		let catalog2 = crate::catalog::Producer::new(
			&mut broadcast2,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import2 = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
		import2.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
		let import2 = import2.finish().unwrap();
		let stats = import2.stats();
		for (pid, stream) in &stats.streams {
			assert_eq!(
				stream.unplaced, 0,
				"{rate:?}: PID {pid:#x} dropped what it could not place"
			);
		}
		assert_eq!(units(stats), imported, "{rate:?}: every PES");

		let si = catalog2.snapshot().ext.mpegts.si;
		assert_eq!(
			read_si_sections(&consumer2, &si[&0x0010][&0x40].track).await,
			vec![Bytes::from(nit.clone())],
			"{rate:?}: the NIT"
		);
		assert_eq!(
			read_si_sections(&consumer2, &si[&0x0011][&0x42].track).await,
			sdt,
			"{rate:?}: the SDT"
		);
	}
}

/// A gap longer than a skip after the first frame still leaves the opening's PCR interval
/// whole: the first SI follows two PCRs a reader can measure, and a re-import places it
/// instead of dropping it until it repeats, padded or not.
#[tokio::test(start_paused = true)]
async fn a_reimport_keeps_the_first_si_across_a_gap() {
	for rate in [None, Some(5_000_000)] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = crate::catalog::Producer::new(
			&mut broadcast,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();

		let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
		let track = broadcast
			.create_track(
				broadcast.unique_name(".avc1"),
				hang::container::track_info(hang::catalog::PRIORITY.video),
			)
			.unwrap();
		let name = track.name().to_string();
		let mut sdt_track = broadcast.create_track("0x0011-0x42.si", timed()).unwrap();
		sdt_track
			.write_frame(moq_net::frame::Frame::new(
				Timestamp::ZERO,
				Bytes::from(make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8])),
			))
			.unwrap();
		{
			let mut guard = catalog.modify(None).unwrap();
			let mut cfg = VideoConfig::new(H264 {
				profile: 0x64,
				constraints: 0,
				level: 0x1f,
				in_band: false,
			});
			cfg.container = Container::Legacy;
			cfg.description = Some(avcc);
			guard.video.renditions.insert(name.clone(), cfg);
			guard.ext.mpegts.si.entry(0x0011).or_default().insert(
				0x42,
				tscat::SiEntry {
					track: "0x0011-0x42.si".to_string(),
					interval: Some(Duration::from_secs(2)),
					..Default::default()
				},
			);
		}

		// Five seconds between frames, past the second a skip keeps before what comes next.
		let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
		for (sec, slice) in [(0, 0x65u8), (5, 0x41)] {
			producer
				.write(Frame {
					timestamp: Timestamp::from_micros(sec * 1_000_000).unwrap(),
					decode: None,
					duration: None,
					payload: length_prefixed(&[&[slice; 300]]),
					keyframe: sec == 0,
				})
				.unwrap();
		}
		let _finished = producer.finish().unwrap();

		// No delay: each frame settles the slots before it, so the gap is skipped at once.
		let mut export = open_ts(
			crate::source::announced(&consumer).await,
			crate::catalog::CatalogFormat::Hang,
			std::time::Duration::ZERO,
		)
		.await
		.unwrap()
		.with_replay();
		if let Some(rate) = rate {
			export = export.with_mux_rate(rate).unwrap();
		}
		let mut ts = BytesMut::new();
		while let Ok(frame) = kio::clock::timeout(DRAIN, export.next()).await {
			let Some(frame) = frame.expect("exporter error") else {
				break;
			};
			ts.extend_from_slice(&frame.payload);
		}
		assert_packet_aligned(&ts);

		// The two PCRs between the PMT and the first SI step forward by at most a valid interval.
		let packets = ts.as_chunks::<188>().0;
		let pid = |packet: &[u8; 188]| u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		let pmt = packets.iter().position(|packet| pid(packet) == 0x1000).expect("a PMT");
		let first = packets.iter().position(|packet| pid(packet) == 0x0011).expect("SI");
		let pcrs: Vec<u64> = packets[pmt..first]
			.iter()
			.filter_map(super::super::import::pcr)
			.collect();
		let [.., before, last] = pcrs[..] else {
			panic!("{rate:?}: {} PCRs between the PMT and the first SI", pcrs.len());
		};
		let step = (last + super::super::mux_rate::PCR_WRAP - before) % super::super::mux_rate::PCR_WRAP;
		assert!(
			(1..=super::super::mux_rate::MAX_INTERVAL).contains(&step),
			"{rate:?}: the PCR steps {before} to {last} before the first SI"
		);

		let mut broadcast2 = moq_net::broadcast::Info::new().produce();
		let catalog2 = crate::catalog::Producer::new(
			&mut broadcast2,
			crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();
		let mut import = crate::container::ts::Import::new(broadcast2, catalog2.reserve());
		import.decode_at(&BytesMut::from(ts.as_ref()), None).unwrap();
		let import = import.finish().unwrap();
		for (pid, stream) in &import.stats().streams {
			assert_eq!(
				stream.unplaced, 0,
				"{rate:?}: PID {pid:#x} dropped what it could not place"
			);
		}
	}
}

/// Each SI PID must be re-emitted on its own interval, independently of the PSI cadence
/// and of video keyframes. The fixtures are a fraction of a second long, so nothing else
/// distinguishes a correct interval from "emitted once and never again": this builds a
/// 12-second synthetic timeline where the SDT (2s) and NIT (10s) land a different number
/// of times, and neither matches the 13 keyframes that drive the PSI.
#[tokio::test(start_paused = true)]
async fn si_pids_are_re_emitted_on_their_own_interval() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();

	// SI snapshot tracks, one group each: an SDT (2s) and a NIT (10s).
	let mut sdt_track = broadcast.create_track("0x0011-0x42.si", timed()).unwrap();
	sdt_track
		.write_frame(moq_net::frame::Frame::new(
			Timestamp::ZERO,
			Bytes::from(make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8])),
		))
		.unwrap();
	let mut nit_track = broadcast.create_track("0x0010-0x40.si", timed()).unwrap();
	nit_track
		.write_frame(moq_net::frame::Frame::new(
			Timestamp::ZERO,
			Bytes::from(make_long_section(0x40, 1, 0, 0, 0, &[0xbb; 8])),
		))
		.unwrap();

	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		guard.video.renditions.insert(name.clone(), cfg);

		// SDT every 2s, NIT every 10s: the DVB maxima import fills in.
		guard.ext.mpegts.si.entry(0x0011).or_default().insert(
			0x42,
			tscat::SiEntry {
				track: "0x0011-0x42.si".to_string(),
				interval: Some(Duration::from_secs(2)),
				..Default::default()
			},
		);
		guard.ext.mpegts.si.entry(0x0010).or_default().insert(
			0x40,
			tscat::SiEntry {
				track: "0x0010-0x40.si".to_string(),
				interval: Some(Duration::from_secs(10)),
				..Default::default()
			},
		);
	}

	// One keyframe per second across 12s, so the PSI fires on every one of the 13.
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 300));
	for sec in 0..=12u64 {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(sec * 1_000_000).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&idr]),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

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

	let count = |pid: u16| {
		ts.as_chunks::<188>()
			.0
			.iter()
			.filter(|p| ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == pid)
			.count()
	};

	// Control: the PSI rides every output frame here (each is a keyframe, and they are
	// further apart than PSI_INTERVAL either way), and the grid repeats it in each 100ms
	// period with no copy of its own while the next is queued to go out. The SI PIDs must not
	// follow it.
	assert_eq!(
		count(0x0000),
		14,
		"PAT once in each frame's slot, which the grid's repeat waiting for it shares, and in the period the opening holds the first frame into"
	);
	// SDT every second from 0 to 12s, half its 2s limit.
	assert_eq!(count(0x0011), 13, "SDT re-emitted at half its 2s interval");
	// NIT at 0, 5 and 10s.
	assert_eq!(count(0x0010), 3, "NIT re-emitted at half its 10s interval");
}

/// The catalog form every published moq-cli through 0.11 writes carries the SI
/// sections inline under the PID, with no snapshot track. Export must carry them
/// the same way it carries a track's snapshot, on the PID's interval, or every one
/// of those publishers loses its service layer (and, before the inline form was
/// read at all, the whole export).
#[tokio::test(start_paused = true)]
async fn inline_si_form_is_re_emitted() {
	use base64::Engine;

	let broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();

	// Hand-written rather than produced, since nothing writes this form any more.
	let mut catalog = crate::catalog::hang::Catalog::<tscat::Ext>::default();
	let mut cfg = VideoConfig::new(H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1f,
		in_band: false,
	});
	cfg.container = Container::Legacy;
	cfg.description = Some(avcc);
	catalog.video.renditions.insert(name.clone(), cfg);
	let mut json = serde_json::to_value(&catalog).unwrap();
	let sdt = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8]);
	let inline = base64::engine::general_purpose::STANDARD.encode(&sdt);
	json["mpegts"] = serde_json::json!({"si": {"17": {"interval": 2000, "sections": [inline]}}});
	// Held open: dropping the producer ends the track before export subscribes.
	let mut catalog_track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	catalog_track
		.write_frame(moq_net::frame::Frame::new(
			Timestamp::ZERO,
			Bytes::from(serde_json::to_vec(&json).unwrap()),
		))
		.unwrap();

	// One keyframe per second across 12s, as in the snapshot-track test above.
	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 300));
	for sec in 0..=12u64 {
		producer
			.write(Frame {
				timestamp: Timestamp::from_micros(sec * 1_000_000).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&idr]),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	}
	let _finished = producer.finish().unwrap();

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

	let count = |pid: u16| {
		ts.as_chunks::<188>()
			.0
			.iter()
			.filter(|p| ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == pid)
			.count()
	};
	assert_eq!(
		count(0x0000),
		14,
		"PAT once in each frame's slot, which the grid's repeat waiting for it shares, and in the period the opening holds the first frame into"
	);
	// SDT every second from 0 to 12s, byte-for-byte the inline section.
	assert_eq!(count(0x0011), 13, "inline SDT re-emitted at half its 2s interval");
	let packet = ts
		.as_chunks::<188>()
		.0
		.iter()
		.find(|p| ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == 0x0011)
		.unwrap();
	// The section is stuffed to the packet's tail, byte-for-byte the inline one.
	assert_eq!(
		&packet[188 - sdt.len()..],
		&sdt[..],
		"the inline SDT rides its PID: {packet:02x?}"
	);
}

/// A DVB SI section larger than one TS packet must be reassembled and captured verbatim.
/// `si_packet` only covers a single-packet section; a real SDT with several services (or a
/// NIT) spans packets, exercising the `SectionReassembler` PUSI + continuity path that
/// feeds the SI store. The body is arbitrary here (capture is verbatim, not parsed).
#[tokio::test(start_paused = true)]
async fn multi_packet_si_section_is_captured() {
	// 400-byte body forces the SDT Actual across three TS packets (183 + 184 + rest).
	let body: Vec<u8> = (0..400u16).map(|i| i as u8).collect();
	let sdt = make_long_section(0x42, 1, 0, 0, 0, &body);
	let input = si_packets_multi(0x0011, &sdt);
	assert!(input.len() > 188, "the SDT must span more than one TS packet");

	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	let entry = si
		.get(&0x0011)
		.and_then(|tables| tables.get(&0x42))
		.expect("an SDT entry");
	assert_eq!(
		read_si_sections(&rig.consumer, &entry.track).await,
		vec![Bytes::from(sdt)],
		"the multi-packet SDT was reassembled and captured byte-for-byte"
	);
}

/// #2881: a multi-section table revised one section at a time must never publish a
/// torn set. The store buffers the incoming generation and commits it atomically,
/// so every snapshot group holds a single version.
#[tokio::test(start_paused = true)]
async fn torn_transition_is_never_published() {
	let sdt = |version: u8, number: u8, fill: u8| make_long_section(0x42, 1, version, number, 1, &[fill; 4]);
	let mut rig = si_rig();

	// Version 5 arrives complete in one batch.
	let mut input = si_packet(0x0011, &sdt(5, 0, 0xaa));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt(5, 1, 0xab), 1));
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	let track = &si[&0x0011][&0x42].track;
	// A superseded snapshot is stale at once, so each batch's newest is read before the next.
	let mut snapshots = vec![newest_si_group(&rig.consumer, track).await];
	// Version 6 arrives torn across two batches; the intermediate state (section 0
	// at v6, section 1 still v5) must never hit the track.
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0011, &sdt(6, 0, 0xba), 2)[..]), None)
		.unwrap();
	snapshots.push(newest_si_group(&rig.consumer, track).await);
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0011, &sdt(6, 1, 0xbb), 3)[..]), None)
		.unwrap();
	let _finished = rig.import.finish().unwrap();
	snapshots.push(newest_si_group(&rig.consumer, track).await);

	for (sequence, frames) in &snapshots {
		let versions: Vec<u8> = frames
			.iter()
			.flat_map(crate::container::ts::si::split_sections)
			.map(|section| (section[5] >> 1) & 0x1f)
			.collect();
		assert!(
			versions.windows(2).all(|w| w[0] == w[1]),
			"group {sequence} mixes versions: {versions:?}"
		);
	}
	assert_eq!(
		read_si_sections(&rig.consumer, track).await,
		vec![Bytes::from(sdt(6, 0, 0xba)), Bytes::from(sdt(6, 1, 0xbb))],
		"the newest snapshot is version 6, complete"
	);
}

/// EIT rides per-table entries (#2800): now/next (0x4E) and schedule (0x50) each
/// get their own track and their own cadence, and the schedule's deliberately
/// sparse section numbering (segments skip unused numbers) commits on cycle wrap
/// rather than waiting for a contiguity that never comes.
#[tokio::test(start_paused = true)]
async fn eit_now_next_and_schedule_are_captured() {
	// Body layout past the generic header: TSID(2), ONID(2), then filler.
	let pf0 = make_long_section(0x4E, 1, 0, 0, 1, &[0x00, 0x01, 0x00, 0x02, 0x01, 0x4E, 0xaa]);
	let pf1 = make_long_section(0x4E, 1, 0, 1, 1, &[0x00, 0x01, 0x00, 0x02, 0x01, 0x4E, 0xbb]);
	let sc0 = make_long_section(0x50, 1, 0, 0, 8, &[0x00, 0x01, 0x00, 0x02, 0x08, 0x50, 0xcc]);
	let sc8 = make_long_section(0x50, 1, 0, 8, 8, &[0x00, 0x01, 0x00, 0x02, 0x08, 0x50, 0xdd]);

	let mut input = Vec::new();
	for (cc, section) in [&pf0, &pf1, &sc0, &sc8, &sc0].into_iter().enumerate() {
		input.extend_from_slice(&si_packet_cc(0x0012, section, cc as u8));
	}
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	let eit = si.get(&0x0012).expect("EIT entries");

	let pf = eit.get(&0x4E).expect("a now/next entry");
	assert_eq!(pf.interval, Some(Duration::from_secs(2)), "now/next actual: 2s");
	assert_eq!(
		read_si_sections(&rig.consumer, &pf.track).await,
		vec![Bytes::from(pf0), Bytes::from(pf1)],
		"now/next committed on contiguity"
	);

	let sched = eit.get(&0x50).expect("a schedule entry");
	assert_eq!(sched.interval, Some(Duration::from_secs(10)), "schedule actual: 10s");
	assert_eq!(
		read_si_sections(&rig.consumer, &sched.track).await,
		vec![Bytes::from(sc0), Bytes::from(sc8)],
		"the sparse schedule committed on cycle wrap"
	);
}

/// `section` is one whole SDT actual for TSID 1 on ONID 2 at `version`, listing only
/// `service` named `name`, under a valid CRC.
fn assert_sdt_lists_only(section: &[u8], version: u8, service: u16, name: &[u8]) {
	let crc = crc::Crc::<u32>::new(&crc::CRC_32_MPEG_2);
	assert_eq!(crc.checksum(section), 0, "a valid CRC-32/MPEG-2");
	let section_length = (usize::from(section[1] & 0x0f) << 8) | usize::from(section[2]);
	assert_eq!(section.len(), 3 + section_length, "section_length covers the section");
	assert_eq!(section[0], 0x42, "SDT actual");
	assert_eq!(
		u16::from_be_bytes([section[3], section[4]]),
		1,
		"transport_stream_id kept"
	);
	assert_eq!((section[5] >> 1) & 0x1f, version, "version_number kept");
	assert_eq!((section[6], section[7]), (0, 0), "section 0 of 0");
	assert_eq!(
		u16::from_be_bytes([section[8], section[9]]),
		2,
		"original_network_id kept"
	);
	assert_eq!(
		&section[11..section.len() - 4],
		&sdt_service_entry(service, name)[..],
		"the service loop holds the selected service alone"
	);
}

/// A selected program's SI describes its own service alone: one SDT actual section
/// listing it, wherever it sat in the source, and only its own EIT. Network-wide
/// tables pass through.
#[tokio::test(start_paused = true)]
async fn a_selected_program_carries_only_its_own_si() {
	for (program, name) in [(1u16, &b"One"[..]), (2, b"Two")] {
		let mut input = crate::container::ts::import::test::two_programs();
		input.extend(two_service_si());
		let mut rig = si_rig_selecting(program);
		rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
		let _finished = rig.import.finish().unwrap();

		let si = rig.catalog.snapshot().ext.mpegts.si.clone();
		let sdt = read_si_sections(&rig.consumer, &si[&0x0011][&0x42].track).await;
		assert_eq!(sdt.len(), 1, "program {program}: one SDT actual section");
		assert_sdt_lists_only(&sdt[0], 0, program, name);
		assert_eq!(
			read_si_sections(&rig.consumer, &si[&0x0012][&0x4E].track).await,
			vec![eit_pf(program, 0), eit_pf(program, 1)],
			"program {program}: only its own EIT"
		);
		assert_eq!(
			read_si_sections(&rig.consumer, &si[&0x0010][&0x40].track).await,
			vec![nit()],
			"the NIT passes through"
		);
	}
}

/// Without a selection nothing is filtered by program: every section is kept verbatim.
#[tokio::test(start_paused = true)]
async fn an_unselected_import_keeps_every_service() {
	let mut rig = si_rig();
	rig.import
		.decode_at(&BytesMut::from(&two_service_si()[..]), None)
		.unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert_eq!(
		read_si_sections(&rig.consumer, &si[&0x0011][&0x42].track).await,
		vec![
			Bytes::from(sdt_actual(0, 0, 1, &[(1, b"One")])),
			Bytes::from(sdt_actual(0, 1, 1, &[(2, b"Two")])),
		],
		"the SDT verbatim"
	);
	assert_eq!(
		read_si_sections(&rig.consumer, &si[&0x0012][&0x4E].track).await,
		vec![eit_pf(1, 0), eit_pf(1, 1), eit_pf(2, 0), eit_pf(2, 1)],
		"every service's EIT"
	);
}

/// An SDT revision that drops the selected service retires the SDT captured before
/// it, catalog entry and all; a later revision listing it again is captured normally.
/// Driven on the capture itself so each revision cuts without waiting out the debounce.
#[tokio::test(start_paused = true)]
async fn an_sdt_revision_dropping_the_service_retires_it() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut capture =
		crate::container::ts::si::Capture::new(broadcast, catalog.clone(), crate::container::ts::Catalog::mpegts_mut);
	capture.select(1);
	// The first PCR starts the program clock that places SI.
	capture.pcr(0, 0);
	let mut revise = |version: u8, services: &[(u16, &[u8])]| {
		assert_eq!(
			capture.section(0x0011, sdt_actual(version, 0, 0, services).into(), 10),
			super::super::si::Fold::Kept
		);
		capture.flush(Timestamp::ZERO, true).unwrap();
		catalog
			.snapshot()
			.ext
			.mpegts
			.si
			.get(&0x0011)
			.map(|tables| tables[&0x42].track.clone())
	};

	// A superseded snapshot is stale at once, so each revision's is read before the next.
	let track = revise(0, &[(1, b"One"), (2, b"Two")]).expect("the SDT is advertised");
	let mut groups = vec![newest_si_group(&consumer, &track).await];
	assert_eq!(revise(1, &[(2, b"Two")]), None, "the revision retired the SDT entry");
	groups.push(newest_si_group(&consumer, &track).await);
	assert_eq!(
		revise(2, &[(1, b"One"), (2, b"Two")]),
		Some(track.clone()),
		"listed again, on the same track"
	);
	capture.finish(Timestamp::ZERO).unwrap();
	groups.push(newest_si_group(&consumer, &track).await);

	let sequences: Vec<u64> = groups.iter().map(|(sequence, _)| *sequence).collect();
	assert_eq!(sequences, [0, 1, 2], "one snapshot per revision");
	assert_sdt_lists_only(&groups[0].1[0], 0, 1, b"One");
	assert!(
		groups[1].1.iter().all(|payload| payload.is_empty()),
		"the retiring snapshot carries no SDT"
	);
	assert_sdt_lists_only(&groups[2].1[0], 2, 1, b"One");
}

/// A corrupted SDT actual is not rebuilt under a fresh, valid CRC: the section is
/// dropped and the last good snapshot stays in force, rather than the corruption
/// reading as a revision (or as the service leaving). An intact revision after it
/// is captured normally.
#[tokio::test(start_paused = true)]
async fn a_corrupt_sdt_keeps_the_last_good_snapshot() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut capture =
		crate::container::ts::si::Capture::new(broadcast, catalog.clone(), crate::container::ts::Catalog::mpegts_mut);
	capture.select(1);
	// The first PCR starts the program clock that places SI.
	capture.pcr(0, 0);
	let mut feed = |section: Vec<u8>, fold: super::super::si::Fold| {
		assert_eq!(capture.section(0x0011, section.into(), 10), fold);
		capture.flush(Timestamp::ZERO, true).unwrap();
		catalog
			.snapshot()
			.ext
			.mpegts
			.si
			.get(&0x0011)
			.map(|tables| tables[&0x42].track.clone())
	};

	let track = feed(sdt_actual(0, 0, 0, &[(1, b"One")]), super::super::si::Fold::Kept).expect("the SDT is advertised");
	// A superseded snapshot is stale at once, so the first is read before the next revision.
	let first = newest_si_group(&consumer, &track).await;
	// One unflagged bit flip turns the service name "One" into "Nne" under the source CRC.
	let mut corrupt = sdt_actual(1, 0, 0, &[(1, b"One")]);
	let name = corrupt.len() - 4 - 3;
	corrupt[name] ^= 0x01;
	assert_eq!(
		feed(corrupt, super::super::si::Fold::Corrupt),
		Some(track.clone()),
		"the corrupt revision kept the SDT"
	);
	assert_eq!(
		feed(sdt_actual(2, 0, 0, &[(1, b"Uno")]), super::super::si::Fold::Kept),
		Some(track.clone())
	);
	capture.finish(Timestamp::ZERO).unwrap();
	let last = newest_si_group(&consumer, &track).await;

	assert_eq!((first.0, last.0), (0, 1), "no snapshot for the corrupt revision");
	assert_sdt_lists_only(&first.1[0], 0, 1, b"One");
	assert_sdt_lists_only(&last.1[0], 2, 1, b"Uno");
}

/// A multi-section SDT revision with the selected service's section corrupt does not
/// commit as complete-as-observed when the other section repeats: that would read as
/// the service leaving. The revision commits once the section arrives intact.
#[tokio::test(start_paused = true)]
async fn a_partial_sdt_revision_keeps_the_last_good_snapshot() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut capture =
		crate::container::ts::si::Capture::new(broadcast, catalog.clone(), crate::container::ts::Catalog::mpegts_mut);
	capture.select(1);
	// The first PCR starts the program clock that places SI.
	capture.pcr(0, 0);
	let mut feed = |section: Vec<u8>, fold: super::super::si::Fold| {
		assert_eq!(capture.section(0x0011, section.into(), 10), fold);
		capture.flush(Timestamp::ZERO, true).unwrap();
		catalog
			.snapshot()
			.ext
			.mpegts
			.si
			.get(&0x0011)
			.map(|tables| tables[&0x42].track.clone())
	};

	feed(sdt_actual(0, 0, 1, &[(1, b"One")]), super::super::si::Fold::Kept);
	let track = feed(sdt_actual(0, 1, 1, &[(2, b"Two")]), super::super::si::Fold::Kept).expect("the SDT is advertised");
	// A superseded snapshot is stale at once, so the first is read before the next revision.
	let first = newest_si_group(&consumer, &track).await;
	let mut corrupt = sdt_actual(1, 0, 1, &[(1, b"One")]);
	let name = corrupt.len() - 4 - 3;
	corrupt[name] ^= 0x01;
	assert_eq!(feed(corrupt, super::super::si::Fold::Corrupt), Some(track.clone()));
	assert_eq!(
		feed(sdt_actual(1, 1, 1, &[(2, b"Two")]), super::super::si::Fold::Kept),
		Some(track.clone())
	);
	assert_eq!(
		feed(sdt_actual(1, 1, 1, &[(2, b"Two")]), super::super::si::Fold::Kept),
		Some(track.clone()),
		"the repeated section did not commit the partial revision"
	);
	assert_eq!(
		feed(sdt_actual(1, 0, 1, &[(1, b"Uno")]), super::super::si::Fold::Kept),
		Some(track.clone())
	);
	capture.finish(Timestamp::ZERO).unwrap();
	let last = newest_si_group(&consumer, &track).await;

	assert_eq!((first.0, last.0), (0, 1), "no snapshot for the partial revision");
	assert_sdt_lists_only(&first.1[0], 0, 1, b"One");
	assert_sdt_lists_only(&last.1[0], 1, 1, b"Uno");
}

/// A selection filters EIT schedule actual (0x50..=0x5F) by service, as it does
/// present/following.
#[tokio::test(start_paused = true)]
async fn a_selection_filters_eit_schedule() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut capture =
		crate::container::ts::si::Capture::new(broadcast, catalog.clone(), crate::container::ts::Catalog::mpegts_mut);
	capture.select(1);
	// The first PCR starts the program clock that places SI.
	capture.pcr(0, 0);
	let schedule = |service: u16| {
		let body = [0x00, 0x01, 0x00, 0x02, 0x00, 0x50, service as u8];
		make_long_section(0x50, service, 0, 0, 0, &body)
	};
	for service in [1, 2] {
		assert_eq!(
			capture.section(0x0012, schedule(service).into(), 10),
			super::super::si::Fold::Kept
		);
	}
	capture.finish(Timestamp::ZERO).unwrap();

	let si = catalog.snapshot().ext.mpegts.si.clone();
	assert_eq!(
		read_si_sections(&consumer, &si[&0x0012][&0x50].track).await,
		vec![Bytes::from(schedule(1))],
		"only the selected service's schedule"
	);
}

/// A selected program's reduced SI survives export: the TS parses, and importing it
/// again finds the same single-service SDT and the same EIT.
#[tokio::test(start_paused = true)]
async fn a_selected_programs_si_survives_export() {
	let mut input = crate::container::ts::import::test::two_programs();
	input.extend(two_service_si());
	let mut rig = si_rig_selecting(2);
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let ts = drain_with(
		open_ts(
			crate::source::announced(&rig.consumer).await,
			crate::catalog::CatalogFormat::Hang,
			RECORDING_MAX_AGE,
		)
		.await
		.unwrap(),
	)
	.await;
	assert_packet_aligned(&ts);
	let mut reader = TsPacketReader::new(Cursor::new(ts.as_ref()));
	while reader.read_ts_packet().unwrap().is_some() {}

	let sdt = ts_sections(&ts, 0x0011);
	assert_eq!(sdt.len(), 1, "one SDT actual section");
	assert_sdt_lists_only(&sdt[0], 0, 2, b"Two");
	assert_eq!(
		ts_sections(&ts, 0x0012),
		vec![eit_pf(2, 0), eit_pf(2, 1)],
		"only program 2's EIT"
	);
}

/// The sections `ts` carries on `pid`, each whole in one packet, read off the wire.
fn ts_sections(ts: &[u8], pid: u16) -> Vec<Bytes> {
	ts.chunks(188)
		.filter(|p| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == pid && p[1] & 0x40 != 0)
		.map(|p| {
			let pointer = if p[3] & 0x20 != 0 { 5 + usize::from(p[4]) } else { 4 };
			let start = pointer + 1 + usize::from(p[pointer]);
			let len = 3 + (usize::from(p[start + 1] & 0x0f) << 8 | usize::from(p[start + 2]));
			Bytes::copy_from_slice(&p[start..start + len])
		})
		.collect()
}

/// #2842: SDT other sections from two networks that reuse a transport_stream_id
/// must not collide. The identity reads original_network_id (bytes 8..10) for
/// table_id 0x46, so both survive as separate sub-tables; a revision within one
/// network still replaces in place.
#[tokio::test(start_paused = true)]
async fn sdt_other_networks_do_not_collide() {
	// Same TSID (the extension), different ONID leading the body.
	let net1 = make_long_section(0x46, 7, 0, 0, 0, &[0x00, 0x01, 0xaa]);
	let net2 = make_long_section(0x46, 7, 0, 0, 0, &[0x00, 0x02, 0xbb]);
	let net1v2 = make_long_section(0x46, 7, 1, 0, 0, &[0x00, 0x01, 0xcc]);

	let mut input = si_packet(0x0011, &net1);
	input.extend_from_slice(&si_packet_cc(0x0011, &net2, 1));
	input.extend_from_slice(&si_packet_cc(0x0011, &net1v2, 2));
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	let entry = &si[&0x0011][&0x46];
	assert_eq!(
		read_si_sections(&rig.consumer, &entry.track).await,
		vec![Bytes::from(net1v2), Bytes::from(net2)],
		"both networks survive; the revision replaced only its own network"
	);
}

/// TDT/TOT (0x0014) is proxied as a latest-value slot (#2914): each tick replaces
/// the last, so the newest snapshot is the source's most recent time, never an
/// accumulation of stale ones. The SDT is the positive control proving the
/// pipeline ran.
#[tokio::test(start_paused = true)]
async fn tdt_round_trips_as_latest_value() {
	let tick = |mjd: u8| make_short_section(0x70, &[0xc0, mjd, 0x12, 0x34, 0x56]);
	let sdt = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 4]);

	let mut rig = si_rig();
	let mut input = si_packet(0x0014, &tick(1));
	input.extend_from_slice(&si_packet_cc(0x0014, &tick(1), 1));
	input.extend_from_slice(&si_packet(0x0011, &sdt));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt, 1));
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	// The clock ticks: the new section replaces the old slot.
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0014, &tick(2), 2)[..]), None)
		.unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert!(si.contains_key(&0x0011), "the SDT was captured (control)");
	let entry = si
		.get(&0x0014)
		.and_then(|tables| tables.get(&0x70))
		.expect("a TDT entry");
	assert_eq!(entry.interval, Some(Duration::from_secs(30)), "the TDT/TOT 30s maximum");
	assert_eq!(
		read_si_sections(&rig.consumer, &entry.track).await,
		vec![Bytes::from(tick(2))],
		"the newest snapshot is the latest tick alone"
	);
	// Stamped on the program clock, the PCR at 40 ms: the second tick lands a unit past the first.
	let (start, _) = newest_si_group(&rig.consumer, &entry.track).await;
	assert_eq!(start, 41, "one group per tick, no accumulation");
}

/// A section lost before the cycle wraps commits an observed subset; the next
/// cycle must *converge* to the full set rather than flip-flop between subsets.
/// The repetition fast-path skips sections already active, so without the
/// same-version merge in `commit` the stragglers would replace the subset instead
/// of completing it, oscillating forever.
#[tokio::test(start_paused = true)]
async fn lost_dense_section_recovers_on_the_next_cycle() {
	let sdt = |number: u8, fill: u8| make_long_section(0x42, 1, 0, number, 2, &[fill; 4]);
	let s0 = sdt(0, 0xa0);
	let s1 = sdt(1, 0xa1);
	let s2 = sdt(2, 0xa2);

	// Cycle 1 loses section 1; the repeat of section 0 wraps and commits {0, 2}.
	let mut input = si_packet(0x0011, &s0);
	input.extend_from_slice(&si_packet_cc(0x0011, &s2, 1));
	input.extend_from_slice(&si_packet_cc(0x0011, &s0, 2));
	// Cycle 2 supplies section 1; sections 0 and 2 short-circuit as repetitions,
	// so the wrap carries only the straggler, which must merge, not replace.
	input.extend_from_slice(&si_packet_cc(0x0011, &s1, 3));
	input.extend_from_slice(&si_packet_cc(0x0011, &s1, 4));
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert_eq!(
		read_si_sections(&rig.consumer, &si[&0x0011][&0x42].track).await,
		vec![Bytes::from(s0), Bytes::from(s1), Bytes::from(s2)],
		"the lost section joined the committed generation instead of replacing it"
	);
}

/// A catalog update that keeps the `(PID, table_id)` key but repoints it at a new
/// track (a restarted publisher) must rebuild the subscription: staying attached
/// to the old track would repeat its stale sections forever.
#[tokio::test(start_paused = true)]
async fn repointed_si_entry_resubscribes() {
	let sdt_a = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8]);
	let sdt_b = make_long_section(0x42, 1, 1, 0, 0, &[0xbb; 8]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let mut track_a = broadcast.create_track("a.si", timed()).unwrap();
	write_si(&mut track_a, Bytes::from(sdt_a.clone()));
	let mut track_b = broadcast.create_track("b.si", timed()).unwrap();
	write_si(&mut track_b, Bytes::from(sdt_b.clone()));

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		guard.video.renditions.insert(name.clone(), cfg);
		guard.ext.mpegts.si.entry(0x0011).or_default().insert(
			0x42,
			tscat::SiEntry {
				track: "a.si".to_string(),
				interval: Some(Duration::from_secs(2)),
				..Default::default()
			},
		);
	}

	let mut producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 64));
	let write_key = |producer: &mut Producer<HangWire>, sec: u64| {
		producer
			.write(Frame {
				decode: None,
				// A minute in, so a frame can go out the whole recording delay ahead of it.
				timestamp: Timestamp::from_micros((60 + sec) * 1_000_000).unwrap(),
				duration: None,
				payload: length_prefixed(&[&idr]),
				keyframe: true,
			})
			.unwrap();
		producer.cut(None).unwrap();
	};

	// Writes both GOPs up front and only then reads, so it needs a replay window:
	// the real-time default would take the live edge and skip the first.
	let mut exporter = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap();
	let mut before = BytesMut::new();
	write_key(&mut producer, 0);
	write_key(&mut producer, 1);
	for frame in drain_frames(&mut exporter).await {
		before.extend_from_slice(&frame.payload);
	}

	// Repoint the entry at the replacement track.
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.si
		.get_mut(&0x0011)
		.unwrap()
		.insert(
			0x42,
			tscat::SiEntry {
				track: "b.si".to_string(),
				interval: Some(Duration::from_secs(2)),
				..Default::default()
			},
		);

	// The repointed entry resubscribes through the origin, whose driver mints and
	// splices the new track between polls: give it the scheduler before the frames
	// that should carry the new sections, or the exporter drains them all first.
	let mut after = BytesMut::new();
	write_key(&mut producer, 2);
	let frame = kio::clock::timeout(DRAIN, exporter.next())
		.await
		.expect("a frame after the switch")
		.unwrap()
		.unwrap();
	after.extend_from_slice(&frame.payload);
	for _ in 0..100 {
		tokio::task::yield_now().await;
	}
	write_key(&mut producer, 3);
	write_key(&mut producer, 4);
	let _finished = producer.finish().unwrap();
	while let Ok(res) = kio::clock::timeout(DRAIN, exporter.next()).await {
		let Some(frame) = res.unwrap() else { break };
		after.extend_from_slice(&frame.payload);
	}

	let contains = |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);
	assert!(
		contains(&before, &sdt_a),
		"the original track's SDT was emitted (control)"
	);
	assert!(
		contains(&after, &sdt_b),
		"the replacement track's SDT is emitted after the repoint"
	);
}

/// A broadcast with one avc1 video track and one SI entry, for driving SI emission
/// frame by frame: `media(millis, pid)` writes one video frame and reports how
/// many packets of `pid` ride the output it produced.
struct SiCadenceRig {
	started: bool,
	producer: Producer<HangWire>,
	si_track: moq_net::track::Producer,
	exporter: Export<crate::catalog::Consumer<tscat::Ext>>,
	catalog: crate::catalog::Producer<tscat::Ext>,
	/// Held so the SI track stays routable.
	_broadcast: moq_net::broadcast::Producer,
}

async fn si_cadence_rig((pid, table_id): (u16, u8), interval: Duration, info: moq_net::track::Info) -> SiCadenceRig {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let si_name = format!("{pid:#06x}-{table_id:#04x}.si");
	let si_track = broadcast.create_track(si_name.as_str(), info).unwrap();

	let avcc = crate::codec::h264::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		guard.video.renditions.insert(name, cfg);
		guard.ext.mpegts.si.entry(pid).or_default().insert(
			table_id,
			tscat::SiEntry {
				track: si_name,
				interval: Some(interval),
				..Default::default()
			},
		);
	}

	let producer = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	let exporter = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		std::time::Duration::ZERO,
	)
	.await
	.unwrap();
	SiCadenceRig {
		started: false,
		producer,
		si_track,
		exporter,
		catalog,
		_broadcast: broadcast,
	}
}

impl SiCadenceRig {
	async fn media_frames(&mut self, millis: u64) -> Vec<Frame> {
		// Reordered pictures stay in one group; a newer group going backwards is a rewind.
		let mut nal = vec![if self.started { 0x41u8 } else { 0x65u8 }];
		nal.extend(std::iter::repeat_n(0xAB, 64));
		self.producer
			.write(Frame {
				timestamp: Timestamp::from_millis(millis).unwrap(),
				decode: None,
				duration: None,
				payload: length_prefixed(&[&nal]),
				keyframe: !self.started,
			})
			.unwrap();
		self.started = true;

		let frames = drain_frames(&mut self.exporter).await;
		for frame in &frames {
			assert_packet_aligned(&frame.payload);
		}
		frames
	}

	async fn media(&mut self, millis: u64, pid: u16) -> usize {
		count_pid(&self.media_frames(millis).await, pid)
	}
}

#[tokio::test(start_paused = true)]
async fn automatic_media_pid_skips_si() {
	let mut rig = si_cadence_rig((0x1001, 0x42), Duration::from_secs(2), timed()).await;
	write_si(
		&mut rig.si_track,
		Bytes::from(make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8])),
	);
	rig.media_frames(0).await;
	let frames = rig.media_frames(1000).await;
	assert!(count_pid(&frames, 0x1001) > 0);
	assert!(count_pid(&frames, 0x1002) > 0);
}

/// An unchanged snapshot repeats on the absolute media-time grid, like the PSI, so
/// exporters that started at different moments repeat it at the same instants. A
/// revision still goes out on its floor between grid slots.
#[tokio::test(start_paused = true)]
async fn si_repeats_ride_the_media_grid() {
	let sdt_v1 = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8]);
	let sdt_v2 = make_long_section(0x42, 1, 1, 0, 0, &[0xbb; 8]);
	// A 4s limit, so the repeats go out every 2s.
	let mut rig = si_cadence_rig((0x0011, 0x42), Duration::from_secs(4), timed()).await;

	// The lead emission lands wherever this exporter joined.
	write_si(&mut rig.si_track, Bytes::from(sdt_v1));
	assert_eq!(rig.media(1_500, 0x0011).await, 0, "the first frame stays buffered");
	assert_eq!(
		rig.media(1_900, 0x0011).await,
		1,
		"the next frame lets the lead emission out"
	);
	// The 2s boundary is 0.5s after the lead: the grid, not a floor from the join.
	assert_eq!(rig.media(2_000, 0x0011).await, 1, "the repeat rides the 2s frame");
	assert_eq!(rig.media(2_500, 0x0011).await, 0, "and only that one");

	// A revision lands mid-slot: it waits only for the 1s revision floor.
	write_si(&mut rig.si_track, Bytes::from(sdt_v2));
	assert_eq!(rig.media(2_900, 0x0011).await, 0, "within the floor of the repeat");
	assert_eq!(
		rig.media(3_000, 0x0011).await,
		1,
		"the revision rides the frame where its floor lapses"
	);
	assert_eq!(rig.media(3_500, 0x0011).await, 0, "and only that one");

	// Repeats stay on the grid after it.
	assert_eq!(rig.media(4_000, 0x0011).await, 1, "the 4s repeat");
	assert_eq!(rig.media(5_000, 0x0011).await, 0, "nothing until the next grid slot");
	assert_eq!(rig.media(5_900, 0x0011).await, 0, "nothing between grid slots");
	assert_eq!(rig.media(6_000, 0x0011).await, 1, "the 6s repeat");
	assert_eq!(rig.media(6_100, 0x0011).await, 0, "and only that one");
}

/// A clock table (TDT/TOT) never repeats an unchanged snapshot: a repeat re-asserts
/// a time already sent and steps a receiver backwards (#2934). Every new value is a
/// revision, so it still goes out promptly.
#[tokio::test(start_paused = true)]
async fn si_clock_tables_do_not_repeat_unchanged() {
	let tick = |mjd: u8| make_short_section(0x70, &[0xc0, mjd, 0x12, 0x34, 0x56]);
	let mut rig = si_cadence_rig((0x0014, 0x70), Duration::from_secs(2), timed()).await;

	write_si(&mut rig.si_track, Bytes::from(tick(1)));
	assert_eq!(rig.media(0, 0x0014).await, 0, "the first frame stays buffered");
	assert_eq!(
		rig.media(1_000, 0x0014).await,
		1,
		"the next frame lets the lead emission out"
	);
	let mut repeats = 0;
	for millis in (2_000..=9_000).step_by(1_000) {
		repeats += rig.media(millis, 0x0014).await;
	}
	assert_eq!(repeats, 0, "an unchanged time is never re-sent");

	write_si(&mut rig.si_track, Bytes::from(tick(2)));
	assert_eq!(rig.media(10_000, 0x0014).await, 1, "the new time rides the next frame");
	assert_eq!(rig.media(11_000, 0x0014).await, 0, "and only that one");
}

/// Several complete snapshots can arrive before the media they describe. Reading one
/// revision ahead preserves each stamped slot without replacing an earlier one with a
/// future clock value, and a stamp between grid boundaries rounds up rather than down.
#[tokio::test(start_paused = true)]
async fn clock_revisions_wait_for_their_stamped_grid_slots() {
	for table_id in [0x70, 0x73] {
		let section = |value| make_short_section(table_id, &[value; 5]);
		let mut rig = si_cadence_rig((0x0014, table_id), Duration::from_secs(30), timed()).await;
		write_si(&mut rig.si_track, Bytes::from(section(0)));
		rig.media(0, 0x0014).await;
		assert_eq!(rig.media(1_000, 0x0014).await, 1);
		for (millis, value) in [(2_501, 1), (3_500, 2)] {
			rig.si_track
				.write_frame(moq_net::frame::Frame::new(
					Timestamp::from_millis(millis).unwrap(),
					Bytes::from(section(value)),
				))
				.unwrap();
			assert!(
				drain_frames(&mut rig.exporter).await.is_empty(),
				"SI alone cannot advance media"
			);
		}
		for millis in [1_500, 2_500, 2_999] {
			assert_eq!(rig.media(millis, 0x0014).await, 0, "future revision at {millis}");
		}
		for (millis, value) in [(3_000, 1), (4_000, 2)] {
			let mut frames = rig.media_frames(millis).await;
			// A 1ms media step need not close a 25ms PCR slice. Collect that slice
			// independently of which read returns it. SI rides the media PES, whose
			// delivery precedes its decode time.
			frames.extend(rig.media_frames(millis + 40).await);
			assert_eq!(count_pid(&frames, 0x0014), 1, "revision at {millis}");
			assert!(
				frames
					.iter()
					.any(|frame| frame.payload.windows(section(value).len()).any(|w| w == section(value)))
			);
		}
		assert_eq!(rig.media(5_000, 0x0014).await, 0, "unchanged clocks never repeat");
		// End of stream cannot move a future clock value ahead of its media position,
		// or repeat the value already emitted at 4s.
		rig.si_track
			.write_frame(moq_net::frame::Frame::new(
				Timestamp::from_millis(6_500).unwrap(),
				Bytes::from(section(3)),
			))
			.unwrap();
		let _finished = rig.producer.finish().unwrap();
		let _si_track = rig.si_track.finish().unwrap();
		rig.catalog.finish().unwrap();
		assert_eq!(count_pid(&drain_frames(&mut rig.exporter).await, 0x0014), 0);
	}
}

#[tokio::test(start_paused = true)]
async fn final_clock_revision_uses_media_time_at_the_last_output_slot() {
	// Audio decodes after the final picture's DTS but presents before its PTS.
	let stamp = Timestamp::from_millis(61_120).unwrap();
	let last_slot = final_clock_slot(1090, stamp).await;
	assert!(last_slot < stamp, "last slot {last_slot:?}, final PTS {stamp:?}");
}

#[tokio::test(start_paused = true)]
async fn final_clock_revision_is_due_when_audio_outlasts_video() {
	// The clock update falls between the final picture at 1120 ms and audio at 1300 ms.
	final_clock_slot(1300, Timestamp::from_millis(61_250).unwrap()).await;
}

async fn final_clock_slot(audio_ms: u64, stamp: Timestamp) -> Timestamp {
	let mut rig = si_cadence_rig((0x14, 0x70), Duration::ZERO, timed()).await;
	rig.catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.values_mut()
		.next()
		.unwrap()
		.reorder = Some(2);
	let mut audio = aac_rendition(&mut rig._broadcast, &mut rig.catalog, "audio");
	write_aac(&mut audio, audio_ms);
	let _audio = audio.finish().unwrap();
	for (index, millis) in [1000, 1160, 1080, 1040, 1120].into_iter().enumerate() {
		let keyframe = index == 0;
		rig.producer
			.write(Frame {
				timestamp: Timestamp::from_millis(60_000 + millis).unwrap(),
				decode: None,
				duration: None,
				keyframe,
				payload: length_prefixed(&[&[if keyframe { 0x65 } else { 0x41 }, 0xab, 0xcd]]),
			})
			.unwrap();
	}
	let _finished = rig.producer.finish().unwrap();
	let frames = drain_frames(&mut rig.exporter).await;
	let last_slot = frames.last().unwrap().timestamp;
	rig.si_track
		.write_frame(moq_net::frame::Frame::new(
			stamp,
			Bytes::from(make_short_section(0x70, &[0xc0, 1, 0x12, 0x34, 0x56])),
		))
		.unwrap();
	let _si = rig.si_track.finish().unwrap();
	rig.catalog.finish().unwrap();
	let tail = drain_frames(&mut rig.exporter).await;
	assert_eq!(count_pid(&tail, 0x14), 1);
	assert_eq!(tail[0].timestamp, last_slot);
	last_slot
}

/// A whole burst arrives without polling between writes. The contract: every clock revision
/// that stays within the export's delay and the publisher's max age reaches its stamped slot,
/// and a superseded revision outside either bound may be skipped. With a budget longer than
/// the burst, both subscriptions keep later revisions while holding the first. Controls below
/// the burst's span pin which superseded revisions each bound skips today: neither an
/// unlimited publisher nor a generous reader overrides the other, and the newest always lands.
#[tokio::test(start_paused = true)]
async fn queued_clock_revisions_follow_the_exporters_freshness_budgets() {
	for table_id in [0x70, 0x73] {
		for (max_age, delay, omitted) in [
			// The delay sheds none that landed since the export joined: only the track's max age does.
			(None, Duration::ZERO, 0),
			(None, Duration::from_millis(500), 0),
			(None, Duration::from_secs(6), 0),
			(Some(Duration::from_secs(6)), Duration::from_secs(6), 0),
			(Some(Duration::from_millis(500)), Duration::from_secs(6), 1),
		] {
			let section = |value| make_short_section(table_id, &[value; 5]);
			let mut rig = si_cadence_rig(
				(0x0014, table_id),
				Duration::from_secs(30),
				super::super::si::track_info(max_age),
			)
			.await;
			rig.catalog
				.modify(None)
				.unwrap()
				.video
				.renditions
				.values_mut()
				.next()
				.unwrap()
				.reorder = Some(0);
			rig.exporter = open_ts(
				crate::source::announced(&rig._broadcast.consume()).await,
				crate::catalog::CatalogFormat::Hang,
				delay,
			)
			.await
			.unwrap()
			.with_replay();
			write_si(&mut rig.si_track, section(0));
			let mut joining = open_ts(
				crate::source::announced(&rig._broadcast.consume()).await,
				crate::catalog::CatalogFormat::Hang,
				delay,
			)
			.await
			.unwrap()
			.with_replay();
			let (mut initial, mut initial_b) = tokio::join!(rig.media_frames(0), drain_frames(&mut joining));
			let (a, b) = tokio::join!(rig.media_frames(1_000), drain_frames(&mut joining));
			initial.extend(a);
			initial_b.extend(b);
			assert_eq!(count_pid(&initial, 0x0014), 1, "the running export acquired SI");
			assert_eq!(count_pid(&initial_b, 0x0014), 1, "the joining export acquired SI");

			for (millis, value) in [(2_501, 1), (3_500, 2), (4_501, 3)] {
				rig.si_track
					.write_frame(moq_net::frame::Frame::new(
						Timestamp::from_millis(millis).unwrap(),
						section(value),
					))
					.unwrap();
			}
			let (mut a, mut b) = (Vec::new(), Vec::new());
			for millis in (1_040..=5_520).step_by(40) {
				let (next_a, next_b) = tokio::join!(rig.media_frames(millis), drain_frames(&mut joining));
				a.extend(next_a);
				b.extend(next_b);
			}
			for (leg, frames) in [("running", a), ("joining", b)] {
				let emitted: Vec<_> = frames
					.iter()
					.flat_map(|frame| {
						// SI leads the PES it describes. Video's send-ahead can put that PES
						// on an earlier PCR slice, so check its media slot from the wire's PTS.
						let pts = video_pes_timing(&frame.payload).first().map(|(pts, _)| *pts);
						ts_sections(&frame.payload, 0x0014)
							.into_iter()
							.map(move |section| (pts.expect("SI must lead a media PES"), section))
					})
					.collect();
				let mut expected = vec![
					(3 * 90_000, Bytes::from(section(1))),
					(4 * 90_000, Bytes::from(section(2))),
					(5 * 90_000, Bytes::from(section(3))),
				];
				expected.drain(..omitted);
				assert_eq!(
					emitted, expected,
					"{leg}, table={table_id:#x}, delay={delay:?}, max_age={max_age:?}"
				);
			}
		}
	}
}

/// A reordered (B-frame) timestamp below the emission anchor earns no credit:
/// `si_due` saturates elapsed time, so a revision arriving there is deferred, the
/// anchor never moves backwards, and neither revisions nor repeats can fire early
/// off the reorder span.
#[tokio::test(start_paused = true)]
async fn si_reordered_frames_earn_no_emission_credit() {
	let section = |version: u8| make_long_section(0x42, 1, version, 0, 0, &[version; 8]);
	let mut rig = si_cadence_rig((0x0011, 0x42), Duration::from_secs(10), timed()).await;

	write_si(&mut rig.si_track, Bytes::from(section(0)));
	assert_eq!(rig.media(1_000, 0x0011).await, 0, "the first frame stays buffered");

	write_si(&mut rig.si_track, Bytes::from(section(1)));
	assert_eq!(
		rig.media(2_500, 0x0011).await,
		2,
		"the lead emission and the revision riding the 2.5s frame"
	);

	// The next revision arrives on a frame stepping back behind the 2.5s anchor,
	// like a B-frame emitted in decode order: no elapsed time, no emission.
	write_si(&mut rig.si_track, Bytes::from(section(2)));
	assert_eq!(rig.media(2_400, 0x0011).await, 0, "a reordered frame earns no credit");

	// The floor measures from the 2.5s anchor: not due at 3.4s, due at 3.5s. Since the reorder,
	// each frame waits for one read past its reorder span before its DTS is known, so count
	// across the reads that let each frame out.
	let early = rig.media(3_400, 0x0011).await + rig.media(3_500, 0x0011).await + rig.media(3_600, 0x0011).await;
	assert_eq!(early, 0, "not due within the floor");
	let floor = rig.media(3_700, 0x0011).await + rig.media(3_800, 0x0011).await;
	assert_eq!(floor, 1, "the deferred revision rides the frame at the floor");
	let later = rig.media(3_900, 0x0011).await + rig.media(4_000, 0x0011).await;
	assert_eq!(later, 0, "and only that one");
	assert_eq!(rig.exporter.discontinuity(), 0, "B-frame reordering is not a rewind");
}

/// The emission anchor never moves backwards, even where a zero-interval entry
/// emits on a reordered (B-frame) timestamp below it: a catalog update can raise
/// the interval afterwards, and a regressed anchor would then sit in an earlier
/// grid slot and repeat early. (Non-zero intervals cannot regress the anchor on
/// their own, since only a timestamp past it is due; the zero-to-nonzero
/// transition is the one reachable path.)
#[tokio::test(start_paused = true)]
async fn si_anchor_survives_a_zero_interval_reorder() {
	let section = |version: u8| make_long_section(0x42, 1, version, 0, 0, &[version; 8]);
	// Zero interval: the table rides every frame, whatever its timestamp.
	let mut rig = si_cadence_rig((0x0011, 0x42), Duration::ZERO, timed()).await;

	write_si(&mut rig.si_track, Bytes::from(section(0)));
	assert_eq!(rig.media(1_000, 0x0011).await, 0, "the first frame stays buffered");
	assert_eq!(
		rig.media(3_000, 0x0011).await,
		2,
		"the 1s emission, and the anchor advancing to 3s"
	);
	// A reordered frame steps back behind the anchor, into the previous 1s slot;
	// zero interval still emits. It waits for a read past its reorder span, which lets it out.
	assert_eq!(rig.media(2_900, 0x0011).await, 0, "the reordered frame waits");
	let reordered = rig.media(3_100, 0x0011).await;

	// The catalog raises the interval to 2s, a 1s repeat. The grid slot must be the 3s
	// anchor's, not the reordered 2.9s emission's.
	rig.catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.si
		.get_mut(&0x0011)
		.unwrap()
		.get_mut(&0x42)
		.unwrap()
		.interval = Some(Duration::from_secs(2));
	// The decode clock catches up on the reorder over the next frames, so count the
	// emissions across them rather than per frame.
	let held = reordered + rig.media(3_400, 0x0011).await + rig.media(3_900, 0x0011).await;
	assert_eq!(held, 1, "only the reordered emission, still in the anchor's slot");
	let due = rig.media(4_000, 0x0011).await
		+ rig.media(4_100, 0x0011).await
		+ rig.media(4_200, 0x0011).await
		+ rig.media(4_300, 0x0011).await;
	assert_eq!(due, 1, "the 4s table, once");
	assert_eq!(rig.exporter.discontinuity(), 0, "B-frame reordering is not a rewind");
}

/// A publisher revising its snapshot before every frame must not drive the mux at
/// that rate: revisions coalesce onto the revision floor, newest snapshot wins.
/// The import side debounces its own cuts, but export consumes any catalog-named
/// snapshot track, so the bound has to hold here too.
#[tokio::test(start_paused = true)]
async fn si_rapid_revisions_are_rate_bounded() {
	for (pid, table_id) in [(0x0011, 0x42), (0x0014, 0x70), (0x0014, 0x73)] {
		let section = |version: u8| {
			if table_id == 0x42 {
				make_long_section(table_id, 1, version, 0, 0, &[version; 8])
			} else {
				make_short_section(table_id, &[version; 5])
			}
		};
		let mut rig = si_cadence_rig((pid, table_id), Duration::from_secs(30), timed()).await;

		let mut emitted = 0;
		for i in 0..13u8 {
			write_si(&mut rig.si_track, Bytes::from(section(i)));
			let frames = rig.media_frames(u64::from(i) * 250).await;
			let count = count_pid(&frames, pid);
			emitted += count;
			if i == 4 {
				// The 1s floor lapses here, and the emission carries the newest revision.
				assert_eq!(count, 1, "the 1s emission");
				let needle = section(4);
				assert!(
					frames
						.iter()
						.any(|f| f.payload.windows(needle.len()).any(|w| w == needle)),
					"the floored emission carries the newest revision"
				);
			}
		}
		emitted += rig.media(3_250, pid).await;
		assert_eq!(emitted, 4, "lead plus one per second, not one per revision");
	}
}

/// A contiguous commit replaces even a same-version active generation: versions
/// are five bits, so a reception gap can bring the same value back with fewer
/// sections, and merging would resurrect the removed one forever.
#[tokio::test(start_paused = true)]
async fn contiguous_same_version_commit_replaces_stale_sections() {
	let sdt = |number: u8, last: u8, fill: u8| make_long_section(0x42, 1, 0, number, last, &[fill; 4]);

	// Three sections at v0, committed contiguously.
	let mut input = si_packet(0x0011, &sdt(0, 2, 0xa0));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt(1, 2, 0xa1), 1));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt(2, 2, 0xa2), 2));
	// After a gap the table comes back at v0 again (wrapped), now two sections.
	let b0 = sdt(0, 1, 0xb0);
	let b1 = sdt(1, 1, 0xb1);
	input.extend_from_slice(&si_packet_cc(0x0011, &b0, 3));
	input.extend_from_slice(&si_packet_cc(0x0011, &b1, 4));
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert_eq!(
		read_si_sections(&rig.consumer, &si[&0x0011][&0x42].track).await,
		vec![Bytes::from(b0), Bytes::from(b1)],
		"the complete new generation retired the stale third section"
	);
}
