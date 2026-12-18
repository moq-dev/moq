//! Level-driven filters: gate, compressor, limiter, and ducking.
//!
//! Every one of them detects on the loudest channel of each frame and applies
//! one gain to all channels, so a stereo image never shifts.

use std::collections::VecDeque;
use std::time::Duration;

use super::{Filter, Key, Reporter, Stage, amplitude, check_db, check_time};
use crate::Error;

/// The one-pole coefficient that covers about 63% of a step in `time`.
fn coefficient(time: Duration, sample_rate: u32) -> f32 {
	let samples = time.as_secs_f32() * sample_rate as f32;
	if samples < 1.0 { 0.0 } else { (-1.0 / samples).exp() }
}

/// How far a linear ramp moves per frame to cross `0.0..=1.0` in `time`.
fn step(time: Duration, sample_rate: u32) -> f32 {
	let samples = time.as_secs_f32() * sample_rate as f32;
	if samples < 1.0 { 1.0 } else { 1.0 / samples }
}

fn frames(time: Duration, sample_rate: u32) -> usize {
	(time.as_secs_f64() * f64::from(sample_rate)).round() as usize
}

/// The loudest sample of one frame.
fn peak(frame: &[f32]) -> f32 {
	frame.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
}

/// Silences a source while it is below a level, such as a microphone between sentences.
///
/// Opens once the level rises past [`open_db`](Self::open_db), and closes
/// [`hold`](Self::hold) after it last fell below [`close_db`](Self::close_db).
/// The gap between the two keeps a level hovering at the threshold from
/// chattering.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Gate {
	/// The level that opens the gate, in dBFS.
	pub open_db: f32,
	/// The level the gate closes below, in dBFS. At most [`open_db`](Self::open_db).
	pub close_db: f32,
	/// How long opening fades in.
	pub attack: Duration,
	/// How long the level must stay below [`close_db`](Self::close_db) before the gate closes.
	pub hold: Duration,
	/// How long closing fades out.
	pub release: Duration,
}

/// Tuned for speech into a desk microphone.
impl Default for Gate {
	fn default() -> Self {
		Self {
			open_db: -26.0,
			close_db: -32.0,
			attack: Duration::from_millis(25),
			hold: Duration::from_millis(200),
			release: Duration::from_millis(150),
		}
	}
}

/// How fast the gate's level detector falls after a peak.
///
/// Long enough to ride over the troughs of a low voice's waveform, short
/// enough that the hold, not the detector, decides when the gate closes.
pub(super) const GATE_DECAY: Duration = Duration::from_millis(20);

impl Gate {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("gate open level", self.open_db, -120.0..=0.0)?;
		check_db(
			"gate close level",
			self.close_db,
			-120.0..=self.open_db.clamp(-120.0, 0.0),
		)?;
		check_time("gate attack", self.attack)?;
		check_time("gate hold", self.hold)?;
		check_time("gate release", self.release)
	}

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

	fn update(&mut self, filter: &Filter, _reporter: &Reporter, _kept: bool) -> bool {
		let Filter::Gate(gate) = filter else { return false };
		if *gate != self.settings {
			self.apply(gate);
		}
		true
	}
}

/// Evens out a source by turning down what goes over a threshold.
///
/// Above [`threshold_db`](Self::threshold_db), every [`ratio`](Self::ratio) dB
/// in comes out as 1 dB. [`makeup_db`](Self::makeup_db) then raises the whole
/// source, which is how the chain fixes a quiet source's level.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Compressor {
	/// The level compression starts at, in dBFS.
	pub threshold_db: f32,
	/// dB in per dB out above the threshold, at least `1.0`.
	pub ratio: f32,
	/// How fast it turns down a level that crosses the threshold.
	pub attack: Duration,
	/// How fast it lets go once the level falls back.
	pub release: Duration,
	/// Gain added after compression, in dB.
	pub makeup_db: f32,
}

/// A gentle voice compressor.
impl Default for Compressor {
	fn default() -> Self {
		Self {
			threshold_db: -18.0,
			ratio: 4.0,
			attack: Duration::from_millis(6),
			release: Duration::from_millis(60),
			makeup_db: 0.0,
		}
	}
}

/// The most a compressor's makeup gain or a duck's depth may be.
const MAX_GAIN_DB: f32 = 60.0;

/// The steepest ratio, which already compresses like a limiter.
const MAX_RATIO: f32 = 100.0;

impl Compressor {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("compressor threshold", self.threshold_db, -120.0..=0.0)?;
		check_db("compressor makeup", self.makeup_db, -MAX_GAIN_DB..=MAX_GAIN_DB)?;
		if !(1.0..=MAX_RATIO).contains(&self.ratio) {
			return Err(Error::Unsupported(format!(
				"compressor ratio {} is outside 1..={MAX_RATIO}",
				self.ratio
			)));
		}
		check_time("compressor attack", self.attack)?;
		check_time("compressor release", self.release)
	}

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

	fn update(&mut self, filter: &Filter, _reporter: &Reporter, _kept: bool) -> bool {
		let Filter::Compressor(compressor) = filter else {
			return false;
		};
		if *compressor != self.settings {
			self.apply(compressor);
		}
		true
	}
}

/// Never lets a source past a ceiling.
///
/// Looks 5 ms ahead, so it turns down before a peak rather than clipping it:
/// no sample leaves above [`threshold_db`](Self::threshold_db), at the cost of
/// delaying the source by that much.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Limiter {
	/// The ceiling, in dBFS.
	pub threshold_db: f32,
	/// How fast the gain recovers after a peak.
	pub release: Duration,
}

/// Just under full scale, leaving room for an encoder's overshoot.
impl Default for Limiter {
	fn default() -> Self {
		Self {
			threshold_db: -1.0,
			release: Duration::from_millis(60),
		}
	}
}

/// How far ahead the limiter looks, which is also the delay it adds.
const LOOKAHEAD: Duration = Duration::from_millis(5);

impl Limiter {
	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("limiter threshold", self.threshold_db, -60.0..=0.0)?;
		check_time("limiter release", self.release)
	}

	pub(super) fn build(&self, sample_rate: u32, channels: usize) -> LimiterStage {
		let window = frames(LOOKAHEAD, sample_rate).max(1);
		LimiterStage {
			sample_rate,
			channels,
			settings: self.clone(),
			threshold: amplitude(self.threshold_db),
			release: coefficient(self.release, sample_rate),
			window,
			delay: std::iter::repeat_n(0.0, (window - 1) * channels).collect(),
			minimums: VecDeque::with_capacity(window),
			frame: 0,
			held: 1.0,
			recent: std::iter::repeat_n(1.0, window).collect(),
			sum: window as f64,
		}
	}
}

/// A lookahead limiter that cannot overshoot.
///
/// Each frame needs a gain of at most `threshold / peak`. The stage takes the
/// minimum of that need over the lookahead window, lets it recover at the
/// release rate, and then averages it over a window of the same length. Every
/// gain in the average that lands on a peak's frame was already no more than
/// the peak needs, so the average is too, and the gain glides down across the
/// window instead of stepping.
pub(super) struct LimiterStage {
	sample_rate: u32,
	channels: usize,
	settings: Limiter,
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

impl Stage for LimiterStage {
	fn process(&mut self, block: &mut Vec<f32>) {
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
			self.minimums.push_back((self.frame, need));
			while self.minimums.front().is_some_and(|&(at, _)| at + window <= self.frame) {
				self.minimums.pop_front();
			}
			let minimum = self.minimums.front().map_or(1.0, |&(_, gain)| gain);
			self.held = minimum.min(1.0 - (1.0 - self.held) * self.release);
			self.recent.push_back(self.held);
			self.sum += f64::from(self.held);
			self.sum -= f64::from(self.recent.pop_front().unwrap_or(1.0));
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

	fn latency(&self) -> usize {
		self.window - 1
	}

	fn update(&mut self, filter: &Filter, _reporter: &Reporter, _kept: bool) -> bool {
		let Filter::Limiter(limiter) = filter else { return false };
		self.threshold = amplitude(limiter.threshold_db);
		self.release = coefficient(limiter.release, self.sample_rate);
		self.settings = limiter.clone();
		true
	}
}

/// Turns a source down while another one is active, such as music under a microphone.
///
/// Listens to the other chain's [`Key`]: while its level is above
/// [`threshold_db`](Self::threshold_db), this source fades down by
/// [`depth_db`](Self::depth_db), and it fades back once the key falls quiet.
/// The key is the other chain's output, so put a [`Gate`] there to keep room
/// noise from ducking. A muted bus strip does not quiet a key: the chain runs
/// before the bus.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Duck {
	/// The chain to listen to.
	pub key: Key,
	/// The key level that counts as active, in dBFS.
	pub threshold_db: f32,
	/// How far this source goes down while the key is active, in dB.
	pub depth_db: f32,
	/// How fast it goes down.
	pub attack: Duration,
	/// How fast it comes back up.
	pub release: Duration,
}

impl Duck {
	/// Duck under `key` with settings for music under speech.
	pub fn new(key: Key) -> Self {
		Self {
			key,
			threshold_db: -40.0,
			depth_db: 15.0,
			attack: Duration::from_millis(50),
			release: Duration::from_millis(500),
		}
	}

	pub(super) fn validate(&self) -> Result<(), Error> {
		check_db("duck threshold", self.threshold_db, -120.0..=0.0)?;
		check_db("duck depth", self.depth_db, 0.0..=MAX_GAIN_DB)?;
		check_time("duck attack", self.attack)?;
		check_time("duck release", self.release)
	}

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

/// Ducks compare by settings and by which chain they listen to.
impl PartialEq for Duck {
	fn eq(&self, other: &Self) -> bool {
		self.key.is(&other.key)
			&& self.threshold_db == other.threshold_db
			&& self.depth_db == other.depth_db
			&& self.attack == other.attack
			&& self.release == other.release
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

	fn update(&mut self, filter: &Filter, _reporter: &Reporter, _kept: bool) -> bool {
		let Filter::Duck(duck) = filter else { return false };
		if *duck != self.settings {
			self.apply(duck);
		}
		true
	}
}
