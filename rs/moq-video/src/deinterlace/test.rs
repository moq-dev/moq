use super::*;
use crate::{Color, Size};

#[test]
fn deinterlace_interpolates_each_plane_in_place() {
	let rows = [10, 220, 30, 220, 70, 220];
	let mut data: Vec<_> = rows.into_iter().flat_map(|y| [y; 2]).collect();
	data.extend([20, 230, 80, 90, 230, 100]);
	let mut pixels = I420::new(Size::new(2, 6), data).unwrap().with_color(Color::BT709);
	interpolate(&mut pixels);
	assert_eq!(
		pixels.data(),
		&[10, 10, 20, 20, 30, 30, 50, 50, 70, 70, 70, 70, 20, 50, 80, 90, 95, 100]
	);
	assert_eq!(pixels.color(), Some(Color::BT709));
}

#[test]
fn deinterlace_follows_the_presented_sequence() {
	use crate::decode::{self, backend::probe};
	use bytes::Bytes;
	use moq_net::Timestamp;

	let fields = Bytes::from_static(include_bytes!("../decode/test_data/1080i.h264"));
	let progressive = Bytes::from_static(include_bytes!("../decode/test_data/idr_64x64_blue_2f.h264"));
	let mut video = moq_mux::codec::h264::config(&progressive).unwrap();
	for (catalog, mode, expected) in [
		(false, Deinterlace::Auto, [0xf0, 0x80, 0xf0]),
		(true, Deinterlace::Auto, [0x80; 3]),
		(true, Deinterlace::Off, [0xf0; 3]),
		(false, Deinterlace::Always, [0x80; 3]),
	] {
		video.interlaced = catalog;
		let mut config = decode::Config::new();
		config.backend = decode::Backend::Named(probe::BUFFERED_NAME.into());
		config.deinterlace = mode;
		let mut decoder = decode::Decoder::new(&video, &config).unwrap();
		let mut output = Vec::new();
		for (i, unit) in [&progressive, &fields, &progressive].into_iter().enumerate() {
			output.extend(
				decoder
					.decode_all(unit, Timestamp::from_millis(i as u64).unwrap(), true)
					.unwrap(),
			);
		}
		output.extend(decoder.flush_all().unwrap());
		let rows: Vec<_> = output
			.into_iter()
			.map(|frame| {
				let pixels = frame.surface.into_i420().unwrap();
				pixels.data()[pixels.width() as usize]
			})
			.collect();
		assert_eq!(rows, expected, "{catalog} {mode:?}");
	}
}

#[cfg(all(target_os = "linux", feature = "vaapi"))]
#[test]
fn deinterlace_refuses_vaapi_before_loading_the_driver() {
	let video = moq_mux::codec::h264::config(include_bytes!("../decode/test_data/1080i.h264")).unwrap();
	assert!(video.interlaced);
	let mut config = crate::decode::Config::new();
	config.backend = crate::decode::Backend::Named("vaapi".into());
	assert!(matches!(
		crate::decode::Decoder::new(&video, &config),
		Err(crate::Error::UnsupportedCodec(_))
	));
}

/// Apple surface-only consumers need NV12 with the stream's color space.
/// The probe's small buffer alone would suggest BT.601 instead of BT.709.
#[cfg(apple)]
#[test]
fn deinterlace_keeps_native_nv12() {
	use crate::decode::{self, backend::probe};
	use bytes::Bytes;
	use moq_net::Timestamp;

	let _probe = probe::native_exclusive();
	let unit = Bytes::from_static(include_bytes!("../decode/test_data/1080i.h264"));
	let video = moq_mux::codec::h264::config(&unit).unwrap();
	let mut config = decode::Config::new();
	config.backend = decode::Backend::Named(probe::NATIVE_NAME.into());
	let mut decoder = decode::Decoder::new(&video, &config).unwrap();
	decoder.decode(&unit, Timestamp::from_micros(0).unwrap(), true).unwrap();
	let frame = decoder.receive().unwrap().unwrap();
	assert!(matches!(frame.surface, crate::Surface::PixelBuffer(_)));
	let pixels = frame.surface.into_i420().unwrap();
	assert_eq!(pixels.color(), Some(Color::BT709));
	assert_eq!(pixels.data()[pixels.width() as usize], 0x80);
}
