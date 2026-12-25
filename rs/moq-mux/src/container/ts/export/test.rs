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

/// Every frame read under an avcC shares one parse of it.
#[tokio::test(start_paused = true)]
async fn a_codec_config_is_parsed_once() {
	let (mut export, _keep) = super::super::export_test::export_declared(0, &[&[0, 40]]).await;
	export.next().await.unwrap().unwrap();
	let track = export.program.tracks.get_mut("video").unwrap();
	let read = track.record.clone().expect("a frame was read");
	let next = track.record(StreamType::H264).unwrap().unwrap();
	assert!(
		Arc::ptr_eq(&read, &next),
		"the next frame parsed the codec config again"
	);
}
