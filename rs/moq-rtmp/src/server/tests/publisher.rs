use super::*;

/// The max age a publish declares has to reach the media tracks the FLV importer
/// mints, not stop at the catalog producer it was set on.
#[tokio::test(start_paused = true)]
async fn publisher_declares_the_configured_max_age() {
	let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
	vseq.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
	vseq.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);

	let origin = moq_tokio::origin::spawn();
	let mut publisher = Publisher::new(
		&origin,
		"live/cam0",
		moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(3)),
		Default::default(),
	)
	.unwrap();
	publisher.push(flv::TAG_VIDEO, 0, &vseq).unwrap();
	// The track is minted at the first keyframe, which says where the parameter sets live.
	let keyframe = [
		0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0x00,
	];
	publisher.push(flv::TAG_VIDEO, 0, &keyframe).unwrap();

	let consumer = origin.consume();
	let broadcast = consumer
		.follow("live/cam0", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let info = broadcast.track("0.flv-v").unwrap().info().await.unwrap();
	assert_eq!(info.max_age, Some(Duration::from_secs(3)));
}
