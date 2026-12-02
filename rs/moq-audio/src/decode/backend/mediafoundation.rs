//! Media Foundation decoder MFTs, the platform decoders on Windows.
//!
//! AAC goes through the inbox AAC decoder, which reads SBR and PS in band
//! (HE-AAC v1 and v2) and decodes multichannel configurations. AC-3 and E-AC-3 go
//! through whatever Dolby decoder the host registers: Windows 11 registers one that
//! only passes the bitstream through, which offers no PCM output, so it refuses
//! the track at open and the codec has no decoder there.
//!
//! MP3 and FLAC are not tried: the inbox MP3 decoder merges the first two packets'
//! output and drops the decoder delay, and the inbox FLAC decoder blocks in
//! `ProcessOutput` on the second packet.
//!
//! Each packet goes in as an `IMFSample` and the MFT hands back interleaved PCM in
//! the WAVE channel-mask order, which is the order [`Layout`] interleaves in. The
//! AAC decoder may hold a packet's output until the next packet or a flush.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;

use hang::catalog::{AudioCodec, AudioConfig};
use windows::Win32::Media::MediaFoundation::{
	IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NO_MORE_TYPES, MF_E_NOTACCEPTING,
	MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
	MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_CHANNEL_MASK, MF_MT_AUDIO_NUM_CHANNELS,
	MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION, MFAudioFormat_AAC,
	MFAudioFormat_Dolby_AC3, MFAudioFormat_Dolby_DDPlus, MFAudioFormat_Float, MFAudioFormat_PCM, MFCreateMediaType,
	MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFSTARTUP_LITE, MFSampleExtension_Discontinuity,
	MFShutdown, MFStartup, MFT_CATEGORY_AUDIO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
	MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
	MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_INCOMPLETE,
	MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage, CoTaskMemFree};
use windows::core::GUID;

use super::Backend;
use crate::decode::Decoded;
use crate::{Activity, Error, Layout, aac};

pub(super) const NAME: &str = "mediafoundation";

/// The catalog codecs this backend tries, each only where the host registers a decoder.
pub(super) fn supports(codec: &AudioCodec) -> bool {
	matches!(codec, AudioCodec::AAC(_) | AudioCodec::Ac3 | AudioCodec::Ec3)
}

/// The most PCM one packet decodes to, in frames, for an MFT that reports no
/// output buffer size: an HE-AAC frame, the longest of these codecs'.
const MAX_FRAMES: u32 = 2_048;

pub(super) struct MediaFoundation {
	transform: IMFTransform,
	sample_rate: u32,
	layout: Layout,
	format: Format,
	/// The config ADTS headers must agree with, when the packets carry them.
	adts: Option<moq_mux::codec::aac::Config>,
	/// The output buffer to hand the MFT, which allocates none of its own.
	output_size: u32,
	/// The input sample count, stamped on each sample to keep them in order.
	submitted: i64,
	/// Mark the next packet as the start of new input, after a flush or reset.
	discontinuity: bool,
	/// Samples of an output the MFT has not finished handing back.
	partial: Vec<f32>,
	ready: VecDeque<Decoded>,
	/// Declared last so the MFT is released before Media Foundation shuts down.
	_runtime: Runtime,
}

// SAFETY: a synchronous MFT has no thread affinity: Media Foundation's own
// pipeline drives one from whichever MTA work-queue thread is free, one call at a
// time. `&mut self` keeps the calls serial, and `Runtime` keeps the MTA alive for
// threads that never joined it, wherever the backend moves.
unsafe impl Send for MediaFoundation {}

impl MediaFoundation {
	pub(super) fn open(catalog: &AudioConfig) -> Result<Box<dyn Backend>, Error> {
		let input = Input::new(catalog)?;
		let runtime = Runtime::new()?;
		let transform = enumerate(input.subtype)?
			.ok_or_else(|| Error::Unsupported(format!("no Media Foundation decoder for {}", catalog.codec)))?;

		let media = input.media_type()?;
		unsafe { transform.SetInputType(0, &media, 0) }.map_err(|err| {
			Error::Unsupported(format!(
				"the Media Foundation {} decoder refused the track: {err}",
				catalog.codec
			))
		})?;

		let output = choose_output(&transform)?;
		unsafe { transform.SetOutputType(0, &output.media, 0) }.map_err(|err| mf("SetOutputType", err))?;

		let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|err| mf("GetOutputStreamInfo", err))?;
		if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
			return Err(Error::Unsupported(format!(
				"the Media Foundation {} decoder allocates its own output",
				catalog.codec
			)));
		}
		let frame_bytes = output.format.bytes() * output.layout.channels();
		let output_size = match info.cbSize {
			0 => MAX_FRAMES * frame_bytes,
			size => size.max(frame_bytes),
		};

		unsafe {
			transform
				.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
				.map_err(|err| mf("begin streaming", err))?;
			// An asynchronous-model message a synchronous MFT may not implement.
			let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}

		Ok(Box::new(Self {
			transform,
			sample_rate: output.sample_rate,
			layout: output.layout,
			format: output.format,
			adts: input.adts,
			output_size,
			submitted: 0,
			discontinuity: false,
			partial: Vec::new(),
			ready: VecDeque::new(),
			_runtime: runtime,
		}))
	}

	fn sample(&self, packet: &[u8]) -> Result<IMFSample, Error> {
		let len = u32::try_from(packet.len()).map_err(|_| {
			Error::Decode(format!(
				"{} byte packet exceeds a Media Foundation buffer",
				packet.len()
			))
		})?;
		let buffer = unsafe { MFCreateMemoryBuffer(len) }.map_err(|err| mf("MFCreateMemoryBuffer", err))?;
		Locked::new(&buffer)?.write(packet)?;
		let sample = unsafe { MFCreateSample() }.map_err(|err| mf("MFCreateSample", err))?;
		unsafe {
			buffer
				.SetCurrentLength(len)
				.map_err(|err| mf("SetCurrentLength", err))?;
			sample.AddBuffer(&buffer).map_err(|err| mf("AddBuffer", err))?;
			sample
				.SetSampleTime(self.submitted)
				.map_err(|err| mf("SetSampleTime", err))?;
			if self.discontinuity {
				sample
					.SetUINT32(&MFSampleExtension_Discontinuity, 1)
					.map_err(|err| mf("mark discontinuity", err))?;
			}
		}
		Ok(sample)
	}

	/// Take every output the MFT has ready. Reports whether it handed back any.
	fn drain(&mut self) -> Result<bool, Error> {
		let mut progressed = false;
		while self.process_output()? {
			progressed = true;
		}
		Ok(progressed)
	}

	/// One `ProcessOutput`: `false` once the MFT wants more input.
	fn process_output(&mut self) -> Result<bool, Error> {
		let buffer = unsafe { MFCreateMemoryBuffer(self.output_size) }.map_err(|err| mf("output buffer", err))?;
		let sample = unsafe { MFCreateSample() }.map_err(|err| mf("output sample", err))?;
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

		// Output failures are fatal: the MFT keeps whatever input it accepted, so no
		// later output could be matched to its packet.
		match result {
			Ok(()) => {}
			Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
			// The rate and layout are fixed at open, and a consumer has already
			// sized its output for them.
			Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
				return Err(Error::Codec("the stream changed its rate or layout mid-track".into()));
			}
			Err(err) => return Err(mf("ProcessOutput", err)),
		}

		if let Some(sample) = sample {
			let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|err| mf("output buffer", err))?;
			let locked = Locked::new(&buffer)?;
			self.format.extend(&mut self.partial, locked.data())?;
		}
		if data[0].dwStatus & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32 == 0 {
			self.ready.push_back(Decoded {
				samples: std::mem::take(&mut self.partial),
				activity: Activity::Active,
			});
		}
		Ok(true)
	}
}

impl Backend for MediaFoundation {
	fn decode(&mut self, packet: &[u8]) -> Result<(), Error> {
		let payload = match &self.adts {
			Some(config) => aac::adts_payload(packet, config)?,
			None => packet,
		};
		if payload.is_empty() {
			return Err(Error::Decode("Media Foundation decodes no empty packet".into()));
		}

		let sample = self.sample(payload)?;
		loop {
			match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
				Ok(()) => break,
				Err(err) if err.code() == MF_E_NOTACCEPTING => {
					// Refusing input with no output to hand back would refuse it forever.
					if !self.drain()? {
						return Err(Error::Codec(
							"the Media Foundation decoder refused input with no output to drain".into(),
						));
					}
				}
				Err(err) => return Err(Error::Decode(format!("Media Foundation ProcessInput: {err}"))),
			}
		}
		self.discontinuity = false;
		self.submitted += 1;
		self.drain()?;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.discontinuity = true;
		let drained = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
			.map_err(|err| mf("drain", err))
			.and_then(|()| self.drain());
		if let Err(err) = drained {
			// A drain cut short leaves the MFT refusing input until it hands back
			// what it holds; discarding that instead readies it for the next packet.
			self.reset()?;
			return Err(err);
		}
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.discontinuity = true;
		self.partial.clear();
		self.ready.clear();
		unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }.map_err(|err| mf("flush", err))?;
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
		}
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

/// The input media type a catalog rendition describes.
struct Input {
	subtype: GUID,
	sample_rate: u32,
	channels: u32,
	/// `MF_MT_USER_DATA`, where the codec takes out-of-band config.
	user_data: Option<Vec<u8>>,
	/// AAC only: the config ADTS headers must agree with.
	adts: Option<moq_mux::codec::aac::Config>,
}

impl Input {
	fn new(catalog: &AudioConfig) -> Result<Self, Error> {
		let shape = |subtype| {
			if catalog.sample_rate == 0 || catalog.channel_count == 0 {
				return Err(Error::Unsupported(format!(
					"{} catalog must declare a sample rate and channel count",
					catalog.codec
				)));
			}
			Ok(Self {
				subtype,
				sample_rate: catalog.sample_rate,
				channels: catalog.channel_count,
				user_data: None,
				adts: None,
			})
		};

		match &catalog.codec {
			AudioCodec::AAC(codec) => {
				let (description, config) = aac::config(catalog, codec.profile)?;
				// The decoder refuses a config that leads with PS, but finds SBR and PS in
				// band from the LC core's, as it does for every ADTS stream. It gets the
				// core alone however the extension is signaled, so its input type always
				// agrees with the config: the rate and layout it decodes to are the
				// output type's.
				let (description, input) = match aac::core(&description) {
					Some(core) => {
						let parsed = moq_mux::codec::aac::Config::parse(&mut core.as_slice())
							.map_err(|err| Error::Unsupported(format!("invalid AAC description: {err}")))?;
						(core.to_vec(), parsed)
					}
					None => (description.to_vec(), config.clone()),
				};
				// HEAACWAVEINFO past its WAVEFORMATEX, then the AudioSpecificConfig:
				// raw payloads (0), and no profile-level indication (0xFE).
				let mut user_data = vec![0, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
				user_data.extend_from_slice(&description);
				Ok(Self {
					subtype: MFAudioFormat_AAC,
					sample_rate: input.sample_rate,
					channels: input.channel_count,
					user_data: Some(user_data),
					adts: aac::adts(catalog).then_some(config),
				})
			}
			AudioCodec::Ac3 => shape(MFAudioFormat_Dolby_AC3),
			AudioCodec::Ec3 => shape(MFAudioFormat_Dolby_DDPlus),
			codec => Err(Error::Unsupported(format!("Media Foundation cannot decode {codec}"))),
		}
	}

	fn media_type(&self) -> Result<IMFMediaType, Error> {
		let media = unsafe { MFCreateMediaType() }.map_err(|err| mf("MFCreateMediaType", err))?;
		unsafe {
			media
				.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
				.map_err(|err| mf("input major type", err))?;
			media
				.SetGUID(&MF_MT_SUBTYPE, &self.subtype)
				.map_err(|err| mf("input subtype", err))?;
			media
				.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, self.sample_rate)
				.map_err(|err| mf("input sample rate", err))?;
			media
				.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, self.channels)
				.map_err(|err| mf("input channels", err))?;
			if self.subtype == MFAudioFormat_AAC {
				media
					.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
					.map_err(|err| mf("input AAC payload type", err))?;
				media
					.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE)
					.map_err(|err| mf("input AAC profile level", err))?;
			}
			if let Some(user_data) = &self.user_data {
				media
					.SetBlob(&MF_MT_USER_DATA, user_data)
					.map_err(|err| mf("input user data", err))?;
			}
		}
		Ok(media)
	}
}

/// The output type picked off the MFT, and what it decodes to.
struct Output {
	media: IMFMediaType,
	sample_rate: u32,
	layout: Layout,
	format: Format,
}

/// The first `f32` output type the MFT offers, else its first integer PCM one.
fn choose_output(transform: &IMFTransform) -> Result<Output, Error> {
	let mut pcm = None;
	for index in 0.. {
		let media = match unsafe { transform.GetOutputAvailableType(0, index) } {
			Ok(media) => media,
			Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
			Err(err) => return Err(mf("GetOutputAvailableType", err)),
		};
		let subtype = unsafe { media.GetGUID(&MF_MT_SUBTYPE) }.map_err(|err| mf("output subtype", err))?;
		let bits = unsafe { media.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) }.unwrap_or(0);
		let format = match (subtype, bits) {
			(subtype, 32) if subtype == MFAudioFormat_Float => Format::F32,
			(subtype, 16) if subtype == MFAudioFormat_PCM => Format::I16,
			(subtype, 24) if subtype == MFAudioFormat_PCM => Format::I24,
			(subtype, 32) if subtype == MFAudioFormat_PCM => Format::I32,
			_ => continue,
		};
		if format == Format::F32 {
			return Output::new(media, format);
		}
		pcm.get_or_insert((media, format));
	}
	let (media, format) =
		pcm.ok_or_else(|| Error::Unsupported("the Media Foundation decoder offers no PCM output".into()))?;
	Output::new(media, format)
}

impl Output {
	fn new(media: IMFMediaType, format: Format) -> Result<Self, Error> {
		let sample_rate =
			unsafe { media.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }.map_err(|err| mf("output sample rate", err))?;
		let channels =
			unsafe { media.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }.map_err(|err| mf("output channels", err))?;
		// An MFT that names no speakers leaves the count's WAVE default.
		let layout = match unsafe { media.GetUINT32(&MF_MT_AUDIO_CHANNEL_MASK) } {
			Ok(mask) if mask != 0 => Layout::from_wave_mask(mask, channels)?,
			_ => Layout::from_channels(channels)?,
		};
		if sample_rate == 0 {
			return Err(Error::Unsupported(
				"the Media Foundation decoder reports no sample rate".into(),
			));
		}
		Ok(Self {
			media,
			sample_rate,
			layout,
			format,
		})
	}
}

/// A PCM sample format an MFT can hand back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
	F32,
	I16,
	I24,
	I32,
}

impl Format {
	fn bytes(self) -> u32 {
		match self {
			Self::I16 => 2,
			Self::I24 => 3,
			Self::F32 | Self::I32 => 4,
		}
	}

	/// Append `data`, whole little-endian samples of this format, as `f32`.
	fn extend(self, samples: &mut Vec<f32>, data: &[u8]) -> Result<(), Error> {
		let width = self.bytes() as usize;
		if !data.len().is_multiple_of(width) {
			return Err(Error::Codec(format!(
				"Media Foundation returned {} bytes of {width}-byte samples",
				data.len()
			)));
		}
		let words = data.chunks_exact(width);
		match self {
			Self::F32 => samples.extend(words.map(|w| f32::from_le_bytes([w[0], w[1], w[2], w[3]]))),
			Self::I16 => samples.extend(words.map(|w| f32::from(i16::from_le_bytes([w[0], w[1]])) / 32_768.0)),
			Self::I24 => {
				samples.extend(words.map(|w| (i32::from_le_bytes([0, w[0], w[1], w[2]]) >> 8) as f32 / 8_388_608.0))
			}
			Self::I32 => {
				samples.extend(words.map(|w| i32::from_le_bytes([w[0], w[1], w[2], w[3]]) as f32 / 2_147_483_648.0))
			}
		}
		Ok(())
	}
}

/// The first synchronous decoder MFT the host registers for `subtype`, or
/// `None` when it registers none.
fn enumerate(subtype: GUID) -> Result<Option<IMFTransform>, Error> {
	let input = MFT_REGISTER_TYPE_INFO {
		guidMajorType: MFMediaType_Audio,
		guidSubtype: subtype,
	};
	let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
	let mut count = 0;
	unsafe {
		MFTEnumEx(
			MFT_CATEGORY_AUDIO_DECODER,
			MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
			Some(&input),
			None,
			&mut activates,
			&mut count,
		)
		.map_err(|err| mf("MFTEnumEx", err))?;
	}
	if count == 0 || activates.is_null() {
		return Ok(None);
	}

	// SAFETY: MFTEnumEx returned `count` activation objects at `activates`, which
	// we take ownership of and release, then free the array with CoTaskMemFree.
	let entries = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
	let mut transform = None;
	let mut failure = None;
	for slot in entries.iter_mut() {
		let Some(activate) = slot.take() else { continue };
		if transform.is_none() {
			match unsafe { activate.ActivateObject::<IMFTransform>() } {
				Ok(mft) => transform = Some(mft),
				Err(err) => failure = Some(err),
			}
		}
	}
	unsafe { CoTaskMemFree(Some(activates as *const c_void)) };

	match (transform, failure) {
		(Some(transform), _) => Ok(Some(transform)),
		(None, Some(err)) => Err(mf("activate decoder MFT", err)),
		(None, None) => Ok(None),
	}
}

/// Media Foundation, and an MTA that outlives whichever thread opened the
/// backend, for as long as a backend holds one.
///
/// `CoIncrementMTAUsage` rather than `CoInitializeEx`: the backend is `Send`,
/// so it may be dropped on a thread other than the one that opened it, and
/// `CoUninitialize` must run on the thread that initialized.
struct Runtime {
	cookie: CO_MTA_USAGE_COOKIE,
}

impl Runtime {
	fn new() -> Result<Self, Error> {
		let cookie = unsafe { CoIncrementMTAUsage() }.map_err(|err| mf("CoIncrementMTAUsage", err))?;
		if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
			let _ = unsafe { CoDecrementMTAUsage(cookie) };
			return Err(mf("MFStartup", err));
		}
		Ok(Self { cookie })
	}
}

impl Drop for Runtime {
	fn drop(&mut self) {
		unsafe {
			let _ = MFShutdown();
			let _ = CoDecrementMTAUsage(self.cookie);
		}
	}
}

/// An `IMFMediaBuffer` locked for access, unlocked on drop.
struct Locked<'a> {
	buffer: &'a IMFMediaBuffer,
	data: *mut u8,
	max: usize,
	current: usize,
}

impl<'a> Locked<'a> {
	fn new(buffer: &'a IMFMediaBuffer) -> Result<Self, Error> {
		let mut data = std::ptr::null_mut();
		let mut max = 0;
		let mut current = 0;
		unsafe { buffer.Lock(&mut data, Some(&mut max), Some(&mut current)) }.map_err(|err| mf("lock buffer", err))?;
		if data.is_null() && max != 0 {
			return Err(Error::Codec(format!(
				"Media Foundation locked a {max} byte buffer at a null address"
			)));
		}
		Ok(Self {
			buffer,
			data,
			max: max as usize,
			current: current as usize,
		})
	}

	fn data(&self) -> &[u8] {
		if self.data.is_null() {
			return &[];
		}
		// SAFETY: the lock maps `max` bytes at `data` until it is released, and the
		// current length is clamped to them.
		unsafe { std::slice::from_raw_parts(self.data, self.current.min(self.max)) }
	}

	/// Copy `bytes` to the start of the mapped buffer, whose spare capacity may be
	/// uninitialized, so it is never viewed as a slice.
	fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
		if bytes.len() > self.max {
			return Err(Error::Codec(format!(
				"Media Foundation buffer holds {} bytes, not {}",
				self.max,
				bytes.len()
			)));
		}
		if bytes.is_empty() {
			return Ok(());
		}
		// SAFETY: the lock maps `max` writable bytes at `data`, `bytes` fits in them,
		// and `&mut self` excludes any other view of them.
		unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data, bytes.len()) };
		Ok(())
	}
}

impl Drop for Locked<'_> {
	fn drop(&mut self) {
		let _ = unsafe { self.buffer.Unlock() };
	}
}

fn mf(context: &str, err: windows::core::Error) -> Error {
	Error::Codec(format!("Media Foundation {context}: {err}"))
}
