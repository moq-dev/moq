use super::*;

fn config() -> Config {
	let device = moq_video::Device::Render(std::env::var_os("VAAPI_TEST_DEVICE").expect("run just rs gpu").into());
	Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			device: device.clone(),
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Named("vaapi".to_string()),
			device,
		},
		source: None,
		..Default::default()
	}
}

/// A fetched group drains VAAPI before finishing, so its buffered tail is
/// encoded into that group rather than dropped with the decoder.
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
#[tokio::test(start_paused = true)]
async fn vaapi_fetch_keeps_the_buffered_tail() {
	let source = source_broadcast(1, 5);
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	// With a session budget, only a subscription can start live encoding.
	// A fetch alone must exercise the fetched group's own decoder drain.
	let config = Config {
		sessions: Sessions::new(std::num::NonZeroUsize::MIN),
		..config()
	};
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config).unwrap();
	let track = consumer.track("video/120p").unwrap();
	tokio::select! {
		biased;
		result = transcoder.run() => panic!("transcoder stopped before fetch completed: {result:?}"),
		count = async {
			let mut fetched = track.fetch_group(0, None).await.unwrap();
			while fetched.read_frame().await.unwrap().is_some() {}
			fetched.frame_count()
		} => assert_eq!(count, 5, "VAAPI dropped the fetched group's buffered tail"),
	}
}

/// A live group drains VAAPI before its end marker, so its buffered tail does
/// not move past the boundary into the next group.
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
#[tokio::test(start_paused = true)]
async fn vaapi_live_keeps_the_buffered_tail_in_its_group() {
	live_groups(config(), &["video/120p"]).await;
}
