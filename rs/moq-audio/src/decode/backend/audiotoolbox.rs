//! AudioToolbox's `AudioConverter`, the platform decoder on macOS and iOS.
//!
//! Decodes AAC (LC, HE-AAC v1 and v2, multichannel), AC-3, E-AC-3, MP3, and FLAC
//! to interleaved `f32` at the rate and channel layout the converter reports,
//! reordered into the canonical [`Layout`] order.
//!
//! AudioToolbox's decoders trim their own latency from the start of the output
//! after every (re)start and answer `kAudioConverterPrimeInfo` with zero (they
//! refuse `kAudioConverterPrimeMethod` outright), so the first output comes back
//! short of its packet. The backend puts that much silence back in front, where a
//! raw decoder such as FFmpeg's or symphonia emits its warmup, so every output
//! spans its own packet and every sample sits where the packet timestamps put it.
//! That latency is the decoder's, not priming the encoder declared, so the backend
//! reports no startup delay and the front end has nothing to track. AAC-LC and FLAC
//! trim nothing, and AAC-LC comes out sample-aligned with symphonia's output on the
//! same stream.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;

use hang::catalog::{AudioCodec, AudioConfig};
use objc2_audio_toolbox::{
	AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterGetProperty, AudioConverterGetPropertyInfo,
	AudioConverterNew, AudioConverterRef, AudioConverterReset, AudioConverterSetProperty, AudioFormatGetProperty,
	AudioFormatGetPropertyInfo, AudioFormatInfo, kAudioConverterCurrentOutputStreamDescription,
	kAudioConverterDecompressionMagicCookie, kAudioConverterOutputChannelLayout,
	kAudioFormatProperty_ChannelLayoutForBitmap, kAudioFormatProperty_ChannelLayoutForTag,
	kAudioFormatProperty_FirstPlayableFormatFromList, kAudioFormatProperty_FormatInfo, kAudioFormatProperty_FormatList,
};
use objc2_core_audio_types::{
	AudioBuffer, AudioBufferList, AudioChannelDescription, AudioChannelLabel, AudioChannelLayout, AudioFormatID,
	AudioFormatListItem, AudioStreamBasicDescription, AudioStreamPacketDescription, kAudioChannelLabel_Center,
	kAudioChannelLabel_CenterSurround, kAudioChannelLabel_LFEScreen, kAudioChannelLabel_Left,
	kAudioChannelLabel_LeftSurround, kAudioChannelLabel_LeftSurroundDirect, kAudioChannelLabel_Mono,
	kAudioChannelLabel_RearSurroundLeft, kAudioChannelLabel_RearSurroundRight, kAudioChannelLabel_Right,
	kAudioChannelLabel_RightSurround, kAudioChannelLabel_RightSurroundDirect, kAudioChannelLayoutTag_UseChannelBitmap,
	kAudioChannelLayoutTag_UseChannelDescriptions, kAudioFormatAC3, kAudioFormatEnhancedAC3, kAudioFormatFLAC,
	kAudioFormatFlagsNativeFloatPacked, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC, kAudioFormatMPEG4AAC_HE,
	kAudioFormatMPEG4AAC_HE_V2, kAudioFormatMPEGLayer3,
};

use super::{Backend, Rejected, Submitted};
use crate::decode::Decoded;
use crate::layout::Speaker;
use crate::{Activity, Error, Layout, aac};

pub(super) const NAME: &str = "audiotoolbox";

/// Returned by [`feed`] when it has no packet for the converter, which makes
/// `AudioConverterFillComplexBuffer` hand back what it decoded so far. Any
/// status other than `noErr` does; this one is ours, so it never collides
/// with a framework error.
const STARVED: i32 = i32::from_be_bytes(*b"moq?");

/// Bytes in one interleaved `f32` sample.
const SAMPLE_BYTES: u32 = size_of::<f32>() as u32;

/// The catalog codecs this backend opens.
pub(super) fn supports(catalog: &AudioConfig) -> bool {
	matches!(
		catalog.codec,
		AudioCodec::AAC(_) | AudioCodec::Ac3 | AudioCodec::Ec3 | AudioCodec::Mp3 | AudioCodec::Flac
	)
}

pub(super) struct AudioToolbox {
	converter: Converter,
	input: Box<Input>,
	sample_rate: u32,
	layout: Layout,
	/// For each output channel in canonical order, the converter channel that feeds
	/// it, or `None` when the converter already decodes the canonical order.
	reorder: Option<Vec<usize>>,
	/// Frames the converter withholds from its first output after each start.
	latency: usize,
	/// Frames of silence owed ahead of the next output, standing in for what the
	/// converter withheld since it last started.
	pad: usize,
	/// Frames to ask the converter for per call: one packet's worth.
	chunk: u32,
	/// Unwraps ADTS for AAC; `None` for every other codec.
	aac: Option<aac::Description>,
	/// E-AC-3, whose packets must carry six audio blocks (see [`eac3_blocks`]).
	eac3: bool,
	/// Outputs decoded but not yet received.
	ready: VecDeque<Decoded>,
}

/// An owned `AudioConverterRef`, disposed on drop.
struct Converter(AudioConverterRef);

// SAFETY: an AudioConverter has no thread affinity, and `AudioToolbox` only
// reaches it through `&mut self`, so calls never overlap.
unsafe impl Send for Converter {}

// A panic in a call leaves at worst a converter mid-packet, which `reset` recovers.
impl std::panic::UnwindSafe for Converter {}
impl std::panic::RefUnwindSafe for Converter {}

impl Drop for Converter {
	fn drop(&mut self) {
		// SAFETY: the converter was created by `AudioConverterNew` and is disposed once.
		unsafe { AudioConverterDispose(self.0) };
	}
}

/// What the input callback hands the converter next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feed {
	/// `packet` is waiting to be decoded.
	Packet,
	/// No packet is waiting; the converter returns what it has.
	Starved,
	/// The input has ended; the converter drains what it still holds.
	End,
}

/// The input callback's state, boxed so the pointer handed to the converter stays put.
struct Input {
	feed: Feed,
	/// The packet being decoded. The converter may read it until it next calls
	/// [`feed`], so it is only replaced after the converter has asked for more.
	packet: Vec<u8>,
	description: AudioStreamPacketDescription,
}

impl AudioToolbox {
	/// Opens the codec the catalog describes, refusing what this OS's AudioToolbox has no decoder for.
	pub(super) fn open(catalog: &AudioConfig) -> Result<Box<dyn Backend>, Error> {
		let (format, cookie, aac) = match &catalog.codec {
			AudioCodec::AAC(codec) => {
				let description = aac::description(catalog, codec.profile)?;
				if !matches!(
					description.config.profile,
					aac::PROFILE_LC | aac::PROFILE_SBR | aac::PROFILE_PS
				) {
					return Err(Error::Unsupported(format!(
						"audiotoolbox decodes AAC-LC and HE-AAC (got mp4a.40.{})",
						description.config.profile
					)));
				}
				let cookie = esds(&description.bytes)?;
				(kAudioFormatMPEG4AAC, Some(cookie), Some(description))
			}
			AudioCodec::Flac => (kAudioFormatFLAC, Some(flac_cookie(catalog)?), None),
			AudioCodec::Ac3 => (kAudioFormatAC3, None, None),
			AudioCodec::Ec3 => (kAudioFormatEnhancedAC3, None, None),
			AudioCodec::Mp3 => (kAudioFormatMPEGLayer3, None, None),
			codec => return Err(Error::Unsupported(format!("audiotoolbox cannot decode {codec}"))),
		};
		let cookie = cookie.as_deref();
		if cookie.is_none() && (catalog.sample_rate == 0 || catalog.channel_count == 0) {
			return Err(Error::Unsupported(format!(
				"{} catalog must declare a sample rate and channel count",
				catalog.codec
			)));
		}

		let input = input_format(format, catalog, cookie)?;
		let output = AudioStreamBasicDescription {
			mSampleRate: input.mSampleRate,
			mFormatID: kAudioFormatLinearPCM,
			mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
			mBytesPerPacket: SAMPLE_BYTES * input.mChannelsPerFrame,
			mFramesPerPacket: 1,
			mBytesPerFrame: SAMPLE_BYTES * input.mChannelsPerFrame,
			mChannelsPerFrame: input.mChannelsPerFrame,
			mBitsPerChannel: 8 * SAMPLE_BYTES,
			mReserved: 0,
		};

		let mut raw: AudioConverterRef = std::ptr::null_mut();
		// SAFETY: both descriptions and the out pointer are valid for the call.
		let status =
			unsafe { AudioConverterNew(NonNull::from(&input), NonNull::from(&output), NonNull::from(&mut raw)) };
		if status != 0 || raw.is_null() {
			return Err(Error::Unsupported(format!(
				"audiotoolbox has no {} decoder: {}",
				catalog.codec,
				fourcc(status)
			)));
		}
		let converter = Converter(raw);

		if let Some(cookie) = cookie {
			// SAFETY: the converter is live and the cookie outlives the call, which copies it.
			let status = unsafe {
				AudioConverterSetProperty(
					converter.0,
					kAudioConverterDecompressionMagicCookie,
					cookie.len() as u32,
					NonNull::from(cookie).cast(),
				)
			};
			if status != 0 {
				return Err(Error::Unsupported(format!(
					"audiotoolbox refused the {} configuration: {}",
					catalog.codec,
					fourcc(status)
				)));
			}
		}

		// What the converter will actually emit, which is what the backend reports.
		let output: AudioStreamBasicDescription =
			converter.property(kAudioConverterCurrentOutputStreamDescription, "output format")?;
		if output.mFormatID != kAudioFormatLinearPCM
			|| output.mFormatFlags != kAudioFormatFlagsNativeFloatPacked
			|| output.mChannelsPerFrame == 0
			|| output.mSampleRate < 1.0
			|| output.mSampleRate.fract() != 0.0
			|| output.mSampleRate > f64::from(u32::MAX)
		{
			return Err(Error::Codec(format!(
				"audiotoolbox chose an unusable output format: {output:?}"
			)));
		}
		let labels = converter.labels(output.mChannelsPerFrame)?;
		let (layout, reorder) = layout(&labels)?;

		Ok(Box::new(Self {
			converter,
			input: Box::new(Input {
				feed: Feed::Starved,
				packet: Vec::new(),
				description: AudioStreamPacketDescription {
					mStartOffset: 0,
					mVariableFramesInPacket: 0,
					mDataByteSize: 0,
				},
			}),
			sample_rate: output.mSampleRate as u32,
			layout,
			reorder,
			latency: latency(input.mFormatID),
			pad: latency(input.mFormatID),
			// A packet's worth when the codec fixes it; FLAC's varies, and any size works,
			// since `pull` keeps asking until the converter wants more input.
			chunk: match input.mFramesPerPacket {
				0 => 4096,
				frames => frames,
			},
			aac,
			eac3: input.mFormatID == kAudioFormatEnhancedAC3,
			ready: VecDeque::new(),
		}))
	}

	/// Drop the converter's history, which makes it trim its latency again.
	fn restart(&mut self) -> Result<(), Error> {
		self.converter.reset()?;
		self.input.feed = Feed::Starved;
		self.pad = self.latency;
		Ok(())
	}

	/// Run the converter until it asks for input it doesn't have, readying what it
	/// decoded, and return whether that was anything, or the status it refused the input with.
	fn pull(&mut self) -> Result<Result<bool, Rejected>, Error> {
		let channels = self.layout.channels();
		let mut samples: Vec<f32> = Vec::new();

		loop {
			let start = samples.len();
			samples.resize(start + (self.chunk * channels) as usize, 0.0);
			let mut frames = self.chunk;
			let mut output = AudioBufferList {
				mNumberBuffers: 1,
				mBuffers: [AudioBuffer {
					mNumberChannels: channels,
					mDataByteSize: self.chunk * channels * SAMPLE_BYTES,
					mData: samples[start..].as_mut_ptr().cast(),
				}],
			};

			// SAFETY: `output` points at `chunk` frames of `samples`, and the user data is
			// the boxed `Input` that `feed` expects, which nothing else touches meanwhile.
			let status = unsafe {
				AudioConverterFillComplexBuffer(
					self.converter.0,
					Some(feed),
					(&raw mut *self.input).cast(),
					NonNull::from(&mut frames),
					NonNull::from(&mut output),
					std::ptr::null_mut(),
				)
			};
			samples.truncate(start + (frames.min(self.chunk) * channels) as usize);

			match status {
				// A full chunk, with more to come for the same input.
				0 if frames > 0 => continue,
				// Drained after the end of input.
				0 => break,
				// The converter consumed the packet and wants another.
				STARVED => break,
				status => {
					// The converter may still point into the packet; a restart lets it go
					// before the buffer is reused. Output already readied stays.
					self.restart()?;
					return Ok(Err(Rejected::decode(format!("audiotoolbox: {}", fourcc(status)))));
				}
			}
		}

		if samples.is_empty() {
			return Ok(Ok(false));
		}
		if self.pad > 0 {
			samples.splice(0..0, std::iter::repeat_n(0.0, self.pad * channels as usize));
			self.pad = 0;
		}
		let samples = match &self.reorder {
			Some(order) => samples
				.chunks_exact(order.len())
				.flat_map(|frame| order.iter().map(|&channel| frame[channel]))
				.collect(),
			None => samples,
		};
		self.ready.push_back(Decoded {
			samples,
			activity: Activity::Active,
		});
		Ok(Ok(true))
	}
}

impl Backend for AudioToolbox {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		let payload = match &self.aac {
			Some(description) => match description.payload(packet) {
				Ok(payload) => payload,
				Err(rejected) => return Ok(Err(rejected)),
			},
			None => packet,
		};
		if payload.is_empty() {
			return Ok(Err(Rejected::decode("audiotoolbox cannot decode an empty packet")));
		}
		if self.eac3 {
			match eac3_blocks(payload) {
				Ok(6) => {}
				Ok(blocks) => {
					return Ok(Err(Rejected::decode(format!(
						"audiotoolbox decodes E-AC-3 with 6 audio blocks per syncframe (got {blocks})"
					))));
				}
				Err(rejected) => return Ok(Err(rejected)),
			}
		}

		// `pull` returns only once the converter asked for input past the last packet,
		// so it no longer reads the buffer being replaced.
		self.input.packet.clear();
		self.input.packet.extend_from_slice(payload);
		self.input.feed = Feed::Packet;
		// A packet it cannot parse, the converter drops without a word. Every codec here
		// readies some output for each packet it decodes, the first included.
		match self.pull()? {
			Ok(true) => Ok(Ok(())),
			Ok(false) => Ok(Err(Rejected::decode(format!(
				"audiotoolbox decoded nothing from a {}-byte packet",
				payload.len()
			)))),
			Err(rejected) => Ok(Err(rejected)),
		}
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.input.feed = Feed::End;
		// A refused drain loses only what the converter held, and it restarts either way.
		if let Err(Rejected(reason)) = self.pull()? {
			tracing::warn!(%reason, "dropping what audiotoolbox held at a flush");
		}
		// A converter that has seen the end of input takes no more until it restarts.
		self.restart()
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.ready.clear();
		self.restart()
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

/// Frames AudioToolbox withholds from the first output after a start: its SBR filter
/// banks, MP3's synthesis filter, and for AC-3 and E-AC-3 the 256-frame transform
/// overlap plus 32 it holds back until the next packet (and never flushes). The
/// conformance tests check each against FFmpeg's decoders and the consumer's timeline.
#[expect(non_upper_case_globals, reason = "AudioToolbox names its constants in C style")]
fn latency(format: AudioFormatID) -> usize {
	match format {
		kAudioFormatMPEG4AAC_HE | kAudioFormatMPEG4AAC_HE_V2 => 962,
		kAudioFormatAC3 | kAudioFormatEnhancedAC3 => 288,
		kAudioFormatMPEGLayer3 => 529,
		_ => 0,
	}
}

/// Audio blocks in an E-AC-3 packet's first syncframe, which every substream of the
/// frame shares. With fewer than six, a packet (256 to 768 frames) is shorter than
/// the 288 frames the converter withholds after a start, so the first ones ready
/// nothing and the silence `pull` puts back would no longer line up with them.
fn eac3_blocks(packet: &[u8]) -> Result<u8, Rejected> {
	// Both syntaxes put bsid in the top five bits of byte 5. An E-AC-3 stream may start
	// with an AC-3 core frame (bsid 10 or less), whose byte 4 is fscod and frmsizecod
	// and which always carries six blocks. Otherwise byte 4 is fscod and numblkscod,
	// after the syncword (16 bits) and strmtyp/substreamid/frmsiz (16).
	match packet {
		[0x0b, 0x77, _, _, _, bsi, ..] if bsi >> 3 <= 10 => Ok(6),
		[0x0b, 0x77, _, _, info, _, ..] => Ok(match info >> 6 {
			// fscod 3 is a reduced sample rate, whose frames always carry six blocks.
			3 => 6,
			_ => [1, 2, 3, 6][usize::from((info >> 4) & 0b11)],
		}),
		_ => Err(Rejected::decode("E-AC-3 packet does not start with a syncframe")),
	}
}

/// The converter's input callback: hands over the waiting packet, or says there is none.
///
/// # Safety
///
/// `user` must be the `Input` that [`AudioToolbox::pull`] passed, exclusively borrowed for the call.
unsafe extern "C-unwind" fn feed(
	_converter: AudioConverterRef,
	packets: NonNull<u32>,
	data: NonNull<AudioBufferList>,
	descriptions: *mut *mut AudioStreamPacketDescription,
	user: *mut c_void,
) -> i32 {
	// SAFETY: the caller guarantees `user` is the exclusively borrowed `Input`, and the
	// converter passes valid `packets` and `data` pointers.
	let (input, packets, data) = unsafe { (&mut *user.cast::<Input>(), packets.as_ptr(), &mut *data.as_ptr()) };
	let buffer = &mut data.mBuffers[0];
	data.mNumberBuffers = 1;
	buffer.mNumberChannels = 0;

	match input.feed {
		Feed::Packet => {
			input.feed = Feed::Starved;
			input.description = AudioStreamPacketDescription {
				mStartOffset: 0,
				mVariableFramesInPacket: 0,
				mDataByteSize: input.packet.len() as u32,
			};
			buffer.mDataByteSize = input.packet.len() as u32;
			buffer.mData = input.packet.as_mut_ptr().cast();
			// SAFETY: `packets` is valid, and `descriptions` when non-null; the description
			// lives in the boxed `Input`, which outlives the converter's use of it.
			unsafe {
				*packets = 1;
				if !descriptions.is_null() {
					*descriptions = &raw mut input.description;
				}
			}
			0
		}
		Feed::Starved | Feed::End => {
			buffer.mDataByteSize = 0;
			buffer.mData = std::ptr::null_mut();
			// SAFETY: `packets` is valid for the call.
			unsafe { *packets = 0 };
			// Zero packets with `noErr` is how the converter learns the input ended.
			if input.feed == Feed::End { 0 } else { STARVED }
		}
	}
}

impl Converter {
	/// Read a fixed-size property.
	fn property<T: Copy>(&self, id: u32, what: &str) -> Result<T, Error> {
		let mut value = std::mem::MaybeUninit::<T>::zeroed();
		let mut size = size_of::<T>() as u32;
		// SAFETY: `value` holds `size` writable bytes, and every `T` read here is plain old data.
		let status = unsafe {
			AudioConverterGetProperty(self.0, id, NonNull::from(&mut size), NonNull::from(&mut value).cast())
		};
		if status != 0 || size as usize != size_of::<T>() {
			return Err(Error::Codec(format!("audiotoolbox {what}: {}", fourcc(status))));
		}
		// SAFETY: the converter wrote the whole value.
		Ok(unsafe { value.assume_init() })
	}

	fn reset(&self) -> Result<(), Error> {
		// SAFETY: the converter is live.
		let status = unsafe { AudioConverterReset(self.0) };
		match status {
			0 => Ok(()),
			status => Err(Error::Codec(format!("audiotoolbox reset: {}", fourcc(status)))),
		}
	}

	/// The speaker label of each output channel, in the converter's order.
	fn labels(&self, channels: u32) -> Result<Vec<AudioChannelLabel>, Error> {
		let mut size = 0u32;
		// SAFETY: the converter is live and `size` is writable.
		let status = unsafe {
			AudioConverterGetPropertyInfo(
				self.0,
				kAudioConverterOutputChannelLayout,
				&mut size,
				std::ptr::null_mut(),
			)
		};
		if status != 0 || size == 0 {
			// Mono and stereo need no layout to name their speakers.
			return match channels {
				1 => Ok(vec![kAudioChannelLabel_Mono]),
				2 => Ok(vec![kAudioChannelLabel_Left, kAudioChannelLabel_Right]),
				_ => Err(Error::Unsupported(format!(
					"audiotoolbox names no speakers for {channels} channels: {}",
					fourcc(status)
				))),
			};
		}

		let mut layout = ChannelLayout::with_size(size as usize);
		// SAFETY: the buffer holds `size` writable, suitably aligned bytes.
		let status = unsafe {
			AudioConverterGetProperty(
				self.0,
				kAudioConverterOutputChannelLayout,
				NonNull::from(&mut size),
				NonNull::new_unchecked(layout.as_mut_ptr()),
			)
		};
		if status != 0 {
			return Err(Error::Codec(format!("audiotoolbox output layout: {}", fourcc(status))));
		}
		let labels = layout.labels(size as usize)?;
		if labels.len() != channels as usize {
			return Err(Error::Codec(format!(
				"audiotoolbox names {} speakers for {channels} channels",
				labels.len()
			)));
		}
		Ok(labels)
	}
}

/// An `AudioChannelLayout`, whose description array runs past the struct.
struct ChannelLayout(Vec<u64>);

impl ChannelLayout {
	fn with_size(bytes: usize) -> Self {
		Self(vec![0; bytes.max(size_of::<AudioChannelLayout>()).div_ceil(8)])
	}

	fn as_mut_ptr(&mut self) -> *mut c_void {
		self.0.as_mut_ptr().cast()
	}

	fn header(&self) -> &AudioChannelLayout {
		// SAFETY: the buffer is at least one `AudioChannelLayout`, 8-byte aligned, and zeroed or
		// written by AudioToolbox, and every bit pattern of its integer fields is valid.
		unsafe { &*self.0.as_ptr().cast::<AudioChannelLayout>() }
	}

	/// Expand the layout to one label per channel, looking up a tag or bitmap's speakers.
	///
	/// `size` is how many bytes AudioToolbox wrote.
	fn labels(&self, size: usize) -> Result<Vec<AudioChannelLabel>, Error> {
		let header = *self.header();
		if header.mChannelLayoutTag == kAudioChannelLayoutTag_UseChannelDescriptions {
			self.descriptions(size)
		} else if header.mChannelLayoutTag == kAudioChannelLayoutTag_UseChannelBitmap {
			Self::expand(kAudioFormatProperty_ChannelLayoutForBitmap, &header.mChannelBitmap.0)
		} else {
			Self::expand(kAudioFormatProperty_ChannelLayoutForTag, &header.mChannelLayoutTag)
		}
	}

	/// The label of each channel description, whatever the tag says.
	fn descriptions(&self, size: usize) -> Result<Vec<AudioChannelLabel>, Error> {
		let count = self.header().mNumberChannelDescriptions as usize;
		let offset = std::mem::offset_of!(AudioChannelLayout, mChannelDescriptions);
		if offset + count * size_of::<AudioChannelDescription>() > size.min(self.0.len() * 8) {
			return Err(Error::Codec("audiotoolbox channel layout is truncated".into()));
		}
		// SAFETY: the descriptions lie within the buffer, checked above, contiguous after the
		// header at a multiple of their alignment, and the pointer is derived from the whole
		// buffer rather than from the header's one-element array.
		let descriptions = unsafe {
			std::slice::from_raw_parts(
				self.0
					.as_ptr()
					.cast::<u8>()
					.add(offset)
					.cast::<AudioChannelDescription>(),
				count,
			)
		};
		Ok(descriptions
			.iter()
			.map(|description| description.mChannelLabel)
			.collect())
	}

	/// Ask AudioToolbox for the descriptions a tag or bitmap stands for.
	fn expand(property: u32, specifier: &u32) -> Result<Vec<AudioChannelLabel>, Error> {
		let value = *specifier;
		let specifier: *const c_void = std::ptr::from_ref(specifier).cast();
		let mut size = 0u32;
		// SAFETY: the specifier is one `u32`, as both properties take.
		let status = unsafe { AudioFormatGetPropertyInfo(property, 4, specifier, NonNull::from(&mut size)) };
		if status != 0 {
			return Err(Error::Unsupported(format!(
				"audiotoolbox cannot expand channel layout {value:#x}: {}",
				fourcc(status)
			)));
		}
		let mut layout = ChannelLayout::with_size(size as usize);
		// SAFETY: the buffer holds `size` writable, suitably aligned bytes.
		let status = unsafe { AudioFormatGetProperty(property, 4, specifier, &mut size, layout.as_mut_ptr()) };
		if status != 0 {
			return Err(Error::Codec(format!(
				"audiotoolbox channel layout {value:#x} expansion: {}",
				fourcc(status)
			)));
		}
		layout.descriptions(size as usize)
	}
}

/// The canonical [`Layout`] a converter's channel labels describe, and the
/// reorder that puts them in its order, or `None` when they already are.
fn layout(labels: &[AudioChannelLabel]) -> Result<(Layout, Option<Vec<usize>>), Error> {
	let speakers = labels
		.iter()
		.map(|&label| speaker(label))
		.collect::<Option<Vec<Speaker>>>()
		.ok_or_else(|| Error::Unsupported(format!("audiotoolbox decodes speakers with no layout: {labels:?}")))?;

	// AudioToolbox's surround pair is the side pair of 5.1 and 7.1, and the rear pair
	// of quad, so try it as the side pair first and then as the rear.
	let rear: Vec<Speaker> = speakers
		.iter()
		.map(|speaker| match speaker {
			Speaker::SideLeft => Speaker::BackLeft,
			Speaker::SideRight => Speaker::BackRight,
			other => *other,
		})
		.collect();
	let rear_free = !speakers
		.iter()
		.any(|s| matches!(s, Speaker::BackLeft | Speaker::BackRight));

	for speakers in std::iter::once(&speakers).chain(rear_free.then_some(&rear)) {
		for layout in NAMED {
			let Some(order) = reorder(layout, speakers) else {
				continue;
			};
			let identity = order.iter().enumerate().all(|(index, &channel)| index == channel);
			return Ok((layout, (!identity).then_some(order)));
		}
	}

	Err(Error::Unsupported(format!(
		"audiotoolbox decodes a layout with no canonical order: {labels:?}"
	)))
}

/// Every layout that names its speakers.
const NAMED: [Layout; 10] = [
	Layout::Mono,
	Layout::Stereo,
	Layout::TwoPointOne,
	Layout::ThreePointZero,
	Layout::Quad,
	Layout::FourPointZero,
	Layout::FivePointZero,
	Layout::FivePointOne,
	Layout::SixPointOne,
	Layout::SevenPointOne,
];

/// For each of `layout`'s speakers in order, the index of the channel in `speakers` that feeds
/// it, or `None` unless `speakers` is exactly that layout's speakers in some order.
fn reorder(layout: Layout, speakers: &[Speaker]) -> Option<Vec<usize>> {
	let canonical = layout.speakers()?;
	if canonical.len() != speakers.len() {
		return None;
	}
	canonical
		.iter()
		.map(|want| speakers.iter().position(|have| have == want))
		.collect()
}

#[expect(non_upper_case_globals, reason = "AudioToolbox names its constants in C style")]
fn speaker(label: AudioChannelLabel) -> Option<Speaker> {
	Some(match label {
		kAudioChannelLabel_Left => Speaker::FrontLeft,
		kAudioChannelLabel_Right => Speaker::FrontRight,
		kAudioChannelLabel_Center | kAudioChannelLabel_Mono => Speaker::FrontCenter,
		kAudioChannelLabel_LFEScreen => Speaker::Lfe,
		kAudioChannelLabel_LeftSurround | kAudioChannelLabel_LeftSurroundDirect => Speaker::SideLeft,
		kAudioChannelLabel_RightSurround | kAudioChannelLabel_RightSurroundDirect => Speaker::SideRight,
		kAudioChannelLabel_RearSurroundLeft => Speaker::BackLeft,
		kAudioChannelLabel_RearSurroundRight => Speaker::BackRight,
		kAudioChannelLabel_CenterSurround => Speaker::BackCenter,
		_ => return None,
	})
}

/// The compressed input format: AudioToolbox fills in what the cookie or the codec
/// fixes, then for AAC picks the richest layer it can play, such as HE-AAC's SBR over
/// its AAC-LC core, at the output rate and channels that layer decodes to.
fn input_format(
	format: AudioFormatID,
	catalog: &AudioConfig,
	cookie: Option<&[u8]>,
) -> Result<AudioStreamBasicDescription, Error> {
	let mut asbd = AudioStreamBasicDescription {
		mSampleRate: f64::from(catalog.sample_rate),
		mFormatID: format,
		mFormatFlags: 0,
		mBytesPerPacket: 0,
		mFramesPerPacket: 0,
		mBytesPerFrame: 0,
		mChannelsPerFrame: catalog.channel_count,
		mBitsPerChannel: 0,
		mReserved: 0,
	};

	let mut size = size_of::<AudioStreamBasicDescription>() as u32;
	let (specifier, specifier_size) = match cookie {
		Some(cookie) => (cookie.as_ptr().cast::<c_void>(), cookie.len() as u32),
		None => (std::ptr::null(), 0),
	};
	// SAFETY: the cookie, when there is one, is `specifier_size` readable bytes, and `asbd`
	// is a writable description of `size` bytes.
	let status = unsafe {
		AudioFormatGetProperty(
			kAudioFormatProperty_FormatInfo,
			specifier_size,
			specifier,
			&mut size,
			(&raw mut asbd).cast(),
		)
	};
	if status != 0 {
		return Err(Error::Unsupported(format!(
			"audiotoolbox cannot describe {}: {}",
			catalog.codec,
			fourcc(status)
		)));
	}
	// Only AAC comes in layers; the format list refuses codecs without them.
	if format != kAudioFormatMPEG4AAC {
		return Ok(asbd);
	}

	let info = AudioFormatInfo {
		mASBD: asbd,
		mMagicCookie: cookie.map_or(NonNull::dangling(), |cookie| NonNull::from(cookie).cast()),
		mMagicCookieSize: cookie.map_or(0, |cookie| cookie.len() as u32),
	};
	let specifier: *const c_void = (&raw const info).cast();
	let specifier_size = size_of::<AudioFormatInfo>() as u32;
	let mut size = 0u32;
	// SAFETY: the specifier is a valid `AudioFormatInfo` whose cookie outlives the call.
	let status = unsafe {
		AudioFormatGetPropertyInfo(
			kAudioFormatProperty_FormatList,
			specifier_size,
			specifier,
			NonNull::from(&mut size),
		)
	};
	let item = size_of::<AudioFormatListItem>();
	if status != 0 || (size as usize) < item {
		return Err(Error::Unsupported(format!(
			"audiotoolbox lists no {} formats: {}",
			catalog.codec,
			fourcc(status)
		)));
	}
	let mut items = vec![
		AudioFormatListItem {
			mASBD: asbd,
			mChannelLayoutTag: 0,
		};
		size as usize / item
	];
	// SAFETY: `items` holds `size` writable bytes of `AudioFormatListItem`.
	let status = unsafe {
		AudioFormatGetProperty(
			kAudioFormatProperty_FormatList,
			specifier_size,
			specifier,
			&mut size,
			items.as_mut_ptr().cast(),
		)
	};
	if status != 0 {
		return Err(Error::Unsupported(format!(
			"audiotoolbox lists no {} formats: {}",
			catalog.codec,
			fourcc(status)
		)));
	}
	items.truncate(size as usize / item);

	let mut index = 0u32;
	let mut size = size_of::<u32>() as u32;
	// SAFETY: the specifier is `items`, and `index` is one writable `u32`.
	let status = unsafe {
		AudioFormatGetProperty(
			kAudioFormatProperty_FirstPlayableFormatFromList,
			(items.len() * item) as u32,
			items.as_ptr().cast(),
			&mut size,
			(&raw mut index).cast(),
		)
	};
	match items.get(index as usize) {
		Some(item) if status == 0 => Ok(item.mASBD),
		_ => Err(Error::Unsupported(format!(
			"audiotoolbox plays no {} format: {}",
			catalog.codec,
			fourcc(status)
		))),
	}
}

/// Wrap an AudioSpecificConfig in the MPEG-4 `ES_Descriptor` AudioToolbox takes
/// as AAC's magic cookie, as an MP4 `esds` box carries it.
fn esds(asc: &[u8]) -> Result<Vec<u8>, Error> {
	/// A descriptor's tag, its length in the four-byte expandable form, then its body.
	fn descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) -> Result<(), Error> {
		let len = u32::try_from(body.len())
			.ok()
			.filter(|len| *len < 1 << 28)
			.ok_or_else(|| Error::Unsupported("aac description is too long".into()))?;
		out.push(tag);
		out.extend([21, 14, 7].map(|shift| 0x80 | ((len >> shift) & 0x7f) as u8));
		out.push((len & 0x7f) as u8);
		out.extend_from_slice(body);
		Ok(())
	}

	// DecoderConfigDescriptor: objectTypeIndication 0x40 (MPEG-4 audio), streamType 5
	// (audio) with the reserved bit set, then the buffer size and bitrates, all unknown.
	let mut config = vec![0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
	descriptor(&mut config, 0x05, asc)?;

	// ES_Descriptor: ES_ID 0 and no flags, the decoder config, and the predefined
	// SLConfigDescriptor MP4 files use.
	let mut es = vec![0, 0, 0];
	descriptor(&mut es, 0x04, &config)?;
	descriptor(&mut es, 0x06, &[0x02])?;

	let mut out = Vec::new();
	descriptor(&mut out, 0x03, &es)?;
	Ok(out)
}

/// FLAC's magic cookie: the catalog's `fLaC` marker and metadata blocks, recast as
/// the whole MP4 `dfLa` box (size, type, a version and flags word, then the
/// metadata blocks), the one spelling AudioToolbox accepts.
fn flac_cookie(catalog: &AudioConfig) -> Result<Vec<u8>, Error> {
	let blocks = catalog
		.description
		.as_ref()
		.and_then(|description| description.strip_prefix(b"fLaC"))
		.filter(|blocks| !blocks.is_empty())
		.ok_or_else(|| Error::Unsupported("flac catalog description must be fLaC and STREAMINFO".into()))?;
	let size = u32::try_from(12 + blocks.len())
		.map_err(|_| Error::Unsupported("flac catalog description is too long".into()))?;
	let mut cookie = size.to_be_bytes().to_vec();
	cookie.extend_from_slice(b"dfLa");
	cookie.extend_from_slice(&[0; 4]);
	cookie.extend_from_slice(blocks);
	Ok(cookie)
}

/// An `OSStatus` as its four-character code when it spells one, else its number.
fn fourcc(status: i32) -> String {
	let bytes = status.to_be_bytes();
	if bytes.iter().all(|byte| byte.is_ascii_graphic() || *byte == b' ') {
		format!("'{}' ({status})", String::from_utf8_lossy(&bytes))
	} else {
		format!("OSStatus {status}")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn aac_5_1_reorders_into_the_canonical_order() {
		// AudioToolbox's AAC 5.1: center first and LFE last.
		let labels = [
			kAudioChannelLabel_Center,
			kAudioChannelLabel_Left,
			kAudioChannelLabel_Right,
			kAudioChannelLabel_LeftSurround,
			kAudioChannelLabel_RightSurround,
			kAudioChannelLabel_LFEScreen,
		];
		let (layout, order) = layout(&labels).unwrap();
		assert_eq!(layout, Layout::FivePointOne);
		assert_eq!(order.unwrap(), [1, 2, 0, 5, 3, 4]);
	}

	#[test]
	fn surround_pair_is_quad_rear_without_a_center() {
		let labels = [
			kAudioChannelLabel_Left,
			kAudioChannelLabel_Right,
			kAudioChannelLabel_LeftSurround,
			kAudioChannelLabel_RightSurround,
		];
		assert_eq!(layout(&labels).unwrap(), (Layout::Quad, None));
	}

	#[test]
	fn canonical_stereo_needs_no_reorder() {
		let labels = [kAudioChannelLabel_Left, kAudioChannelLabel_Right];
		assert_eq!(layout(&labels).unwrap(), (Layout::Stereo, None));
	}

	#[test]
	fn unplaceable_speakers_are_refused() {
		// Left and right of center, AAC's front-wide pair, has no canonical layout.
		let labels = [
			kAudioChannelLabel_Left,
			kAudioChannelLabel_Right,
			objc2_core_audio_types::kAudioChannelLabel_LeftCenter,
		];
		assert!(matches!(layout(&labels), Err(Error::Unsupported(_))));
	}

	#[test]
	fn eac3_blocks_reads_numblkscod() {
		// bsid 16 in byte 5; byte 4 is fscod (top 2 bits) then numblkscod (next 2).
		assert_eq!(eac3_blocks(&[0x0b, 0x77, 0, 0, 0, 16 << 3]).unwrap(), 1);
		assert_eq!(eac3_blocks(&[0x0b, 0x77, 0, 0, 2 << 4, 16 << 3]).unwrap(), 3);
		assert_eq!(eac3_blocks(&[0x0b, 0x77, 0, 0, 3 << 4, 16 << 3]).unwrap(), 6);
		// A reduced sample rate always carries six.
		assert_eq!(eac3_blocks(&[0x0b, 0x77, 0, 0, 3 << 6, 16 << 3]).unwrap(), 6);
	}

	#[test]
	fn eac3_blocks_reads_an_ac3_core_as_six() {
		// AC-3 (bsid 8): byte 4 is fscod 0 and frmsizecod 12, whose bits would read as one block.
		assert_eq!(eac3_blocks(&[0x0b, 0x77, 0, 0, 0x0c, 8 << 3]).unwrap(), 6);
	}

	#[test]
	fn eac3_blocks_refuses_a_packet_without_bsi() {
		assert!(eac3_blocks(&[0x0b, 0x77, 0, 0, 0]).is_err());
		assert!(eac3_blocks(&[0, 0, 0, 0, 0, 0]).is_err());
	}

	#[test]
	fn esds_wraps_the_config() {
		let cookie = esds(&[0x12, 0x10]).unwrap();
		assert_eq!(
			cookie,
			[
				0x03, 0x80, 0x80, 0x80, 0x22, 0, 0, 0, // ES_Descriptor
				0x04, 0x80, 0x80, 0x80, 0x14, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // DecoderConfig
				0x05, 0x80, 0x80, 0x80, 0x02, 0x12, 0x10, // DecoderSpecificInfo
				0x06, 0x80, 0x80, 0x80, 0x01, 0x02, // SLConfig
			]
		);
	}
}
