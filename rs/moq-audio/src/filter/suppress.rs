//! Noise suppression: WebRTC's suppressor, then RNNoise, at 48 kHz.

use std::collections::VecDeque;

use nnnoiseless::DenoiseState;
use sonora::config::{MaxProcessingRate, NoiseSuppression, NoiseSuppressionLevel, Pipeline};
use sonora::{AudioProcessing, StreamConfig};

use super::{Filter, Reporter, Stage};
use crate::Error;
use crate::resample::Resampler;

/// The only rate RNNoise's model was trained at, so both suppressors run here.
const RATE: u32 = 48_000;

/// Both suppressors work in 10 ms frames.
const FRAME: usize = DenoiseState::FRAME_SIZE;

/// RNNoise expects 16-bit sample values in its `f32`s.
const SCALE: f32 = 32_768.0;

/// Frames at 48 kHz between a sample entering the suppressors and leaving them,
/// about 10 ms each: RNNoise's overlapping windows, and WebRTC's band split and
/// overlap-add. Measured by cross-correlation in `delay_matches_its_latency`.
const DELAY: usize = 963;

/// Removes background noise, such as fans, hum, hiss, and traffic.
///
/// Runs WebRTC's statistical suppressor, which takes steady noise like a
/// preamp's hiss down by about 21 dB, then RNNoise's neural network, which
/// takes the rumble of a fan or a road down by 40 and cleans what is left from
/// under speech. Both run at 48 kHz: a source at another rate is resampled on
/// the way in and back on the way out. Delays the source by 20 ms; a source
/// whose blocks are not 10 ms at 48 kHz waits up to another block and 20 ms
/// more while its first blocks arrive. Clips at full scale.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Suppress {}

impl Suppress {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> Result<Box<dyn Stage>, Error> {
		let convert = match sample_rate {
			RATE => None,
			_ => Some(Convert {
				// The source's 10 ms block in, and the suppressors' 10 ms frame back.
				up: Resampler::new(sample_rate, RATE, channels as u32, (sample_rate as usize / 100).max(1))?,
				down: Resampler::new(RATE, sample_rate, channels as u32, FRAME)?,
			}),
		};
		let config = sonora::Config {
			pipeline: Pipeline {
				// The default 32 kHz would band-limit the source to 16 kHz.
				maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
				..Default::default()
			},
			noise_suppression: Some(NoiseSuppression {
				// The strongest level, about 21 dB; RNNoise behind it takes what it leaves.
				level: NoiseSuppressionLevel::VeryHigh,
				..Default::default()
			}),
			..Default::default()
		};
		let denoise = (0..channels)
			.map(|_| Denoise {
				webrtc: AudioProcessing::builder()
					.config(config.clone())
					.capture_config(StreamConfig::new(RATE, 1))
					.build(),
				rnnoise: DenoiseState::new(),
			})
			.collect();
		let algorithmic = (DELAY as f64 * f64::from(sample_rate) / f64::from(RATE)).round() as usize;
		Ok(Box::new(SuppressStage {
			channels,
			denoise,
			convert,
			algorithmic,
			held: 0,
			input: Vec::new(),
			processed: Vec::new(),
			frame: [0.0; FRAME],
			middle: [0.0; FRAME],
			output: [0.0; FRAME],
			pending: VecDeque::new(),
		}))
	}
}

/// One channel's suppressors.
struct Denoise {
	webrtc: AudioProcessing,
	rnnoise: Box<DenoiseState<'static>>,
}

/// Converters between a source's rate and the suppressors' 48 kHz.
struct Convert {
	up: Resampler,
	down: Resampler,
}

impl Convert {
	fn convert(resampler: &mut Resampler, samples: &[f32]) -> Vec<f32> {
		// The resampler errs only on misaligned input or a frame count past u64.
		resampler
			.process(samples, moq_net::Timestamp::ZERO)
			.expect("whole frames always resample")
	}
}

struct SuppressStage {
	channels: usize,
	denoise: Vec<Denoise>,
	convert: Option<Convert>,
	/// The suppressors' own delay, in source frames.
	algorithmic: usize,
	/// Source frames held back because the suppressors had not yet produced them.
	/// Grows only while the first blocks arrive, and never shrinks.
	held: usize,
	/// Interleaved 48 kHz samples waiting to fill a frame.
	input: Vec<f32>,
	/// Interleaved 48 kHz samples suppressed this block.
	processed: Vec<f32>,
	frame: [f32; FRAME],
	middle: [f32; FRAME],
	output: [f32; FRAME],
	/// Interleaved suppressed samples at the source's rate, waiting to go out.
	pending: VecDeque<f32>,
}

impl SuppressStage {
	/// Suppress every whole frame in `input` into `processed`.
	fn suppress(&mut self) {
		let channels = self.channels;
		let whole = self.input.len() / (FRAME * channels) * FRAME * channels;
		self.processed.clear();
		self.processed.resize(whole, 0.0);
		for (input, processed) in self.input[..whole]
			.chunks_exact(FRAME * channels)
			.zip(self.processed.chunks_exact_mut(FRAME * channels))
		{
			for (channel, denoise) in self.denoise.iter_mut().enumerate() {
				for (index, sample) in self.frame.iter_mut().enumerate() {
					*sample = input[index * channels + channel];
				}
				denoise
					.webrtc
					.process_capture_f32(&[&self.frame], &mut [&mut self.middle])
					.expect("a 48 kHz mono frame is the configured format");
				self.middle.iter_mut().for_each(|sample| *sample *= SCALE);
				denoise.rnnoise.process_frame(&mut self.output, &self.middle);
				for (index, sample) in self.output.iter().enumerate() {
					processed[index * channels + channel] = sample / SCALE;
				}
			}
		}
		self.input.drain(..whole);
	}
}

impl Stage for SuppressStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		match &mut self.convert {
			Some(convert) => {
				let up = Convert::convert(&mut convert.up, block);
				self.input.extend_from_slice(&up);
			}
			None => self.input.extend_from_slice(block),
		}
		self.suppress();
		match &mut self.convert {
			Some(convert) => self
				.pending
				.extend(Convert::convert(&mut convert.down, &self.processed)),
			None => self.pending.extend(self.processed.iter()),
		}
		// Hold back what the suppressors have not produced yet rather than invent it.
		let ready = block.len().min(self.pending.len());
		self.held += (block.len() - ready) / self.channels;
		block.truncate(ready);
		for (sample, suppressed) in block.iter_mut().zip(self.pending.drain(..ready)) {
			*sample = suppressed;
		}
	}

	fn latency(&self) -> usize {
		self.algorithmic + self.held
	}

	fn update(&mut self, filter: &Filter, _reporter: &Reporter, _kept: bool) -> bool {
		matches!(filter, Filter::Suppress(_))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A voice-like test signal at `rate`: a 140 Hz buzz with vibrato, spoken in
	/// syllables four times a second.
	fn voice(rate: u32, frames: usize) -> Vec<f32> {
		let mut phase = 0.0f64;
		(0..frames)
			.map(|frame| {
				let t = frame as f64 / f64::from(rate);
				phase += (140.0 + 10.0 * (t * 5.0 * std::f64::consts::TAU).sin()) / f64::from(rate);
				let buzz: f64 = (1..30)
					.map(|harmonic| (phase * harmonic as f64 * std::f64::consts::TAU).sin() / harmonic as f64)
					.sum();
				let syllable = (t * 4.0 * std::f64::consts::PI).sin().max(0.0);
				(0.1 * buzz * syllable) as f32
			})
			.collect()
	}

	/// The lag, in frames up to `max`, where `output` best matches `input`.
	fn lag(input: &[f32], output: &[f32], max: usize) -> usize {
		(0..max)
			.map(|lag| {
				let score: f64 = output[lag..]
					.iter()
					.zip(input)
					.map(|(o, i)| f64::from(*o) * f64::from(*i))
					.sum();
				(lag, score)
			})
			.max_by(|a, b| a.1.total_cmp(&b.1))
			.unwrap()
			.0
	}

	/// The reported latency is where the suppressed voice lines up with the
	/// input, at 48 kHz and resampled, in 10 ms blocks and odd ones; every frame
	/// comes out or is counted as held, and the hold stays within a block and
	/// two frames, past rounding once the first half second is in.
	#[test]
	fn delay_matches_its_latency() {
		let cases = [
			(48_000u32, 1usize, 480usize),
			(48_000, 1, 256),
			(44_100, 2, 441),
			(44_100, 2, 256),
			(16_000, 1, 160),
			(96_000, 1, 256),
		];
		for (rate, channels, block) in cases {
			let case = format!("{rate} Hz, {channels} channels, {block}-frame blocks");
			let mut stage = Suppress::default().build(rate, channels).unwrap();
			let algorithmic = stage.latency();
			let voice = voice(rate, rate as usize);
			let input: Vec<f32> = voice
				.iter()
				.flat_map(|sample| std::iter::repeat_n(*sample, channels))
				.collect();
			let mut output = Vec::new();
			let mut halfway = 0;
			for chunk in input.chunks(block * channels) {
				let mut chunk = chunk.to_vec();
				stage.process(&mut chunk);
				output.extend(chunk);
				if output.len() < input.len() / 2 {
					halfway = stage.latency();
				}
			}
			let held = stage.latency() - algorithmic;
			assert_eq!(output.len() / channels + held, voice.len(), "{case}: frames lost");
			assert!(held <= block + rate as usize / 50, "{case}: held {held} frames");
			assert!(stage.latency() - halfway <= 1, "{case}: the hold kept growing");

			let output: Vec<f32> = output.iter().step_by(channels).copied().collect();
			// Judged over a quarter second after both suppressors settle, within
			// two 48 kHz frames.
			let half = voice.len() / 2;
			let found = lag(
				&voice[half..half + voice.len() / 4],
				&output[half..],
				rate as usize / 40,
			);
			let tolerance = (2 * rate as usize).div_ceil(RATE as usize);
			assert!(
				found.abs_diff(algorithmic) <= tolerance,
				"{case}: lines up at {found}, reports {algorithmic}"
			);
		}
	}
}
