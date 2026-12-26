//! Audio decoder front end.
//!
//! Mirror of [`encode::Encoder`](crate::encode::Encoder): opens a
//! [backend](super::backend::Backend) for the catalog codec and trims its
//! startup delay, producing interleaved `f32` PCM.

use super::Decoded;
use super::backend;
use crate::{Error, Layout};

/// Decoder backend selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
	/// Prefer a platform decoder, falling back to software.
	#[default]
	Auto,
	/// Require a software backend.
	Software,
}

/// Low-level decoder configuration.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Backend selection policy.
	pub backend: Backend,
}

impl Config {
	/// Select the available backend automatically.
	pub fn new() -> Self {
		Self::default()
	}
}

/// Decodes codec packets into interleaved `f32` PCM.
///
/// The bring-your-own-payload layer under [`Consumer`](super::Consumer): use it
/// when the packets don't come from a plain track subscription.
pub struct Decoder {
	backend: Box<dyn backend::Backend>,
	/// Startup delay in native-rate frames, and how much of it is left to trim.
	delay: usize,
	delay_remaining: usize,
}

impl Decoder {
	#[cfg(test)]
	pub(super) fn from_backend(backend: Box<dyn backend::Backend>) -> Self {
		let delay = backend.delay();
		Self {
			backend,
			delay,
			delay_remaining: delay,
		}
	}
	/// Compiled playback candidates for this catalog entry, before probing any device.
	pub fn candidates(catalog: &hang::catalog::AudioConfig) -> Vec<&'static str> {
		backend::available_names(catalog)
	}

	/// Build a decoder from a catalog [`AudioConfig`](hang::catalog::AudioConfig).
	///
	/// Opus decodes at 48 kHz with the pre-skip and gain its OpusHead
	/// `description` declares, refusing a malformed head; without a description
	/// it takes the catalog's channel count and applies neither. PCM uses the
	/// catalog fields directly and requires an absent `description`. AAC reads
	/// its AudioSpecificConfig; without one, legacy and LOC packets carry ADTS headers,
	/// while demuxed CMAF samples remain raw. Software decodes AAC-LC up to
	/// 7.1, HE-AAC v1 and v2 that the config signals, and AC-3 and E-AC-3 one presentation
	/// period per packet; on macOS and iOS, AudioToolbox also decodes MP3 and FLAC (whose
	/// `description` is its `fLaC` header).
	pub fn new(catalog: &hang::catalog::AudioConfig, config: &Config) -> Result<Self, Error> {
		let backend = backend::open(catalog, config)?;
		let delay = backend.delay();
		Ok(Self {
			backend,
			delay,
			delay_remaining: delay,
		})
	}

	/// The decoder backend name in use, e.g. `"libopus"`, `"symphonia"`, or `"mediafoundation"`.
	pub fn name(&self) -> &str {
		self.backend.name()
	}

	/// The rate the codec decodes at, which may differ from the catalog's.
	pub fn sample_rate(&self) -> u32 {
		self.backend.sample_rate()
	}

	/// The PCM layout the codec decodes to.
	pub fn layout(&self) -> Layout {
		self.backend.layout()
	}

	/// Reset codec history and reapply startup delay for a new discontinuous epoch.
	pub fn reset(&mut self) -> Result<(), Error> {
		self.backend.reset()?;
		self.reapply_delay();
		Ok(())
	}

	/// Reapply catalog startup delay for a new playhead epoch without resetting codec prediction.
	pub(super) fn reapply_delay(&mut self) {
		self.delay_remaining = self.delay;
	}

	/// Whether an empty packet now conceals one lost packet.
	pub(super) fn conceals(&self) -> bool {
		self.backend.conceals()
	}

	/// How much startup delay is still to be trimmed, in native-rate frames.
	///
	/// Trimmed samples are media the packet covered even though nothing came out of
	/// it, so a caller tracking where a packet ends has to add back whatever this
	/// dropped across the call.
	pub(super) fn delay_remaining(&self) -> usize {
		self.delay_remaining
	}

	/// Submit one packet, whose interleaved `f32` PCM [`receive`](Self::receive)
	/// returns.
	///
	/// Every packet comes out as exactly one output, in order. A codec that
	/// pipelines (Media Foundation, and oxideav on an E-AC-3 period whose enhanced
	/// coupling looks ahead) holds a packet's samples past later packets; libopus,
	/// PCM, symphonia, and AudioToolbox ready each packet's at once. Call
	/// [`flush`](Self::flush) after the last packet for whatever is still held.
	///
	/// A packet the codec rejects returns [`Error::Decode`] (or [`Error::Misaligned`] for a PCM
	/// packet that is not a whole number of frames) and leaves the decoder usable for the next
	/// one; any other error ends it.
	///
	/// An empty Opus packet marks one lost packet and conceals as much audio as the
	/// last packet that decoded held, so a lost 20 ms packet yields 20 ms. It is
	/// refused with [`Error::Decode`] before any packet has decoded since the last
	/// [`reset`](Self::reset), since there is no length to conceal. Loss during DTX
	/// remains classified as DTX, while loss during active audio remains active.
	pub fn decode(&mut self, packet: &[u8]) -> Result<(), Error> {
		self.submit(packet)?.map_err(|backend::Rejected(err)| err)
	}

	/// [`decode`](Self::decode), with a rejected packet kept apart from an error that ends
	/// the decoder, for the [`Consumer`](super::Consumer) to drop.
	pub(super) fn submit(&mut self, packet: &[u8]) -> Result<backend::Submitted, Error> {
		self.backend.decode(packet)
	}

	/// Pop the oldest ready output in stream order, with its codec activity and
	/// any startup delay left trimmed off, or `None` while the codec holds the rest.
	///
	/// Call until `None` after each [`decode`](Self::decode) or [`flush`](Self::flush).
	pub fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		let Some(mut output) = self.backend.receive()? else {
			return Ok(None);
		};
		let channels = self.backend.layout().channels() as usize;
		let trim = self.delay_remaining.min(output.samples.len() / channels);
		if trim > 0 {
			output.samples.drain(..trim * channels);
			self.delay_remaining -= trim;
		}
		Ok(Some(output))
	}

	/// Mark the end of input, once the stream has ended or before a boundary its
	/// output has to respect, so [`receive`](Self::receive) returns every output
	/// the codec still holds. Packets decoded afterwards start new input.
	pub fn flush(&mut self) -> Result<(), Error> {
		self.backend.flush()
	}

	/// Submit `packet` and take every output it readied.
	#[cfg(test)]
	pub(crate) fn decode_all(&mut self, packet: &[u8]) -> Result<Vec<Decoded>, Error> {
		self.decode(packet)?;
		self.ready()
	}

	/// Flush and take every output the codec held.
	#[cfg(test)]
	pub(crate) fn flush_all(&mut self) -> Result<Vec<Decoded>, Error> {
		self.flush()?;
		self.ready()
	}

	#[cfg(test)]
	fn ready(&mut self) -> Result<Vec<Decoded>, Error> {
		std::iter::from_fn(|| self.receive().transpose()).collect()
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	/// Three consecutive AAC-LC frames of a 440 Hz full-scale sine, mono at
	/// 44.1 kHz, and the AudioSpecificConfig that opens them. Generated with:
	///
	/// ```text
	/// ffmpeg -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=0.2" -af volume=8 -ac 1 -c:a aac -b:a 32k -f adts sine.aac
	/// ```
	///
	/// then stripping the ADTS header off each frame, since the wire carries raw
	/// AAC. These are frames 2 to 4, past the encoder's priming. lavfi's sine is
	/// an eighth of full scale, which is what the volume filter is undoing.
	const AAC_DESCRIPTION: &[u8] = b"\x12\x08";

	const AAC_FRAMES: [&[u8]; 3] = [
		b"\x01\x52\xf2\x8b\x1a\xd7\x8e\x7b\xfd\xa7\xef\xe7\xe3\x55\xd3\x4d\x2f\x55\x2e\x47\x1c\x92\x49\x11\x20\x77\x3f\xbe\x74\xdd\x99\xb3\x7b\xfb\x90\xc9\xf0\x61\x9f\xdc\x0c\x9f\x06\x19\xfd\xe1\x1f\x1f\x00\x67\xf7\x03\x87\xc0\x19\xfd\xc0\xc9\xf0\x07",
		b"\x01\x1e\x32\x89\xe2\x9d\x6b\x33\xe7\xff\xe2\xfe\xbf\xfa\xff\xe7\x2f\x8b\xd5\xd5\xe7\x5f\x3f\x59\xeb\xf1\xcb\xba\xa5\x5e\x52\x4a\xbd\x8d\x74\x50\x8c\x08\xa8\xa0\xd4\x51\x40\xa1\x86\x5d\x06\xb4\x6c\x32\xe6\x25\x9a\x66\x75\xcd\xf9\xbf\x6f\x83\xb7\x53\x80",
		b"\x01\x1e\x32\x8a\x22\x7d\x40\x87\x48\xdb\xdf\xff\xf9\x4f\xff\x87\xde\xef\x8b\xeb\x1e\x77\x5d\xfc\x67\x8f\x8c\x77\x8a\xd6\x29\x96\x1f\x29\xe7\x39\xd4\x53\xcf\x3c\xf3\xce\x79\xd4\x27\x9c\xf5\x65\x2a\x9b\xe9\x80\xb7\xba\xa9\xf9\x58\xc7\x3c\x58\x27\x8a\x60\xa1\x57",
	];

	/// The software tier alone, so these AAC tests keep testing symphonia should a
	/// platform decoder ever take mono or stereo AAC-LC.
	fn symphonia() -> Config {
		Config {
			backend: Backend::Software,
		}
	}

	fn aac_catalog() -> hang::catalog::AudioConfig {
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 44_100, 1);
		catalog.description = Some(bytes::Bytes::from_static(AAC_DESCRIPTION));
		catalog
	}

	/// Decodes each byte to one mono sample of its value, and pipelines like a
	/// platform decoder: it holds every other packet's output and releases it with
	/// the next, so submissions alternate between readying no output and two.
	struct Pipelined {
		held: Option<Decoded>,
		ready: std::collections::VecDeque<Decoded>,
	}

	/// Frames of startup delay [`Pipelined`] declares.
	const PIPELINED_DELAY: usize = 3;

	impl backend::Backend for Pipelined {
		fn decode(&mut self, packet: &[u8]) -> Result<backend::Submitted, Error> {
			let output = Decoded {
				samples: packet.iter().map(|&byte| f32::from(byte)).collect(),
				activity: crate::Activity::Active,
			};
			match self.held.take() {
				Some(held) => self.ready.extend([held, output]),
				None => self.held = Some(output),
			}
			Ok(Ok(()))
		}

		fn receive(&mut self) -> Result<Option<Decoded>, Error> {
			Ok(self.ready.pop_front())
		}

		fn flush(&mut self) -> Result<(), Error> {
			self.ready.extend(self.held.take());
			Ok(())
		}

		fn reset(&mut self) -> Result<(), Error> {
			self.held = None;
			self.ready.clear();
			Ok(())
		}

		fn sample_rate(&self) -> u32 {
			48_000
		}

		fn layout(&self) -> Layout {
			Layout::Mono
		}

		fn delay(&self) -> usize {
			PIPELINED_DELAY
		}

		fn name(&self) -> &str {
			"pipelined"
		}
	}

	fn pipelined() -> Decoder {
		Decoder {
			backend: Box::new(Pipelined {
				held: None,
				ready: Default::default(),
			}),
			delay: PIPELINED_DELAY,
			delay_remaining: PIPELINED_DELAY,
		}
	}

	fn samples(outputs: Vec<Decoded>) -> Vec<Vec<f32>> {
		outputs.into_iter().map(|output| output.samples).collect()
	}

	/// Held output comes back in order, the startup delay is trimmed across
	/// outputs as they emerge rather than as packets arrive, and `flush` returns
	/// the tail while leaving the decoder usable.
	#[test]
	fn held_output_is_trimmed_in_order_and_flushed() {
		let mut decoder = pipelined();
		assert!(decoder.decode_all(&[1, 1]).unwrap().is_empty());
		assert_eq!(decoder.delay_remaining(), PIPELINED_DELAY, "nothing emerged to trim");

		// Three frames of delay take all of the first output and one of the second.
		assert_eq!(samples(decoder.decode_all(&[2, 2]).unwrap()), [vec![], vec![2.0]]);
		assert_eq!(decoder.delay_remaining(), 0);

		assert!(decoder.decode_all(&[3, 3]).unwrap().is_empty());
		assert_eq!(samples(decoder.flush_all().unwrap()), [vec![3.0, 3.0]]);
		assert!(decoder.flush_all().unwrap().is_empty());

		assert!(decoder.decode_all(&[4]).unwrap().is_empty());
		assert_eq!(samples(decoder.decode_all(&[5]).unwrap()), [vec![4.0], vec![5.0]]);
	}

	/// A reset drops held output and reapplies the startup delay to what follows.
	#[test]
	fn reset_drops_held_output() {
		let mut decoder = pipelined();
		assert!(decoder.decode_all(&[1; 4]).unwrap().is_empty());
		assert_eq!(samples(decoder.decode_all(&[2; 4]).unwrap()), [vec![1.0], vec![2.0; 4]]);
		assert!(decoder.decode_all(&[3; 4]).unwrap().is_empty());

		decoder.reset().unwrap();
		assert!(decoder.flush_all().unwrap().is_empty());
		assert!(decoder.decode_all(&[4; 4]).unwrap().is_empty());
		assert_eq!(samples(decoder.flush_all().unwrap()), [vec![4.0]]);
	}

	/// The published `Decoder` was unwind safe before it boxed a backend; keep it so.
	#[test]
	fn decoder_is_unwind_safe() {
		fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
		assert_unwind_safe::<Decoder>();
	}

	/// What `Auto` opens mono and stereo AAC-LC with: AudioToolbox on Apple
	/// platforms and symphonia everywhere else, never Media Foundation.
	const AAC_LC_AUTO: &str = if cfg!(any(target_os = "macos", target_os = "ios")) {
		"audiotoolbox"
	} else {
		"symphonia"
	};

	#[test]
	fn aac_decodes_a_sine() {
		for (config, name) in [(symphonia(), "symphonia"), (Config::default(), AAC_LC_AUTO)] {
			let mut decoder = Decoder::new(&aac_catalog(), &config).unwrap();
			assert_eq!(decoder.name(), name);
			assert_eq!(decoder.sample_rate(), 44_100);
			assert_eq!(decoder.layout(), Layout::Mono);

			let decoded: Vec<Vec<f32>> = AAC_FRAMES
				.iter()
				.map(|frame| crate::single(decoder.decode_all(frame).unwrap()).samples)
				.collect();

			// AAC-LC frames are 1024 samples each, whatever the packet size.
			for pcm in &decoded {
				assert_eq!(pcm.len(), 1024, "{name}");
			}

			// The first frame is missing the previous frame's overlap, so measure the
			// last one. ffmpeg decodes this same frame to 0.744 RMS, near the 0.707 of
			// an ideal full-scale sine.
			let last = decoded.last().unwrap();
			let rms = (last.iter().map(|s| s * s).sum::<f32>() / last.len() as f32).sqrt();
			assert!(
				(0.65..0.8).contains(&rms),
				"{name}: expected a full-scale sine, got {rms} RMS"
			);
		}
	}

	/// Mono and stereo AAC-LC never loads Media Foundation: Windows decodes it in
	/// software, and Apple platforms through AudioToolbox.
	#[test]
	fn plain_aac_lc_skips_media_foundation() {
		let stereo = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
		for catalog in [aac_catalog(), stereo] {
			let decoder = Decoder::new(&catalog, &Config::default()).unwrap();
			assert_eq!(decoder.name(), AAC_LC_AUTO, "{catalog:?}");
		}
	}

	#[test]
	fn aac_reports_a_truncated_packet_as_decode() {
		for config in [symphonia(), Config::default()] {
			let mut decoder = Decoder::new(&aac_catalog(), &config).unwrap();

			let truncated = &AAC_FRAMES[0][..16];
			let refused = decoder.decode(truncated);
			assert!(
				matches!(refused, Err(Error::Decode(_))),
				"{}: {refused:?}",
				decoder.name()
			);

			// A refused packet leaves the decoder usable.
			let pcm = crate::single(decoder.decode_all(AAC_FRAMES[0]).unwrap()).samples;
			assert_eq!(pcm.len(), 1024);
		}
	}

	#[test]
	fn aac_without_a_description_refuses_raw_packets() {
		let mut catalog = aac_catalog();
		catalog.description = None;

		let mut decoder = Decoder::new(&catalog, &symphonia()).unwrap();
		assert_eq!(decoder.sample_rate(), 44_100);
		assert!(matches!(decoder.decode(AAC_FRAMES[0]), Err(Error::Decode(_))));
	}

	#[test]
	fn aac_without_a_description_decodes_adts() {
		let mut catalog = aac_catalog();
		catalog.description = None;
		for crc in [false, true] {
			let mut adts = Decoder::new(&catalog, &symphonia()).unwrap();
			let mut raw = Decoder::new(&aac_catalog(), &symphonia()).unwrap();
			for frame in AAC_FRAMES {
				let len = frame.len() + if crc { 9 } else { 7 };
				let mut packet = vec![
					0xff,
					if crc { 0xf0 } else { 0xf1 },
					0x50,
					0x40 | (len >> 11) as u8,
					(len >> 3) as u8,
					((len & 7) << 5) as u8 | 0x1f,
					0xfc,
				];
				if crc {
					packet.extend_from_slice(&[0, 0]);
				}
				packet.extend_from_slice(frame);
				let got = crate::single(adts.decode_all(&packet).unwrap()).samples;
				let expected = crate::single(raw.decode_all(frame).unwrap()).samples;
				assert!(got == expected, "ADTS framing changed decoded PCM");
				for altered in [2, 3, 6] {
					let mut invalid = packet.clone();
					invalid[altered] ^= if altered == 2 {
						4
					} else if altered == 3 {
						0xc0
					} else {
						1
					};
					assert!(matches!(adts.decode(&invalid), Err(Error::Decode(_))));
				}
				assert!(matches!(
					adts.decode(&packet[..packet.len() - 1]),
					Err(Error::Decode(_))
				));
			}
		}
	}

	#[test]
	fn cmaf_aac_samples_remain_raw_without_a_catalog_description() {
		let mut catalog = aac_catalog();
		catalog.description = None;
		catalog.container = hang::catalog::Container::Cmaf {
			init: bytes::Bytes::new(),
		};
		let mut decoder = Decoder::new(&catalog, &symphonia()).unwrap();
		assert_eq!(
			crate::single(decoder.decode_all(AAC_FRAMES[0]).unwrap()).samples.len(),
			1024
		);
	}

	/// A packet libopus rejects is that packet's problem, not the
	/// configuration's. The distinction is what lets a consumer drop the frame and
	/// keep the subscription instead of ending the stream over one bad packet.
	#[test]
	fn opus_reports_a_rejected_packet_as_decode() {
		let head = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap();
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		catalog.description = Some(head);

		let mut decoder = Decoder::new(&catalog, &Config::default()).unwrap();

		// Not a valid TOC byte sequence: libopus reports OPUS_INVALID_PACKET.
		assert!(matches!(decoder.decode(&[0xFF; 3]), Err(Error::Decode(_))));
	}

	/// Real Opus: 20 ms packets of a continuous 440 Hz sine, mono, from libopus
	/// with its 312-sample lookahead.
	pub(crate) fn opus_packets(count: usize) -> Vec<bytes::Bytes> {
		let mut encoder = crate::encode::Encoder::new(&crate::encode::Config::new(48_000, Layout::Mono)).unwrap();
		let frames = encoder.frame_size();
		(0..count)
			.map(|packet| {
				let pcm: Vec<f32> = (packet * frames..(packet + 1) * frames)
					.map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5)
					.collect();
				crate::single(encoder.encode_all(&pcm).unwrap()).payload
			})
			.collect()
	}

	/// A catalog shaped like an import's: the OpusHead input rate as the catalog rate.
	pub(crate) fn opus_catalog(head: moq_mux::codec::opus::Config) -> hang::catalog::AudioConfig {
		let mut catalog =
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, head.sample_rate, head.channel_count);
		catalog.description = Some(head.encode().unwrap());
		catalog
	}

	fn rms(samples: &[f32]) -> f32 {
		(samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
	}

	/// The OpusHead input rate is metadata: 44.1 kHz and unknown (0) are valid
	/// heads, and no input rate changes the 48 kHz clock the packets decode on.
	#[test]
	fn opus_decodes_at_48k_whatever_the_input_rate() {
		let packets = opus_packets(2);
		for input_rate in [0, 8_000, 24_000, 44_100, 48_000, 96_000] {
			let head = moq_mux::codec::opus::Config::new(input_rate, 1).with_pre_skip(312);
			let mut decoder = Decoder::new(&opus_catalog(head), &Config::default()).unwrap();
			assert_eq!(decoder.sample_rate(), 48_000, "input rate {input_rate}");

			// The pre-skip is 48 kHz samples, trimmed once.
			assert_eq!(
				crate::single(decoder.decode_all(&packets[0]).unwrap()).samples.len(),
				960 - 312
			);
			assert_eq!(
				crate::single(decoder.decode_all(&packets[1]).unwrap()).samples.len(),
				960
			);
		}
	}

	/// One lost packet conceals one packet's worth of audio, not the 120 ms
	/// libopus would fill given the whole buffer.
	#[test]
	fn opus_conceals_the_length_of_the_last_packet() {
		let packets = opus_packets(3);
		let mut decoder = Decoder::new(
			&opus_catalog(moq_mux::codec::opus::Config::new(48_000, 1)),
			&Config::default(),
		)
		.unwrap();

		// Nothing decoded yet, so there is no length to conceal.
		assert!(matches!(decoder.decode(&[]), Err(Error::Decode(_))));

		for packet in &packets {
			crate::single(decoder.decode_all(packet).unwrap());
		}
		assert!(decoder.conceals());
		assert_eq!(crate::single(decoder.decode_all(&[]).unwrap()).samples.len(), 960);

		// Concealment doesn't change the length: the next loss is the same size.
		assert_eq!(crate::single(decoder.decode_all(&[]).unwrap()).samples.len(), 960);
	}

	/// A `Voice` encoder at `bitrate`, and the packets it codes from `frames` of a 440 Hz
	/// sine at 0.35 RMS followed by `silent` frames of silence.
	fn voice(bitrate: u64, frames: usize, silent: usize) -> (crate::encode::Encoder, Vec<crate::encode::Encoded>) {
		let mut encoder = crate::encode::Encoder::new(&crate::encode::Config {
			kind: Some(crate::encode::Kind::Voice),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(bitrate)),
			..crate::encode::Config::new(48_000, Layout::Mono)
		})
		.unwrap();
		let size = encoder.frame_size();
		let packets = (0..frames + silent)
			.map(|frame| {
				let pcm: Vec<f32> = (frame * size..(frame + 1) * size)
					.map(|i| match frame < frames {
						true => (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5,
						false => 0.0,
					})
					.collect();
				crate::single(encoder.encode_all(&pcm).unwrap())
			})
			.collect();
		(encoder, packets)
	}

	/// SILK and hybrid conceal a loss by fading the audio before it, as C libopus does,
	/// rather than at full scale; a reset leaves nothing to conceal from.
	#[test]
	fn opus_conceals_silk_and_hybrid() {
		// RFC 6716 §3.1: TOC configurations 0 to 11 are SILK, 12 to 15 hybrid.
		for (bitrate, modes) in [(12_000, 0..12), (32_000, 12..16)] {
			let (encoder, packets) = voice(bitrate, 10, 0);
			let mut decoder = Decoder::new(&encoder.catalog(), &Config::default()).unwrap();
			let mut last = Vec::new();
			for packet in &packets {
				assert!(
					modes.contains(&(packet.payload[0] >> 3)),
					"{bitrate}: mode {}",
					packet.payload[0] >> 3
				);
				last = crate::single(decoder.decode_all(&packet.payload).unwrap()).samples;
			}
			let level = rms(&last);
			assert!(decoder.conceals());

			let concealed: Vec<f32> = (0..5)
				.map(|_| rms(&crate::single(decoder.decode_all(&[]).unwrap()).samples))
				.collect();
			// Saturated concealment reads about 1.0 RMS.
			assert!(
				concealed.iter().all(|&rms| rms < 1.5 * level),
				"{bitrate}: {level} then {concealed:?}"
			);
			assert!(
				concealed[0] > 0.2 * level,
				"{bitrate}: concealed silence, {concealed:?}"
			);
			assert!(concealed[4] < 0.5 * concealed[0], "{bitrate}: no fade, {concealed:?}");

			decoder.reset().unwrap();
			assert!(!decoder.conceals());
			assert!(matches!(decoder.decode(&[]), Err(Error::Decode(_))));
		}
	}

	/// libopus decodes a SILK or hybrid DTX packet as a loss, playing quiet comfort noise
	/// rather than the full-scale noise a broken concealment would.
	#[test]
	fn opus_silk_dtx_is_quiet() {
		for bitrate in [12_000, 32_000] {
			let (encoder, packets) = voice(bitrate, 10, 40);
			let mut decoder = Decoder::new(&encoder.catalog(), &Config::default()).unwrap();
			let mut dtx = 0;
			for packet in &packets {
				let decoded = crate::single(decoder.decode_all(&packet.payload).unwrap());
				if packet.payload.len() <= 2 {
					dtx += 1;
					assert!(decoded.activity.is_dtx());
					let peak = decoded.samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
					assert!(
						peak < 0.05,
						"{bitrate}: DTX packet {:?} peaks at {peak}",
						packet.payload
					);
				}
			}
			assert!(dtx > 10, "{bitrate}: only {dtx} DTX packets");
		}
	}

	#[test]
	fn opus_applies_the_declared_gain() {
		let packets = opus_packets(5);
		let decode = |output_gain: i16| {
			let mut head = moq_mux::codec::opus::Config::new(48_000, 1);
			head.output_gain = output_gain;
			let mut decoder = Decoder::new(&opus_catalog(head), &Config::default()).unwrap();
			let mut last = Vec::new();
			for packet in &packets {
				last = crate::single(decoder.decode_all(packet).unwrap()).samples;
			}
			// A reset after loss keeps the gain.
			decoder.reset().unwrap();
			let reset = crate::single(decoder.decode_all(&packets[4]).unwrap()).samples;
			(rms(&last), rms(&reset))
		};

		// -6.02 dB in Q7.8 halves the amplitude.
		let (plain, plain_reset) = decode(0);
		let (quiet, quiet_reset) = decode(-1541);
		assert!((quiet / plain - 0.5).abs() < 0.001, "gain ratio {}", quiet / plain);
		assert!(
			(quiet_reset / plain_reset - 0.5).abs() < 0.001,
			"gain ratio after reset {}",
			quiet_reset / plain_reset
		);
	}

	/// A present description is the stream's configuration, so a broken one is
	/// refused rather than replaced by the catalog's fields.
	#[test]
	fn opus_refuses_a_malformed_description() {
		let valid = moq_mux::codec::opus::Config::new(48_000, 2).encode().unwrap().to_vec();
		let mut version = valid.clone();
		version[8] = 16;
		let mut channels = valid.clone();
		channels[9] = 3;
		let mut signature = valid.clone();
		signature[0] = b'X';
		// Family 1 promising a table that is not there.
		let mut table = valid.clone();
		table[18] = 1;

		for (name, description) in [
			("truncated", valid[..18].to_vec()),
			("empty", Vec::new()),
			("signature", signature),
			("version", version),
			("channels", channels),
			("table", table),
		] {
			let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			catalog.description = Some(description.into());
			assert!(
				matches!(Decoder::new(&catalog, &Config::default()), Err(Error::Unsupported(_))),
				"{name}"
			);
		}
	}

	/// Without a description the catalog shapes the stream, which has no pre-skip.
	#[test]
	fn opus_decodes_without_a_description() {
		let packets = opus_packets(1);
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 24_000, 1);
		let mut decoder = Decoder::new(&catalog, &Config::default()).unwrap();
		assert_eq!(decoder.sample_rate(), 48_000);
		assert_eq!(
			crate::single(decoder.decode_all(&packets[0]).unwrap()).samples.len(),
			960
		);

		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 6);
		assert!(matches!(
			Decoder::new(&catalog, &Config::default()),
			Err(Error::Unsupported(_))
		));
	}

	#[test]
	fn pcm_rejects_incomplete_channel_frame() {
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 2);
		let mut decoder = Decoder::new(&catalog, &Config::default()).unwrap();

		assert!(matches!(
			decoder.decode(&[]),
			Err(Error::Misaligned { got: 0, expected: 8 })
		));
		assert!(matches!(
			decoder.decode(&[0; 4]),
			Err(Error::Misaligned { got: 4, expected: 8 })
		));
		decoder.decode(&[0; 8]).unwrap();
	}

	#[test]
	fn decoder_rejects_unknown_codec() {
		let catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Unknown("future".into()), 48_000, 2);

		assert!(matches!(
			Decoder::new(&catalog, &Config::default()),
			Err(Error::Unsupported(_))
		));
	}

	#[test]
	fn pcm_rejects_incorrect_catalog_bitrate() {
		let mut catalog = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, 48_000, 2);
		catalog.bitrate = Some(1);

		assert!(matches!(
			Decoder::new(&catalog, &Config::default()),
			Err(Error::Unsupported(_))
		));
	}
}
