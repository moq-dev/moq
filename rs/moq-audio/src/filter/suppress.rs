//! Noise suppression with RNNoise.

use std::collections::VecDeque;

use nnnoiseless::DenoiseState;

use super::{Filter, Reporter, Stage};
use crate::Error;

/// The only rate RNNoise's model was trained at.
const SAMPLE_RATE: u32 = 48_000;

/// RNNoise works in 10 ms frames.
const FRAME: usize = DenoiseState::FRAME_SIZE;

/// RNNoise expects 16-bit sample values in its `f32`s.
const SCALE: f32 = 32_768.0;

/// Removes background noise, such as fans, hum, and traffic, with RNNoise's neural network.
///
/// Unlike a gate, it also cleans the noise out from under speech. Steady
/// broadband hiss, like a preamp's turned all the way up, is its blind spot:
/// it takes only a few dB off that, where a fan's rumble loses 40. Runs on
/// 48 kHz sources only and delays the source by 20 ms; another rate shows as
/// [`Status::Failed`](super::Status::Failed) and passes audio through.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Suppress {}

impl Suppress {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> Result<Box<dyn Stage>, Error> {
		if sample_rate != SAMPLE_RATE {
			return Err(Error::Unsupported(format!(
				"noise suppression runs at {SAMPLE_RATE} Hz, not {sample_rate} Hz: capture at {SAMPLE_RATE} Hz to use it"
			)));
		}
		Ok(Box::new(SuppressStage {
			channels,
			states: (0..channels).map(|_| DenoiseState::new()).collect(),
			input: vec![[0.0; FRAME]; channels],
			output: [0.0; FRAME],
			filled: 0,
			pending: std::iter::repeat_n(0.0, FRAME * channels).collect(),
		}))
	}
}

/// One RNNoise state per channel, fed a frame at a time.
struct SuppressStage {
	channels: usize,
	states: Vec<Box<DenoiseState<'static>>>,
	/// Each channel's partial input frame.
	input: Vec<[f32; FRAME]>,
	output: [f32; FRAME],
	/// Frames in `input`.
	filled: usize,
	/// Interleaved denoised samples waiting to go out, starting with one frame of silence.
	pending: VecDeque<f32>,
}

impl Stage for SuppressStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		for frame in block.chunks_exact_mut(self.channels) {
			for (channel, sample) in frame.iter().enumerate() {
				self.input[channel][self.filled] = sample * SCALE;
			}
			self.filled += 1;
			if self.filled == FRAME {
				self.filled = 0;
				let start = self.pending.len();
				self.pending.resize(start + FRAME * self.channels, 0.0);
				for (channel, state) in self.states.iter_mut().enumerate() {
					state.process_frame(&mut self.output, &self.input[channel]);
					for (index, sample) in self.output.iter().enumerate() {
						self.pending[start + index * self.channels + channel] = sample / SCALE;
					}
				}
			}
			// One frame of silence went in first, so a frame is always waiting.
			for sample in frame {
				*sample = self.pending.pop_front().unwrap_or(0.0);
			}
		}
	}

	fn latency(&self) -> usize {
		// A frame waits to fill, and RNNoise's overlapping windows hold another.
		2 * FRAME
	}

	fn update(&mut self, filter: &Filter, _reporter: &Reporter) -> bool {
		matches!(filter, Filter::Suppress(_))
	}
}
