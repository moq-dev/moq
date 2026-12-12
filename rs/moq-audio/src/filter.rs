//! Per-source audio processing before the program bus.
//!
//! A [`Chain`] is an ordered list of [`Filter`]s that one capture source runs
//! before its samples fan out, so a bus channel and the source's own encoded
//! track both carry the filtered sound. Hand it to `capture::Config::filters`
//! (with the `capture` feature) and change it at any time with [`Chain::set`]:
//! a filter whose kind stays at the same place in the list keeps its state and
//! takes the new settings, so dragging a threshold does not reset anything.
//!
//! The chain has no gain or mute of its own: those stay in the bus
//! `bus::Strip`, after the split, and a [`Compressor`]'s makeup gain covers a
//! level fix the chain itself should make.
//!
//! ```
//! use moq_audio::filter::{Chain, Compressor, Duck, Filter, Gate, Limiter, Suppress};
//!
//! // The microphone: quiet the room, then even out and cap the voice.
//! let mic = Chain::default();
//! mic.set(vec![
//!     Filter::Suppress(Suppress::default()),
//!     Filter::Gate(Gate::default()),
//!     Filter::Compressor(Compressor::default()),
//!     Filter::Limiter(Limiter::default()),
//! ])?;
//!
//! // Music ducks under the microphone whenever someone speaks.
//! let music = Chain::default();
//! music.set(vec![Filter::Duck(Duck::new(mic.key()))])?;
//! # Ok::<(), moq_audio::Error>(())
//! ```
//!
//! Third-party CLAP and VST3 plugins load through [`Plugin`], each in its own
//! host process so that a plugin that crashes or hangs costs only its filter.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::task::Poll;
use std::time::Duration;

use moq_net::clock::Instant;

use crate::Error;
use crate::encode::Input;

mod dynamics;
pub mod plugin;
mod suppress;

pub use dynamics::{Compressor, Duck, Gate, Limiter};
pub use plugin::Plugin;
pub use suppress::Suppress;

/// The longest attack, hold, or release any filter accepts.
pub const MAX_TIME: Duration = Duration::from_secs(10);

/// One processing step in a [`Chain`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Filter {
	/// Remove background noise with WebRTC's suppressor and a neural network.
	Suppress(Suppress),
	/// Silence the source while it is below a level.
	Gate(Gate),
	/// Even out the level by turning down what goes over a threshold.
	Compressor(Compressor),
	/// Never let the level past a ceiling.
	Limiter(Limiter),
	/// Turn this source down while another one is active.
	Duck(Duck),
	/// A third-party CLAP or VST3 plugin, hosted in its own process.
	Plugin(Plugin),
}

impl Filter {
	fn validate(&self) -> Result<(), Error> {
		match self {
			Self::Suppress(_) | Self::Plugin(_) => Ok(()),
			Self::Gate(gate) => gate.validate(),
			Self::Compressor(compressor) => compressor.validate(),
			Self::Limiter(limiter) => limiter.validate(),
			Self::Duck(duck) => duck.validate(),
		}
	}
}

/// How one filter in a [`Chain`] is doing, in the same order as its filters.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
	/// The chain is not attached to a running source.
	Idle,
	/// The filter is starting, such as a plugin whose host process is loading
	/// it, and audio passes it unfiltered until it is ready.
	Loading,
	/// The filter is processing audio.
	Running,
	/// The filter could not load or stopped working, and audio now passes it unfiltered.
	///
	/// A plugin that crashed, hung, or kept missing its deadline lands here, as
	/// does a filter the source's format does not support. Setting the chain
	/// with different settings for that filter retries it.
	Failed(String),
}

/// The activity of one [`Chain`]'s output, which a [`Duck`] on another chain listens to.
///
/// Cheap to clone. Reads silent while its chain is not attached to a running source.
#[derive(Clone, Debug)]
pub struct Key {
	shared: Arc<KeyState>,
}

#[derive(Debug, Default)]
struct KeyState {
	/// Peak amplitude of the chain's latest block, as [`f32::to_bits`].
	level: AtomicU32,
}

impl Key {
	/// The peak amplitude of the latest block, on a linear `0.0..=1.0` scale.
	pub fn level(&self) -> f32 {
		f32::from_bits(self.shared.level.load(Ordering::Relaxed))
	}

	fn set(&self, level: f32) {
		self.shared.level.store(level.to_bits(), Ordering::Relaxed);
	}

	fn is(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.shared, &other.shared)
	}
}

/// An ordered list of filters for one capture source.
///
/// Cheap to clone: clones configure and observe the same chain, so a UI can
/// hold one while capture runs another. Only one running source can use a
/// chain at a time; opening a second fails with [`Error::Busy`].
#[derive(Clone, Debug)]
pub struct Chain {
	shared: Arc<Shared>,
	/// The status revision [`changed`](Self::changed) last returned.
	observed: u64,
}

#[derive(Debug)]
struct Shared {
	state: kio::Producer<State>,
	/// Mirrors [`State::generation`] so the audio path checks it without locking.
	generation: AtomicU64,
	attached: AtomicBool,
	key: Key,
}

#[derive(Debug, Default)]
struct State {
	filters: Vec<Filter>,
	/// Bumped by every [`Chain::set`].
	generation: u64,
	status: Vec<Status>,
	/// Bumped by every status change.
	revision: u64,
}

impl Default for Chain {
	fn default() -> Self {
		Self {
			shared: Arc::new(Shared {
				state: kio::Producer::new(State::default()),
				generation: AtomicU64::new(0),
				attached: AtomicBool::new(false),
				key: Key { shared: Arc::default() },
			}),
			observed: 0,
		}
	}
}

impl Chain {
	/// Replace the filters, in processing order.
	///
	/// A filter whose kind is unchanged at the same position keeps its state;
	/// any other is rebuilt, and audio that the replaced filters were holding
	/// is lost, which the source reports as a gap. Invalid settings are
	/// refused and leave the chain as it was. A plugin that cannot load is not
	/// an error here: it shows as [`Status::Failed`] and passes audio through.
	pub fn set(&self, filters: Vec<Filter>) -> Result<(), Error> {
		for filter in &filters {
			filter.validate()?;
			if let Filter::Duck(duck) = filter
				&& duck.key.is(&self.shared.key)
			{
				return Err(Error::Unsupported("a chain cannot duck under its own key".into()));
			}
		}
		let Ok(mut state) = self.shared.state.write() else {
			unreachable!("a chain holds its own state open");
		};
		// The running source reports what each filter does once it picks this up.
		let status = match self.shared.attached.load(Ordering::Acquire) {
			true => Status::Loading,
			false => Status::Idle,
		};
		state.status = vec![status; filters.len()];
		state.filters = filters;
		state.generation += 1;
		state.revision += 1;
		self.shared.generation.store(state.generation, Ordering::Release);
		Ok(())
	}

	/// The filters, in processing order.
	pub fn filters(&self) -> Vec<Filter> {
		self.shared.state.read().filters.clone()
	}

	/// Each filter's status, in the same order as [`filters`](Self::filters).
	pub fn status(&self) -> Vec<Status> {
		self.shared.state.read().status.clone()
	}

	/// This chain's output activity, for a [`Duck`] on another chain.
	pub fn key(&self) -> Key {
		self.shared.key.clone()
	}

	/// Wait until any filter's status changes, then return every status.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Vec<Status>> {
		let observed = self.observed;
		let result = std::task::ready!(self.shared.state.poll_ref(waiter, |state| {
			if state.revision == observed {
				return Poll::Pending;
			}
			Poll::Ready((state.revision, state.status.clone()))
		}));
		let Ok((revision, status)) = result else {
			unreachable!("a chain holds its own state open");
		};
		self.observed = revision;
		Poll::Ready(status)
	}

	/// Start running this chain on one source's samples.
	///
	/// Fails with [`Error::Busy`] while another source is attached.
	pub(crate) fn attach(&self, input: &Input) -> Result<Runner, Error> {
		if self.shared.attached.swap(true, Ordering::AcqRel) {
			return Err(Error::Busy("a filter chain runs on one source at a time".into()));
		}
		let mut runner = Runner {
			shared: self.shared.clone(),
			sample_rate: input.sample_rate,
			channels: input.layout.channels() as usize,
			generation: None,
			stages: Vec::new(),
			scratch: Vec::new(),
			discard: 0,
		};
		runner.refresh();
		Ok(runner)
	}
}

/// Updates one filter's [`Status`], unless the chain has since been set again.
#[derive(Clone)]
pub(crate) struct Reporter {
	shared: Arc<Shared>,
	generation: u64,
	index: usize,
}

impl Reporter {
	pub(crate) fn set(&self, status: Status) {
		let Ok(mut state) = self.shared.state.write() else {
			return;
		};
		if state.generation != self.generation || state.status.get(self.index) == Some(&status) {
			return;
		}
		let Some(slot) = state.status.get_mut(self.index) else {
			return;
		};
		*slot = status;
		state.revision += 1;
	}
}

impl std::fmt::Debug for Reporter {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Reporter")
			.field("generation", &self.generation)
			.field("index", &self.index)
			.finish()
	}
}

/// One filter running on a source's samples.
/// `Any` lets a test reach a stage's own state through a [`Runner`].
pub(crate) trait Stage: Send + std::any::Any {
	/// Process interleaved frames in place.
	///
	/// Only a stage whose delay grows may shorten the block: it holds back
	/// what it emits less, and never drops or invents a sample.
	fn process(&mut self, block: &mut Vec<f32>);

	/// Frames between a sample entering this stage and leaving it.
	fn latency(&self) -> usize;

	/// Take new settings for the same kind of filter, keeping the state, and
	/// report through `reporter` from now on.
	///
	/// Returns false when the filter must be rebuilt instead.
	fn update(&mut self, filter: &Filter, reporter: &Reporter) -> bool;

	/// How the stage is doing. Only a plugin changes this on its own, through its reporter.
	fn status(&self) -> Status {
		Status::Running
	}
}

/// A [`Chain`] attached to one source: processes its blocks in order.
pub(crate) struct Runner {
	shared: Arc<Shared>,
	sample_rate: u32,
	channels: usize,
	/// The generation the stages were built for, or `None` before the first build.
	generation: Option<u64>,
	stages: Vec<Box<dyn Stage>>,
	scratch: Vec<f32>,
	/// Frames still to drop from the output: what the stages held from before a gap.
	discard: usize,
}

/// One processed block.
pub(crate) struct Processed<'a> {
	/// Interleaved samples, possibly fewer than went in (see [`Stage::process`]).
	pub data: &'a [f32],
	/// When the first sample of `data` was captured.
	pub captured: Instant,
	/// The chain was rebuilt, so `data` is not contiguous with the previous block.
	pub restarted: bool,
}

impl Runner {
	/// The source lost samples before the next block. What the stages hold from
	/// before the loss is dropped rather than stamped as if captured after it.
	pub(crate) fn gap(&mut self) {
		// Everything the stages hold now predates the gap, including any earlier discard.
		self.discard = self.stages.iter().map(|stage| stage.latency()).sum();
	}

	/// Run one block of interleaved samples captured at `captured` through the chain.
	pub(crate) fn process<'a>(&'a mut self, input: &'a [f32], captured: Instant) -> Processed<'a> {
		let restarted = self.refresh();
		if self.stages.is_empty() {
			self.shared.key.set(peak(input));
			return Processed {
				data: input,
				captured,
				restarted,
			};
		}
		let latency = self.stages.iter().map(|stage| stage.latency()).sum::<usize>();
		self.scratch.clear();
		self.scratch.extend_from_slice(input);
		for stage in &mut self.stages {
			// A stage still filling its delay may emit nothing, which the next has no use for.
			if self.scratch.is_empty() {
				break;
			}
			stage.process(&mut self.scratch);
		}
		let dropped = self.discard.min(self.scratch.len() / self.channels);
		self.scratch.drain(..dropped * self.channels);
		self.discard -= dropped;
		self.shared.key.set(peak(&self.scratch));
		let held = Duration::from_secs_f64((latency - dropped) as f64 / f64::from(self.sample_rate));
		Processed {
			data: &self.scratch,
			captured: captured.saturating_sub(held),
			restarted,
		}
	}

	/// Follow the latest [`Chain::set`]. Returns whether audio held by a stage was lost.
	fn refresh(&mut self) -> bool {
		let generation = self.shared.generation.load(Ordering::Acquire);
		if self.generation == Some(generation) {
			return false;
		}
		let (filters, generation) = {
			let state = self.shared.state.read();
			(state.filters.clone(), state.generation)
		};
		let mut stages = std::mem::take(&mut self.stages).into_iter();
		// Delay that replaced and new stages hold or start with, which breaks continuity.
		let mut lost = 0;
		// Delay the kept stages still hold.
		let mut kept_latency = 0;
		for (index, filter) in filters.iter().enumerate() {
			let reporter = Reporter {
				shared: self.shared.clone(),
				generation,
				index,
			};
			let kept = stages.next().and_then(|mut stage| {
				if stage.update(filter, &reporter) {
					return Some(stage);
				}
				lost += stage.latency();
				None
			});
			let stage = match kept {
				Some(stage) => {
					kept_latency += stage.latency();
					stage
				}
				None => {
					let stage = self.build(filter, reporter);
					lost += stage.latency();
					stage
				}
			};
			self.stages.push(stage);
		}
		lost += stages.map(|stage| stage.latency()).sum::<usize>();
		// What is left of a gap's discard is at most what the kept stages hold.
		self.discard = self.discard.min(kept_latency);
		if let Ok(mut state) = self.shared.state.write()
			&& state.generation == generation
		{
			state.status = self.stages.iter().map(|stage| stage.status()).collect();
			state.revision += 1;
		}
		let first = self.generation.is_none();
		self.generation = Some(generation);
		!first && lost > 0
	}

	fn build(&self, filter: &Filter, reporter: Reporter) -> Box<dyn Stage> {
		let built: Result<Box<dyn Stage>, Error> = match filter {
			Filter::Suppress(suppress) => suppress.build(self.sample_rate, self.channels),
			Filter::Gate(gate) => Ok(Box::new(gate.build(self.sample_rate, self.channels))),
			Filter::Compressor(compressor) => Ok(Box::new(compressor.build(self.sample_rate, self.channels))),
			Filter::Limiter(limiter) => Ok(Box::new(limiter.build(self.sample_rate, self.channels))),
			Filter::Duck(duck) => Ok(Box::new(duck.build(self.sample_rate, self.channels))),
			Filter::Plugin(plugin) => Ok(Box::new(plugin.build(self.sample_rate, self.channels, reporter))),
		};
		built.unwrap_or_else(|error| {
			Box::new(Bypass {
				filter: filter.clone(),
				error: error.to_string(),
			})
		})
	}
}

impl Drop for Runner {
	fn drop(&mut self) {
		// Stop the stages (and any plugin hosts) before another source may attach.
		self.stages.clear();
		self.shared.key.set(0.0);
		let mut state = self.shared.state.write().ok();
		if let Some(state) = state.as_mut() {
			state.status.fill(Status::Idle);
			state.revision += 1;
		}
		// Under the lock `Chain::set` reads it with, so a set racing this drop
		// never marks the filters loading with no source to finish them.
		self.shared.attached.store(false, Ordering::Release);
		drop(state);
	}
}

/// A filter that failed to build, which passes audio through until the chain is set again.
struct Bypass {
	filter: Filter,
	error: String,
}

impl Stage for Bypass {
	fn process(&mut self, _block: &mut Vec<f32>) {}

	fn latency(&self) -> usize {
		0
	}

	fn update(&mut self, filter: &Filter, _reporter: &Reporter) -> bool {
		// The same settings would fail the same way, so only a change retries.
		*filter == self.filter
	}

	fn status(&self) -> Status {
		Status::Failed(self.error.clone())
	}
}

/// The largest absolute sample.
fn peak(samples: &[f32]) -> f32 {
	samples
		.iter()
		.fold(0.0f32, |peak, sample| peak.max(sample.abs()))
		.min(1.0)
}

/// Decibels relative to full scale, as a linear amplitude.
fn amplitude(db: f32) -> f32 {
	10f32.powf(db / 20.0)
}

/// Check a setting in dB is a finite number within `range`.
fn check_db(name: &str, value: f32, range: std::ops::RangeInclusive<f32>) -> Result<(), Error> {
	if value.is_finite() && range.contains(&value) {
		Ok(())
	} else {
		Err(Error::Unsupported(format!(
			"{name} of {value} dB is outside {}..={} dB",
			range.start(),
			range.end()
		)))
	}
}

/// Check a time setting is at most [`MAX_TIME`].
fn check_time(name: &str, value: Duration) -> Result<(), Error> {
	if value <= MAX_TIME {
		Ok(())
	} else {
		Err(Error::Unsupported(format!(
			"{name} of {value:?} is longer than {MAX_TIME:?}"
		)))
	}
}

#[cfg(test)]
mod tests;
