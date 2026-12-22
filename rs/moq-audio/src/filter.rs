//! Per-source audio processing before the program bus.
//!
//! A [`Chain`] is an ordered list of [`Filter`]s that one capture source runs
//! before its samples fan out, so a bus channel and the source's own encoded
//! track both carry the filtered sound. Change it at any time with [`Chain::set`].
//! Enable both `capture` and `filter` to attach it to a capture source.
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

#[cfg(any(test, feature = "capture"))]
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::Error;

mod config;
#[cfg(any(test, feature = "capture"))]
mod dynamics;
#[cfg(any(test, feature = "capture"))]
mod runner;
#[cfg(any(test, feature = "capture"))]
mod suppress;

pub use config::{Compressor, Duck, Gate, Limiter, Suppress};
#[cfg(any(test, feature = "capture"))]
pub(crate) use runner::Runner;
#[cfg(any(test, feature = "capture"))]
use runner::{Stage, amplitude};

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
}

impl Filter {
	fn validate(&self) -> Result<(), Error> {
		match self {
			Self::Suppress(_) => Ok(()),
			Self::Gate(gate) => gate.validate(),
			Self::Compressor(compressor) => compressor.validate(),
			Self::Limiter(limiter) => limiter.validate(),
			Self::Duck(duck) => duck.validate(),
		}
	}
}

/// The activity of one [`Chain`]'s output, which a [`Duck`] on another chain listens to.
///
/// Cheap to clone. Reads silent while its chain is not attached to a running source.
#[derive(Clone, Debug)]
pub struct Key {
	/// Peak amplitude of the chain's latest block, as [`f32::to_bits`].
	level: Arc<AtomicU32>,
}

impl Key {
	/// The peak amplitude of the latest block, on a linear `0.0..=1.0` scale.
	pub fn level(&self) -> f32 {
		f32::from_bits(self.level.load(Ordering::Relaxed))
	}

	fn is(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.level, &other.level)
	}
}

/// An ordered list of filters for one capture source.
///
/// Cheap to clone: clones configure and observe the same chain, so a UI can
/// hold one while capture runs another. Only one running source can use a
/// chain at a time; opening a second fails with [`Error::Busy`].
#[derive(Clone, Debug, Default)]
pub struct Chain {
	shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
	filters: Mutex<Vec<Filter>>,
	#[cfg(any(test, feature = "capture"))]
	generation: AtomicU64,
	#[cfg(any(test, feature = "capture"))]
	attached: AtomicBool,
	level: Arc<AtomicU32>,
}

impl Chain {
	/// The filters, in processing order, as last set.
	pub fn filters(&self) -> Vec<Filter> {
		self.shared.filters.lock().unwrap().clone()
	}

	/// Replace the filters, in processing order.
	///
	/// A filter whose kind stays at the same position keeps its state. Any other
	/// filter is rebuilt, and audio held by the replaced filters is reported as a gap.
	/// Invalid settings are refused and leave the chain unchanged.
	pub fn set(&self, filters: Vec<Filter>) -> Result<(), Error> {
		for filter in &filters {
			filter.validate()?;
			if let Filter::Duck(duck) = filter
				&& Arc::ptr_eq(&duck.key.level, &self.shared.level)
			{
				return Err(Error::Unsupported("a chain cannot duck under its own key".into()));
			}
		}

		let mut current = self.shared.filters.lock().unwrap();
		*current = filters;
		// Publish under the lock so the source can read a matching generation and filter list.
		#[cfg(any(test, feature = "capture"))]
		self.shared.generation.fetch_add(1, Ordering::Release);
		Ok(())
	}

	/// This chain's output activity, for a [`Duck`] on another chain.
	pub fn key(&self) -> Key {
		Key {
			level: self.shared.level.clone(),
		}
	}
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
