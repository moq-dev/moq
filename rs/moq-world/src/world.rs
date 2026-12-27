//! The shared world: applies every viewer's input to one camera and draws the frame.

use std::collections::BTreeMap;

use kio::clock::Instant;

use crate::input::{Input, Keys};
use crate::scene::{self, Camera};

/// Frames that report each applied input, so a viewer that skips the first can match a later one.
pub const TIMING_FRAMES: usize = 8;

/// An input a frame reflects, to report beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct Echo {
	pub viewer: String,
	pub sequence: u32,
	pub received: Instant,
}

struct Applied {
	sequence: u32,
	received: Instant,
	/// Frames left to report it on.
	remaining: usize,
}

/// The camera and the newest input it applied from each viewer.
#[derive(Default)]
pub struct World {
	camera: Camera,
	applied: BTreeMap<String, Applied>,
	pixels: Vec<u32>,
	rgba: Vec<u8>,
}

impl World {
	/// Return the camera to where it started, forgetting the applied inputs.
	pub fn reset(&mut self) {
		self.camera = Camera::default();
		self.applied.clear();
	}

	/// Move the camera by one frame of input, returning the inputs to report with the frame.
	pub fn step(&mut self, inputs: &[Input], seconds: f32) -> Vec<Echo> {
		let previous = self.camera;
		let keys = inputs
			.iter()
			.fold(Keys::default(), |keys, input| keys.union(input.keys));
		let [strafe, forward, yaw, pitch] = keys.axes();
		self.camera.turn(yaw, pitch, seconds);
		for input in inputs {
			let [dx, dy] = input.drag;
			self.camera.turn(dx as f32, -(dy as f32), 0.002);
		}
		self.camera.walk(strafe, forward, seconds);

		self.applied
			.retain(|viewer, _| inputs.iter().any(|input| input.viewer == *viewer));
		if self.camera != previous {
			for input in inputs {
				let moves = input.keys.axes() != [0.0; 4] || input.drag != [0; 2];
				let current = self.applied.get(&input.viewer);
				// A viewer restarting under its id counts from the start again, so compare the arrival too.
				let new = current
					.is_none_or(|applied| (applied.sequence, applied.received) != (input.sequence, input.received));
				if moves && new {
					let applied = Applied {
						sequence: input.sequence,
						received: input.received,
						remaining: TIMING_FRAMES,
					};
					self.applied.insert(input.viewer.clone(), applied);
				}
			}
		}

		let mut echoes = Vec::new();
		for (viewer, applied) in &mut self.applied {
			if applied.remaining > 0 {
				applied.remaining -= 1;
				echoes.push(Echo {
					viewer: viewer.clone(),
					sequence: applied.sequence,
					received: applied.received,
				});
			}
		}
		echoes
	}

	/// The input sequence to draw into a frame of `inputs`: only a lone viewer's, since the marker
	/// cannot say whose it is.
	pub fn marker(&self, inputs: &[Input]) -> Option<u32> {
		let [input] = inputs else { return None };
		self.applied.get(&input.viewer).map(|applied| applied.sequence)
	}

	/// Draw the scene as RGBA, with `marker` over its top left corner.
	pub fn draw(&mut self, marker: Option<u32>) -> &[u8] {
		self.pixels.resize(scene::WIDTH * scene::HEIGHT, 0);
		self.rgba.resize(self.pixels.len() * 4, 0);
		self.camera.render(&mut self.pixels);
		if let Some(sequence) = marker {
			mark_frame(&mut self.pixels, sequence);
		}
		for (&rgb, pixel) in self.pixels.iter().zip(self.rgba.as_chunks_mut::<4>().0) {
			let [_, r, g, b] = rgb.to_be_bytes();
			*pixel = [r, g, b, 255];
		}
		&self.rgba
	}
}

/// Draw two reference cells, white then black, followed by the 32 bits of `sequence`, lowest first.
fn mark_frame(pixels: &mut [u32], sequence: u32) {
	const CELL: usize = 6;
	const COLUMNS: usize = 17;
	for (index, white) in [true, false]
		.into_iter()
		.chain((0..32).map(|bit| sequence & (1 << bit) != 0))
		.enumerate()
	{
		let x = CELL * (index % COLUMNS);
		let y = CELL * (index / COLUMNS);
		let color = if white { 0xffffff } else { 0 };
		for row in y..y + CELL {
			let start = row * scene::WIDTH + x;
			pixels[start..start + CELL].fill(color);
		}
	}
}

#[cfg(test)]
mod test;
