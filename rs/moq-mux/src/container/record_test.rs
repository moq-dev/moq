//! What an export or import accepts of the avcC or hvcC a catalog carries.

use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{H264, VideoCodec, VideoConfig};

use super::fmp4::{self, Muxer};
use super::source::ExportSource;
use super::test_util::Live;
use crate::codec::annexb::{Error, InBandCodec, test::records};

/// A rendition of `codec` carrying `record`, which nothing has to parse to learn its size.
fn config(codec: InBandCodec, record: Vec<u8>) -> VideoConfig {
	let codec: VideoCodec = match codec {
		InBandCodec::H264 => H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: false,
		}
		.into(),
		InBandCodec::H265 => {
			crate::codec::h265::config(&crate::codec::h265::fixtures::hvcc())
				.unwrap()
				.codec
		}
	};
	let mut config = VideoConfig::new(codec);
	(config.coded_width, config.coded_height) = (Some(1280), Some(720));
	config.description = Some(Bytes::from(record));
	config
}

/// Whichever parser met the record first reports the same error.
pub(crate) fn assert_too_large<T: std::fmt::Debug>(refused: crate::Result<T>) {
	use crate::codec::{h264, h265};
	match refused {
		Err(
			crate::Error::Annexb(err)
			| crate::Error::H264(h264::Error::Annexb(err))
			| crate::Error::H265(h265::Error::Annexb(err)),
		) => assert!(matches!(err, Error::ParameterSetsTooLarge(_)), "{err:?}"),
		refused => panic!("{refused:?}"),
	}
}

/// An export repeats the record on its keyframes, so it holds one to the limit of the sets a track
/// carries in band, whether or not it parses the record.
#[tokio::test(start_paused = true)]
async fn exports_take_records_up_to_the_limit() {
	let live = Live::avc3();
	let source = live.source().await;
	for (codec, fits, over) in records() {
		let take = |config: &VideoConfig| {
			[
				ExportSource::new(
					&source,
					"video",
					crate::container::MediaSpec::Video(config),
					Default::default(),
				)
				.map(drop),
				ExportSource::new(
					&source,
					"video",
					crate::container::MediaSpec::RawVideo(config),
					Default::default(),
				)
				.map(drop),
				Muxer::video(config).map(drop),
			]
		};
		for taken in take(&config(codec, fits)) {
			taken.unwrap();
		}
		for refused in take(&config(codec, over)) {
			assert_too_large(refused);
		}
	}
}

/// A record that replaces the one an fMP4 export subscribed with is held to the limit too.
#[tokio::test(start_paused = true)]
async fn a_replaced_record_is_held_to_the_limit() {
	for (codec, fits, over) in records() {
		let mut live = Live::new("video", |catalog, name| {
			catalog
				.modify(None)
				.unwrap()
				.video
				.renditions
				.insert(name, config(codec, fits));
		});
		let name = live.track.name().to_string();
		// VP8 of no known size keeps the init from being written.
		let _pending = live.add_track("pending", |catalog, name| {
			let config = VideoConfig::new(VideoCodec::VP8);
			catalog.modify(None).unwrap().video.renditions.insert(name, config);
		});
		let mut export = fmp4::Export::new(live.source().await, live.catalog_stream().await);
		let waiting = kio::clock::timeout(Duration::from_secs(1), export.next()).await;
		assert!(waiting.is_err(), "{waiting:?}");

		let mut catalog = live.catalog.modify(None).unwrap();
		catalog.video.renditions.get_mut(&name).unwrap().description = Some(over.into());
		drop(catalog);
		let refused = kio::clock::timeout(Duration::from_secs(1), export.next()).await;
		assert_too_large(refused.expect("the export noticed the record"));
	}
}

/// No export takes a larger record, so an import publishes none.
#[test]
fn an_fmp4_import_takes_records_up_to_the_limit() {
	let _clock = crate::clock::mock();
	for (codec, fits, over) in records() {
		let take = |record: Vec<u8>| {
			let config = config(codec, record);
			let trak = fmp4::synthesize_video_trak(1, 90_000, &config, config.description.as_deref()).unwrap();
			let trex = mp4_atom::Trex {
				track_id: 1,
				default_sample_description_index: 1,
				..Default::default()
			};
			let init = fmp4::encode_init(None, vec![trak], vec![trex]).unwrap();
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			fmp4::Import::new(broadcast, catalog.reserve()).decode(&init)
		};
		take(fits).unwrap();
		assert_too_large(take(over));
	}
}

/// The bytes of the SPS that [`changing_records`] keeps in every record.
pub(crate) const LARGE_SPS: usize = 60_000;

/// Frames a millisecond apart in one group, each read under a config record of its own.
pub(crate) fn changing_records(reorder: Option<u8>) -> Live {
	let mut live = Live::new("video", |catalog, name| {
		Live::insert_avc3(catalog, name.clone());
		let mut catalog = catalog.modify(None).unwrap();
		catalog.video.renditions.get_mut(&name).unwrap().reorder = reorder;
	});
	let sps = [&[0x67, 0x42, 0xc0, 0x1f, 0xde][..], &vec![0xff; LARGE_SPS - 5]].concat();
	for index in 0..900u16 {
		let [high, low] = index.to_be_bytes();
		let pps = [0x68, 0xce, high, low, 0x80];
		let nals: &[&[u8]] = match index {
			0 => &[&sps, &pps, &[0x65, 0x88, 0x84, 0x21]],
			_ => &[&pps, &[0x41, 0x9a, 0x02, 0x03]],
		};
		let nals: Vec<_> = nals.iter().map(|nal| Bytes::copy_from_slice(nal)).collect();
		let frame = super::Frame {
			timestamp: moq_net::Timestamp::from_millis(index.into()).unwrap(),
			decode: None,
			duration: None,
			payload: crate::codec::annexb::build_prefix(&nals),
			keyframe: index == 0,
		};
		live.track.write(frame).unwrap();
	}
	live
}
