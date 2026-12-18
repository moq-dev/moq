use super::*;

/// A keyframe decoding past the handoff can lead its tables before the last old-keyed
/// audio is due. Only a later copy, once those slots are laid, can change the rate.
#[tokio::test(start_paused = true)]
async fn a_keyframe_sent_ahead_keeps_the_old_audio_rate() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let pid = export.program.tracks["video"].pid;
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
				"video",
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
/// carrying the random access flag of a frame that starts a group.
#[test]
fn the_audio_floor_fits_a_keyframes_packets() {
	let mut catalog = Catalog::<catalog::Ext>::default();
	let config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 24_000, 2);
	catalog.audio.renditions.insert("audio".into(), config);
	let floor = AudioFloor::new(0, &catalog);
	for frame in 1..1_000 {
		let unit = PesUnit {
			pid: 0x100,
			is_video: false,
			keyframe: true,
			timestamp: Timestamp::ZERO,
			dts: None,
			stream_id: None,
		};
		let mut out = Vec::new();
		pes_packets(&mut out, &unit, &vec![0; adts::MIN_HEADER_LEN + frame], false).unwrap();
		// At 24 kHz a slot spans one frame, beside a clock and tables.
		let packets = (out.len() / TsPacket::SIZE) as u64 + 3;
		assert!(
			floor.rate(|_| frame as u64) >= packets * schedule::PACKET,
			"a {frame}-byte frame takes {packets} packets"
		);
	}
}
