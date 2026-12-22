use super::*;

fn hardware_config() -> Config {
	let mut config = Config::default();
	if cfg!(target_os = "linux") {
		config.encoder.backend = moq_video::encode::Backend::Named("nvenc".into());
		config.decoder.backend = moq_video::decode::Backend::Named("nvdec".into());
	} else {
		config.encoder.backend = moq_video::encode::Backend::Hardware;
		config.decoder.backend = moq_video::decode::Backend::Hardware;
	}
	config
}

/// The multi-rung live path on real hardware: one shared NVDEC session
/// decodes the source, the GPU box filter resizes per rung, and each rung's
/// NVENC session encodes the CUDA frame in place.
#[cfg_attr(target_os = "linux", ignore = "requires NVIDIA NVDEC and NVENC; run just rs nvidia")]
#[cfg_attr(
	target_os = "windows",
	ignore = "explicit live-DXVA GPU probe; VideoProcessorBlt can hang on affected drivers"
)]
#[tokio::test(start_paused = true)]
async fn live_multi_rung_hardware() {
	#[cfg(not(target_os = "linux"))]
	if !hardware_available() {
		eprintln!("skipping: no hardware decoder + encoder available");
		return;
	}
	// 180p and 120p: NVENC rejects tiny frames (80x60 is below its minimum
	// encode resolution), so the hardware ladder stays a bit larger than the
	// software test's.
	let config = Config {
		ladder: Ladder::new([
			Rung::new(180, moq_net::bandwidth::Rate::from_bps(200_000)),
			Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
		])
		.unwrap(),
		..hardware_config()
	};
	live_groups(config, &["video/180p", "video/120p"]).await;
}

/// The same path with every codec opened ahead of demand: the rungs take their warm NVENC
/// sessions, and the shared decode a pooled NVDEC decoder that goes back once nobody watches.
#[cfg(target_os = "linux")]
#[ignore = "requires NVIDIA NVDEC and NVENC; run just rs nvidia"]
#[tokio::test(start_paused = true)]
async fn live_warm_pooled_hardware() {
	let mut pool = moq_video::decode::PoolConfig::new(std::num::NonZeroUsize::MIN);
	pool.max_picture = moq_video::Size::new(320, 240);
	let pool = moq_video::decode::Pool::new(pool);
	let mut config = Config {
		ladder: Ladder::new([
			Rung::new(180, moq_net::bandwidth::Rate::from_bps(200_000)),
			Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
		])
		.unwrap(),
		..hardware_config()
	};
	config.encoder.warm = true;
	config.decoder.pool = Some(pool.clone());
	live_groups(config, &["video/180p", "video/120p"]).await;
	// The decoder closes on its own thread.
	while pool.idle() == 0 {
		tokio::task::yield_now().await;
	}
}

// Other platforms choose their own hardware codecs and run these tests when available.
#[cfg(not(target_os = "linux"))]
fn hardware_available() -> bool {
	let mut encode = moq_video::encode::Config::new(160, 120, moq_video::FrameRate::new(30, 1).unwrap());
	encode.backend = moq_video::encode::Backend::Hardware;
	if moq_video::encode::Encoder::new(&encode).is_err() {
		return false;
	}

	let video = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut decode = moq_video::decode::Config::new();
	decode.backend = moq_video::decode::Backend::Hardware;
	moq_video::decode::Decoder::new(&video, &decode).is_ok()
}

/// The GPU pipeline end to end: hardware decode (NVDEC, scaling in the
/// decoder) into hardware encode (NVENC, consuming the CUDA frame in place).
/// Exercises the zero-copy transcode path under the real broadcast plumbing.
#[cfg_attr(target_os = "linux", ignore = "requires NVIDIA NVDEC and NVENC; run just rs nvidia")]
#[cfg_attr(
	target_os = "windows",
	ignore = "explicit live-DXVA GPU probe; VideoProcessorBlt can hang on affected drivers"
)]
#[tokio::test]
async fn end_to_end_hardware() {
	kio::clock::host_time(); // Real hardware decoder and encoder.
	#[cfg(not(target_os = "linux"))]
	if !hardware_available() {
		eprintln!("skipping: no hardware decoder + encoder available");
		return;
	}

	let source = source_broadcast(2, 5);
	let config = Config {
		ladder: Ladder::new([Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000))]).unwrap(),
		..hardware_config()
	};

	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = tokio::spawn(run(source.broadcast.consume(), output, config));

	// Fetch a specific group: runs a one-shot pipeline to completion, so all
	// 5 source frames must come through the GPU path.
	let track = loop {
		match consumer.track("video/120p") {
			Ok(track) => break track,
			Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)) => tokio::task::yield_now().await,
			Err(err) => panic!("rung track: {err}"),
		}
	};
	let mut fetched = track.fetch_group(0, None).await.unwrap();
	let payload = fetched.read_frame().await.unwrap().unwrap();
	let frame = hang::container::Frame::decode(payload.payload).unwrap();
	assert!(
		frame.payload.starts_with(&[0, 0, 0, 1]) || frame.payload.starts_with(&[0, 0, 1]),
		"hardware rung output is not Annex-B"
	);
	while fetched.read_frame().await.unwrap().is_some() {}
	assert_eq!(fetched.frame_count(), 5, "hardware transcode dropped frames");

	transcoder.abort();
}

/// A progressive SPS leaves no hardware field hint for forced filtering.
#[cfg_attr(target_os = "linux", ignore = "requires NVIDIA NVDEC and NVENC; run just rs nvidia")]
#[cfg_attr(target_os = "windows", ignore = "requires DXVA decode")]
#[tokio::test(start_paused = true)]
async fn deinterlace_mislabelled_hardware() {
	#[cfg(not(target_os = "linux"))]
	if !hardware_available() {
		return;
	}
	deinterlace::mislabelled(hardware_config()).await;
}

/// 1080i MBAFF, IDR + P. The stream reports bottom field first. Either
/// field is a valid single-rate reference. Generated with libx264 using
/// `-f lavfi -i "nullsrc=s=1920x1080:r=30,geq=lum='if(lt(X,960),if(mod(Y,2),210,40),170)':cb=128:cr=128"`
/// and `-frames:v 2 -c:v libx264 -x264-params interlaced=1:tff=1:bframes=0:aud=1 -crf 14 -f h264`.
#[cfg_attr(target_os = "linux", ignore = "requires NVIDIA NVDEC and NVENC; run just rs nvidia")]
#[cfg_attr(target_os = "windows", ignore = "requires interlaced DXVA decode")]
#[tokio::test(start_paused = true)]
async fn deinterlace_1080i_before_scaling() {
	#[cfg(not(target_os = "linux"))]
	if !hardware_available() {
		return;
	}
	let sample = bytes::Bytes::from_static(include_bytes!("../../../moq-video/src/decode/test_data/1080i.h264"));
	let second = sample.windows(5).rposition(|nal| nal == [0, 0, 0, 1, 9]).unwrap();
	deinterlace::verify(
		hardware_config(),
		true,
		[sample.slice(..second), sample.slice(second..)],
		720,
	)
	.await;
}
