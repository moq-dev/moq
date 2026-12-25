use super::*;

/// A keyframe decoding past the handoff can lead its tables before the last old-keyed
/// audio is due. Only a later copy, once those slots are laid, can change the rate.
#[tokio::test(start_paused = true)]
async fn a_keyframe_sent_ahead_keeps_the_old_audio_rate() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let video = export.program.names.get("video").unwrap().clone();
	let pid = export.program.tracks[&video].pid;
	let rate = Some(2_000_000);
	export.program.mux_rate = rate;
	export.program.handoff = RateHandoff::Draining {
		from: schedule::slot(1_225_000_000),
	};
	for (send, decode, expected) in [(800, 1300, None), (1300, 1800, rate)] {
		export.program.schedule.clear();
		export.program.schedule.skip_empty(schedule::slot(send * 1_000_000));
		export.program.psi_due = true;
		export
			.push_unit(
				&video,
				pid,
				Timestamp::from_millis(decode).unwrap(),
				Vec::new(),
				true,
				Vec::new(),
			)
			.unwrap();
		while export.program.schedule.next(None).unwrap().is_some() {}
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
			let packets = (out.len() / TsPacket::SIZE) as u64 * per_slot + 3;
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
		let source = super::ExportSource::new(&source, "video", MediaSpec::Video(config), delay);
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
