//! Dynamics processing shared by the playback mixer and capture filters.

use std::collections::VecDeque;
use std::time::Duration;

/// The one-pole coefficient that covers about 63% of a step in `time`.
pub(crate) fn coefficient(time: Duration, sample_rate: u32) -> f32 {
	let samples = time.as_secs_f32() * sample_rate as f32;
	if samples < 1.0 { 0.0 } else { (-1.0 / samples).exp() }
}

pub(crate) fn frames(time: Duration, sample_rate: u32) -> usize {
	(time.as_secs_f64() * f64::from(sample_rate)).round() as usize
}

/// The loudest sample of one frame.
pub(crate) fn peak(frame: &[f32]) -> f32 {
	frame.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
}

#[cfg(feature = "playback")]
fn amplitude(db: f32) -> f32 {
	10f32.powf(db / 20.0)
}

/// The lookahead includes the current frame, so it delays audio by one frame less.
const LOOKAHEAD: Duration = Duration::from_millis(5);

#[cfg(feature = "playback")]
const LIMITER_THRESHOLD_DB: f32 = -1.0;
#[cfg(feature = "playback")]
const LIMITER_RELEASE: Duration = Duration::from_millis(60);

/// A lookahead limiter that cannot overshoot.
///
/// Each frame needs a gain of at most `threshold / peak`. The stage takes the
/// minimum of that need over the lookahead window, lets it recover at the
/// release rate, and then averages it over a window of the same length. Every
/// gain in the average that lands on a peak's frame was already no more than
/// the peak needs, so the average is too, and the gain glides down across the
/// window instead of stepping.
pub(crate) struct LimiterStage {
	sample_rate: u32,
	channels: usize,
	threshold: f32,
	release: f32,
	/// Lookahead in frames.
	window: usize,
	/// Interleaved samples waiting `window - 1` frames for their gain.
	delay: VecDeque<f32>,
	/// The ascending minima of the needed gain over the window, by frame.
	minimums: VecDeque<(u64, f32)>,
	frame: u64,
	/// The needed gain after release smoothing.
	held: f32,
	/// The last `window` held gains, and their sum.
	recent: VecDeque<f32>,
	sum: f64,
}

impl LimiterStage {
	#[cfg(feature = "playback")]
	pub(crate) fn playback(sample_rate: u32, channels: usize) -> Self {
		Self::new(sample_rate, channels, amplitude(LIMITER_THRESHOLD_DB), LIMITER_RELEASE)
	}

	pub(crate) fn new(sample_rate: u32, channels: usize, threshold: f32, release: Duration) -> Self {
		let window = frames(LOOKAHEAD, sample_rate).max(1);
		// One whole frame goes in before the oldest comes out, even at zero delay.
		let mut delay = VecDeque::with_capacity(window * channels);
		delay.resize((window - 1) * channels, 0.0);
		let mut stage = Self {
			sample_rate,
			channels,
			threshold,
			release: 0.0,
			window,
			delay,
			minimums: VecDeque::with_capacity(window),
			frame: 0,
			held: 1.0,
			recent: std::iter::repeat_n(1.0, window).collect(),
			sum: window as f64,
		};
		stage.configure(threshold, release);
		stage
	}

	pub(crate) fn configure(&mut self, threshold: f32, release: Duration) {
		self.threshold = threshold;
		self.release = coefficient(release, self.sample_rate);
	}

	/// Process interleaved frames in place without growing any queue.
	pub(crate) fn process(&mut self, block: &mut [f32]) {
		let window = self.window as u64;
		for frame in block.chunks_exact_mut(self.channels) {
			let peak = peak(frame);
			let need = if peak > self.threshold {
				self.threshold / peak
			} else {
				1.0
			};
			while self.minimums.back().is_some_and(|&(_, gain)| gain >= need) {
				self.minimums.pop_back();
			}
			while self.minimums.front().is_some_and(|&(at, _)| at + window <= self.frame) {
				self.minimums.pop_front();
			}
			self.minimums.push_back((self.frame, need));
			let minimum = self.minimums.front().map_or(1.0, |&(_, gain)| gain);
			self.held = minimum.min(1.0 - (1.0 - self.held) * self.release);
			self.sum += f64::from(self.held);
			self.sum -= f64::from(self.recent.pop_front().unwrap_or(1.0));
			self.recent.push_back(self.held);
			let gain = (self.sum / self.window as f64) as f32;
			self.frame += 1;

			self.delay.extend(frame.iter().copied());
			for sample in frame {
				let delayed = self.delay.pop_front().unwrap_or(0.0);
				// Rounding in the running sum is the only way past the ceiling.
				*sample = (delayed * gain).clamp(-self.threshold, self.threshold);
			}
		}
	}

	pub(crate) fn latency(&self) -> usize {
		self.window - 1
	}
}
