use super::{Frame, I420, Surface};
use crate::color::Range;
use crate::{Color, Size};

/// Buffers and sizes that aren't exactly one 4:2:0 picture are refused at construction: the plane
/// splits and the platform uploads index blindly, so a public picture has to be impossible to build
/// malformed. Byte counts too large for the host fail before anything is allocated for them.
#[test]
fn malformed_pictures_are_refused() {
	let size = Size::new(64, 32);
	let len = I420::len(size).unwrap();
	let huge = Size::new(u32::MAX - 1, u32::MAX - 1);
	let i420 = |size, len| I420::new(size, vec![0; len]).is_ok();
	assert!(i420(size, len));
	assert!(!i420(size, len - 1) && !i420(size, 0));
	assert!(!i420(Size::new(0, 32), 0) && !i420(huge, 0));
	assert!(I420::len(Size::new(63, 32)).is_err() && I420::len(huge).is_err());

	let rgba = |size, len| Surface::rgba(&vec![0x80; len], size).is_ok();
	assert!(rgba(size, 64 * 32 * 4));
	assert!(!rgba(size, 64 * 32 * 4 - 4));
	assert!(!rgba(Size::new(32, 32), 64 * 32 * 4));
	assert!(!rgba(Size::new(0, 32), 64 * 32 * 4) && !rgba(huge, 0));

	for (layout, bytes, convert) in PACKED {
		let ok = |len: usize, stride: u32, size| convert(&vec![0; len], stride, size, Color::BT601).is_ok();
		let (row, size) = (6 * bytes, Size::new(6, 4));
		assert!(ok(row * 4, row as u32, size), "{layout}");
		assert!(!ok(row * 4 - 1, row as u32, size), "{layout}: short buffer");
		assert!(!ok(row * 4, row as u32 - 1, size), "{layout}: stride below a row");
		assert!(
			!ok(row * 4 + 30, row as u32 + 10, size),
			"{layout}: last row without its padding"
		);
		for size in [Size::new(5, 4), Size::new(6, 3), Size::new(0, 4)] {
			assert!(!ok(row * 4, row as u32, size), "{layout}: {size}");
		}
		for stride in [0, 1, u32::MAX] {
			assert!(
				!ok(0, stride, Size::new(u32::MAX - 1, 1 << 31)),
				"{layout}: stride {stride}"
			);
		}
	}
}

type Convert = fn(&[u8], u32, Size, Color) -> Result<I420, crate::Error>;

/// The packed layouts the public conversions take, with their bytes per pixel.
const PACKED: [(&str, usize, Convert); 3] = [
	("rgb", 3, I420::from_rgb),
	("rgba", 4, I420::from_rgba),
	("bgra", 4, I420::from_bgra),
];

/// Any picture, in any packed layout and with any row padding, converts to the requested space's own
/// values for its pixels, each chroma sample covering the average of its whole 2x2 block, and is
/// labelled with that space whatever its size would infer. The label is the one the way back reads:
/// a picture without detail finer than a chroma sample returns through [`Surface::to_rgba`] as it
/// went in. `color`'s own tests hold the coefficients to the textbook values.
#[test]
fn packed_pixels_round_trip_through_the_requested_space() {
	let spaces = [Color::BT601, Color::BT709].map(|space| [space, space.with_range(Range::Full)]);
	let mut state = 0x9e37_79b9_7f4a_7c15_u64;
	let mut below = |bound: usize| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		(state % bound as u64) as usize
	};
	for case in 0..200 {
		let (width, height) = (2 + 2 * below(20), 2 + 2 * below(20));
		let size = Size::new(width as u32, height as u32);
		let color = spaces.as_flattened()[below(4)];
		let (layout, bytes, convert) = PACKED[case % 3];
		let blocky = case % 2 == 0;
		let mut pixels = vec![[0u8; 3]; width * height];
		for index in 0..pixels.len() {
			let corner = index / width / 2 * 2 * width + index % width / 2 * 2;
			pixels[index] = match blocky && corner != index {
				true => pixels[corner],
				false => [0; 3].map(|_| below(256) as u8),
			};
		}
		let padding = below(12);
		let mut packed = Vec::new();
		for row in pixels.chunks(width) {
			packed.extend(row.iter().flat_map(|&[r, g, b]| match layout {
				"bgra" => vec![b, g, r, 255],
				_ => [r, g, b, 255][..bytes].to_vec(),
			}));
			packed.extend(std::iter::repeat_n(0xee, padding));
		}

		let i420 = convert(&packed, (width * bytes + padding) as u32, size, color).unwrap();
		let what = format!("case {case}: {layout} {size} {color:?}");
		assert_eq!(i420.color(), Some(color), "{what}");
		let near = |got: u8, want: u8, plane| assert!(got.abs_diff(want) <= 1, "{what}: {plane} {got}, want {want}");
		for (pixel, y) in pixels.iter().zip(i420.y()) {
			near(*y, color.coefficients().apply(*pixel)[0], "Y");
		}
		for block in 0..i420.u().len() {
			let corner = block / (width / 2) * 2 * width + block % (width / 2) * 2;
			let block_pixels = [corner, corner + 1, corner + width, corner + width + 1].map(|index| pixels[index]);
			let average = [0, 1, 2].map(|c| {
				let sum: u32 = block_pixels.iter().map(|pixel| u32::from(pixel[c])).sum();
				((sum + 2) / 4) as u8
			});
			let [_, u, v] = color.coefficients().apply(average);
			near(i420.u()[block], u, "U");
			near(i420.v()[block], v, "V");
		}

		if blocky {
			let back = Surface::I420(i420).to_rgba(&crate::convert::Config::default()).unwrap();
			for (pixel, out) in pixels.iter().zip(back.data().as_chunks::<4>().0) {
				let worst = (0..3).map(|c| pixel[c].abs_diff(out[c])).max().unwrap();
				assert!(worst <= 3, "{what}: {pixel:?} came back as {out:?}");
			}
		}
	}
}

/// Only a conversion that picks a matrix names a color space: pixels handed over as they are leave
/// it open, and a resize carries a label it was given. An unlabelled source means what every player
/// infers from its size, so a resize that would change the guess names the space it came from:
/// unlabelled 720p is BT.709, which 480p would read as BT.601. Mislabelling tints saturated colors.
#[test]
fn a_resize_keeps_the_space_its_samples_are_in() {
	let config = crate::resize::Config::default();
	let hd = Size::new(1280, 720);
	let raw = || I420::new(hd, vec![0x80; I420::len(hd).unwrap()]).unwrap();
	let full = Color::BT601.with_range(Range::Full);
	assert_eq!(raw().color(), None);
	for (source, scaled) in [(raw(), Color::BT709), (raw().with_color(full), full)] {
		let frame = Frame::new(moq_net::Timestamp::from_micros(1234).unwrap(), Surface::I420(source));
		let small = frame.resize(Size::new(640, 480), &config).unwrap();
		assert_eq!(small.surface.color(), Some(scaled));
		assert_eq!((small.size(), small.timestamp), (Size::new(640, 480), frame.timestamp));
	}
}

/// V4L2 hands back YUYV already in the camera's color space, so the 4:2:2 ->
/// 4:2:0 chroma resample must not claim it is BT.601: a 720p camera is
/// usually BT.709, and mislabeling pins it to the wrong matrix instead of
/// letting the resolution heuristic get it right.
#[cfg(all(target_os = "linux", feature = "capture"))]
#[test]
fn yuyv_capture_keeps_its_color_space_open() {
	let (width, height) = (1280, 720);
	// YUYV packs two pixels into four bytes.
	let yuyv = vec![0u8; width as usize * height as usize * 2];
	let frame = super::I420::from_yuyv(&yuyv, width * 2, Size::new(width, height)).expect("yuyv to i420");
	assert_eq!(frame.color(), None, "a chroma resample names no color space");
}

/// The MJPEG half of camera capture, which the nightly `vivid` lane cannot
/// reach: the driver offers raw formats only. The fixture is one solid red
/// 32x16 baseline JPEG, as a UVC camera would send it.
#[cfg(all(target_os = "linux", feature = "capture"))]
#[test]
fn mjpeg_capture_decodes_at_the_negotiated_size() {
	const RED: &[u8] = include_bytes!("test_data/red_32x16.jpg");
	let size = Size::new(32, 16);
	let frame = super::I420::from_mjpeg(RED, size).expect("mjpeg to i420");
	assert_eq!(frame.size(), size);
	let luma = size.pixels() as usize;
	let (u, v) = frame.data()[luma..].split_at(luma / 4);
	assert!(
		u.iter().all(|&u| u < 128) && v.iter().all(|&v| v > 192),
		"red decodes to low U and high V"
	);

	assert!(
		super::I420::from_mjpeg(RED, Size::new(16, 16)).is_err(),
		"size mismatch"
	);
	assert!(
		super::I420::from_mjpeg(&RED[..RED.len() / 2], size).is_err(),
		"truncated"
	);
}

/// A real frame from a Sony ZV-E10 (MJPEG-only UVC, 4:2:2, sent without an
/// end-of-image marker), byte for byte as the V4L2 and PipeWire paths
/// receive it. Each 80x80 block of the luma, and the mean of each chroma
/// plane, must match ffmpeg's decode of the same file, so a squashed,
/// shifted, or torn picture fails. ffmpeg's full-to-limited range scaling
/// rounds a little higher than the RGB round trip does, up to 4 on a block.
#[cfg(all(target_os = "linux", feature = "capture"))]
#[test]
fn mjpeg_capture_decodes_a_real_camera_frame() {
	const FRAME: &[u8] = include_bytes!("test_data/zv_e10_1280x720.jpg");
	#[rustfmt::skip]
	const FFMPEG_LUMA: [u8; 144] = [
		18, 17, 19, 25, 39, 34, 33, 27, 21, 19, 20, 19, 23, 31, 30, 24,
		18, 18, 20, 24, 29, 26, 35, 28, 56, 21, 36, 25, 27, 30, 31, 27,
		18, 19, 20, 20, 20, 40, 51, 55, 66, 19, 32, 17, 24, 31, 30, 24,
		18, 18, 19, 17, 20, 36, 114, 54, 30, 18, 32, 19, 28, 29, 29, 24,
		17, 18, 17, 18, 19, 48, 121, 69, 39, 20, 26, 21, 23, 26, 20, 22,
		17, 17, 16, 28, 24, 35, 80, 62, 53, 24, 24, 25, 28, 25, 19, 21,
		17, 17, 16, 34, 43, 61, 86, 62, 20, 22, 24, 27, 26, 24, 20, 18,
		19, 18, 16, 21, 38, 27, 54, 30, 18, 18, 24, 20, 22, 19, 17, 20,
		19, 19, 16, 16, 19, 18, 54, 23, 17, 17, 19, 17, 19, 17, 17, 17,
	];
	let size = Size::new(1280, 720);
	let frame = super::I420::from_mjpeg(FRAME, size).expect("camera frame to i420");
	assert_eq!(frame.size(), size);
	let luma = size.pixels() as usize;
	let (width, block) = (1280, 80);
	for (index, want) in FFMPEG_LUMA.iter().enumerate() {
		let (column, row) = (index % 16, index / 16);
		let sum: usize = (0..block)
			.flat_map(|y| (0..block).map(move |x| (row * block + y) * width + column * block + x))
			.map(|offset| usize::from(frame.data()[offset]))
			.sum();
		let got = sum / (block * block);
		assert!(
			got.abs_diff(usize::from(*want)) <= 4,
			"block {column},{row}: {got}, ffmpeg {want}"
		);
	}
	let chroma = luma / 4;
	let mean = |plane: &[u8]| plane.iter().map(|&c| usize::from(c)).sum::<usize>() / chroma;
	let (u, v) = frame.data()[luma..].split_at(chroma);
	assert!(
		mean(u).abs_diff(125) <= 1 && mean(v).abs_diff(133) <= 1,
		"chroma {} {}",
		mean(u),
		mean(v)
	);
}

/// Consuming a CPU surface moves its allocation without dropping the size or
/// color. A transposed image has the same byte count, so bytes alone could not
/// preserve which geometry the caller declared.
#[test]
fn consuming_i420_preserves_type_metadata_and_allocation() {
	let size = Size::new(64, 32);
	let transposed = Size::new(32, 64);
	assert_eq!(I420::len(size).unwrap(), I420::len(transposed).unwrap());

	let pixels = I420::new(size, vec![0x80; I420::len(size).unwrap()])
		.unwrap()
		.with_color(Color::BT709.with_range(Range::Full));
	let allocation = pixels.data().as_ptr();
	let surface = Surface::I420(pixels);
	assert!(matches!(surface.to_i420().unwrap(), std::borrow::Cow::Borrowed(_)));
	let pixels = surface.into_i420().unwrap();

	assert_eq!(pixels.size(), size);
	assert_ne!(pixels.size(), transposed);
	assert_eq!(pixels.color(), Some(Color::BT709.with_range(Range::Full)));
	assert_eq!(pixels.data().as_ptr(), allocation);
	assert_eq!(pixels.into_data().len(), I420::len(size).unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn to_i420_owns_downloaded_native_pixels() {
	use std::borrow::Cow;
	use std::sync::Arc;

	use super::{DmaBuf, DmaBufFrame, DmaBufPlane, DrmFormat};

	struct Native(I420);

	impl DmaBufFrame for Native {
		fn export(&self) -> std::io::Result<std::os::fd::OwnedFd> {
			Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
		}

		fn download_i420(&self) -> Result<I420, crate::Error> {
			Ok(self.0.clone())
		}
	}

	let size = Size::new(64, 32);
	let pixels = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
	let surface = Surface::DmaBuf(DmaBuf {
		format: DrmFormat::YUV420,
		modifier: 0,
		width: size.width,
		height: size.height,
		planes: vec![DmaBufPlane::new(0, size.width)],
		color: None,
		inner: Arc::new(Native(pixels)),
	});

	assert!(matches!(surface.to_i420().unwrap(), Cow::Owned(_)));
}

/// Software decoders may align each plane beyond its visible width. Padding
/// must not leak into the packed fallback or shift a later row.
#[test]
fn decoder_planes_discard_row_padding() {
	let y = [
		1, 2, 3, 4, 200, 201, 202, 5, 6, 7, 8, 203, 204, 205, 9, 10, 11, 12, 206, 207, 208, 13, 14, 15, 16, 209, 210,
		211,
	];
	let u = [21, 22, 220, 221, 23, 24, 222, 223];
	let v = [31, 32, 230, 231, 33, 34, 232, 233];

	let frame = I420::from_planes(&y, &u, &v, 7, 4, Size::new(4, 4)).unwrap();
	assert_eq!(frame.y(), &(1..=16).collect::<Vec<_>>());
	assert_eq!(frame.u(), &[21, 22, 23, 24]);
	assert_eq!(frame.v(), &[31, 32, 33, 34]);

	// The last row may stop at its last sample, but no sooner.
	let size = Size::new(4, 4);
	let trimmed = I420::from_planes(&y[..25], &u[..6], &v[..6], 7, 4, size).unwrap();
	assert_eq!(trimmed.data(), frame.data());
	assert!(I420::from_planes(&y[..24], &u, &v, 7, 4, size).is_err());
	assert!(I420::from_planes(&y, &u, &v[..5], 7, 4, size).is_err());

	let packed = I420::from_planes(frame.y(), frame.u(), frame.v(), 4, 2, size).unwrap();
	assert_eq!(packed.data(), frame.data());
}

/// `into_pixel_buffer` is total: a CPU frame uploads rather than failing, so a
/// renderer never has to write the upload itself. Software-decoded frames take
/// this path.
#[cfg(apple)]
#[test]
fn into_pixel_buffer_uploads_a_cpu_frame() {
	use objc2_core_video::{CVPixelBufferGetHeight, CVPixelBufferGetWidth};

	let size = Size::new(64, 32);
	let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
	let frame = Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::I420(i420));

	let buffer = frame.surface.into_pixel_buffer().expect("upload a CPU frame");
	assert_eq!(CVPixelBufferGetWidth(&buffer.buffer), 64);
	assert_eq!(CVPixelBufferGetHeight(&buffer.buffer), 32);
}

/// A gradient I420 frame with structure in every plane, so resize bugs
/// (plane swaps, stride mistakes) shift the averages measurably.
pub(super) fn gradient_i420(width: u32, height: u32) -> I420 {
	let (w, h) = (width as usize, height as usize);
	let (cw, ch) = (w / 2, h / 2);
	let mut data = vec![0u8; I420::len(Size::new(width, height)).unwrap()];
	let (y, chroma) = data.split_at_mut(w * h);
	let (u, v) = chroma.split_at_mut(cw * ch);
	for row in 0..h {
		for col in 0..w {
			y[row * w + col] = ((col * 255) / w) as u8;
		}
	}
	for row in 0..ch {
		for col in 0..cw {
			u[row * cw + col] = ((row * 255) / ch) as u8;
			v[row * cw + col] = (((row + col) * 255) / (ch + cw)) as u8;
		}
	}
	I420 {
		width,
		height,
		data,
		color: None,
	}
}

/// Mean absolute error between two equal-length planes.
fn mae(a: &[u8], b: &[u8]) -> u64 {
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64
}

/// The CPU resize follows the source gradients at any downscale factor: a
/// horizontal luma ramp stays a ramp, and the chroma ramps follow too.
#[test]
fn i420_resize_follows_gradients() {
	let src = gradient_i420(320, 240);
	let dst = src.resize(Size::new(128, 96)).unwrap();
	assert_eq!((dst.width, dst.height), (128, 96));

	// Reference: the same gradients sampled at the destination geometry.
	let expected = gradient_i420(128, 96);
	assert!(mae(dst.y(), expected.y()) < 4, "luma ramp drifted");
	assert!(mae(dst.u(), expected.u()) < 4, "u ramp drifted");
	assert!(mae(dst.v(), expected.v()) < 4, "v ramp drifted");
}

/// VideoToolbox and the CPU convolution agree on a smooth NV12 gradient.
/// The result remains a pixel buffer, pinning the residency regression.
#[cfg(apple)]
#[test]
fn pixel_buffer_resize_matches_cpu() {
	let src_i420 = gradient_i420(320, 240);
	let src = Surface::PixelBuffer(nv12_surface(&src_i420));
	let scaled = src
		.resize(Size::new(160, 120), &crate::resize::Config::default())
		.unwrap();
	let Surface::PixelBuffer(scaled) = scaled else {
		panic!("VideoToolbox resize downloaded to the CPU");
	};

	let gpu = scaled.download_i420().unwrap();
	let cpu = src_i420.resize(Size::new(160, 120)).unwrap();

	assert_eq!((gpu.width, gpu.height), (160, 120));
	assert!(mae(gpu.y(), cpu.y()) < 4, "GPU and CPU luma disagree");
	assert!(mae(gpu.u(), cpu.u()) < 4, "GPU and CPU u disagree");
	assert!(mae(gpu.v(), cpu.v()) < 4, "GPU and CPU v disagree");
}

/// CPU output downloads a CoreVideo pixel buffer before scaling.
#[cfg(apple)]
#[test]
fn pixel_buffer_resize_can_force_the_cpu() {
	let config = crate::resize::Config {
		output: crate::Output::Cpu,
		..Default::default()
	};
	let source = Surface::PixelBuffer(nv12_surface(&gradient_i420(320, 240)));
	let scaled = source.resize(Size::new(160, 120), &config).unwrap();

	assert!(matches!(scaled, Surface::I420(_)), "CPU resize stayed on the GPU");
}

/// The packed-pixel exit is total for a hardware surface and produces the
/// same image as its CPU representation, including padded CoreVideo rows.
#[cfg(apple)]
#[test]
fn pixel_buffer_converts_to_rgba() {
	let source = gradient_i420(322, 242);
	let expected = Surface::I420(source.clone())
		.to_rgba(&crate::convert::Config::default())
		.unwrap();
	let actual = Surface::PixelBuffer(nv12_surface(&source))
		.to_rgba(&crate::convert::Config::default())
		.unwrap();

	assert_eq!(actual.width(), 322);
	assert_eq!(actual.height(), 242);
	assert_eq!(actual.stride(), 322 * 4);
	assert_eq!(actual.data(), expected.data());
}

/// A pixel buffer that claims a larger picture than CoreVideo allocated is
/// refused rather than read past its planes, and leaves it unlocked.
#[cfg(apple)]
#[test]
fn pixel_buffer_download_refuses_a_size_past_its_planes() {
	let surface = nv12_surface(&gradient_i420(64, 48));
	let oversized = super::apple::PixelBuffer::new(surface.buffer.clone(), 64, 480);
	assert!(oversized.download_i420().is_err());

	// The failed download released its lock, so the buffer still reads.
	assert_eq!(surface.download_i420().unwrap().height, 48);
}

#[cfg(apple)]
use super::apple::nv12_surface;

/// A Direct3D11 texture stays on the GPU by default.
#[cfg(target_os = "windows")]
#[test]
#[ignore = "D3D11 GPU reproducer; VideoProcessorBlt can hang on affected drivers"]
fn d3d11_resize_defaults_to_the_gpu() {
	let Ok(device) = super::d3d11::create_device(None) else {
		eprintln!("skipping: no Direct3D11 hardware device");
		return;
	};
	let Ok(texture) = super::d3d11::upload_i420(&device, &gradient_i420(320, 240)) else {
		eprintln!("skipping: driver will not allocate a usable NV12 texture");
		return;
	};
	if !super::d3d11::supports_nv12_render_target(&device) {
		eprintln!("skipping: driver cannot render to NV12");
		return;
	}

	let scaled = Surface::Texture(texture)
		.resize(crate::Size::new(160, 120), &crate::resize::Config::default())
		.unwrap();
	assert!(
		matches!(scaled, Surface::Texture(_)),
		"Direct3D11 resize downloaded to the CPU"
	);
	assert_eq!((scaled.width(), scaled.height()), (160, 120));
}

/// Direct3D11 resize can be forced onto the CPU.
#[cfg(target_os = "windows")]
#[test]
fn d3d11_resize_can_force_the_cpu() {
	let Ok(device) = super::d3d11::create_device(None) else {
		eprintln!("skipping: no Direct3D11 hardware device");
		return;
	};
	let Ok(texture) = super::d3d11::upload_i420(&device, &gradient_i420(320, 240)) else {
		eprintln!("skipping: driver will not allocate a usable NV12 texture");
		return;
	};

	let config = crate::resize::Config {
		output: crate::Output::Cpu,
		..Default::default()
	};
	let scaled = Surface::Texture(texture)
		.resize(crate::Size::new(160, 120), &config)
		.unwrap();
	assert!(matches!(scaled, Surface::I420(_)), "Direct3D11 resize ignored CPU mode");
}

/// GPU (video processor) and CPU (bilinear convolution) resizes agree on a
/// smooth gradient, so the scaler is scaling rather than merely not failing.
/// Runs on real hardware; skips without a Direct3D11 device.
#[cfg(target_os = "windows")]
#[test]
#[ignore = "explicit D3D11 GPU probe; VideoProcessorBlt can hang on affected drivers"]
fn d3d11_resize_matches_cpu() {
	let Ok(device) = super::d3d11::create_device(None) else {
		eprintln!("skipping: no Direct3D11 hardware device");
		return;
	};
	let source = gradient_i420(320, 240);
	let Ok(texture) = super::d3d11::upload_i420(&device, &source) else {
		eprintln!("skipping: driver will not allocate a usable NV12 texture");
		return;
	};
	if !super::d3d11::supports_nv12_render_target(&device) {
		eprintln!("skipping: driver cannot render to NV12");
		return;
	}

	let gpu = texture.resize(160, 120).unwrap().download_i420().unwrap();
	let cpu = source.resize(crate::Size::new(160, 120)).unwrap();

	assert_eq!((gpu.width, gpu.height), (160, 120));
	assert!(mae(gpu.y(), cpu.y()) < 4, "GPU and CPU luma disagree");
	assert!(mae(gpu.u(), cpu.u()) < 4, "GPU and CPU u disagree");
	assert!(mae(gpu.v(), cpu.v()) < 4, "GPU and CPU v disagree");
}

/// A Direct3D11 resize matches an explicit CPU resize row by row, whether it
/// changes one axis (which the video processor can corrupt, so it takes the
/// CPU) or both (which stays on the GPU). Luma steps 9 levels a row, so a
/// doubled or shifted row shows; a solid picture would hide it.
#[cfg(target_os = "windows")]
#[test]
#[ignore = "explicit D3D11 GPU probe; VideoProcessorBlt can hang on affected drivers"]
fn d3d11_resize_along_one_axis_keeps_every_row() {
	let device = super::d3d11::create_device(None).expect("D3D11 hardware device");
	let source = banded_i420(1920, 1080);
	let texture = super::d3d11::upload_i420(&device, &source).expect("NV12 texture");
	assert!(
		super::d3d11::supports_nv12_render_target(&device),
		"driver cannot render to NV12"
	);
	let surface = Surface::Texture(texture);
	let cpu_config = crate::resize::Config {
		output: crate::Output::Cpu,
		..Default::default()
	};
	for (target, gpu) in [
		(crate::Size::new(640, 1080), false),
		(crate::Size::new(1920, 360), false),
		(crate::Size::new(640, 360), true),
	] {
		let native = surface.resize(target, &crate::resize::Config::default()).unwrap();
		assert_eq!(matches!(native, Surface::Texture(_)), gpu, "{target:?}");
		let cpu = surface.resize(target, &cpu_config).unwrap();
		let (native, cpu) = (native.to_i420().unwrap(), cpu.to_i420().unwrap());
		assert_eq!((native.width, native.height), (target.width, target.height));
		let planes = [
			("Y", native.y(), cpu.y(), target.width),
			("U", native.u(), cpu.u(), target.width / 2),
			("V", native.v(), cpu.v(), target.width / 2),
		];
		for (name, native, cpu, width) in planes {
			let rows = native.chunks(width as usize).zip(cpu.chunks(width as usize));
			for (row, (native, cpu)) in rows.enumerate() {
				assert!(
					mae(native, cpu) < 4,
					"{target:?}: {name} row {row} differs from the CPU"
				);
			}
		}
	}
}

/// Luma in a triangle wave down the rows, 9 levels a row with a 48-row
/// period, and smooth chroma ramps across each axis.
#[cfg(target_os = "windows")]
fn banded_i420(width: u32, height: u32) -> I420 {
	let (w, h) = (width as usize, height as usize);
	let (cw, ch) = (w / 2, h / 2);
	let mut data = vec![0u8; I420::len(Size::new(width, height)).unwrap()];
	let (y, chroma) = data.split_at_mut(w * h);
	let (u, v) = chroma.split_at_mut(cw * ch);
	for row in 0..h {
		let phase = row % 48;
		let level = 16 + 9 * phase.min(48 - phase);
		y[row * w..(row + 1) * w].fill(level as u8);
	}
	for row in 0..ch {
		for col in 0..cw {
			u[row * cw + col] = (16 + (col * 224) / cw) as u8;
			v[row * cw + col] = (16 + (row * 224) / ch) as u8;
		}
	}
	I420 {
		width,
		height,
		data,
		color: None,
	}
}
