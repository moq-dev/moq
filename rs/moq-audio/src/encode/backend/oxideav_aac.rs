//! AAC-LC through `oxideav-aac`, the pure-Rust encoder for hosts without a platform one.
//!
//! The crate codes one raw access unit per 1024-sample frame, each decoding to the frame
//! before it, so nothing is held between calls and the priming is one frame.

use std::collections::VecDeque;

use bytes::Bytes;
use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};

use super::Backend;
use crate::encode::encoder::aac_config;
use crate::encode::{Config, Encoded};
use crate::{Error, Layout};

#[cfg(test)]
mod test;

pub(super) const NAME: &str = "oxideav-aac";

/// Bits per second for each channel when the config names no bitrate.
const DEFAULT_CHANNEL_BITRATE: u64 = 64_000;

/// The most bits one full-range channel adds to an access unit (ISO/IEC 14496-3 4.5.3.1).
const MAX_CHANNEL_BITS: u64 = 6144;

/// Samples per channel in an AAC-LC access unit.
const FRAME_SIZE: u64 = 1024;

pub(super) struct OxideavAac {
	inner: StreamEncoder,
	config: EncoderConfig,
	layout: Layout,
	/// The frame being encoded, in the crate's channel order and sample type.
	input: Vec<f64>,
	ready: VecDeque<Encoded>,
}

impl OxideavAac {
	pub(super) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let asc = aac_config(config)?.encode().map_err(moq_mux::Error::from)?;
		let channels = config.layout.channels();
		let bitrate = config
			.bitrate
			.map_or(DEFAULT_CHANNEL_BITRATE * u64::from(channels), |rate| rate.as_bps());
		let layout = config.layout;
		let bitrate = resolve(bitrate, config.sample_rate, layout)?;
		let config = EncoderConfig::new(config.sample_rate, channels as u8, bitrate);
		let inner = start(config)?;

		// The catalog's ASC is synthesized from the config, so the encoder has to agree with it.
		let written = inner
			.audio_specific_config()
			.map_err(|err| Error::Unsupported(format!("{NAME}: {err}")))?;
		if written != asc[..] {
			return Err(Error::Unsupported(format!(
				"{NAME} describes the stream with AudioSpecificConfig {written:02x?}, not {:02x?}",
				&asc[..]
			)));
		}

		Ok(Box::new(Self {
			inner,
			config,
			layout,
			input: Vec::new(),
			ready: VecDeque::new(),
		}))
	}
}

/// An encoder with no history.
fn start(config: EncoderConfig) -> Result<StreamEncoder, Error> {
	StreamEncoder::new(config).map_err(|_| {
		Error::Unsupported(format!(
			"{NAME} cannot encode {} channel(s) at {} Hz; use a standard AAC rate from 8000 to 96000 Hz",
			config.channels, config.sample_rate
		))
	})
}

/// The most bits an access unit of `layout` holds, to which an LFE adds none.
fn max_bits(layout: Layout) -> u64 {
	let lfe = u64::from(matches!(layout, Layout::FivePointOne | Layout::SevenPointOne));
	MAX_CHANNEL_BITS * (u64::from(layout.channels()) - lfe)
}

/// The rate the encoder runs at for a requested `bitrate`, capped at the largest access units a
/// decoder must accept.
fn resolve(bitrate: u64, sample_rate: u32, layout: Layout) -> Result<u32, Error> {
	if bitrate == 0 {
		return Err(Error::Unsupported("aac bitrate must be greater than zero".into()));
	}
	let max = max_bits(layout) * u64::from(sample_rate) / FRAME_SIZE;
	u32::try_from(bitrate.min(max)).map_err(|_| Error::Unsupported(format!("aac bitrate {bitrate} is out of range")))
}

/// For each channel the crate reads, the channel of `layout` that feeds it.
///
/// It reads channelConfiguration 7 as front, front-of-center, and surround pairs, where FFmpeg
/// and the other backends here read sides, fronts, and backs, so the pairs carry those.
fn channel_order(layout: Layout) -> Option<&'static [usize; 8]> {
	match layout {
		Layout::SevenPointOne => Some(&[6, 7, 2, 3, 0, 1, 4, 5]),
		_ => None,
	}
}

impl Backend for OxideavAac {
	fn encode(&mut self, pcm: &[f32]) -> Result<(), Error> {
		if pcm.iter().any(|sample| !sample.is_finite()) {
			return Err(Error::Codec("aac input has a sample that is not finite".into()));
		}
		self.input.clear();
		match channel_order(self.layout) {
			Some(order) => self.input.extend(
				pcm.chunks_exact(order.len())
					.flat_map(|frame| order.iter().map(|&channel| f64::from(frame[channel]))),
			),
			None => self.input.extend(pcm.iter().map(|&sample| f64::from(sample))),
		}
		let payload = self
			.inner
			.encode_access_unit_f64(&self.input)
			.map_err(|err| Error::Codec(format!("{NAME}: {err}")))?;
		// Only samples far past full scale defeat the encoder's rate search.
		if payload.len() as u64 * 8 > max_bits(self.layout) {
			return Err(Error::Codec("aac input is too loud to encode".into()));
		}
		self.ready.push_back(Encoded::new(Bytes::from(payload)));
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	/// Every packet is ready already, so this only ends the stream: the next frame primes again.
	fn flush(&mut self) -> Result<(), Error> {
		self.inner = start(self.config)?;
		Ok(())
	}

	fn reset(&mut self) {
		self.ready.clear();
		self.inner = start(self.config).expect("the encoder opened with this config");
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		let bitrate = resolve(bitrate, self.config.sample_rate, self.layout)?;
		let config = self.config.with_bitrate(bitrate);
		self.inner
			.set_bitrate(bitrate)
			.map_err(|err| Error::Unsupported(format!("{NAME}: {err}")))?;
		// The crate picks its bandwidth from the rate only at open.
		self.inner.set_bandwidth(Some(config.default_bandwidth_hz()));
		self.config = config;
		Ok(())
	}

	fn bitrate(&self) -> u64 {
		self.config.bitrate.into()
	}

	fn delay(&self) -> usize {
		self.inner.priming_samples()
	}

	fn name(&self) -> &str {
		NAME
	}
}
