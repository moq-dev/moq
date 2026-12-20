//! AudioToolbox's `AudioConverter`, the platform AAC-LC encoder on macOS and iOS.
//!
//! Encodes interleaved `f32` at the config's rate and layout, mono through 5.1 and
//! 7.1, after reordering the canonical [`Layout`] into the AAC channel order.
//!
//! The converter primes its output with `kAudioConverterPrimeInfo` leading frames
//! (2112 for AAC-LC), so its packets decode that much late and it emits a few
//! more packets than it was given frames. Packet `n` decodes to the stream's frame
//! `n` delayed by the priming, which is how the front end stamps it, so the backend
//! hands out one packet per submitted frame, holding any the converter readied
//! early until their frame arrives, and drops what it still emits past the last
//! frame at a flush: the priming tail the front end's drain already carried in
//! silent frames.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;

use bytes::Bytes;
use objc2_audio_toolbox::{
	AudioConverterFillComplexBuffer, AudioConverterGetProperty, AudioConverterGetPropertyInfo, AudioConverterPrimeInfo,
	AudioConverterRef, kAudioConverterCompressionMagicCookie, kAudioConverterEncodeBitRate,
	kAudioConverterInputChannelLayout, kAudioConverterOutputChannelLayout, kAudioConverterPrimeInfo,
	kAudioConverterPropertyMaximumOutputPacketSize,
};
use objc2_core_audio_types::{
	AudioBuffer, AudioBufferList, AudioChannelBitmap, AudioChannelDescription, AudioChannelFlags, AudioChannelLayout,
	AudioChannelLayoutTag, AudioStreamBasicDescription, AudioStreamPacketDescription, kAudioChannelLayoutTag_AAC_3_0,
	kAudioChannelLayoutTag_AAC_4_0, kAudioChannelLayoutTag_AAC_5_0, kAudioChannelLayoutTag_AAC_5_1,
	kAudioChannelLayoutTag_AAC_7_1, kAudioChannelLayoutTag_Mono, kAudioChannelLayoutTag_Stereo,
	kAudioFormatFlagsNativeFloatPacked, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};

use super::Backend;
use crate::audiotoolbox::{Converter, esds_asc, fourcc};
use crate::encode::encoder::aac_config;
use crate::encode::{Config, Encoded};
use crate::{Error, Layout};

pub(super) const NAME: &str = "audiotoolbox";

/// Returned by [`feed`] when it has no frame for the converter, which makes
/// `AudioConverterFillComplexBuffer` hand back what it encoded so far. Any status
/// other than `noErr` does; this one is ours, so it never collides with a
/// framework error.
const STARVED: i32 = i32::from_be_bytes(*b"moq?");

/// Bytes in one `f32` sample.
const SAMPLE_BYTES: u32 = size_of::<f32>() as u32;

/// Samples per channel in an AAC-LC packet.
const FRAME_SIZE: u32 = 1024;

/// The `kMPEG4Object_AAC_LC` format flag.
const AAC_LC: u32 = 2;

pub(super) struct AudioToolbox {
	converter: Converter,
	input: Box<Input>,
	/// For each converter channel, the canonical channel that feeds it, or `None`
	/// when the orders agree.
	reorder: Option<&'static [usize]>,
	/// One packet's worth of output buffer.
	scratch: Vec<u8>,
	/// Packets the converter emitted, oldest first, including any it readied ahead
	/// of the frames submitted.
	ready: VecDeque<Encoded>,
	/// Frames submitted whose packets have not been received.
	owed: usize,
	bitrate: u64,
	delay: usize,
}

/// The input callback's state, boxed so the pointer handed to the converter stays put.
struct Input {
	/// The frame being encoded, interleaved in the converter's channel order. The
	/// converter may read it until it next calls [`feed`], so it is only replaced
	/// after the converter has asked for more.
	pcm: Vec<f32>,
	/// Frames of `pcm` already handed over.
	offset: usize,
	channels: u32,
	/// Whether the input has ended, which makes the converter drain what it holds.
	end: bool,
}

impl AudioToolbox {
	/// Opens at the config's rate and layout, refusing what this OS's AudioToolbox
	/// will not encode, or would describe with another AudioSpecificConfig than the
	/// catalog's.
	pub(super) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(config)?))
	}

	fn new(config: &Config) -> Result<Self, Error> {
		let asc = aac_config(config)?.encode().map_err(moq_mux::Error::from)?;
		let (tag, reorder) = channel_order(config.layout)?;
		let channels = config.layout.channels();

		let input = AudioStreamBasicDescription {
			mSampleRate: f64::from(config.sample_rate),
			mFormatID: kAudioFormatLinearPCM,
			mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
			mBytesPerPacket: SAMPLE_BYTES * channels,
			mFramesPerPacket: 1,
			mBytesPerFrame: SAMPLE_BYTES * channels,
			mChannelsPerFrame: channels,
			mBitsPerChannel: 8 * SAMPLE_BYTES,
			mReserved: 0,
		};
		let output = AudioStreamBasicDescription {
			mSampleRate: f64::from(config.sample_rate),
			mFormatID: kAudioFormatMPEG4AAC,
			mFormatFlags: AAC_LC,
			mBytesPerPacket: 0,
			mFramesPerPacket: FRAME_SIZE,
			mBytesPerFrame: 0,
			mChannelsPerFrame: channels,
			mBitsPerChannel: 0,
			mReserved: 0,
		};
		let converter = Converter::new(&input, &output).map_err(|status| {
			Error::Unsupported(format!(
				"audiotoolbox has no AAC encoder for {channels} channel(s) at {} Hz: {}",
				config.sample_rate,
				fourcc(status)
			))
		})?;

		// The input already sits in the output's order, so both name the same layout and
		// the converter maps nothing.
		let layout = AudioChannelLayout {
			mChannelLayoutTag: tag,
			mChannelBitmap: AudioChannelBitmap(0),
			mNumberChannelDescriptions: 0,
			mChannelDescriptions: [AudioChannelDescription {
				mChannelLabel: 0,
				mChannelFlags: AudioChannelFlags(0),
				mCoordinates: [0.0; 3],
			}],
		};
		for (property, what) in [
			(kAudioConverterInputChannelLayout, "input"),
			(kAudioConverterOutputChannelLayout, "output"),
		] {
			converter.set_property(property, &layout).map_err(|status| {
				Error::Unsupported(format!(
					"audiotoolbox refused the {:?} {what} layout: {}",
					config.layout,
					fourcc(status)
				))
			})?;
		}

		let mut backend = Self {
			input: Box::new(Input {
				pcm: Vec::new(),
				offset: 0,
				channels,
				end: false,
			}),
			reorder,
			scratch: Vec::new(),
			ready: VecDeque::new(),
			owed: 0,
			bitrate: 0,
			delay: 0,
			converter,
		};
		if let Some(bitrate) = config.bitrate {
			backend.set_rate(bitrate.as_bps())?;
		}
		backend.bitrate = backend.current_rate()?;

		let prime: AudioConverterPrimeInfo = backend.converter.property(kAudioConverterPrimeInfo, "prime info")?;
		backend.delay = prime.leadingFrames as usize;
		let max: u32 = backend
			.converter
			.property(kAudioConverterPropertyMaximumOutputPacketSize, "maximum packet size")?;
		backend.scratch = vec![0; max as usize];

		// The catalog's ASC is synthesized from the config, so the converter has to agree
		// with it, or a decoder would read the packets as something else.
		let cookie = backend.cookie()?;
		match esds_asc(&cookie) {
			Some(written) if written == &asc[..] => {}
			written => {
				return Err(Error::Unsupported(format!(
					"audiotoolbox describes {:?} AAC with AudioSpecificConfig {written:02x?}, not {:02x?}",
					config.layout,
					&asc[..]
				)));
			}
		}

		Ok(backend)
	}

	/// The converter's magic cookie: the `ES_Descriptor` its packets decode with.
	fn cookie(&self) -> Result<Vec<u8>, Error> {
		let mut size = 0u32;
		// SAFETY: the converter is live and `size` is writable.
		let status = unsafe {
			AudioConverterGetPropertyInfo(
				self.converter.0,
				kAudioConverterCompressionMagicCookie,
				&mut size,
				std::ptr::null_mut(),
			)
		};
		if status != 0 || size == 0 {
			return Err(Error::Codec(format!(
				"audiotoolbox magic cookie size: {}",
				fourcc(status)
			)));
		}
		let mut cookie = vec![0u8; size as usize];
		// SAFETY: `cookie` holds `size` writable bytes.
		let status = unsafe {
			AudioConverterGetProperty(
				self.converter.0,
				kAudioConverterCompressionMagicCookie,
				NonNull::from(&mut size),
				NonNull::new_unchecked(cookie.as_mut_ptr()).cast(),
			)
		};
		if status != 0 {
			return Err(Error::Codec(format!("audiotoolbox magic cookie: {}", fourcc(status))));
		}
		cookie.truncate(size as usize);
		Ok(cookie)
	}

	fn set_rate(&mut self, bitrate: u64) -> Result<(), Error> {
		let rate = u32::try_from(bitrate)
			.map_err(|_| Error::Unsupported(format!("aac bitrate {bitrate} does not fit in 32 bits")))?;
		self.converter
			.set_property(kAudioConverterEncodeBitRate, &rate)
			.map_err(|status| {
				Error::Unsupported(format!(
					"audiotoolbox refused an AAC bitrate of {bitrate}: {}",
					fourcc(status)
				))
			})
	}

	/// The bitrate the converter resolved, which rounds a request to one it encodes.
	fn current_rate(&self) -> Result<u64, Error> {
		let rate: u32 = self.converter.property(kAudioConverterEncodeBitRate, "bitrate")?;
		Ok(rate.into())
	}

	/// Run the converter until it asks for input it doesn't have, readying every
	/// packet it encoded.
	fn pull(&mut self) -> Result<(), Error> {
		loop {
			let mut packets = 1u32;
			let mut description = AudioStreamPacketDescription {
				mStartOffset: 0,
				mVariableFramesInPacket: 0,
				mDataByteSize: 0,
			};
			let mut output = AudioBufferList {
				mNumberBuffers: 1,
				mBuffers: [AudioBuffer {
					mNumberChannels: self.input.channels,
					mDataByteSize: self.scratch.len() as u32,
					mData: self.scratch.as_mut_ptr().cast(),
				}],
			};

			// SAFETY: `output` points at `scratch`, which holds one packet of the converter's
			// maximum size, `description` has room for that packet, and the user data is the
			// boxed `Input` that `feed` expects, which nothing else touches meanwhile.
			let status = unsafe {
				AudioConverterFillComplexBuffer(
					self.converter.0,
					Some(feed),
					(&raw mut *self.input).cast(),
					NonNull::from(&mut packets),
					NonNull::from(&mut output),
					&mut description,
				)
			};
			if packets > 0 {
				let start = description.mStartOffset as usize;
				let payload = self
					.scratch
					.get(start..start + description.mDataByteSize as usize)
					.ok_or_else(|| Error::Codec("audiotoolbox wrote a packet past its buffer".into()))?;
				self.ready.push_back(Encoded::new(Bytes::copy_from_slice(payload)));
			}

			match status {
				// A packet, with possibly more to come from the same input.
				0 if packets > 0 => continue,
				// The input ended and the converter has nothing left.
				0 => return Ok(()),
				// The converter consumed the frame and wants another.
				STARVED => return Ok(()),
				status => {
					// The converter may still point into the frame; a reset lets it go
					// before the buffer is reused.
					self.converter.reset()?;
					// Packets readied ahead of the submitted frames came from the stream the
					// reset ended, so no later frame pairs with them.
					self.ready.truncate(self.owed);
					return Err(Error::Codec(format!("audiotoolbox encode: {}", fourcc(status))));
				}
			}
		}
	}
}

impl Backend for AudioToolbox {
	fn encode(&mut self, pcm: &[f32]) -> Result<(), Error> {
		// `pull` returns only once the converter asked for input past the last frame, so it
		// no longer reads the buffer being replaced.
		let input = &mut *self.input;
		input.pcm.clear();
		match self.reorder {
			Some(order) => input.pcm.extend(
				pcm.chunks_exact(order.len())
					.flat_map(|frame| order.iter().map(|&channel| frame[channel])),
			),
			None => input.pcm.extend_from_slice(pcm),
		}
		input.offset = 0;
		self.pull()?;
		self.owed += 1;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		if self.owed == 0 {
			return Ok(None);
		}
		let packet = self.ready.pop_front();
		if packet.is_some() {
			self.owed -= 1;
		}
		Ok(packet)
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.input.end = true;
		let drained = self.pull();
		self.input.end = false;
		drained?;
		// Past the last frame's packet lies the priming tail, which no frame pairs with.
		self.ready.truncate(self.owed);
		// An ended converter encodes nothing more until it restarts.
		self.converter.reset()
	}

	fn reset(&mut self) {
		let reset = self.converter.reset();
		debug_assert!(reset.is_ok(), "reset failed: {reset:?}");
		self.input.pcm.clear();
		self.input.offset = 0;
		self.ready.clear();
		self.owed = 0;
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		if bitrate == self.bitrate {
			return Ok(());
		}
		self.set_rate(bitrate)?;
		match self.current_rate() {
			Ok(rate) => self.bitrate = rate,
			Err(err) => {
				// Put back the rate the cache and catalog still report.
				self.set_rate(self.bitrate)?;
				return Err(err);
			}
		}
		Ok(())
	}

	fn bitrate(&self) -> u64 {
		self.bitrate
	}

	fn delay(&self) -> usize {
		self.delay
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The AAC layout tag AudioToolbox encodes `layout` as, and for each of its channels the
/// canonical channel that feeds it, or `None` when the orders agree.
///
/// AAC orders a channelConfiguration's channels center first and LFE last. 6.1 is
/// refused by [`aac_config`] before this is asked.
fn channel_order(layout: Layout) -> Result<(AudioChannelLayoutTag, Option<&'static [usize]>), Error> {
	Ok(match layout {
		Layout::Mono => (kAudioChannelLayoutTag_Mono, None),
		Layout::Stereo => (kAudioChannelLayoutTag_Stereo, None),
		// C L R from L R C.
		Layout::ThreePointZero => (kAudioChannelLayoutTag_AAC_3_0, Some(&[2, 0, 1])),
		// C L R Cs from L R C Cs.
		Layout::FourPointZero => (kAudioChannelLayoutTag_AAC_4_0, Some(&[2, 0, 1, 3])),
		// C L R Ls Rs from L R C Ls Rs.
		Layout::FivePointZero => (kAudioChannelLayoutTag_AAC_5_0, Some(&[2, 0, 1, 3, 4])),
		// C L R Ls Rs LFE from L R C LFE Ls Rs.
		Layout::FivePointOne => (kAudioChannelLayoutTag_AAC_5_1, Some(&[2, 0, 1, 4, 5, 3])),
		// channelConfiguration 7 codes a center, three pairs, and an LFE, which
		// AudioToolbox labels C Lc Rc L R Ls Rs LFE and FFmpeg reads as 7.1: C, the
		// fronts, the sides, the backs, and LFE. FFmpeg decodes AAC in browsers and OBS,
		// so the pairs carry what it reads them as, from L R C LFE Lb Rb Ls Rs. The cost:
		// a player that honors AudioToolbox's labels (Safari, macOS players) puts the
		// front pair on front-of-center speakers and the sides and backs one pair forward.
		// A synthesized ASC can say only "config 7", so no mapping suits both readings.
		Layout::SevenPointOne => (kAudioChannelLayoutTag_AAC_7_1, Some(&[2, 0, 1, 6, 7, 4, 5, 3])),
		layout => {
			return Err(Error::Unsupported(format!(
				"audiotoolbox encodes no AAC layout for {layout:?}"
			)));
		}
	})
}

/// The converter's input callback: hands over what is left of the waiting frame, says
/// the input ended, or says there is nothing yet.
///
/// # Safety
///
/// `user` must be the `Input` that [`AudioToolbox::pull`] passed, exclusively borrowed for the call.
unsafe extern "C-unwind" fn feed(
	_converter: AudioConverterRef,
	packets: NonNull<u32>,
	data: NonNull<AudioBufferList>,
	_descriptions: *mut *mut AudioStreamPacketDescription,
	user: *mut c_void,
) -> i32 {
	// SAFETY: the caller guarantees `user` is the exclusively borrowed `Input`, and the
	// converter passes valid `packets` and `data` pointers.
	let (input, packets, data) = unsafe { (&mut *user.cast::<Input>(), packets.as_ptr(), &mut *data.as_ptr()) };
	let channels = input.channels as usize;
	let buffer = &mut data.mBuffers[0];
	data.mNumberBuffers = 1;
	buffer.mNumberChannels = input.channels;

	let remaining = input.pcm.len() / channels - input.offset;
	if remaining == 0 {
		buffer.mDataByteSize = 0;
		buffer.mData = std::ptr::null_mut();
		// SAFETY: `packets` is valid for the call.
		unsafe { *packets = 0 };
		// Zero packets with `noErr` tells the converter the input ended, and drains it.
		return if input.end { 0 } else { STARVED };
	}

	// SAFETY: `packets` is valid for the call.
	let frames = remaining.min(unsafe { *packets } as usize);
	let start = input.offset * channels;
	buffer.mData = input.pcm[start..].as_mut_ptr().cast();
	buffer.mDataByteSize = (frames * channels) as u32 * SAMPLE_BYTES;
	input.offset += frames;
	// SAFETY: `packets` is valid for the call.
	unsafe { *packets = frames as u32 };
	0
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use moq_net::Timestamp;

	use super::*;
	use crate::decode::{self, Decoder};
	use crate::encode::{Codec, Encoder, Input, Options, Producer};
	use crate::{Format, Frame};

	const RATE: u32 = 48_000;

	/// The layouts AAC names with a channelConfiguration.
	const LAYOUTS: [Layout; 7] = [
		Layout::Mono,
		Layout::Stereo,
		Layout::ThreePointZero,
		Layout::FourPointZero,
		Layout::FivePointZero,
		Layout::FivePointOne,
		Layout::SevenPointOne,
	];

	fn aac(layout: Layout) -> Config {
		Config::from_input(Codec::Aac, &Input::new(RATE, layout))
	}

	/// Each channel a sine of its own frequency, so a channel landing elsewhere shows.
	fn tones(channels: usize, frames: usize) -> Vec<f32> {
		(0..frames)
			.flat_map(|frame| {
				(0..channels).map(move |channel| {
					let freq = 300.0 + 250.0 * channel as f32;
					0.3 * (2.0 * std::f32::consts::PI * freq * frame as f32 / RATE as f32).sin()
				})
			})
			.collect()
	}

	/// The normalized correlation of channel `a` of `x` with channel `b` of `y`.
	fn correlation(x: &[f32], a: usize, y: &[f32], b: usize, channels: usize) -> f32 {
		let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
		for (x, y) in x.chunks_exact(channels).zip(y.chunks_exact(channels)) {
			let (x, y) = (f64::from(x[a]), f64::from(y[b]));
			xy += x * y;
			xx += x * x;
			yy += y * y;
		}
		(xy / (xx * yy).sqrt().max(f64::MIN_POSITIVE)) as f32
	}

	#[test]
	fn opens_every_layout_with_the_catalog_asc() {
		for layout in LAYOUTS {
			let enc = Encoder::new(&aac(layout)).unwrap_or_else(|err| panic!("{layout:?}: {err}"));
			assert_eq!(enc.name(), NAME, "{layout:?}");
			assert_eq!(enc.unsignaled_delay(), 2112, "{layout:?}");
			assert!(enc.bitrate().as_bps() > 0, "{layout:?}");
		}
	}

	/// The encoder writes no 6.1 description: it declares channelConfiguration 11 nowhere, and a
	/// synthesized ASC names no program config element.
	#[test]
	fn six_point_one_is_refused() {
		let err = Encoder::new(&aac(Layout::SixPointOne)).err().expect("6.1 refused");
		assert!(err.to_string().contains("no channelConfiguration"), "{err}");
	}

	#[test]
	fn bitrate_retunes_live() {
		let mut enc = Encoder::new(&Config {
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(128_000)),
			..aac(Layout::Stereo)
		})
		.unwrap();
		assert_eq!(enc.bitrate().as_bps(), 128_000);
		let frame = tones(2, 1024);
		for _ in 0..4 {
			enc.encode_all(&frame).unwrap();
		}
		enc.set_bitrate(moq_net::bandwidth::Rate::from_bps(64_000)).unwrap();
		assert_eq!(enc.bitrate().as_bps(), 64_000);
		enc.encode_all(&frame).unwrap();
	}

	/// Encode `frames` of tones and decode them on `backend`, returning the input and the
	/// decoded samples aligned on it.
	fn round_trip(layout: Layout, backend: decode::Backend) -> (Vec<f32>, Vec<f32>) {
		let channels = layout.channels() as usize;
		let mut enc = Encoder::new(&aac(layout)).unwrap();
		let delay = enc.unsignaled_delay();
		// Whole frames, then a partial one for the terminal drain to pad.
		let input = tones(channels, 47 * 1024 + 500);

		let mut packets = Vec::new();
		let mut chunks = input.chunks_exact(1024 * channels);
		for frame in &mut chunks {
			packets.extend(enc.encode_all(frame).unwrap());
		}
		let finish = enc.finish(chunks.remainder()).unwrap();
		let padding = finish.discard_padding();
		packets.extend(finish.into_packets());
		// One packet per frame submitted: 47 whole, the padded tail, and the delay's silence.
		assert_eq!(packets.len(), 48 + (delay - 524).div_ceil(1024), "{layout:?}");

		let catalog = Encoder::new(&aac(layout)).unwrap().catalog();
		let mut dec = Decoder::new(&catalog, &decode::Config { backend }).unwrap();
		assert_eq!(dec.layout(), layout);
		let mut decoded = Vec::new();
		for packet in &packets {
			for output in dec.decode_all(&packet.payload).unwrap() {
				decoded.extend(output.samples);
			}
		}
		assert_eq!(decoded.len(), packets.len() * 1024 * channels, "{layout:?}");
		assert_eq!(decoded.len() / channels - delay - padding, input.len() / channels);
		let decoded = decoded[delay * channels..][..input.len()].to_vec();
		(input, decoded)
	}

	/// Every channel decodes where it was encoded, close to its input, sample-aligned once the
	/// priming is dropped.
	fn assert_round_trip(layout: Layout, backend: decode::Backend) {
		let channels = layout.channels() as usize;
		let (input, decoded) = round_trip(layout, backend);
		// Past the first frames, where the encoder ramps up.
		let skip = 2048 * channels;
		let (input, decoded) = (&input[skip..], &decoded[skip..]);
		for channel in 0..channels {
			// The LFE keeps only what lies under its cutoff.
			if layout.speakers().unwrap()[channel] == crate::layout::Speaker::Lfe {
				continue;
			}
			let own = correlation(input, channel, decoded, channel, channels);
			assert!(own > 0.95, "{layout:?} channel {channel}: {own}");
			for other in (0..channels).filter(|other| *other != channel) {
				let cross = correlation(input, other, decoded, channel, channels);
				assert!(
					cross.abs() < 0.2,
					"{layout:?} channel {other} leaks into {channel}: {cross}"
				);
			}
		}
	}

	#[test]
	fn every_layout_round_trips_through_audiotoolbox() {
		for layout in LAYOUTS {
			assert_round_trip(layout, decode::Backend::Auto);
		}
	}

	/// symphonia decodes AAC-LC mono and stereo only.
	#[test]
	fn stereo_round_trips_through_symphonia() {
		assert_round_trip(Layout::Stereo, decode::Backend::Software);
	}

	/// Published from a zero epoch and read back, the priming decodes ahead of the input on a
	/// timeline with no holes, so the decoder never resets inside it.
	#[kio::test]
	async fn timestamps_are_continuous_across_the_priming() {
		let input = Input::new(RATE, Layout::Stereo);
		let options = Options {
			track: Some("audio".to_string()),
			config: Config::from_input(Codec::Aac, &input),
			..Options::default()
		};
		let catalog_entry = Encoder::new(&options.config).unwrap().catalog();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let subscriber = broadcast.consume();
		let mut producer = Producer::new(&broadcast, catalog, input, &options).unwrap();
		// Everything is published before the first read, so the player keeps it all.
		let decode = decode::Options {
			delay: decode::Delay::default().with_max(Duration::from_secs(60)),
			..decode::Options::new()
		};
		let mut consumer = decode::Consumer::new(&subscriber, &catalog_entry, "audio", decode)
			.await
			.unwrap();

		let pcm = tones(2, RATE as usize / 2);
		let data: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
		producer
			.write(&Frame::new(Timestamp::from_micros(0).unwrap(), data.into()))
			.unwrap();
		let _finished = producer.finish().unwrap();

		let mut next: Option<u64> = None;
		let mut decoded = Vec::new();
		while let Some(read) = consumer.read().await.unwrap() {
			match read {
				decode::Read::Frame(frame) => {
					let at = frame.timestamp.as_micros().unwrap() as u64;
					if let Some(next) = next {
						assert!(at.abs_diff(next) <= 1, "a hole before {at}, expected {next}");
					}
					let samples: Vec<f32> = frame
						.data
						.chunks_exact(Format::F32.bytes_per_sample())
						.map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
						.collect();
					next = Some(at + (samples.len() / 2) as u64 * 1_000_000 / u64::from(RATE));
					decoded.extend(samples);
				}
				decode::Read::Gap { .. } => panic!("the priming read as loss"),
				decode::Read::End { .. } => {}
			}
		}
		// The timeline starts at zero with the priming, so the input follows it by the encoder
		// delay and decodes to its end: the lookahead still in the codec at finish reaches the
		// track rather than being cut off.
		let delay = Encoder::new(&options.config).unwrap().unsignaled_delay();
		assert_eq!(decoded.len(), pcm.len() + delay * 2);
		let tail = 2000 * 2;
		let input = &pcm[pcm.len() - tail..];
		let output = &decoded[decoded.len() - tail..];
		let own = correlation(input, 0, output, 0, 2);
		assert!(
			own > 0.95,
			"the last {} ms decode to {own} of the input",
			tail / 2 * 1000 / RATE as usize
		);
	}
}
