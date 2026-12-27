//! Level-driven filters: gate, compressor, limiter, and ducking.
//!
//! Every one of them detects on the loudest channel of each frame and applies
//! one gain to all channels, so a stereo image never shifts.

use std::time::Duration;

use super::{Compressor, Duck, Filter, Gate, Limiter, Stage, amplitude};
use crate::dynamics::{LimiterStage, coefficient, frames, peak};

/// How far a linear ramp moves per frame to cross `0.0..=1.0` in `time`.
fn step(time: Duration, sample_rate: u32) -> f32 {
	let samples = time.as_secs_f32() * sample_rate as f32;
	if samples < 1.0 { 1.0 } else { 1.0 / samples }
}

/// How fast the gate's level detector falls after a peak.
///
/// Long enough to ride over the troughs of a low voice's waveform, short
/// enough that the hold, not the detector, decides when the gate closes.
pub(super) const GATE_DECAY: Duration = Duration::from_millis(20);

impl Gate {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> GateStage {
		let mut stage = GateStage {
			sample_rate,
			channels,
			settings: self.clone(),
			open: 0.0,
			close: 0.0,
			attack: 0.0,
			release: 0.0,
			hold: 0,
			decay: coefficient(GATE_DECAY, sample_rate),
			envelope: 0.0,
			gain: 0.0,
			opened: false,
			held: 0,
		};
		stage.apply(self);
		stage
	}
}

pub(super) struct GateStage {
	sample_rate: u32,
	channels: usize,
	settings: Gate,
	open: f32,
	close: f32,
	attack: f32,
	release: f32,
	hold: usize,
	decay: f32,
	envelope: f32,
	gain: f32,
	opened: bool,
	/// Frames left before a gate below its close level shuts.
	held: usize,
}

impl GateStage {
	fn apply(&mut self, gate: &Gate) {
		self.open = amplitude(gate.open_db);
		self.close = amplitude(gate.close_db);
		self.attack = step(gate.attack, self.sample_rate);
		self.release = step(gate.release, self.sample_rate);
		self.hold = frames(gate.hold, self.sample_rate);
		self.settings = gate.clone();
	}
}

impl Stage for GateStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		for frame in block.chunks_exact_mut(self.channels) {
			self.envelope = peak(frame).max(self.envelope * self.decay);
			if self.envelope >= self.open || (self.opened && self.envelope >= self.close) {
				// The hold counts only time spent below the close level without a break.
				self.opened = true;
				self.held = self.hold;
			} else if self.opened {
				match self.held.checked_sub(1) {
					Some(held) => self.held = held,
					None => self.opened = false,
				}
			}
			self.gain = match self.opened {
				true => (self.gain + self.attack).min(1.0),
				false => (self.gain - self.release).max(0.0),
			};
			for sample in frame {
				*sample *= self.gain;
			}
		}
	}

	fn latency(&self) -> usize {
		0
	}

	fn update(&mut self, filter: &Filter) -> bool {
		let Filter::Gate(gate) = filter else { return false };
		if *gate != self.settings {
			self.apply(gate);
		}
		true
	}
}

impl Compressor {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> CompressorStage {
		let mut stage = CompressorStage {
			sample_rate,
			channels,
			settings: self.clone(),
			threshold: 0.0,
			slope: 0.0,
			attack: 0.0,
			release: 0.0,
			makeup: 0.0,
			reduction: 0.0,
		};
		stage.apply(self);
		stage
	}
}

pub(super) struct CompressorStage {
	sample_rate: u32,
	channels: usize,
	settings: Compressor,
	threshold: f32,
	/// The fraction of the overshoot taken off: `1 - 1/ratio`.
	slope: f32,
	attack: f32,
	release: f32,
	makeup: f32,
	/// The smoothed gain reduction, in dB.
	reduction: f32,
}

impl CompressorStage {
	fn apply(&mut self, compressor: &Compressor) {
		self.threshold = compressor.threshold_db;
		self.slope = 1.0 - 1.0 / compressor.ratio;
		self.attack = coefficient(compressor.attack, self.sample_rate);
		self.release = coefficient(compressor.release, self.sample_rate);
		self.makeup = compressor.makeup_db;
		self.settings = compressor.clone();
	}
}

impl Stage for CompressorStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		for frame in block.chunks_exact_mut(self.channels) {
			let level = 20.0 * peak(frame).max(1e-9).log10();
			let target = (level - self.threshold).max(0.0) * self.slope;
			let coefficient = if target > self.reduction {
				self.attack
			} else {
				self.release
			};
			self.reduction = target + (self.reduction - target) * coefficient;
			let gain = amplitude(self.makeup - self.reduction);
			for sample in frame {
				*sample *= gain;
			}
		}
	}

	fn latency(&self) -> usize {
		0
	}

	fn update(&mut self, filter: &Filter) -> bool {
		let Filter::Compressor(compressor) = filter else {
			return false;
		};
		if *compressor != self.settings {
			self.apply(compressor);
		}
		true
	}
}

impl Limiter {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> LimiterStage {
		LimiterStage::new(sample_rate, channels, amplitude(self.threshold_db), self.release)
	}
}

impl Stage for LimiterStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		LimiterStage::process(self, block);
	}

	fn latency(&self) -> usize {
		LimiterStage::latency(self)
	}

	fn update(&mut self, filter: &Filter) -> bool {
		let Filter::Limiter(limiter) = filter else { return false };
		self.configure(amplitude(limiter.threshold_db), limiter.release);
		true
	}
}

impl Duck {
	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> DuckStage {
		let mut stage = DuckStage {
			sample_rate,
			channels,
			settings: self.clone(),
			threshold: 0.0,
			depth: 0.0,
			attack: 0.0,
			release: 0.0,
			gain: 1.0,
		};
		stage.apply(self);
		stage
	}
}

pub(super) struct DuckStage {
	sample_rate: u32,
	channels: usize,
	settings: Duck,
	threshold: f32,
	depth: f32,
	attack: f32,
	release: f32,
	gain: f32,
}

impl DuckStage {
	fn apply(&mut self, duck: &Duck) {
		self.threshold = amplitude(duck.threshold_db);
		self.depth = amplitude(-duck.depth_db);
		self.attack = coefficient(duck.attack, self.sample_rate);
		self.release = coefficient(duck.release, self.sample_rate);
		self.settings = duck.clone();
	}
}

impl Stage for DuckStage {
	fn process(&mut self, block: &mut Vec<f32>) {
		// The key moves once per block of the other source, so read it once per block.
		let active = self.settings.key.level() >= self.threshold;
		let target = if active { self.depth } else { 1.0 };
		let coefficient = if target < self.gain { self.attack } else { self.release };
		for frame in block.chunks_exact_mut(self.channels) {
			self.gain = target + (self.gain - target) * coefficient;
			for sample in frame {
				*sample *= self.gain;
			}
		}
	}

	fn latency(&self) -> usize {
		0
	}

	fn update(&mut self, filter: &Filter) -> bool {
		let Filter::Duck(duck) = filter else { return false };
		if *duck != self.settings {
			self.apply(duck);
		}
		true
	}
}
