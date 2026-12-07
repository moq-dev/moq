//! Hardware H.264 / H.265 decode backend via Apple VideoToolbox
//! (`VTDecompressionSession`).
//!
//! The inverse of the encode VideoToolbox backend. We receive Annex-B access
//! units (parameter sets inline ahead of each keyframe: SPS/PPS for H.264,
//! VPS/SPS/PPS for H.265), so we:
//! - pull the parameter sets out of the stream and build a
//!   `CMVideoFormatDescription`, (re)creating the decompression session whenever
//!   they change. A track whose description carries them builds the session at
//!   open, so a stream VideoToolbox has no decoder for is refused before
//!   subscribing rather than at its first keyframe;
//! - repackage the slice NALs as AVCC/HVCC (4-byte length-prefixed) in a
//!   `CMSampleBuffer`, the form VideoToolbox decodes;
//! - request NV12 output and hand the `CVPixelBuffer` back as-is, so a decoded
//!   frame stays GPU-resident. It is downloaded to I420 only when a consumer
//!   asks, via the same path the capture surfaces use.
//!
//! Hand-written on the raw `objc2-video-toolbox` bindings; there's no
//! higher-level crate we trust. Decoding is synchronous (no async flag), but
//! temporal processing is on: each sample carries its access unit's
//! presentation time, and VideoToolbox delays pictures so they come out in
//! presentation order, as every other backend's do. A delayed picture comes out
//! during a later decode, or at the flush, which waits for every delayed frame.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use moq_mux::codec::annexb::NalIterator;
use moq_net::Timestamp;
use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained, CFString};
use objc2_core_media::{
	CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
	CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionCreateFromHEVCParameterSets,
	kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid,
};
use objc2_core_video::{
	CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey,
	kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
	VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord, VTDecompressionSession,
	kVTCouldNotFindVideoDecoderErr, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
	kVTVideoDecoderUnsupportedDataFormatErr,
};

use super::{Backend, Codec, Config, Stream};
use crate::frame::{Surface, apple::PixelBuffer};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "videotoolbox";

/// The decode flags every sample goes in with. Temporal processing lets the
/// decoder delay output callbacks so pictures come out in presentation order;
/// with it clear, VideoToolbox emits each picture as soon as it decodes, which
/// is decode order for a stream with B-frames.
const DECODE_FLAGS: VTDecodeFrameFlags = VTDecodeFrameFlags::Frame_EnableTemporalProcessing;

/// Maximum access-unit timestamps retained while the decoder produces no
/// picture. H.264 and H.265 decoded-picture buffers are smaller than this for
/// the supported profiles, so anything older can no longer be a valid reorder.
const MAX_PENDING: usize = 32;

/// A parameter-set NAL we pull out of the stream to (re)build the format
/// description; `Slice` is everything else (the coded picture data we decode).
enum NalKind {
	Vps,
	Sps,
	Pps,
	Slice,
}

/// One access unit taken apart: the parameter sets it carries and its slices
/// in the 4-byte length-prefixed form VideoToolbox decodes.
#[derive(Default)]
struct Split {
	vps: Option<Bytes>,
	sps: Option<Bytes>,
	pps: Option<Bytes>,
	avcc: Vec<u8>,
}

impl Split {
	/// `NalIterator` yields the parameter-set NALs as zero-copy `Bytes`
	/// (sub-slices of `access_unit`), so they need no copy.
	fn new(codec: Codec, access_unit: Bytes) -> Result<Self, Error> {
		let mut split = Self {
			avcc: Vec::with_capacity(access_unit.len()),
			..Self::default()
		};
		let mut handle = |nal: Bytes| match nal_kind(&nal, codec) {
			NalKind::Vps => split.vps = Some(nal),
			NalKind::Sps => split.sps = Some(nal),
			NalKind::Pps => split.pps = Some(nal),
			NalKind::Slice => {
				split.avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
				split.avcc.extend_from_slice(&nal);
			}
		};

		// `NalIterator` yields every NAL except the last (it has no trailing start
		// code); `flush` returns that final one.
		let mut buf = access_unit;
		let mut nals = NalIterator::new(&mut buf);
		for nal in nals.by_ref() {
			handle(nal.map_err(moq_mux::Error::from)?);
		}
		if let Some(nal) = nals.flush().map_err(moq_mux::Error::from)? {
			handle(nal);
		}
		Ok(split)
	}
}

/// Where the C output callback drops decoded frames, each with the id of the
/// sample it came from, drained after each `decode_frame`. Boxed so its address
/// is a stable refcon for the session.
///
/// Behind a mutex because Apple documents only that a delayed frame's callback
/// comes after `VTDecompressionSessionDecodeFrame` returns, not on which thread.
#[derive(Default)]
struct Sink {
	frames: Vec<(PixelBuffer, u64)>,
	/// The ids of samples whose callback failed, each with its status.
	failed: Vec<(u64, i32)>,
}

/// Locks the sink, ignoring poison: the callback never panics while holding it,
/// and must not panic into VideoToolbox.
fn lock(sink: &Mutex<Sink>) -> MutexGuard<'_, Sink> {
	sink.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A live decompression session and what it was built from.
struct Session {
	session: CFRetained<VTDecompressionSession>,
	/// The format description the session and its samples use.
	format: CFRetained<CMFormatDescription>,
	/// The exact ordered parameter sets it was built from, so a mid-stream
	/// change triggers a rebuild.
	built_from: Vec<Bytes>,
}

impl Session {
	/// Finish the pictures the session delayed into the sink, then invalidate
	/// it, returning the status of the wait.
	///
	/// `VTDecompressionSessionWaitForAsynchronousFrames` calls
	/// `VTDecompressionSessionFinishDelayedFrames` itself, so this also emits
	/// the frames temporal processing delayed.
	fn finish(self) -> i32 {
		unsafe { self.session.wait_for_asynchronous_frames() }
	}
}

impl Drop for Session {
	/// Wait out every callback, then invalidate, so none can outlive the sink
	/// its refcon points at: a release alone leaves VideoToolbox free to call
	/// back later.
	fn drop(&mut self) {
		unsafe {
			self.session.wait_for_asynchronous_frames();
			self.session.invalidate();
		}
	}
}

pub(crate) struct VideoToolbox {
	/// Which codec's parameter sets and format description to build (H.264 needs
	/// SPS+PPS; H.265 also needs VPS).
	codec: Codec,
	/// Built lazily once the parameter sets first arrive, rebuilt if they change.
	session: Option<Session>,
	/// Latest parameter sets seen, persisted across access units (a delta frame
	/// carries none).
	vps: Option<Bytes>,
	sps: Option<Bytes>,
	pps: Option<Bytes>,
	/// The id of the next input sample, passed as its source frame refcon.
	sample_index: u64,
	/// Container timestamps keyed by the sample ids VideoToolbox returns through
	/// the callback.
	pending: VecDeque<(u64, Timestamp)>,
	sink: Box<Mutex<Sink>>,
	/// Pictures paired with their timestamps, waiting for `receive`.
	ready: VecDeque<Frame>,
}

impl Drop for VideoToolbox {
	/// Tear the session down before the sink it calls back into is freed,
	/// rather than leaning on field order.
	fn drop(&mut self) {
		self.session.take();
	}
}

impl VideoToolbox {
	/// Open a decoder for `stream` (H.264 or H.265). The session is built from
	/// the description's parameter sets when the track has them, otherwise once
	/// the first keyframe's arrive.
	/// `config` is accepted for signature parity; VideoToolbox decodes at the
	/// stream's native size (callers scale the frames themselves).
	pub(crate) fn open(stream: &Stream, _config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(stream)?))
	}

	fn new(stream: &Stream) -> Result<Self, Error> {
		let codec = stream.codec;
		if !matches!(codec, Codec::H264 | Codec::H265) {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox {} decode is not wired",
				codec.label()
			)));
		}
		let mut backend = Self {
			codec,
			session: None,
			vps: None,
			sps: None,
			pps: None,
			sample_index: 0,
			pending: VecDeque::new(),
			sink: Box::default(),
			ready: VecDeque::new(),
		};
		if let Some(parameter_sets) = &stream.parameter_sets {
			let split = Split::new(codec, parameter_sets.clone())?;
			backend.ensure_session(split.vps, split.sps, split.pps)?;
		}
		Ok(backend)
	}

	/// The ordered parameter sets the format description needs, or `None` if any
	/// required one hasn't been seen yet. H.264: `[SPS, PPS]`; H.265: `[VPS, SPS,
	/// PPS]`.
	fn param_sets(&self) -> Option<Vec<Bytes>> {
		let sps = self.sps.clone()?;
		let pps = self.pps.clone()?;
		match self.codec {
			Codec::H264 => Some(vec![sps, pps]),
			Codec::H265 => Some(vec![self.vps.clone()?, sps, pps]),
			Codec::Av1 | Codec::Vp8 | Codec::Vp9 => None,
		}
	}

	/// (Re)build the decompression session when the parameter sets first appear
	/// or change, leaving none while the set is still incomplete.
	///
	/// A session being replaced is finished first, so the pictures it delayed
	/// land in the sink ahead of the new session's rather than being lost with it.
	fn ensure_session(&mut self, vps: Option<Bytes>, sps: Option<Bytes>, pps: Option<Bytes>) -> Result<(), Error> {
		if let Some(vps) = vps {
			self.vps = Some(vps);
		}
		if let Some(sps) = sps {
			self.sps = Some(sps);
		}
		if let Some(pps) = pps {
			self.pps = Some(pps);
		}
		let Some(params) = self.param_sets() else {
			return Ok(());
		};

		// Reuse the existing session if it was built from these exact sets.
		if self
			.session
			.as_ref()
			.is_some_and(|session| session.built_from == params)
		{
			return Ok(());
		}
		if let Some(old) = self.session.take() {
			let status = old.finish();
			if status != 0 {
				return Err(Error::codec(anyhow::anyhow!(
					"VTDecompressionSessionWaitForAsynchronousFrames failed: {status}"
				)));
			}
		}

		let format = create_format_description(self.codec, &params)?;
		let attrs = nv12_output_attributes()?;

		let refcon = (&*self.sink as *const Mutex<Sink>).cast_mut().cast::<c_void>();
		let record = VTDecompressionOutputCallbackRecord {
			decompressionOutputCallback: Some(output_callback),
			decompressionOutputRefCon: refcon,
		};

		let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
		let status = unsafe {
			VTDecompressionSession::create(
				None,
				&format,
				None,
				Some(&attrs),
				&record,
				NonNull::new(&mut session_ptr).unwrap(),
			)
		};
		let session = NonNull::new(session_ptr)
			.filter(|_| status == 0)
			.map(|p| unsafe { CFRetained::from_raw(p) })
			.ok_or_else(|| {
				// VideoToolbox has no decoder, hardware or software, for this format.
				if status == kVTCouldNotFindVideoDecoderErr || status == kVTVideoDecoderUnsupportedDataFormatErr {
					Error::UnsupportedCodec(format!(
						"VideoToolbox has no decoder for this {} stream ({status})",
						self.codec.label()
					))
				} else {
					Error::codec(anyhow::anyhow!("VTDecompressionSessionCreate failed: {status}"))
				}
			})?;

		// Logged per session, not per backend: the session is what VideoToolbox picks a
		// hardware or software decoder for, and it is built at the first access unit
		// when the stream carried no parameter sets up front.
		tracing::info!(
			decoder = NAME,
			codec = ?self.codec,
			hardware = ?crate::vt::using_hardware(&session, unsafe {
				kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder
			}),
			"opened video decoder"
		);
		self.session = Some(Session {
			session,
			format,
			built_from: params,
		});
		Ok(())
	}

	/// Queue every callback result collected by the last decode or drain.
	fn take_frames(&mut self) -> Result<(), Error> {
		let mut sink = lock(&self.sink);
		let queued = sink.frames.drain(..).try_for_each(|(surface, sample)| {
			let timestamp = take_timestamp(&mut self.pending, sample)?;
			self.ready
				.push_back(Frame::new(timestamp, Surface::PixelBuffer(surface)));
			Ok(())
		});
		sink.frames.clear();
		queued
	}
}

/// Pair one callback's sample id back to the timestamp of its submitted access
/// unit.
fn take_timestamp(pending: &mut VecDeque<(u64, Timestamp)>, sample: u64) -> Result<Timestamp, Error> {
	let Some(index) = pending.iter().position(|(fed, _)| *fed == sample) else {
		return Err(Error::codec(anyhow::anyhow!(
			"decoder output did not match fed sample {sample}"
		)));
	};
	Ok(pending.remove(index).expect("index found above").1)
}

impl Backend for VideoToolbox {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
		// Split the Annex-B access unit, pull out any parameter sets, and gather
		// the slices into length-prefixed (4-byte) form.
		let Split { vps, sps, pps, avcc } = Split::new(self.codec, access_unit)?;

		// A rebuild finishes the old session's delayed pictures into the sink,
		// where they wait with the rest for `take_frames`.
		self.ensure_session(vps, sps, pps)?;
		// No parameter sets yet (e.g. a delta frame before the first keyframe).
		let Some(live) = &self.session else {
			return Ok(());
		};

		// A parameter-set-only access unit has nothing to decode.
		let mut current = None;
		if !avcc.is_empty() {
			let sample = self.sample_index;
			let buffer = make_sample_buffer(&avcc, &live.format, presentation_time(timestamp))?;
			// The sample's id rides through as its source frame refcon, which the
			// callback gets back with the picture whenever VideoToolbox emits it.
			let refcon = ptr::without_provenance_mut::<c_void>(sample as usize);
			let status = unsafe {
				live.session
					.decode_frame(&buffer, DECODE_FLAGS, refcon, ptr::null_mut())
			};
			if status != 0 {
				return Err(Error::codec(anyhow::anyhow!(
					"VTDecompressionSessionDecodeFrame failed: {status}"
				)));
			}
			// Remembered even if a callback failed below: the pictures it delayed
			// for earlier samples stay in the sink for the next call.
			remember_timestamp(&mut self.pending, sample, timestamp);
			self.sample_index += 1;
			current = Some(sample);
		}

		// Only this sample's own failure fails the call: a delayed callback may
		// fail an earlier one, which must not read as this access unit's.
		let failure = take_failure(&mut lock(&self.sink).failed, &mut self.pending, current);
		if let Some(status) = failure {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox decode callback failed: decode status {status}"
			)));
		}
		self.take_frames()
	}

	fn receive(&mut self) -> Result<Option<Frame>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// Waiting also finishes the frames temporal processing delayed.
		let status = self.session.take().map_or(0, Session::finish);

		let failed = std::mem::take(&mut lock(&self.sink).failed);
		let result = if status != 0 {
			Err(Error::codec(anyhow::anyhow!(
				"VTDecompressionSessionWaitForAsynchronousFrames failed: {status}"
			)))
		} else if let Some((_, failure)) = failed.first() {
			Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox drain callback failed: decode status {failure}"
			)))
		} else {
			self.take_frames()
		};

		lock(&self.sink).frames.clear();
		self.pending.clear();
		result
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// Retire every sample whose callback failed, returning the status of
/// `current`'s own failure if it is among them.
///
/// With temporal processing a delayed callback can fail an earlier sample while
/// a later one is being decoded. That failure is logged rather than reported,
/// so a keyframe that decoded fine is not taken for a refused one.
fn take_failure(
	failed: &mut Vec<(u64, i32)>,
	pending: &mut VecDeque<(u64, Timestamp)>,
	current: Option<u64>,
) -> Option<i32> {
	let mut own = None;
	for (sample, status) in failed.drain(..) {
		// A failed sample emits no picture, so its timestamp is never claimed.
		pending.retain(|(fed, _)| *fed != sample);
		if Some(sample) == current {
			own = Some(status);
		} else {
			tracing::warn!(decoder = NAME, sample, status, "earlier sample failed to decode");
		}
	}
	own
}

/// Remember which container timestamp belongs to a submitted sample while
/// bounding streams whose pictures are repeatedly dropped.
fn remember_timestamp(pending: &mut VecDeque<(u64, Timestamp)>, sample: u64, timestamp: Timestamp) {
	pending.push_back((sample, timestamp));
	while pending.len() > MAX_PENDING {
		pending.pop_front();
	}
}

/// The presentation time VideoToolbox orders delayed pictures by: the access
/// unit's timestamp at its own scale. An unscaled timestamp has no time, and a
/// scale past `i32` does not fit a `CMTime`, so either goes in invalid.
fn presentation_time(timestamp: Timestamp) -> CMTime {
	let time = timestamp.scale().and_then(|scale| {
		let value = i64::try_from(timestamp.value()).ok()?;
		let scale = i32::try_from(scale.as_u64()).ok()?;
		Some(unsafe { CMTime::new(value, scale) })
	});
	time.unwrap_or(unsafe { kCMTimeInvalid })
}

/// C callback VideoToolbox invokes from decode or drain for each decoded frame.
/// Retains the NV12 pixel buffer so the picture stays on the GPU.
unsafe extern "C-unwind" fn output_callback(
	refcon: *mut c_void,
	source_frame_refcon: *mut c_void,
	status: i32,
	_flags: VTDecodeInfoFlags,
	image_buffer: *mut CVImageBuffer,
	_pts: CMTime,
	_duration: CMTime,
) {
	let mut sink = lock(unsafe { &*(refcon as *const Mutex<Sink>) });
	// The sample id `decode` passed in as this frame's refcon.
	let sample = source_frame_refcon.addr() as u64;
	if status != 0 {
		sink.failed.push((sample, status));
		return;
	}
	let Some(image) = NonNull::new(image_buffer) else {
		return; // dropped frame
	};

	// The decoded image buffer is a CVPixelBuffer; retain it (the callback only
	// borrows) and keep it as-is rather than downloading here. The retain is also
	// what stops VideoToolbox handing this buffer back out of its pool while a
	// consumer still holds the frame. The flip side: a consumer that hoards frames
	// holds pool buffers, so the pool (not CPU memory) is the pressure point now.
	let pixel_buffer = unsafe { CFRetained::retain(image.cast::<CVPixelBuffer>()) };
	let width = CVPixelBufferGetWidth(&pixel_buffer) as u32;
	let height = CVPixelBufferGetHeight(&pixel_buffer) as u32;

	sink.frames
		.push((PixelBuffer::new(pixel_buffer, width, height), sample));
}

/// Build a `CMVideoFormatDescription` from the ordered parameter-set NAL units
/// (`[SPS, PPS]` for H.264; `[VPS, SPS, PPS]` for H.265).
fn create_format_description(codec: Codec, params: &[Bytes]) -> Result<CFRetained<CMFormatDescription>, Error> {
	let pointers: Vec<NonNull<u8>> = params
		.iter()
		.map(|p| {
			NonNull::new(p.as_ptr() as *mut u8).ok_or_else(|| Error::codec(anyhow::anyhow!("empty parameter set")))
		})
		.collect::<Result<_, _>>()?;
	let sizes: Vec<usize> = params.iter().map(|p| p.len()).collect();
	let count = params.len();
	// `pointers` / `sizes` must outlive the call below; keep them named so they're
	// not dropped while the C function reads through these raw pointers.
	let pointers_ptr = NonNull::new(pointers.as_ptr() as *mut NonNull<u8>).unwrap();
	let sizes_ptr = NonNull::new(sizes.as_ptr() as *mut usize).unwrap();

	let mut format_ptr: *const CMFormatDescription = ptr::null();
	// 4-byte NAL length prefixes (AVCC/HVCC), matching make_sample_buffer.
	let status = match codec {
		Codec::H264 => unsafe {
			CMVideoFormatDescriptionCreateFromH264ParameterSets(
				None,
				count,
				pointers_ptr,
				sizes_ptr,
				4,
				NonNull::new(&mut format_ptr).unwrap(),
			)
		},
		Codec::H265 => unsafe {
			CMVideoFormatDescriptionCreateFromHEVCParameterSets(
				None,
				count,
				pointers_ptr,
				sizes_ptr,
				4,
				None, // no extensions
				NonNull::new(&mut format_ptr).unwrap(),
			)
		},
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox {} decode is not wired",
				codec.label()
			)));
		}
	};
	NonNull::new(format_ptr as *mut CMFormatDescription)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"CMVideoFormatDescriptionCreateFrom*ParameterSets failed: {status}"
			))
		})
}

/// Wrap an AVCC (length-prefixed) access unit in a `CMSampleBuffer` for decode.
/// The block buffer owns a fresh copy of the bytes, so the sample outlives `avcc`.
fn make_sample_buffer(
	avcc: &[u8],
	format: &CMFormatDescription,
	presentation_time: CMTime,
) -> Result<CFRetained<CMSampleBuffer>, Error> {
	let mut block_ptr: *mut CMBlockBuffer = ptr::null_mut();
	let status = unsafe {
		CMBlockBuffer::create_with_memory_block(
			None,
			ptr::null_mut(),
			avcc.len(),
			None,
			ptr::null(),
			0,
			avcc.len(),
			kCMBlockBufferAssureMemoryNowFlag,
			NonNull::new(&mut block_ptr).unwrap(),
		)
	};
	let block = NonNull::new(block_ptr)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| Error::codec(anyhow::anyhow!("CMBlockBufferCreateWithMemoryBlock failed: {status}")))?;

	let status = unsafe {
		CMBlockBuffer::replace_data_bytes(
			NonNull::new(avcc.as_ptr() as *mut c_void).unwrap(),
			&block,
			0,
			avcc.len(),
		)
	};
	if status != 0 {
		return Err(Error::codec(anyhow::anyhow!(
			"CMBlockBufferReplaceDataBytes failed: {status}"
		)));
	}

	let sizes: [usize; 1] = [avcc.len()];
	let timing = CMSampleTimingInfo {
		duration: unsafe { kCMTimeInvalid },
		presentationTimeStamp: presentation_time,
		decodeTimeStamp: unsafe { kCMTimeInvalid },
	};
	let mut sample_ptr: *mut CMSampleBuffer = ptr::null_mut();
	let status = unsafe {
		CMSampleBuffer::create_ready(
			None,
			Some(&block),
			Some(format),
			1,
			1,
			&timing,
			1,
			sizes.as_ptr(),
			NonNull::new(&mut sample_ptr).unwrap(),
		)
	};
	NonNull::new(sample_ptr)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| Error::codec(anyhow::anyhow!("CMSampleBufferCreateReady failed: {status}")))
}

/// Build the destination attributes requesting NV12 output, so the download path
/// (which expects NV12) always gets it regardless of the decoder's native format.
fn nv12_output_attributes() -> Result<CFRetained<CFDictionary>, Error> {
	let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32;
	let number = unsafe { CFNumber::new(None, CFNumberType::SInt32Type, &format as *const i32 as *const c_void) }
		.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build CFNumber")))?;

	let key = (unsafe { kCVPixelBufferPixelFormatTypeKey } as *const CFString).cast::<c_void>();
	let value = (number.as_ref() as *const CFNumber).cast::<c_void>();
	let mut keys: [*const c_void; 1] = [key];
	let mut values: [*const c_void; 1] = [value];
	unsafe {
		CFDictionary::new(
			None,
			keys.as_mut_ptr(),
			values.as_mut_ptr(),
			1,
			&objc2_core_foundation::kCFTypeDictionaryKeyCallBacks,
			&objc2_core_foundation::kCFTypeDictionaryValueCallBacks,
		)
	}
	.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build NV12 attributes dictionary")))
}

/// Classify a NAL by its header so the parameter sets can be split out. H.264
/// carries the type in the low 5 bits of one header byte (SPS 7, PPS 8); H.265
/// uses bits 1..=6 of a two-byte header (VPS 32, SPS 33, PPS 34).
fn nal_kind(nal: &[u8], codec: Codec) -> NalKind {
	let Some(&b) = nal.first() else {
		return NalKind::Slice;
	};
	match codec {
		Codec::H264 => match b & 0x1f {
			7 => NalKind::Sps,
			8 => NalKind::Pps,
			_ => NalKind::Slice,
		},
		Codec::H265 => match (b >> 1) & 0x3f {
			32 => NalKind::Vps,
			33 => NalKind::Sps,
			34 => NalKind::Pps,
			_ => NalKind::Slice,
		},
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => NalKind::Slice,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A track whose description carries its parameter sets gets its session at
	/// open, which is where VideoToolbox answers whether it has a decoder for the
	/// stream, and its first keyframe reuses that session.
	#[test]
	fn a_description_builds_the_session_at_open() {
		// x264's High profile SPS and PPS for a 64x64 picture.
		const SPS: &[u8] = &[
			0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
			0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
		];
		const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
		let parameter_sets = moq_mux::codec::annexb::build_prefix(&[Bytes::from_static(SPS), Bytes::from_static(PPS)]);
		let stream = Stream {
			parameter_sets: Some(parameter_sets.clone()),
			..Codec::H264.into()
		};

		let mut backend = VideoToolbox::new(&stream).unwrap();
		let opened: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session at open").session;

		let split = Split::new(Codec::H264, parameter_sets).unwrap();
		backend.ensure_session(split.vps, split.sps, split.pps).unwrap();
		let session: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session").session;
		assert!(
			ptr::eq(opened, session),
			"the keyframe's parameter sets rebuilt the session"
		);
	}

	/// Pictures of a stream with B-frames come out in presentation order, each
	/// with its own access unit's timestamp, including those VideoToolbox still
	/// delays when the stream ends.
	#[test]
	fn b_frames_come_out_in_presentation_order() {
		let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
		crate::decode::conformance::check_presentation_order(NAME, &mut backend);
	}

	/// Opening says whether VideoToolbox chose hardware, so a software fallback shows in logs.
	#[test]
	#[tracing_test::traced_test]
	fn open_logs_whether_hardware_was_chosen() {
		const SPS: &[u8] = &[
			0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
			0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
		];
		const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
		let stream = Stream {
			parameter_sets: Some(moq_mux::codec::annexb::build_prefix(&[
				Bytes::from_static(SPS),
				Bytes::from_static(PPS),
			])),
			..Codec::H264.into()
		};
		VideoToolbox::new(&stream).unwrap();
		assert!(logs_contain("opened video decoder"));
		assert!(
			logs_contain("hardware=Some("),
			"the session did not report hardware use"
		);
	}

	#[test]
	fn pending_timestamps_are_bounded() {
		let mut pending = VecDeque::new();
		for index in 0..MAX_PENDING + 5 {
			remember_timestamp(
				&mut pending,
				index as u64,
				Timestamp::from_micros(index as u64).unwrap(),
			);
		}

		assert_eq!(pending.len(), MAX_PENDING);
		assert_eq!(pending.front().map(|(sample, _)| *sample), Some(5));
	}

	/// A delayed failure of an earlier sample does not fail the current one,
	/// while the current sample's own failure still does.
	#[test]
	fn only_the_current_sample_fails_its_decode() {
		let mut pending: VecDeque<_> = (0..3)
			.map(|sample| (sample, Timestamp::from_micros(sample).unwrap()))
			.collect();

		let mut failed = vec![(0, -12909)];
		assert_eq!(take_failure(&mut failed, &mut pending, Some(2)), None);
		assert!(failed.is_empty());
		assert_eq!(pending.iter().map(|(sample, _)| *sample).collect::<Vec<_>>(), [1, 2]);

		let mut failed = vec![(1, -12909), (2, -12911)];
		assert_eq!(take_failure(&mut failed, &mut pending, Some(2)), Some(-12911));
		assert!(pending.is_empty());
	}
}
