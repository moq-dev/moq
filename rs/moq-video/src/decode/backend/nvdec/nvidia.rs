use super::*;
use crate::decode::{Backend as DecodeBackend, Config as DecodeConfig};
use crate::encode::{Backend as EncodeBackend, Codec as EncodeCodec, Config as EncodeConfig, Encoder};
use crate::frame::I420;

/// A GPU that can't decode a stream says so, which is the stream's refusal
/// rather than a fault: a size past every NVDEC's range, and each codec this
/// backend takes either opening or being refused (AV1 before Ampere).
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn the_gpu_refuses_what_it_cannot_decode() {
	let oversized = Stream {
		size: Some(crate::Size::new(16384, 16384)),
		..Codec::H264.into()
	};
	match Nvdec::open(&oversized, &decode_config(None)) {
		Err(Error::UnsupportedCodec(reason)) => assert!(reason.contains("decode range"), "{reason}"),
		Err(other) => panic!("expected a refusal, got {other:?}"),
		Ok(_) => panic!("opened a 16384x16384 H.264 decoder"),
	}

	for codec in [Codec::H264, Codec::H265, Codec::Av1] {
		match Nvdec::open(&codec.into(), &decode_config(None)) {
			Ok(_) => {}
			Err(Error::UnsupportedCodec(reason)) => assert!(reason.contains("cannot decode"), "{reason}"),
			Err(other) => panic!("{codec:?} faulted on a working driver: {other:?}"),
		}
	}
}

fn decode_config(scale_hint: Option<crate::Size>) -> DecodeConfig {
	DecodeConfig {
		backend: DecodeBackend::Named(NAME.into()),
		scale_hint,
		..DecodeConfig::new()
	}
}

/// A static RGBA gradient that varies in both axes, so the chroma planes have
/// spatial structure and a pitch/layout bug corrupts the decoded image.
fn gradient_rgba(width: u32, height: u32) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let mut buf = vec![0u8; w * h * 4];
	for y in 0..h {
		for x in 0..w {
			let i = (y * w + x) * 4;
			buf[i] = (x * 255 / w) as u8;
			buf[i + 1] = (y * 255 / h) as u8;
			buf[i + 2] = ((x + y) * 255 / (w + h)) as u8;
			buf[i + 3] = 255;
		}
	}
	buf
}

/// Wrap a gradient RGBA buffer as the `index`th frame of a 30fps stream.
fn gradient_frame(rgba: &[u8], w: u32, h: u32, index: u64) -> crate::Frame {
	let surface = crate::Surface::rgba(rgba, crate::Size::new(w, h)).unwrap();
	crate::Frame::new(Timestamp::from_micros(index * 33_333).unwrap(), surface)
}

/// Mean absolute error between two equal-length planes.
fn mae(a: &[u8], b: &[u8]) -> u64 {
	assert_eq!(a.len(), b.len());
	a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64
}

/// Encode `frames` gradient frames with `encoder` and decode them through
/// NVDEC, returning the downloaded I420 pictures with their timestamps.
fn round_trip(mut encoder: Encoder, mut decoder: Box<dyn Backend>, w: u32, h: u32) -> Vec<(u64, I420)> {
	let rgba = gradient_rgba(w, h);
	let mut out = Vec::new();
	for i in 0..10u64 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		for encoded in encoder.encode_all(&gradient_frame(&rgba, w, h, i)).unwrap() {
			for decoded in decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
				let i420 = decoded.surface.to_i420().unwrap().into_owned();
				out.push((decoded.timestamp.as_micros().unwrap() as u64, i420));
			}
		}
	}
	for decoded in decoder.flush_all().unwrap() {
		let i420 = decoded.surface.to_i420().unwrap().into_owned();
		out.push((decoded.timestamp.as_micros().unwrap() as u64, i420));
	}
	assert!(!out.is_empty(), "NVDEC produced no frames");
	out
}

thread_local! {
	/// `cuvidCreateDecoder` calls this thread made through [`counting_api`].
	static CREATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

unsafe extern "C" fn counting_create(decoder: *mut CUvideodecoder, info: *mut CUVIDDECODECREATEINFO) -> cuvid::Status {
	CREATES.set(CREATES.get() + 1);
	// SAFETY: forwards the caller's pointers unchanged to the real entry point.
	unsafe { (cuvid::Api::get().unwrap().create_decoder)(decoder, info) }
}

/// The driver's entry points, counting `cuvidCreateDecoder` calls in [`CREATES`]. The
/// parser calls back on the thread feeding it, so a test counts only its own decoders.
fn counting_api() -> &'static cuvid::Api {
	Box::leak(Box::new(cuvid::Api {
		create_decoder: counting_create,
		..*cuvid::Api::get().unwrap()
	}))
}

/// The transcode feed drains at every group end, so a drain must leave the
/// decoder decoding the next keyframe and everything behind it, without
/// creating the decoder again: the driver serializes that across every
/// process on the GPU, at tens of milliseconds each.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_decodes_after_a_flush() {
	let (w, h) = (320u32, 240u32);
	let mut encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut decoder = Nvdec::new(&Codec::H264.into(), &decode_config(None)).expect("NVDEC H.264 decoder");
	decoder.state.api = counting_api();
	let created = CREATES.get();
	let rgba = gradient_rgba(w, h);

	let mut decoded = Vec::new();
	for group in 0..3u64 {
		let mut timestamps = Vec::new();
		encoder.cut().unwrap();
		for i in 0..10u64 {
			for encoded in encoder
				.encode_all(&gradient_frame(&rgba, w, h, group * 10 + i))
				.unwrap()
			{
				let frames = decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap();
				timestamps.extend(frames.iter().map(|frame| frame.timestamp.as_micros().unwrap() as u64));
			}
		}
		let frames = decoder.flush_all().unwrap();
		timestamps.extend(frames.iter().map(|frame| frame.timestamp.as_micros().unwrap() as u64));
		// A second flush lands on a parser that has seen no packet yet.
		assert!(
			decoder.flush_all().unwrap().is_empty(),
			"a repeated flush hands back nothing"
		);
		decoded.push(timestamps);
	}

	for (group, timestamps) in decoded.iter().enumerate() {
		let expected: Vec<u64> = (0..10).map(|i| (group as u64 * 10 + i) * 33_333).collect();
		assert_eq!(timestamps, &expected, "group {group} after {group} flushes");
	}
	assert_eq!(
		CREATES.get() - created,
		1,
		"the first keyframe created the decoder, and no flush created another"
	);
}

/// A decode config sharing `pool`.
fn pooled_config(pool: &crate::decode::Pool) -> DecodeConfig {
	DecodeConfig {
		pool: Some(pool.clone()),
		..decode_config(None)
	}
}

/// A pool of `max_idle` decoders for pictures up to `width` by `height`, no larger than a test
/// needs: they share the GPU's memory with every other test.
fn pool(max_idle: usize, width: u32, height: u32) -> crate::decode::Pool {
	let mut config = crate::decode::PoolConfig::new(max_idle.try_into().unwrap());
	config.max_picture = crate::Size::new(width, height);
	crate::decode::Pool::new(config)
}

/// Decode a ten-frame software-encoded gradient of `w` by `h`, checking its pictures.
fn decode_gradient(config: &DecodeConfig, w: u32, h: u32) {
	let encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut decoder = Nvdec::new(&Codec::H264.into(), config).expect("NVDEC H.264 decoder");
	decoder.state.api = counting_api();
	let expected = I420::from_rgba_inferred(&gradient_rgba(w, h), crate::Size::new(w, h)).unwrap();
	let decoded = round_trip(encoder, Box::new(decoder), w, h);
	assert_eq!(decoded.len(), 10);
	for (timestamp, i420) in &decoded {
		assert_eq!((i420.width, i420.height), (w, h), "at {timestamp}");
		assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
		assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
	}
}

/// Streams given a pool take its idle decoder instead of creating one, whatever their size,
/// and give it back when they close, for the next stream.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn a_pooled_decoder_serves_one_stream_after_another() {
	let pool = pool(1, 640, 368);
	let config = pooled_config(&pool);
	pool.prewarm(Codec::H264, &config).unwrap();
	assert_eq!(pool.idle(), 1, "prewarm created a decoder");
	let created = CREATES.get();

	for (w, h) in [(320, 240), (640, 360), (160, 128)] {
		decode_gradient(&config, w, h);
		assert_eq!(pool.idle(), 1, "the {w}x{h} stream gave the one decoder back");
	}
	assert_eq!(CREATES.get(), created, "every stream took the prewarmed decoder");
}

/// A stream larger than the pool's pictures creates a decoder of its own and leaves the
/// pool as it was, also when it closes.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn a_stream_past_the_pool_picture_bypasses_the_pool() {
	let pool = pool(2, 160, 128);
	decode_gradient(&pooled_config(&pool), 320, 240);
	assert_eq!(pool.idle(), 0, "a decoder sized to one stream never joins the pool");
}

/// A pool of pictures no device decodes says so when asked for one, and costs the streams
/// the device does decode nothing.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn a_pool_picture_past_the_device_leaves_streams_decoding() {
	let pool = pool(2, 16384, 16384);
	let config = pooled_config(&pool);
	assert!(matches!(
		pool.prewarm(Codec::H264, &config),
		Err(Error::UnsupportedCodec(reason)) if reason.contains("decode range")
	));
	decode_gradient(&config, 320, 240);
	assert_eq!(pool.idle(), 0);
}

/// A device NVDEC does not drive never gets a decoder on the first GPU, where no stream of
/// that config would look for it.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn a_device_of_another_kind_prewarms_nothing() {
	let pool = pool(1, 320, 240);
	let config = DecodeConfig {
		backend: DecodeBackend::Auto,
		device: crate::Device::Video("/dev/video11".into()),
		..pooled_config(&pool)
	};
	pool.prewarm(Codec::H264, &config).unwrap();
	assert_eq!(pool.idle(), 0);
}

/// A decoder keeps the deinterlace mode it was created with, so an interlaced stream never
/// takes one that weaves its fields, and its own serves the next interlaced stream.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn an_interlaced_stream_takes_only_a_deinterlacing_decoder() {
	let sample = Bytes::from_static(include_bytes!("../../test_data/1080i.h264"));
	let second = sample.windows(5).rposition(|nal| nal == [0, 0, 0, 1, 9]).unwrap();
	let decode = |config: &DecodeConfig| {
		let mut decoder = Nvdec::new(&Codec::H264.into(), config).expect("NVDEC H.264 decoder");
		decoder.state.api = counting_api();
		let mut frames = Vec::new();
		for (index, unit) in [sample.slice(..second), sample.slice(second..)].into_iter().enumerate() {
			let timestamp = Timestamp::from_micros(index as u64 * 33_333).unwrap();
			frames.extend(decoder.decode_all(unit, timestamp, index == 0).unwrap());
		}
		frames.extend(decoder.flush_all().unwrap());
		let pixels: Vec<_> = frames
			.iter()
			.map(|frame| frame.surface.to_i420().unwrap().into_owned().y().to_vec())
			.collect();
		assert_eq!(pixels.len(), 2);
		pixels
	};
	let expected = decode(&decode_config(None));

	let pool = pool(2, 1920, 1088);
	let config = pooled_config(&pool);
	pool.prewarm(Codec::H264, &config).unwrap();
	let created = CREATES.get();
	assert!(decode(&config) == expected, "decoded as without a pool");
	assert_eq!(CREATES.get(), created + 1, "the weaving decoder was left alone");
	assert_eq!(pool.idle(), 2);
	assert!(decode(&config) == expected, "the reused decoder deinterlaces too");
	assert_eq!(
		CREATES.get(),
		created + 1,
		"the second interlaced stream reused the first's"
	);
}

/// A decoder that failed is destroyed rather than handed to the next stream.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn a_failed_decoder_never_joins_the_pool() {
	let pool = pool(1, 320, 240);
	let config = pooled_config(&pool);
	let mut encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut decoder = Nvdec::new(&Codec::H264.into(), &config).expect("NVDEC H.264 decoder");
	let rgba = gradient_rgba(320, 240);
	for encoded in encoder.encode_all(&gradient_frame(&rgba, 320, 240, 0)).unwrap() {
		decoder.decode_all(encoded.payload, encoded.timestamp, true).unwrap();
	}
	assert!(decoder.state.decoder.is_some());
	// As a callback reports a failed cuvid call.
	decoder.state.error = Some(codec_err("decode failed".into()));
	decoder.flush().unwrap_err();
	drop(decoder);
	assert_eq!(pool.idle(), 0);
}

/// H.264 through the real hardware: openh264 encodes a gradient (Annex-B,
/// inline SPS/PPS) and NVDEC decodes it. Asserts the downloaded NV12 -> I420
/// picture matches the input (a layout bug shears a plane and blows the MAE)
/// and that timestamps ride the parser through 1:1.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_h264_round_trip() {
	let (w, h) = (320u32, 240u32);
	let encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let decoder = Nvdec::open(&Codec::H264.into(), &decode_config(None)).expect("NVDEC H.264 decoder");

	let expected = I420::from_rgba_inferred(&gradient_rgba(w, h), crate::Size::new(w, h)).unwrap();
	let decoded = round_trip(encoder, decoder, w, h);

	for (i, (timestamp, i420)) in decoded.iter().enumerate() {
		// Zero display delay and no B-frames: one-in one-out, in order.
		assert_eq!(*timestamp, i as u64 * 33_333, "timestamp did not ride the parser");
		assert_eq!((i420.width, i420.height), (w, h));
		assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
		assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
		assert!(mae(i420.v(), expected.v()) < 8, "V plane corrupt");
	}
}

/// The decoder-side scaler: decode 320x240 at a 160x120 target and compare
/// against a CPU downscale of the input. Loose MAE bound (two different
/// scaling kernels), but a plane swap or a pitch bug still blows it up.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_resize_scales_output() {
	let (w, h) = (320u32, 240u32);
	let encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let decoder = Nvdec::open(&Codec::H264.into(), &decode_config(Some(crate::Size::new(160, 120))))
		.expect("NVDEC H.264 decoder");

	// Nearest-neighbor reference downscale of the expected picture.
	let full = I420::from_rgba_inferred(&gradient_rgba(w, h), crate::Size::new(w, h)).unwrap();
	let sample = |plane: &[u8], pw: usize, x: usize, y: usize| plane[y * 2 * pw + x * 2];
	let mut expected_y = vec![0u8; 160 * 120];
	for y in 0..120 {
		for x in 0..160 {
			expected_y[y * 160 + x] = sample(full.y(), w as usize, x, y);
		}
	}

	let decoded = round_trip(encoder, decoder, w, h);
	for (_, i420) in &decoded {
		assert_eq!((i420.width, i420.height), (160, 120), "resize was not applied");
		assert!(mae(i420.y(), &expected_y) < 12, "scaled Y plane corrupt");
	}
}

/// H.265 has no software encoder, so the HEVC round trip rides NVENC on the
/// encode side and NVDEC on the decode side.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_h265_round_trip() {
	let (w, h) = (320u32, 240u32);
	let encoder = Encoder::new(&EncodeConfig {
		codec: EncodeCodec::H265,
		backend: EncodeBackend::Named("nvenc".into()),
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.expect("open NVENC H.265");
	let decoder = Nvdec::open(&Codec::H265.into(), &decode_config(None)).expect("NVDEC H.265 decoder");

	let expected = I420::from_rgba_inferred(&gradient_rgba(w, h), crate::Size::new(w, h)).unwrap();
	let decoded = round_trip(encoder, decoder, w, h);
	for (_, i420) in &decoded {
		assert_eq!((i420.width, i420.height), (w, h));
		assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
		assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
		assert!(mae(i420.v(), expected.v()) < 8, "V plane corrupt");
	}
}

/// The full zero-copy loop: NVDEC decodes to CUDA frames, NVENC re-encodes
/// them straight from device memory (the registered-resource path), and a
/// software decode of the re-encoded stream still matches the original
/// picture. No CPU pixels exist between NVDEC and NVENC.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_to_nvenc_zero_copy() {
	let (w, h) = (320u32, 240u32);
	// Source stream: software-encoded gradient.
	let source = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	// Decode at half size so the hardware scaler is in the loop too.
	let decoder =
		Nvdec::open(&Codec::H264.into(), &decode_config(Some(crate::Size::new(160, 120)))).expect("NVDEC decoder");

	let mut nvenc = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Named("nvenc".into()),
		..EncodeConfig::new(160, 120, crate::FrameRate::new(30, 1).unwrap())
	})
	.expect("NVENC encoder");

	// GPU transcode: every decoded frame must be CUDA-resident.
	let decoded = {
		let rgba = gradient_rgba(w, h);
		let mut source = source;
		let mut decoder = decoder;
		let mut frames = Vec::new();
		for i in 0..10u64 {
			if i == 0 {
				source.cut().unwrap();
			}
			for encoded in source.encode_all(&gradient_frame(&rgba, w, h, i)).unwrap() {
				frames.extend(decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap());
			}
		}
		frames
	};
	assert!(!decoded.is_empty());

	let mut packets = Vec::new();
	for (i, out) in decoded.into_iter().enumerate() {
		assert!(
			matches!(out.surface, Surface::Cuda(_)),
			"NVDEC produced a non-CUDA frame; the zero-copy path is not exercised"
		);
		if i == 0 {
			nvenc.cut().unwrap();
		}
		packets.extend(nvenc.encode_all(&out).unwrap());
	}
	packets.extend(nvenc.flush_all().unwrap());
	assert!(!packets.is_empty(), "NVENC produced no packets from CUDA frames");

	// Decode the re-encoded stream in software and compare to the source.
	let expected = {
		let full = I420::from_rgba_inferred(&gradient_rgba(w, h), crate::Size::new(w, h)).unwrap();
		let mut y = vec![0u8; 160 * 120];
		for row in 0..120 {
			for col in 0..160 {
				y[row * 160 + col] = full.y()[row * 2 * w as usize + col * 2];
			}
		}
		y
	};
	let mut check = crate::decode::backend::open(
		&crate::decode::backend::Codec::H264.into(),
		&DecodeConfig {
			backend: DecodeBackend::Software,
			..DecodeConfig::new()
		},
	)
	.unwrap();
	let mut last = None;
	for (i, encoded) in packets.into_iter().enumerate() {
		for out in check.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
			last = Some(out.surface.to_i420().unwrap().into_owned());
		}
	}
	let last = last.expect("software decoder produced no frames");
	assert_eq!((last.width, last.height), (160, 120));
	assert!(mae(last.y(), &expected) < 16, "transcoded Y plane corrupt");
}

/// A decoded frame copies into caller-owned memory at the caller's own pitch, byte
/// for byte what the CPU download reads and nothing in the padding, and a buffer
/// the frame would overrun is refused untouched.
#[test]
#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
fn nvdec_copies_to_caller_memory() {
	use cudarc::driver::result;

	const PADDING: u8 = 0xA5;
	let (w, h) = (320u32, 240u32);
	let mut encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Software,
		..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	})
	.unwrap();
	let mut decoder = Nvdec::open(&Codec::H264.into(), &decode_config(None)).expect("NVDEC H.264 decoder");
	encoder.cut().unwrap();
	let mut decoded = Vec::new();
	for encoded in encoder
		.encode_all(&gradient_frame(&gradient_rgba(w, h), w, h, 0))
		.unwrap()
	{
		decoded.extend(decoder.decode_all(encoded.payload, encoded.timestamp, true).unwrap());
	}
	decoded.extend(decoder.flush_all().unwrap());
	let frame = decoded.first().expect("NVDEC produced no frames");
	let Surface::Cuda(cuda) = &frame.surface else {
		panic!("NVDEC produced a non-CUDA frame");
	};

	// A pitch NVDEC would not pick, so a copy at the source's pitch shears.
	let pitch = 1000u32;
	assert!(pitch > w && pitch != cuda.pitch);
	let len = pitch as usize * h as usize * 3 / 2;
	let ctx = CudaContext::new(cuda.device_ordinal()).unwrap();
	ctx.bind_to_thread().unwrap();
	let stream = ctx.new_stream().unwrap();
	// SAFETY: a plain allocation, freed once below.
	let ptr = unsafe { result::malloc_sync(len) }.unwrap();
	// SAFETY: `ptr` is `len` bytes on the current context.
	unsafe { result::memset_d8_sync(ptr, PADDING, len) }.unwrap();
	let download = || {
		let mut host = vec![0u8; len];
		// SAFETY: `ptr` is `len` bytes on the current context.
		unsafe { result::memcpy_dtoh_sync(&mut host, ptr) }.unwrap();
		host
	};

	let dst = cuda::Destination { ptr, len, pitch };
	for bad in [
		cuda::Destination { len: len - 1, ..dst },
		cuda::Destination { pitch: w - 1, ..dst },
	] {
		// SAFETY: `ptr` holds at least `bad.len` bytes that nothing else uses, on `stream`'s device.
		unsafe { cuda.copy_to_device(bad, stream.cu_stream().cast()) }.expect_err("an overrun must be refused");
	}
	assert!(download().iter().all(|&byte| byte == PADDING), "a refused copy wrote");

	// SAFETY: `ptr` is `len` bytes that nothing else uses, on `stream`'s device.
	unsafe { cuda.copy_to_device(dst, stream.cu_stream().cast()) }.unwrap();
	let host = download();
	// SAFETY: allocated above, and every copy on it has completed.
	unsafe { result::free_sync(ptr) }.unwrap();

	let (w, h) = (w as usize, h as usize);
	let expected = frame.surface.to_i420().unwrap();
	let mut nv12 = expected.y().to_vec();
	for (u, v) in expected.u().iter().zip(expected.v()) {
		nv12.extend([u, v]);
	}
	assert_eq!(nv12.len(), w * h * 3 / 2);
	for (index, (row, expected)) in host.chunks_exact(pitch as usize).zip(nv12.chunks_exact(w)).enumerate() {
		assert!(row[..w] == *expected, "row {index} differs from the CPU download");
		assert!(
			row[w..].iter().all(|&byte| byte == PADDING),
			"row {index} wrote into the padding"
		);
	}
}
