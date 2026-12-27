//! Software H.264 throughput through the inline codecs. Each call opens a codec,
//! submits 30 pictures, receives after each submission and drains the tail.
//!
//! Rebuild the closed GOP with FFmpeg 9.0.2 from this directory. Keep CABAC,
//! B-frames and deblocking, but disable direct prediction. With x264's default
//! direct mode OpenH264 differs from both FFmpeg and kodecs-h264 on this clip.
//! ```sh
//! ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -frames:v 30 -c:v libx264 \
//!   -profile:v high -pix_fmt yuv420p -b:v 2M -bf 2 -g 30 -threads 1 \
//!   -x264-params aud=1:open-gop=0:scenecut=0:direct=none -f h264 high_720p.h264
//! ```

use std::fmt;
use std::hint::black_box;

use bytes::Bytes;
use hang::catalog::{VideoCodec, VideoConfig};
use moq_mux::codec::h264;
use moq_net::Timestamp;
use moq_video::{Frame, FrameRate, I420, Size, Surface, decode, encode};

const FRAMES: usize = 30;
const KODECS: &str = "kodecs-h264";
const OPEN: &str = "openh264";

fn timestamp(index: usize, fps: u32) -> Timestamp {
	Timestamp::from_scale(index as u64, u64::from(fps)).unwrap()
}

/// Pan a textured pattern at different speeds across horizontal bands.
fn picture(size: Size, index: usize, fps: u32) -> Frame {
	let mut data = Vec::with_capacity(I420::len(size).unwrap());
	for plane in 0..3 {
		let scale = if plane == 0 { 1 } else { 2 };
		for y in (0..size.height as usize).step_by(scale) {
			let shift = index * (1 + y / 96 % 5);
			for x in (0..size.width as usize).step_by(scale) {
				let x = x + shift;
				let sample = match plane {
					0 => 16 + ((x ^ y) & 127) + (((x * y) >> 5) & 63),
					1 => 64 + ((x + y) & 127),
					_ => 64 + ((x ^ (y * 2)) & 127),
				};
				data.push(sample as u8);
			}
		}
	}
	Frame::new(timestamp(index, fps), Surface::I420(I420::new(size, data).unwrap()))
}

/// The elementary stream has no timestamps. In decode order, each picture's
/// display index is its row number (from zero) in ffprobe's presentation order:
/// `ffprobe -v error -show_entries frame=pkt_pos -of csv=p=0 high_720p.h264 | awk -F, '{print $1, NR-1}' | sort -n`.
fn high() -> Vec<encode::Encoded> {
	const DISPLAY: [usize; FRAMES] = [
		0, 1, 2, 5, 3, 4, 6, 8, 7, 9, 11, 10, 14, 12, 13, 15, 18, 16, 17, 21, 19, 20, 23, 22, 26, 24, 25, 29, 27, 28,
	];
	let stream = include_bytes!("high_720p.h264");
	// x264's aud=1 prefixes each picture with a four-byte start code and an AUD.
	let mut offsets: Vec<_> = stream
		.windows(5)
		.enumerate()
		.filter_map(|(i, bytes)| (bytes == [0, 0, 0, 1, 9]).then_some(i))
		.collect();
	assert_eq!(offsets.len(), FRAMES);
	assert_eq!(offsets[0], 0);
	offsets.push(stream.len());
	offsets
		.windows(2)
		.zip(DISPLAY)
		.map(|(bounds, index)| {
			let payload = Bytes::from_static(&stream[bounds[0]..bounds[1]]);
			encode::Encoded::new(timestamp(index, 30), payload, index == 0)
		})
		.collect()
}

struct Pictures {
	config: encode::Config,
	frames: Vec<Frame>,
}

impl Pictures {
	fn new(backend: &str, size: Size, fps: u32) -> Self {
		let mut config = encode::Config::new(size.width, size.height, FrameRate::new(fps, 1).unwrap());
		config.backend = encode::Backend::Named(backend.into());
		config.frame_drops = encode::FrameDrops::Never;
		let frames = (0..FRAMES).map(|i| picture(size, i, fps)).collect();
		Self { config, frames }
	}

	fn encode(&self, mut output: impl FnMut(encode::Encoded)) {
		let mut encoder = encode::Encoder::new(&self.config).unwrap();
		let mut received = 0;
		let mut drain = |encoder: &mut encode::Encoder| {
			while let Some(unit) = encoder.receive().unwrap() {
				output(unit);
				received += 1;
			}
		};
		for frame in &self.frames {
			encoder.encode(frame).unwrap();
			drain(&mut encoder);
		}
		encoder.flush().unwrap();
		drain(&mut encoder);
		assert_eq!(received, FRAMES, "{}", encoder.name());
	}

	fn units(&self) -> Vec<encode::Encoded> {
		let mut units = Vec::new();
		self.encode(|unit| units.push(unit));
		units
	}
}

struct Clip {
	catalog: Box<VideoConfig>,
	units: Vec<encode::Encoded>,
}

impl Clip {
	fn new(units: Vec<encode::Encoded>) -> Self {
		let catalog = Box::new(h264::config(&units[0].payload).unwrap());
		Self { catalog, units }
	}

	fn decode(&self, backend: &str, mut output: impl FnMut(Frame)) {
		let mut config = decode::Config::new();
		config.backend = decode::Backend::Named(backend.into());
		let mut decoder = decode::Decoder::new(&self.catalog, &config).unwrap();
		let mut received = 0;
		let mut drain = |decoder: &mut decode::Decoder| {
			while let Some(frame) = decoder.receive().unwrap() {
				output(frame);
				received += 1;
			}
		};
		for unit in &self.units {
			decoder.decode(&unit.payload, unit.timestamp, unit.keyframe).unwrap();
			drain(&mut decoder);
		}
		decoder.flush().unwrap();
		drain(&mut decoder);
		assert_eq!(decoder.lost(), 0, "{backend}");
		assert_eq!(received, FRAMES, "{backend}");
	}

	/// Decode the same bytes twice outside timing. I420 stores all three planes
	/// packed without padding, so a single byte comparison checks every sample.
	fn verify(&self, size: Size) {
		let mut reference = Vec::new();
		self.decode(OPEN, |frame| reference.push(frame));
		let mut frames = reference.into_iter().enumerate();
		self.decode(KODECS, |frame| {
			let (i, expected) = frames.next().unwrap();
			assert_eq!(expected.timestamp, timestamp(i, 30));
			assert_eq!(frame.timestamp, expected.timestamp);
			assert_eq!(expected.size(), size);
			assert_eq!(frame.size(), size);
			let a = expected.surface.to_i420().unwrap();
			let b = frame.surface.to_i420().unwrap();
			assert!(a.data() == b.data(), "{size} picture {i} differs");
		});
	}
}

#[derive(Clone, Copy)]
enum Case {
	Baseline(&'static str, Size),
	High(&'static str),
	Encode(&'static str, Size, u32),
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			Self::Baseline(backend, size) => write!(f, "decode/{backend}/baseline-{size}"),
			Self::High(backend) => write!(f, "decode/{backend}/high-1280x720"),
			Self::Encode(backend, size, fps) => write!(f, "encode/{backend}/{size}@{fps}"),
		}
	}
}

fn cases() -> Vec<Case> {
	let mut cases = Vec::new();
	for backend in [KODECS, OPEN] {
		for size in [Size::new(640, 360), Size::new(1280, 720), Size::new(1920, 1080)] {
			cases.push(Case::Baseline(backend, size));
			cases.push(Case::Encode(backend, size, 30));
		}
		cases.push(Case::High(backend));
		cases.push(Case::Encode(backend, Size::new(1920, 1080), 60));
	}
	cases
}

enum Input {
	Decode(&'static str, Clip),
	Encode(Pictures),
}

fn setup(case: Case) -> Input {
	match case {
		Case::Baseline(backend, size) => {
			let clip = Clip::new(Pictures::new(OPEN, size, 30).units());
			let VideoCodec::H264(avc) = &clip.catalog.codec else {
				panic!("expected H.264")
			};
			assert_eq!(avc.profile, 66);
			assert_ne!(avc.constraints & 0x40, 0, "expected Constrained Baseline");
			clip.verify(size);
			Input::Decode(backend, clip)
		}
		Case::High(backend) => {
			let clip = Clip::new(high());
			assert!(matches!(&clip.catalog.codec, VideoCodec::H264(avc) if avc.profile == 100));
			clip.verify(Size::new(1280, 720));
			Input::Decode(backend, clip)
		}
		Case::Encode(backend, size, fps) => {
			let pictures = Pictures::new(backend, size, fps);
			let mut expected = pictures.frames.iter();
			Clip::new(pictures.units()).decode(KODECS, |frame| {
				assert_eq!(frame.size(), size);
				assert_eq!(frame.timestamp, expected.next().unwrap().timestamp);
			});
			Input::Encode(pictures)
		}
	}
}

fn consume<T>(output: T) {
	black_box(output);
}

#[swole::bench(args = cases(), setup = setup, items = |_: Case| FRAMES)]
fn codec(input: &Input) {
	match input {
		Input::Decode(backend, clip) => clip.decode(backend, consume),
		Input::Encode(pictures) => pictures.encode(consume),
	}
}

fn main() {
	// Without perf counters the pinned swole can miss kodecs' per-frame workers,
	// then restart on one CPU, making available_parallelism() report one.
	// Run the whole harness on one thread while main waits, so both backends
	// keep the host's CPU set. No thread handoff occurs inside a timed call.
	std::thread::spawn(swole::main).join().unwrap();
}
