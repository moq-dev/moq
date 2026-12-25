use super::*;

/// The palette the NV12 tests draw with: saturated and mutually
/// distinguishable, so a wrong matrix or a swapped chroma pair changes a
/// block's color rather than nudging it.
///
/// Blue and orange are both here on purpose. NV12 interleaves Cb then Cr, and
/// reading them the other way round turns one into the other while leaving
/// every gray alone, so a gradient or a luma ramp would pass a swapped
/// import.
const PALETTE: [[u8; 3]; 8] = [
	[255, 0, 0],
	[0, 255, 0],
	[0, 0, 255],
	[255, 255, 0],
	[0, 255, 255],
	[255, 0, 255],
	[255, 128, 0],
	[255, 255, 255],
];

/// The block of [`PALETTE`] covering a pixel, in a grid of 32x32 blocks whose
/// colors shift along each row of blocks.
///
/// Shifting matters: a pattern that repeats identically down the frame still
/// looks right when a row pitch is ignored and the picture shears, because
/// every row is a copy of the one above. This one does not.
fn block(x: u32, y: u32) -> [u8; 3] {
	PALETTE[((y / 32 * 3 + x / 32) % PALETTE.len() as u32) as usize]
}

/// Encode one RGB triple to limited-range 8-bit Y'CbCr with the forward
/// matrix of `color`.
///
/// The inverse of what the shader does, written out rather than derived from
/// [`crate::render::color`], so the expected pixels come from the definition
/// of the color space rather than from the code under test. Only the matrix
/// follows `color`; the range does not, which is all the callers need since
/// they assert the space is limited before building a pattern.
fn to_yuv(color: Color, rgb: [u8; 3]) -> [u8; 3] {
	let (kr, kb) = match color.matrix {
		crate::color::Matrix::Bt601 => (0.299f32, 0.114f32),
		crate::color::Matrix::Bt709 => (0.2126, 0.0722),
		crate::color::Matrix::Bt2020 => (0.2627, 0.0593),
	};
	let kg = 1.0 - kr - kb;
	let [r, g, b] = rgb.map(|c| c as f32 / 255.0);
	let luma = kr * r + kg * g + kb * b;

	// Limited range: luma spans 219 codes from 16, chroma 224 around 128.
	let (y, cb, cr) = (
		luma * 219.0 + 16.0,
		(b - luma) / (2.0 * (1.0 - kb)) * 224.0 + 128.0,
		(r - luma) / (2.0 * (1.0 - kr)) * 224.0 + 128.0,
	);
	[y, cb, cr].map(|c| c.round().clamp(0.0, 255.0) as u8)
}

/// The block pattern as tightly packed planes of `format`.
///
/// The blocks are 32 pixels on a side, so each 2x2 chroma group sits wholly
/// inside one of them and the subsampling loses nothing. Any difference the
/// comparison then finds is the import's, not the format's.
fn pattern(format: crate::DrmFormat, size: Size, color: Color) -> Vec<u8> {
	let (width, height) = (size.width, size.height);
	let mut pixels = Vec::with_capacity((width * height * 3 / 2) as usize);

	for y in 0..height {
		for x in 0..width {
			pixels.push(to_yuv(color, block(x, y))[0]);
		}
	}

	// NV12 interleaves Cb then Cr in one plane; I420 keeps them as two.
	// Getting that pair the wrong way round is the failure this test is
	// most concerned with, so it is written out once here and read back by
	// the shader rather than round-tripped through a helper that could
	// share the mistake.
	let chroma = |channel: usize, pixels: &mut Vec<u8>| {
		for y in (0..height).step_by(2) {
			for x in (0..width).step_by(2) {
				pixels.push(to_yuv(color, block(x, y))[channel]);
			}
		}
	};
	match format {
		crate::DrmFormat::NV12 => {
			for y in (0..height).step_by(2) {
				for x in (0..width).step_by(2) {
					let [_, cb, cr] = to_yuv(color, block(x, y));
					pixels.push(cb);
					pixels.push(cr);
				}
			}
		}
		crate::DrmFormat::YUV420 => {
			chroma(1, &mut pixels);
			chroma(2, &mut pixels);
		}
		format => panic!("no pattern for DMA-BUF format {:#x}", format.as_raw()),
	}

	pixels
}

/// DMA-BUFs must stay on their allocating GPU, even with two cards from the same vendor.
async fn dmabuf_gpu() -> (wgpu::Device, wgpu::Queue) {
	use std::os::unix::fs::MetadataExt;

	let node = crate::frame::vaapi::test_node();
	let rdev = node.metadata().expect("stat the VA-API render node").rdev();
	let adapter = wgpu::Instance::default()
		.enumerate_adapters(wgpu::Backends::VULKAN)
		.await
		.into_iter()
		.find(|adapter| crate::render::export::render_node(adapter) == Some(rdev))
		.expect("Vulkan adapter matching VAAPI_TEST_DEVICE via VK_EXT_physical_device_drm");

	adapter
		.request_device(&wgpu::DeviceDescriptor {
			required_features: wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF,
			..Default::default()
		})
		.await
		.expect("a DMA-BUF-capable GPU device")
}

/// Draw one DMA-BUF of `format` and `size` twice, imported and uploaded, and
/// check the two against each other and against the palette.
///
/// Three assertions rather than one:
///
/// - The import returns a source at all and its layout is `expected`. Only
///   the DMA-BUF importer produces those layouts, so this says which branch
///   ran.
/// - Every pixel matches the CPU upload of the same samples. That is the one
///   that catches a swapped chroma pair, a plane at the wrong offset, an
///   ignored row pitch, and a mismatched matrix, all at once.
/// - The block centers match the colors the pattern was built from, computed
///   here from the definition of the color space. Both paths agreeing on the
///   wrong answer would pass the comparison and fail this.
async fn imported_matches_uploaded(
	device: &wgpu::Device,
	queue: &wgpu::Queue,
	format: crate::DrmFormat,
	size: Size,
	expected: Layout,
) {
	// Below the 576 lines the crate infers BT.709 above, so both paths land
	// on BT.601 limited and the pattern is built for that.
	let color = Color::infer(size);
	assert_eq!(color, Color::BT601);

	let buffer = crate::render::dmabuf::fixture::surface(format, size, &pattern(format, size, color));
	eprintln!(
		"{size} {:?}: modifier {:#x}, planes {:?}",
		expected,
		buffer.modifier(),
		buffer.planes()
	);

	let config = Config {
		usage: wgpu::TextureUsages::COPY_SRC,
		..Config::new()
	};

	// The reference: the same samples, deinterleaved and uploaded as three
	// CPU planes. Built from the bytes that went into the DMA-BUF rather
	// than read back out of it, so it shares nothing with the path it is
	// checking.
	let uploaded = {
		let nv12 = pattern(crate::DrmFormat::NV12, size, color);
		let i420 = crate::frame::I420::from_nv12(&nv12, size).expect("deinterleave NV12");
		let frame = Frame::new(Timestamp::ZERO, Surface::I420(i420));
		let mut renderer = Renderer::new(device, queue, config.clone()).expect("a renderer");
		let texture = renderer.render(&frame).expect("a rendered frame");
		readback(device, queue, &texture).await
	};

	let frame = Frame::new(Timestamp::ZERO, Surface::DmaBuf(buffer));
	let mut renderer = Renderer::new(device, queue, config).expect("a renderer");

	// Which branch ran. These layouts come from the per-plane DMA-BUF
	// import and from nothing else on this platform.
	let imported = renderer
		.importer
		.import(&frame, &mut Upload::new())
		.expect("import the DMA-BUF");
	assert_eq!(imported.layout, expected, "the frame imported as the wrong layout");
	assert_eq!(imported.color, Some(color));
	drop(imported);

	let texture = renderer.render(&frame).expect("a rendered frame");
	let zero_copy = readback(device, queue, &texture).await;

	// Every pixel, not a sample of them: a shear from an ignored row pitch
	// grows down the frame and leaves the top correct.
	assert_eq!(zero_copy.len(), uploaded.len());
	let mut worst = 0u8;
	for (index, (&imported, &reference)) in zero_copy.iter().zip(&uploaded).enumerate() {
		let drift = (0..4).map(|c| imported[c].abs_diff(reference[c])).max().unwrap_or(0);
		worst = worst.max(drift);
		let (x, y) = (index % size.width as usize, index / size.width as usize);
		assert!(drift <= 2, "({x}, {y}): imported {imported:?}, uploaded {reference:?}");
	}
	eprintln!(
		"  imported vs uploaded: worst drift {worst} of 255 over {} pixels",
		zero_copy.len(),
	);

	// And both agree with the palette the pattern was built from, so a
	// shared misreading of the samples cannot pass.
	for y in (16..size.height).step_by(32) {
		for x in (16..size.width).step_by(32) {
			let rgb = block(x, y);
			assert_close(zero_copy[(y * size.width + x) as usize], [rgb[0], rgb[1], rgb[2], 255]);
		}
	}
}

/// An NV12 DMA-BUF has to import as two Vulkan images and draw the same
/// picture the CPU path draws from the same samples.
///
/// Exercise aligned and padded widths. A pitch taken as the width shears
/// the picture progressively, so compare every pixel down to the last row.
#[tokio::test]
#[ignore = "requires VA-API and Vulkan DMA-BUF import; run just rs gpu"]
async fn the_nv12_dmabuf_import_matches_the_cpu_path() {
	let (device, queue) = dmabuf_gpu().await;

	for size in [Size::new(256, 192), Size::new(200, 120), Size::new(62, 34)] {
		imported_matches_uploaded(&device, &queue, crate::DrmFormat::NV12, size, Layout::Nv12).await;
	}
}

/// The same for fully planar 4:2:0, which imports as three single-component
/// images rather than two.
#[tokio::test]
#[ignore = "requires YU12 export (iHD, unsupported on radeonsi); run just rs gpu"]
async fn the_i420_dmabuf_import_matches_the_cpu_path() {
	let (device, queue) = dmabuf_gpu().await;

	for size in [Size::new(256, 192), Size::new(200, 120)] {
		imported_matches_uploaded(&device, &queue, crate::DrmFormat::YUV420, size, Layout::I420).await;
	}
}

#[cfg(feature = "openh264")]
fn decoder(output: crate::Output) -> Box<dyn crate::decode::backend::Backend> {
	use crate::decode::backend::{self, Codec, vaapi};

	backend::open(
		&Codec::H264.into(),
		&crate::decode::Config {
			backend: crate::decode::Backend::Named(vaapi::NAME.into()),
			device: crate::Device::Render(crate::frame::vaapi::test_node()),
			output,
			..crate::decode::Config::new()
		},
	)
	.expect("VA-API H.264 decoder")
}

#[cfg(feature = "openh264")]
/// A real decoded picture drawn without ever reaching system memory.
///
/// The chain the whole thing is for, end to end: openh264 encodes a
/// gradient, the VAAPI decode backend is asked for GPU-resident frames and
/// hands back the surfaces it decoded into, and the renderer imports their
/// two planes. The same stream is decoded a second time by the same backend
/// asked for CPU frames and drawn through the upload path, and the two
/// pictures have to agree.
///
/// Through `decode::backend` rather than `kodecs_vaapi` directly, so what this
/// covers is the path `Output::Native` actually turns on rather than an
/// arrangement only the test knows how to build.
///
/// A gradient rather than the block palette, because this one is checking
/// the plumbing rather than the color math: it varies in both axes, so a
/// plane at a wrong offset or a pitch taken as the width shows up as a
/// mismatch. What the samples mean is settled by the sibling tests, which
/// know exactly what went into the buffer; here the decoder decides, and a
/// lossy encoder sits in front of it.
#[tokio::test]
#[ignore = "requires VA-API and Vulkan DMA-BUF import; run just rs gpu"]
async fn decoded_frames_reach_the_gpu_without_a_download() {
	let (device, queue) = dmabuf_gpu().await;
	let mut exporting = decoder(crate::Output::Native);
	let mut downloading = decoder(crate::Output::Cpu);

	// A gradient in both axes, so the chroma planes carry structure and a
	// plane split or stride mistake corrupts the picture rather than
	// tinting it.
	let size = Size::new(320, 240);
	let (width, height) = (size.width, size.height);
	let mut rgba = vec![0u8; (width * height * 4) as usize];
	for y in 0..height {
		for x in 0..width {
			let index = ((y * width + x) * 4) as usize;
			rgba[index] = (x * 255 / width) as u8;
			rgba[index + 1] = (y * 255 / height) as u8;
			rgba[index + 2] = ((x + y) * 255 / (width + height)) as u8;
			rgba[index + 3] = 255;
		}
	}

	let mut encoder = crate::encode::Encoder::new(&crate::encode::Config {
		backend: crate::encode::Backend::Software,
		..crate::encode::Config::new(width, height, crate::FrameRate::new(30, 1).unwrap())
	})
	.expect("a software H.264 encoder");

	let mut exported = Vec::new();
	let mut downloaded = Vec::new();
	for index in 0..8u64 {
		if index == 0 {
			encoder.cut().unwrap();
		}
		let surface = Surface::rgba(&rgba, size).expect("a valid RGBA frame");
		let frame = Frame::new(Timestamp::from_micros(index * 33_333).unwrap(), surface);
		for unit in encoder.encode_all(&frame).expect("encode a picture") {
			let timestamp = unit.timestamp;
			exported.extend(
				exporting
					.decode_all(unit.payload.clone(), timestamp, index == 0)
					.expect("decode to the GPU"),
			);
			downloaded.extend(
				downloading
					.decode_all(unit.payload, timestamp, index == 0)
					.expect("decode to the CPU"),
			);
		}
	}
	assert!(!exported.is_empty(), "the decoder produced no pictures");
	assert_eq!(exported.len(), downloaded.len(), "the two decoders disagreed");

	let Surface::DmaBuf(first) = &exported[0].surface else {
		panic!("native output did not produce a DMA-BUF surface");
	};
	eprintln!(
		"decoded {} pictures, exported at modifier {:#x}",
		exported.len(),
		first.modifier()
	);

	let config = Config {
		usage: wgpu::TextureUsages::COPY_SRC,
		..Config::new()
	};
	let mut importing = Renderer::new(&device, &queue, config.clone()).expect("a renderer");
	let mut uploading = Renderer::new(&device, &queue, config).expect("a renderer");

	for (index, (gpu, cpu)) in exported.iter().zip(&downloaded).enumerate() {
		let Surface::DmaBuf(buffer) = &gpu.surface else {
			panic!("picture {index} did not come back GPU-resident");
		};
		if index == 0 {
			eprintln!("  planes {:?}", buffer.planes());
		}
		assert!(
			matches!(cpu.surface, Surface::I420(_)),
			"picture {index} was not downloaded under CPU output"
		);

		// Which branch ran, per picture: the decoder's own surfaces import
		// as NV12, and only the per-plane DMA-BUF path produces that.
		let source = importing
			.importer
			.import(gpu, &mut Upload::new())
			.expect("import the decoded surface");
		assert_eq!(source.layout, Layout::Nv12, "picture {index} did not import as NV12");
		drop(source);

		let texture = importing.render(gpu).expect("draw the imported picture");
		let zero_copy = readback(&device, &queue, &texture).await;

		let texture = uploading.render(cpu).expect("draw the downloaded picture");
		let cpu = readback(&device, &queue, &texture).await;

		assert_eq!(
			zero_copy.len(),
			cpu.len(),
			"picture {index} read back at a different size"
		);
		let mut worst = 0u8;
		for (pixel, (&imported, &reference)) in zero_copy.iter().zip(&cpu).enumerate() {
			let drift = (0..4).map(|c| imported[c].abs_diff(reference[c])).max().unwrap_or(0);
			worst = worst.max(drift);
			let (x, y) = (pixel % width as usize, pixel / width as usize);
			assert!(
				drift <= 2,
				"picture {index} at ({x}, {y}): imported {imported:?}, downloaded {reference:?}"
			);
		}
		if index == 0 {
			eprintln!(
				"  imported vs downloaded: worst drift {worst} of 255 over {} pixels",
				cpu.len()
			);
		}
	}
}

#[cfg(feature = "openh264")]
/// A decoder that decodes into its surfaces again still has every picture
/// drawn as the one just decoded.
///
/// Each picture is drawn and dropped before the next access unit goes in,
/// the way a player draws a picture and moves on, so the decoder gets its
/// surfaces back once the renderer's GPU work is done with them. A surface
/// handed back too early shows up as a picture with the block where a later
/// one has it. The same stream decoded to the CPU is the reference.
#[tokio::test]
#[ignore = "requires VA-API and Vulkan DMA-BUF import; run just rs gpu"]
async fn recycled_decoder_surfaces_draw_the_latest_picture() {
	use std::os::unix::fs::MetadataExt as _;

	const PICTURES: u64 = 30;
	let (device, queue) = dmabuf_gpu().await;
	let mut exporting = decoder(crate::Output::Native);
	let mut downloading = decoder(crate::Output::Cpu);

	// A block moving across a gradient, so a picture drawn from a stale
	// import shows the block where an earlier picture had it.
	let size = Size::new(320, 240);
	let (width, height) = (size.width, size.height);
	let picture = |step: u64| {
		let mut rgba = vec![0u8; (width * height * 4) as usize];
		let x0 = (step as u32 * 8) % (width / 2);
		for y in 0..height {
			for x in 0..width {
				let index = ((y * width + x) * 4) as usize;
				let block = (height / 4..height / 2).contains(&y) && (x0..x0 + width / 4).contains(&x);
				rgba[index] = if block { 240 } else { (x * 255 / width) as u8 };
				rgba[index + 1] = (y * 255 / height) as u8;
				rgba[index + 2] = ((x + y) * 255 / (width + height)) as u8;
				rgba[index + 3] = 255;
			}
		}
		Surface::rgba(&rgba, size).expect("a valid RGBA frame")
	};
	let mut encoder = crate::encode::Encoder::new(&crate::encode::Config {
		backend: crate::encode::Backend::Software,
		..crate::encode::Config::new(width, height, crate::FrameRate::new(30, 1).unwrap())
	})
	.expect("a software H.264 encoder");

	let config = Config {
		usage: wgpu::TextureUsages::COPY_SRC,
		..Config::new()
	};
	let mut importing = Renderer::new(&device, &queue, config.clone()).expect("a renderer");
	let mut uploading = Renderer::new(&device, &queue, config).expect("a renderer");

	let mut buffers = std::collections::HashSet::new();
	let mut drawn = 0;
	for index in 0..PICTURES {
		if index == 0 {
			encoder.cut().unwrap();
		}
		let frame = Frame::new(Timestamp::from_micros(index * 33_333).unwrap(), picture(index));
		for unit in encoder.encode_all(&frame).expect("encode a picture") {
			let exported = exporting
				.decode_all(unit.payload.clone(), unit.timestamp, index == 0)
				.expect("decode to the GPU");
			let downloaded = downloading
				.decode_all(unit.payload, unit.timestamp, index == 0)
				.expect("decode to the CPU");
			assert_eq!(exported.len(), downloaded.len(), "the two decoders disagreed");

			for (gpu, cpu) in exported.iter().zip(&downloaded) {
				let Surface::DmaBuf(buffer) = &gpu.surface else {
					panic!("picture {index} did not come back GPU-resident");
				};
				let export = buffer.export().expect("export the decoded surface");
				let file = std::fs::File::from(export.as_fd().try_clone_to_owned().expect("duplicate"));
				buffers.insert(file.metadata().expect("stat the DMA-BUF").ino());
				drop((file, export));

				let texture = importing.render(gpu).expect("draw the imported picture");
				let zero_copy = readback(&device, &queue, &texture).await;
				let texture = uploading.render(cpu).expect("draw the downloaded picture");
				let reference = readback(&device, &queue, &texture).await;

				for (pixel, (&imported, &expected)) in zero_copy.iter().zip(&reference).enumerate() {
					let drift = (0..4).map(|c| imported[c].abs_diff(expected[c])).max().unwrap_or(0);
					let (x, y) = (pixel % width as usize, pixel / width as usize);
					assert!(
						drift <= 2,
						"picture {index} at ({x}, {y}): imported {imported:?}, downloaded {expected:?}"
					);
				}
				drawn += 1;
			}
		}
	}

	eprintln!("{drawn} pictures drawn from {} buffers", buffers.len());
	assert!(drawn > 0, "the decoder produced no pictures");
	assert!(
		buffers.len() < drawn,
		"the decoder decoded every picture into a new buffer, so nothing here is reused"
	);
}
