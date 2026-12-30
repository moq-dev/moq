use super::*;

/// A keyframe decoding past the handoff can lead its tables before the last old-keyed
/// audio is due. Only a later copy, once those slots are laid, can change the rate.
#[tokio::test(start_paused = true)]
async fn a_keyframe_sent_ahead_keeps_the_old_audio_rate() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let video = export.program.names.get("video").unwrap().clone();
	let unit = PesUnit {
		pid: export.program.tracks[&video].pid,
		is_video: true,
		keyframe: true,
		timestamp: Timestamp::ZERO,
		dts: None,
		stream_id: None,
	};
	let rate = Some(2_000_000);
	export.program.mux_rate = rate;
	export.program.handoff = RateHandoff::Draining {
		from: schedule::slot(Duration::from_millis(1_225)),
	};
	for (send, decode, expected) in [(800, 1300, None), (1300, 1800, rate)] {
		export.program.schedule.clear();
		let index = schedule::slot(Duration::from_millis(send));
		export.program.schedule.skip_empty(index).unwrap();
		export.program.psi_due = true;
		export
			.push_unit(
				&video,
				&unit,
				Timestamp::from_millis(decode).unwrap(),
				adaptation_packet(unit.pid, None).to_vec(),
				Vec::new(),
				Vec::new(),
			)
			.unwrap();
		while export.program.schedule.advance(None, false).unwrap().is_some() {}
		assert_eq!(export.program.schedule.rate(), expected, "keyframe at {send} ms");
	}
}

/// The audio floor gives an AAC frame's PES as many packets as the export writes it in, the first
/// carrying the random access flag of a frame that starts a group, including any repeated PCE.
#[test]
fn the_audio_floor_fits_a_keyframes_packets() {
	let mut plain = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 24_000, 2);
	plain.description = Some(Bytes::from_static(&[0x13, 0x10]));
	let mut with_pce = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 4);
	// ffmpeg's quad AudioSpecificConfig: channelConfiguration=0 with an explicit PCE.
	with_pce.description = Some(Bytes::from_static(&[
		0x11, 0x80, 0x04, 0xC4, 0x04, 0x00, 0x21, 0x10, 0x0C, 0x4C, 0x61, 0x76, 0x63, 0x36, 0x33, 0x2E, 0x31, 0x2E,
		0x31, 0x30, 0x31, 0x56, 0xE5, 0x00,
	]));
	for (config, per_slot) in [(plain, 1u64), (with_pce, 2u64)] {
		let mut catalog = Catalog::<catalog::Ext>::default();
		catalog.audio.renditions.insert("audio".into(), config.clone());
		let kind = audio_kind(&config, "audio").unwrap();
		let floor = AudioFloor::new(0, &catalog, &mut Names::default());
		for frame in 1..1_000 {
			let unit = PesUnit {
				pid: 0x100,
				is_video: false,
				keyframe: true,
				timestamp: Timestamp::ZERO,
				dts: None,
				stream_id: None,
			};
			let sample = Frame {
				timestamp: Timestamp::ZERO,
				decode: None,
				payload: Bytes::from(vec![0; frame]),
				keyframe: true,
				duration: None,
			};
			let payload = es_payload(&kind, None, &sample, true).unwrap().unwrap();
			let mut out = Vec::new();
			pes_packets(&mut out, &unit, &payload, false).unwrap();
			// Each slot spans `per_slot` frames, beside a clock and tables.
			let packets = (out.len() / kodecs_mpegts::packet::PACKET_SIZE) as u64 * per_slot + 3;
			assert!(
				floor.rate(|_| frame as u64) >= packets * schedule::PACKET,
				"a {frame}-byte frame ({} framed) takes {packets} packets",
				payload.len()
			);
		}
	}
}

/// A new subscription to an in-band track, which a return mid-group reads on from, has yet to read
/// the size: until it does, the track keeps the bound it had.
#[tokio::test(start_paused = true)]
async fn a_new_source_keeps_the_resolved_bound() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = crate::source::announced(&broadcast.consume()).await;
	let mut timing = super::Timing::default();
	let mut configure = |config: &hang::catalog::VideoConfig| {
		let delay = super::subscribed(std::time::Duration::ZERO);
		let source = super::ExportSource::for_video(&source, "video", config, delay);
		timing.configure(config, &source.unwrap().unwrap(), "video").unwrap();
		timing.catalog.level_reorder
	};

	let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		profile: 0x64,
		constraints: 0,
		level: 0x1e,
		in_band: true,
	});
	(config.coded_width, config.coded_height) = (Some(720), Some(480));
	assert_eq!(configure(&config), Some(6), "level 3.0 holds six pictures of this size");
	(config.coded_width, config.coded_height) = (None, None);
	assert_eq!(configure(&config), Some(6));
}

/// The PIDs before the tables follow the renditions' names, however many snapshots listed them.
#[tokio::test(start_paused = true)]
async fn pids_do_not_follow_the_order_renditions_were_listed() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let _catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let source = crate::source::announced(&broadcast.consume()).await;
	let mut export = super::super::export_test::open_export(source, Duration::ZERO)
		.await
		.unwrap();
	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	config.description = Some(Bytes::from_static(&[0x11, 0x90]));
	let mut catalog = Catalog::default();
	for name in ["b", "a"] {
		catalog.audio.renditions.insert(name.into(), config.clone());
		export.update_catalog(catalog.clone()).unwrap();
	}
	let pid = |name| export.program.tracks[export.program.names.get(name).unwrap()].pid;
	assert_eq!((pid("a"), pid("b")), (FIRST_ES_PID, FIRST_ES_PID + 1));
}

/// Every frame read under an avcC shares one parse of it.
#[tokio::test(start_paused = true)]
async fn a_codec_config_is_parsed_once() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let video = export.program.names.get("video").unwrap().clone();
	let track = export.program.tracks.get_mut(&video).unwrap();
	let read = track.record.clone().expect("a frame was read");
	let next = track.record(StreamType::H264).unwrap().unwrap();
	assert!(
		Arc::ptr_eq(&read, &next),
		"the next frame parsed the codec config again"
	);
}

/// Run `export` to its end, and return each frame.
async fn finish<S: Stream>(export: &mut Export<S>) -> crate::Result<Vec<Frame>>
where
	S::Ext: catalog::Catalog,
{
	let mut frames = Vec::new();
	loop {
		let next = kio::clock::timeout(Duration::from_secs(600), export.next()).await;
		match next.expect("the export ends")? {
			Some(frame) => frames.push(frame),
			None => return Ok(frames),
		}
	}
}

/// `data`, a transport stream, imported whole and exported `delay` behind at `rate`.
async fn reexport(data: &[u8], delay: Duration, rate: Option<u64>) -> crate::Result<Vec<Frame>> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let config = crate::catalog::Config::default();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		config.with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default()),
	)?;
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	let source = crate::source::announced(&consumer).await;
	import.decode_at(data, None)?;
	let _finished = import.finish()?;
	catalog.finish()?;
	let export = super::super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, delay);
	let mut export = export.await?.with_replay();
	if let Some(rate) = rate {
		export = export.with_mux_rate(rate)?;
	}
	finish(&mut export).await
}

/// Ordinary streams export to the bytes they did before the schedule bounded what a publisher
/// declares: recorded from it, so only a change meant to alter the output may alter these.
#[tokio::test(start_paused = true)]
async fn ordinary_output_is_unchanged() {
	const CBR: &[u8] = include_bytes!("../test_data/bbb5s_cbr.ts");
	const KYRION: &[u8] = include_bytes!("../test_data/kyrion_mpeg2av_ac3.ts");
	const AC3: &[u8] = include_bytes!("../test_data/ffmpeg_ac3.ts");
	for (name, data, rate, expected) in [
		("cbr", CBR, None, (358328, 0x858eece6b5e5be6a)),
		("cbr", CBR, Some(0), (219396, 0x8251b37cf2625e57)),
		("cbr", CBR, Some(5_000_000), (3890848, 0x8e83b0197efd92c0)),
		("kyrion", KYRION, None, (744104, 0x126b7f222010b106)),
		("kyrion", KYRION, Some(30_000_000), (8718688, 0x46d106e5606df313)),
		("ac3", AC3, None, (91180, 0xd1ba73837153e6aa)),
		("ac3", AC3, Some(1_000_000), (503276, 0xadc40c8378fa9f64)),
	] {
		let frames = reexport(data, Duration::from_secs(60), rate).await.unwrap();
		// FNV-1a.
		let (mut len, mut hash) = (0, 0xcbf2_9ce4_8422_2325_u64);
		for frame in frames {
			len += frame.payload.len();
			for &byte in &frame.payload {
				hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
			}
		}
		assert_eq!((len, hash), expected, "{name} at {rate:?}: ({len}, {hash:#018x})");
	}
}

/// The slots a publisher's timestamps settle are laid as they are read, not queued.
#[tokio::test(start_paused = true)]
async fn a_tail_is_laid_as_it_is_read() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let start = nanos(export.program.last_output.unwrap());
	for secs in [1, 20, 13 * 3_600] {
		let at = duration(start) + Duration::from_secs(secs);
		let decode = at + Duration::from_millis(900);
		let mut packet = NULL_PACKET.to_vec();
		packet[1..3].copy_from_slice(&[0x41, 0x23]);
		let schedule = &mut export.program.schedule;
		schedule
			.push(schedule::Unit::placed(wire(0x123), at, decode, packet))
			.unwrap();
	}
	export.program.queue.clear();
	export.lay(None).unwrap();
	let mut slots = 0;
	while !export.program.queue.is_empty() {
		assert!(export.program.queue.len() <= LAID);
		export.program.queue.pop_front();
		slots += 1;
		export.relay().unwrap();
	}
	assert!(export.program.schedule.is_empty(), "the whole tail is laid");
	assert!((3 * 36..5_000).contains(&slots), "{slots} slots");
}

/// A multiplex under two packets a slot pads to two, the clock's and one for the media, so an
/// export at the slowest rate a catalog or caller may give ends with all its media out.
#[tokio::test(start_paused = true)]
async fn the_slowest_multiplex_still_carries_its_media() {
	assert_eq!(padded(1), 2 * schedule::PACKET);
	assert_eq!(padded(10 * schedule::PACKET), 11 * schedule::PACKET);

	const OPUS: &[u8] = include_bytes!("../test_data/ffmpeg_opus.ts");
	let frames = reexport(OPUS, Duration::from_secs(60), Some(schedule::PACKET + 1)).await;
	let frames = frames.unwrap();
	let packets = |payload: &Bytes| payload.len() / kodecs_mpegts::packet::PACKET_SIZE;
	let sent: usize = frames.iter().map(|frame| packets(&frame.payload)).sum();
	assert!(sent < 10_000, "{sent} packets");
}

/// Video under an HRD of `bit_rate`, its CPB a second of it, at level 5.1.
fn timed(bit_rate: u64) -> Timing {
	let codec = hang::catalog::H264 {
		profile: 0x64,
		constraints: 0,
		level: 51,
		in_band: true,
	};
	Timing {
		level: Some(video_level(&hang::catalog::VideoConfig::new(codec), "video")),
		hrd: Some(Hrd {
			bit_rate,
			cpb_size: bit_rate,
		}),
		..Default::default()
	}
}

/// A padded output keeps to the HRD a stream declares while it carries the stream, and to the
/// level's buffers once it cannot: a rate too slow for two packets a slot, or pictures past what it
/// passes on. An unpadded output paces nothing at Rx, so it keeps to it regardless.
#[test]
fn an_hrd_too_slow_for_its_stream_gives_way_to_the_level() {
	const SECOND: u128 = 1_000_000_000;
	let level = Timing { hrd: None, ..timed(0) };
	for slow in [1, 64, 60_000, 2 * schedule::PACKET * 1_000 / 1_200 - 1] {
		let timing = timed(slow);
		assert_eq!(timing.buffer(true), level.buffer(true), "{slow} b/s");
		assert_eq!(timing.buffer_delay(), None, "{slow} b/s asks for no delay");
		assert_ne!(timing.buffer(false), level.buffer(false), "{slow} b/s");
	}

	// A picture each 40 ms, as large as the HRD's rate carries, and a CPB emptied by one alone.
	let rate = 9_000_000_u64;
	let mut timing = timed(rate);
	for picture in 0..1_000_u128 {
		timing.load(100 * SECOND + picture * SECOND / 25, (rate / 8 / 25) as usize);
	}
	timing.load(200 * SECOND, (rate / 8) as usize);
	assert_eq!(timing.buffer_delay(), Some(Duration::from_secs(1)));
	assert_ne!(timing.buffer(true), level.buffer(true));
	// A timeline that steps back starts over rather than add to what went before.
	timing.load(SECOND, 1_000);
	assert_eq!(timing.buffer_delay(), Some(Duration::from_secs(1)));
	// Twice what the CPB holds, all due at once.
	for _ in 0..200 {
		timing.load(3 * SECOND, (rate / 8 / 100) as usize);
	}
	assert_eq!(timing.buffer_delay(), None);
	assert_eq!(timing.buffer(true), level.buffer(true));
}

/// An H.264 broadcast at `level`, its parameter sets in band.
fn video(level: u8) -> crate::container::test_util::Live {
	crate::container::test_util::Live::new("video", |catalog, name| {
		let mut config = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			profile: 0x64,
			constraints: 0,
			level,
			in_band: true,
		});
		config.container = hang::catalog::Container::Legacy;
		config.reorder = Some(0);
		catalog.modify(None).unwrap().video.renditions.insert(name, config);
	})
}

/// A picture of `len` bytes at `us`, a keyframe if it carries an SPS.
fn picture(us: u64, sps: Option<&Bytes>, len: usize) -> Frame {
	let mut slice = vec![0xab; len];
	slice[0] = if sps.is_some() { 0x65 } else { 0x41 };
	let pps = sps.map(|_| Bytes::from_static(crate::codec::h264::fixtures::PPS));
	let nals: Vec<_> = sps.cloned().into_iter().chain(pps).chain([slice.into()]).collect();
	Frame {
		timestamp: Timestamp::from_micros(us).unwrap(),
		decode: None,
		duration: None,
		payload: crate::codec::annexb::build_prefix(&nals),
		keyframe: sps.is_some(),
	}
}

/// The tail of a stream sent far faster than its HRD declares goes out at the level's rate, rather
/// than padded for as long as the HRD's takes.
#[tokio::test(start_paused = true)]
async fn a_tail_past_its_hrd_goes_out_at_the_levels_rate() {
	const PICTURE: usize = 500_000;
	let sps = Bytes::from_static(crate::codec::h264::fixtures::SPS_HRD);
	let mut live = video(51);
	for index in 0..30 {
		let sps = (index == 0).then_some(&sps);
		live.track.write(picture(index * 1_000, sps, PICTURE)).unwrap();
	}
	let source = live.source().await;
	let _finished = live.track.finish().unwrap();
	live.catalog.finish().unwrap();
	let export = super::super::export_test::open_export(source, Duration::from_secs(1));
	let mut export = export.await.unwrap().with_mux_rate(100_000_000).unwrap().with_replay();
	let frames = finish(&mut export).await.unwrap();
	let sent: usize = frames.iter().map(|frame| frame.payload.len()).sum();
	let media = 30 * PICTURE;
	assert!((media..3 * media).contains(&sent), "{sent} bytes for {media} of video");
}

/// What an export's tracks hold of their budgets from the jitter buffer to the output.
fn queued(export: &Export<impl Stream<Ext: catalog::Catalog>>) -> usize {
	export.program.tracks.values().map(|track| track.budget.held()).sum()
}

/// The least a frame holds of its track's budget.
const FRAME: usize = jitter::MAX_BYTES / MAX_QUEUED;

/// A keyframe writes its parameter sets out in full, so a track of small ones holds its byte budget
/// with what the schedule has yet to send, not only what waits in the jitter buffer.
#[tokio::test(start_paused = true)]
async fn queued_keyframes_are_charged_their_parameter_sets() {
	const SETS: usize = 60_000;
	const PICTURES: u64 = 1_200;
	let sps = Bytes::from([crate::codec::h264::fixtures::SPS_NO_VUI, &[0xff; SETS]].concat());
	for delay in [Duration::ZERO, Duration::from_secs(2)] {
		let mut live = video(51);
		let export = super::super::export_test::open_export(live.source().await, delay);
		let mut export = export.await.unwrap().with_replay();
		let (mut most, mut sent) = (0, 0);
		let mut count = |frame: &Frame, queued: usize| {
			// An unpadded slot takes along whatever is overdue.
			most = most.max(queued).max(frame.payload.len());
			sent += frame.payload.len();
		};
		// All due in one slot, and read as they are written, or a reader without a delay skips to
		// the newest.
		for index in 0..PICTURES {
			live.track.write(picture(index, Some(&sps), 10)).unwrap();
			while let Poll::Ready(frame) = export.poll_next(&kio::Waiter::noop()) {
				count(&frame.unwrap().expect("a live source"), queued(&export));
			}
		}
		let _finished = live.track.finish().unwrap();
		live.catalog.finish().unwrap();
		while let Some(frame) = export.next().await.unwrap() {
			count(&frame, queued(&export));
		}
		assert!(sent > PICTURES as usize * SETS, "{delay:?}: {sent} bytes sent");
		// TS headers and stuffing add under a tenth.
		assert!(
			most <= jitter::MAX_BYTES / 10 * 11,
			"{delay:?}: {most} bytes queued past the budget"
		);
	}
}

/// A broadcast carrying MPEG-TS metadata, and its catalog.
struct Program {
	broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer<catalog::Ext>,
}

type Written = crate::container::Producer<crate::catalog::hang::Wire>;

impl Program {
	fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = crate::catalog::Config::default();
		let config = config.with_catalog(crate::catalog::hang::Catalog::<catalog::Ext>::default());
		let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
		Self { broadcast, catalog }
	}

	fn track(&mut self, name: &str, priority: i8, kind: crate::container::Kind) -> Written {
		let track = self
			.broadcast
			.create_track(name, hang::container::track_info(priority))
			.unwrap();
		crate::container::Producer::new(track, crate::catalog::hang::Wire::legacy(kind))
	}

	/// A private PES stream on PID 0x123, each frame a whole PES.
	fn private(&mut self) -> Written {
		self.replace("private")
	}

	/// The only track the catalog lists from now on: a private PES stream `name` on PID 0x123.
	fn replace(&mut self, name: &str) -> Written {
		self.placed(name, 0x06)
	}

	/// [`Self::replace`], of a PES stream of `stream_type`.
	fn placed(&mut self, name: &str, stream_type: u8) -> Written {
		let mut entry = catalog::Track::new(0x123);
		entry.pes_packet = Some(catalog::PesPacket::new(stream_type));
		let mut catalog = self.catalog.modify(None).unwrap();
		catalog.ext.mpegts.tracks.retain(|_, track| track.pid != 0x123);
		catalog.ext.mpegts.tracks.insert(name.into(), entry);
		drop(catalog);
		self.track(name, hang::catalog::PRIORITY.video, crate::container::Kind::Data)
	}

	/// An SDT of `sections` sections of `len` bytes, repeating every `interval`.
	fn sdt(&mut self, interval: Duration, sections: usize, len: usize) -> moq_net::track::Producer {
		let body = vec![0xaa; len];
		let bodies = vec![&body[..]; sections];
		super::super::export_test::publish_sdt_sections(&mut self.broadcast, &mut self.catalog, interval, &bodies)
	}

	async fn export(&self, delay: Duration) -> Export<crate::catalog::Consumer<catalog::Ext>> {
		let source = crate::source::announced(&self.broadcast.consume()).await;
		let export = super::super::export_test::open_ts(source, crate::catalog::CatalogFormat::Hang, delay);
		export.await.unwrap()
	}
}

/// A whole private PES of 200 bytes sent at `ms`, presenting at `pts`, both in milliseconds.
fn private_pes(ms: u64, pts: u64) -> Frame {
	let pts = pts * 90;
	let mut pes = vec![0, 0, 1, 0xbd, 0, 194, 0x80, 0x80, 5];
	pes.push(0x21 | ((pts >> 29) & 0xe) as u8);
	pes.extend_from_slice(&(((pts >> 14) & 0xfffe) as u16 | 1).to_be_bytes());
	pes.extend_from_slice(&(((pts << 1) & 0xfffe) as u16 | 1).to_be_bytes());
	pes.resize(200, 0xab);
	Frame {
		timestamp: Timestamp::from_millis(ms).unwrap(),
		decode: None,
		duration: None,
		payload: pes.into(),
		keyframe: true,
	}
}

fn packets_on(frame: &Frame, pid: u16) -> usize {
	let packets = frame.payload.as_chunks::<{ kodecs_mpegts::packet::PACKET_SIZE }>().0;
	let on = |packet: &&[u8; kodecs_mpegts::packet::PACKET_SIZE]| {
		u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]) == pid
	};
	packets.iter().filter(on).count()
}

/// The schedule takes only so many frames, however small and however many are due at once, and the
/// rest wait for its slots to go out. Without a delay only a frame read settles a slot, so the
/// export lays on by itself until there is room to read again. Everything goes out.
#[tokio::test(start_paused = true)]
async fn a_backlog_is_bounded_and_drains() {
	const FRAMES: u64 = 5_000;
	for (delay, spacing) in [(Duration::ZERO, 1), (Duration::from_secs(1), 0)] {
		let (sent, most) = backlog(FRAMES, delay, spacing, 5_000_000).await.unwrap();
		assert_eq!(sent, FRAMES as usize * 2, "{delay:?}: every packet goes out");
		// Tables lead some of them.
		assert!(most <= MAX_QUEUED + 100, "{delay:?}: {most} units queued");
		// All at once, they fill it.
		assert!(
			spacing > 0 || most >= MAX_QUEUED - 100,
			"{delay:?}: {most} units queued"
		);
	}
}

/// A multiplex too slow for what its tracks send says so rather than fall ever further behind.
#[tokio::test(start_paused = true)]
async fn a_multiplex_slower_than_its_tracks_fails() {
	let err = backlog(5_000, Duration::ZERO, 1, 1_000_000).await.unwrap_err();
	assert!(err.to_string().contains("raise the multiplex rate"), "{err}");
}

/// Export `count` private PESs `spacing` milliseconds apart at `rate`: the packets that went out,
/// and the most units queued.
async fn backlog(count: u64, delay: Duration, spacing: u64, rate: u64) -> crate::Result<(usize, usize)> {
	let mut program = Program::new();
	let mut private = program.private();
	let mut export = program.export(delay).await.with_mux_rate(rate)?;
	let (mut sent, mut most) = (0, 0);
	for index in 0..count {
		// They present well after, so the tables among them keep their deadlines.
		let ms = index * spacing;
		private.write(private_pes(ms, ms + 500))?;
		// Without a delay, a reader skips to the newest unless it reads as they are written.
		if delay.is_zero()
			&& let Poll::Ready(frame) = export.poll_next(&kio::Waiter::noop())
		{
			sent += packets_on(&frame?.expect("a live source"), 0x123);
		}
		most = most.max(queued(&export) / FRAME);
	}
	let _finished = private.finish()?;
	program.catalog.finish()?;
	loop {
		let next = kio::clock::timeout(Duration::from_secs(600), export.next()).await;
		let Some(frame) = next.expect("the export goes on")? else {
			return Ok((sent, most));
		};
		sent += packets_on(&frame, 0x123);
		most = most.max(queued(&export) / FRAME);
	}
}

/// An SI version counts against the budget of the track it was muxed beside until it goes out.
#[tokio::test(start_paused = true)]
async fn si_waiting_for_its_slot_is_charged() {
	let mut held = Vec::new();
	for interval in [None, Some(Duration::ZERO)] {
		let mut program = Program::new();
		let mut private = program.private();
		let _sdt = interval.map(|interval| program.sdt(interval, 1, 8));
		let mut export = program.export(Duration::ZERO).await;
		let mut most = 0;
		for ms in 0..10 {
			private.write(private_pes(5_000 + ms, 5_000 + ms)).unwrap();
			while export.poll_next(&kio::Waiter::noop()).is_ready() {}
			let name = export.program.names.get("private").cloned();
			let track = name.and_then(|name| export.program.tracks.get(&name));
			most = most.max(track.map_or(0, |track| track.budget.held()));
		}
		held.push(most);
	}
	assert!(held[0] >= jitter::MAX_BYTES / MAX_QUEUED);
	assert_eq!(held[1] - held[0], kodecs_mpegts::packet::PACKET_SIZE);
}

/// Frames parked for a PID another stream still drains on join the schedule within its budget once
/// that stream has gone out, and later frames follow them.
#[tokio::test(start_paused = true)]
async fn parked_frames_follow_the_stream_before_them() {
	const FRAMES: u64 = 500;
	for delay in [Duration::ZERO, Duration::from_secs(1)] {
		let mut program = Program::new();
		let _sdt = program.sdt(Duration::ZERO, 64, 1_000);
		let mut old = program.private();
		let mut export = program.export(delay).await;
		old.write(private_pes(1_000, 1_000)).unwrap();
		let (mut most, mut parked, mut sent) = (0, 0, Vec::new());
		let mut poll = |export: &mut Export<_>| {
			let polled = export.poll_next(&kio::Waiter::noop());
			most = most.max(queued(export));
			parked = parked.max(
				export
					.program
					.tracks
					.values()
					.map(|track| track.parked.len())
					.max()
					.unwrap_or(0),
			);
			let Poll::Ready(frame) = polled else {
				return Some(false);
			};
			let frame = frame.unwrap()?;
			// Each PES's header bytes hold its PTS.
			let packets = frame.payload.as_chunks::<{ kodecs_mpegts::packet::PACKET_SIZE }>().0;
			let starts = packets.iter().filter(|packet| packet[1] == 0x41 && packet[2] == 0x23);
			sent.extend(starts.map(|packet| {
				let start = packet.windows(4).position(|bytes| bytes == [0, 0, 1, 0xbd]).unwrap();
				packet[start + 9..start + 14].to_vec()
			}));
			Some(true)
		};
		while poll(&mut export) == Some(true) {}
		// The replacement's frames are due with the last of the stream before it, but for its last.
		let mut new = program.replace("replacement");
		for index in 0..FRAMES {
			let last = index == FRAMES - 1;
			let ms = if last { 1_500 } else { 1_000 };
			new.write(private_pes(ms, 1_400 + index)).unwrap();
			if delay.is_zero() {
				while poll(&mut export) == Some(true) {}
			}
		}
		let _finished = (old.finish().unwrap(), new.finish().unwrap());
		program.catalog.finish().unwrap();
		loop {
			match poll(&mut export) {
				Some(true) => (),
				Some(false) => kio::clock::sleep(Duration::from_millis(5)).await,
				None => break,
			}
		}
		assert_eq!(sent.len() as u64, 1 + FRAMES, "{delay:?}: every frame goes out");
		assert!(sent.is_sorted(), "{delay:?}: in order");
		assert!(most <= jitter::MAX_BYTES / 10 * 11, "{delay:?}: {most} bytes queued");
		assert!(parked > 0, "{delay:?}: the replacement waited for the PID");
	}
}

/// Once the sources have ended, the clock skips ahead to a decode time far off, but not past audio
/// packed for a PES that is due before it.
#[tokio::test(start_paused = true)]
async fn packed_audio_goes_out_ahead_of_a_skip() {
	let mut program = Program::new();
	let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	config.description = Some(Bytes::from_static(&[0x11, 0x90]));
	config.container = hang::catalog::Container::Legacy;
	let mut modify = program.catalog.modify(None).unwrap();
	modify.audio.renditions.insert("audio".into(), config);
	modify
		.ext
		.mpegts
		.tracks
		.insert("audio".into(), catalog::Track::new(0x101));
	drop(modify);
	// MPEG-2 video may present that long after it arrives, as a still picture does.
	let mut private = program.placed("private", 0x02);
	let kind = crate::container::Kind::Audio;
	let mut audio = program.track("audio", hang::catalog::PRIORITY.audio, kind);
	let mut export = program.export(Duration::from_secs(1)).await;
	for index in 0..50_u64 {
		let frame = Frame {
			timestamp: Timestamp::from_micros(index * 1_024_000_000 / 48_000).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from_static(&[0x21; 100]),
			keyframe: true,
		};
		audio.write(frame).unwrap();
	}
	// Sent early on, it presents nearly a minute later.
	private.write(private_pes(500, 60_000)).unwrap();
	let _finished = (private.finish().unwrap(), audio.finish().unwrap());
	program.catalog.finish().unwrap();
	let start = kio::clock::now();
	let mut last = Duration::ZERO;
	let mut far = 0;
	while let Some(frame) = export.next().await.unwrap() {
		far += packets_on(&frame, 0x123);
		if packets_on(&frame, 0x101) > 1 {
			last = kio::clock::now().duration_since(start);
		}
	}
	assert!(far > 0, "the unit presenting far off went out");
	assert!(
		last > Duration::from_secs(1) && last < Duration::from_secs(4),
		"the last audio went out after {last:?}"
	);
}

/// A unit the schedule refuses is a loss once its track has gone out, and a trimmed start before.
#[tokio::test(start_paused = true)]
async fn a_refused_unit_counts_as_dropped_once_its_track_started() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let video = export.program.names.get("video").unwrap().clone();
	let pid = export.program.tracks[&video].pid;
	export.program.schedule.clear();
	export.program.tracks.get_mut(&video).unwrap().queued = false;
	let mut queue = |decode: u64| {
		let timing = schedule::Timing {
			by: Duration::from_secs(1),
			decode: Duration::from_secs(1 + decode),
		};
		let unit = schedule::Unit::new(wire(pid), timing, adaptation_packet(pid, None).to_vec());
		let charge = Charge {
			bill: Default::default(),
			bytes: 0,
			held: Budget::default().hold(0),
		};
		export.queue_unit(&video, pid, unit, None, vec![charge]).unwrap();
		let release = export.stats().release;
		(release.dropped, release.trimmed)
	};
	assert_eq!(queue(100), (0, 1), "nothing went out before it");
	assert_eq!(queue(0), (0, 1), "a unit in time is taken");
	assert_eq!(queue(100), (1, 1), "the track had started");
}
