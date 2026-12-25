use super::*;
use bytes::Bytes;
use moq_video::{I420, Size, Surface};

/// A progressive bitstream carrying alternating fields. A size change could
/// hide the comb by averaging rows, so check this at native resolution.
#[tokio::test(start_paused = true)]
async fn always_filters_mislabelled_video() {
	let mut config = Config::default();
	config.encoder.backend = moq_video::encode::Backend::Software;
	config.decoder.backend = moq_video::decode::Backend::Software;
	mislabelled(config).await;
}

pub(super) async fn mislabelled(mut config: Config) {
	let size = Size::new(320, 240);
	let mut pixels = vec![128; I420::len(size).unwrap()];
	for (i, row) in pixels[..320 * 240].as_chunks_mut::<320>().0.iter_mut().enumerate() {
		row[..160].fill(if i % 2 == 0 { 40 } else { 210 });
		row[160..].fill(170);
	}
	let mut encode = moq_video::encode::Config::new(320, 240, moq_video::FrameRate::new(30, 1).unwrap());
	encode.backend = moq_video::encode::Backend::Software;
	let mut encoder = moq_video::encode::Encoder::new(&encode).unwrap();
	encoder.cut().unwrap();
	let mut packets = Vec::new();
	for i in 0..2 {
		let surface = Surface::I420(I420::new(size, pixels.clone()).unwrap());
		let frame = moq_video::Frame::new(moq_net::Timestamp::from_micros(i * FRAME).unwrap(), surface);
		encoder.encode(&frame).unwrap();
		while let Some(packet) = encoder.receive().unwrap() {
			packets.push(packet.payload);
		}
	}
	encoder.flush().unwrap();
	while let Some(packet) = encoder.receive().unwrap() {
		packets.push(packet.payload);
	}

	config.deinterlace = Deinterlace::Always;
	verify(config, false, packets.try_into().unwrap(), 240).await;
}

/// Fetch two independently decodable groups and check the re-encoded pixels,
/// not just the progressive flag. Both sources have a combed left half and
/// a steady grey right half.
pub(super) async fn verify(mut config: Config, interlaced: bool, packets: [Bytes; 2], side: u32) {
	let mut source = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut source, Default::default()).unwrap();
	let mut video = moq_mux::codec::h264::config(&packets[0]).unwrap();
	assert_eq!(video.interlaced, interlaced);
	video.framerate = Some(30.0);
	catalog.modify(None).unwrap().video.insert("video", video).unwrap();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let starts = [FRAME, 3 * FRAME];
	for start in starts {
		let frames = packets
			.iter()
			.enumerate()
			.map(|(i, payload)| hang::container::Frame {
				timestamp: moq_net::Timestamp::from_micros(start + i as u64 * FRAME).unwrap(),
				payload: payload.clone(),
			})
			.collect();
		media_group(&track, Open::Append, frames).finish().unwrap();
	}

	config.ladder = Ladder::new([Rung::new(side, moq_net::bandwidth::Rate::from_bps(2_000_000))]).unwrap();
	let output = moq_net::broadcast::Info::default().produce();
	let consumer = output.consume();
	let transcoder = Transcoder::new(source.consume(), output, config).unwrap();
	let task = tokio::spawn(transcoder.run());
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(consumer.track(hang::Catalog::DEFAULT_NAME).unwrap());
	let name = format!("video/{side}p");
	let snapshot = await_timed(&mut catalogs, |c| c.video.renditions.contains_key(&name))
		.await
		.value;
	let entry = &snapshot.video.renditions[&name];
	assert!(!entry.interlaced);
	assert_eq!(entry.framerate, Some(30.0));
	assert_eq!(entry.coded_height, Some(side));
	let rung = consumer.track(&name).unwrap();
	for start in starts {
		let mut fetched = rung.fetch_group(start, None).await.unwrap();
		assert_eq!(fetched.start, start);
		let mut encoded = Vec::new();
		while let Some(packet) = fetched.read_frame().await.unwrap() {
			encoded.push(hang::container::Frame::decode(packet.payload).unwrap());
		}
		assert_eq!(encoded.len(), 2);
		assert!(nal_types(&encoded[0].payload).contains(&5));
		let mut decode = moq_video::decode::Config::new();
		decode.backend = moq_video::decode::Backend::Software;
		decode.deinterlace = Deinterlace::Off;
		let mut decoder = moq_video::decode::Decoder::new(entry, &decode).unwrap();
		let mut decoded = Vec::new();
		for (i, packet) in encoded.iter().enumerate() {
			assert_eq!(
				packet.timestamp.as_micros().unwrap(),
				(start + i as u64 * FRAME) as u128
			);
			decoder.decode(&packet.payload, packet.timestamp, i == 0).unwrap();
			while let Some(frame) = decoder.receive().unwrap() {
				decoded.push(frame);
			}
		}
		decoder.flush().unwrap();
		while let Some(frame) = decoder.receive().unwrap() {
			decoded.push(frame);
		}
		assert_eq!(decoded.len(), 2);
		for frame in decoded {
			let pixels = frame.surface.into_i420().unwrap();
			let w = pixels.width() as usize;
			let h = pixels.height() as usize;
			let field = pixels.data()[w / 4];
			assert!(
				field.abs_diff(40) < 12 || field.abs_diff(210) < 12,
				"fields blended: {field}"
			);
			for row in pixels.data()[..w * h].chunks_exact(w) {
				assert!(row[w / 4].abs_diff(field) < 12, "combed row: {} vs {field}", row[w / 4]);
				assert!(row[3 * w / 4].abs_diff(170) < 12);
			}
		}
	}
	task.abort();
}
