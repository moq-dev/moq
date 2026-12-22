//! Idle hardware decoders kept for streams to reuse.
//!
//! Creating a hardware decoder is driver work that the GPU serializes across every
//! process using it, so streams starting together queue for their decoders one at a
//! time. A [`Pool`] holds decoders created ahead of time
//! ([`Pool::prewarm`]) and decoders whose stream closed, and
//! hands one to the next stream of the same codec that fits, reconfigured to its picture
//! instead of created.
//!
//! An idle decoder holds its picture buffers in GPU memory and no decode engine time.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};

use super::{Backend, Codec, Config};
use crate::{Error, Size};

/// How many idle decoders a [`Pool`] keeps, and how large a picture they serve.
///
/// Every decoder that joins the pool holds 20 surfaces of [`max_picture`](Self::max_picture)
/// while it decodes too, whatever its stream's size: over 60 MB at 1920x1088, where a 360p
/// stream alone needs about 3 MB.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PoolConfig {
	/// Idle decoders kept at most, across codecs. One closing past this replaces the one
	/// idle longest.
	pub max_idle: NonZeroUsize,
	/// The largest coded picture a pooled decoder serves, by width and height alike: 1920x1088
	/// leaves out a portrait 1080x1920 stream, which 1920x1920 takes. A stream past it, or any
	/// stream when the device cannot decode this size, creates and destroys its own decoder.
	pub max_picture: Size,
}

impl PoolConfig {
	/// Keep up to `max_idle` decoders for pictures up to 1920x1088.
	pub fn new(max_idle: NonZeroUsize) -> Self {
		Self {
			max_idle,
			max_picture: Size::new(1920, 1088),
		}
	}
}

/// Idle hardware decoders shared by every clone, for [`Config::pool`](super::Config::pool).
///
/// Pools progressive or interlaced H.264 and H.265 on NVDEC. Other streams ignore it.
#[derive(Clone)]
pub struct Pool(Arc<Inner>);

struct Inner {
	config: PoolConfig,
	slots: Mutex<Slots<Idle>>,
}

#[cfg(all(target_os = "linux", feature = "nvidia"))]
type Idle = super::backend::nvdec::Cuvid;

/// No other backend pools, so there is never one.
#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
enum Idle {}

/// The decoders a pool holds, and the room promised to ones being created.
struct Slots<T> {
	/// Idle longest first.
	idle: VecDeque<T>,
	/// Prewarms creating a decoder now.
	opening: usize,
}

impl<T> Slots<T> {
	const fn new() -> Self {
		Self {
			idle: VecDeque::new(),
			opening: 0,
		}
	}

	/// Promise room for one decoder about to be created, if `max` leaves any.
	fn reserve(&mut self, max: usize) -> bool {
		let room = self.idle.len() + self.opening < max;
		self.opening += usize::from(room);
		room
	}

	/// End a reservation with the decoder created on it, if any, as [`Self::give`] would.
	fn fill(&mut self, created: Option<T>, max: usize) -> Option<T> {
		self.opening -= 1;
		self.give(created?, max)
	}

	/// Keep `decoder`, handing back the one it leaves no room for.
	fn give(&mut self, decoder: T, max: usize) -> Option<T> {
		self.idle.push_back(decoder);
		(self.idle.len() > max).then(|| self.idle.pop_front()).flatten()
	}

	/// Take an idle decoder `fits` accepts.
	#[cfg(any(test, all(target_os = "linux", feature = "nvidia")))]
	fn take(&mut self, fits: impl Fn(&T) -> bool) -> Option<T> {
		let index = self.idle.iter().position(fits)?;
		self.idle.remove(index)
	}
}

/// Room in a [`Pool`] for a decoder being created, given up on every way out.
struct Reservation<'a> {
	pool: &'a Pool,
	created: Option<Idle>,
}

impl Drop for Reservation<'_> {
	fn drop(&mut self) {
		// Destroyed on return, after the lock, since the driver takes its time.
		let _evicted = self.pool.lock().fill(self.created.take(), self.pool.max_idle());
	}
}

impl Pool {
	/// An empty pool.
	pub fn new(config: PoolConfig) -> Self {
		Self(Arc::new(Inner {
			config,
			slots: Mutex::new(Slots::new()),
		}))
	}

	/// What the pool was built with.
	pub fn config(&self) -> &PoolConfig {
		&self.0.config
	}

	/// How many decoders are idle now.
	pub fn idle(&self) -> usize {
		self.lock().idle.len()
	}

	/// Create one idle decoder for a stream of `codec` that opens with `config` and this pool.
	/// Does nothing while the pool is full, counting the decoders being created for it, or when
	/// `config` cannot open a decoder that pools.
	///
	/// Blocks while the driver creates it, so run it off an async executor.
	pub fn prewarm(&self, codec: Codec, config: &Config) -> Result<(), Error> {
		let pools = match &config.backend {
			Backend::Auto | Backend::Hardware => true,
			Backend::Software => false,
			Backend::Named(name) => name == "nvdec",
		};
		if !pools || !self.lock().reserve(self.max_idle()) {
			return Ok(());
		}
		let mut reservation = Reservation {
			pool: self,
			created: None,
		};
		#[cfg(all(target_os = "linux", feature = "nvidia"))]
		{
			reservation.created = super::backend::nvdec::prewarm(codec, config, self.0.config.max_picture)?;
		}
		#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
		{
			let _ = (codec, config, &mut reservation);
		}
		Ok(())
	}

	/// Take an idle decoder `fits` accepts.
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	pub(crate) fn take(&self, fits: impl Fn(&Idle) -> bool) -> Option<Idle> {
		self.lock().take(fits)
	}

	/// Keep `decoder` for the next stream it fits.
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	pub(crate) fn give(&self, decoder: Idle) {
		// Destroyed on return, after the lock, since the driver takes its time.
		let _evicted = self.lock().give(decoder, self.max_idle());
	}

	fn max_idle(&self) -> usize {
		self.0.config.max_idle.get()
	}

	fn lock(&self) -> MutexGuard<'_, Slots<Idle>> {
		self.0.slots.lock().unwrap_or_else(|err| err.into_inner())
	}
}

impl std::fmt::Debug for Pool {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Pool")
			.field("config", &self.0.config)
			.field("idle", &self.idle())
			.finish()
	}
}

#[cfg(test)]
mod test;
