//! What it costs to hand the encoder your own pixels: packed RGB, RGBA, and BGRA
//! converted to I420 on the CPU, per frame, at the sizes a rendered overlay or a
//! small app window publishes.
//!
//! Run with `cargo bench -p moq-video --bench convert`.

use std::fmt;

use moq_video::{Color, I420, Size};

const SIZES: [(u32, u32); 3] = [(640, 360), (1280, 720), (1920, 1080)];

type Convert = fn(&[u8], u32, Size, Color) -> Result<I420, moq_video::Error>;

const LAYOUTS: [(&str, u32, Convert); 3] = [
	("rgb", 3, I420::from_rgb),
	("rgba", 4, I420::from_rgba),
	("bgra", 4, I420::from_bgra),
];

/// One packed layout at one size, named `<layout>/<width>x<height>`.
#[derive(Clone, Copy)]
struct Case {
	layout: &'static str,
	bytes: u32,
	convert: Convert,
	size: Size,
}

impl Case {
	/// A tightly packed picture in this case's layout.
	fn pixels(self) -> (Vec<u8>, Case) {
		let len = self.stride() as usize * self.size.height as usize;
		((0..len).map(|i| (i * 31) as u8).collect(), self)
	}

	fn stride(self) -> u32 {
		self.size.width * self.bytes
	}
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}/{}", self.layout, self.size)
	}
}

fn cases() -> Vec<Case> {
	let mut cases = Vec::new();
	for (width, height) in SIZES {
		for (layout, bytes, convert) in LAYOUTS {
			let size = Size::new(width, height);
			cases.push(Case {
				layout,
				bytes,
				convert,
				size,
			});
		}
	}
	cases
}

#[swole::bench(args = cases(), setup = Case::pixels, items = |_: Case| 1u64)]
fn to_i420((pixels, case): &(Vec<u8>, Case)) -> I420 {
	(case.convert)(pixels, case.stride(), case.size, Color::infer(case.size)).unwrap()
}

fn main() {
	swole::main();
}
