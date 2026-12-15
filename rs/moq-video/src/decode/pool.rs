//! Idle hardware decoders kept for streams to reuse.
//!
//! Creating a hardware decoder is driver work that the GPU serializes across every
//! process using it, so streams starting together queue for their decoders one at a
//! time. A [`Pool`] holds decoders created ahead of time
//! ([`Config::prewarm`](super::Config::prewarm)) and
//! decoders whose stream closed, and hands one to the next stream of the same codec
//! that fits, reconfigured to its picture instead of created.
//!
//! An idle decoder holds its picture buffers in GPU memory and no decode engine time.

use std::sync::{Arc, Mutex, MutexGuard};

use super::Codec;
use crate::{Device, Error, Size};

/// How many idle decoders a [`Pool`] keeps, and how large a picture they serve.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PoolConfig {
	/// Idle decoders kept at most, across codecs. A decoder closing past this is destroyed.
	pub max_idle: usize,
	/// The largest coded picture a pooled decoder serves, which sets the memory each
	/// idle decoder holds. A larger stream creates a decoder of its own.
	pub max_picture: Size,
}

impl PoolConfig {
	/// Keep up to `max_idle` decoders for pictures up to 1920x1088.
	pub fn new(max_idle: usize) -> Self {
		Self {
			max_idle,
			max_picture: Size::new(1920, 1088),
		}
	}
}

/// Idle hardware decoders shared by every clone, for [`Config::pool`](super::Config::pool).
#[derive(Clone)]
pub struct Pool(Arc<Inner>);

struct Inner {
	config: PoolConfig,
	idle: Mutex<Vec<Idle>>,
}

#[cfg(all(target_os = "linux", feature = "nvidia"))]
pub(crate) type Idle = super::backend::nvdec::Idle;

#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
#[allow(dead_code, reason = "only NVDEC pools")]
pub(crate) struct Idle;

impl Pool {
	/// An empty pool.
	pub fn new(config: PoolConfig) -> Self {
		Self(Arc::new(Inner {
			config,
			idle: Mutex::new(Vec::new()),
		}))
	}

	/// What the pool was built with.
	pub fn config(&self) -> &PoolConfig {
		&self.0.config
	}

	/// How many decoders are idle now.
	pub fn idle(&self) -> usize {
		self.lock().len()
	}

	/// Create one idle decoder for `codec` on `device`, unless the pool is full or no
	/// pooling backend decodes it here. Returns whether one was added.
	///
	/// Blocks while the driver creates it, so run it off an async executor.
	pub(crate) fn prewarm(&self, codec: Codec, device: &Device) -> Result<bool, Error> {
		if self.idle() >= self.0.config.max_idle {
			return Ok(false);
		}
		#[cfg(all(target_os = "linux", feature = "nvidia"))]
		{
			let idle = super::backend::nvdec::prewarm(codec, device, self.0.config.max_picture)?;
			Ok(idle.is_some_and(|idle| self.give(idle).is_ok()))
		}
		#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
		{
			let _ = (codec, device);
			Ok(false)
		}
	}

	/// Take the first idle decoder `fits` accepts.
	#[cfg_attr(
		not(all(target_os = "linux", feature = "nvidia")),
		allow(dead_code, reason = "only NVDEC pools")
	)]
	pub(crate) fn take(&self, fits: impl Fn(&Idle) -> bool) -> Option<Idle> {
		let mut idle = self.lock();
		let index = idle.iter().position(fits)?;
		Some(idle.swap_remove(index))
	}

	/// Keep `decoder` for reuse, or hand it back when the pool is full.
	#[cfg_attr(
		not(all(target_os = "linux", feature = "nvidia")),
		allow(dead_code, reason = "only NVDEC pools")
	)]
	pub(crate) fn give(&self, decoder: Idle) -> Result<(), Idle> {
		let mut idle = self.lock();
		if idle.len() >= self.0.config.max_idle {
			return Err(decoder);
		}
		idle.push(decoder);
		Ok(())
	}

	fn lock(&self) -> MutexGuard<'_, Vec<Idle>> {
		self.0.idle.lock().unwrap_or_else(|err| err.into_inner())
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
mod tests {
	use super::*;

	#[test]
	fn a_pool_without_a_pooling_backend_stays_empty() {
		let pool = Pool::new(PoolConfig::new(4));
		#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
		assert!(!pool.prewarm(Codec::H264, &Device::Auto).unwrap());
		assert_eq!(pool.idle(), 0);
	}

	/// A decoder that would never take from the pool adds nothing to it, on a host with
	/// the pooling hardware too.
	#[test]
	fn a_backend_that_cannot_pool_prewarms_nothing() {
		let pool = Pool::new(PoolConfig::new(4));
		let mut config = crate::decode::Config::new();
		config.pool = Some(pool.clone());
		for backend in [
			crate::decode::Backend::Software,
			crate::decode::Backend::Named("vaapi".into()),
		] {
			config.backend = backend;
			assert!(!config.prewarm(Codec::H264).unwrap());
		}
		assert_eq!(pool.idle(), 0);
	}

	#[test]
	fn clones_share_one_pool() {
		let pool = Pool::new(PoolConfig::new(4));
		let clone = pool.clone();
		assert!(Arc::ptr_eq(&pool.0, &clone.0));
		assert_eq!(clone.config().max_idle, 4);
	}
}
