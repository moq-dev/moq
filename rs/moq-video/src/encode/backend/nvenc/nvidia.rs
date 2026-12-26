use super::*;

/// A mid-gray RGBA frame, encodable without a camera.
fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
	vec![0x80u8; width as usize * height as usize * 4]
}

/// Wrap a 320x240 gray RGBA buffer as the `index`th frame of a 30fps stream.
fn gray_frame(rgba: &[u8], index: u64) -> crate::Frame {
	let surface = crate::Surface::rgba(rgba, crate::Size::new(320, 240)).unwrap();
	crate::Frame::new(moq_net::Timestamp::from_micros(index * 33_333).unwrap(), surface)
}

/// H.264 NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
fn h264_nal_types(annexb: &[u8]) -> Vec<u8> {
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

/// HEVC NAL unit types in an Annex-B buffer (type = `(byte >> 1) & 0x3f`).
fn hevc_nal_types(annexb: &[u8]) -> Vec<u8> {
	let mut types = Vec::new();
	let mut i = 0;
	while i + 3 < annexb.len() {
		if annexb[i..i + 3] == [0, 0, 1] {
			types.push((annexb[i + 3] >> 1) & 0x3f);
			i += 3;
		} else {
			i += 1;
		}
	}
	types
}

/// H.264 IDRs carry inline SPS+PPS+slice. A mid-stream forced IDR repeats the parameter
/// sets: the avc3 importer relies on every IDR carrying its own SPS/PPS, which
/// NVENC only does with `repeatSPSPPS` enabled.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h264_keyframes_carry_param_sets() {
	let config = crate::encode::Config {
		backend: crate::encode::Backend::Named(NAME.into()),
		..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");
	assert_eq!(encoder.name(), NAME);

	let frame = gray_rgba(320, 240);
	// Force a keyframe on frame 0 and again mid-stream at frame 5.
	let mut first = Vec::new();
	let mut forced = Vec::new();
	for i in 0..10u32 {
		if i == 0 || i == 5 {
			encoder.cut().unwrap();
		}
		let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
		let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
		if i == 0 {
			first = joined;
		} else if i == 5 {
			forced = joined;
		}
	}

	let types = h264_nal_types(&first);
	assert!(types.contains(&7), "no SPS in first IDR: {types:?}");
	assert!(types.contains(&8), "no PPS in first IDR: {types:?}");
	assert!(types.contains(&5), "first packet is not an IDR: {types:?}");

	let types = h264_nal_types(&forced);
	assert!(types.contains(&5), "forced keyframe is not an IDR: {types:?}");
	assert!(types.contains(&7), "forced IDR is missing inline SPS: {types:?}");
	assert!(types.contains(&8), "forced IDR is missing inline PPS: {types:?}");
}

/// The H.264 SPS declares that no picture is reordered, so a decoder outputs
/// each one as it decodes it.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h264_sps_declares_no_reordering() {
	let config = crate::encode::Config {
		backend: crate::encode::Backend::Named(NAME.into()),
		..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");

	encoder.cut().unwrap();
	let encoded = encoder.encode_all(&gray_frame(&gray_rgba(320, 240), 0)).unwrap();
	let keyframe: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
	assert_eq!(super::super::test_util::declared_reorder(&keyframe), Some(0));
}

/// A picture too small for the GPU is refused by the size it needs, which the
/// driver itself does not say.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_refusal_names_the_minimum() {
	for codec in [Codec::H264, Codec::H265] {
		let config = crate::encode::Config {
			codec,
			..crate::encode::Config::new(64, 32, crate::FrameRate::new(30, 1).unwrap())
		};
		let error = Nvenc::open(&config).err().expect("64x32 is below every NVENC minimum");
		eprintln!("{error}");
		assert!(error.to_string().contains("minimum of"), "{codec:?}: {error}");
	}
}

/// Every preset opens a session for both codecs on real hardware, and none
/// holds a frame: each packet comes back from the call that submitted it,
/// which is what lets the presets differ in effort alone.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_every_preset_opens_and_holds_nothing() {
	for codec in [Codec::H264, Codec::H265] {
		for (preset, guid) in [
			(Preset::LowLatency, "p1"),
			(Preset::Balanced, "p4"),
			(Preset::Quality, "p7"),
		] {
			let config = crate::encode::Config {
				backend: crate::encode::Backend::Named(NAME.into()),
				codec,
				preset,
				..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
			};
			let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");
			assert_eq!(encoder.applied().preset, Some(preset));
			assert!(encoder.applied().controls.starts_with(guid), "{:?}", encoder.applied());

			let frame = gray_rgba(320, 240);
			for i in 0..5 {
				let encoded = encoder.encode_all(&gray_frame(&frame, i)).unwrap();
				assert_eq!(encoded.len(), 1, "{codec:?} {preset:?} held frame {i}");
			}
		}
	}
}

/// Rate control never drops a frame, even under a cap far below what fresh
/// noise costs.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_codes_every_frame_under_a_tight_cap() {
	use super::super::test_util::noise_units;

	for codec in [Codec::H264, Codec::H265] {
		let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.codec = codec;
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(50_000));
		config.frame_drops = FrameDrops::Never;
		let (fed, units) = noise_units(&config, 30).expect("open NVENC");
		assert_eq!(units, fed, "{codec:?} dropped a frame");
	}
}

/// A calm scene spends well under a generous cap, held there by the target
/// quality; a busy one is held to its cap, and to a lower one once
/// `set_bitrate` moves the peak. One opening keyframe, so the seconds measured
/// are rate control's alone.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_quality_under_a_cap() {
	use super::super::test_util::{Scene, spend};

	for codec in [Codec::H264, Codec::H265] {
		let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.codec = codec;
		config.join = std::time::Duration::from_secs(10);
		let at = |bps: u64| crate::encode::Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
			..config.clone()
		};

		let calm = spend(&at(4_000_000), Scene::Calm, None).expect("open NVENC");
		assert!(
			calm.mean < 1_000_000,
			"{codec:?}: a calm scene filled the cap: {calm:?}"
		);

		let busy = spend(&at(500_000), Scene::Busy, None).unwrap();
		// H.265 settles a little under the cap on noise (85% on an RTX 3070 Ti).
		assert!(
			busy.mean > 400_000,
			"{codec:?}: a busy scene fell short of the cap: {busy:?}"
		);
		assert!(busy.peak <= 525_000, "{codec:?}: a busy scene broke the cap: {busy:?}");

		let moved = spend(&at(500_000), Scene::Busy, Some(250_000)).unwrap();
		assert!(
			(200_000..=262_500).contains(&moved.peak),
			"{codec:?}: the peak did not follow set_bitrate: {moved:?}"
		);
	}
}

/// A new session's opening keyframe is the size a running one codes the same
/// picture at. Unrehearsed, it was half again to twice that, spending the VBV the
/// pictures after it needed; rehearsed with no refill, it was under half.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_opens_on_the_keyframe_a_running_session_codes() {
	use super::super::test_util::openings;

	for codec in [Codec::H264, Codec::H265] {
		let mut config = crate::encode::Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.codec = codec;
		config.join = std::time::Duration::from_secs(8);
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(2_500_000));
		let [running, opening] = openings(&config);
		assert!(
			opening[0].abs_diff(running[0]) * 5 < running[0],
			"{codec:?}: opened with {opening:?} bytes against {running:?}"
		);
	}
}

/// A still, detailed picture's periodic keyframe is held to the VBV, a few
/// frames of the cap; a ceiling keeps it sharp by spending past the cap
/// instead.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_qp_ceiling_keeps_a_still_keyframe_sharp() {
	use super::super::test_util::still_keyframe;

	for codec in [Codec::H264, Codec::H265] {
		let at = |qp| crate::encode::Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			codec,
			qp,
			..crate::encode::Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())
		};
		let (held, _) = still_keyframe(&at(Qp::default())).expect("open NVENC");
		let (sharp, controls) = still_keyframe(&at(Qp::default().with_max(34))).unwrap();
		assert!(controls.contains("within QP 0-34"), "{codec:?}: {controls}");
		eprintln!("{codec:?} second keyframe: {held} bytes without a ceiling, {sharp} with QP 34");
		assert!(
			sharp > 2 * held,
			"{codec:?}: the ceiling did not sharpen the keyframe: {held} -> {sharp}"
		);
	}
}

/// A floor above the target quality holds a calm scene coarser, and so
/// cheaper, under a ceiling as well.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_qp_floor_holds_under_a_ceiling() {
	use super::super::test_util::{Scene, spend};

	for codec in [Codec::H264, Codec::H265] {
		let at = |qp| crate::encode::Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(4_000_000)),
			codec,
			join: std::time::Duration::from_secs(10),
			qp,
			..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		};
		let floored = spend(&at(Qp::default().with_min(38).with_max(42)), Scene::Calm, None).expect("open NVENC");
		let unfloored = spend(&at(Qp::default().with_max(42)), Scene::Calm, None).unwrap();
		assert!(
			unfloored.mean > floored.mean * 3 / 2,
			"{codec:?}: a floor of 38 {floored:?} against none {unfloored:?}"
		);
	}
}

/// A refused retune leaves the session encoding at its last accepted rate,
/// and a later retune is accepted by the real driver.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_refused_retune_keeps_encoding() {
	let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.backend = crate::encode::Backend::Named(NAME.into());
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(1_000_000));
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");

	let frame = gray_rgba(320, 240);
	assert!(!encoder.encode_all(&gray_frame(&frame, 0)).unwrap().is_empty());
	encoder
		.set_bitrate(moq_net::bandwidth::Rate::ZERO)
		.expect_err("a zero rate must be refused");
	assert_eq!(encoder.bitrate(), moq_net::bandwidth::Rate::from_bps(1_000_000));
	encoder
		.set_bitrate(moq_net::bandwidth::Rate::from_bps(500_000))
		.unwrap();
	for i in 1..5 {
		assert!(!encoder.encode_all(&gray_frame(&frame, i)).unwrap().is_empty());
	}
}

/// The HEVC GUID path emits Annex-B with a self-contained IRAP
/// (VPS+SPS+PPS+IDR slice) and repeats them on a mid-stream forced keyframe,
/// which the hev1 importer relies on.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h265_keyframes_carry_param_sets() {
	let config = crate::encode::Config {
		codec: crate::encode::Codec::H265,
		backend: crate::encode::Backend::Named(NAME.into()),
		..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");
	assert_eq!(encoder.name(), NAME);
	assert_eq!(encoder.codec(), crate::encode::Codec::H265);

	let frame = gray_rgba(320, 240);
	let mut first = Vec::new();
	let mut forced = Vec::new();
	for i in 0..10u32 {
		if i == 0 || i == 5 {
			encoder.cut().unwrap();
		}
		let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
		let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
		if i == 0 {
			first = joined;
		} else if i == 5 {
			forced = joined;
		}
	}

	let is_irap = |t: &u8| (16..=23).contains(t);
	let types = hevc_nal_types(&first);
	assert!(types.contains(&32), "no VPS in first IRAP: {types:?}");
	assert!(types.contains(&33), "no SPS in first IRAP: {types:?}");
	assert!(types.contains(&34), "no PPS in first IRAP: {types:?}");
	assert!(types.iter().any(is_irap), "first packet is not an IRAP: {types:?}");

	let types = hevc_nal_types(&forced);
	assert!(types.iter().any(is_irap), "forced keyframe is not an IRAP: {types:?}");
	assert!(types.contains(&32), "forced IRAP is missing inline VPS: {types:?}");
	assert!(types.contains(&33), "forced IRAP is missing inline SPS: {types:?}");
	assert!(types.contains(&34), "forced IRAP is missing inline PPS: {types:?}");
}

/// The capture producer never cuts and relies on the backend to insert
/// periodic IDRs at the GOP boundary. Verify those happen without a cut and
/// each carries inline SPS/PPS, so a mid-stream subscriber can join at any
/// GOP boundary.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h264_periodic_idr_at_gop() {
	let mut config = crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	config.backend = crate::encode::Backend::Named(NAME.into());
	config.join = std::time::Duration::from_millis(100);
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");

	let frame = gray_rgba(320, 240);
	let mut idr_frames = Vec::new();
	// Never force a keyframe (only frame 0 would be); the backend must insert
	// IDRs at frames 3 and 6 on its own.
	for i in 0..7u32 {
		let encoded = encoder.encode_all(&gray_frame(&frame, i.into())).unwrap();
		let joined: Vec<u8> = encoded.iter().flat_map(|f| f.payload.iter()).copied().collect();
		let types = h264_nal_types(&joined);
		if types.contains(&5) {
			assert!(types.contains(&7), "periodic IDR at frame {i} missing SPS: {types:?}");
			assert!(types.contains(&8), "periodic IDR at frame {i} missing PPS: {types:?}");
			idr_frames.push(i);
		}
	}
	assert_eq!(idr_frames, vec![0, 3, 6], "IDRs not at the expected GOP boundaries");
}

/// A static RGBA gradient that varies in both axes, so the chroma planes have
/// spatial structure and an input-pitch bug shears the decoded image.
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

/// End-to-end pitch check with no external decoder: encode a spatial gradient
/// through NVENC, decode it with the in-crate openh264 software decoder, and
/// assert the result matches the input. The input buffer's pitch exceeds the
/// width (e.g. 512 for 300), so a flat copy would shear the image; this guards
/// the write in [`cuda::Target::upload`]. Uses a width that is not a multiple
/// of 64 so pitch != width is actually exercised.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h264_pitched_write_roundtrips() {
	let (w, h) = (300u32, 240u32);
	let config = crate::encode::Config {
		backend: crate::encode::Backend::Named(NAME.into()),
		..crate::encode::Config::new(w, h, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");

	let rgba = gradient_rgba(w, h);
	let expected = crate::frame::I420::from_rgba_inferred(&rgba, crate::Size::new(w, h)).unwrap();

	let decode_config = crate::decode::Config {
		backend: crate::decode::Backend::Software,
		..crate::decode::Config::new()
	};
	let mut decoder =
		crate::decode::backend::open(&crate::decode::backend::Codec::H264.into(), &decode_config).unwrap();

	// A static image, so every decoded frame equals the input regardless of
	// decoder latency or frame reordering.
	let mut decoded = None;
	for i in 0..10u64 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
		let frame = crate::Frame::new(moq_net::Timestamp::from_micros(i * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			for out in decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
				decoded = Some(out.surface.to_i420().unwrap().into_owned());
			}
		}
	}
	let decoded = decoded.expect("decoder produced at least one frame");

	// Mean absolute error per plane. A pitch bug shears the chroma and pushes
	// this well above 20; compression alone keeps it near zero.
	let mae = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64;
	assert!(mae(decoded.y(), expected.y()) < 8, "Y plane corrupt (pitch?)");
	assert!(mae(decoded.u(), expected.u()) < 8, "U plane corrupt (pitch?)");
	assert!(mae(decoded.v(), expected.v()) < 8, "V plane corrupt (pitch?)");
}

/// A detailed pattern translated by `shift` pixels, so P-frames are cheap
/// (pure motion) while an I-frame has to code every texel from scratch: the
/// IDR-versus-P size ratio this produces is the one a real camera sees.
fn textured_rgba(width: u32, height: u32, shift: usize) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let mut buf = vec![0u8; w * h * 4];
	for y in 0..h {
		for x in 0..w {
			let (sx, i) = (x + shift, (y * w + x) * 4);
			buf[i] = ((sx * 7) ^ (y * 13)) as u8;
			buf[i + 1] = ((sx / 3) ^ (y * 5)) as u8;
			buf[i + 2] = ((sx * 3 + y * 11) % 251) as u8;
			buf[i + 3] = 255;
		}
	}
	buf
}

/// Encode `frames` of scrolling texture at 720p30 / 4 Mbit/s with a 30-frame
/// GOP and return the periodic IDR sizes, so a rate-control change can be
/// judged by the burst it puts on the wire.
fn idr_burst(frames: u64) -> Vec<usize> {
	let (w, h) = (1280u32, 720u32);
	let mut config = crate::encode::Config::new(w, h, crate::FrameRate::new(30, 1).unwrap());
	config.backend = crate::encode::Backend::Named(NAME.into());
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(4_000_000));
	config.join = std::time::Duration::from_secs(1);
	let mut encoder = crate::encode::Encoder::new(&config).expect("open NVENC");

	let mut idrs = Vec::new();
	for i in 0..frames {
		let rgba = textured_rgba(w, h, (i * 4) as usize);
		let surface = crate::Surface::rgba(&rgba, crate::Size::new(w, h)).unwrap();
		let frame = crate::Frame::new(moq_net::Timestamp::from_micros(i * 33_333).unwrap(), surface);
		for encoded in encoder.encode_all(&frame).unwrap() {
			// Skip the first GOP: rate control is still converging there.
			if i < 30 {
				continue;
			}
			if h264_nal_types(&encoded.payload).contains(&5) {
				idrs.push(encoded.payload.len());
			}
		}
	}
	idrs
}

/// The short VBV keeps a periodic IDR to a few frames of bitrate. The
/// preset's second-long VBV produced 300+ KB keyframes on this stream; the
/// 3-frame one holds them near 46 KB, about 2.75 frames of the configured
/// 4 Mbit/s / 30 fps, which is what a subscriber's jitter buffer has to
/// absorb. Only that absolute bound is checked: in constant quality mode a
/// P-frame of this pure motion shrinks well below the frame budget while
/// the IDR does not (about 7.5x the mean P-frame on an RTX 3070 Ti), so a
/// ratio to it would measure the target quality, not the burst.
#[test]
#[ignore = "requires NVIDIA NVENC; run just rs nvidia"]
fn nvenc_h264_idr_burst_is_bounded() {
	let idrs = idr_burst(120);
	assert_eq!(idrs.len(), 3, "expected one IDR per 30-frame GOP after the first");
	let frame_budget = 4_000_000 / 8 / 30;
	for idr in &idrs {
		assert!(*idr < 5 * frame_budget, "IDR {idr} bytes exceeds 5 frames of bitrate");
	}
}
