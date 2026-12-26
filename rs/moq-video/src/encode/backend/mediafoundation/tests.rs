use super::super::test_util::{Scene, spend};
use super::*;

#[test]
fn a_missing_adapter_never_selects_another_encoder() {
	let mut config = Config::new(640, 480, crate::FrameRate::new(30, 1).unwrap());
	let luid = 0xdead_beef_1234_5678;
	config.backend = crate::encode::Backend::Named(NAME.into());
	config.adapter_luid = Some(luid);
	let Err(error) = crate::encode::Encoder::new(&config) else {
		panic!("selected a hardware encoder on another adapter");
	};
	assert!(error.to_string().contains(&format!("{luid:#018x}")), "{error}");
}

/// How the first hardware MFT for `codec` settles `qp`, or `None` without
/// one. Panics if the MFT refuses `qp`, so a refusal fails the test rather
/// than skipping it.
fn advertised(codec: Codec, qp: Qp) -> Option<Rate> {
	let _com = ComGuard::new().ok()?;
	let (transform, _) = enumerate_encoder(OutputFormat::for_codec(codec).ok()?.subtype, None).ok()?;
	let codec_api = transform.cast::<ICodecAPI>().ok()?;
	Some(Rate::probe(&codec_api, qp).expect("the MFT refused the QP bounds"))
}

/// Dropping an activated MFT shuts it down, which its event queue reports to
/// anyone still holding it. Skips without a hardware MFT.
#[test]
fn dropping_an_activated_mft_shuts_it_down() {
	use windows::Win32::Media::MediaFoundation::MF_E_SHUTDOWN;

	let _com = ComGuard::new().unwrap();
	for codec in [Codec::H264, Codec::H265] {
		let format = OutputFormat::for_codec(codec).unwrap();
		let Ok((transform, name)) = enumerate_encoder(format.subtype, None) else {
			eprintln!("skipping: no hardware {codec:?} MFT");
			continue;
		};
		let attributes = unsafe { transform.GetAttributes() }.unwrap();
		unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.unwrap();
		let events = transform.cast::<IMFMediaEventGenerator>().unwrap();
		let poll = || unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) }.unwrap_err().code();
		assert_eq!(poll(), MF_E_NO_EVENTS_AVAILABLE, "{name}");
		drop(transform);
		assert_eq!(poll(), MF_E_SHUTDOWN, "{name}");
	}
}

/// A still, detailed picture's periodic keyframe is held to a few frames of
/// the cap, which an NVIDIA RTX 500's MFT meets with a quantizer so coarse
/// the picture blurs (11 KB at 13 dB PSNR, against 37 dB for the frames
/// before it). A ceiling keeps it sharp by spending past the cap instead:
/// QP 34 took it to 89 KB there, and an RTX 5060 Ti's from 34 KB to 95 KB.
/// Skips without a hardware MFT, or one without a ceiling.
#[test]
fn a_qp_ceiling_keeps_a_still_keyframe_sharp() {
	use super::super::test_util::still_keyframe;

	let at = |qp| Config {
		backend: crate::encode::Backend::Named(NAME.into()),
		qp,
		..Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())
	};
	let Some((held, _)) = still_keyframe(&at(Qp::default())) else {
		eprintln!("skipping: no hardware H.264 MFT");
		return;
	};
	let ceiling = Qp::default().with_max(34);
	let rate = advertised(Codec::H264, ceiling).expect("an MFT encoded, so one enumerates");
	if rate.ceiling != Ceiling::Set(34) {
		eprintln!("skipping: the MFT has no quantizer ceiling ({rate})");
		return;
	}
	let (sharp, _) = still_keyframe(&at(ceiling)).unwrap();
	eprintln!("second keyframe: {held} bytes without a ceiling, {sharp} with QP 34");
	assert!(
		sharp > 2 * held,
		"the ceiling did not sharpen the keyframe: {held} -> {sharp}"
	);
}

/// The floor still holds a calm scene under a generous cap when a ceiling
/// is set too. Skips without a hardware MFT, or one without a floor; on one
/// without a ceiling it checks the floor alone.
#[test]
fn the_qp_floor_holds_under_a_ceiling() {
	for codec in [Codec::H264, Codec::H265] {
		let Some(rate) = advertised(codec, Qp::default()) else {
			eprintln!("skipping: no hardware {codec:?} MFT");
			continue;
		};
		if rate.floor.is_none() {
			eprintln!("skipping: the {codec:?} MFT has no quantizer floor ({rate})");
			continue;
		}
		let at = |qp| Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(8_000_000)),
			codec,
			join: std::time::Duration::from_secs(10),
			qp,
			..Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap())
		};
		let floored = spend(&at(Qp::default().with_min(36).with_max(40)), Scene::Calm, None).unwrap();
		let unfloored = spend(&at(Qp::default().with_min(10).with_max(40)), Scene::Calm, None).unwrap();
		assert!(
			unfloored.mean > floored.mean * 3 / 2,
			"{codec:?}: a floor of 36 {floored:?} against 10 {unfloored:?}"
		);
	}
}

/// `Auto` encodes 64x48, falling back past an MFT that refuses it (NVIDIA's
/// does), which takes the MFT refusing it at open.
#[cfg(feature = "openh264")]
#[test]
fn auto_encodes_a_refused_size() {
	let size = crate::Size::new(64, 48);
	let config = Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap());
	let mut encoder = crate::encode::Encoder::new(&config).unwrap();
	let surface = crate::Surface::rgba(&vec![0x80; size.pixels() as usize * 4], size).unwrap();
	let frame = Frame::new(Timestamp::from_micros(0).unwrap(), surface);
	let mut encoded = encoder.encode_all(&frame).unwrap();
	encoded.extend(encoder.flush_all().unwrap());
	assert!(!encoded.is_empty());
	let named = Config {
		backend: crate::encode::Backend::Named(NAME.into()),
		..config
	};
	if crate::encode::Encoder::new(&named).is_err() {
		assert_ne!(encoder.name(), NAME, "Auto chose an MFT that refused the size");
	}
}

/// A cut before the first frame reaches the MFT, which `open` already
/// configured, and the first frame still encodes. Skips without a hardware
/// MFT.
#[test]
fn cut_before_the_first_frame() {
	let mut config = Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap());
	config.backend = crate::encode::Backend::Named(NAME.into());
	let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
		eprintln!("skipping: no hardware H.264 MFT");
		return;
	};
	let halved = encoder.bitrate().scaled(0.5);
	encoder.set_bitrate(halved).unwrap();
	assert_eq!(encoder.bitrate(), halved);
	let size = crate::Size::new(640, 360);
	let surface = crate::Surface::rgba(&vec![0x80; size.pixels() as usize * 4], size).unwrap();
	let mut encoded = encoder
		.encode_all(&Frame::new(Timestamp::from_micros(0).unwrap(), surface))
		.unwrap();
	encoded.extend(encoder.flush_all().unwrap());
	assert!(!encoded.is_empty());
}

/// Reports how many encode calls hand out their own frame's access unit,
/// which is every one on an MFT that does not hold frames, and checks that
/// no call after the first waits for its output anywhere near a frame
/// interval, 500 ms at 2 fps. The first call configures the MFT, so it is
/// left out. Skips without a hardware MFT.
#[test]
fn output_leaves_with_its_frame() {
	for fps in [2, 20, 60] {
		let mut config = Config::new(640, 360, crate::FrameRate::new(fps, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
			eprintln!("skipping: no hardware H.264 MFT");
			return;
		};
		let size = crate::Size::new(640, 360);
		let (mut own, mut slowest) = (0, std::time::Duration::ZERO);
		const FRAMES: u32 = 30;
		for index in 0..FRAMES {
			let shade = (index * 8) as u8;
			let surface = crate::Surface::rgba(&vec![shade; 640 * 360 * 4], size).unwrap();
			let timestamp = Timestamp::from_micros(u64::from(index) * 1_000_000 / u64::from(fps)).unwrap();
			let start = kio::clock::Instant::now();
			encoder.encode(&Frame::new(timestamp, surface)).unwrap();
			if index > 0 {
				slowest = slowest.max(start.elapsed());
			}
			while let Some(unit) = encoder.receive().unwrap() {
				own += u32::from(unit.timestamp == timestamp);
			}
		}
		eprintln!("{fps} fps: {own} of {FRAMES} frames out in their own call, slowest call {slowest:?}");
		assert!(
			slowest < std::time::Duration::from_millis(100),
			"{fps} fps: an encode call blocked for {slowest:?}"
		);
	}
}

/// A calm scene spends well under a generous cap, held there by the
/// quantizer floor; a busy one, and a still one turning busy, are held to
/// the cap plus the buffer, and to a lower cap once `set_bitrate` moves it.
/// An MFT keeping its own buffer is allowed a second of it. One opening
/// keyframe, so the seconds measured are rate control's alone. Skips without
/// a hardware MFT, which GitHub's Windows runners lack.
#[test]
fn quality_under_a_cap() {
	for codec in [Codec::H264, Codec::H265] {
		let Some(rate) = advertised(codec, Qp::default()) else {
			eprintln!("skipping: no hardware {codec:?} MFT");
			continue;
		};
		eprintln!("{codec:?}: {rate}");
		let mut config = Config::new(640, 360, crate::FrameRate::new(30, 1).unwrap());
		config.backend = crate::encode::Backend::Named(NAME.into());
		config.codec = codec;
		config.join = std::time::Duration::from_secs(10);
		let at = |bps: u64| Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
			..config.clone()
		};
		let ceiling = |cap: u64| match rate.buffer {
			true => cap + cap * u64::from(BUFFER_FRAMES) / 30,
			false => 2 * cap,
		};

		let calm = spend(&at(8_000_000), Scene::Calm, None).unwrap();
		eprintln!("{codec:?} calm under 8 Mbit/s: {calm:?}");
		if rate.floor.is_some() {
			assert!(
				calm.mean < 8_000_000 / 3,
				"{codec:?}: a calm scene filled the cap: {calm:?}"
			);
		}

		let busy = spend(&at(2_000_000), Scene::Busy, None).unwrap();
		eprintln!("{codec:?} busy under 2 Mbit/s: {busy:?}");
		assert!(
			busy.mean > 1_000_000,
			"{codec:?}: a busy scene fell short of the cap: {busy:?}"
		);
		assert!(
			busy.peak <= ceiling(2_000_000),
			"{codec:?}: a busy scene broke the cap: {busy:?}"
		);

		let waking = spend(&at(2_000_000), Scene::Waking, None).unwrap();
		eprintln!("{codec:?} still turning busy under 2 Mbit/s: {waking:?}");
		assert!(
			waking.peak <= ceiling(2_000_000),
			"{codec:?}: a still scene turning busy broke the cap: {waking:?}"
		);

		let moved = spend(&at(2_000_000), Scene::Busy, Some(1_000_000)).unwrap();
		eprintln!("{codec:?} busy, cap moved to 1 Mbit/s: {moved:?}");
		assert!(
			moved.peak <= ceiling(1_000_000),
			"{codec:?}: the cap did not follow set_bitrate: {moved:?}"
		);
	}
}

/// The LUID of the first Intel adapter, whose H.264 MFT leaves its SPS untagged.
fn intel_adapter() -> Option<u64> {
	use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

	// SAFETY: plain factory creation, enumeration, and description reads.
	let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.unwrap();
	(0..)
		.map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok())
		.map(|adapter| unsafe { adapter.GetDesc1() }.unwrap())
		.find(|desc| desc.VendorId == 0x8086)
		.map(|desc| pack_2x32(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart))
}

/// Every keyframe's SPS declares the color it was configured with, including
/// spaces a player would not guess from the picture size, and the pixels decode
/// back to the source through it. Covers the MFT enumerated first and Intel's.
/// Skips one the host lacks.
#[test]
fn h264_declares_the_configured_color() {
	use super::super::test_util::declared_color;
	use crate::color::CodePoints;

	let red = [255u8, 0, 0, 255];
	let mut adapters = vec![None];
	adapters.extend(intel_adapter().map(Some));
	for adapter_luid in adapters {
		for (width, height, color) in [
			(640, 480, Color::BT601),
			(640, 480, Color::BT709),
			(640, 480, Color::BT709.with_range(Range::Full)),
			(
				640,
				480,
				Color {
					primaries: Primaries::Bt470bg,
					..Color::BT601
				},
			),
			(1280, 720, Color::BT601),
			(1280, 720, Color::BT709),
		] {
			let size = crate::Size::new(width, height);
			let config = Config {
				backend: crate::encode::Backend::Named(NAME.into()),
				color: Some(color),
				adapter_luid,
				..Config::new(width, height, crate::FrameRate::new(30, 1).unwrap())
			};
			let Ok(mut encoder) = crate::encode::Encoder::new(&config) else {
				eprintln!("skipping: no hardware H.264 MFT on adapter {adapter_luid:x?}");
				break;
			};
			let what = format!("{} {size} {color:?}", encoder.applied().controls);
			let pixels = red.repeat(size.pixels() as usize);
			let mut encoded = Vec::new();
			for index in 0..4 {
				if index == 2 {
					encoder.cut().unwrap();
				}
				let i420 = crate::frame::I420::from_rgba(&pixels, width * 4, size, color).unwrap();
				let timestamp = Timestamp::from_millis(index * 33).unwrap();
				encoded.extend(encoder.encode_all(&Frame::new(timestamp, Surface::I420(i420))).unwrap());
			}
			encoded.extend(encoder.flush_all().unwrap());

			let keyframes: Vec<_> = encoded.iter().filter(|unit| unit.keyframe).collect();
			assert_eq!(keyframes.len(), 2, "{what}");
			for unit in keyframes {
				let described = declared_color(&unit.payload).unwrap_or_else(|| panic!("{what}: untagged SPS"));
				let codes = CodePoints {
					primaries: described.primaries,
					transfer: described.transfer,
					matrix: described.matrix,
				};
				let range = match described.full_range {
					true => Range::Full,
					false => Range::Limited,
				};
				assert_eq!(Color::from_code_points(Some(codes), range, size), Some(color), "{what}");
			}

			let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				in_band: true,
				profile: 0x64,
				constraints: 0,
				level: 0x1f,
			});
			let mut decode = crate::decode::Config::new();
			decode.backend = crate::decode::Backend::Software;
			let mut decoder = crate::decode::Decoder::new(&catalog, &decode).unwrap();
			let mut decoded = Vec::new();
			for unit in &encoded {
				decoded.extend(
					decoder
						.decode_all(&unit.payload, unit.timestamp, unit.keyframe)
						.unwrap(),
				);
			}
			decoded.extend(decoder.flush_all().unwrap());
			assert_eq!(decoded.len(), 4, "{what}");
			for picture in &decoded {
				assert_eq!(picture.surface.color(), Some(color), "{what}");
				let rgba = picture.surface.to_rgba(&crate::convert::Config::default()).unwrap();
				let center = rgba.stride() * height as usize / 2 + width as usize / 2 * 4;
				for (actual, expected) in rgba.data()[center..].iter().zip(red) {
					assert!(actual.abs_diff(expected) <= 8, "{what}: {actual}, expected {expected}");
				}
			}
			eprintln!("{what}: declared");
		}
	}
}
