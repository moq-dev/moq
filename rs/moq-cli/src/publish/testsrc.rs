//! `import testsrc`: scrolling color bars under a wall clock and frame counter, and a 440 Hz
//! beep on every wall-clock second, generated rather than read from a file or device.
//!
//! The clock is the one the broadcast's catalog advertises, so the picture shows when its
//! timestamp says it was taken, and the beep lands as the seconds digit changes.

use std::time::Duration;

use kio::clock::Wall;

use super::TestsrcArgs;
use super::file::Slot;
use crate::wav;

/// How long the bars take to scroll once around the picture.
const SCROLL: Duration = Duration::from_secs(8);

/// The bars at 75% amplitude, as (red, green, blue): white, yellow, cyan, green, magenta, red,
/// blue, and black.
const BARS: [(f32, f32, f32); 8] = [
	(0.75, 0.75, 0.75),
	(0.75, 0.75, 0.0),
	(0.0, 0.75, 0.75),
	(0.0, 0.75, 0.0),
	(0.75, 0.0, 0.75),
	(0.75, 0.0, 0.0),
	(0.0, 0.0, 0.75),
	(0.0, 0.0, 0.0),
];

const BLACK: u8 = 16;
const WHITE: u8 = 235;
const NEUTRAL: u8 = 128;

/// A glyph's size in dots, and the columns from one glyph to the next.
const GLYPH: (usize, usize) = (5, 7);
const ADVANCE: usize = GLYPH.0 + 1;

/// A glyph's rows from the top, each five bits with the leftmost dot highest.
fn glyph(char: char) -> [u8; GLYPH.1] {
	match char {
		'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
		'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
		'2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
		'3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
		'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
		'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
		'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
		'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
		'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
		'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
		':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
		'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
		'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
		'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
		'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
		'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
		'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
		' ' => [0; GLYPH.1],
		_ => unreachable!("the pattern never writes {char:?}"),
	}
}

/// `HH:MM:SS.mmm` in UTC.
fn clock(wall: Wall) -> String {
	let since = wall.saturating_duration_since(Wall::UNIX_EPOCH);
	let secs = since.as_secs();
	format!(
		"{:02}:{:02}:{:02}.{:03}",
		secs / 3600 % 24,
		secs / 60 % 60,
		secs % 60,
		since.subsec_millis()
	)
}

fn counter(index: u64) -> String {
	format!("FRAME {index:07}")
}

/// One line of text, centered in the picture.
struct Line {
	text: String,
	/// The row of its top dots.
	top: usize,
	/// The side of one dot in pixels.
	dot: usize,
}

impl Line {
	fn width(&self) -> usize {
		(self.text.len() * ADVANCE - 1) * self.dot
	}

	fn left(&self, size: moq_video::Size) -> usize {
		(size.width as usize).saturating_sub(self.width()) / 2
	}
}

/// The clock over the counter, centered in the picture. Empty when the picture is too small for
/// a dot to cover a pixel.
fn lines(size: moq_video::Size, clock: String, counter: String) -> Vec<Line> {
	let (width, height) = (size.width as usize, size.height as usize);
	let dot = (width * 9 / 10 / (clock.len() * ADVANCE - 1)).min(height / (4 * GLYPH.1));
	if dot == 0 {
		return Vec::new();
	}
	let small = (dot / 2).max(1);
	let top = (height - GLYPH.1 * dot - 2 * dot - GLYPH.1 * small) / 2;
	vec![
		Line { text: clock, top, dot },
		Line {
			text: counter,
			top: top + (GLYPH.1 + 2) * dot,
			dot: small,
		},
	]
}

/// Generates the pictures.
pub(super) struct Pictures {
	size: moq_video::Size,
	framerate: moq_video::FrameRate,
	duration: Option<Duration>,
	/// [`BARS`] in the color space the encoder infers for this size.
	bars: [[u8; 3]; BARS.len()],
}

impl Pictures {
	pub fn new(args: &TestsrcArgs) -> anyhow::Result<Self> {
		let size = moq_video::Size::new(args.width, args.height);
		let (kr, kb) = match moq_video::Color::infer(size).matrix {
			moq_video::color::Matrix::Bt709 => (0.2126, 0.0722),
			_ => (0.299, 0.114),
		};
		let bars = BARS.map(|(r, g, b)| {
			let luma = kr * r + (1.0 - kr - kb) * g + kb * b;
			[
				16.0 + 219.0 * luma,
				128.0 + 112.0 * (b - luma) / (1.0 - kb),
				128.0 + 112.0 * (r - luma) / (1.0 - kr),
			]
			.map(|value| value.round() as u8)
		});
		Ok(Self {
			size,
			framerate: moq_video::FrameRate::new(args.fps, 1)?,
			duration: args.duration.map(Into::into),
			bars,
		})
	}

	pub fn size(&self) -> moq_video::Size {
		self.size
	}

	pub fn framerate(&self) -> moq_video::FrameRate {
		self.framerate
	}

	/// The picture for `slot`, or `None` once the duration has passed.
	pub fn next(&self, slot: Slot) -> anyhow::Result<Option<moq_video::I420>> {
		if self.duration.is_some_and(|duration| slot.elapsed >= duration) {
			return Ok(None);
		}
		let (width, height) = (self.size.width as usize, self.size.height as usize);
		let mut data = Vec::with_capacity(moq_video::I420::len(self.size)?);
		// Every row is the same, so each plane repeats its first. Chroma halves both sides.
		let turn = (slot.elapsed.as_secs_f64() / SCROLL.as_secs_f64()).fract();
		let offset = (turn * width as f64) as usize & !1;
		for (plane, step) in [(0, 1), (1, 2), (2, 2)] {
			let row: Vec<u8> = (0..width)
				.step_by(step)
				.map(|x| self.bars[(x + offset) % width * BARS.len() / width][plane])
				.collect();
			for _ in 0..height / step {
				data.extend_from_slice(&row);
			}
		}
		self.write(&mut data, &lines(self.size, clock(slot.wall), counter(slot.index)));
		Ok(Some(moq_video::I420::new(self.size, data)?))
	}

	/// Draw `lines` in white on a black band across the picture.
	fn write(&self, data: &mut [u8], lines: &[Line]) {
		let (Some(first), Some(last)) = (lines.first(), lines.last()) else {
			return;
		};
		let (width, height) = (self.size.width as usize, self.size.height as usize);
		// Whole chroma rows, a dot clear of the text.
		let top = first.top.saturating_sub(first.dot) / 2;
		let bottom = (last.top + GLYPH.1 * last.dot + first.dot).min(height).div_ceil(2);
		let (luma, chroma) = data.split_at_mut(width * height);
		luma[2 * top * width..2 * bottom * width].fill(BLACK);
		for plane in chroma.chunks_exact_mut(width / 2 * (height / 2)) {
			plane[top * (width / 2)..bottom * (width / 2)].fill(NEUTRAL);
		}
		for line in lines {
			let left = line.left(self.size);
			for (at, char) in line.text.chars().enumerate() {
				for (row, bits) in glyph(char).into_iter().enumerate() {
					for column in (0..GLYPH.0).filter(|column| bits >> (GLYPH.0 - 1 - column) & 1 == 1) {
						let x = left + (at * ADVANCE + column) * line.dot;
						// A counter past seven digits can outgrow a tiny picture.
						if x + line.dot > width {
							continue;
						}
						for y in line.top + row * line.dot..line.top + (row + 1) * line.dot {
							luma[y * width + x..][..line.dot].fill(WHITE);
						}
					}
				}
			}
		}
	}
}

/// The beep's pitch, level, and length, in samples where it counts them. A whole number of
/// cycles a second, so it always starts at the same phase.
const PITCH: f32 = 440.0;
const LEVEL: f32 = 0.25;
const BEEP: u64 = wav::SAMPLE_RATE as u64 / 10;
/// How long the beep takes to rise and to fall, so neither clicks.
const RAMP: u64 = wav::SAMPLE_RATE as u64 / 200;

/// Sample `position` of a wall-clock second.
fn beep(position: u64) -> f32 {
	if position >= BEEP {
		return 0.0;
	}
	let envelope = (position.min(BEEP - position) as f32 / RAMP as f32).min(1.0);
	let phase = position as f32 * PITCH / wav::SAMPLE_RATE as f32;
	LEVEL * envelope * (phase * std::f32::consts::TAU).sin()
}

/// Generates the beep.
pub(super) struct Tone {
	/// The sample frames to generate before ending, or `None` to go on until stopped.
	len: Option<u64>,
}

impl Tone {
	pub const HEADER: wav::Header = wav::Header {
		format: moq_audio::Format::F32,
		layout: moq_audio::Layout::Mono,
	};

	pub fn new(args: &TestsrcArgs) -> Self {
		let samples = |duration: Duration| duration.as_nanos() * u128::from(wav::SAMPLE_RATE) / 1_000_000_000;
		Self {
			len: (args.duration).map(|duration| u64::try_from(samples(duration.into())).unwrap_or(u64::MAX)),
		}
	}

	/// Up to `frames` sample frames from `slot`, or `None` once the duration has passed.
	pub fn next(&self, slot: Slot, frames: usize) -> Option<bytes::Bytes> {
		let rate = u64::from(wav::SAMPLE_RATE);
		let left = self.len.map_or(u64::MAX, |len| len.saturating_sub(slot.index));
		if left == 0 {
			return None;
		}
		let nanos = slot.wall.saturating_duration_since(Wall::UNIX_EPOCH).subsec_nanos();
		let start = (u64::from(nanos) * rate + 500_000_000) / 1_000_000_000;
		let samples = (start..).take(frames.min(usize::try_from(left).unwrap_or(usize::MAX)));
		Some(samples.flat_map(|at| beep(at % rate).to_le_bytes()).collect())
	}
}

#[cfg(test)]
pub(crate) mod test;
