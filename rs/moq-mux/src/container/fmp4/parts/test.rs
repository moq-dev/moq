pub(crate) use crate::test_support::fmp4_parts::*;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{VideoCodec, VideoConfig};

use crate::container::Frame;
use crate::container::fmp4::Muxer;

/// A CMAF fragment carries several samples in one wire frame, each going into the parts as it
/// would fed whole, so a part may end inside a fragment or span two.
#[tokio::test]
async fn cmaf_fragments_read_into_the_parts_their_samples_cut() {
	use hang::catalog::Container;

	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(30.0);
	let trak = crate::container::fmp4::synthesize_video_trak(1, 1_000_000, &config, None).unwrap();
	let trex = mp4_atom::Trex {
		track_id: 1,
		default_sample_description_index: 1,
		..Default::default()
	};
	config.container = Container::Cmaf {
		init: crate::container::fmp4::encode_init(None, vec![trak], vec![trex]).unwrap(),
	};
	let info = moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MICRO)
		.with_max_age(None);
	let track = moq_net::broadcast::Info::new()
		.produce()
		.create_track("v", info)
		.unwrap();
	let mut subscriber = track.subscribe(None).ordered();

	let sample = |index: u64| Frame {
		timestamp: at(10_000_000 + index * 1_000_000 / 30),
		decode: None,
		payload: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
		keyframe: index == 0,
		duration: Some(at(33_333)),
	};
	let fragment = |indices: std::ops::Range<u64>| {
		let info = crate::container::fmp4::FragmentInfo {
			timescale: moq_net::Timescale::MICRO,
			track_id: 1,
			sequence_number: indices.start as u32,
			kind: crate::container::fmp4::Kind::Video,
		};
		let samples: Vec<_> = indices.clone().map(sample).collect();
		let bytes = crate::container::fmp4::encode_fragment(info, &samples).unwrap();
		moq_net::frame::Frame::new(samples[0].timestamp, bytes)
	};
	let mut group = track.append_group(fragment(0..13)).unwrap();
	group.write_frame(fragment(13..30)).unwrap();
	group.finish().unwrap();
	let _finished = track.finish().unwrap();

	let group = subscriber.next_group().await.unwrap().expect("a group");
	let [read, fed] = read_both(|| Muxer::video(&config).unwrap(), &[group], Duration::from_millis(100)).await;
	let counts: Vec<_> = read.iter().map(|part| samples(&part.bytes).len()).collect();
	assert_eq!(
		counts,
		[4, 4, 4, 4, 4, 4, 4, 2],
		"a part ends inside each fragment, and the fourth spans both"
	);
	assert_eq!(joined(&read), joined(&fed));
}
