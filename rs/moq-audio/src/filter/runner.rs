use super::{Chain, Error, Filter, Shared};
use crate::encode::Input;
use moq_net::clock::Instant;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

impl Shared {
	fn set_level(&self, level: f32) {
		self.level.store(level.to_bits(), Ordering::Relaxed);
	}
}

impl Chain {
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

/// One filter running on a source's samples.
pub(super) trait Stage: Send {
	/// Process interleaved frames in place.
	///
	/// Only a stage whose delay grows may shorten the block: it holds back
	/// what it emits less, and never drops or invents a sample.
	fn process(&mut self, block: &mut Vec<f32>);

	/// Frames between a sample entering this stage and leaving it.
	fn latency(&self) -> usize;

	/// Take new settings for the same kind of filter, keeping its state.
	///
	/// Returns false when the filter must be rebuilt instead.
	fn update(&mut self, filter: &Filter) -> bool;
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
			self.shared.set_level(peak(input));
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
		self.shared.set_level(peak(&self.scratch));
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
		// Read the filters and generation together so a concurrent set is handled on the next refresh.
		let (filters, generation) = {
			let filters = self.shared.filters.lock().unwrap();
			(filters.clone(), self.shared.generation.load(Ordering::Relaxed))
		};
		let mut stages = std::mem::take(&mut self.stages).into_iter();
		// Delay that replaced and new stages hold or start with, which breaks continuity.
		let mut lost = 0;
		// Delay the kept stages still hold.
		let mut kept_latency = 0;
		for filter in &filters {
			let kept = stages.next().and_then(|mut stage| {
				if stage.update(filter) {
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
					let stage = self.build(filter);
					lost += stage.latency();
					stage
				}
			};
			self.stages.push(stage);
		}
		lost += stages.map(|stage| stage.latency()).sum::<usize>();
		// What is left of a gap's discard is at most what the kept stages hold.
		self.discard = self.discard.min(kept_latency);
		let first = self.generation.is_none();
		self.generation = Some(generation);
		!first && lost > 0
	}

	fn build(&self, filter: &Filter) -> Box<dyn Stage> {
		let built: Result<Box<dyn Stage>, Error> = match filter {
			Filter::Suppress(suppress) => suppress.build(self.sample_rate, self.channels),
			Filter::Gate(gate) => Ok(Box::new(gate.build(self.sample_rate, self.channels))),
			Filter::Compressor(compressor) => Ok(Box::new(compressor.build(self.sample_rate, self.channels))),
			Filter::Limiter(limiter) => Ok(Box::new(limiter.build(self.sample_rate, self.channels))),
			Filter::Duck(duck) => Ok(Box::new(duck.build(self.sample_rate, self.channels))),
		};
		built.unwrap_or_else(|error| {
			tracing::error!(%error, "bypassing unsupported audio filter");
			Box::new(Bypass { filter: filter.clone() })
		})
	}
}

impl Drop for Runner {
	fn drop(&mut self) {
		// Stop the stages before another source may attach.
		self.stages.clear();
		self.shared.set_level(0.0);
		self.shared.attached.store(false, Ordering::Release);
	}
}

/// A filter that failed to build, which passes audio through until the chain is set again.
struct Bypass {
	filter: Filter,
}

impl Stage for Bypass {
	fn process(&mut self, _block: &mut Vec<f32>) {}

	fn latency(&self) -> usize {
		0
	}

	fn update(&mut self, filter: &Filter) -> bool {
		// The same settings would fail the same way, so only a change retries.
		*filter == self.filter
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
pub(super) fn amplitude(db: f32) -> f32 {
	10f32.powf(db / 20.0)
}
