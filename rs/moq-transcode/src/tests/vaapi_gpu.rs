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
			..Default::default()
		},
		source: None,
		..Default::default()
	}
}

/// An HEVC 1080p60 source at 6 Mbps gets an H.264 fallback at its own size and rate though that
/// costs 8 Mbps, and a 720p30 rung with no codec set that it opts into H.264's fallback tier, both
/// ranked below the source; an H.265 720p30 rung beside
/// the H.264 one is probed, named and served in its own codec at the source's rank. An AV1 720p30
/// rung is another fallback, left out alone on a device that encodes no AV1. VA-API decodes the
/// source and encodes every rung, so the whole ladder runs through the hardware.
#[ignore = "requires VA-API H.265 encode and decode; run just rs gpu"]
#[tokio::test]
async fn an_hevc_source_feeds_h264_fallback_rungs() {
	use moq_video::encode::Codec::{Av1, H264, H265};
	kio::clock::host_time(); // Real hardware codecs, timed on the host clock.
	const FPS: u64 = 60;
	const FRAMES: u64 = 8;
	let at = |index: u64| index * 1_000_000 / FPS;
	let device = moq_video::Device::Render(std::env::var_os("VAAPI_TEST_DEVICE").expect("run just rs gpu").into());

	// The source: gray 1080p60 HEVC from the same hardware, as one group.
	let mut encode = moq_video::encode::Config::new(1920, 1080, moq_video::FrameRate::new(60, 1).unwrap());
	encode.codec = H265;
	encode.bitrate = Some(moq_net::bandwidth::Rate::from_bps(6_000_000));
	encode.backend = moq_video::encode::Backend::Named("vaapi".to_string());
	encode.device = device.clone();
	let mut rendition = encode.probe().await.unwrap();
	rendition.bitrate = Some(6_000_000);
	rendition.framerate = Some(60.0);
	let mut encoder = moq_video::encode::Encoder::new(&encode).unwrap();
	encoder.cut().unwrap();
	let gray = vec![0x80u8; 1920 * 1080 * 4];
	for index in 0..FRAMES {
		let surface = moq_video::Surface::rgba(&gray, moq_video::Size::new(1920, 1080)).unwrap();
		let timestamp = moq_net::Timestamp::from_micros(at(index)).unwrap();
		encoder.encode(&moq_video::Frame::new(timestamp, surface)).unwrap();
	}
	encoder.flush().unwrap();
	let mut frames = Vec::new();
	while let Some(encoded) = encoder.receive().unwrap() {
		frames.push(hang::container::Frame {
			timestamp: encoded.timestamp,
			payload: encoded.payload,
		});
	}
	assert_eq!(frames.len(), FRAMES as usize, "the source encoder dropped frames");
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	catalog.modify(None).unwrap().video.insert("video", rendition).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	media_group(&track, Open::Append, frames).finish().unwrap();

	let mut probe = moq_video::encode::Config::new(1280, 720, moq_video::FrameRate::new(30, 1).unwrap());
	probe.codec = Av1;
	probe.backend = encode.backend.clone();
	probe.device = device.clone();
	let av1 = probe.probe().await;
	if let Err(err) = &av1 {
		eprintln!("no AV1 encoder, so its rung must be left out: {err}");
	}

	let rung = |short_side, bps, codec, max: Option<u32>| {
		let mut rung = Rung::new(short_side, moq_net::bandwidth::Rate::from_bps(bps));
		rung.codec = codec;
		rung.max_framerate = max.map(|fps| moq_video::FrameRate::new(fps, 1).unwrap());
		rung
	};
	let ladder = Ladder::new([
		rung(1080, 8_000_000, Some(H264), None),
		rung(720, 2_500_000, None, Some(30)),
		rung(720, 2_500_000, Some(H265), Some(30)),
		rung(720, 1_500_000, Some(Av1), Some(30)),
	])
	.unwrap();
	let config = Config {
		ladder,
		codec_fallback: true,
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Named("vaapi".to_string()),
			device: device.clone(),
			..Default::default()
		},
		decoder: crate::Decoder {
			backend: moq_video::decode::Backend::Named("vaapi".to_string()),
			device,
			..Default::default()
		},
		source: None,
		..Default::default()
	};
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(broadcast.consume(), output, config).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let task = tokio::spawn(transcoder.run());
	let derived = await_timed(&mut catalogs, |snapshot| !snapshot.video.renditions.is_empty())
		.await
		.value;
	assert_eq!(derived.video.renditions.len(), if av1.is_ok() { 4 } else { 3 });

	let mut expected = vec![
		("video/1080p", H264, (1920, 1080), 60.0, -1, 1),
		("video/720p", H264, (1280, 720), 30.0, -1, 2),
		("video/720p-h265", H265, (1280, 720), 30.0, 0, 2),
	];
	if av1.is_ok() {
		expected.push(("video/720p-av1", Av1, (1280, 720), 30.0, -1, 2));
	}
	for (name, codec, size, framerate, preference, divisor) in expected {
		let entry = &derived.video.renditions[name];
		let advertised = match entry.codec {
			hang::catalog::VideoCodec::H264(_) => H264,
			hang::catalog::VideoCodec::H265(_) => H265,
			hang::catalog::VideoCodec::AV1(_) => Av1,
			ref other => panic!("{name} advertises {other}"),
		};
		assert_eq!(advertised, codec, "{name}");
		assert_eq!(
			(entry.coded_width, entry.coded_height),
			(Some(size.0), Some(size.1)),
			"{name}"
		);
		assert_eq!(entry.framerate, Some(framerate), "{name}");
		assert_eq!(entry.preference, preference, "{name}");

		let mut group = consumer.track(name).unwrap().fetch_group(0, None).await.unwrap();
		let mut timestamps = Vec::new();
		let mut first = None;
		while let Some(payload) = group.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(payload.payload).unwrap();
			timestamps.push(frame.timestamp.as_micros().unwrap() as u64);
			first.get_or_insert(frame.payload);
		}
		let expected: Vec<_> = (0..FRAMES).step_by(divisor).map(at).collect();
		assert_eq!(timestamps, expected, "{name} kept the wrong pictures");
		// Each group opens on an IDR with its parameter sets in band, in the rung's own codec.
		let first = first.expect("an empty group");
		let opens = match codec {
			H264 => nal_types(&first).contains(&5),
			Av1 => moq_mux::codec::av1::config(&first).is_ok(),
			// The first slice, past the parameter sets, is IDR_W_RADL or IDR_N_LP.
			_ => (0..first.len() - 3)
				.filter(|&i| first[i..i + 3] == [0, 0, 1])
				.map(|i| (first[i + 3] >> 1) & 0x3f)
				.find(|nal| *nal < 32)
				.is_some_and(|nal| nal == 19 || nal == 20),
		};
		assert!(opens, "{name} does not open on a keyframe in its codec");
	}
	task.abort();
}

/// A fetched group drains VAAPI before finishing, so its buffered tail is
/// encoded into that group rather than dropped with the decoder.
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
#[tokio::test(start_paused = true)]
async fn vaapi_fetch_keeps_the_buffered_tail() {
	let source = source_broadcast(1, 5);
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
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

/// A pull handle alone drives a VA-API decode with no rung, and a reader holding on to a
/// picture while a whole GOP decodes behind it never stalls the decoder: the slot gives each
/// superseded surface back as the next one lands.
#[ignore = "requires VA-API H.264 decode; run just rs gpu"]
#[tokio::test(start_paused = true)]
async fn vaapi_pull_holds_no_more_than_the_newest_surface() {
	let source = source_catalog(320, 240);
	let wanted = source._track.demand();
	let output = moq_net::broadcast::Info::default().produce();
	let transcoder = Transcoder::new(source.broadcast.consume(), output, config()).unwrap();
	let mut decoded = transcoder.decoded();
	let task = tokio::spawn(transcoder.run());
	rung::until_wanted(&wanted, true).await.unwrap();

	// Longer than a decoder's surface pool, which a queue of pictures would exhaust.
	media_group(&source._track, Open::Append, frames(0, 120))
		.finish()
		.unwrap();
	let held = decoded.next().await.unwrap();
	let last = super::decoded::pull_until(&mut decoded, 119).await;
	assert_eq!(last.size(), held.size());
	task.abort();
}
