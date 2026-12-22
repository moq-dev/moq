//! AAC-LC up to 7.1 and HE-AAC v1 and v2 through `oxideav-aac`, a pure-Rust decoder.
//!
//! Drives the crate's access-unit decoder rather than its packet API, which detects the
//! transport from the first packet and changes shape mid-stream. Here the AudioSpecificConfig
//! fixes the output shape at open: a packet that decodes to any other is rejected alone, and SBR the
//! config doesn't declare is left out.

use std::collections::VecDeque;

use hang::catalog::{AudioCodec, AudioConfig};
use oxideav_aac::asc::AudioSpecificConfig;
use oxideav_aac::decode::StreamDecoder;
use oxideav_aac::latm;

use super::{Backend, Rejected, Submitted};
use crate::aac::{self, PROFILE_LC, PROFILE_PS, PROFILE_SBR};
use crate::decode::Decoded;
use crate::{Activity, Error, Layout};

#[cfg(test)]
mod test;

pub(super) const NAME: &str = "oxideav-aac";

/// The most bytes one channel adds to an access unit: the 6144-bit decoder input buffer of
/// ISO/IEC 14496-3 4.5.3.1. It also bounds how many elements a hostile packet can hold.
const MAX_CHANNEL_BYTES: usize = 6144 / 8;

pub(super) fn supports(catalog: &AudioConfig) -> bool {
	matches!(catalog.codec, AudioCodec::AAC(_))
}

pub(super) struct Configuration {
	description: aac::Description,
	asc: AudioSpecificConfig,
	channels: Channels,
}

/// How a channelConfiguration's channels map to a [`Layout`].
struct Channels {
	/// Channels the access units code, which parametric stereo turns into two.
	coded: usize,
	layout: Layout,
	/// The decoder's channel feeding each of the layout's, or `None` when the orders agree.
	order: Option<[usize; 8]>,
}

pub(super) struct OxideavAac {
	inner: StreamDecoder,
	config: Configuration,
	/// Frames every packet decodes to.
	frames: usize,
	/// Whether a packet carried SBR its AAC-LC config doesn't declare, which leaves only the
	/// core to play in the opened shape.
	core_only: bool,
	ready: VecDeque<Decoded>,
}

impl OxideavAac {
	pub(super) fn configuration(catalog: &AudioConfig) -> Result<Configuration, Error> {
		let AudioCodec::AAC(codec) = &catalog.codec else {
			return Err(Error::Unsupported(format!("{NAME} cannot decode {}", catalog.codec)));
		};
		let description = aac::description(catalog, codec.profile)?;
		let profile = description.config.profile;
		if !matches!(profile, PROFILE_LC | PROFILE_SBR | PROFILE_PS) {
			return Err(Error::Unsupported(format!(
				"only AAC-LC and HE-AAC are supported (got mp4a.40.{profile})"
			)));
		}
		// GPAC cuts an explicit SBR or PS config to whole bytes, one bit short of its last flag, which
		// FFmpeg reads as zero and the crate refuses. Nothing follows those configs, so pad them.
		let mut bytes = description.bytes.to_vec();
		if matches!(bytes[0] >> 3, PROFILE_SBR | PROFILE_PS) {
			bytes.push(0);
		}
		let (asc, _) = AudioSpecificConfig::parse(&bytes)
			.map_err(|err| Error::Unsupported(format!("invalid AAC description: {err}")))?;
		if asc.aot != PROFILE_LC {
			return Err(Error::Unsupported(format!(
				"only an AAC-LC core is supported (got mp4a.40.{})",
				asc.aot
			)));
		}
		let channels = channels(asc.channel_configuration, profile)?;
		Ok(Configuration {
			description,
			asc,
			channels,
		})
	}

	pub(super) fn open(catalog: &AudioConfig) -> Result<Box<dyn Backend>, Error> {
		let config = Self::configuration(catalog)?;
		let (inner, frames) = start(&config, false)?;
		Ok(Box::new(Self {
			inner,
			config,
			frames,
			core_only: false,
			ready: VecDeque::new(),
		}))
	}

	/// Decode one access unit into the opened shape.
	///
	/// A refused one costs the decoder only its own audio, as a lost packet does, unless it
	/// left state that would spoil every packet after it, which starts the decoder over.
	fn access_unit(&mut self, packet: &[u8]) -> Result<Result<Vec<f32>, Rejected>, Error> {
		let Configuration {
			description,
			asc,
			channels,
		} = &self.config;
		let packet = match description.payload(packet) {
			Ok(packet) => packet,
			Err(rejected) => return Ok(Err(rejected)),
		};
		let max = channels.coded * MAX_CHANNEL_BYTES;
		if packet.len() > max {
			return Ok(Err(refused(format!(
				"access unit of {} bytes exceeds {max}",
				packet.len()
			))));
		}
		let mut frame = latm::decode_access_unit(&mut self.inner, asc, packet);
		if description.config.profile == PROFILE_LC
			&& matches!(&frame, Ok(frame) if frame.sample_rate != description.config.sample_rate)
		{
			// SBR shows only here, after the track opened at its core's rate.
			tracing::warn!("AAC config does not declare the SBR its packets carry, playing only the half-rate core");
			self.core_only = true;
			self.inner = start(&self.config, self.core_only)?.0;
			frame = latm::decode_access_unit(&mut self.inner, asc, packet);
		}
		if frame.is_err() && description.config.profile != PROFILE_LC {
			// SBR parses by the last header, which one damaged packet can corrupt for all until the
			// next, so play such a packet without its high band rather than not at all.
			self.inner.set_core_only(true);
			frame = latm::decode_access_unit(&mut self.inner, asc, packet);
			self.inner.set_core_only(false);
		}
		let frame = match frame {
			Ok(frame) => frame,
			Err(err) => return Ok(Err(refused(err))),
		};
		if frame.sample_rate != description.config.sample_rate {
			return Ok(Err(refused(format!(
				"decoded to {} Hz, not the {} Hz its config declares",
				frame.sample_rate, description.config.sample_rate
			))));
		}
		let pcm = self.inner.last_pcm_f64().unwrap_or_default();
		if frame.channels == 0 || pcm.len() != self.frames * frame.channels {
			return Ok(Err(refused(format!(
				"decoded to {} samples of {} channels, not {} frames",
				pcm.len(),
				frame.channels,
				self.frames
			))));
		}
		let layout = channels.layout.channels() as usize;
		let samples: Vec<f32> = match (frame.channels, layout) {
			(decoded, _) if decoded == layout => match &channels.order {
				Some(order) => pcm
					.chunks_exact(layout)
					.flat_map(|frame| order[..layout].iter().map(|&channel| frame[channel] as f32))
					.collect(),
				None => pcm.iter().map(|&sample| sample as f32).collect(),
			},
			// Parametric stereo is upmixed only once its first parameters arrive.
			(1, 2) if description.config.profile == PROFILE_PS => {
				pcm.iter().flat_map(|&sample| [sample as f32; 2]).collect()
			}
			// Parametric stereo in a track whose config declares only mono SBR.
			(2, 1) if description.config.profile == PROFILE_SBR => pcm
				.as_chunks::<2>()
				.0
				.iter()
				.map(|[left, right]| ((left + right) * 0.5) as f32)
				.collect(),
			(decoded, _) => return Ok(Err(refused(format!("decoded {decoded} channels, not {layout}")))),
		};
		if samples.iter().any(|sample| !sample.is_finite()) {
			// The filter banks carry it into every later packet.
			self.inner = start(&self.config, self.core_only)?.0;
			return Ok(Err(refused("decoded a sample that is not finite")));
		}
		Ok(Ok(samples))
	}
}

fn refused(reason: impl std::fmt::Display) -> Rejected {
	Rejected::decode(format!("aac: {reason}"))
}

/// A decoder with no history, and how many frames each packet decodes to.
///
/// It has decoded one silent access unit, which proves the crate decodes this config to the
/// declared rate and channels, and under SBR switches it to the output rate, which it otherwise
/// does at the first packet carrying SBR, changing the frame count mid-stream.
fn start(config: &Configuration, core_only: bool) -> Result<(StreamDecoder, usize), Error> {
	let Configuration {
		description,
		asc,
		channels,
	} = config;
	let unsupported = |reason: String| Error::Unsupported(format!("{NAME}: {reason}"));
	let sbr = description.config.profile != PROFILE_LC;

	let mut inner = StreamDecoder::new();
	inner.set_float_pcm_capture(true);
	inner.set_frame_family(latm::asc_frame_family(asc));
	// AAC-LC has no coupling channels, whose cost no channel count bounds.
	inner.set_reject_coupling(true);
	// An extension rate equal to the core's asks for SBR without its rate doubling.
	inner.set_sbr_downsampled(sbr && description.config.sample_rate == asc.sample_rate);

	let frame = latm::decode_access_unit(&mut inner, asc, &silence(asc.channel_configuration, sbr))
		.map_err(|err| unsupported(err.to_string()))?;
	if frame.sample_rate != description.config.sample_rate || frame.channels != channels.coded {
		return Err(unsupported(format!(
			"decodes {} channel(s) at {} Hz, not the {} at {} Hz the AAC config declares",
			frame.channels, frame.sample_rate, channels.coded, description.config.sample_rate
		)));
	}
	let frames = inner.last_pcm_f64().map_or(0, <[f64]>::len) / channels.coded;
	inner.set_core_only(core_only);
	Ok((inner, frames))
}

/// The syntactic elements a channelConfiguration codes, in bitstream order.
fn elements(channel_configuration: u8) -> &'static [Element] {
	use Element::*;
	match channel_configuration {
		1 => &[Single],
		2 => &[Pair],
		3 => &[Single, Pair],
		4 => &[Single, Pair, Single],
		5 => &[Single, Pair, Pair],
		6 => &[Single, Pair, Pair, Lfe],
		7 => &[Single, Pair, Pair, Pair, Lfe],
		_ => &[],
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Element {
	Single,
	Pair,
	Lfe,
}

/// A silent access unit, whose first element carries an SBR payload with no header under `sbr`:
/// the form ISO/IEC 14496-3 4.5.2.8.1 defines for upsampling before the first SBR header.
fn silence(channel_configuration: u8, sbr: bool) -> Vec<u8> {
	/// A channel stream with no scalefactor bands and no tools.
	const CHANNEL_BITS: usize = 22;

	let mut bits: Vec<bool> = Vec::new();
	let mut write = |value: u32, width: usize| {
		bits.extend((0..width).rev().map(|bit| value >> bit & 1 == 1));
	};
	let (mut singles, mut pairs) = (0, 0);
	for (index, element) in elements(channel_configuration).iter().enumerate() {
		match element {
			Element::Single => {
				write(0, 3);
				write(singles, 4);
				write(0, CHANNEL_BITS);
				singles += 1;
			}
			Element::Pair => {
				write(1, 3);
				write(pairs, 4);
				// common_window, then each channel's own stream.
				write(0, 1);
				write(0, CHANNEL_BITS);
				write(0, CHANNEL_BITS);
				pairs += 1;
			}
			Element::Lfe => {
				write(3, 3);
				write(0, 4);
				write(0, CHANNEL_BITS);
			}
		}
		if sbr && index == 0 {
			// A one-byte fill element: EXT_SBR_DATA with bs_header_flag clear.
			write(6, 3);
			write(1, 4);
			write(0xD0, 8);
		}
	}
	write(7, 3);
	bits.chunks(8)
		.map(|byte| {
			byte.iter()
				.enumerate()
				.fold(0, |acc, (index, &bit)| acc | u8::from(bit) << (7 - index))
		})
		.collect()
}

/// The channels `channel_configuration` codes, and the layout they decode to.
///
/// Configuration 7 codes a center, three pairs, and an LFE, which the crate names as the
/// standard does: front-of-center, front, surround. FFmpeg reads the pairs as the fronts, sides,
/// and backs of 7.1, as every encoder and other backend here does, so this does too.
fn channels(channel_configuration: u8, profile: u8) -> Result<Channels, Error> {
	let (layout, order) = match channel_configuration {
		1 if profile == PROFILE_PS => {
			return Ok(Channels {
				coded: 1,
				layout: Layout::Stereo,
				order: None,
			});
		}
		1 => (Layout::Mono, None),
		2 => (Layout::Stereo, None),
		3 => (Layout::ThreePointZero, None),
		4 => (Layout::FourPointZero, None),
		5 => (Layout::FivePointZero, None),
		6 => (Layout::FivePointOne, None),
		7 => (Layout::SevenPointOne, Some([4, 5, 2, 3, 6, 7, 0, 1])),
		other => {
			return Err(Error::Unsupported(format!(
				"{NAME} has no layout for AAC channelConfiguration {other}"
			)));
		}
	};
	Ok(Channels {
		coded: layout.channels() as usize,
		layout,
		order,
	})
}

impl Backend for OxideavAac {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		let samples = match self.access_unit(packet)? {
			Ok(samples) => samples,
			Err(rejected) => return Ok(Err(rejected)),
		};
		self.ready.push_back(Decoded {
			samples,
			activity: Activity::Active,
		});
		Ok(Ok(()))
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	/// Each packet's samples are ready as soon as it is submitted.
	fn flush(&mut self) -> Result<(), Error> {
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.ready.clear();
		self.inner = start(&self.config, self.core_only)?.0;
		Ok(())
	}

	fn sample_rate(&self) -> u32 {
		self.config.description.config.sample_rate
	}

	fn layout(&self) -> Layout {
		self.config.channels.layout
	}

	fn name(&self) -> &str {
		NAME
	}
}
