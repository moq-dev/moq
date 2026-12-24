use super::super::{convert, frame_data_size};
use super::*;

#[test]
fn window_excludes_transparent_padding() {
	let layout = FrameLayout {
		stride: 28,
		width: 6,
		height: 4,
		source_height: 4,
	};
	let mut pixels = [0; 112];
	for y in 1..3 {
		for x in 1..5 {
			let start = y * 28 + x * 4;
			pixels[start..start + 4].copy_from_slice(&[255, 0, 255, 255]);
		}
	}
	let region = spa::utils::Region {
		position: spa::utils::Point { x: 1, y: 1 },
		size: spa::utils::Rectangle { width: 4, height: 2 },
	};
	let format = VideoFormat::RGBA;
	let (origin, offset, layout) = apply(layout, format, region).unwrap();
	assert_eq!(origin, (1, 1));
	let end = offset + frame_data_size(format, layout).unwrap();
	let frame = convert(format, &pixels[offset..end], layout, None).unwrap();
	assert_eq!((frame.width(), frame.height()), (4, 2));
	assert!(frame.y().iter().all(|&y| y == frame.y()[0] && y > 16));
}

#[test]
fn nv12_crop_offsets_both_planes() {
	let layout = FrameLayout {
		stride: 4,
		width: 4,
		height: 4,
		source_height: 4,
	};
	let region = spa::utils::Region {
		position: spa::utils::Point { x: 2, y: 2 },
		size: spa::utils::Rectangle { width: 2, height: 2 },
	};
	let data: Vec<u8> = (0..24).collect();
	let (origin, offset, layout) = apply(layout, VideoFormat::NV12, region).unwrap();
	assert_eq!(origin, (2, 2));
	let frame = convert(VideoFormat::NV12, &data[offset..], layout, None).unwrap();
	assert_eq!(frame.y(), &[10, 11, 14, 15]);
	assert_eq!(frame.u(), &[22]);
	assert_eq!(frame.v(), &[23]);
}

#[test]
fn odd_nv12_origin_keeps_only_complete_chroma_cells() {
	let layout = FrameLayout {
		stride: 4,
		width: 4,
		height: 4,
		source_height: 4,
	};
	let region = spa::utils::Region {
		position: spa::utils::Point { x: 1, y: 1 },
		size: spa::utils::Rectangle { width: 3, height: 3 },
	};
	let (origin, offset, layout) = apply(layout, VideoFormat::NV12, region).unwrap();
	assert_eq!(origin, (2, 2));
	assert_eq!((offset, layout.width, layout.height), (10, 2, 2));
}
