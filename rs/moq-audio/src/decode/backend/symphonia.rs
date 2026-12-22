//! Mono and stereo AAC-LC through symphonia, the pure-Rust fallback for hosts
//! without a platform AAC decoder.

use symphonia_core::codecs::audio::AudioDecoder;

use std::collections::VecDeque;

use super::{Backend, Rejected, Submitted};
use crate::decode::Decoded;
use crate::{Activity, Error, Layout, aac};

pub(super) const NAME: &str = "symphonia";

pub(super) struct Symphonia {
	inner: symphonia_codec_aac::AacDecoder,
	sample_rate: u32,
	layout: Layout,
	description: aac::Description,
	/// Outputs submitted but not yet received, which reuse their slots across calls.
	ready: VecDeque<Decoded>,
}

impl Symphonia {
	pub(super) fn configuration(catalog: &hang::catalog::AudioConfig) -> Result<aac::Description, Error> {
		let hang::catalog::AudioCodec::AAC(codec) = &catalog.codec else {
			return Err(Error::Unsupported(format!("symphonia cannot decode {}", catalog.codec)));
		};
		let description = aac::description(catalog, codec.profile)?;
		// Symphonia reads a sync extension only when the leading object type is already SBR or
		// PS, so backward-compatible HE-AAC accepted here would be quietly half-decoded.
		aac::require_lc_stereo(&description.config)?;
		Ok(description)
	}

	/// AAC-LC in mono or stereo only, which is what every gateway that feeds
	/// this crate publishes.
	///
	/// HE-AAC is rejected however its config spells it: leading with SBR or PS
	/// (mp4a.40.5 / .29), or leading with LC and declaring SBR in a sync extension
	/// after the core. Symphonia decodes no SBR either way, so the alternative is
	/// half-rate audio that sounds like a fault rather than an unsupported codec.
	/// A stream that signals SBR only in band is indistinguishable from LC in the
	/// config, and does decode as the core.
	pub(super) fn open(catalog: &hang::catalog::AudioConfig) -> Result<Box<dyn Backend>, Error> {
		use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
		use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};

		let description = Self::configuration(catalog)?;
		let mut params = AudioCodecParameters::new();
		params
			.for_codec(CODEC_ID_AAC)
			.with_extra_data(description.bytes.to_vec().into_boxed_slice());

		let inner = symphonia_codec_aac::AacDecoder::try_new(&params, &AudioDecoderOptions::default())
			.map_err(|err| Error::Unsupported(format!("aac decoder: {err}")))?;

		// Resolved by the decoder from the config, so this is what it will emit
		// even when the catalog's own fields say otherwise.
		let params = inner.codec_params();
		let sample_rate = params
			.sample_rate
			.ok_or_else(|| Error::Unsupported("aac config declares no sample rate".into()))?;
		let channel_count = params
			.channels
			.as_ref()
			.map(|channels| channels.count())
			.ok_or_else(|| Error::Unsupported("aac config declares no channels".into()))?;

		Ok(Box::new(Self {
			inner,
			sample_rate,
			layout: Layout::from_channels(channel_count as u32)?,
			description,
			ready: VecDeque::new(),
		}))
	}
}

impl Backend for Symphonia {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		let packet = match self.description.payload(packet) {
			Ok(packet) => packet,
			Err(rejected) => return Ok(Err(rejected)),
		};
		// The container carries the timestamp; Symphonia reads only the raw AAC block.
		let packet = symphonia_core::packet::PacketRef::new(
			0,
			symphonia_core::units::Timestamp::ZERO,
			symphonia_core::units::Duration::ZERO,
			packet,
		);

		let decoded = match self.inner.decode_ref(&packet) {
			Ok(decoded) => decoded,
			Err(err) => return Ok(Err(Rejected::decode(format!("aac: {err}")))),
		};

		let mut samples = Vec::new();
		decoded.copy_to_vec_interleaved(&mut samples);
		self.ready.push_back(Decoded {
			samples,
			activity: Activity::Active,
		});
		Ok(Ok(()))
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	/// Symphonia readies each packet's samples as soon as it is submitted.
	fn flush(&mut self) -> Result<(), Error> {
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.inner.reset();
		self.ready.clear();
		Ok(())
	}

	fn sample_rate(&self) -> u32 {
		self.sample_rate
	}

	fn layout(&self) -> Layout {
		self.layout
	}

	fn name(&self) -> &str {
		NAME
	}
}
