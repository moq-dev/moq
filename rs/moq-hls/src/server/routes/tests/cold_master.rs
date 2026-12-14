use super::*;

#[tokio::test(start_paused = true)]
async fn cold_master_waits_for_audio_or_its_refusal() {
	for refuse in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).unwrap();
		let (catalog, _, _track, mut video) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		let mut audio = catalog
			.audio(
				broadcast.broadcast().create_track("audio0", timed()).unwrap(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
				hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
			)
			.unwrap();
		write_three_gops(&mut video);

		let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, Default::default());
		broadcaster.ready().await;
		assert!(broadcaster.rendition(Kind::Video, "video0").unwrap().is_advertised());
		let mut master = std::pin::pin!(master_of(&broadcaster, None));
		assert!(
			futures::poll!(&mut master).is_pending(),
			"video alone answered the master"
		);

		if refuse {
			broadcaster
				.rendition(Kind::Audio, "audio0")
				.unwrap()
				.fail(crate::Error::Moq(moq_net::Error::Dropped));
		} else {
			for micros in [0, 2_000_000, 4_000_000] {
				let keyframe = audio.needs_keyframe();
				audio.write(vp8_frame(micros, keyframe)).unwrap();
				audio.cut(None).unwrap();
			}
		}

		let start = kio::clock::now();
		let response = master.await;
		assert!(start.elapsed() < READY_TIMEOUT);
		assert_eq!(response.status(), StatusCode::OK);
		let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
		let body = std::str::from_utf8(&body).unwrap();
		assert!(body.contains("video/video0/media.m3u8"), "{body}");
		assert_eq!(
			body.contains("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\""),
			!refuse,
			"{body}"
		);
		assert_eq!(body.contains("AUDIO=\"aud\""), !refuse, "{body}");
	}
}
