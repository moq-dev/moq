//! Android camera capture through the NDK's Camera2 API (`ACameraManager`).
//!
//! Each frame arrives in an `ImageReader` as an `AHardwareBuffer` and is handed
//! on as `Surface::HardwareBuffer`, so a MediaCodec encoder draws it into its
//! input surface without the pixels ever reaching the CPU. Native code needs no
//! JNI for any of it: the camera service answers the NDK directly, once the app
//! holds `android.permission.CAMERA`.
//!
//! What a camera reports about itself is parsed here, apart from the NDK calls
//! in `device`, so the choices are tested on every host.

use super::mode::{self, Candidate, Request};
use crate::{FrameRate, Size};

#[cfg(all(target_os = "android", feature = "mediacodec"))]
mod device;
#[cfg(all(target_os = "android", feature = "mediacodec"))]
pub(super) use device::{cameras, modes, open};

/// `AIMAGE_FORMAT_YUV_420_888`, the flexible 4:2:0 format every camera streams.
const YUV_420_888: i32 = 0x23;

/// `ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS_OUTPUT`: a configuration the
/// camera writes, rather than one it reads for reprocessing.
const OUTPUT: i32 = 0;

/// The rate a request without one aims for: what Camera2's recording template
/// and most phones' video modes run at.
const DEFAULT_RATE: u32 = 30;

/// Which way a camera faces, from `ACAMERA_LENS_FACING`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Facing {
	Front,
	Back,
	External,
}

impl Facing {
	/// The facing `ACAMERA_LENS_FACING` reports.
	pub(super) fn from_lens(lens: u8) -> Self {
		match lens {
			0 => Self::Front,
			1 => Self::Back,
			_ => Self::External,
		}
	}

	/// The camera's human-readable name.
	pub(super) fn name(self, id: &str) -> String {
		let facing = match self {
			Self::Front => "Front",
			Self::Back => "Back",
			Self::External => "External",
		};
		format!("{facing} camera ({id})")
	}
}

/// The camera a request opens: the one named, or else the first that faces
/// back, which is what a phone's camera app opens first, or else the first
/// listed.
pub(super) fn select<'a>(cameras: &'a [(String, Facing)], id: Option<&str>) -> Option<&'a str> {
	let found = match id {
		Some(id) => cameras.iter().find(|(listed, _)| listed == id),
		None => cameras
			.iter()
			.find(|(_, facing)| *facing == Facing::Back)
			.or_else(|| cameras.first()),
	};
	found.map(|(id, _)| id.as_str())
}

/// An auto-exposure target frame rate range (`ACAMERA_CONTROL_AE_TARGET_FPS_RANGE`),
/// in whole frames per second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Range {
	pub min: i32,
	pub max: i32,
}

/// What a camera reports it can stream, read from its characteristics.
#[derive(Clone, Debug, Default)]
pub(super) struct Streams {
	/// The sizes it writes YUV_420_888 at.
	sizes: Vec<Size>,
	/// The auto-exposure frame rate ranges it accepts.
	ranges: Vec<Range>,
	/// The shortest frame duration each YUV_420_888 size allows, in nanoseconds.
	durations: Vec<(Size, i64)>,
}

impl Streams {
	/// Parse `ACAMERA_SCALER_AVAILABLE_STREAM_CONFIGURATIONS` (format, width,
	/// height, direction quads), `ACAMERA_CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES`
	/// (min, max pairs), and `ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS`
	/// (format, width, height, nanoseconds quads). Entries that are not
	/// YUV_420_888 output, or are malformed, are skipped.
	pub(super) fn parse(configurations: &[i32], ranges: &[i32], durations: &[i64]) -> Self {
		let size = |width: i64, height: i64| Some(Size::new(u32::try_from(width).ok()?, u32::try_from(height).ok()?));
		let sizes = configurations
			.as_chunks::<4>()
			.0
			.iter()
			.filter(|[format, _, _, direction]| *format == YUV_420_888 && *direction == OUTPUT)
			.filter_map(|&[_, width, height, _]| size(width.into(), height.into()))
			.collect();
		let ranges = ranges
			.as_chunks::<2>()
			.0
			.iter()
			.map(|&[min, max]| Range { min, max })
			.filter(|range| range.min > 0 && range.min <= range.max)
			.collect();
		let durations = durations
			.as_chunks::<4>()
			.0
			.iter()
			.filter(|[format, _, _, nanos]| *format == i64::from(YUV_420_888) && *nanos > 0)
			.filter_map(|&[_, width, height, nanos]| Some((size(width, height)?, nanos)))
			.collect();
		Self {
			sizes,
			ranges,
			durations,
		}
	}

	/// The ranges `size` can sustain: those whose ceiling its shortest frame
	/// duration allows. A size with no reported duration allows every range.
	///
	/// The rate is rounded to whole frames, since a HAL reports 60 fps as
	/// 16_666_667 ns, which a floor would make 59.
	fn ranges(&self, size: Size) -> impl Iterator<Item = Range> + '_ {
		let fastest = self
			.durations
			.iter()
			.find(|(listed, _)| *listed == size)
			.map(|(_, nanos)| (1_000_000_000 + nanos / 2) / nanos);
		self.ranges
			.iter()
			.copied()
			.filter(move |range| fastest.is_none_or(|fastest| i64::from(range.max) <= fastest))
	}

	/// The range to run `size` at for a `want`ed rate: the one whose ceiling is
	/// nearest it, and among those the narrowest, so a fixed rate wins over one
	/// auto-exposure may drop below in the dark.
	fn range(&self, size: Size, want: Option<FrameRate>) -> Option<Range> {
		let want = want.map_or(f64::from(DEFAULT_RATE), FrameRate::as_f64);
		self.ranges(size).min_by(|left, right| {
			(f64::from(left.max) - want)
				.abs()
				.total_cmp(&(f64::from(right.max) - want).abs())
				.then_with(|| (left.max - left.min).cmp(&(right.max - right.min)))
				.then_with(|| right.max.cmp(&left.max))
		})
	}

	/// The size and rate range nearest `want`, as the Linux cameras weigh it:
	/// geometry first, then the rate.
	pub(super) fn choose(&self, want: Request) -> Option<(Size, Range)> {
		let candidates = self
			.sizes
			.iter()
			.filter_map(|&size| Some((size, self.range(size, want.framerate)?)));
		mode::nearest(candidates, want, |(size, range)| Candidate {
			size: *size,
			framerate: rate(*range),
			cost: 0,
		})
	}

	/// Every size with the rates it can run at, as [`capture::camera_modes`](super::camera_modes) lists them.
	pub(super) fn modes(&self) -> Vec<super::Mode> {
		mode::modes(
			self.sizes
				.iter()
				.map(|&size| (size, self.ranges(size).filter_map(rate).collect())),
		)
	}
}

/// The rate a range runs at when the scene is bright enough: its ceiling.
pub(super) fn rate(range: Range) -> Option<FrameRate> {
	FrameRate::new(u32::try_from(range.max).ok()?, 1).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn request(width: u32, height: u32, fps: Option<u32>) -> Request {
		Request {
			size: Size::new(width, height),
			framerate: fps.map(|fps| FrameRate::new(fps, 1).unwrap()),
		}
	}

	/// A phone's report: three YUV sizes (one an input configuration, one
	/// another format), two fixed and one variable range, and a 4K size too slow
	/// for 60 fps.
	fn phone() -> Streams {
		#[rustfmt::skip]
		let configurations = [
			YUV_420_888, 3840, 2160, OUTPUT,
			YUV_420_888, 1920, 1080, OUTPUT,
			YUV_420_888, 1280, 720, OUTPUT,
			YUV_420_888, 640, 480, 1,
			0x21, 4000, 3000, OUTPUT,
		];
		let ranges = [15, 30, 30, 30, 60, 60];
		#[rustfmt::skip]
		let durations = [
			0x23, 3840, 2160, 33_333_333,
			0x23, 1920, 1080, 16_666_666,
			0x23, 1280, 720, 16_666_666,
		];
		Streams::parse(&configurations, &ranges, &durations)
	}

	#[test]
	fn only_yuv_outputs_are_sizes() {
		assert_eq!(
			phone().sizes,
			vec![Size::new(3840, 2160), Size::new(1920, 1080), Size::new(1280, 720)]
		);
	}

	/// Without a rate, 30 fps, and of the two ranges reaching it the fixed one.
	#[test]
	fn the_default_is_a_fixed_30() {
		let (size, range) = phone().choose(request(1280, 720, None)).unwrap();
		assert_eq!(size, Size::new(1280, 720));
		assert_eq!(range, Range { min: 30, max: 30 });
	}

	#[test]
	fn a_requested_rate_picks_its_range() {
		let (_, range) = phone().choose(request(1920, 1080, Some(60))).unwrap();
		assert_eq!(range, Range { min: 60, max: 60 });
	}

	/// 4K's shortest frame is 33 ms, so 60 fps is out of reach there.
	#[test]
	fn a_size_runs_no_faster_than_its_shortest_frame() {
		let (size, range) = phone().choose(request(3840, 2160, Some(60))).unwrap();
		assert_eq!(size, Size::new(3840, 2160));
		assert_eq!(range.max, 30);
	}

	/// A HAL rounds 1/60 s up to 16_666_667 ns, which still allows 60 fps, while
	/// a duration that cannot reach it keeps the size at 30.
	#[test]
	fn a_rounded_frame_duration_keeps_its_rate() {
		let configurations = [YUV_420_888, 1280, 720, OUTPUT, YUV_420_888, 1920, 1080, OUTPUT];
		#[rustfmt::skip]
		let durations = [
			0x23, 1280, 720, 16_666_667,
			0x23, 1920, 1080, 17_241_379,
		];
		let streams = Streams::parse(&configurations, &[30, 30, 60, 60], &durations);
		let (_, range) = streams.choose(request(1280, 720, Some(60))).unwrap();
		assert_eq!(range, Range { min: 60, max: 60 });
		let (_, range) = streams.choose(request(1920, 1080, Some(60))).unwrap();
		assert_eq!(range, Range { min: 30, max: 30 });
	}

	#[test]
	fn modes_list_each_size_with_its_rates() {
		let modes = phone().modes();
		assert_eq!(modes.len(), 3);
		assert_eq!((modes[0].width, modes[0].height), (3840, 2160));
		assert_eq!(modes[0].framerates, vec![FrameRate::new(30, 1).unwrap()]);
		assert_eq!(
			modes[2].framerates,
			vec![FrameRate::new(60, 1).unwrap(), FrameRate::new(30, 1).unwrap()]
		);
	}

	#[test]
	fn malformed_entries_are_skipped() {
		let streams = Streams::parse(
			&[YUV_420_888, -1, 720, OUTPUT, YUV_420_888],
			&[0, 30, 40, 20, 30],
			&[0x23],
		);
		assert!(streams.sizes.is_empty());
		assert!(streams.ranges.is_empty());
		assert!(streams.durations.is_empty());
	}

	#[test]
	fn the_default_camera_faces_back() {
		let cameras = [
			("1".to_string(), Facing::Front),
			("0".to_string(), Facing::Back),
			("2".to_string(), Facing::External),
		];
		assert_eq!(select(&cameras, None), Some("0"));
		assert_eq!(select(&cameras, Some("2")), Some("2"));
		assert_eq!(select(&cameras, Some("9")), None);
		assert_eq!(select(&cameras[..1], None), Some("1"));
		assert_eq!(select(&[], None), None);
	}

	#[test]
	fn names_say_which_way_a_camera_faces() {
		assert_eq!(Facing::from_lens(1).name("0"), "Back camera (0)");
		assert_eq!(Facing::from_lens(0).name("1"), "Front camera (1)");
		assert_eq!(Facing::from_lens(2).name("5"), "External camera (5)");
	}
}
