//! Audio encoder front end.
//!
//! [`Encoder`] checks [`Config`] against the codec, opens a
//! [backend](super::backend::Backend) for it, and owns what every backend of a
//! codec shares: framing, the terminal drain, and the catalog entry.

use std::str::FromStr;
use std::time::Duration;

use bytes::Bytes;

use super::Encoded;
use super::backend;
use crate::opus;
use crate::pcm;
use crate::{Error, Format, Layout};

/// Samples per channel in one AAC-LC frame.
pub(super) const AAC_FRAME_SIZE: usize = 1024;

/// The audioObjectType of AAC-LC (ISO 14496-3 Table 1.17), `mp4a.40.2`.
const AAC_LC: u8 = 2;

/// The widest sample rate an AudioSpecificConfig can name: the escape from the
/// frequency table is a 24-bit field.
const AAC_MAX_SAMPLE_RATE: u32 = 0xFF_FFFF;

/// Output audio codec. `#[non_exhaustive]` so new codecs can be added without
/// breaking external `match`es.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
	/// Opus (RFC 6716), and the default.
	#[default]
	Opus,
	/// Uncompressed interleaved little-endian IEEE-754 binary32 PCM.
	Pcm,
	/// AAC-LC (`mp4a.40.2`), through the platform's encoder. A host without one
	/// refuses it at construction.
	Aac,
}

impl Codec {
	/// Canonical lowercase identifier, matching the WebCodecs / RFC catalog
	/// string. Used as the wire/FFI codec name everywhere.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Opus => "opus",
			Self::Pcm => "pcm",
			Self::Aac => "aac",
		}
	}
}

impl std::fmt::Display for Codec {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

impl FromStr for Codec {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"opus" => Ok(Self::Opus),
			"pcm" => Ok(Self::Pcm),
			"aac" => Ok(Self::Aac),
			other => Err(Error::Unsupported(format!("unknown codec: {other}"))),
		}
	}
}

/// Encoder backend selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
	/// Prefer a platform encoder, falling back to software.
	#[default]
	Auto,
	/// Require a software backend.
	Software,
}

/// What the audio carries, which tunes the codec for it.
///
/// Mirrors `@moq/publish`'s audio source `kind`. Only Opus uses it; PCM and AAC
/// encode the same either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// Speech, such as a microphone: Opus codes it as VoIP voice, and a
	/// [`Producer`](super::Producer) sends nothing while the talker is silent.
	///
	/// libopus decides what is silence, through its discontinuous transmission.
	/// The bare [`Encoder`] returns its packets as they are, a no-transmit packet
	/// for most silent frames; the producer declares the end of speech at the
	/// first one, as a mute does, drops the rest of the silence, and opens a new
	/// group when speech resumes.
	Voice,
	/// Music or mixed content, such as a screen share: Opus codes it as music.
	Music,
}

/// PCM supplied to [`Producer::write`](super::Producer::write).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Input {
	/// How samples are packed in each buffer.
	pub format: Format,
	/// Samples per second per channel.
	pub sample_rate: u32,
	/// Speaker meaning and channel order.
	pub layout: Layout,
}

impl Input {
	/// Describe interleaved `f32` PCM at `sample_rate` in `layout`.
	pub fn new(sample_rate: u32, layout: Layout) -> Self {
		Self {
			format: Format::F32,
			sample_rate,
			layout,
		}
	}
}

impl Default for Input {
	fn default() -> Self {
		Self::new(48_000, Layout::Stereo)
	}
}

/// Audio codec config shared by [`Encoder`] and [`Producer`](super::Producer).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Output codec. Defaults to [`Codec::Opus`].
	pub codec: Codec,
	/// Sample rate accepted by the codec.
	pub sample_rate: u32,
	/// Layout accepted by the codec.
	///
	/// AAC takes the layouts its channelConfiguration names: mono, stereo, 3.0,
	/// 4.0, 5.0, 5.1, and 7.1. Windows' Media Foundation encoder codes mono,
	/// stereo, and 5.1 of those.
	pub layout: Layout,
	/// Bitrate in bits per second. `None` lets the codec pick. PCM requires
	/// `None` because its bitrate is fixed by the sample rate and channel count.
	/// AAC through Media Foundation takes only a bitrate its encoder offers for
	/// the rate and layout, and refuses any other.
	///
	/// Rates too low for Opus to code anything at the chosen
	/// [`frame_duration`](Self::frame_duration) are rejected. The floor is 1200
	/// bps at the default 20 ms, rises for shorter frames, and is 2400 bps for
	/// frames of 10 ms and longer.
	pub bitrate: Option<moq_net::bandwidth::Rate>,
	/// What the audio carries, or `None` when unknown, which leaves Opus at
	/// libopus's defaults.
	pub kind: Option<Kind>,
	/// Encoded frame duration. Opus accepts 2.5 / 5 / 10 / 20 / 40 / 60 ms.
	/// PCM accepts any duration of at least a microsecond, the unit packets are
	/// stamped in, containing a whole number of samples. AAC frames
	/// are 1024 samples, so it accepts the duration that rounds to that at
	/// [`sample_rate`](Self::sample_rate), which [`from_input`](Self::from_input)
	/// fills in.
	pub frame_duration: Duration,
	/// Which encoder implementation to use.
	pub backend: Backend,
}

impl Config {
	/// Build default Opus config for `sample_rate` and `layout`, in 20 ms packets.
	pub fn new(sample_rate: u32, layout: Layout) -> Self {
		Self {
			codec: Codec::default(),
			sample_rate,
			layout,
			bitrate: None,
			kind: None,
			frame_duration: Duration::from_millis(20),
			backend: Backend::Auto,
		}
	}

	/// Derive concrete codec config from source PCM.
	pub fn from_input(codec: Codec, input: &Input) -> Self {
		let sample_rate = match codec {
			Codec::Opus => opus::pick_rate(input.sample_rate),
			Codec::Pcm | Codec::Aac => input.sample_rate,
		};
		let defaults = Self::new(sample_rate, input.layout);
		let frame_duration = match codec {
			Codec::Aac => aac_frame_duration(sample_rate),
			Codec::Opus | Codec::Pcm => defaults.frame_duration,
		};
		Self {
			codec,
			frame_duration,
			..defaults
		}
	}

	/// Check the config against the codec, returning its frame size.
	///
	/// Codec rules live here rather than in a backend, so every backend of a
	/// codec refuses the same config.
	fn frame_size(&self) -> Result<usize, Error> {
		let (rate, channels) = (self.sample_rate, self.layout.channels());

		match self.codec {
			Codec::Opus => {
				opus::validate_rate(rate)?;
				if !matches!(self.layout, Layout::Mono | Layout::Stereo) {
					return Err(Error::Unsupported("opus requires a named mono or stereo layout".into()));
				}
				opus::frame_size(rate, self.frame_duration)
			}
			Codec::Pcm => {
				if self.bitrate.is_some() {
					return Err(Error::Unsupported(
						"pcm bitrate is fixed; leave Config::bitrate unset".into(),
					));
				}
				if rate == 0 {
					return Err(Error::Unsupported("pcm sample rate must be greater than zero".into()));
				}
				let frame_size = pcm::frame_size(rate, self.frame_duration)?;
				pcm::frame_bytes(frame_size, channels)?;
				pcm::bitrate(rate, channels)?;
				Ok(frame_size)
			}
			Codec::Aac => {
				aac_config(self)?;
				let frames = (self.frame_duration.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000;
				if frames != AAC_FRAME_SIZE as u128 {
					return Err(Error::Unsupported(format!(
						"aac frames are {AAC_FRAME_SIZE} samples, {:?} at {rate} Hz (got {:?})",
						aac_frame_duration(rate),
						self.frame_duration
					)));
				}
				Ok(AAC_FRAME_SIZE)
			}
		}
	}
}

impl Default for Config {
	fn default() -> Self {
		Self::new(48_000, Layout::Stereo)
	}
}

/// One AAC frame at `sample_rate`, to the nearest nanosecond.
fn aac_frame_duration(sample_rate: u32) -> Duration {
	if sample_rate == 0 {
		return Duration::ZERO;
	}
	let rate = u64::from(sample_rate);
	Duration::from_nanos((AAC_FRAME_SIZE as u64 * 1_000_000_000 + rate / 2) / rate)
}

/// The AudioSpecificConfig fields for AAC-LC at the config's rate and layout.
///
/// Only layouts with a channelConfiguration are accepted, since synthesizing
/// one from a bare count would mislabel the rest: config 3 is 3.0 where the
/// count's default layout is 2.1, and 6.1 has no config the encoder writes.
/// 7.1 takes config 7, the one every decoder reads as eight channels.
pub(super) fn aac_config(config: &Config) -> Result<moq_mux::codec::aac::Config, Error> {
	let layout = config.layout;
	if !matches!(
		layout,
		Layout::Mono
			| Layout::Stereo
			| Layout::ThreePointZero
			| Layout::FourPointZero
			| Layout::FivePointZero
			| Layout::FivePointOne
			| Layout::SevenPointOne
	) {
		return Err(Error::Unsupported(format!(
			"aac encoding declares no channelConfiguration for {layout:?}; use mono, stereo, 3.0, 4.0, 5.0, 5.1, or 7.1"
		)));
	}

	let sample_rate = config.sample_rate;
	if !(1..=AAC_MAX_SAMPLE_RATE).contains(&sample_rate) {
		return Err(Error::Unsupported(format!(
			"aac sample rate must be between 1 and {AAC_MAX_SAMPLE_RATE} Hz (got {sample_rate})"
		)));
	}

	Ok(moq_mux::codec::aac::Config::new(AAC_LC, sample_rate, layout.channels()))
}

/// Audio encoder over codec-sized interleaved `f32` PCM.
///
/// Build one with [`Encoder::new`], feed full PCM frames via
/// [`encode`](Self::encode), then pass the trailing partial frame to
/// [`finish`](Self::finish). Publish every packet either call returns, in order,
/// and apply the terminal [`Finish::discard_padding`] when the container
/// supports it.
///
/// Every frame becomes exactly one packet, in order, though a codec that
/// pipelines returns it from a later call, so the `n`th packet always starts
/// `n` frames into the stream. AAC's stream starts with the encoder's priming,
/// which the AudioSpecificConfig cannot declare: 2112 frames on AudioToolbox
/// (macOS and iOS) and none on Media Foundation (Windows). A
/// [`Producer`](super::Producer) stamps each packet that much earlier, and a
/// caller publishing packets itself does the same, or the audio decodes late.
/// The producer starts its timeline at least the priming past zero and past the
/// previous timeline's end, so no packet stamps negative or overlaps it.
pub struct Encoder {
	backend: Box<dyn backend::Backend>,
	config: Config,
	frame_size: usize,
	/// The catalog description, synthesized from the config at construction so
	/// the rendition can be registered before the first packet exists.
	description: Option<Bytes>,
	/// Whether input has reached the codec since it last started a stream, since a fresh
	/// stream owes no drain.
	started: bool,
}

/// Packets emitted by [`Encoder::finish`] and the decoded padding at their end.
pub struct Finish {
	packets: Vec<Encoded>,
	discard_padding: usize,
}

impl Finish {
	/// Encoded packets in decode order.
	pub fn packets(&self) -> &[Encoded] {
		&self.packets
	}

	/// Decoded frames per channel to discard from the end of the final packet.
	pub fn discard_padding(&self) -> usize {
		self.discard_padding
	}

	/// Consume the result and return its encoded packets.
	pub fn into_packets(self) -> Vec<Encoded> {
		self.packets
	}
}

impl Encoder {
	/// Open an encoder for `config`, refusing a codec no backend on this host
	/// encodes.
	pub fn new(config: &Config) -> Result<Self, Error> {
		let frame_size = config.frame_size()?;
		let backend = backend::open(config)?;

		let description = match config.codec {
			Codec::Opus => {
				// OpusHead carries the lookahead in the 48 kHz timebase.
				let lookahead = backend.delay() as u64;
				let pre_skip = u16::try_from((lookahead * 48_000) / u64::from(config.sample_rate))
					.map_err(|_| Error::Unsupported(format!("Opus lookahead {lookahead} does not fit in OpusHead")))?;
				let head = moq_mux::codec::opus::Config::new(config.sample_rate, config.layout.channels())
					.with_pre_skip(pre_skip)
					.encode()
					.map_err(moq_mux::Error::from)?;
				Some(head)
			}
			Codec::Aac => Some(aac_config(config)?.encode().map_err(moq_mux::Error::from)?),
			Codec::Pcm => None,
		};

		Ok(Self {
			backend,
			config: config.clone(),
			frame_size,
			description,
			started: false,
		})
	}

	/// The encoder backend name in use, e.g. `"libopus"`.
	pub fn name(&self) -> &str {
		self.backend.name()
	}

	/// The encoder config, including the latest accepted runtime bitrate.
	pub fn config(&self) -> &Config {
		&self.config
	}

	/// The codec this encoder emits. A [`Producer`](super::Producer) must be
	/// built for the same codec to publish its packets.
	pub fn codec(&self) -> Codec {
		self.config.codec
	}

	/// Sample rate the codec actually runs at, which is
	/// [`Config::sample_rate`].
	pub fn codec_rate(&self) -> u32 {
		self.config.sample_rate
	}

	/// Channel count the codec actually runs at, which is
	/// [`Config::layout`]'s channel count.
	pub fn codec_channels(&self) -> u32 {
		self.config.layout.channels()
	}

	/// Number of samples per channel the codec consumes per call to
	/// [`encode`](Self::encode).
	pub fn frame_size(&self) -> usize {
		self.frame_size
	}

	/// Current target bitrate.
	pub fn bitrate(&self) -> moq_net::bandwidth::Rate {
		moq_net::bandwidth::Rate::from_bps(self.backend.bitrate())
	}

	/// Retune the live encoder to `bitrate`.
	///
	/// # Errors
	///
	/// Returns [`Error::Unsupported`] when the codec's rate is fixed (PCM) or the
	/// backend can't change it mid-stream. The encoder keeps running at its
	/// opening rate, so a caller driving a control loop should stop adapting
	/// rather than stop encoding.
	pub fn set_bitrate(&mut self, bitrate: moq_net::bandwidth::Rate) -> Result<(), Error> {
		self.backend.set_bitrate(bitrate.as_bps())?;
		// The rate the codec resolved, which may round the request.
		self.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(self.backend.bitrate()));
		Ok(())
	}

	/// Drop all codec history, held packets included, so a later epoch cannot
	/// emit audio from this one.
	pub fn reset(&mut self) {
		self.backend.reset();
		self.started = false;
	}

	/// Whether this epoch has submitted audio to the codec.
	pub(super) fn started(&self) -> bool {
		self.started
	}

	/// Total codec priming in frames per channel, including delay signaled in the catalog.
	pub fn delay(&self) -> usize {
		self.backend.delay()
	}

	/// Priming frames per channel that the catalog cannot signal and timestamps must account for.
	///
	/// Opus declares its lookahead as OpusHead pre-skip, which the decoder trims,
	/// so nothing is folded. An AudioSpecificConfig has no such field, so each
	/// AAC packet is stamped that much earlier and the priming lands before the
	/// first input sample rather than delaying it.
	pub fn unsignaled_delay(&self) -> usize {
		match self.config.codec {
			Codec::Aac => self.backend.delay(),
			Codec::Opus | Codec::Pcm => 0,
		}
	}

	/// Submit one frame of interleaved `f32` PCM at [`codec_rate`](Self::codec_rate),
	/// whose packet [`receive`](Self::receive) returns.
	///
	/// A codec that pipelines holds the packet past later frames; libopus and
	/// PCM ready it at once.
	///
	/// `pcm.len()` must equal `frame_size() * codec_channels()`. The
	/// [`Producer`](super::Producer) handles format conversion and resampling
	/// before calling this; for direct use, the caller does the same.
	///
	/// A codec error restarts the stream, as one from [`flush`](Self::flush)
	/// does, dropping the packets the codec held for earlier frames, so the
	/// next packet is the next frame's.
	pub fn encode(&mut self, pcm: &[f32]) -> Result<(), Error> {
		let expected = self.frame_size * self.codec_channels() as usize;
		if pcm.len() != expected {
			return Err(Error::Misaligned {
				got: pcm.len(),
				expected,
			});
		}
		if let Err(err) = self.backend.encode(pcm) {
			// The codec lost its place in the stream: restart it, so no later packet pairs with
			// a frame the failure swallowed.
			self.reset();
			return Err(err);
		}
		self.started = true;
		Ok(())
	}

	/// Pop the oldest ready packet, or `None` while the codec holds the rest.
	///
	/// Call until `None` after each [`encode`](Self::encode) or [`flush`](Self::flush).
	pub fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		self.backend.receive()
	}

	/// Mark the end of input, so [`receive`](Self::receive) returns every packet
	/// the codec still holds. Frames encoded afterwards start new input.
	///
	/// Pads nothing, so the input the codec's lookahead still holds never comes
	/// out: AAC on AudioToolbox drops the last 2112 frames (44 ms at 48 kHz) and
	/// primes again from the next frame, while Media Foundation's AAC, libopus,
	/// and PCM drop nothing. Reach for this at a boundary the packets have to
	/// respect, and for [`finish`](Self::finish) at the end of the stream.
	pub fn flush(&mut self) -> Result<(), Error> {
		if let Err(err) = self.backend.flush() {
			// As in `encode`: restart rather than leave the codec's count of owed packets stale.
			self.reset();
			return Err(err);
		}
		// An AAC backend ends its stream here, so a `finish` right after owes no drain. libopus
		// runs on, its lookahead still to drain.
		if self.config.codec == Codec::Aac {
			self.started = false;
		}
		Ok(())
	}

	/// Finish encoding, zero-padding `pcm` as the final partial frame and
	/// returning every packet needed to drain codec lookahead.
	///
	/// `pcm` is interleaved at [`codec_rate`](Self::codec_rate), may be empty,
	/// and must contain at most one frame. The packets start with any not yet
	/// [received](Self::receive) from earlier [`encode`](Self::encode) calls. Silence added here only drains
	/// audio already supplied; [`Finish::discard_padding`] reports how much of
	/// the decoded tail is artificial and must not count as source duration.
	/// Consuming the encoder prevents encoding across the artificial terminal
	/// padding.
	pub fn finish(mut self, pcm: &[f32]) -> Result<Finish, Error> {
		self.drain(pcm)
	}

	/// Same drain as [`finish`](Self::finish), without consuming the encoder.
	pub(super) fn drain(&mut self, pcm: &[f32]) -> Result<Finish, Error> {
		let channels = self.codec_channels() as usize;
		let frame_samples = self.frame_size * channels;
		if pcm.len() > frame_samples || !pcm.len().is_multiple_of(channels) {
			return Err(Error::Misaligned {
				got: pcm.len(),
				expected: if pcm.len() > frame_samples {
					frame_samples
				} else {
					pcm.len().next_multiple_of(channels)
				},
			});
		}

		let source_frames = pcm.len() / channels;
		// Any packets not yet received from earlier calls come first.
		let mut packets = Vec::new();
		self.receive_into(&mut packets)?;
		let padding = if pcm.is_empty() {
			0
		} else {
			let mut frame = Vec::with_capacity(frame_samples);
			frame.extend_from_slice(pcm);
			frame.resize(frame_samples, 0.0);
			let padding = (frame_samples - pcm.len()) / channels;
			self.encode(&frame)?;
			self.receive_into(&mut packets)?;
			padding
		};

		if !self.started {
			return Ok(Finish {
				packets,
				discard_padding: 0,
			});
		}

		let lookahead = self.backend.delay();
		let drain = lookahead.saturating_sub(padding);
		let silence = vec![0.0; frame_samples];
		let silent_frames = drain.div_ceil(self.frame_size);
		for _ in 0..silent_frames {
			self.encode(&silence)?;
			self.receive_into(&mut packets)?;
		}
		self.backend.flush()?;
		self.receive_into(&mut packets)?;

		// Counted in frames submitted here rather than packets returned, which
		// include any not yet received from earlier calls.
		let drained = usize::from(!pcm.is_empty()) + silent_frames;
		let discard_padding = drained
			.saturating_mul(self.frame_size)
			.saturating_sub(lookahead)
			.saturating_sub(source_frames);

		Ok(Finish {
			packets,
			discard_padding,
		})
	}

	/// Append every packet ready now, oldest first.
	fn receive_into(&mut self, packets: &mut Vec<Encoded>) -> Result<(), Error> {
		while let Some(packet) = self.receive()? {
			packets.push(packet);
		}
		Ok(())
	}

	/// Submit `pcm` and take every packet it readied.
	#[cfg(test)]
	pub(crate) fn encode_all(&mut self, pcm: &[f32]) -> Result<Vec<Encoded>, Error> {
		self.encode(pcm)?;
		let mut packets = Vec::new();
		self.receive_into(&mut packets)?;
		Ok(packets)
	}

	/// Flush and take every packet the codec held.
	#[cfg(test)]
	pub(crate) fn flush_all(&mut self) -> Result<Vec<Encoded>, Error> {
		self.flush()?;
		let mut packets = Vec::new();
		self.receive_into(&mut packets)?;
		Ok(packets)
	}

	/// hang catalog entry describing this encoder's output stream.
	pub fn catalog(&self) -> hang::catalog::AudioConfig {
		let (rate, channels) = (self.codec_rate(), self.codec_channels());
		let codec: hang::catalog::AudioCodec = match self.config.codec {
			Codec::Opus => hang::catalog::AudioCodec::Opus,
			Codec::Pcm => hang::catalog::AudioCodec::Pcm,
			Codec::Aac => hang::catalog::AAC { profile: AAC_LC }.into(),
		};

		let mut config = hang::catalog::AudioConfig::new(codec, rate, channels);
		// The target the encoder opened at, even one it chose itself, so the catalog never waits on
		// measuring it.
		config.bitrate = match self.config.codec {
			Codec::Pcm => Some(pcm::bitrate(rate, channels).expect("pcm encoder bitrate validated at construction")),
			Codec::Opus | Codec::Aac => Some(self.bitrate().as_bps()).filter(|bps| *bps > 0),
		};
		config.description = self.description.clone();
		config.container = hang::catalog::Container::Legacy;
		// An Opus or PCM packet goes out as soon as its frame's last sample is in, stamped at its
		// first, so it trails by its own duration and nothing else; the player adds that frame, and
		// the catalog `delay` is a known zero. AAC folds its priming into the timestamps and a platform
		// encoder may hold frames, so it is measured.
		config.delay = match self.config.codec {
			Codec::Opus | Codec::Pcm => Some(std::time::Duration::ZERO),
			Codec::Aac => None,
		};
		if matches!(self.config.codec, Codec::Opus) {
			config.warmup = Some(moq_mux::codec::opus::WARMUP);
		}
		config
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::decode::{Config as DecodeConfig, Decoder};

	fn sine(freq: f32, sample_rate: u32, channels: u32, frames: usize) -> Vec<f32> {
		let mut out = Vec::with_capacity(frames * channels as usize);
		for i in 0..frames {
			let t = i as f32 / sample_rate as f32;
			let v = (2.0 * std::f32::consts::PI * freq * t).sin() * 0.5;
			for _ in 0..channels {
				out.push(v);
			}
		}
		out
	}

	/// Holds each packet until the next frame, like AudioToolbox, and refuses a frame starting
	/// below zero, losing the frame it held as a failed fill does.
	#[derive(Default)]
	struct Lagging {
		held: Option<u8>,
		ready: std::collections::VecDeque<u8>,
	}

	impl backend::Backend for Lagging {
		fn encode(&mut self, pcm: &[f32]) -> Result<(), Error> {
			if pcm[0] < 0.0 {
				self.held = None;
				return Err(Error::Codec("refused".into()));
			}
			self.ready.extend(self.held.replace(pcm[0] as u8));
			Ok(())
		}

		fn receive(&mut self) -> Result<Option<Encoded>, Error> {
			Ok(self.ready.pop_front().map(|n| Encoded::new(Bytes::from(vec![n]))))
		}

		fn flush(&mut self) -> Result<(), Error> {
			self.ready.extend(self.held.take());
			Ok(())
		}

		fn reset(&mut self) {
			*self = Self::default();
		}

		fn set_bitrate(&mut self, _bitrate: u64) -> Result<(), Error> {
			Ok(())
		}

		fn bitrate(&self) -> u64 {
			0
		}

		fn delay(&self) -> usize {
			0
		}

		fn name(&self) -> &str {
			"lagging"
		}
	}

	/// A failed encode restarts the stream, so the packets after it are exactly the frames after
	/// it, rather than one held for a frame before the failure.
	#[test]
	fn failed_encode_restarts_the_stream() {
		let config = Config::from_input(Codec::Pcm, &Default::default());
		let frame_size = config.frame_size().unwrap();
		let mut enc = Encoder {
			backend: Box::new(Lagging::default()),
			config,
			frame_size,
			description: None,
			started: false,
		};
		let frame = |n: f32| vec![n; frame_size * enc.codec_channels() as usize];
		let (one, two, bad, four) = (frame(1.0), frame(2.0), frame(-1.0), frame(4.0));
		assert_eq!(enc.encode_all(&one).unwrap().len(), 0);
		assert_eq!(enc.encode_all(&two).unwrap()[0].payload[..], [1]);
		// The codec held frame 2's packet when it failed.
		enc.encode(&bad).unwrap_err();
		assert_eq!(enc.encode_all(&four).unwrap().len(), 0);
		let tail: Vec<u8> = enc.flush_all().unwrap().iter().map(|p| p.payload[0]).collect();
		assert_eq!(tail, [4]);
		assert!(enc.started, "the frame after the failure started a new stream");
	}

	/// The published `Encoder` was unwind safe before it boxed a backend; keep it so.
	#[test]
	fn encoder_is_unwind_safe() {
		fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
		assert_unwind_safe::<Encoder>();
	}

	#[test]
	fn opus_encode_then_decode_keeps_signal_close() {
		let mut enc = Encoder::new(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(96_000)),
			..Config::default()
		})
		.unwrap();

		let cfg = enc.catalog();
		let mut dec = Decoder::new(&cfg, &DecodeConfig::default()).unwrap();

		let frame = sine(440.0, 48_000, 2, enc.frame_size());
		for _ in 0..5 {
			let pkt = crate::single(enc.encode_all(&frame).unwrap());
			let _ = crate::single(dec.decode_all(&pkt.payload).unwrap());
		}

		let pkt = crate::single(enc.encode_all(&frame).unwrap());
		let decoded = crate::single(dec.decode_all(&pkt.payload).unwrap());
		assert_eq!(decoded.samples.len(), frame.len());

		let energy_in: f32 = frame.iter().map(|s| s * s).sum();
		let energy_out: f32 = decoded.samples.iter().map(|s| s * s).sum();
		let ratio = energy_out / energy_in;
		assert!(
			(0.5..2.0).contains(&ratio),
			"output energy ratio {ratio:.3} should be close to 1"
		);
	}

	#[test]
	fn opus_rejects_unsupported_frame_duration() {
		let err = Encoder::new(&Config {
			frame_duration: Duration::from_millis(15),
			..Config::default()
		});
		assert!(matches!(err, Err(Error::Unsupported(_))));
	}

	/// The frame duration has to reach the codec as its packet duration, read
	/// back off the packet's TOC rather than our own config.
	#[test]
	fn frame_duration_reaches_the_packet() {
		for (millis, samples) in [(10, 480), (20, 960)] {
			let config = Config {
				layout: Layout::Mono,
				frame_duration: Duration::from_millis(millis),
				..Config::default()
			};
			let mut enc = Encoder::new(&config).unwrap();
			assert_eq!(enc.frame_size(), samples);

			let packet = crate::single(enc.encode_all(&vec![0.0f32; samples]).unwrap());
			let coded = kodecs_opus::packet::samples_per_frame(&packet.payload, 48_000);
			assert_eq!(coded, Some(samples), "{millis} ms packet");
		}
	}

	#[test]
	fn opus_rejects_misaligned_input() {
		let mut enc = Encoder::new(&Config::default()).unwrap();
		// In samples, as `Format::from_interleaved_f32` reports it: one stereo 20 ms frame.
		assert!(matches!(
			enc.encode(&[0.0f32; 100]),
			Err(Error::Misaligned {
				got: 100,
				expected: 1920
			})
		));
	}

	#[test]
	fn opus_catalog_includes_opushead() {
		let enc = Encoder::new(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(64_000)),
			..Config::default()
		})
		.unwrap();
		let cfg = enc.catalog();
		assert_eq!(cfg.sample_rate, 48_000);
		assert_eq!(cfg.channel_count, 2);
		assert_eq!(cfg.bitrate, Some(64_000));
		let desc = cfg.description.expect("OpusHead should be present");
		assert_eq!(desc.len(), 19);
		let head = moq_mux::codec::opus::Config::parse(&mut desc.as_ref()).unwrap();
		assert_eq!(head.pre_skip, 312);
		assert_eq!(cfg.warmup, Some(Duration::from_millis(80)));
	}

	#[test]
	fn opus_decoder_trims_encoder_lookahead_once() {
		let mut enc = Encoder::new(&Config::default()).unwrap();
		let mut dec = Decoder::new(&enc.catalog(), &DecodeConfig::default()).unwrap();
		let frame = vec![0.0; enc.frame_size() * enc.codec_channels() as usize];

		let first = crate::single(
			dec.decode_all(&crate::single(enc.encode_all(&frame).unwrap()).payload)
				.unwrap(),
		);
		assert_eq!(
			first.samples.len(),
			(enc.frame_size() - enc.backend.delay()) * enc.codec_channels() as usize
		);

		let second = crate::single(
			dec.decode_all(&crate::single(enc.encode_all(&frame).unwrap()).payload)
				.unwrap(),
		);
		assert_eq!(second.samples.len(), frame.len());
	}

	#[test]
	fn opus_finish_accounts_for_partial_frame_padding() {
		let enc = Encoder::new(&Config::new(48_000, Layout::Mono)).unwrap();

		// The 360 frames of terminal padding exceed the 312-frame lookahead,
		// so the partial packet itself completes the drain.
		let packets = enc.finish(&vec![0.0; 600]).unwrap();
		assert_eq!(packets.packets().len(), 1);
		assert_eq!(packets.discard_padding(), 48);
	}

	#[test]
	fn opus_finish_drains_lookahead_across_multiple_short_packets() {
		let mut enc = Encoder::new(&Config {
			frame_duration: Duration::from_micros(2_500),
			..Config::new(48_000, Layout::Mono)
		})
		.unwrap();
		let frame = vec![0.0; enc.frame_size()];
		crate::single(enc.encode_all(&frame).unwrap());

		// Three 120-frame packets are required to push out 312 frames.
		let packets = enc.finish(&[]).unwrap();
		assert_eq!(packets.packets().len(), 3);
		assert_eq!(packets.discard_padding(), 48);
	}

	#[test]
	fn reset_drops_pending_opus_lookahead() {
		let mut enc = Encoder::new(&Config::new(48_000, Layout::Mono)).unwrap();
		let mut old = vec![0.0; enc.frame_size()];
		old[enc.frame_size() - 1] = 1.0;
		crate::single(enc.encode_all(&old).unwrap());

		enc.reset();
		let next = vec![0.0; enc.frame_size()];
		let actual = crate::single(enc.encode_all(&next).unwrap());
		let mut decoder = Decoder::new(&enc.catalog(), &DecodeConfig::default()).unwrap();
		let decoded = crate::single(decoder.decode_all(&actual.payload).unwrap());
		let peak = decoded
			.samples
			.iter()
			.fold(0.0f32, |peak, sample| peak.max(sample.abs()));
		assert!(peak < 0.001, "pre-reset impulse leaked into the next epoch: {peak}");

		enc.reset();
		let finish = enc.finish(&[]).unwrap();
		assert!(finish.packets().is_empty());
		assert_eq!(finish.discard_padding(), 0);
	}

	#[test]
	fn opus_runtime_bitrate_updates_encoder_state() {
		let mut enc = Encoder::new(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(64_000)),
			..Config::default()
		})
		.unwrap();

		enc.set_bitrate(moq_net::bandwidth::Rate::from_bps(32_000)).unwrap();
		assert_eq!(enc.bitrate(), moq_net::bandwidth::Rate::from_bps(32_000));
		assert_eq!(enc.config().bitrate, Some(moq_net::bandwidth::Rate::from_bps(32_000)));
	}

	#[test]
	fn opus_runtime_bitrate_rejects_values_libopus_would_clamp() {
		let mut enc = Encoder::new(&Config::default()).unwrap();
		let original = enc.bitrate();
		assert!(enc.set_bitrate(moq_net::bandwidth::Rate::from_bps(1)).is_err());
		assert!(enc.set_bitrate(moq_net::bandwidth::Rate::from_bps(600_001)).is_err());
		assert_eq!(enc.bitrate(), original);
	}

	#[test]
	fn settings_fix_the_codec_rate() {
		let enc = Encoder::new(&Config::new(24_000, Layout::Mono)).unwrap();
		assert_eq!(enc.codec_rate(), 24_000);
		let catalog = enc.catalog();
		assert_eq!(catalog.sample_rate, 24_000);
		let head = moq_mux::codec::opus::Config::parse(&mut catalog.description.unwrap().as_ref()).unwrap();
		assert_eq!(head.pre_skip, 312);
	}

	#[test]
	fn pcm_roundtrip_is_lossless() {
		let mut enc = Encoder::new(&Config {
			codec: Codec::Pcm,
			..Config::default()
		})
		.unwrap();
		let mut dec = Decoder::new(&enc.catalog(), &DecodeConfig::default()).unwrap();
		let input = sine(440.0, enc.codec_rate(), enc.codec_channels(), enc.frame_size());

		let packet = crate::single(enc.encode_all(&input).unwrap());
		let output = crate::single(dec.decode_all(&packet.payload).unwrap());

		assert_eq!(output.samples, input);
	}

	/// A PCM catalog names only a count, and 3 or 4 channels decode as 2.1 or
	/// quad, so 3.0 and 4.0 are refused; discrete channels still pass through.
	#[test]
	fn pcm_refuses_layouts_its_count_cannot_name() {
		for layout in [Layout::ThreePointZero, Layout::FourPointZero] {
			let err = Encoder::new(&Config {
				codec: Codec::Pcm,
				..Config::new(48_000, layout)
			});
			assert!(matches!(err, Err(Error::Unsupported(_))), "{layout:?}");
		}

		for layout in [
			Layout::TwoPointOne,
			Layout::Quad,
			Layout::Discrete(3.try_into().unwrap()),
		] {
			let mut enc = Encoder::new(&Config {
				codec: Codec::Pcm,
				..Config::new(48_000, layout)
			})
			.unwrap();
			let mut dec = Decoder::new(&enc.catalog(), &DecodeConfig::default()).unwrap();
			let input = sine(440.0, enc.codec_rate(), enc.codec_channels(), enc.frame_size());
			let output = crate::single(
				dec.decode_all(&crate::single(enc.encode_all(&input).unwrap()).payload)
					.unwrap(),
			);
			assert_eq!(output.samples, input, "{layout:?}");
		}
	}

	#[test]
	fn pcm_catalog_declares_fixed_bitrate() {
		let enc = Encoder::new(&Config {
			codec: Codec::Pcm,
			..Config::default()
		})
		.unwrap();
		let catalog = enc.catalog();

		assert_eq!(catalog.codec, hang::catalog::AudioCodec::Pcm);
		assert_eq!(catalog.bitrate, Some(48_000 * 2 * 32));
		assert_eq!(catalog.description, None);
	}

	#[test]
	fn pcm_rejects_runtime_bitrate_change() {
		let mut enc = Encoder::new(&Config {
			codec: Codec::Pcm,
			..Config::default()
		})
		.unwrap();
		let bitrate = enc.bitrate();

		assert!(matches!(enc.set_bitrate(bitrate), Err(Error::Unsupported(_))));
		assert_eq!(enc.bitrate(), bitrate);
	}

	/// A frame shorter than the microsecond packets are stamped in would end where it starts.
	#[test]
	fn pcm_rejects_a_frame_under_a_microsecond() {
		let err = Encoder::new(&Config {
			codec: Codec::Pcm,
			frame_duration: Duration::from_nanos(500),
			..Config::new(2_000_000, Layout::Mono)
		})
		.err()
		.expect("a half-microsecond frame");
		assert!(matches!(err, Error::Unsupported(_)), "{err}");
	}

	#[test]
	fn pcm_rejects_fractional_sample_frame_duration() {
		let err = Encoder::new(&Config {
			codec: Codec::Pcm,
			frame_duration: Duration::from_micros(2_500),
			..Config::new(44_100, Layout::Stereo)
		});
		assert!(matches!(err, Err(Error::Unsupported(_))));
	}

	#[test]
	fn pcm_rejects_bitrate_overflow() {
		let err = Encoder::new(&Config {
			codec: Codec::Pcm,
			frame_duration: Duration::from_secs(1),
			..Config::new(u32::MAX, Layout::Discrete(std::num::NonZeroU32::MAX))
		});
		assert!(matches!(err, Err(Error::Unsupported(_))));
	}

	/// The catalog carries only a count, so a discrete layout comes back as the
	/// count's default one, with the samples untouched.
	#[test]
	fn pcm_passes_discrete_multichannel_samples_through() {
		let config = Config {
			codec: Codec::Pcm,
			..Config::new(48_000, Layout::Discrete(3.try_into().unwrap()))
		};
		let mut encoder = Encoder::new(&config).unwrap();
		let catalog = encoder.catalog();
		let mut decoder = Decoder::new(&catalog, &DecodeConfig::default()).unwrap();
		let input = [0.1, 0.2, 0.3].repeat(encoder.frame_size());
		let output = crate::single(
			decoder
				.decode_all(&crate::single(encoder.encode_all(&input).unwrap()).payload)
				.unwrap(),
		);

		assert_eq!(decoder.layout(), Layout::TwoPointOne);
		assert_eq!(output.samples, input);
	}

	#[test]
	fn opus_refuses_discrete_layout() {
		let config = Config::new(48_000, Layout::Discrete(2.try_into().unwrap()));
		assert!(matches!(Encoder::new(&config), Err(Error::Unsupported(_))));
	}

	fn aac(layout: Layout) -> Config {
		Config::from_input(Codec::Aac, &Input::new(48_000, layout))
	}

	/// Open `config` on the test stub, so these tests run the same with or without
	/// a platform AAC encoder.
	fn stub(config: &Config) -> Result<Encoder, Error> {
		let _stub = backend::stub::install();
		Encoder::new(config)
	}

	/// Without the stub, the public constructor sees the real tiers and refuses
	/// where no platform encoder is compiled in.
	#[test]
	#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows")))]
	fn aac_is_refused_without_an_encoder() {
		let err = Encoder::new(&aac(Layout::Stereo))
			.err()
			.expect("no AAC encoder on this host");
		assert!(matches!(err, Error::Unsupported(_)), "{err}");
	}

	/// The ASC is synthesized from the config, so it exists before any packet.
	#[test]
	fn aac_catalog_carries_the_synthesized_asc() {
		let enc = stub(&aac(Layout::Stereo)).unwrap();
		assert_eq!(enc.name(), backend::stub::NAME);
		assert_eq!(enc.frame_size(), 1024);

		let catalog = enc.catalog();
		assert_eq!(catalog.codec, hang::catalog::AAC { profile: 2 }.into());
		assert_eq!(catalog.codec.to_string(), "mp4a.40.2");
		assert_eq!(catalog.sample_rate, 48_000);
		assert_eq!(catalog.channel_count, 2);
		assert_eq!(catalog.container, hang::catalog::Container::Legacy);
		// AAC-LC (2), 48 kHz (index 3), stereo (config 2).
		assert_eq!(catalog.description.as_deref(), Some(&[0x11, 0x90][..]));
	}

	#[test]
	fn aac_takes_the_layouts_with_a_channel_configuration() {
		for (layout, config) in [
			(Layout::Mono, 1),
			(Layout::Stereo, 2),
			(Layout::ThreePointZero, 3),
			(Layout::FourPointZero, 4),
			(Layout::FivePointZero, 5),
			(Layout::FivePointOne, 6),
			(Layout::SevenPointOne, 7),
		] {
			let catalog = stub(&aac(layout)).unwrap().catalog();
			let description = catalog.description.unwrap();
			assert_eq!(description[1] >> 3 & 0xF, config, "{layout:?}");
			assert_eq!(catalog.channel_count, layout.channels(), "{layout:?}");
		}

		for layout in [
			Layout::TwoPointOne,
			Layout::Quad,
			Layout::SixPointOne,
			Layout::Discrete(2.try_into().unwrap()),
		] {
			let result = stub(&aac(layout));
			let detail = result.as_ref().err().map(ToString::to_string);
			assert!(
				matches!(result, Err(Error::Unsupported(msg)) if msg.contains("no channelConfiguration")),
				"{layout:?}: {detail:?}"
			);
		}
	}

	/// AAC frames are 1024 samples however the duration is spelled.
	#[test]
	fn aac_frame_duration_is_the_codecs() {
		assert_eq!(aac(Layout::Stereo).frame_duration, Duration::from_nanos(21_333_333));
		let config = Config {
			frame_duration: Duration::from_micros(21_333),
			..aac(Layout::Stereo)
		};
		assert_eq!(stub(&config).unwrap().frame_size(), 1024);

		let config = Config {
			frame_duration: Duration::from_millis(20),
			..aac(Layout::Stereo)
		};
		let err = stub(&config).err().expect("20 ms is 960 samples");
		assert!(err.to_string().contains("1024"), "{err}");
	}

	/// A backend that can't retune keeps its opening rate.
	#[test]
	fn fixed_rate_backend_keeps_its_opening_rate() {
		let mut enc = stub(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(96_000)),
			..aac(Layout::Stereo)
		})
		.unwrap();

		let err = enc.set_bitrate(moq_net::bandwidth::Rate::from_bps(64_000));
		assert!(matches!(err, Err(Error::Unsupported(_))));
		assert_eq!(enc.bitrate(), moq_net::bandwidth::Rate::from_bps(96_000));
		assert_eq!(enc.config().bitrate, Some(moq_net::bandwidth::Rate::from_bps(96_000)));
		assert_eq!(enc.catalog().bitrate, Some(96_000));
	}

	/// An encoder left to pick its own rate still declares it, so the catalog never measures it.
	#[test]
	fn a_default_rate_is_declared() {
		let enc = stub(&aac(Layout::Stereo)).unwrap();
		assert_eq!(enc.config().bitrate, None);
		assert_eq!(enc.catalog().bitrate, Some(128_000));
	}

	/// A codec whose packets trail by their own duration alone states a zero delay; AAC, whose
	/// encoder may hold frames, leaves it to measurement.
	#[test]
	fn delay_is_stated_where_the_codec_fixes_it() {
		assert_eq!(stub(&aac(Layout::Stereo)).unwrap().catalog().delay, None);
		for codec in [Codec::Opus, Codec::Pcm] {
			let enc = Encoder::new(&Config::from_input(codec, &Input::new(48_000, Layout::Stereo))).unwrap();
			assert_eq!(enc.catalog().delay, Some(std::time::Duration::ZERO), "{codec:?}");
		}
	}

	/// The drain pushes the encoder delay out through whole silent frames, after
	/// the packet the codec was still holding.
	#[test]
	fn aac_finish_drains_the_encoder_delay() {
		let mut enc = stub(&aac(Layout::Mono)).unwrap();
		assert_eq!(enc.unsignaled_delay(), backend::stub::DELAY);
		assert!(
			enc.encode_all(&[0.0; 1024]).unwrap().is_empty(),
			"the stub holds its first frame"
		);

		// 2112 frames of delay take three 1024-frame packets.
		let finish = enc.finish(&[]).unwrap();
		assert_eq!(indices(finish.packets()), [0, 1, 2, 3]);
		assert_eq!(finish.discard_padding(), 3 * 1024 - backend::stub::DELAY);
	}

	/// The stub's frame index in each packet.
	fn indices(packets: &[Encoded]) -> Vec<u64> {
		packets
			.iter()
			.map(|packet| u64::from_be_bytes(packet.payload[..].try_into().unwrap()))
			.collect()
	}

	/// A codec that holds frames returns none, then several, and `flush` hands
	/// back the rest without padding anything, leaving the encoder usable.
	#[test]
	fn held_packets_come_back_in_order() {
		let mut enc = stub(&aac(Layout::Mono)).unwrap();
		let frame = [0.0; 1024];
		assert!(enc.encode_all(&frame).unwrap().is_empty());
		assert_eq!(indices(&enc.encode_all(&frame).unwrap()), [0, 1]);
		assert!(enc.encode_all(&frame).unwrap().is_empty());
		assert_eq!(indices(&enc.flush_all().unwrap()), [2]);
		assert!(enc.flush_all().unwrap().is_empty());

		assert!(enc.encode_all(&frame).unwrap().is_empty());
		assert_eq!(indices(&enc.encode_all(&frame).unwrap()), [3, 4]);
	}

	/// An AAC flush ends the codec's stream, so a `finish` right after it has nothing to drain
	/// and pads no silent frames into the fresh stream.
	#[test]
	fn aac_finish_after_flush_pads_nothing() {
		let mut enc = stub(&aac(Layout::Mono)).unwrap();
		assert!(enc.encode_all(&[0.0; 1024]).unwrap().is_empty());
		assert_eq!(indices(&enc.flush_all().unwrap()), [0]);

		let finish = enc.finish(&[]).unwrap();
		assert!(finish.packets().is_empty());
		assert_eq!(finish.discard_padding(), 0);
	}

	/// libopus runs on across a flush, so a `finish` after it still drains the lookahead.
	#[test]
	fn opus_finish_after_flush_still_drains() {
		let mut enc = Encoder::new(&Config::from_input(Codec::Opus, &Input::new(48_000, Layout::Mono))).unwrap();
		let frame = vec![0.0; enc.frame_size()];
		assert_eq!(enc.encode_all(&frame).unwrap().len(), 1);
		assert!(enc.flush_all().unwrap().is_empty());

		let finish = enc.finish(&[]).unwrap();
		assert_eq!(finish.packets().len(), 1, "one frame carries the lookahead out");
	}

	/// A held packet belongs to the epoch that submitted it, so a reset drops it.
	#[test]
	fn reset_drops_held_packets() {
		let mut enc = stub(&aac(Layout::Mono)).unwrap();
		assert!(enc.encode_all(&[0.0; 1024]).unwrap().is_empty());
		enc.reset();
		assert!(enc.flush_all().unwrap().is_empty());
	}

	/// The padding counts the frames the drain submitted, not the held packets it
	/// also returns, so a partial tail's padding is the same however much was held.
	#[test]
	fn finish_padding_ignores_held_packets() {
		let mut enc = stub(&aac(Layout::Mono)).unwrap();
		assert!(enc.encode_all(&[0.0; 1024]).unwrap().is_empty());

		// 100 source frames pad 924; the remaining 1188 frames of delay take two more.
		let finish = enc.finish(&[0.0; 100]).unwrap();
		assert_eq!(indices(finish.packets()), [0, 1, 2, 3]);
		assert_eq!(finish.discard_padding(), 3 * 1024 - backend::stub::DELAY - 100);
	}
}
