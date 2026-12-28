//! Idle hardware decoders kept for streams to reuse.
//!
//! Creating a hardware decoder is driver work that the GPU serializes across every
//! process using it, so streams starting together queue for their decoders one at a
//! time. A [`Pool`] holds decoders created ahead of time ([`Pool::prewarm`]) and decoders
//! whose stream closed, and hands one to the next stream of the same codec that fits,
//! reconfigured to its picture instead of created.
//!
//! An idle decoder holds its picture buffers in GPU memory and no decode engine time.

use std::num::NonZeroUsize;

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
/// Pools H.264 and H.265 on NVDEC, with the `nvidia` feature on Linux. Other codecs and backends
/// ignore it.
#[derive(Clone, Debug)]
pub struct Pool {
	config: PoolConfig,
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	nvdec: kodecs_nvenc::decode::Pool,
}

impl Pool {
	/// An empty pool.
	pub fn new(config: PoolConfig) -> Self {
		Self {
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			nvdec: kodecs_nvenc::decode::Pool::new(
				config.max_idle,
				kodecs_nvenc::cuda::Size::new(config.max_picture.width, config.max_picture.height),
			),
			config,
		}
	}

	/// What the pool was built with.
	pub fn config(&self) -> &PoolConfig {
		&self.config
	}

	/// How many decoders are idle now.
	pub fn idle(&self) -> usize {
		#[cfg(all(target_os = "linux", feature = "nvidia"))]
		return self.nvdec.idle();
		// No other backend pools.
		#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
		return 0;
	}

	/// Create one idle decoder for a progressive stream of `codec` that opens with `config` and
	/// this pool. Does nothing while the pool is full, counting the decoders being created for
	/// it, or when `config` cannot open a decoder that pools here.
	///
	/// Fails when the device cannot decode [`PoolConfig::max_picture`]. Blocks while the driver
	/// creates the decoder, so run it off an async executor.
	pub fn prewarm(&self, codec: Codec, config: &Config) -> Result<(), Error> {
		let pools = match &config.backend {
			Backend::Auto | Backend::Hardware => true,
			Backend::Software => false,
			Backend::Named(name) => name == "nvdec",
		};
		if !pools {
			return Ok(());
		}
		#[cfg(all(target_os = "linux", feature = "nvidia"))]
		super::backend::nvdec::prewarm(&self.nvdec, codec, config)?;
		#[cfg(not(all(target_os = "linux", feature = "nvidia")))]
		let _ = codec;
		Ok(())
	}

	/// The idle NVDEC decoders, for its backend to take from and give to.
	#[cfg(all(target_os = "linux", feature = "nvidia"))]
	pub(crate) fn nvdec(&self) -> &kodecs_nvenc::decode::Pool {
		&self.nvdec
	}
}

#[cfg(test)]
mod test;
