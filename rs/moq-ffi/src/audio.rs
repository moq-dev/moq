//! Raw-audio import/export via [`moq_audio`].
//!
//! Sibling to [`media::MoqMediaTrackProducer`](crate::media::MoqMediaTrackProducer)
//! and [`media::MoqMediaTrackConsumer`](crate::media::MoqMediaTrackConsumer):
//! those deal in already-encoded frames, these deal in PCM and run
//! Opus and AAC encode/decode inside the FFI boundary.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::bandwidth::{MoqAllocator, MoqReservation};
use crate::consumer::MoqBroadcastConsumer;
use crate::demand::MoqTrackDemand;
use crate::error::MoqError;
use crate::ffi::{Poisonable, Task};
use crate::media::MoqTimestamp;

/// Raw PCM sample format, mirroring WebCodecs `AudioData.format`.
///
/// <https://developer.mozilla.org/en-US/docs/Web/API/AudioData/format>
///
/// An immutable object so adding a format later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqAudioSampleFormat(SampleFormat);

/// The layouts [`MoqAudioSampleFormat`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SampleFormat {
	U8,
	S16,
	S32,
	F32,
	U8Planar,
	S16Planar,
	S32Planar,
	F32Planar,
}

#[uniffi::export]
impl MoqAudioSampleFormat {
	/// Unsigned 8-bit PCM samples, interleaved by channel.
	#[uniffi::constructor]
	pub fn u8() -> Arc<Self> {
		Arc::new(Self(SampleFormat::U8))
	}

	/// Signed 16-bit PCM samples, interleaved by channel.
	#[uniffi::constructor]
	pub fn s16() -> Arc<Self> {
		Arc::new(Self(SampleFormat::S16))
	}

	/// Signed 32-bit PCM samples, interleaved by channel.
	#[uniffi::constructor]
	pub fn s32() -> Arc<Self> {
		Arc::new(Self(SampleFormat::S32))
	}

	/// 32-bit floating-point PCM samples, interleaved by channel.
	#[uniffi::constructor]
	pub fn f32() -> Arc<Self> {
		Arc::new(Self(SampleFormat::F32))
	}

	/// Unsigned 8-bit PCM samples, one plane per channel.
	#[uniffi::constructor]
	pub fn u8_planar() -> Arc<Self> {
		Arc::new(Self(SampleFormat::U8Planar))
	}

	/// Signed 16-bit PCM samples, one plane per channel.
	#[uniffi::constructor]
	pub fn s16_planar() -> Arc<Self> {
		Arc::new(Self(SampleFormat::S16Planar))
	}

	/// Signed 32-bit PCM samples, one plane per channel.
	#[uniffi::constructor]
	pub fn s32_planar() -> Arc<Self> {
		Arc::new(Self(SampleFormat::S32Planar))
	}

	/// 32-bit floating-point PCM samples, one plane per channel.
	#[uniffi::constructor]
	pub fn f32_planar() -> Arc<Self> {
		Arc::new(Self(SampleFormat::F32Planar))
	}

	/// The format's WebCodecs name, such as `f32-planar`.
	pub fn name(&self) -> String {
		match self.0 {
			SampleFormat::U8 => "u8",
			SampleFormat::S16 => "s16",
			SampleFormat::S32 => "s32",
			SampleFormat::F32 => "f32",
			SampleFormat::U8Planar => "u8-planar",
			SampleFormat::S16Planar => "s16-planar",
			SampleFormat::S32Planar => "s32-planar",
			SampleFormat::F32Planar => "f32-planar",
		}
		.to_string()
	}
}

impl From<&MoqAudioSampleFormat> for moq_audio::Format {
	fn from(format: &MoqAudioSampleFormat) -> Self {
		match format.0 {
			SampleFormat::U8 => Self::U8,
			SampleFormat::S16 => Self::S16,
			SampleFormat::S32 => Self::S32,
			SampleFormat::F32 => Self::F32,
			SampleFormat::U8Planar => Self::U8Planar,
			SampleFormat::S16Planar => Self::S16Planar,
			SampleFormat::S32Planar => Self::S32Planar,
			SampleFormat::F32Planar => Self::F32Planar,
		}
	}
}

/// Audio codec selection for the encoder.
///
/// An immutable object so adding a codec later does not break callers
/// switching over a closed enum.
#[derive(Debug, PartialEq, Eq, Hash, uniffi::Object)]
#[uniffi::export(Debug, Eq, Hash)]
pub struct MoqAudioCodec {
	inner: moq_audio::encode::Codec,
}

#[uniffi::export]
impl MoqAudioCodec {
	/// Opus (RFC 6716).
	#[uniffi::constructor]
	pub fn opus() -> Arc<Self> {
		Arc::new(Self {
			inner: moq_audio::encode::Codec::Opus,
		})
	}

	/// AAC-LC (`mp4a.40.2`) through the platform's encoder, at the input's rate
	/// and layout. A host without one refuses it when the producer is built.
	/// Its frames are 1024 samples, so leave `frame_duration` unset.
	#[uniffi::constructor]
	pub fn aac() -> Arc<Self> {
		Arc::new(Self {
			inner: moq_audio::encode::Codec::Aac,
		})
	}

	/// The codec's lowercase name, such as `opus`.
	pub fn name(&self) -> String {
		self.inner.as_str().to_string()
	}
}

impl MoqAudioCodec {
	pub(crate) fn codec(&self) -> moq_audio::encode::Codec {
		self.inner
	}
}

/// PCM layout the caller will pass to [`MoqAudioProducer::write`].
#[derive(uniffi::Record)]
pub struct MoqAudioEncoderInput {
	/// The raw PCM sample layout.
	pub format: Arc<MoqAudioSampleFormat>,
	/// The number of samples per second.
	pub sample_rate: u32,
	/// The channel count, which also names the speaker layout by the
	/// WAVE convention: 1 mono, 2 stereo, 3 2.1, 4 quad, 5 5.0, 6 5.1, 7 6.1,
	/// 8 7.1, in front left, front right, center, LFE, back, side order.
	pub channels: u32,
}

/// Codec-side configuration for a [`MoqAudioProducer`] or a standalone [`MoqAudioEncoder`].
/// Opus snaps the encoded rate up to one libopus supports.
#[derive(uniffi::Record)]
pub struct MoqAudioEncoderOutput {
	/// The codec used to encode this rendition.
	pub codec: Arc<MoqAudioCodec>,
	/// The encoded samples per second. Absent matches a producer's input rate,
	/// or 48000 for a standalone encoder, which has no input to match.
	#[uniffi(default = None)]
	pub sample_rate: Option<u32>,
	/// The encoded channel count. Absent matches a producer's input, or 2 for a
	/// standalone encoder, which has no input to match.
	#[uniffi(default = None)]
	pub channels: Option<u32>,
	/// The target bitrate in bits per second, or absent for the codec default.
	#[uniffi(default = None)]
	pub bitrate: Option<u64>,
	/// Encoded frame duration. Opus accepts exactly 2.5, 5, 10, 20, 40, or 60 ms;
	/// 10 ms trades twice the packet rate for lower latency. Absent takes the
	/// codec's own: 20 ms for Opus and 1024 samples for AAC.
	#[uniffi(default = None)]
	pub frame_duration: Option<Duration>,
}

/// Input, codec settings, and publication ownership for an audio producer.
#[derive(uniffi::Record)]
pub struct MoqAudioProducerOptions {
	/// The raw PCM the caller writes.
	pub input: MoqAudioEncoderInput,
	/// The codec settings used to encode that PCM.
	pub output: MoqAudioEncoderOutput,
	/// Published track name; `None` derives one from the codec.
	#[uniffi(default = None)]
	pub track: Option<String>,
	/// Session bandwidth allocator; absent reserves no share.
	#[uniffi(default = None)]
	pub bandwidth: Option<Arc<MoqAllocator>>,
}

impl MoqAudioEncoderOutput {
	/// Apply an explicit frame duration to `config`, keeping the codec's own when absent.
	fn packetize(&self, mut config: moq_audio::encode::Config) -> moq_audio::encode::Config {
		if let Some(frame_duration) = self.frame_duration {
			config.frame_duration = frame_duration;
		}
		config
	}
}

/// PCM layout the caller wants out of [`MoqAudioConsumer::next`].
#[derive(uniffi::Record)]
pub struct MoqAudioDecoderOutput {
	/// The raw PCM sample layout.
	pub format: Arc<MoqAudioSampleFormat>,
	/// `None` delivers samples at the codec's native rate.
	#[uniffi(default = None)]
	pub sample_rate: Option<u32>,
	/// `None` delivers samples at the codec's native channel count. A count
	/// names its layout as [`MoqAudioEncoderInput::channels`] describes, and
	/// the decoder remixes to it.
	#[uniffi(default = None)]
	pub channels: Option<u32>,
	/// How far behind the live edge to play. `min` is the playout delay: the
	/// jitter buffer to hold ahead of the playhead, reported by
	/// [`MoqAudioConsumer::delay`], and where a cold join starts; with
	/// [`estimate`](Self::estimate) it floors the measured delay instead. A `min`
	/// beyond the track's max age is refused. `max` is the congestion-control
	/// knob of [`MoqSubscription::delay`](crate::consumer::MoqSubscription::delay):
	/// a stalled group more than this far behind a newer one is skipped, with no
	/// buffering added. `None` leaves `min` unset and sets `max` to zero.
	#[uniffi(default = None)]
	pub delay: Option<crate::consumer::MoqDelay>,
	/// Measure the playout delay from arrival timing, never below `delay.min`.
	/// `false` holds exactly `delay.min`.
	#[uniffi(default = true)]
	pub estimate: bool,
	/// `None` selects `Oldest`, reaching back by `delay.max` plus audio warmup.
	/// To decode every cached group, pass a delay with both `min` and `max` unset.
	/// A live player picks [`Latest`](crate::media::MoqDecodeStart::Latest), which skips the backlog
	/// but reaches back by the playout delay plus the warmup, as far as the max delay and the
	/// track's max age keep groups, so a player switching renditions trims at the last media it
	/// played.
	#[uniffi(default = None)]
	pub start: Option<crate::media::MoqDecodeStart>,
}

/// An audio rendition to subscribe to, and how to decode it, for [`MoqAudioConsumer::subscribe`].
#[derive(uniffi::Record)]
pub struct MoqAudioTrackConfig {
	/// The rendition ID in the catalog.
	pub id: String,
	/// The rendition configuration, from the catalog.
	pub rendition: crate::media::MoqAudio,
	/// The PCM layout and playout to decode to.
	pub output: MoqAudioDecoderOutput,
}

/// One audio frame: payload bytes plus a presentation timestamp.
///
/// The producer takes PCM in its configured input format. For playback use
/// the requested sample format with [`MoqAudioConsumer::sample_rate`] and
/// [`MoqAudioConsumer::channels`], which can differ from the catalog.
#[derive(uniffi::Record)]
pub struct MoqAudioFrame {
	/// Presentation timestamp of the first sample.
	pub timestamp: MoqTimestamp,
	/// The samples, in the configured PCM layout.
	pub data: Vec<u8>,
}

/// One item of a [`MoqAudioConsumer`] read, in delivery order: decoded PCM, or a break in it.
///
/// Mirrors `moq_audio::decode::Read`, the same shape as
/// [`MoqVideoRead`](crate::video::MoqVideoRead), so a player handles loss and ends alike
/// for every media type.
#[derive(uniffi::Enum)]
pub enum MoqAudioRead {
	/// Decoded PCM.
	Frame {
		/// The decoded samples.
		frame: MoqAudioFrame,
	},
	/// Media after what was already read was lost: a group was skipped or never arrived,
	/// or a packet's timestamp did not continue the previous one. What follows does not
	/// continue what came before.
	Gap {
		/// The furthest presentation point already read.
		timestamp: MoqTimestamp,
		/// An upper bound on how long until the next frame resumes.
		duration: Duration,
	},
	/// The publisher stopped its encoder: it paused, switched source, or finished.
	///
	/// Frames that follow and start before `end` are the stopped encoder's remaining
	/// media; the first frame at or past it comes from a fresh encoder.
	End {
		/// Where the stopped encoder's media stops.
		end: MoqTimestamp,
	},
	/// A read kind this version of the bindings cannot name yet, carrying no media: read past it.
	Unknown,
}

impl MoqAudioRead {
	/// The binding's read for `read`.
	fn new(read: moq_audio::decode::Read) -> Self {
		match read {
			moq_audio::decode::Read::Frame(frame) => Self::Frame { frame: frame.into() },
			moq_audio::decode::Read::Gap {
				timestamp, duration, ..
			} => Self::Gap {
				timestamp: timestamp.into(),
				duration: crate::ffi::duration(duration),
			},
			moq_audio::decode::Read::End { end, .. } => Self::End { end: end.into() },
			_ => Self::Unknown,
		}
	}
}

/// One packet emitted by a codec-only audio encoder.
#[derive(uniffi::Record)]
pub struct MoqAudioPacket {
	/// Encoded codec payload.
	pub data: Vec<u8>,
}

/// The terminal packets and decoded padding emitted when an audio encoder finishes.
#[derive(uniffi::Record)]
pub struct MoqAudioEncoderFinished {
	/// Packets emitted while draining the encoder.
	pub packets: Vec<MoqAudioPacket>,
	/// Padded samples to discard from the decoded tail.
	pub discard_padding: u64,
}

/// A codec-only audio encoder, independent of any broadcast.
///
/// Submit PCM with [`encode`](Self::encode) and pop packets with [`receive`](Self::receive)
/// until it returns none, as [`MoqVideoEncoder`](crate::video::MoqVideoEncoder) does. At the
/// end of input, [`finish`](Self::finish) drains the rest and closes it.
#[derive(uniffi::Object)]
pub struct MoqAudioEncoder {
	inner: std::sync::Mutex<Option<moq_audio::encode::Encoder>>,
}

fn encode_config(output: &MoqAudioEncoderOutput) -> Result<moq_audio::encode::Config, MoqError> {
	let sample_rate = output.sample_rate.unwrap_or(48_000);
	let layout = moq_audio::Layout::from_channels(output.channels.unwrap_or(2))?;
	let input = moq_audio::encode::Input::new(sample_rate, layout);
	let mut config = moq_audio::encode::Config::from_input(output.codec.codec(), &input);
	config.bitrate = output.bitrate.map(moq_net::bandwidth::Rate::from_bps);
	Ok(output.packetize(config))
}

fn audio_packets(packets: impl IntoIterator<Item = moq_audio::encode::Encoded>) -> Vec<MoqAudioPacket> {
	packets
		.into_iter()
		.map(|packet| MoqAudioPacket {
			data: packet.payload.to_vec(),
		})
		.collect()
}

#[uniffi::export]
impl MoqAudioEncoder {
	/// Open a codec-only encoder from codec-side output settings.
	///
	/// AAC starts with the encoder's priming, which the AudioSpecificConfig cannot declare: 2112
	/// samples on AudioToolbox (macOS and iOS), none on Media Foundation (Windows), and 1024 from
	/// the software encoder elsewhere. Stamp packet `n` at `origin + n * 1024 - priming` samples, as the
	/// audio producer does, or the audio decodes that much late. The producer picks an origin at
	/// least the priming past zero and past the previous stream's end, so no packet stamps
	/// negative or overlaps it.
	///
	/// Async and named `open` to match [`MoqVideoEncoder::open`](crate::video::MoqVideoEncoder::open).
	#[uniffi::constructor]
	pub async fn open(output: MoqAudioEncoderOutput) -> Result<Arc<Self>, MoqError> {
		let encoder = moq_audio::encode::Encoder::new(&encode_config(&output)?)?;
		Ok(Arc::new(Self {
			inner: std::sync::Mutex::new(Some(encoder)),
		}))
	}

	/// Number of interleaved samples per channel required by `encode`.
	pub fn frame_size(&self) -> Result<u64, MoqError> {
		Ok(self
			.inner
			.lock()
			.checked()?
			.as_ref()
			.ok_or(MoqError::Closed)?
			.frame_size() as u64)
	}

	/// The init that publishes this encoder's packets through
	/// [`MoqMediaTrackProducer::audio`](crate::media::MoqMediaTrackProducer::audio):
	/// an OpusHead or an AudioSpecificConfig.
	pub fn track_init(&self) -> Result<crate::media::MoqAudioInit, MoqError> {
		let guard = self.inner.lock().checked()?;
		let encoder = guard.as_ref().ok_or(MoqError::Closed)?;
		let format = match encoder.codec() {
			moq_audio::encode::Codec::Opus => crate::media::MoqAudioFormat::opus(),
			moq_audio::encode::Codec::Aac => crate::media::MoqAudioFormat::aac(),
			codec => return Err(moq_audio::Error::Unsupported(format!("no audio init for {codec}")).into()),
		};
		let data = encoder.catalog().description.ok_or(MoqError::Unsupported)?;
		Ok(crate::media::MoqAudioInit {
			format,
			data: data.to_vec(),
			label: None,
		})
	}

	/// Retune the live encoder in bits per second.
	pub async fn set_bitrate(&self, bitrate: u64) -> Result<(), MoqError> {
		let mut guard = self.inner.lock().checked()?;
		guard
			.as_mut()
			.ok_or(MoqError::Closed)?
			.set_bitrate(moq_net::bandwidth::Rate::from_bps(bitrate))?;
		Ok(())
	}

	/// Submit one codec-sized interleaved f32 PCM frame, whose packet `receive` returns.
	pub async fn encode(&self, pcm: Vec<f32>) -> Result<(), MoqError> {
		let mut guard = self.inner.lock().checked()?;
		guard.as_mut().ok_or(MoqError::Closed)?.encode(&pcm)?;
		Ok(())
	}

	/// Pop the oldest ready packet, or none while the codec holds the rest; call until none.
	pub fn receive(&self) -> Result<Option<MoqAudioPacket>, MoqError> {
		let mut guard = self.inner.lock().checked()?;
		let packet = guard.as_mut().ok_or(MoqError::Closed)?.receive()?;
		Ok(packet.map(|packet| MoqAudioPacket {
			data: packet.payload.to_vec(),
		}))
	}

	/// Mark the end of input, so `receive` returns every packet the codec still holds,
	/// without padding or closing the encoder.
	///
	/// Since nothing is padded, the input the codec's lookahead still holds never comes out:
	/// AAC drops its priming's worth, the last 2112 samples on AudioToolbox (44 ms at 48 kHz) or
	/// 1024 from the software encoder, and primes again from the next frame. Media Foundation's
	/// AAC, Opus, and PCM drop nothing. End a stream with `finish` instead.
	pub async fn flush(&self) -> Result<(), MoqError> {
		let mut guard = self.inner.lock().checked()?;
		guard.as_mut().ok_or(MoqError::Closed)?.flush()?;
		Ok(())
	}

	/// Drain the encoder, optionally padding one final partial frame.
	pub async fn finish(&self, pcm: Vec<f32>) -> Result<MoqAudioEncoderFinished, MoqError> {
		let encoder = self.inner.lock().checked()?.take().ok_or(MoqError::Closed)?;
		let finish = encoder.finish(&pcm)?;
		Ok(MoqAudioEncoderFinished {
			discard_padding: finish.discard_padding() as u64,
			packets: audio_packets(finish.into_packets()),
		})
	}

	/// Release the codec, dropping any packet not yet received, as dropping the handle does but
	/// without waiting for a garbage collector. A call in flight finishes first. Later calls fail
	/// with `Closed`; closing again is a no-op.
	pub fn close(&self) {
		let encoder = self.inner.lock().recover().take();
		drop(encoder);
	}
}

impl From<moq_audio::Frame> for MoqAudioFrame {
	fn from(f: moq_audio::Frame) -> Self {
		Self {
			timestamp: f.timestamp.into(),
			data: f.data.to_vec(),
		}
	}
}

impl TryFrom<MoqAudioFrame> for moq_audio::Frame {
	type Error = moq_audio::Error;

	fn try_from(f: MoqAudioFrame) -> Result<Self, Self::Error> {
		Ok(Self::new(f.timestamp.try_into()?, f.data.into()))
	}
}

// ---- Producer ----

/// Producer for a raw-audio track.
///
/// Constructed from a broadcast's media catalog. Each [`write`](Self::write) accepts an
/// [`MoqAudioFrame`] whose `data` is PCM in the format declared by the [`MoqAudioEncoderInput`]
/// passed at publish time.
///
/// Released before its finish, it ends its track cleanly while nobody wants it; a reader that still
/// does reads `Dropped` (a remote reader sees `Internal`), unless this producer served a track
/// request and a request handler is live: then the broadcast's next request for the track serves
/// it, once per join so a handler failing every time cannot loop. Still open when its broadcast
/// closes, it is released then, and a reader still reading reads `Unroutable`.
#[derive(uniffi::Object)]
pub struct MoqAudioProducer {
	inner: std::sync::Mutex<Option<moq_audio::encode::Producer>>,
	/// The claim itself; [`reservation`](Self::reservation) hands out only views of it.
	reservation: std::sync::Mutex<Option<Arc<moq_net::bandwidth::Reservation>>>,
	/// Held so the reservation's registry outlives extra bandwidth handles.
	_bandwidth: Option<Arc<MoqAllocator>>,
	hold: crate::producer::Hold,
}

// Closed with its broadcast before its finish, the track is released as a drop would.
impl crate::producer::Child for MoqAudioProducer {
	fn close(&self) {
		let _guard = crate::ffi::runtime().enter();
		let producer = self.inner.lock().recover().take();
		if producer.is_some() {
			self.reservation.lock().recover().take();
		}
		drop(producer);
		self.hold.release();
	}
}

impl Drop for MoqAudioProducer {
	fn drop(&mut self) {
		let _guard = crate::ffi::runtime().enter();
		self.reservation.get_mut().recover().take();
		drop(self.inner.get_mut().recover().take());
	}
}

impl MoqAudioProducer {
	fn track_demand(&self) -> Result<moq_net::track::Demand, MoqError> {
		let guard = self.inner.lock().checked()?;
		let producer = guard.as_ref().ok_or(MoqError::Closed)?;
		Ok(producer.demand())
	}
}

#[uniffi::export]
impl MoqAudioProducer {
	/// A watch-only handle to whether this audio track has subscribers.
	pub fn demand(&self) -> Result<Arc<MoqTrackDemand>, MoqError> {
		Ok(MoqTrackDemand::new(self.track_demand()?))
	}

	/// Release the track without finishing it, as dropping the handle does but without waiting
	/// for a garbage collector. A write in flight finishes first. Later calls fail with `Closed`;
	/// closing again is a no-op.
	pub fn close(&self) {
		crate::producer::Child::close(self);
	}

	/// Re-anchor the timeline to the next frame's timestamp.
	///
	/// Call this before writing after an idle gap so the gap remains visible in
	/// the audio PTS instead of being compressed out by the running sample count.
	pub fn reanchor(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::runtime().enter();
		let mut guard = self.inner.lock().checked()?;
		let producer = guard.as_mut().ok_or(MoqError::Closed)?;
		producer.reanchor();
		Ok(())
	}

	/// Encode and publish one PCM frame.
	pub fn write(&self, frame: MoqAudioFrame) -> Result<(), MoqError> {
		let _guard = crate::ffi::runtime().enter();
		let frame = moq_audio::Frame::try_from(frame)?;
		let mut guard = self.inner.lock().checked()?;
		let producer = guard.as_mut().ok_or(MoqError::Closed)?;
		producer.write(&frame).map_err(MoqError::writing_audio)?;
		Ok(())
	}

	/// This encoder's bandwidth reservation, if it was published against a
	/// [`MoqAllocator`]. The producer owns the claim, not the handle: dropping the
	/// handle keeps it, and [`finish`](Self::finish) releases it however many handles
	/// remain, after which they read no rate.
	pub fn reservation(&self) -> Option<Arc<MoqReservation>> {
		let guard = self.reservation.lock().recover();
		Some(Arc::new(MoqReservation::borrowed(guard.as_ref()?)))
	}

	/// Drain the encoder and finish the audio track.
	///
	/// With a known end the catalog serves the track until history eviction (max age or 64 tracks).
	/// Otherwise the broadcast keeps it until close.
	/// Finishing also lets go of the broadcast, which goes offline unless another handle, such as
	/// its `MoqRoute`, keeps it live.
	pub fn finish(&self) -> Result<(), MoqError> {
		let _guard = crate::ffi::runtime().enter();
		let owner = self.hold.owner()?;
		// Held through the flush, so a racing broadcast close waits it out instead of
		// missing a track that still publishes.
		let mut inner = self.inner.lock().checked()?;
		let producer = inner.take().ok_or(MoqError::Closed)?;
		// Recovered, not checked: the producer is already taken, so its claim goes with it.
		self.reservation.lock().recover().take();
		// A failed finish already ended the track with an error, so readers see the failure
		// rather than `Dropped`, as a failed video drain does.
		let result = producer.finish().map_err(MoqError::writing_audio);
		let result = match result {
			Ok(Some(hold)) => {
				owner.keep(hold);
				Ok(())
			}
			Ok(None) => Ok(()),
			Err(err) => Err(err),
		};
		self.hold.release();
		result
	}
}

#[uniffi::export]
impl MoqAudioProducer {
	/// Open an audio track on the catalog's broadcast. The catalog rendition is
	/// registered immediately so subscribers can find the track even
	/// before the first frame is written.
	///
	/// Set `options.bandwidth` to reserve this track's bitrate against the session's
	/// allocator. Following the grant waits on the Rust audio producer; this
	/// call only claims the share so a co-resident video encoder sizes itself
	/// against what is left.
	#[uniffi::constructor]
	pub fn new(
		catalog: &crate::media::MoqMediaCatalogProducer,
		options: MoqAudioProducerOptions,
	) -> Result<Arc<MoqAudioProducer>, MoqError> {
		Self::open(catalog, None, options)
	}

	/// Open an audio track on the track a subscriber's `request` asks for, as [`new`](Self::new)
	/// does on a track of its own.
	///
	/// This is how an on-demand publisher serves a track asked for again after its producer was
	/// released while read: serve it with the options it was first published with. Options that
	/// change the track info its readers hold end the track with `MalformedTrack` and fail here;
	/// nothing checks the codec settings, which its readers decode with, so keep those too. The
	/// request names the track, so [`MoqAudioProducerOptions::track`] must be `None`, and it
	/// must belong to the catalog's broadcast. A config the codec refuses rejects the request
	/// with `NotFound`.
	#[uniffi::constructor]
	pub fn requested(
		catalog: &crate::media::MoqMediaCatalogProducer,
		request: Arc<crate::producer::MoqTrackRequest>,
		options: MoqAudioProducerOptions,
	) -> Result<Arc<MoqAudioProducer>, MoqError> {
		Self::open(catalog, Some(request), options)
	}
}

impl MoqAudioProducer {
	fn open(
		catalog: &crate::media::MoqMediaCatalogProducer,
		request: Option<Arc<crate::producer::MoqTrackRequest>>,
		options: MoqAudioProducerOptions,
	) -> Result<Arc<MoqAudioProducer>, MoqError> {
		let _guard = crate::ffi::runtime().enter();
		let owner = catalog.owner();

		let MoqAudioProducerOptions {
			input,
			output,
			track,
			bandwidth,
		} = options;
		let format = input.format.as_ref().into();
		let layout = moq_audio::Layout::from_channels(input.channels)?;
		let mut input = moq_audio::encode::Input::new(input.sample_rate, layout);
		input.format = format;
		// The binding surface takes an explicit track name, so pin it here rather
		// than letting the codec derive one.
		let mut options = moq_audio::encode::Options::default();
		options.track = track;
		options.config = moq_audio::encode::Config::from_input(output.codec.codec(), &input);
		if let Some(sample_rate) = output.sample_rate {
			options.config.sample_rate = sample_rate;
		}
		if let Some(channels) = output.channels {
			options.config.layout = moq_audio::Layout::from_channels(channels)?;
		}
		options.config.bitrate = output.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		options.config = output.packetize(options.config);
		if output.frame_duration.is_none() && output.codec.codec() == moq_audio::encode::Codec::Aac {
			// from_input sized this at the input rate. The codec rate may be the
			// override above, and AAC's own frame is 1024 samples of that rate.
			let mut rated = input.clone();
			rated.sample_rate = options.config.sample_rate;
			options.config.frame_duration =
				moq_audio::encode::Config::from_input(moq_audio::encode::Codec::Aac, &rated).frame_duration;
		}
		if let Some(bandwidth) = &bandwidth {
			options.bandwidth = bandwidth.inner().clone();
		}

		let producer = match request {
			None => owner.with_state(|state| {
				Ok(moq_audio::encode::Producer::new(
					&state.broadcast,
					state.catalog.clone(),
					input,
					&options,
				)?)
			})?,
			Some(request) => {
				let catalog = owner.with_state(|state| Ok(state.catalog.clone()))?;
				request.answer_in(owner, |request| {
					Ok(moq_audio::encode::Producer::requested(
						request, catalog, input, &options,
					)?)
				})?
			}
		};

		// Producer::new does not reserve today (only capture does), so the
		// binding holds the claim itself. Passing the allocator into Options
		// means the Rust producer will reserve and follow whenever it starts to.
		let reservation = bandwidth
			.as_ref()
			.map(|bandwidth| Arc::new(bandwidth.inner().reserve(&producer.demand(), producer.bitrate())));

		owner.adopt(Arc::new(MoqAudioProducer {
			inner: std::sync::Mutex::new(Some(producer)),
			reservation: std::sync::Mutex::new(reservation),
			_bandwidth: bandwidth,
			hold: crate::producer::Hold::new(owner),
		}))
	}
}

// ---- Consumer ----

struct ConsumerInner {
	consumer: moq_audio::decode::Consumer,
	delay: Arc<AtomicU64>,
}

impl ConsumerInner {
	async fn next(&mut self) -> Result<Option<MoqAudioRead>, MoqError> {
		let read = self.consumer.read().await;
		self.delay.store(nanos(self.consumer.delay()), Ordering::Relaxed);
		Ok(read?.map(MoqAudioRead::new))
	}
}

/// The playout delay as the nanoseconds [`MoqAudioConsumer::delay`] reads back.
fn nanos(duration: Duration) -> u64 {
	crate::ffi::duration(duration).as_nanos() as u64
}

/// Consumer for a raw-audio track.
#[derive(uniffi::Object)]
pub struct MoqAudioConsumer {
	sample_rate: u32,
	channels: u32,
	task: Task<ConsumerInner>,
	/// Mirrors the decoder's delay after each read, so it stays readable while
	/// [`Self::next`] holds the decoder.
	delay: Arc<AtomicU64>,
}

#[uniffi::export]
impl MoqAudioConsumer {
	/// The next decoded frame, gap, or encoder end, or `None` once the track ends. A packet the
	/// codec rejects is dropped (and logged) rather than returned as an error.
	pub async fn next(&self) -> Result<Option<MoqAudioRead>, MoqError> {
		self.task.run(|mut state| async move { state.next().await }).await
	}

	/// Delivered PCM sample rate in Hz after resampling, resolved at subscribe time.
	pub fn sample_rate(&self) -> u32 {
		self.sample_rate
	}

	/// Delivered PCM channel count after remixing. A native count alone does
	/// not identify speaker positions.
	pub fn channels(&self) -> u32 {
		self.channels
	}

	/// The playout delay to hold ahead of the playhead: the fixed
	/// [`MoqAudioDecoderOutput::delay`]'s min, or with
	/// [`MoqAudioDecoderOutput::estimate`] the estimate from every frame read
	/// so far.
	///
	/// The estimate measures when [`Self::next`] returns each frame, so call it
	/// again as soon as the previous frame is handled rather than pacing reads
	/// to the speaker.
	pub fn delay(&self) -> Duration {
		Duration::from_nanos(self.delay.load(Ordering::Relaxed))
	}

	/// Make current and future reads return `Cancelled`.
	///
	/// Terminal: the decoder session is released here, not when the handle is.
	pub fn cancel(&self) {
		self.task.cancel();
	}
}

fn audio_config(catalog_audio: crate::media::MoqAudio) -> Result<hang::catalog::AudioConfig, MoqError> {
	if !catalog_audio.enabled {
		return Err(MoqError::NotFound);
	}
	let codec = catalog_audio
		.codec
		.parse::<hang::catalog::AudioCodec>()
		.map_err(|err| MoqError::UnsupportedConfig {
			reason: err.to_string(),
		})?;

	if matches!(codec, hang::catalog::AudioCodec::Unknown(_)) {
		return Err(MoqError::UnsupportedConfig {
			reason: format!("unknown audio codec: {codec}"),
		});
	}

	let mut config = hang::catalog::AudioConfig::new(codec, catalog_audio.sample_rate, catalog_audio.channel_count);
	config.start = catalog_audio.start;
	config.end = catalog_audio.end;
	config.timescale = catalog_audio.timescale;
	config.label = catalog_audio.label;
	config.track = catalog_audio.track;
	config.bitrate = catalog_audio.bitrate;
	config.autoselect = catalog_audio.autoselect;
	config.preference = catalog_audio.preference;
	config.description = catalog_audio.description.map(Into::into);
	config.container = catalog_audio.container.try_into()?;
	config.jitter = catalog_audio.jitter;
	config.warmup = catalog_audio.warmup;
	Ok(config)
}

#[uniffi::export]
impl MoqAudioConsumer {
	/// Subscribe to an audio rendition and decode it inside the bindings, as
	/// [`MoqMediaTrackConsumer::subscribe`](crate::media::MoqMediaTrackConsumer::subscribe) reads
	/// one encoded. The rendition comes from the catalog (see
	/// [`MoqMediaCatalogConsumer::next`](crate::media::MoqMediaCatalogConsumer::next));
	/// the codec is inferred from it. A codec, layout, or description the decoder cannot open
	/// returns [`MoqError::UnsupportedConfig`] before requesting the broadcast.
	///
	/// A [disabled](crate::media::MoqAudio::enabled) rendition returns [`MoqError::NotFound`]: no
	/// frames are coming.
	///
	/// The rendition's [`track`](crate::media::MoqAudio::track), or its `id` when unset, is subscribed in the broadcast its
	/// [`broadcast`](crate::media::MoqAudio::broadcast) reference names.
	#[uniffi::constructor]
	pub async fn subscribe(
		broadcast: &MoqBroadcastConsumer,
		config: MoqAudioTrackConfig,
	) -> Result<Arc<MoqAudioConsumer>, MoqError> {
		let MoqAudioTrackConfig {
			id,
			rendition: catalog_audio,
			output,
		} = config;
		let reference = catalog_audio.broadcast.clone();
		let cfg = audio_config(catalog_audio)?;

		let mut config = moq_audio::decode::Options::default();
		config.output.format = output.format.as_ref().into();
		config.output.sample_rate = output.sample_rate;
		config.output.layout = output
			.channels
			.map(moq_audio::Layout::from_channels)
			.transpose()
			.map_err(|err| MoqError::UnsupportedConfig {
				reason: err.to_string(),
			})?;
		config.delay = output.delay.map(Into::into).unwrap_or_default();
		config.estimate = output.estimate;
		config.start = match output.start.unwrap_or_default() {
			crate::media::MoqDecodeStart::Oldest => moq_audio::decode::Start::Oldest,
			crate::media::MoqDecodeStart::Latest => moq_audio::decode::Start::Latest,
		};

		// Only carry the Arc through the driver's poll frames. Returning the full
		// consumer by value leaves too little stack for Opus on Swift workers.
		broadcast
			.driver
			.watch(async {
				// Binding can immediately start an on-demand job for a sibling.
				let prepared = moq_audio::decode::Consumer::prepare(&cfg, config)?;
				let binding = broadcast.binding(reference.as_deref())?;
				let consumer = prepared.subscribe(&binding, id).await?;
				let delay = Arc::new(AtomicU64::new(nanos(consumer.delay())));
				Ok(Arc::new(MoqAudioConsumer {
					sample_rate: consumer.sample_rate(),
					channels: consumer.layout().channels(),
					task: Task::new(ConsumerInner {
						consumer,
						delay: delay.clone(),
					})
					.supervised(broadcast.driver.clone()),
					delay,
				}))
			})
			.await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::media::{MoqAudio, MoqContainer};

	/// Codecs compare and hash by value, and their names are distinct.
	#[test]
	fn codecs_name_compare_and_hash_by_value() {
		assert_eq!(MoqAudioCodec::opus().name(), "opus");
		assert_eq!(MoqAudioCodec::aac().name(), "aac");
		assert_eq!(
			std::collections::HashSet::from([MoqAudioCodec::opus(), MoqAudioCodec::opus()]).len(),
			1
		);
		assert_ne!(MoqAudioCodec::opus(), MoqAudioCodec::aac());
	}

	fn catalog_audio(codec: &str) -> MoqAudio {
		MoqAudio {
			start: None,
			end: None,
			timescale: 1000,
			label: None,
			broadcast: None,
			track: None,
			codec: codec.to_string(),
			description: None,
			sample_rate: 48_000,
			channel_count: 2,
			bitrate: None,
			enabled: true,
			autoselect: true,
			preference: 0,
			container: MoqContainer::Legacy,
			jitter: None,
			warmup: None,
		}
	}

	#[tokio::test]
	async fn unsupported_audio_before_sibling_resolution() {
		let origin = crate::origin::MoqOriginProducer::new(Default::default());
		let route = origin.route("catalog".into(), Default::default()).unwrap();
		let _claim = origin.claim("missing".into(), Default::default()).unwrap();
		let catalog = origin.consume().request("catalog".into(), None).await.unwrap();
		// The sibling would wait on the claim. Without an origin even binding it would fail.
		for broadcast in [catalog, route.broadcast().consume().unwrap()] {
			let mut rendition = catalog_audio("flac");
			rendition.broadcast = Some("./missing".into());
			let result = MoqAudioConsumer::subscribe(
				&broadcast,
				MoqAudioTrackConfig {
					id: "audio".into(),
					rendition,
					output: MoqAudioDecoderOutput {
						format: MoqAudioSampleFormat::f32(),
						sample_rate: None,
						channels: None,
						delay: None,
						estimate: true,
						start: None,
					},
				},
			)
			.await;
			assert!(
				matches!(result, Err(MoqError::UnsupportedConfig { .. })),
				"{:?}",
				result.err()
			);
		}
	}

	#[test]
	fn audio_selection_round_trips_through_the_catalog() {
		for (autoselect, preference) in [(false, i32::MIN), (true, 0), (false, i32::MAX)] {
			let mut catalog = moq_mux::catalog::hang::Catalog::default();
			let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			audio.autoselect = autoselect;
			audio.preference = preference;
			catalog.audio.renditions.insert("audio".into(), audio);
			let mut converted = crate::media::convert_catalog(catalog, moq_net::Timestamp::ZERO).unwrap();
			let config = audio_config(converted.audio.remove("audio").unwrap()).unwrap();
			assert_eq!((config.autoselect, config.preference), (autoselect, preference));
		}
	}

	/// The decoder starts the catalog warmup earlier, so it must survive the trip through the FFI
	/// record.
	#[test]
	fn audio_config_keeps_the_warmup() {
		let mut audio = catalog_audio("opus");
		audio.warmup = Some(Duration::from_millis(80));
		let config = audio_config(audio).unwrap();
		assert_eq!(config.warmup, Some(Duration::from_millis(80)));
	}

	#[test]
	fn audio_config_refuses_disabled_renditions() {
		let mut config = catalog_audio("opus");
		config.enabled = false;
		assert!(matches!(audio_config(config.clone()), Err(MoqError::NotFound)));
		config.enabled = true;
		assert!(audio_config(config).is_ok());
	}

	#[test]
	fn audio_config_accepts_opus() {
		let config = audio_config(catalog_audio("opus")).unwrap();
		assert!(matches!(config.codec, hang::catalog::AudioCodec::Opus));
	}

	#[test]
	fn audio_config_accepts_aac() {
		let config = audio_config(catalog_audio("mp4a.40.2")).unwrap();
		assert!(matches!(config.codec, hang::catalog::AudioCodec::AAC(_)));
	}

	#[test]
	fn audio_config_accepts_pcm() {
		let config = audio_config(catalog_audio("pcm")).unwrap();
		assert!(matches!(config.codec, hang::catalog::AudioCodec::Pcm));
	}

	#[test]
	fn audio_config_preserves_a_codec_the_decoder_checks() {
		// In the catalog, and decodable in a browser, but not by every moq-audio backend.
		let config = audio_config(catalog_audio("flac")).unwrap();
		assert!(matches!(config.codec, hang::catalog::AudioCodec::Flac));
	}

	/// The advertised jitter floors the estimated playout delay, so it must survive the trip
	/// through the FFI record.
	#[test]
	fn audio_config_keeps_the_advertised_jitter() {
		let mut audio = catalog_audio("opus");
		audio.jitter = Some(Duration::from_millis(60));
		let config = audio_config(audio).unwrap();
		assert_eq!(config.jitter, Some(Duration::from_millis(60)));
	}

	#[test]
	fn audio_config_rejects_unknown_codec() {
		let error = audio_config(catalog_audio("unknown")).unwrap_err();
		assert!(matches!(error, MoqError::UnsupportedConfig { .. }));
	}

	#[tokio::test(start_paused = true)]
	async fn retired_audio_producers_keep_clean_tails_for_late_readers() {
		let broadcast = crate::producer::MoqBroadcastProducer::new().unwrap();
		let catalog = crate::media::MoqMediaCatalogProducer::new(broadcast.clone()).unwrap();
		let reader = broadcast.consume_inner().unwrap();
		for index in 0..4 {
			let audio = MoqAudioProducer::new(
				&catalog,
				MoqAudioProducerOptions {
					input: MoqAudioEncoderInput {
						format: MoqAudioSampleFormat::f32(),
						sample_rate: 48_000,
						channels: 1,
					},
					output: MoqAudioEncoderOutput {
						codec: MoqAudioCodec::opus(),
						sample_rate: None,
						channels: None,
						bitrate: None,
						frame_duration: None,
					},
					track: Some(format!("audio-{index}")),
					bandwidth: None,
				},
			)
			.unwrap();
			// A partial codec frame makes finish publish the final packet and lookahead.
			audio
				.write(MoqAudioFrame {
					timestamp: MoqTimestamp {
						value: 0,
						scale: Some(1),
					},
					data: vec![0.1_f32; 860].into_iter().flat_map(f32::to_ne_bytes).collect(),
				})
				.unwrap();
			audio.finish().unwrap();
			drop(audio);
			broadcast
				.with_state(|state| {
					assert_eq!(state.catalog.snapshot().audio.renditions.len(), index + 1);
					Ok(())
				})
				.unwrap();
		}
		catalog.finish().unwrap();
		for index in 0..4 {
			let mut track = reader
				.track(&format!("audio-{index}"))
				.unwrap()
				.subscribe(None)
				.await
				.unwrap();
			let mut frames = 0;
			while let Some(mut group) = track.recv_group().await.unwrap() {
				while group.read_frame().await.unwrap().is_some() {
					frames += 1;
				}
			}
			assert!(frames > 0);
		}
	}

	/// Sample formats compare and hash by value, and their names are distinct.
	#[test]
	fn sample_formats_name_compare_and_hash_by_value() {
		let all = [
			MoqAudioSampleFormat::u8(),
			MoqAudioSampleFormat::s16(),
			MoqAudioSampleFormat::s32(),
			MoqAudioSampleFormat::f32(),
			MoqAudioSampleFormat::u8_planar(),
			MoqAudioSampleFormat::s16_planar(),
			MoqAudioSampleFormat::s32_planar(),
			MoqAudioSampleFormat::f32_planar(),
		];
		let names: std::collections::HashSet<_> = all.iter().map(|format| format.name()).collect();
		assert_eq!(names.len(), all.len());
		assert_eq!(MoqAudioSampleFormat::f32_planar().name(), "f32-planar");
		assert_eq!(std::collections::HashSet::from(all.clone()).len(), all.len());
		assert_eq!(MoqAudioSampleFormat::s16(), MoqAudioSampleFormat::s16());
		assert_eq!(
			moq_audio::Format::from(MoqAudioSampleFormat::s16_planar().as_ref()),
			moq_audio::Format::S16Planar
		);
	}

	#[tokio::test]
	async fn codec_only_encoder_uses_the_codec_frame_default() {
		let output = MoqAudioEncoderOutput {
			codec: MoqAudioCodec::opus(),
			sample_rate: None,
			channels: None,
			bitrate: None,
			frame_duration: None,
		};
		let encoder = MoqAudioEncoder::open(output).await.unwrap();
		let samples = encoder.frame_size().unwrap() as usize * 2;
		encoder.encode(vec![0.0; samples]).await.unwrap();
		assert!(!encoder.receive().unwrap().unwrap().data.is_empty());
		assert!(encoder.receive().unwrap().is_none(), "one packet per frame");
		encoder.flush().await.unwrap();
		assert!(encoder.receive().unwrap().is_none(), "libopus holds nothing");
		encoder.finish(Vec::new()).await.unwrap();
		assert!(matches!(encoder.frame_size(), Err(MoqError::Closed)));
	}

	fn opus_output(frame_duration: Option<Duration>) -> MoqAudioEncoderOutput {
		MoqAudioEncoderOutput {
			codec: MoqAudioCodec::opus(),
			sample_rate: Some(48_000),
			channels: Some(2),
			bitrate: None,
			frame_duration,
		}
	}

	#[tokio::test]
	async fn a_closed_encoder_refuses_calls() {
		let encoder = MoqAudioEncoder::open(opus_output(None)).await.unwrap();
		encoder.close();
		encoder.close();
		assert!(encoder.inner.lock().unwrap().is_none(), "the codec outlived the close");
		assert!(matches!(encoder.encode(vec![0.0; 1920]).await, Err(MoqError::Closed)));
		assert!(matches!(encoder.receive(), Err(MoqError::Closed)));
		assert!(matches!(encoder.finish(Vec::new()).await, Err(MoqError::Closed)));
	}

	#[tokio::test]
	async fn codec_only_encoder_packetizes_by_frame_duration() {
		for (frame_duration, frame_size) in [(None, 960), (Some(10), 480), (Some(20), 960)] {
			let encoder = MoqAudioEncoder::open(opus_output(frame_duration.map(Duration::from_millis)))
				.await
				.unwrap();
			assert_eq!(encoder.frame_size().unwrap(), frame_size, "{frame_duration:?} ms");
		}
	}

	#[tokio::test]
	async fn codec_only_encoder_reports_its_opus_head() {
		let encoder = MoqAudioEncoder::open(opus_output(None)).await.unwrap();
		let init = encoder.track_init().unwrap();
		assert_eq!(init.format, crate::media::MoqAudioFormat::opus());
		assert_eq!(&init.data[..8], b"OpusHead");
		// Channel count, then a nonzero pre-skip for the codec lookahead.
		assert_eq!(init.data[9], 2);
		assert_ne!(u16::from_le_bytes([init.data[10], init.data[11]]), 0);
	}

	#[tokio::test]
	async fn codec_only_encoder_retunes_its_bitrate() {
		let encoder = MoqAudioEncoder::open(opus_output(None)).await.unwrap();
		encoder.set_bitrate(32_000).await.unwrap();
		let samples = encoder.frame_size().unwrap() as usize * 2;
		encoder.encode(vec![0.0; samples]).await.unwrap();
		assert!(!encoder.receive().unwrap().unwrap().data.is_empty());
		encoder.finish(Vec::new()).await.unwrap();
		assert!(matches!(encoder.set_bitrate(64_000).await, Err(MoqError::Closed)));
		assert!(matches!(encoder.track_init(), Err(MoqError::Closed)));
	}
}
