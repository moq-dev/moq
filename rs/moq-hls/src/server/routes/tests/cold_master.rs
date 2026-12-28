use super::*;

enum Catalog {
	Live,
	Finished,
	Tail,
}

#[tokio::test(start_paused = true)]
async fn cold_master_waits_for_audio_or_its_refusal() {
	check_master(Catalog::Live).await;
}

#[tokio::test(start_paused = true)]
async fn finished_master_waits_for_audio_or_its_refusal() {
	check_master(Catalog::Finished).await;
}

#[tokio::test(start_paused = true)]
async fn tail_master_waits_for_audio_or_its_refusal() {
	check_master(Catalog::Tail).await;
}

async fn check_master(state: Catalog) {
	for refuse in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).unwrap();
		let (mut catalog, _, _track, mut video) =
			publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		let track = broadcast.broadcast().create_track("audio0", timed()).unwrap();
		let mut audio = catalog
			.audio(
				track.clone(),
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Data),
				hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
			)
			.unwrap();
		if !matches!(state, Catalog::Live) {
			audio.write(vp8_frame(0, true)).unwrap();
			let end = moq_net::Timestamp::from_secs(1).unwrap();
			audio.cut(Some(end)).unwrap();
		}
		write_three_gops(&mut video);

		let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live").await, Default::default());
		broadcaster.ready().await;
		assert!(broadcaster.rendition(Kind::Video, "video0").unwrap().is_advertised());
		if !matches!(state, Catalog::Live) {
			if matches!(state, Catalog::Tail) {
				catalog
					.mutate(
						|catalog| {
							catalog.video.renditions.clear();
							catalog.audio.renditions.clear();
						},
						None,
					)
					.unwrap();
			}
			catalog.finish().unwrap();
			let mut events = broadcaster.renditions();
			while events.next().await.unwrap().is_some() {}
			if matches!(state, Catalog::Tail) {
				// A fresh cursor sees no tracks, but the master still serves the last listing.
				assert!(broadcaster.renditions().next().await.unwrap().is_none());
			}
		}
		let rendition = broadcaster.rendition(Kind::Audio, "audio0").unwrap();
		let mut master = std::pin::pin!(master_of(&broadcaster, None));
		assert!(
			futures_util::poll!(&mut master).is_pending(),
			"video alone answered the master"
		);

		if refuse {
			rendition.fail(crate::Error::Moq(moq_net::Error::Dropped));
		} else if matches!(state, Catalog::Live) {
			for micros in [0, 2_000_000, 4_000_000] {
				let keyframe = audio.needs_keyframe();
				audio.write(vp8_frame(micros, keyframe)).unwrap();
				let end = moq_net::Timestamp::from_micros(micros + 1_000_000).unwrap();
				audio.cut(Some(end)).unwrap();
			}
		} else {
			// The recording's final audio group is indexed before its track end arrives.
			drop(track.finish().unwrap());
		}

		let start = kio::clock::now();
		let response = master.await;
		assert!(start.elapsed() < READY_TIMEOUT);
		if !refuse {
			assert!(!rendition.snapshot().segments.is_empty());
		}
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
