//! The Media Foundation AAC encoder MFT, the platform AAC encoder on Windows.
//!
//! The inbox encoder codes AAC-LC from 16-bit PCM in mono, stereo, or 5.1, at a
//! fixed table of rates and bitrates it offers as output types (Windows 11 adds
//! to the documented 44.1 and 48 kHz at 96 to 192 kbps). A config outside that
//! table is refused at open with what the encoder offers, rather than opening
//! whatever type the MFT would settle on.
//!
//! The encoder holds two frames before its first packet and puts no priming
//! ahead of the input: its packets decode in step with the PCM, so there is no
//! delay to fold into the timestamps, and a stream's first frame decodes as the
//! decoder's fade-in. A drain hands back every held frame, the tail included,
//! and the next frame starts a new stream.
//!
//! `mfplat.dll` is loaded at the first open, as [`crate::mediafoundation`] says.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use bytes::Bytes;
use windows::Win32::Media::MediaFoundation::{
	IMFMediaType, IMFSample, IMFTransform, MF_E_NO_MORE_TYPES, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
	MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
	MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_CHANNEL_MASK, MF_MT_AUDIO_NUM_CHANNELS,
	MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MFAudioFormat_AAC,
	MFAudioFormat_PCM, MFMediaType_Audio, MFT_CATEGORY_AUDIO_ENCODER, MFT_MESSAGE_COMMAND_DRAIN,
	MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
	MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_INCOMPLETE,
	MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};

use super::Backend;
use crate::encode::encoder::{AAC_FRAME_SIZE, aac_config};
use crate::encode::{Config, Encoded};
use crate::mediafoundation::{Locked, Runtime, enumerate, mf};
use crate::{Error, Layout};

pub(super) const NAME: &str = "mediafoundation";

/// Bytes of `HEAACWAVEINFO` past its `WAVEFORMATEX` that lead `MF_MT_USER_DATA`,
/// ahead of the AudioSpecificConfig.
const WAVE_INFO: usize = 12;

/// Media Foundation's 100 ns timestamp unit, per second.
const HNS_PER_SEC: i64 = 10_000_000;

/// The bitrate per channel an unset [`Config::bitrate`] aims for: the lowest
/// offered rate at or above it, or the highest when none reaches it.
const DEFAULT_BPS_PER_CHANNEL: u64 = 64_000;

/// The most bytes one AAC-LC frame takes per channel: 6144 bits.
const MAX_FRAME_BYTES_PER_CHANNEL: u32 = 768;

pub(super) struct MediaFoundation {
	transform: IMFTransform,
	sample_rate: u32,
	bitrate: u64,
	/// The output buffer to hand the MFT, which allocates none of its own.
	output_size: u32,
	/// Frames submitted since the last reset, which stamp each input sample.
	submitted: i64,
	/// Frames submitted whose packet the MFT still holds.
	owed: usize,
	ready: VecDeque<Encoded>,
	/// Why a failed reset left the MFT unusable, which ends the encoder at its next use.
	broken: Option<String>,
	/// Declared last so the MFT is released before Media Foundation shuts down.
	runtime: Runtime,
}

// SAFETY: a synchronous MFT has no thread affinity: Media Foundation's own
// pipeline drives one from whichever MTA work-queue thread is free, one call at a
// time. `&mut self` keeps the calls serial, and `Runtime` keeps the MTA alive for
// threads that never joined it, wherever the backend moves.
unsafe impl Send for MediaFoundation {}

impl MediaFoundation {
	pub(super) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(config)?))
	}

	fn new(config: &Config) -> Result<Self, Error> {
		// Refused before Media Foundation loads: the encoder takes no other layout.
		let mask = channel_mask(config.layout)?;
		let asc = aac_config(config)?.encode().map_err(moq_mux::Error::from)?;
		let (sample_rate, channels) = (config.sample_rate, config.layout.channels());

		let runtime = Runtime::new()?;
		let mfplat = runtime.mfplat;
		let transform = enumerate(
			mfplat,
			MFT_CATEGORY_AUDIO_ENCODER,
			Some(MFAudioFormat_PCM),
			Some(MFAudioFormat_AAC),
		)?
		.ok_or_else(|| Error::Unsupported("no Media Foundation AAC encoder".into()))?;

		let offer = Offer::choose(offered(&transform)?, config)?;
		let bitrate = offer.bitrate();
		unsafe {
			// Raw access units, not ADTS.
			offer
				.media
				.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
				.map_err(|err| mf("output payload type", err))?;
			transform
				.SetOutputType(0, &offer.media, 0)
				.map_err(|err| mf("SetOutputType", err))?;
		}

		let input = mfplat.create_media_type().map_err(|err| mf("MFCreateMediaType", err))?;
		let block = channels * 2;
		unsafe {
			input
				.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
				.map_err(|err| mf("input major type", err))?;
			input
				.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
				.map_err(|err| mf("input subtype", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
				.map_err(|err| mf("input bits per sample", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
				.map_err(|err| mf("input sample rate", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)
				.map_err(|err| mf("input channels", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)
				.map_err(|err| mf("input block alignment", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, block * sample_rate)
				.map_err(|err| mf("input byte rate", err))?;
			input
				.SetUINT32(&MF_MT_AUDIO_CHANNEL_MASK, mask)
				.map_err(|err| mf("input channel mask", err))?;
			transform.SetInputType(0, &input, 0).map_err(|err| {
				Error::Unsupported(format!("the Media Foundation AAC encoder refused the input: {err}"))
			})?;
		}

		// The catalog's AudioSpecificConfig is synthesized from the config before any
		// packet exists, so the encoder must be coding exactly that.
		let coded = asc_of(&transform)?;
		if coded != asc[..] {
			return Err(Error::Codec(format!(
				"the Media Foundation AAC encoder codes AudioSpecificConfig {coded:02x?}, not {:02x?}",
				&asc[..]
			)));
		}

		let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|err| mf("GetOutputStreamInfo", err))?;
		if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
			return Err(Error::Unsupported(
				"the Media Foundation AAC encoder allocates its own output".into(),
			));
		}
		let output_size = info.cbSize.max(MAX_FRAME_BYTES_PER_CHANNEL * channels);

		unsafe {
			transform
				.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
				.map_err(|err| mf("begin streaming", err))?;
			// An asynchronous-model message a synchronous MFT may not implement.
			let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}

		Ok(Self {
			transform,
			sample_rate,
			bitrate,
			output_size,
			submitted: 0,
			owed: 0,
			ready: VecDeque::new(),
			broken: None,
			runtime,
		})
	}

	/// `frames` codec frames past the last reset, in Media Foundation's units.
	///
	/// Widened, since the product passes `i64` after months of audio while the
	/// timestamp itself has millennia left.
	fn time(&self, frames: i64) -> i64 {
		let time = i128::from(frames) * AAC_FRAME_SIZE as i128 * i128::from(HNS_PER_SEC) / i128::from(self.sample_rate);
		time as i64
	}

	fn sample(&self, pcm: &[f32]) -> Result<IMFSample, Error> {
		let mfplat = self.runtime.mfplat;
		let bytes: Vec<u8> = pcm.iter().flat_map(|&sample| to_i16(sample).to_le_bytes()).collect();
		let len = u32::try_from(bytes.len())
			.map_err(|_| Error::Codec("an AAC frame exceeds a Media Foundation buffer".into()))?;
		let buffer = mfplat
			.create_memory_buffer(len)
			.map_err(|err| mf("MFCreateMemoryBuffer", err))?;
		Locked::new(&buffer)?.write(&bytes)?;
		let sample = mfplat.create_sample().map_err(|err| mf("MFCreateSample", err))?;
		let (start, end) = (self.time(self.submitted), self.time(self.submitted + 1));
		unsafe {
			buffer
				.SetCurrentLength(len)
				.map_err(|err| mf("SetCurrentLength", err))?;
			sample.AddBuffer(&buffer).map_err(|err| mf("AddBuffer", err))?;
			sample.SetSampleTime(start).map_err(|err| mf("SetSampleTime", err))?;
			sample
				.SetSampleDuration(end - start)
				.map_err(|err| mf("SetSampleDuration", err))?;
		}
		Ok(sample)
	}

	/// Take every packet the MFT has ready. Reports whether it handed back any.
	fn drain(&mut self) -> Result<bool, Error> {
		let mut progressed = false;
		while self.process_output()? {
			progressed = true;
		}
		Ok(progressed)
	}

	/// One `ProcessOutput`: `false` once the MFT wants more input or hands back
	/// nothing. Each sample it returns is one packet; `INCOMPLETE` only says more
	/// are waiting, which the caller's loop collects.
	fn process_output(&mut self) -> Result<bool, Error> {
		let mfplat = self.runtime.mfplat;
		let buffer = mfplat
			.create_memory_buffer(self.output_size)
			.map_err(|err| mf("output buffer", err))?;
		let sample = mfplat.create_sample().map_err(|err| mf("output sample", err))?;
		unsafe { sample.AddBuffer(&buffer) }.map_err(|err| mf("output AddBuffer", err))?;

		let mut data = [MFT_OUTPUT_DATA_BUFFER {
			dwStreamID: 0,
			pSample: ManuallyDrop::new(Some(sample)),
			dwStatus: 0,
			pEvents: ManuallyDrop::new(None),
		}];
		let mut status = 0;
		let result = unsafe { self.transform.ProcessOutput(0, &mut data, &mut status) };
		// SAFETY: each slot is read out exactly once, taking over the reference the
		// call left in it, and `data` is not used again.
		let sample = ManuallyDrop::into_inner(unsafe { std::ptr::read(&data[0].pSample) });
		let _events = ManuallyDrop::into_inner(unsafe { std::ptr::read(&data[0].pEvents) });

		match result {
			Ok(()) => {}
			Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
			Err(err) => return Err(mf("ProcessOutput", err)),
		}

		let more = data[0].dwStatus & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32 != 0;
		let packet = match sample {
			Some(sample) => {
				let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|err| mf("output buffer", err))?;
				Bytes::copy_from_slice(Locked::new(&buffer)?.data())
			}
			None => Bytes::new(),
		};
		if packet.is_empty() {
			return Ok(more);
		}
		// Each frame codes to exactly one packet, which the producer stamps by order.
		let Some(owed) = self.owed.checked_sub(1) else {
			return Err(Error::Codec(
				"the Media Foundation AAC encoder returned more packets than it was given frames".into(),
			));
		};
		self.owed = owed;
		self.ready.push_back(Encoded::new(packet));
		Ok(true)
	}

	fn check(&self) -> Result<(), Error> {
		match &self.broken {
			Some(reason) => Err(Error::Codec(reason.clone())),
			None => Ok(()),
		}
	}
}

impl Backend for MediaFoundation {
	fn encode(&mut self, pcm: &[f32]) -> Result<(), Error> {
		self.check()?;
		let sample = self.sample(pcm)?;
		loop {
			match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
				Ok(()) => break,
				Err(err) if err.code() == MF_E_NOTACCEPTING => {
					// Refusing input with no output to hand back would refuse it forever.
					if !self.drain()? {
						return Err(Error::Codec(
							"the Media Foundation AAC encoder refused input with no output to drain".into(),
						));
					}
				}
				Err(err) => return Err(mf("ProcessInput", err)),
			}
		}
		self.submitted += 1;
		self.owed += 1;
		self.drain()?;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.check()?;
		// A drain restarts the stream, so skip it when nothing is held and the next
		// frame can continue this one.
		if self.owed == 0 {
			return Ok(());
		}
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
			self.transform
				.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
				.map_err(|err| mf("drain", err))?;
		}
		self.drain()?;
		if self.owed != 0 {
			return Err(Error::Codec(format!(
				"the Media Foundation AAC encoder kept {} packet(s) past its drain",
				self.owed
			)));
		}
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}
		Ok(())
	}

	fn reset(&mut self) {
		self.submitted = 0;
		self.owed = 0;
		self.ready.clear();
		if let Err(err) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) } {
			self.broken = Some(format!("Media Foundation flush: {err}"));
			return;
		}
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		match bitrate == self.bitrate {
			true => Ok(()),
			false => Err(Error::Unsupported(
				"the Media Foundation AAC encoder cannot change rate mid-stream".into(),
			)),
		}
	}

	fn bitrate(&self) -> u64 {
		self.bitrate
	}

	fn delay(&self) -> usize {
		0
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The WAVE channel mask for a layout the encoder takes: mono, stereo, or 5.1.
fn channel_mask(layout: Layout) -> Result<u32, Error> {
	match layout {
		Layout::Mono => Ok(0x4),
		Layout::Stereo => Ok(0x3),
		// Its surround pair at the back: the same channels in the same order as the
		// crate's side pair, and the mask AAC's channelConfiguration 6 decodes to.
		Layout::FivePointOne => Ok(0x3F),
		layout => Err(Error::Unsupported(format!(
			"the Media Foundation AAC encoder takes mono, stereo, or 5.1, not {layout:?}"
		))),
	}
}

/// One AAC-LC output type the encoder offers.
struct Offer {
	media: IMFMediaType,
	sample_rate: u32,
	channels: u32,
	bytes_per_second: u32,
}

impl Offer {
	fn bitrate(&self) -> u64 {
		u64::from(self.bytes_per_second) * 8
	}

	/// The offer coding `config`, refusing a rate, layout, or bitrate outside the table.
	fn choose(offers: Vec<Self>, config: &Config) -> Result<Self, Error> {
		let (sample_rate, channels) = (config.sample_rate, config.layout.channels());
		let (shape, others): (Vec<Self>, Vec<Self>) = offers
			.into_iter()
			.partition(|offer| offer.sample_rate == sample_rate && offer.channels == channels);
		if shape.is_empty() {
			let mut shapes: Vec<(u32, u32)> = others.iter().map(|offer| (offer.sample_rate, offer.channels)).collect();
			shapes.sort_unstable();
			shapes.dedup();
			let shapes: Vec<String> = shapes
				.iter()
				.map(|(rate, channels)| format!("{rate} Hz {channels}ch"))
				.collect();
			return Err(Error::Unsupported(format!(
				"the Media Foundation AAC encoder codes no {sample_rate} Hz {channels}ch AAC-LC (it offers {})",
				shapes.join(", ")
			)));
		}

		let mut rates: Vec<u64> = shape.iter().map(Self::bitrate).collect();
		rates.sort_unstable();
		rates.dedup();
		let wanted = match config.bitrate {
			Some(rate) => rate.as_bps(),
			None => {
				let target = DEFAULT_BPS_PER_CHANNEL * u64::from(channels);
				let fallback = *rates.last().expect("not empty");
				rates.iter().copied().find(|&rate| rate >= target).unwrap_or(fallback)
			}
		};
		shape
			.into_iter()
			.find(|offer| offer.bitrate() == wanted)
			.ok_or_else(|| {
				let rates: Vec<String> = rates.iter().map(u64::to_string).collect();
				Error::Unsupported(format!(
					"the Media Foundation AAC encoder codes {sample_rate} Hz {channels}ch AAC-LC at {} bps, not {wanted}",
					rates.join(", ")
				))
			})
	}
}

/// Every AAC-LC output type the encoder offers: its rate, channel, and bitrate
/// table. It offers HE-AAC types too, told apart by their profile level.
fn offered(transform: &IMFTransform) -> Result<Vec<Offer>, Error> {
	let mut offers = Vec::new();
	for index in 0.. {
		let media = match unsafe { transform.GetOutputAvailableType(0, index) } {
			Ok(media) => media,
			Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
			Err(err) => return Err(mf("GetOutputAvailableType", err)),
		};
		let get = |key, what| unsafe { media.GetUINT32(key) }.map_err(|err| mf(what, err));
		if !is_lc(get(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, "output profile level")?) {
			continue;
		}
		offers.push(Offer {
			sample_rate: get(&MF_MT_AUDIO_SAMPLES_PER_SECOND, "output sample rate")?,
			channels: get(&MF_MT_AUDIO_NUM_CHANNELS, "output channels")?,
			bytes_per_second: get(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, "output byte rate")?,
			media,
		});
	}
	Ok(offers)
}

/// Whether an audioProfileLevelIndication (ISO 14496-3 Table 1.14) names an AAC
/// Profile level, which codes AAC-LC alone: levels 1 to 5, then 6 and 7.
fn is_lc(level: u32) -> bool {
	matches!(level, 0x28..=0x2B | 0x50 | 0x51)
}

/// The AudioSpecificConfig the encoder's output type carries in `MF_MT_USER_DATA`.
fn asc_of(transform: &IMFTransform) -> Result<Vec<u8>, Error> {
	let media = unsafe { transform.GetOutputCurrentType(0) }.map_err(|err| mf("GetOutputCurrentType", err))?;
	let len = unsafe { media.GetBlobSize(&MF_MT_USER_DATA) }.map_err(|err| mf("output user data size", err))?;
	let mut blob = vec![0; len as usize];
	unsafe { media.GetBlob(&MF_MT_USER_DATA, &mut blob, None) }.map_err(|err| mf("output user data", err))?;
	match blob.get(WAVE_INFO..) {
		Some(asc) => Ok(asc.to_vec()),
		None => Err(Error::Codec(format!(
			"the Media Foundation AAC encoder's {len} byte user data holds no AudioSpecificConfig"
		))),
	}
}

/// A float sample as 16-bit PCM, clipped to full scale.
fn to_i16(sample: f32) -> i16 {
	(sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::decode::{Config as DecodeConfig, Decoder};
	use crate::encode::{Codec, Encoder, Input};

	fn config(sample_rate: u32, layout: Layout) -> Config {
		Config::from_input(Codec::Aac, &Input::new(sample_rate, layout))
	}

	/// A distinct tone per channel, so a channel landing in another's slot fails its
	/// comparison. The LFE's is low enough for the LFE element to keep.
	fn tones(layout: Layout) -> &'static [f32] {
		match layout {
			Layout::Mono => &[440.0],
			Layout::Stereo => &[440.0, 660.0],
			Layout::FivePointOne => &[300.0, 500.0, 700.0, 60.0, 900.0, 1100.0],
			layout => unreachable!("{layout:?}"),
		}
	}

	fn sines(sample_rate: u32, layout: Layout, frames: usize) -> Vec<f32> {
		let tones = tones(layout);
		(0..frames)
			.flat_map(|i| {
				let t = i as f32 / sample_rate as f32;
				tones
					.iter()
					.map(move |f| 0.4 * (2.0 * std::f32::consts::PI * f * t).sin())
			})
			.collect()
	}

	/// `decoded` against `input` on channel `channel`, in dB.
	fn snr(input: &[f32], decoded: &[f32], channels: usize, channel: usize) -> f32 {
		let (mut signal, mut noise) = (0.0f64, 0.0f64);
		for (a, b) in input.chunks(channels).zip(decoded.chunks(channels)) {
			let (a, b) = (f64::from(a[channel]), f64::from(b[channel]));
			signal += a * a;
			noise += (a - b) * (a - b);
		}
		(10.0 * (signal / noise).log10()) as f32
	}

	/// The output type's AudioSpecificConfig is the one the catalog synthesizes.
	#[test]
	fn codes_the_synthesized_asc() {
		for (rate, layout, asc) in [
			(48_000, Layout::Mono, [0x11, 0x88]),
			(48_000, Layout::Stereo, [0x11, 0x90]),
			(44_100, Layout::Stereo, [0x12, 0x10]),
			(48_000, Layout::FivePointOne, [0x11, 0xB0]),
		] {
			let config = config(rate, layout);
			let catalog = Encoder::new(&config).unwrap().catalog();
			assert_eq!(catalog.description.as_deref(), Some(&asc[..]), "{rate} {layout:?}");

			let backend = MediaFoundation::new(&config).unwrap();
			assert_eq!(asc_of(&backend.transform).unwrap(), asc, "{rate} {layout:?}");
		}
	}

	/// Each layout decodes back in step with the input, channel for channel, through
	/// the decoder Windows picks: symphonia for mono and stereo, Media Foundation for
	/// 5.1. A priming delay or a swapped channel would wreck the comparison.
	#[test]
	fn round_trips_through_the_platform_decoders() {
		for (layout, decoder) in [
			(Layout::Mono, "symphonia"),
			(Layout::Stereo, "symphonia"),
			(Layout::FivePointOne, "mediafoundation"),
		] {
			let (rate, channels) = (48_000, layout.channels() as usize);
			let mut encoder = Encoder::new(&config(rate, layout)).unwrap();
			assert_eq!(encoder.name(), NAME);
			assert_eq!(encoder.unsignaled_delay(), 0);

			let full = 24;
			let tail = 300;
			let frames = full * AAC_FRAME_SIZE + tail;
			let input = sines(rate, layout, frames);
			let (body, rest) = input.split_at(full * AAC_FRAME_SIZE * channels);
			let mut packets = Vec::new();
			for frame in body.chunks(AAC_FRAME_SIZE * channels) {
				packets.extend(encoder.encode_all(frame).unwrap());
			}
			let catalog = encoder.catalog();
			let finish = encoder.finish(rest).unwrap();
			assert_eq!(finish.discard_padding(), AAC_FRAME_SIZE - tail, "{layout:?}");
			packets.extend(finish.into_packets());
			assert_eq!(packets.len(), full + 1, "{layout:?}: one packet per frame");

			let mut dec = Decoder::new(&catalog, &DecodeConfig::default()).unwrap();
			assert_eq!(dec.name(), decoder, "{layout:?}");
			let mut decoded = Vec::new();
			for packet in &packets {
				decoded.extend(
					dec.decode_all(&packet.payload)
						.unwrap()
						.into_iter()
						.flat_map(|d| d.samples),
				);
			}
			decoded.extend(dec.flush_all().unwrap().into_iter().flat_map(|d| d.samples));
			assert_eq!(dec.layout(), layout);
			assert_eq!(decoded.len(), (full + 1) * AAC_FRAME_SIZE * channels, "{layout:?}");

			// The first frame decodes as a fade-in: the decoder has no previous frame
			// to overlap it with, and the encoder adds no priming to absorb that.
			let (input, decoded) = (
				&input[AAC_FRAME_SIZE * channels..],
				&decoded[AAC_FRAME_SIZE * channels..],
			);
			for channel in 0..channels {
				// A lag of one sample would hold the 440 Hz tone under 25 dB.
				let snr = snr(input, decoded, channels, channel);
				assert!(snr > 30.0, "{layout:?} channel {channel}: {snr:.1} dB");
			}
		}
	}

	/// The encoder codes only the rates, layouts, and bitrates it offers.
	#[test]
	fn refuses_outside_its_table() {
		let refused = |config: Config, wanted: &str| {
			let result = Encoder::new(&config);
			let message = result.as_ref().err().map(ToString::to_string);
			assert!(
				matches!(&result, Err(Error::Unsupported(msg)) if msg.contains(wanted)),
				"{message:?}"
			);
		};

		let stereo = || config(48_000, Layout::Stereo);
		refused(
			Config {
				bitrate: Some(moq_net::bandwidth::Rate::from_bps(100_000)),
				..stereo()
			},
			"128000",
		);
		refused(config(8_000, Layout::Stereo), "48000 Hz 2ch");
		for layout in [Layout::ThreePointZero, Layout::FivePointZero, Layout::SevenPointOne] {
			refused(config(48_000, layout), "mono, stereo, or 5.1");
		}

		let chosen = Encoder::new(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(96_000)),
			..stereo()
		})
		.unwrap();
		assert_eq!(chosen.catalog().bitrate, Some(96_000));
		assert_eq!(Encoder::new(&stereo()).unwrap().catalog().bitrate, Some(128_000));
	}

	/// The encoder holds two frames, a flush hands them back, and a reset drops them.
	#[test]
	fn flush_and_reset_settle_held_frames() {
		let mut encoder = Encoder::new(&config(48_000, Layout::Mono)).unwrap();
		let frame = sines(48_000, Layout::Mono, AAC_FRAME_SIZE);
		assert!(encoder.encode_all(&frame).unwrap().is_empty());
		assert!(encoder.encode_all(&frame).unwrap().is_empty());
		assert_eq!(encoder.encode_all(&frame).unwrap().len(), 1);
		assert_eq!(encoder.flush_all().unwrap().len(), 2);
		assert!(encoder.flush_all().unwrap().is_empty());

		assert!(encoder.encode_all(&frame).unwrap().is_empty());
		encoder.reset();
		assert!(encoder.flush_all().unwrap().is_empty());
		assert!(encoder.encode_all(&frame).unwrap().is_empty());
		assert_eq!(encoder.flush_all().unwrap().len(), 1);

		let bitrate = encoder.bitrate();
		encoder.set_bitrate(bitrate).unwrap();
		let err = encoder.set_bitrate(moq_net::bandwidth::Rate::from_bps(bitrate.as_bps() * 2));
		assert!(matches!(err, Err(Error::Unsupported(_))));
	}
}
