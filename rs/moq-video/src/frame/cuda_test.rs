use std::num::NonZeroUsize;
use std::time::Duration;

use super::*;
use crate::frame::vulkan::tests::Producer;
use crate::frame::vulkan::{Format, Timeline};
use crate::{Frame as VideoFrame, Surface};

/// A gradient with structure on both axes, so a pitch, plane, or channel-order
/// bug moves the picture. Bytes are in `format` order with alpha 255.
fn gradient(size: Size, format: Format, shift: usize) -> Vec<u8> {
	let (w, h) = (size.width as usize, size.height as usize);
	let mut pixels = vec![0u8; w * h * 4];
	for y in 0..h {
		for x in 0..w {
			let (r, g, b) = (
				((x + shift) * 255 / w) as u8,
				(y * 255 / h) as u8,
				((x + y + shift) * 255 / (w + h)) as u8,
			);
			let i = (y * w + x) * 4;
			pixels[i..i + 4].copy_from_slice(&match format {
				Format::Rgba8 => [r, g, b, 255],
				Format::Bgra8 => [b, g, r, 255],
			});
		}
	}
	pixels
}

/// The kernel's arithmetic on the CPU: per-pixel luma through the matrix, and
/// chroma from the 2x2 block average. Test instrumentation, not a runtime path.
fn reference(rgba: &[u8], size: Size, color: Color) -> I420 {
	let (w, h) = (size.width as usize, size.height as usize);
	let weights = color.coefficients();
	let mut data = vec![0u8; I420::len(size).unwrap()];
	let (y_plane, chroma) = data.split_at_mut(w * h);
	let (u_plane, v_plane) = chroma.split_at_mut(w * h / 4);
	let rgb = |x: usize, y: usize| {
		let i = (y * w + x) * 4;
		[rgba[i], rgba[i + 1], rgba[i + 2]]
	};
	for y in 0..h {
		for x in 0..w {
			y_plane[y * w + x] = weights.apply(rgb(x, y))[0];
		}
	}
	let dot = |weights: [f32; 4], rgb: [f32; 3]| {
		(weights[0] * rgb[0] + weights[1] * rgb[1] + weights[2] * rgb[2] + weights[3])
			.round()
			.clamp(0.0, 255.0) as u8
	};
	for cy in 0..h / 2 {
		for cx in 0..w / 2 {
			let mut sum = [0.0f32; 3];
			for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
				let p = rgb(cx * 2 + dx, cy * 2 + dy);
				for (s, c) in sum.iter_mut().zip(p) {
					*s += f32::from(c) / 4.0;
				}
			}
			u_plane[cy * w / 2 + cx] = dot(weights.u, sum);
			v_plane[cy * w / 2 + cx] = dot(weights.v, sum);
		}
	}
	I420::new(size, data).unwrap().with_color(color)
}

fn mae(a: &[u8], b: &[u8]) -> u64 {
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(x, y)| u64::from(x.abs_diff(*y))).sum::<u64>() / a.len() as u64
}

fn max_diff(a: &[u8], b: &[u8]) -> u8 {
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

/// H.264 NAL unit types in an Annex-B buffer, by 3-byte start code.
fn nal_types(annexb: &[u8]) -> Vec<u8> {
	let mut types = Vec::new();
	let mut i = 0;
	while i + 3 < annexb.len() {
		if annexb[i..i + 3] == [0, 0, 1] {
			types.push(annexb[i + 3] & 0x1f);
			i += 3;
		} else {
			i += 1;
		}
	}
	types
}

fn nvenc(size: Size, color: Color) -> crate::encode::Encoder {
	let mut config = crate::encode::Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap());
	config.backend = crate::encode::Backend::Named("nvenc".into());
	config.color = Some(color);
	config.join = std::time::Duration::from_secs(1);
	// A larger CUDA frame is scaled by NVENC into its own registered input.
	config.resize = Some(crate::resize::Config::default());
	crate::encode::Encoder::new(&config).expect("open NVENC")
}

/// Real hardware only, and loud about it: the opt-in `just rs nvidia`
/// recipe runs this, and a machine without the GPU path fails rather than
/// reporting a pass it did not earn.
///
/// A native Vulkan producer uploads gradients into one exportable image, CUDA
/// converts it to NV12 in RGBA and BGRA channel orders, scales it, and NVENC
/// encodes both renditions from the converted buffers. Readbacks compare each
/// stage against a CPU reference; they are instrumentation, the production API
/// exposes no CPU pixel path.
#[tokio::test]
#[ignore = "requires a Linux NVIDIA GPU with Vulkan/CUDA external memory and NVENC; run just rs nvidia"]
async fn vulkan_cuda_convert_resize_encode() {
	// Both renditions clear NVENC's minimum encode width, which an RTX 3070 Ti
	// reports as 145: 160x96 opens a session, 144x128 is refused with "Frame
	// Dimension less than the minimum supported value". Smaller pictures
	// convert and scale fine, there is just no encoder to hand them to.
	let size = Size::new(320, 192);
	let sd = Size::new(160, 96);
	let color = Color::BT709;
	let producer = Producer::new(size).expect("no Vulkan NVIDIA device: this opt-in test needs one");
	let kernel = ConvertKernel::load(&CudaContext::new(0).expect("CUDA device 0")).expect("conversion kernel");
	let converter = Converter::new(&kernel, color, NonZeroUsize::new(3).unwrap()).expect("CUDA converter");

	// Round one, RGBA: conversion, resize, and the pool bound.
	let mut slot = producer.slot();
	let rgba = gradient(size, Format::Rgba8, 0);
	let expected = reference(&rgba, size, color);
	slot.owner_mut().upload(&rgba, None, 1);
	// SAFETY: the upload submitted the release and signals this timeline.
	let (frame, completion) = unsafe { slot.publish(Timeline::new(1, 2).unwrap()) }.unwrap();

	let converted = converter
		.reserve()
		.expect("an empty pool")
		.convert(&frame)
		.expect("convert RGBA");
	assert_eq!(converted.size(), size);
	assert_eq!(converted.color(), Some(color));
	assert!(converted.pitch.is_multiple_of(256) && converted.pitch >= size.width);
	let actual = converted.download_i420().unwrap();
	assert_eq!(actual.color(), Some(color));
	eprintln!(
		"rgba conversion max diff y={} u={} v={}",
		max_diff(actual.y(), expected.y()),
		max_diff(actual.u(), expected.u()),
		max_diff(actual.v(), expected.v())
	);
	assert!(
		max_diff(actual.y(), expected.y()) <= 1,
		"luma differs from the reference"
	);
	assert!(max_diff(actual.u(), expected.u()) <= 1, "u differs from the reference");
	assert!(max_diff(actual.v(), expected.v()) <= 1, "v differs from the reference");

	let ctx = CudaContext::new(0).expect("CUDA device 0");
	// At the same size the fill is a copy, which must be exact.
	let mut same = Target::new(&ctx, size).expect("CUDA target");
	same.fill(&converted).expect("GPU copy");
	let copied = download(&same);
	assert!(
		copied.y() == actual.y() && copied.u() == actual.u() && copied.v() == actual.v(),
		"a same-size fill changed the samples"
	);
	drop(same);

	let mut target = Target::new(&ctx, sd).expect("CUDA target");
	target.fill(&converted).expect("GPU resize");
	let actual = download(&target);
	let expected_sd = expected.resize(sd).unwrap();
	eprintln!(
		"resize mae y={} u={} v={}",
		mae(actual.y(), expected_sd.y()),
		mae(actual.u(), expected_sd.u()),
		mae(actual.v(), expected_sd.v())
	);
	assert!(
		mae(actual.y(), expected_sd.y()) < 4,
		"scaled luma disagrees with the CPU"
	);
	assert!(mae(actual.u(), expected_sd.u()) < 4, "scaled u disagrees with the CPU");
	assert!(mae(actual.v(), expected_sd.v()) < 4, "scaled v disagrees with the CPU");

	// Three buffers live fills the pool (the scaled copy lives in the target,
	// not the pool); a fourth is not reserved, let alone allocated.
	let second = converter
		.reserve()
		.expect("second buffer")
		.convert(&frame)
		.expect("second conversion");
	let third = converter.reserve().expect("third buffer");
	assert!(converter.reserve().is_none(), "a full pool must refuse");
	// A slot dropped unused gives its buffer back.
	drop(third);
	Target::new(&ctx, Size::new(81, 49)).expect_err("an odd size is an error");
	let third = converter
		.reserve()
		.expect("an unfilled slot returned its buffer")
		.convert(&frame)
		.expect("third conversion");
	assert!(converter.reserve().is_none());
	drop(third);
	let third = converter.reserve().expect("a returned buffer is reusable");
	drop(third.convert(&frame).expect("convert into a reused buffer"));
	eprintln!("pool bound held at capacity 3");

	drop((converted, second, target, frame));
	let slot = completion.wait().await.expect("completion worker stopped");
	drop(slot);

	// Round two, BGRA: the same picture in the other channel order converts to
	// the same samples, and both renditions encode through NVENC in place.
	let mut slot = Producer::on(size, 0x10de, Format::Bgra8)
		.expect("NVIDIA BGRA producer")
		.slot();
	let mut hd = nvenc(size, color);
	let mut sd_encoder = nvenc(sd, color);
	assert_eq!(hd.name(), "nvenc");
	let decode = crate::decode::Config {
		backend: crate::decode::Backend::Software,
		..crate::decode::Config::new()
	};
	let mut decoder = crate::decode::backend::open(&crate::decode::backend::Codec::H264.into(), &decode).unwrap();
	let mut sd_decoder = crate::decode::backend::open(&crate::decode::backend::Codec::H264.into(), &decode).unwrap();
	let mut decoded = None;
	let mut sd_decoded = 0;
	let mut expected = None;

	for i in 0..8u64 {
		let ready = 2 * i + 1;
		let bgra = gradient(size, Format::Bgra8, i as usize * 4);
		slot.owner_mut().upload(&bgra, (i > 0).then_some(ready - 1), ready);
		// SAFETY: the upload submitted the release and signals this timeline.
		let (frame, completion) = unsafe { slot.publish(Timeline::new(ready, ready + 1).unwrap()) }.unwrap();

		let converted = converter
			.reserve()
			.expect("a free buffer")
			.convert(&frame)
			.expect("convert BGRA");
		if i == 0 {
			let rgba = gradient(size, Format::Rgba8, 0);
			let actual = converted.download_i420().unwrap();
			let reference = reference(&rgba, size, color);
			assert_eq!(actual.y(), reference.y(), "BGRA luma differs from RGBA");
			assert!(max_diff(actual.u(), reference.u()) <= 1);
			assert!(max_diff(actual.v(), reference.v()) <= 1);
		}
		drop(frame);

		let timestamp = moq_net::Timestamp::from_micros(i * 33_333).unwrap();
		if i == 4 {
			hd.cut().expect("NVENC cuts on request");
			sd_encoder.cut().expect("NVENC cuts on request");
		}
		let packets = hd
			.encode_all(&VideoFrame::new(timestamp, Surface::Cuda(converted.clone())))
			.unwrap();
		assert_eq!(packets.len(), 1, "one access unit per frame at {i}");
		assert_eq!(packets[0].timestamp, timestamp, "timestamp preserved at {i}");
		let types = nal_types(&packets[0].payload);
		let idr = types.contains(&5);
		assert_eq!(idr, i == 0 || i == 4, "IDR placement at {i}: {types:?}");
		if idr {
			assert!(types.contains(&7) && types.contains(&8), "IDR at {i} lacks SPS/PPS");
		}
		for out in decoder
			.decode_all(packets[0].payload.clone(), timestamp, i == 0)
			.unwrap()
		{
			decoded = Some(out.surface.to_i420().unwrap().into_owned());
			expected = Some(reference(&gradient(size, Format::Rgba8, i as usize * 4), size, color));
		}

		// The full-size buffer: the SD session scales it into its own input.
		let packets = sd_encoder
			.encode_all(&VideoFrame::new(timestamp, Surface::Cuda(converted)))
			.unwrap();
		assert_eq!(packets.len(), 1);
		assert_eq!(packets[0].timestamp, timestamp);
		// Every SD picture is this frame scaled: a stale or misplaced input fails.
		for out in sd_decoder
			.decode_all(packets[0].payload.clone(), timestamp, i == 0)
			.unwrap()
		{
			let actual = out.surface.to_i420().unwrap().into_owned();
			assert_eq!(actual.size(), sd, "SD picture size at {i}");
			let expected = reference(&gradient(size, Format::Rgba8, i as usize * 4), size, color)
				.resize(sd)
				.unwrap();
			assert!(mae(actual.y(), expected.y()) < 8, "SD luma corrupt at {i}");
			assert!(mae(actual.u(), expected.u()) < 8, "SD u corrupt at {i}");
			assert!(mae(actual.v(), expected.v()) < 8, "SD v corrupt at {i}");
			sd_decoded += 1;
		}

		slot = completion.wait().await.expect("completion worker stopped");
	}
	assert!(sd_decoded > 0, "openh264 decoded the SD stream");

	// The decoded picture is the uploaded gradient: the registered NVENC input
	// read the converted buffer at the right pitch and planes.
	let decoded = decoded.expect("openh264 decoded the NVENC stream");
	let expected = expected.unwrap();
	eprintln!(
		"encode roundtrip mae y={} u={} v={}",
		mae(decoded.y(), expected.y()),
		mae(decoded.u(), expected.u()),
		mae(decoded.v(), expected.v())
	);
	assert!(mae(decoded.y(), expected.y()) < 8, "decoded luma corrupt");
	assert!(mae(decoded.u(), expected.u()) < 8, "decoded u corrupt");
	assert!(mae(decoded.v(), expected.v()) < 8, "decoded v corrupt");

	drop((hd, sd_encoder, slot, converter));
	eprintln!("encoders, importer, and converter torn down");
}

/// Process CPU time, the sum over every thread: the conversion runs on the
/// caller, but CUDA's completion worker and the driver's own threads are part
/// of what the pipeline costs.
fn cpu_now() -> Duration {
	let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: writes a timespec this function owns; the clock always exists on Linux.
	assert_eq!(
		unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) },
		0
	);
	Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Wall and CPU samples for one pipeline stage.
#[derive(Default)]
struct Stage {
	wall: Vec<Duration>,
	cpu: Vec<Duration>,
}

impl Stage {
	fn measure<T>(&mut self, f: impl FnOnce() -> T) -> T {
		let (wall, cpu) = (kio::clock::now(), cpu_now());
		let out = f();
		self.wall.push(wall.elapsed());
		self.cpu.push(cpu_now() - cpu);
		out
	}

	/// Mean / p50 / p95 / max wall latency and mean CPU, in microseconds.
	fn report(&self, name: &str) -> Duration {
		let micros = |d: &Duration| d.as_secs_f64() * 1e6;
		let mut sorted: Vec<f64> = self.wall.iter().map(micros).collect();
		sorted.sort_by(f64::total_cmp);
		let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
		let total: Duration = self.wall.iter().sum();
		let cpu: Duration = self.cpu.iter().sum();
		let n = self.wall.len() as f64;
		eprintln!(
			"{name:<10} wall mean={:>7.0}us p50={:>7.0}us p95={:>7.0}us max={:>7.0}us  cpu mean={:>7.0}us",
			micros(&total) / n,
			at(0.5),
			at(0.95),
			at(1.0),
			micros(&cpu) / n,
		);
		total
	}
}

/// Real hardware only: the target workload, three 1280x720 views at 30 fps,
/// each converted on the GPU, scaled to a 640x360 second rendition and encoded
/// through NVENC in place.
///
/// There are no acceptance thresholds. The numbers it prints are the point:
/// per-stage latency, what the pipeline costs in CPU, and how much of a 30 fps
/// tick the three views leave unused. Nothing here reads a pixel back, so the
/// only host traffic is each rendition's compressed bitstream; run the binary
/// under `nsys profile --trace=cuda` to see that no `cuMemcpy` happens at all.
#[tokio::test]
#[ignore = "requires a Linux NVIDIA GPU with Vulkan/CUDA external memory and NVENC; run just rs nvidia"]
async fn vulkan_cuda_three_view_workload() {
	const VIEWS: usize = 3;
	const WARMUP: u64 = 10;
	const TICKS: u64 = 90;
	let size = Size::new(1280, 720);
	let sd = Size::new(640, 360);
	let color = Color::BT709;
	let tick = Duration::from_nanos(1_000_000_000 / 30);

	// One picture per tick phase, so the encoders see real motion instead of a
	// frozen frame no P-slice has to code.
	let pictures: Vec<Vec<u8>> = (0..8).map(|i| gradient(size, Format::Rgba8, i * 37)).collect();

	// One live buffer per view plus one of slack, the sizing the `Converter`
	// docs recommend: each SD session scales into its own input.
	let kernel = ConvertKernel::load(&CudaContext::new(0).expect("CUDA device 0")).expect("conversion kernel");
	let converter = Converter::new(&kernel, color, NonZeroUsize::new(VIEWS + 1).unwrap()).expect("CUDA converter");

	let mut views = Vec::new();
	for _ in 0..VIEWS {
		let producer = Producer::new(size).expect("no Vulkan NVIDIA device: this opt-in test needs one");
		let mut slot = producer.slot();
		slot.owner_mut().upload(&pictures[0], None, 1);
		views.push((Some(slot), nvenc(size, color), nvenc(sd, color), 1u64));
	}

	let mut upload = Stage::default();
	let (mut publish, mut convert) = (Stage::default(), Stage::default());
	let (mut encode_hd, mut encode_sd, mut complete) = (Stage::default(), Stage::default(), Stage::default());
	let mut bytes = (0usize, 0usize);
	let mut late = 0u64;
	let mut started = kio::clock::now();

	for tick_index in 0..WARMUP + TICKS {
		// Discard the warmup: the first ticks pay for PTX JIT, NVENC's lazy
		// allocation and the pool's first buffers.
		if tick_index == WARMUP {
			upload = Stage::default();
			publish = Stage::default();
			convert = Stage::default();
			encode_hd = Stage::default();
			encode_sd = Stage::default();
			complete = Stage::default();
			bytes = (0, 0);
			late = 0;
			started = kio::clock::now();
		}
		let deadline = kio::clock::now().saturating_add(tick);
		let timestamp = moq_net::Timestamp::from_micros(tick_index * 33_333).unwrap();

		for (slot, hd, small, signal) in &mut views {
			let (frame, completion) = publish.measure(|| {
				// SAFETY: this iteration's upload already submitted the release.
				unsafe {
					slot.take()
						.unwrap()
						.publish(Timeline::new(*signal, *signal + 1).unwrap())
				}
				.unwrap()
			});

			let converted = convert
				.measure(|| converter.reserve().expect("a free buffer").convert(&frame))
				.expect("convert");
			drop(frame);

			let packets = encode_hd
				.measure(|| hd.encode_all(&VideoFrame::new(timestamp, Surface::Cuda(converted.clone()))))
				.expect("encode HD");
			bytes.0 += packets.iter().map(|p| p.payload.len()).sum::<usize>();
			let packets = encode_sd
				.measure(|| small.encode_all(&VideoFrame::new(timestamp, Surface::Cuda(converted))))
				.expect("encode SD");
			bytes.1 += packets.iter().map(|p| p.payload.len()).sum::<usize>();

			let (wall, cpu) = (kio::clock::now(), cpu_now());
			let mut returned = completion.wait().await.expect("completion worker stopped");
			complete.wall.push(wall.elapsed());
			complete.cpu.push(cpu_now() - cpu);

			// The next upload waits on the completion CUDA just queued and
			// signals the value the next publish declares ready.
			*signal += 2;
			let picture = &pictures[(tick_index as usize + 1) % pictures.len()];
			upload.measure(|| returned.owner_mut().upload(picture, Some(*signal - 1), *signal));
			*slot = Some(returned);
		}

		match deadline.checked_duration_since(kio::clock::now()) {
			Some(idle) => kio::clock::sleep(idle).await,
			None => late += 1,
		}
	}

	let elapsed = started.elapsed();
	eprintln!("three 1280x720 views at 30 fps, {TICKS} ticks in {elapsed:.2?}");
	let pipeline: Duration = [
		("publish", &publish),
		("convert", &convert),
		("encode hd", &encode_hd),
		("encode sd (scales)", &encode_sd),
		("complete", &complete),
	]
	.iter()
	.map(|(name, stage)| stage.report(name))
	.sum();
	// The producer's staging copy: a stand-in for a renderer writing the image,
	// not part of what the pipeline costs.
	upload.report("upload*");
	eprintln!(
		"pipeline {:.1}ms of the {:.1}ms tick budget ({} ticks over), instrumentation upload excluded",
		pipeline.as_secs_f64() * 1e3 / TICKS as f64,
		tick.as_secs_f64() * 1e3,
		late,
	);
	eprintln!(
		"host bytes out: hd={} sd={} ({:.2} Mbps total), zero pixel readbacks",
		bytes.0,
		bytes.1,
		(bytes.0 + bytes.1) as f64 * 8.0 / elapsed.as_secs_f64() / 1e6,
	);
}

/// Mean per-plane error a decoded NVENC rendition may show against the CPU reference.
const ROUNDTRIP_TOLERANCE: u64 = 8;

/// The CPU reference for an RGBA gradient at `shift`, converted and then scaled to `output`.
fn expected(size: Size, shift: usize, color: Color, output: Size) -> I420 {
	let full = reference(&gradient(size, Format::Rgba8, shift), size, color);
	if output == size {
		full
	} else {
		full.resize(output).unwrap()
	}
}

/// Each capture moves the gradient half a width, so successive pictures differ
/// by more than twice the round-trip tolerance and a stale one cannot pass.
fn capture_shift(size: Size, capture: u64) -> usize {
	capture as usize * size.width as usize / 2
}

/// The pictures this test feeds are far enough apart for the tolerance to tell
/// them apart, at every rendition size. CPU only, so it guards the hardware
/// test's premise on every run.
#[test]
fn auto_external_captures_are_distinguishable() {
	let size = Size::new(320, 192);
	for output in [size, Size::new(160, 96)] {
		for capture in 1..6 {
			let previous = expected(size, capture_shift(size, capture - 1), Color::BT709, output);
			let current = expected(size, capture_shift(size, capture), Color::BT709, output);
			for (plane, a, b) in [
				("y", current.y(), previous.y()),
				("u", current.u(), previous.u()),
				("v", current.v(), previous.v()),
			] {
				let distance = mae(a, b);
				assert!(
					distance >= 2 * ROUNDTRIP_TOLERANCE,
					"{output} capture {capture}: {plane} differs from the previous capture by only {distance}"
				);
			}
		}
	}
}

/// Producers declare only their device; both renditions import, convert, and scale inside NVENC.
///
/// Every decoded rendition of every capture, in both channel orders, matches
/// the CPU conversion and resize of what the producer uploaded, so stale,
/// black, or channel-swapped output fails.
#[tokio::test]
#[ignore = "requires a Linux NVIDIA GPU with Vulkan/CUDA external memory and NVENC; run just rs nvidia"]
async fn vulkan_cuda_auto_external_encode() {
	let size = Size::new(320, 192);
	let color = Color::BT709;
	let producer = Producer::new(size).expect("NVIDIA Vulkan device required by opted-in test");
	let device = producer.contract().device;
	let decode = crate::decode::Config {
		backend: crate::decode::Backend::Software,
		..crate::decode::Config::new()
	};
	let mut renditions = Vec::new();
	for output in [size, Size::new(160, 96)] {
		let mut config = crate::encode::Config::new(output.width, output.height, crate::FrameRate::new(30, 1).unwrap());
		config.input = Some(device);
		config.color = Some(color);
		config
			.probe()
			.await
			.expect("probe the declared input device before capture");
		let encoder = crate::encode::Encoder::new(&config).expect("automatic external-image selection");
		assert_eq!(encoder.name(), "nvenc");
		let decoder = crate::decode::backend::open(&crate::decode::backend::Codec::H264.into(), &decode).unwrap();
		renditions.push((encoder, decoder));
	}

	let mut capture = 0u64;
	for format in [Format::Rgba8, Format::Bgra8] {
		let mut slot = Producer::on(size, 0x10de, format)
			.expect("NVIDIA Vulkan producer")
			.slot();
		for slot_frame in 0..3 {
			let ready = slot_frame * 2 + 1;
			let shift = capture_shift(size, capture);
			slot.owner_mut().upload(
				&gradient(size, format, shift),
				(slot_frame > 0).then_some(ready - 1),
				ready,
			);
			// SAFETY: the upload submitted the release and signals this timeline.
			let (image, completion) = unsafe { slot.publish(Timeline::new(ready, ready + 1).unwrap()) }.unwrap();
			let timestamp = moq_net::Timestamp::from_micros(capture * 33_333).unwrap();
			let frame = VideoFrame::new(timestamp, Surface::Vulkan(image));
			for (encoder, decoder) in &mut renditions {
				let output = encoder.size();
				encoder.cut().unwrap();
				let encoded = encoder
					.encode_all(&frame)
					.expect("external image encoded entirely on the GPU");
				assert_eq!(encoded.len(), 1, "one access unit for {output} capture {capture}");
				let mut decoded = Vec::new();
				for packet in encoded {
					decoded.extend(
						decoder
							.decode_all(packet.payload, packet.timestamp, packet.keyframe)
							.unwrap(),
					);
				}
				assert_eq!(decoded.len(), 1, "one picture for {output} capture {capture}");
				let actual = decoded[0].surface.to_i420().unwrap();
				assert_eq!(actual.size(), output);
				let expected = expected(size, shift, color, output);
				for (plane, actual, expected) in [
					("y", actual.y(), expected.y()),
					("u", actual.u(), expected.u()),
					("v", actual.v(), expected.v()),
				] {
					let error = mae(actual, expected);
					eprintln!("{format:?} {output} capture {capture} {plane} mae={error}");
					assert!(
						error < ROUNDTRIP_TOLERANCE,
						"{format:?} {output} capture {capture}: decoded {plane} differs from the reference by {error}"
					);
				}
			}
			drop(frame);
			slot = completion
				.wait()
				.await
				.expect("producer slot returned after both renditions");
			capture += 1;
		}
	}
}

/// How many CUDA completion workers this process runs, one per open `Converter`.
/// nextest gives each test its own process, so no other test's are counted.
fn converters() -> usize {
	std::fs::read_dir("/proc/self/task")
		.unwrap()
		.filter(|task| {
			// The kernel keeps 15 bytes of "moq-video-vulkan-cuda". A thread that
			// exited since the listing has no name left to read.
			std::fs::read_to_string(task.as_ref().unwrap().path().join("comm"))
				.is_ok_and(|name| name.trim_end() == "moq-video-vulka")
		})
		.count()
}

/// Only an encoder that converts an image itself opens a converter: not a probe,
/// not CPU input, not a rendition reusing the conversion cached on the image, and
/// not one given the converted frame.
#[tokio::test]
#[ignore = "requires a Linux NVIDIA GPU with Vulkan/CUDA external memory and NVENC; run just rs nvidia"]
async fn vulkan_cuda_converter_opens_on_the_first_conversion() {
	let size = Size::new(320, 192);
	let color = Color::BT709;
	let producer = Producer::new(size).expect("NVIDIA Vulkan device required by opted-in test");
	let device = producer.contract().device;
	let pixels = gradient(size, Format::Rgba8, 0);

	let mut renditions = Vec::new();
	for output in [size, Size::new(160, 96)] {
		let mut config = crate::encode::Config::new(output.width, output.height, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named("nvenc".into());
		config.input = Some(device);
		config.color = Some(color);
		// The smaller rendition also takes the full-size converted frame.
		config.resize = Some(crate::resize::Config::default());
		config.probe().await.expect("probe NVENC");
		let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");
		let cpu = Surface::I420(expected(size, 0, color, output));
		let packets = encoder
			.encode_all(&VideoFrame::new(moq_net::Timestamp::ZERO, cpu))
			.expect("encode a CPU frame");
		assert_eq!(packets.len(), 1);
		renditions.push(encoder);
	}
	assert_eq!(converters(), 0, "a converter opened before any Vulkan image");

	let mut slot = producer.slot();
	for capture in 0..2u64 {
		let ready = capture * 2 + 1;
		slot.owner_mut()
			.upload(&pixels, (capture > 0).then_some(ready - 1), ready);
		// SAFETY: the upload submitted the release and signals this timeline.
		let (image, completion) = unsafe { slot.publish(Timeline::new(ready, ready + 1).unwrap()) }.unwrap();
		let timestamp = moq_net::Timestamp::from_micros((capture + 1) * 33_333).unwrap();
		let frame = VideoFrame::new(timestamp, Surface::Vulkan(image.clone()));
		for encoder in &mut renditions {
			assert_eq!(encoder.encode_all(&frame).expect("encode a Vulkan image").len(), 1);
		}
		let converted = image
			.converted(color, || panic!("the first rendition cached its conversion"))
			.unwrap();
		drop((frame, image));

		let timestamp = moq_net::Timestamp::from_micros((capture + 1) * 33_333 + 16_000).unwrap();
		let packets = renditions[1]
			.encode_all(&VideoFrame::new(timestamp, Surface::Cuda(converted)))
			.expect("encode a converted frame");
		assert_eq!(packets.len(), 1);

		// The worker returned the slot, so it is running and named by now.
		slot = completion.wait().await.expect("completion worker stopped");
		assert_eq!(
			converters(),
			1,
			"only the first rendition converts, at capture {capture}"
		);
	}
}

/// GPU (box filter) and CPU (bilinear convolution) resizes agree on a smooth
/// gradient.
#[test]
#[ignore = "requires a Linux NVIDIA GPU with CUDA; run just rs nvidia"]
fn cuda_resize_matches_cpu() {
	let ctx = CudaContext::new(0).expect("CUDA device 0");

	let (w, h) = (322u32, 242u32); // odd-ish sizes: exercise pitch != width
	let src_i420 = crate::frame::tests::gradient_i420(w, h);

	let mut nv12 = src_i420.y().to_vec();
	nv12.extend(src_i420.u().iter().zip(src_i420.v()).flat_map(|(u, v)| [*u, *v]));
	let frame = decoded(&Frames::new(&ctx), &ctx, Size::new(w, h), &nv12);
	assert!(frame.pitch > w);

	// A consumer can request packed NV12 without copying the source padding.
	assert_eq!(frame.device_ordinal(), ctx.ordinal());
	let pool = Arc::new(Pool::new(Device::new(&ctx), None));
	let packed = Frame::pooled(pool.reserve().unwrap(), Size::new(w, h), w, None).unwrap();
	let stream = ctx.new_stream().unwrap();
	let dst = Destination {
		ptr: packed.buf.ptr(),
		len: nv12_len(h, w).unwrap(),
		pitch: w,
	};
	// SAFETY: packed is a distinct allocation of that length on this stream's device.
	unsafe { frame.copy_to_device(dst, stream.cu_stream().cast()) }.unwrap();
	assert_eq!(packed.download_i420().unwrap().data, src_i420.data);

	let scaled = frame.resize(Size::new(160, 120)).unwrap();
	let gpu = scaled.download_i420().unwrap();
	let cpu = src_i420.resize(Size::new(160, 120)).unwrap();

	assert_eq!((gpu.width, gpu.height), (160, 120));
	assert!(mae(gpu.y(), cpu.y()) < 4, "GPU and CPU luma disagree");
	assert!(mae(gpu.u(), cpu.u()) < 4, "GPU and CPU u disagree");
	assert!(mae(gpu.v(), cpu.v()) < 4, "GPU and CPU v disagree");
}

/// The picture in `target`, read back to the CPU.
fn download(target: &Target) -> I420 {
	let buffer = target.buffer();
	I420::from_nv12(&buffer.download().unwrap(), Size::new(buffer.width(), buffer.height())).unwrap()
}

/// A frame as NVDEC returns one, holding the packed `nv12` picture.
fn decoded(frames: &Frames, ctx: &Arc<CudaContext>, size: Size, nv12: &[u8]) -> Frame {
	let mut buffer =
		kodecs_nvenc::cuda::Buffer::new(ctx, kodecs_nvenc::cuda::Size::new(size.width, size.height)).unwrap();
	buffer.upload(nv12).unwrap();
	frames.wrap(buffer)
}

fn gray_frame(frames: &Frames, ctx: &Arc<CudaContext>) -> Frame {
	decoded(frames, ctx, Size::new(32, 32), &[128; 32 * 32 * 3 / 2])
}

#[test]
#[ignore = "requires CUDA, run just rs nvidia"]
fn resize_releases_idle_context() {
	let ctx = CudaContext::new(0).unwrap();
	let context = Arc::downgrade(&ctx);
	let pool = Frames::new(&ctx);
	let frame = gray_frame(&pool, &ctx);
	let mut target = Target::new(&ctx, Size::new(16, 16)).unwrap();
	target.fill(&frame).unwrap();
	let loaded = Arc::downgrade(&kernels(&ctx).unwrap());
	drop(ctx);
	drop(frame);
	drop(pool);
	assert!(loaded.upgrade().is_some());
	drop(target);
	assert!(loaded.upgrade().is_none());
	assert!(context.upgrade().is_none());
}

#[test]
#[ignore = "requires CUDA, run just rs nvidia"]
fn resize_reuses_kernels_between_frames() {
	let ctx = CudaContext::new(0).unwrap();
	let pool = Frames::new(&ctx);
	let resize = || {
		let frame = gray_frame(&pool, &ctx);
		frame.resize(Size::new(16, 16)).unwrap();
	};
	resize();
	let first = Arc::downgrade(&kernels(&ctx).unwrap());
	resize();
	assert!(Arc::ptr_eq(&first.upgrade().unwrap(), &kernels(&ctx).unwrap()));
	drop(pool);
	assert!(first.upgrade().is_none());
}

/// The refusals need no GPU, so they run on every host.
#[test]
fn copy_destination_must_hold_the_frame() {
	let size = Size::new(320, 240);
	let exact = Destination {
		ptr: 0x1000,
		len: 512 * 240 * 3 / 2,
		pitch: 512,
	};
	exact.check(size).unwrap();

	// One byte short of the last row.
	let short = Destination {
		len: exact.len - 1,
		..exact
	};
	assert!(short.check(size).unwrap_err().to_string().contains("needs 184320"));

	// The same buffer after the stream grew to a taller picture.
	assert!(exact.check(Size::new(320, 360)).is_err());

	// Rows would overlap, however long the buffer is.
	let narrow = Destination { pitch: 319, ..exact };
	assert!(narrow.check(size).unwrap_err().to_string().contains("pitch 319"));

	let null = Destination { ptr: 0, ..exact };
	assert!(null.check(size).unwrap_err().to_string().contains("null"));
}
