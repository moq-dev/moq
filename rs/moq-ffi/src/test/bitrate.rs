//! Bandwidth grants driving encoders, and the reservations they hold.

use super::*;

/// The built-in encoder's applied bitrate follows a shrinking grant.
#[tokio::test]
async fn video_encoder_follows_a_shrinking_grant() {
	use crate::bandwidth::MoqAllocator;
	use crate::video::*;

	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));

	let broadcast = MoqBroadcastProducer::new().unwrap();
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input: MoqVideoEncoderInput {
				format: MoqVideoPixelFormat::rgba(),
				width: 320,
				height: 240,
				framerate: crate::video::MoqVideoFrameRate {
					numerator: 30,
					denominator: 1,
				},
				color: None,
			},
			output: MoqVideoEncoderOutput {
				codec: MoqVideoCodec::h264(),
				bitrate: Some(4_000_000),
				join: None,
				backend: Some(MoqVideoBackend::Software),
				preset: None,
			},
			track: Some("camera".into()),
			bandwidth: Some(bandwidth),
			lower: None,
		},
	)
	.await
	.unwrap();

	let reservation = video.reservation().expect("published against an allocator");
	assert_eq!(reservation.rate(), None, "no estimate yet");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track_ordered("camera".into(), None).await.unwrap();

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(4_000_000));

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(1_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));

	// A drop applies at once, on the next frame written.
	video.write(gray_frame(0)).await.unwrap();
	assert_eq!(video.applied_bitrate(), 1_000_000);

	video.finish(None).await.unwrap();
	broadcast.close().unwrap();
}

/// One mid-gray 320x240 RGBA picture at `micros`.
fn gray_frame(micros: u64) -> crate::video::MoqVideoFrame {
	crate::video::MoqVideoFrame {
		timestamp: crate::media::MoqTimestamp {
			value: micros,
			scale: Some(1_000_000),
		},
		data: vec![0x80; 320 * 240 * 4],
	}
}

fn software_camera(bitrate: u64) -> (crate::video::MoqVideoEncoderInput, crate::video::MoqVideoEncoderOutput) {
	use crate::video::*;
	(
		MoqVideoEncoderInput {
			format: MoqVideoPixelFormat::rgba(),
			width: 320,
			height: 240,
			framerate: crate::video::MoqVideoFrameRate {
				numerator: 30,
				denominator: 1,
			},
			color: None,
		},
		MoqVideoEncoderOutput {
			codec: MoqVideoCodec::h264(),
			bitrate: Some(bitrate),
			join: None,
			backend: Some(MoqVideoBackend::Software),
			preset: None,
		},
	)
}

/// `set_bitrate` is the manual ceiling: a later grant cannot retune above it.
#[tokio::test]
async fn set_bitrate_caps_a_later_bandwidth_grant() {
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (input, output) = software_camera(4_000_000);
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input,
			output,
			track: Some("camera".into()),
			bandwidth: Some(bandwidth),
			lower: None,
		},
	)
	.await
	.unwrap();
	let reservation = video.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track_ordered("camera".into(), None).await.unwrap();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(4_000_000));

	video.set_bitrate(1_000_000).await.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));
	assert_eq!(video.applied_bitrate(), 1_000_000);

	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(3_000_000)))
		.unwrap();
	assert_eq!(reservation.rate(), Some(1_000_000));
	video.write(gray_frame(0)).await.unwrap();
	assert_eq!(video.applied_bitrate(), 1_000_000);

	video.finish(None).await.unwrap();
	broadcast.close().unwrap();
}

/// `finish` releases the producer's claim even while the caller keeps its reservation handle,
/// so a sibling gets the room back.
#[tokio::test]
async fn finish_releases_a_reservation_the_caller_keeps() {
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let (input, output) = software_camera(4_000_000);
	let video = crate::video::MoqVideoProducer::open(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		crate::video::MoqVideoProducerOptions {
			input,
			output,
			track: Some("camera".into()),
			bandwidth: Some(bandwidth.clone()),
			lower: None,
		},
	)
	.await
	.unwrap();
	let reservation = video.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer.subscribe_track_ordered("camera".into(), None).await.unwrap();
	let sibling = broadcast.publish_track("sibling".into(), None).unwrap();
	let _sibling_sub = sibling.consume_ordered(None).unwrap();
	let sibling = bandwidth.reserve(&sibling.demand().unwrap(), 4_000_000);
	// Video outranks a default track, so its tier takes the whole estimate.
	assert_eq!(reservation.rate(), Some(4_000_000));
	assert_eq!(sibling.rate(), Some(0));

	video.finish(None).await.unwrap();
	assert_eq!(sibling.rate(), Some(4_000_000));
	assert_eq!(reservation.rate(), None);
	reservation.update(1_000_000);

	broadcast.close().unwrap();
}

/// The audio producer's claim goes with its `finish` too, whatever handles the caller keeps.
#[tokio::test]
async fn audio_finish_releases_a_reservation_the_caller_keeps() {
	use crate::audio::*;
	use crate::bandwidth::MoqAllocator;

	let estimate = moq_net::bandwidth::Producer::new();
	estimate
		.set(Some(moq_net::bandwidth::Rate::from_bps(4_000_000)))
		.unwrap();
	let bandwidth = std::sync::Arc::new(MoqAllocator::new(moq_net::bandwidth::Allocator::new(
		estimate.consume(),
	)));
	let broadcast = MoqBroadcastProducer::new().unwrap();
	let audio = MoqAudioProducer::new(
		&crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap(),
		MoqAudioProducerOptions {
			input: MoqAudioEncoderInput {
				format: MoqAudioSampleFormat::f32(),
				sample_rate: 48_000,
				channels: 1,
			},
			output: MoqAudioEncoderOutput {
				codec: MoqAudioCodec::opus(),
				sample_rate: None,
				channels: None,
				bitrate: None,
				frame_duration: None,
			},
			track: Some("microphone".into()),
			bandwidth: Some(bandwidth.clone()),
		},
	)
	.unwrap();
	let reservation = audio.reservation().expect("published against an allocator");

	let consumer = broadcast.consume().unwrap();
	let _sub = consumer
		.subscribe_track_ordered("microphone".into(), None)
		.await
		.unwrap();
	let sibling = broadcast.publish_track("sibling".into(), None).unwrap();
	let _sibling_sub = sibling.consume_ordered(None).unwrap();
	let sibling = bandwidth.reserve(&sibling.demand().unwrap(), 4_000_000);
	let claimed = reservation.rate().expect("an estimate");
	assert!(claimed > 0);
	assert_eq!(sibling.rate(), Some(4_000_000 - claimed));

	audio.finish().unwrap();
	assert_eq!(sibling.rate(), Some(4_000_000));
	assert_eq!(reservation.rate(), None);

	broadcast.close().unwrap();
}
