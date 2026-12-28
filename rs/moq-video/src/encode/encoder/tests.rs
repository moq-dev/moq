#![cfg_attr(
	not(feature = "openh264"),
	expect(dead_code, reason = "only the `openh264` feature uses it")
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

use crate::{I420, Surface};

#[test]
fn codec_names_round_trip() {
	for codec in [Codec::H264, Codec::H265, Codec::Av1] {
		assert_eq!(codec.to_string().parse::<Codec>().unwrap(), codec);
	}
	assert!(matches!("vp9".parse::<Codec>(), Err(Error::UnsupportedConfig(_))));
}

/// The rate an encoder writes for its decoder's buffer is not the target it was asked for.
#[test]
fn a_probe_declares_the_configured_bitrate() {
	let _probe = crate::encode::backend::probe::exclusive();
	let mut config = Config::new(64, 64, crate::FrameRate::new(25, 1).unwrap());
	config.codec = Codec::H264;
	config.backend = Backend::Named(crate::encode::backend::probe::NAME.into());
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(5_000_000));
	let sink = pollster::block_on(super::super::Sink::open(&config)).unwrap();
	// x264's `nal-hrd=cbr:bitrate=9000`.
	let annexb = [
		0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1e, 0xac, 0xe4, 0x10, 0x9b, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
		0x00, 0x03, 0x03, 0x2e, 0x04, 0x00, 0x00, 0x89, 0x54, 0x40, 0x00, 0x11, 0x2a, 0x8e, 0x4c, 0x30, 0x07, 0x8b,
		0x16, 0x89, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0,
	];
	let declared = moq_mux::codec::h264::config(&annexb).unwrap().bitrate;
	assert!(declared.is_some_and(|declared| declared > 5_000_000));
	assert_eq!(
		config.probed_rendition(&sink, &annexb).unwrap().bitrate,
		Some(5_000_000)
	);
}

/// A mid-gray RGBA buffer: encodable without a camera.
fn gray_rgba(width: u32, height: u32) -> Vec<u8> {
	vec![0x80u8; width as usize * height as usize * 4]
}

/// The `index`th frame of a mid-gray 30fps stream, so a round-tripped
/// timestamp identifies the frame it came from.
fn gray_frame(width: u32, height: u32, index: u64) -> Frame {
	let surface = Surface::rgba(&gray_rgba(width, height), Size::new(width, height)).unwrap();
	Frame::new(at(index), surface)
}

/// The presentation time of frame `index` at 30fps.
fn at(index: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_micros(index * 33_333).unwrap()
}

/// The payloads of some encoded frames, for the Annex-B assertions.
fn payloads(frames: &[Encoded]) -> Vec<bytes::Bytes> {
	frames.iter().map(|f| f.payload.clone()).collect()
}

fn thirty() -> crate::FrameRate {
	crate::FrameRate::new(30, 1).unwrap()
}

/// 320x240 at 30 fps, the size and rate of the gray frames.
fn config() -> Config {
	Config::new(320, 240, thirty())
}

/// A flat picture at `micros`, every sample `level`.
fn flat(size: Size, level: u8, micros: u64) -> Frame {
	let i420 = I420::new(size, vec![level; I420::len(size).unwrap()]).unwrap();
	Frame::new(moq_net::Timestamp::from_micros(micros).unwrap(), Surface::I420(i420))
}

/// A scripted codec that logs every picture it is handed: its size, luma, and cut. A packet's
/// payload is the timestamp of the picture it codes, so it is told apart from what it is stamped with.
#[derive(Default)]
struct Fake {
	log: Arc<Mutex<Vec<(Size, u8, bool)>>>,
	/// Pictures held back before the first packet, like the Media Foundation MFT.
	depth: usize,
	/// Keys on its own every so many pictures, restarting the count at a cut as a real GOP does.
	interval: Option<u32>,
	count: u32,
	cannot_cut: bool,
	scales: bool,
	rehearsal: Option<u32>,
	/// The pictures refused, by how many came before.
	refuses: Vec<usize>,
	held: VecDeque<Encoded>,
	ready: VecDeque<Encoded>,
}

impl backend::Backend for Fake {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		let mut log = self.log.lock().unwrap();
		log.push((frame.size(), frame.surface.to_i420()?.y()[0], cut));
		if self.refuses.contains(&(log.len() - 1)) {
			return Err(Error::codec(anyhow::anyhow!("refused")));
		}
		let keyframe = cut
			|| self
				.interval
				.is_some_and(|interval| self.count.is_multiple_of(interval));
		self.count = if keyframe { 1 } else { self.count + 1 };
		let payload = frame.timestamp.as_micros().unwrap().to_string();
		self.held
			.push_back(Encoded::new(frame.timestamp, payload.into(), keyframe));
		let ready = self.held.len().saturating_sub(self.depth);
		self.ready.extend(self.held.drain(..ready));
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.ready.extend(self.held.drain(..));
		Ok(())
	}

	fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
		Ok(())
	}

	fn can_cut(&self) -> bool {
		!self.cannot_cut
	}

	fn rehearsal(&self) -> Option<u32> {
		self.rehearsal
	}

	fn scales(&self, _surface: &Surface) -> bool {
		self.scales
	}

	fn name(&self) -> &'static str {
		"fake"
	}
}

impl Fake {
	/// An encoder over this codec, so a test picks its behavior rather than take whatever this
	/// machine's hardware does.
	fn open(self, config: &Config) -> Encoder {
		Encoder {
			rehearsal: backend::Backend::rehearsal(&self),
			backend: Box::new(self),
			codec: config.codec,
			size: config.size(),
			bitrate: config.resolved_bitrate(),
			color: config.resolved_color(),
			pending_cut: false,
			join: Join::new(config),
			resize: config.resolved_resize(),
			#[cfg(target_os = "linux")]
			input: None,
			_thread_bound: PhantomData,
		}
	}

	/// The frames of a source stamped `times` that reach this codec with a cut, at a 1 s join.
	fn cuts(self, times: &[u64]) -> Vec<usize> {
		let log = self.log.clone();
		let mut encoder = self.open(&Config {
			join: Duration::from_secs(1),
			..config()
		});
		for &micros in times {
			encoder.encode_all(&flat(config().size(), 128, micros)).unwrap();
		}
		let log = log.lock().unwrap();
		(0..log.len()).filter(|&index| log[index].2).collect()
	}
}

/// Only confirmed controls promise a stream that neither reorders nor delays.
#[test]
fn reorder_and_delay_are_declared_only_for_confirmed_controls() {
	for preset in [Preset::LowLatency, Preset::Balanced, Preset::Quality] {
		let applied = Applied {
			preset: Some(preset),
			..Applied::default()
		};
		assert_eq!([applied.reorder(None), applied.reorder(Some(3))], [Some(0); 2]);
		assert_eq!(applied.delay(), Some(Duration::ZERO));
	}
	let unconfirmed = Applied::default();
	assert_eq!(
		[unconfirmed.reorder(None), unconfirmed.reorder(Some(3))],
		[None, Some(3)]
	);
	assert_eq!(unconfirmed.delay(), None);
}

/// Configs no backend can honor are refused at open, before any backend reads them: a join of zero
/// opens no group (openh264 would key every frame, V4L2 reject the control, VideoToolbox read it as
/// unlimited), and a quantizer past 51 or a floor above the ceiling is no range. A backend name that
/// isn't one is named, rather than described as a machine with no encoder.
#[test]
fn unusable_configs_are_refused_at_open() {
	let refused = |config: Config| Encoder::new(&config).err().expect("the config cannot open");
	let empty = refused(Config {
		join: Duration::ZERO,
		..config()
	});
	assert!(matches!(empty, Error::ZeroJoin), "{empty:?}");

	let qp = |qp| {
		refused(Config {
			backend: Backend::Named("definitely_not_a_codec".into()),
			qp,
			..config()
		})
	};
	for bounds in [
		Qp::default().with_min(52),
		Qp::default().with_max(52),
		Qp::default().with_min(35).with_max(34),
	] {
		let err = qp(bounds);
		assert!(matches!(err, Error::UnsupportedConfig(_)), "{bounds:?}: {err:?}");
	}
	for bounds in [
		Qp::default(),
		Qp::default().with_min(0).with_max(51),
		Qp::default().with_min(34).with_max(34),
	] {
		// Past the check, to the backend lookup that fails on the name.
		let err = qp(bounds);
		assert!(
			matches!(&err, Error::UnknownEncoder { name, .. } if name == "definitely_not_a_codec"),
			"{bounds:?}: {err:?}"
		);
	}
}

/// The vendored encoder over one stream: RGBA, I420, and a size it has to scale, retuned before the
/// first frame (openh264 rejects options until then, so the rate waits for it) and mid-stream (a raw
/// FFI call that a bad layout would break), and cut on a warm encoder, where only a real request
/// makes an IDR.
#[test]
#[cfg(feature = "openh264")]
fn openh264_encodes_a_live_stream() {
	let config = Config {
		backend: Backend::Software,
		resize: Some(crate::resize::Config::default()),
		// Far longer than the run, so any later IDR was asked for.
		join: Duration::from_secs(60),
		..config()
	};
	let mut encoder = Encoder::new(&config).expect("openh264 is vendored, always available");
	assert_eq!(encoder.name(), "openh264");
	assert_eq!(encoder.bitrate(), config.resolved_bitrate());

	for index in 0..8 {
		if index % 4 == 0 {
			let halved = encoder.bitrate().scaled(0.5);
			encoder.set_bitrate(halved).unwrap();
			assert_eq!(encoder.bitrate(), halved);
		}
		if index == 3 {
			encoder.cut().unwrap();
		}
		let frame = match index % 3 {
			0 => gray_frame(320, 240, index),
			1 => flat(config.size(), 128, index * 33_333),
			_ => gray_frame(640, 480, index),
		};
		let units = encoder.encode_all(&frame).unwrap();
		let [unit] = &units[..] else {
			panic!("frame {index} readied {} units", units.len());
		};
		assert_eq!(unit.timestamp, at(index));
		assert!(unit.payload.starts_with(&[0, 0, 0, 1]) || unit.payload.starts_with(&[0, 0, 1]));
		// A self-contained IDR: SPS (7) and PPS (8) inline ahead of the slice (5), which is what
		// avc3 promises a joining subscriber. Keying every frame would destroy the bitrate.
		let types = nal_types(&unit.payload);
		for nal in [5, 7, 8] {
			assert_eq!(
				types.contains(&nal),
				[0, 3].contains(&index),
				"frame {index}: {types:?}"
			);
		}
	}
	assert!(encoder.flush_all().unwrap().is_empty());
}

/// openh264 keys where the join asks and restarts its own count there, so a 20 fps source on a
/// 30 fps config keys every 20 frames, with no stray IDR on the 30-frame count in between.
#[test]
#[cfg(feature = "openh264")]
fn openh264_keys_a_slow_source_by_time() {
	let mut encoder = Encoder::new(&Config {
		backend: Backend::Software,
		join: Duration::from_secs(1),
		..config()
	})
	.unwrap();
	let mut keys = Vec::new();
	for index in 0..70 {
		let units = encoder.encode_all(&flat(config().size(), 128, index * 50_000)).unwrap();
		if units.iter().any(|unit| unit.keyframe) {
			keys.push(index);
		}
	}
	assert_eq!(keys, [0, 20, 40, 60]);
}

/// The first frame goes in, then the flat pictures, then the first frame again as a keyframe, and
/// only that last one comes out. Later frames go in once. An opening that failed is rehearsed
/// again, since nothing came of it.
#[test]
fn the_first_frame_is_rehearsed() {
	let size = config().size();
	let picture = |index: u64| flat(size, index as u8 + 10, index);
	let opening = |luma| {
		[
			(size, luma, true),
			(size, 128, false),
			(size, 128, false),
			(size, luma, true),
		]
	};
	for (refuses, expected) in [
		(vec![], [&opening(10)[..], &[(size, 11, false)]].concat()),
		(vec![3], [opening(10), opening(11)].concat()),
	] {
		let fake = Fake {
			rehearsal: Some(2),
			refuses: refuses.clone(),
			..Fake::default()
		};
		let log = fake.log.clone();
		let mut encoder = fake.open(&config());
		assert_eq!(encoder.encode_all(&picture(0)).is_ok(), refuses.is_empty());
		let units = encoder.encode_all(&picture(1)).unwrap();
		assert_eq!(payloads(&units), ["1"]);
		assert_eq!(*log.lock().unwrap(), expected);
	}
}

/// A backend that scales the frame itself is handed it at its own size, but the frame is held to
/// the space it would have after `Frame::resize`: an unlabelled 720p frame is BT.709, which a 480p
/// encoder would label BT.601.
#[test]
fn a_frame_the_backend_scales_keeps_its_implied_color() {
	use crate::Color;

	let fake = Fake {
		scales: true,
		..Fake::default()
	};
	let log = fake.log.clone();
	let mut encoder = fake.open(&Config {
		resize: Some(crate::resize::Config::default()),
		..Config::new(640, 480, thirty())
	});
	let err = encoder
		.encode(&flat(Size::new(1280, 720), 128, 0))
		.expect_err("an implied BT.709 frame is refused");
	assert!(
		matches!(
			err,
			Error::ColorMismatch {
				frame: Color::BT709,
				encoder: Color::BT601
			}
		),
		"{err}"
	);

	// Within the same space, the backend gets the frame unscaled.
	let sizes = [Size::new(704, 576), Size::new(640, 480)];
	for size in sizes {
		encoder.encode(&flat(size, 128, 0)).unwrap();
	}
	assert_eq!(*log.lock().unwrap(), sizes.map(|size| (size, 128, false)));
}

/// Group boundaries are automatic, so an untouched encoder forces none. Each cut is held until a
/// frame arrives (callers decide a boundary before they have the frame that opens it), collapses if
/// made twice, and clears afterwards rather than cutting every frame from then on. It outlives a
/// frame that produced no picture, refused by the codec or for its shape (a transposed frame holds
/// as many bytes, so only the shape tells): dropping it would leave a subscriber waiting out a whole
/// GOP for a starting point the caller already asked for.
#[test]
fn a_cut_lands_on_the_next_encoded_frame() {
	let fake = Fake {
		refuses: vec![3],
		..Fake::default()
	};
	let log = fake.log.clone();
	let mut encoder = fake.open(&config());
	for (index, cuts) in [0, 2, 0, 1, 0, 0, 1].into_iter().enumerate() {
		for _ in 0..cuts {
			encoder.cut().unwrap();
		}
		for (width, height) in [(640, 480), (240, 320)] {
			let err = encoder.encode(&gray_frame(width, height, 0)).unwrap_err();
			assert!(matches!(err, Error::Codec(_)), "{err:?}");
		}
		assert_eq!(encoder.encode(&gray_frame(320, 240, index as u64)).is_err(), index == 3);
	}
	let cuts: Vec<bool> = log.lock().unwrap().iter().map(|(_, _, cut)| *cut).collect();
	assert_eq!(cuts, [false, true, false, true, true, false, true]);
}

/// A backend that cannot force a boundary refuses the cut itself, up front and by name, rather than
/// queueing a request its codec would ignore, and encoding carries on at the backend's own
/// boundaries. The V4L2 backend used to disable the request quietly, which only the subscriber
/// could tell apart from a cut that worked.
#[test]
fn a_backend_that_cannot_cut_refuses_up_front() {
	let fake = Fake {
		cannot_cut: true,
		..Fake::default()
	};
	let log = fake.log.clone();
	let mut encoder = fake.open(&config());
	let err = encoder.cut().expect_err("the backend cannot cut");
	assert!(matches!(err, Error::CutUnsupported("fake")), "{err:?}");
	assert!(err.to_string().contains("fake"), "{err}");
	encoder.encode_all(&flat(config().size(), 128, 0)).unwrap();
	assert_eq!(*log.lock().unwrap(), [(config().size(), 128, false)]);
}

/// A source slower than the configured rate (a camera dropping frames in low light) still opens a
/// group every join, by its timestamps: no group holds a frame a join past its keyframe, so it
/// overshoots by less than one of its frames, and none closes more than half a configured frame
/// early. A backend that cannot cut is never asked to.
#[test]
fn a_slow_source_keys_by_time() {
	// 30 fps, then 20, then 12.5, then 24, the rates a camera drifts through as the light changes.
	let mut times = vec![0];
	for (interval, count) in [(33_333, 45), (50_000, 50), (80_000, 30), (41_667, 60)] {
		for _ in 0..count {
			times.push(times.last().unwrap() + interval);
		}
	}
	let cannot_cut = Fake {
		cannot_cut: true,
		..Fake::default()
	};
	assert!(cannot_cut.cuts(&times).is_empty());

	let mut keys = Fake::default().cuts(&times);
	keys.insert(0, 0);
	keys.push(times.len());
	for group in keys.windows(2) {
		let (key, last) = (times[group[0]], times[group[1] - 1]);
		assert!(last - key < 1_000_000, "the group at {key}us holds a frame at {last}us");
		if let Some(next) = times.get(group[1]) {
			assert!(
				next - key + 16_667 >= 1_000_000,
				"the group at {key}us closed at {next}us"
			);
		}
	}
}

/// Measuring by time adds no keyframe to a source the backend's count already keys in time: at the
/// configured rate both land on the same frames whatever the jitter (up to a quarter frame either
/// way, so neither end of a group pulls it past half a frame), and a faster source reaches the count
/// first. A timestamp behind the last keyframe starts a new timeline, keyed a join after the jump.
#[test]
fn a_join_by_time_agrees_with_the_backend_count() {
	let jitter = [0i64, 8_000, -8_000, 5_000, -5_000];
	let jittery: Vec<u64> = (0..120usize)
		.map(|index| (index as u64 * 33_333).saturating_add_signed(jitter[index % jitter.len()]))
		.collect();
	assert_eq!(Fake::default().cuts(&jittery), [30, 60, 90]);

	// Three seconds at 60 fps: the backend keys every half second.
	let counting = Fake {
		interval: Some(30),
		..Fake::default()
	};
	let fast: Vec<u64> = (0..180).map(|index| index * 16_667).collect();
	assert!(counting.cuts(&fast).is_empty());

	let before = (0..20).map(|index| 10_000_000 + index * 33_333);
	let jumps: Vec<u64> = before.chain((0..40).map(|index| index * 33_333)).collect();
	assert_eq!(Fake::default().cuts(&jumps), [50], "a join after the jump at frame 20");
}

/// A codec that pipelines hands back earlier frames' packets, each still at its own frame's
/// timestamp, and a flush empties it: a group contains its own frames, all of them and no others.
/// Without that the last ones surface in the next group ahead of its keyframe, where a subscriber
/// joining there cannot decode them. The encoder stays usable, as a live track flushes every group.
#[test]
fn a_flush_leaves_every_frame_in_its_group() {
	for depth in [0, 1, 3] {
		let mut encoder = Fake {
			depth,
			..Fake::default()
		}
		.open(&config());
		assert!(encoder.flush_all().unwrap().is_empty());
		for group in [0..5, 5..7, 7..8] {
			let mut units = Vec::new();
			for (position, index) in group.clone().enumerate() {
				let ready = encoder.encode_all(&gray_frame(320, 240, index)).unwrap();
				assert_eq!(
					ready.len(),
					usize::from(position >= depth),
					"depth {depth}, frame {index}"
				);
				units.extend(ready);
			}
			units.extend(encoder.flush_all().unwrap());
			let published: Vec<_> = units
				.iter()
				.map(|unit| (unit.timestamp, unit.payload.clone()))
				.collect();
			let expected: Vec<_> = group
				.map(|index| (at(index), bytes::Bytes::from((index * 33_333).to_string())))
				.collect();
			assert_eq!(published, expected, "depth {depth}");
		}
	}
}

/// Exercises the hand-rolled VideoToolbox backend end to end on macOS:
/// synthetic frames through the real `VTCompressionSession`, asserting the
/// AVCC -> Annex-B conversion produces a self-contained IDR (SPS+PPS+slice).
#[cfg(apple)]
#[test]
fn videotoolbox_emits_annexb_keyframe() {
	let config = Config {
		backend: Backend::Named("videotoolbox".into()),
		..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = Encoder::new(&config).expect("videotoolbox is available on macOS");
	assert_eq!(encoder.name(), "videotoolbox");

	let mut frames = Vec::new();
	for i in 0..10 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		frames.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
	}
	frames.extend(encoder.flush_all().unwrap());

	assert!(!frames.is_empty(), "encoder produced no packets");
	// VideoToolbox completes each frame before returning, so the timestamps come
	// back one per input frame, in order.
	let micros: Vec<u128> = frames.iter().map(|f| f.timestamp.as_micros().unwrap()).collect();
	assert!(
		micros.windows(2).all(|w| w[0] < w[1]),
		"encoded timestamps not strictly increasing: {micros:?}"
	);

	let packets = payloads(&frames);
	let first = &packets[0];
	assert!(
		first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]),
		"first packet is not Annex-B"
	);

	// The first access unit must be a self-contained IDR: SPS (7), PPS (8),
	// IDR slice (5), all spliced in-band by the AVCC -> Annex-B conversion.
	let types = nal_types(first);
	assert!(types.contains(&7), "no SPS in first packet: {types:?}");
	assert!(types.contains(&8), "no PPS in first packet: {types:?}");
	assert!(types.contains(&5), "first packet is not an IDR: {types:?}");
}

/// HEVC via VideoToolbox: synthetic frames through the real
/// `VTCompressionSession` with `kCMVideoCodecType_HEVC`, asserting the
/// HVCC -> Annex-B conversion produces a self-contained IRAP (VPS+SPS+PPS+IDR).
#[cfg(apple)]
#[test]
fn videotoolbox_emits_annexb_keyframe_h265() {
	let config = Config {
		codec: Codec::H265,
		backend: Backend::Named("videotoolbox".into()),
		..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = Encoder::new(&config).expect("videotoolbox HEVC is available on macOS");
	assert_eq!(encoder.name(), "videotoolbox");
	assert_eq!(encoder.codec(), Codec::H265);

	let mut frames = Vec::new();
	for i in 0..10 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		frames.extend(encoder.encode_all(&gray_frame(320, 240, i)).unwrap());
	}
	frames.extend(encoder.flush_all().unwrap());

	assert!(!frames.is_empty(), "encoder produced no packets");
	let packets = payloads(&frames);
	let first = &packets[0];
	assert!(
		first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]),
		"first packet is not Annex-B"
	);

	// The first access unit must be a self-contained IRAP: VPS (32), SPS (33),
	// PPS (34), and an IDR slice (16..=23), spliced in-band by the conversion.
	let types = hevc_nal_types(first);
	assert!(types.contains(&32), "no VPS in first packet: {types:?}");
	assert!(types.contains(&33), "no SPS in first packet: {types:?}");
	assert!(types.contains(&34), "no PPS in first packet: {types:?}");
	assert!(
		types.iter().any(|t| (16..=23).contains(t)),
		"first packet is not an IRAP: {types:?}"
	);
}

/// HEVC NAL unit types in an Annex-B buffer (type = `(byte >> 1) & 0x3f`).
#[cfg(apple)]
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

/// Feed a GPU surface (NV12 `CVPixelBuffer`) straight into VideoToolbox:
/// the zero-copy capture -> encode path, no I420 round-trip.
#[cfg(apple)]
#[test]
fn videotoolbox_encodes_surface_zero_copy() {
	let config = Config {
		backend: Backend::Named("videotoolbox".into()),
		..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = Encoder::new(&config).unwrap();

	let mut frames = Vec::new();
	for i in 0..10 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		let frame = Frame::new(at(i), Surface::PixelBuffer(nv12_surface(320, 240)));
		frames.extend(encoder.encode_all(&frame).unwrap());
	}
	frames.extend(encoder.flush_all().unwrap());

	assert!(!frames.is_empty());
	let packets = payloads(&frames);
	let types = nal_types(&packets[0]);
	assert!(
		types.contains(&7) && types.contains(&8) && types.contains(&5),
		"no IDR: {types:?}"
	);
}

/// A software encoder must download a GPU surface to I420 first. Exercises
/// the NV12 -> I420 fallback path.
#[cfg(all(apple, feature = "openh264"))]
#[test]
fn openh264_downloads_surface() {
	let config = Config {
		backend: Backend::Software,
		..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = Encoder::new(&config).unwrap();

	encoder.cut().unwrap();
	let frame = Frame::new(at(0), Surface::PixelBuffer(nv12_surface(320, 240)));
	let mut frames = encoder.encode_all(&frame).unwrap();
	frames.extend(encoder.flush_all().unwrap());

	assert!(!frames.is_empty());
	let packets = payloads(&frames);
	assert!(packets[0].starts_with(&[0, 0, 0, 1]) || packets[0].starts_with(&[0, 0, 1]));
}

/// A mid-gray NV12 `CVPixelBuffer`, the format AVFoundation/ScreenCaptureKit
/// hand us. Y and interleaved UV planes filled with 128.
#[cfg(apple)]
fn nv12_surface(width: u32, height: u32) -> crate::frame::apple::PixelBuffer {
	use std::ptr::{self, NonNull};

	use objc2_core_foundation::CFRetained;
	use objc2_core_video::{
		CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
		CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
		kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
	};

	let mut raw: *mut CVPixelBuffer = ptr::null_mut();
	let status = unsafe {
		CVPixelBufferCreate(
			None,
			width as usize,
			height as usize,
			kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
			None,
			NonNull::new(&mut raw).unwrap(),
		)
	};
	assert_eq!(status, 0, "CVPixelBufferCreate failed");
	let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };

	let flags = CVPixelBufferLockFlags(0);
	assert_eq!(unsafe { CVPixelBufferLockBaseAddress(&buffer, flags) }, 0);
	for (plane, rows) in [(0usize, height as usize), (1usize, height as usize / 2)] {
		let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane) as *mut u8;
		let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
		unsafe { ptr::write_bytes(base, 128, stride * rows) };
	}
	unsafe { CVPixelBufferUnlockBaseAddress(&buffer, flags) };

	crate::frame::apple::PixelBuffer::new(buffer, width, height)
}

/// NAL unit types in an Annex-B buffer, found via 3-byte start codes (a
/// 4-byte `00 00 00 01` code contains `00 00 01` too, so this catches both).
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

/// CPU path: synthetic RGBA through the Media Foundation hardware encoder
/// (I420 -> system-memory NV12 upload). Ignored: needs a hardware encoder MFT,
/// which GPU-less CI runners lack. Run with `--ignored`.
#[cfg(target_os = "windows")]
#[test]
#[ignore = "needs a Media Foundation hardware encoder; see quest/parked/video-hardware.md"]
fn mediafoundation_cpu_rgba() {
	let config = Config {
		backend: Backend::Named("mediafoundation".into()),
		..Config::new(640, 480, crate::FrameRate::new(30, 1).unwrap())
	};
	let mut encoder = Encoder::new(&config).expect("hardware H.264 encoder available");
	assert_eq!(encoder.name(), "mediafoundation");

	let mut frames = Vec::new();
	for i in 0..30 {
		if i == 0 {
			encoder.cut().unwrap();
		}
		frames.extend(encoder.encode_all(&gray_frame(640, 480, i)).unwrap());
	}
	frames.extend(encoder.flush_all().unwrap());

	assert!(!frames.is_empty(), "encoder produced no packets");
	// The MFT buffers, so packets come back stamped with the frame they were
	// encoded from rather than whichever frame was going in at the time.
	let micros: Vec<u128> = frames.iter().map(|f| f.timestamp.as_micros().unwrap()).collect();
	assert!(
		micros.windows(2).all(|w| w[0] < w[1]),
		"encoded timestamps not strictly increasing: {micros:?}"
	);
	assert!(
		micros.iter().all(|&t| t % 33_333 == 0 && t < 30 * 33_333),
		"encoded timestamp outside the fed set: {micros:?}"
	);

	let packets = payloads(&frames);
	let types = nal_types(&packets[0]);
	assert!(types.contains(&7), "no SPS in first packet: {types:?}");
	assert!(types.contains(&8), "no PPS in first packet: {types:?}");
	assert!(types.contains(&5), "first packet is not an IDR: {types:?}");
}

/// Full zero-copy path: real camera -> D3D11 NV12 texture -> hardware encoder
/// via the DXGI device manager, no CPU round-trip. Ignored: needs a camera and
/// a GPU. Run with `--ignored`.
#[cfg(windows_camera)]
#[tokio::test]
#[ignore = "needs a Windows camera and GPU; see quest/parked/video-hardware.md"]
async fn mediafoundation_camera_texture() {
	let mut camera = crate::capture::open(&crate::capture::Config::default())
		.await
		.expect("open default camera");
	let (w, h) = (camera.width(), camera.height());

	let config = Config {
		backend: Backend::Named("mediafoundation".into()),
		..Config::new(w, h, camera.framerate().unwrap_or(crate::FrameRate::integer(30)))
	};
	let mut encoder = Encoder::new(&config).expect("hardware H.264 encoder available");

	let mut frames = Vec::new();
	let mut textures = 0;
	for i in 0..30 {
		let frame = camera
			.read()
			.await
			.expect("read camera frame")
			.expect("frame, not end of stream");
		if matches!(frame.surface, Surface::Texture(_)) {
			textures += 1;
		}
		if i == 0 {
			encoder.cut().unwrap();
		}
		frames.extend(encoder.encode_all(&frame).unwrap());
	}
	frames.extend(encoder.flush_all().unwrap());

	// On a GPU this exercises the zero-copy texture path; the assert guards
	// against silently testing only the CPU fallback.
	assert!(textures > 0, "capture never produced a GPU texture");
	assert!(!frames.is_empty(), "encoder produced no packets");
	let packets = payloads(&frames);
	let types = nal_types(&packets[0]);
	assert!(
		types.contains(&7) && types.contains(&8) && types.contains(&5),
		"no IDR: {types:?}"
	);
}

/// The anchors the formula was fit to (720p30 = 4 Mbps, 720p60 = 6 Mbps) and the 16:9 ladder it
/// derives, in kbps at 30 fps H.264.
#[test]
fn default_bitrate_follows_the_formula() {
	let cap = |width, height, fps, codec| {
		let mut config = Config::new(width, height, crate::FrameRate::new(fps, 1).unwrap());
		config.codec = codec;
		config.resolved_bitrate().as_bps() as f64 / 1e6
	};
	let h264 = Codec::H264;
	for (width, height, mbps) in [
		(426, 240, 0.69),
		(640, 360, 1.4),
		(854, 480, 2.3),
		(1280, 720, 4.0),
		(1920, 1080, 6.0),
		(2560, 1440, 7.3),
		(3840, 2160, 8.6),
	] {
		let got = cap(width, height, 30, h264);
		assert!((got - mbps).abs() < 0.1, "{height}p30: {got} Mbps, want {mbps}");
	}
	assert!((cap(1280, 720, 60, h264) - 6.0).abs() < 0.05);
	// Half the frames still cost more than half: 15 fps is 3/4 of 30.
	assert!((cap(1280, 720, 15, h264) / cap(1280, 720, 30, h264) - 0.75).abs() < 1e-3);
	assert!((cap(1280, 720, 30, Codec::H265) / cap(1280, 720, 30, h264) - 0.7).abs() < 1e-3);
	assert!((cap(1280, 720, 30, Codec::Av1) / cap(1280, 720, 30, h264) - 0.6).abs() < 1e-3);
	// It levels off below 10 Mbps at 30 fps however large the picture.
	assert!(cap(16384, 8640, 30, h264) < 10.0);
}

/// The catalog declares the join after rounding to whole frames, since that
/// is the spacing the stream actually has: a fractional frame rate stretches
/// the default two seconds, and a positive join shorter than a frame rounds
/// up to one frame rather than down to none. Nanoseconds round up too, so
/// the declaration never undercuts the stream.
#[test]
fn the_effective_join_is_whole_frames() {
	let join = |ms, framerate| {
		let config = Config {
			join: std::time::Duration::from_millis(ms),
			..Config::new(320, 240, framerate)
		};
		(config.keyframe_interval(), config.effective_join())
	};
	let ntsc = crate::FrameRate::new(30_000, 1001).unwrap();
	let thirty = crate::FrameRate::new(30, 1).unwrap();
	assert_eq!(join(2000, ntsc), (60, std::time::Duration::from_millis(2002)));
	assert_eq!(join(2000, thirty), (60, std::time::Duration::from_secs(2)));
	assert_eq!(join(1, thirty), (1, std::time::Duration::from_nanos(33_333_334)));
}

/// The hardware encoder states the color space too, and states the one the
/// pixels were actually converted into. VideoToolbox takes the three
/// properties as a request, so read the SPS back rather than trusting that it
/// honored them.
#[cfg(apple)]
#[test]
fn videotoolbox_sps_declares_the_color_space() {
	use super::backend::test_util::{BT601_DESCRIBED, BT709_DESCRIBED, Described, declared_color};
	use crate::color::Range;

	for (size, color, described) in [
		(Size::new(640, 480), None, BT601_DESCRIBED),
		(Size::new(1920, 1080), None, BT709_DESCRIBED),
		// The upload's CoreVideo pixel format determines the range flag.
		(
			Size::new(320, 240),
			Some(Color::BT709.with_range(Range::Full)),
			Described {
				full_range: true,
				..BT709_DESCRIBED
			},
		),
	] {
		let config = Config {
			backend: Backend::Named("videotoolbox".into()),
			color,
			..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
		};
		let mut encoder = Encoder::new(&config).expect("videotoolbox is available on macOS");

		let rgba = [255u8, 0, 0, 255].repeat(size.pixels() as usize);
		let surface = Surface::I420(I420::from_rgba(&rgba, size.width * 4, size, config.resolved_color()).unwrap());
		encoder.cut().unwrap();
		let frames = encoder
			.encode_all(&Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), surface))
			.unwrap();

		let keyframe = frames.first().expect("a keyframe");
		assert_eq!(declared_color(&keyframe.payload), Some(described), "{size} SPS");
	}
}

/// A transcode takes the space from the source's SPS, not from either size.
/// The decoder (openh264, which reports none) labels its pictures with the
/// signalled space, even where the source's size would guess another: they
/// convert back to the red they started as. A rung whose size guesses a
/// different space re-signals the source's, or refuses to mislabel it,
/// BT.2020 PQ and HLG included.
#[test]
#[cfg(feature = "openh264")]
fn transcode_keeps_the_space_the_source_signalled() {
	use super::backend::test_util::{Described, declared_color};
	use crate::Color;
	use crate::color::{Matrix, Primaries, Range, Transfer};

	let hdr = |transfer| Color {
		matrix: Matrix::Bt2020,
		range: Range::Limited,
		primaries: Primaries::Bt2020,
		transfer,
	};
	let rate = crate::FrameRate::new(30, 1).unwrap();
	let red = [255u8, 0, 0];
	// Only the height picks the guess, so the frames are narrow to keep the codec and the
	// scaler cheap.
	for (source, rung, color) in [
		// The source's own guess, scaled across 576 lines.
		(Size::new(160, 720), Size::new(80, 480), Color::BT709),
		// Spaces neither size would guess.
		(Size::new(160, 720), Size::new(240, 1080), Color::BT601),
		(
			Size::new(80, 480),
			Size::new(160, 720),
			Color::BT709.with_range(Range::Full),
		),
		// HDR survives the round trip with its primaries and curve.
		(Size::new(160, 720), Size::new(80, 480), hdr(Transfer::Pq)),
		(
			Size::new(80, 480),
			Size::new(160, 720),
			hdr(Transfer::Hlg).with_range(Range::Full),
		),
	] {
		let codes = color.code_points();
		let described = || Described {
			primaries: codes.primaries,
			transfer: codes.transfer,
			matrix: codes.matrix,
			full_range: color.range == Range::Full,
		};

		// Solid red, converted in `color` rather than in the size guess.
		let [y, u, v] = color.coefficients().apply(red);
		let luma = source.pixels() as usize;
		let mut data = vec![y; luma];
		data.extend(std::iter::repeat_n(u, luma / 4));
		data.extend(std::iter::repeat_n(v, luma / 4));
		let frame = Frame::new(at(0), Surface::I420(I420::new(source, data).unwrap().with_color(color)));

		let config = Config {
			backend: Backend::Software,
			color: Some(color),
			..Config::new(source.width, source.height, rate)
		};
		let mut encoder = Encoder::new(&config).unwrap();
		encoder.cut().unwrap();
		let mut encoded = encoder.encode_all(&frame).unwrap();
		encoded.extend(encoder.flush_all().unwrap());
		assert_eq!(
			declared_color(&encoded[0].payload),
			Some(described()),
			"{source} source SPS"
		);

		let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0xc0,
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
		let picture = decoded.first().expect("a decoded picture");
		assert_eq!(picture.surface.color(), Some(color), "{source} decoded label");

		// The label is the one the samples were made in, so they read back as red.
		let rgba = picture.surface.to_rgba(&crate::convert::Config::default()).unwrap();
		let center = (rgba.stride() * source.height as usize / 2) + source.width as usize / 2 * 4;
		for (channel, expected) in red.iter().enumerate() {
			let actual = rgba.data()[center + channel];
			assert!(
				actual.abs_diff(*expected) <= 8,
				"{source} {color:?} channel {channel}: {actual}, expected {expected}"
			);
		}

		let scaled = picture.resize(rung, &crate::resize::Config::default()).unwrap();
		assert_eq!(scaled.surface.color(), Some(color), "{rung} rung label");

		// Left to the rung's size guess, the encoder refuses rather than mislabel.
		let mut guessed = Encoder::new(&Config {
			backend: Backend::Software,
			..Config::new(rung.width, rung.height, rate)
		})
		.unwrap();
		assert!(matches!(
			guessed.encode_all(&scaled),
			Err(Error::ColorMismatch { frame, .. }) if frame == color
		));

		// Opened from the frame's label, the rung signals the source's space.
		let mut encoder = Encoder::new(&Config {
			backend: Backend::Software,
			color: scaled.surface.color(),
			..Config::new(rung.width, rung.height, rate)
		})
		.unwrap();
		encoder.cut().unwrap();
		let encoded = encoder.encode_all(&scaled).unwrap();
		assert_eq!(
			declared_color(&encoded[0].payload),
			Some(described()),
			"{rung} rung SPS"
		);
	}
}

#[cfg(all(windows_screen, feature = "openh264"))]
#[test]
#[ignore = "requires Windows WGC video processing and a Media Foundation hardware H.264 encoder"]
fn wgc_nv12_encodes_with_matching_color_on_gpu_and_software() {
	use crate::frame::d3d11;

	let device = d3d11::create_device(None).expect("D3D11 hardware device");
	for (size, color) in [
		(Size::new(640, 480), crate::Color::BT601),
		(Size::new(1280, 720), crate::Color::BT709),
	] {
		let pixels = [0, 0, 255, 255].repeat(size.pixels() as usize);
		let source = d3d11::upload_bgra(&device, size, &pixels);
		for backend in ["mediafoundation", "openh264"] {
			let texture = d3d11::Texture::capture(&device, &source, size, None, None).expect("BGRA to NV12");
			let frame = Frame::new(moq_net::Timestamp::from_micros(0).unwrap(), Surface::Texture(texture));
			let config = Config {
				backend: Backend::Named(backend.into()),
				color: frame.surface.color(),
				..Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
			};
			let mut encoder = Encoder::new(&config).expect("requested encoder must be available");
			assert_eq!(encoder.name(), backend);
			let mut encoded = encoder.encode_all(&frame).expect("encode WGC texture");
			encoded.extend(encoder.flush_all().unwrap());
			assert!(!encoded.is_empty(), "{backend} must produce a frame");
			assert!(
				encoded
					.iter()
					.any(|unit| super::backend::test_util::declared_color(&unit.payload).is_some()),
				"{backend} {size}: the SPS must describe its color"
			);

			// Decode rather than compare SPS code points: Media Foundation names
			// BT.601 with one enum, which a driver may write as matrix 5 or 6
			// (the same matrix), so only the space a decoder reads is portable.
			let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
				in_band: true,
				profile: 0x42,
				constraints: 0xc0,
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
			let picture = decoded.first().expect("a decoded picture");
			assert_eq!(picture.surface.color(), Some(color), "{backend} {size} decoded label");
			let rgba = picture.surface.to_rgba(&crate::convert::Config::default()).unwrap();
			let center = (rgba.stride() * size.height as usize / 2) + size.width as usize / 2 * 4;
			for (channel, expected) in [255u8, 0, 0].iter().enumerate() {
				let actual = rgba.data()[center + channel];
				assert!(
					actual.abs_diff(*expected) <= 8,
					"{backend} {size} channel {channel}: {actual}, expected {expected}"
				);
			}
		}
	}
}
