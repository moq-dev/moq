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
//! - reopen the session when the system invalidates it (as iOS does to a
//!   backgrounded app's hardware decoder) or the decoder malfunctions, resuming
//!   at the next keyframe.
//!
//! Hand-written on the raw `objc2-video-toolbox` bindings; there's no
//! higher-level crate we trust. Decoding is synchronous, with neither the async
//! nor the temporal-processing flag, so VideoToolbox emits each access unit's
//! picture before `VTDecompressionSessionDecodeFrame` returns, in decode order.
//! [`Reorder`] holds pictures back as deep as the SPS allows so they leave in
//! presentation order, as every other backend's do.

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use bytes::Bytes;
use moq_mux::codec::annexb::NalIterator;
use moq_net::{TimeOverflow, Timestamp};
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
	kVTInvalidSessionErr, kVTVideoDecoderMalfunctionErr, kVTVideoDecoderUnsupportedDataFormatErr,
};

use super::reorder::{self, Reorder};
use super::{Backend, Codec, Config, Stream};
use crate::decode::decoder::owes_picture;
use crate::frame::{Surface, apple::PixelBuffer};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "videotoolbox";

/// A parameter-set NAL we pull out of the stream to (re)build the format
/// description; `Slice` is everything else (the coded picture data we decode).
enum NalKind {
	Vps,
	Sps,
	Pps,
	Slice,
}

/// How a coded picture depends on what precedes the keyframe before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Coded {
	/// An H.265 leading picture that references only its own keyframe on.
	Radl,
	/// Any other. Presented before a keyframe, it may reference the GOP before that.
	Other,
}

/// One access unit taken apart: the parameter sets it carries and its slices
/// in the 4-byte length-prefixed form VideoToolbox decodes.
#[derive(Default)]
struct Split {
	vps: Option<Bytes>,
	sps: Option<Bytes>,
	pps: Option<Bytes>,
	avcc: Vec<u8>,
	/// The picture it codes, or none for only parameter sets, SEI or delimiters.
	picture: Option<Coded>,
}

impl Split {
	/// `NalIterator` yields the parameter-set NALs as zero-copy `Bytes`
	/// (sub-slices of `access_unit`), which [`VideoToolbox::remember`] copies to keep.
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
				split.picture = split.picture.or(coded(&nal, codec));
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

/// Where the C output callback drops the picture of the sample being decoded,
/// drained after each `decode_frame`. Boxed so its address is a stable refcon
/// for the session.
///
/// Written only from inside `decode_frame` or a wait, which return after the
/// callback does, so nothing else touches it meanwhile.
#[derive(Default)]
struct Sink {
	/// Each picture with the presentation time its callback carried.
	frames: Vec<(CMTime, PixelBuffer)>,
	/// The status of a callback that failed.
	failed: Option<i32>,
}

/// What one access unit's submission left behind.
enum Submitted {
	/// The session decoded it, into this picture or into none (a dropped one).
	Decoded(Option<PixelBuffer>),
	/// The system invalidated the session, as iOS does to a hardware decoder
	/// while its app is in the background, or the decoder malfunctioned. Either
	/// way the session decodes nothing more.
	Lost,
}

/// Whether a VideoToolbox status means the session is gone for good.
fn lost(status: i32) -> bool {
	status == kVTInvalidSessionErr || status == kVTVideoDecoderMalfunctionErr
}

/// Which reference pictures the session holds.
#[derive(Clone, Copy)]
enum Recovery {
	/// Every access unit since the last keyframe reached the same session.
	Continuous,
	/// The session is new, or was lost or flushed, so it holds no reference
	/// pictures: delta access units are skipped until a keyframe starts decoding.
	AwaitKeyframe,
	/// Decoding started at the keyframe at this time. Leading pictures before it
	/// reference a GOP the session never held, so they are skipped until the next
	/// keyframe, as the consumer does after a delivery gap. Submitting one instead
	/// fails every picture after it too.
	Leading(Timestamp),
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
	/// The reorder depth the catalog declares, which bounds the SPS's: Apple's
	/// own encoder writes an SPS without one, which infers the whole buffer.
	declared_reorder: Option<u8>,
	sink: NonNull<UnsafeCell<Sink>>,
	/// Decoded pictures that a later access unit may still present ahead of.
	reorder: Reorder<super::Picture>,
	/// Pictures in presentation order, waiting for `receive`.
	ready: VecDeque<super::Picture>,
	recovery: Recovery,
	/// Every picture lost since open, which no recovery or flush resets.
	lost: u64,
}

impl Drop for VideoToolbox {
	/// Tear the session down before the sink it calls back into is freed,
	/// rather than leaning on field order.
	fn drop(&mut self) {
		self.session.take();
		unsafe { drop(Box::from_raw(self.sink.as_ptr())) };
	}
}

impl VideoToolbox {
	/// Open a decoder for `stream` (H.264 or H.265). The session is built from
	/// the description's parameter sets when the track has them, otherwise once
	/// the first keyframe's arrive.
	/// Leave deinterlacing to the decoder front end. VideoToolbox can accept
	/// DeinterlaceFields and still blend both fields on MBAFF input.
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
		let sink = unsafe { NonNull::new_unchecked(Box::into_raw(Box::new(UnsafeCell::new(Sink::default())))) };
		let mut backend = Self {
			codec,
			session: None,
			vps: None,
			sps: None,
			pps: None,
			declared_reorder: stream.reorder,
			sink,
			reorder: Reorder::default(),
			ready: VecDeque::new(),
			recovery: Recovery::AwaitKeyframe,
			lost: 0,
		};
		if let Some(parameter_sets) = &stream.parameter_sets {
			let split = Split::new(codec, parameter_sets.clone())?;
			backend.remember(split.vps, split.sps, split.pps);
			backend.ensure_session()?;
		}
		Ok(backend)
	}

	unsafe fn sink(&self) -> *mut Sink {
		self.sink.as_ptr().cast::<Sink>()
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

	/// Keep the parameter sets an access unit carries, replacing earlier ones. Each is copied, so a
	/// kept set never holds its access unit.
	fn remember(&mut self, vps: Option<Bytes>, sps: Option<Bytes>, pps: Option<Bytes>) {
		for (kept, nal) in [(&mut self.vps, vps), (&mut self.sps, sps), (&mut self.pps, pps)] {
			if let Some(nal) = nal {
				*kept = Some(Bytes::copy_from_slice(&nal));
			}
		}
	}

	/// (Re)build the decompression session when the parameter sets first appear
	/// or change, or after the last one was lost, leaving none while the set is
	/// still incomplete, and take the new sequence's reorder depth from its SPS.
	fn ensure_session(&mut self) -> Result<(), Error> {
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
		// Decoding is synchronous, so the old session holds no picture.
		self.session = None;

		// The SPS is the second-last parameter set for either codec.
		let mut depth = reorder::depth(self.codec, &params[params.len() - 2]);
		if let Some(declared) = self.declared_reorder {
			depth = depth.min(declared.into());
		}
		let format = create_format_description(self.codec, &params)?;
		let attrs = nv12_output_attributes()?;

		let refcon = self.sink.as_ptr().cast::<c_void>();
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
		self.reorder.set_depth(depth);
		Ok(())
	}
}

impl Sink {
	/// Take what the callback left: the status of a failed callback, and the one
	/// picture the last call emitted, if any, failing on a picture of another
	/// access unit than the one submitted at `time`.
	fn take(&mut self, time: CMTime) -> (Option<i32>, Result<Option<PixelBuffer>, Error>) {
		let failed = self.failed.take();
		let count = self.frames.len();
		let picture = self.frames.pop();
		self.frames.clear();
		if count > 1 {
			return (
				failed,
				Err(Error::codec(anyhow::anyhow!(
					"VideoToolbox emitted {count} pictures for one access unit"
				))),
			);
		}
		// CMTime is packed, so its fields are copied out before comparing.
		let want = (time.value, time.timescale);
		let picture = match picture {
			Some((pts, _)) if (pts.value, pts.timescale) != want => {
				let got = (pts.value, pts.timescale);
				Err(Error::codec(anyhow::anyhow!(
					"VideoToolbox emitted the picture at {got:?} while decoding the one at {want:?}"
				)))
			}
			picture => Ok(picture.map(|(_, picture)| picture)),
		};
		(failed, picture)
	}

	/// What the submission at `time`, which returned `status`, left behind.
	fn collect(&mut self, status: i32, time: CMTime) -> Result<Submitted, Error> {
		// Taken before the status check so a failed call leaves nothing behind.
		let (failed, picture) = self.take(time);
		if lost(status) || failed.is_some_and(lost) {
			return Ok(Submitted::Lost);
		}
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"VTDecompressionSessionDecodeFrame failed: {status}"
			)));
		}
		if let Some(status) = failed {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox decode callback failed: decode status {status}"
			)));
		}
		picture.map(Submitted::Decoded)
	}
}

/// Decode one access unit on `live`, returning the call's status. The output
/// callback writes into the sink meanwhile, so no borrow of it may be held
/// across this: collect it with [`Sink::collect`] afterwards.
fn submit(live: &Session, avcc: &[u8], time: CMTime) -> Result<i32, Error> {
	let buffer = make_sample_buffer(avcc, &live.format, time)?;
	// With neither flag set, the callback for this sample runs before this
	// returns, so whatever lands in the sink is this access unit's picture.
	Ok(unsafe {
		live.session
			.decode_frame(&buffer, VTDecodeFrameFlags(0), ptr::null_mut(), ptr::null_mut())
	})
}

impl Backend for VideoToolbox {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// Video is timed: pictures are reordered by time, which an unscaled one lacks.
		let time = presentation_time(timestamp)?;

		// A keyframe owes a picture even when damage left it no slice.
		let owed = keyframe || owes_picture(self.codec, &access_unit);

		// Split the Annex-B access unit, pull out any parameter sets, and gather
		// the slices into length-prefixed (4-byte) form.
		let Split {
			vps,
			sps,
			pps,
			avcc,
			picture: coded,
		} = Split::new(self.codec, access_unit)?;
		self.remember(vps, sps, pps);
		// VideoToolbox fails a sample of metadata alone.
		if !owed {
			return Ok(());
		}

		// Only a keyframe starts decoding, and only pictures from it on belong to
		// its GOP. A leading one is not counted lost: starting here never has it.
		match self.recovery {
			Recovery::AwaitKeyframe if !keyframe => {
				self.lost += 1;
				return Ok(());
			}
			Recovery::Leading(floor) if !keyframe && timestamp < floor && coded != Some(Coded::Radl) => return Ok(()),
			_ => {}
		}

		self.ensure_session()?;
		// No parameter sets yet, so nothing can decode the picture.
		let Some(live) = &self.session else {
			self.lost += 1;
			return Ok(());
		};
		// A keyframe of parameter sets alone has nothing to decode.
		if avcc.is_empty() {
			self.lost += 1;
			return Ok(());
		}

		let status = submit(live, &avcc, time)?;
		let picture = match unsafe { (&mut *self.sink()).collect(status, time)? } {
			Submitted::Decoded(picture) => picture,
			Submitted::Lost => {
				tracing::info!(decoder = NAME, "VideoToolbox session lost; reopening it at a keyframe");
				// The pictures already decoded come out now, ahead of the restart.
				self.session = None;
				self.reorder.drain(&mut self.ready);
				self.recovery = Recovery::AwaitKeyframe;
				if !keyframe {
					self.lost += 1;
					return Ok(());
				}
				self.ensure_session()?;
				let live = self
					.session
					.as_ref()
					.ok_or_else(|| Error::codec(anyhow::anyhow!("VideoToolbox lost a session it cannot rebuild")))?;
				let status = submit(live, &avcc, time)?;
				match unsafe { (&mut *self.sink()).collect(status, time)? } {
					Submitted::Decoded(picture) => picture,
					Submitted::Lost => {
						self.session = None;
						return Err(Error::codec(anyhow::anyhow!(
							"VideoToolbox lost a newly opened decoder session"
						)));
					}
				}
			}
		};
		if keyframe {
			self.recovery = match self.recovery {
				Recovery::AwaitKeyframe => Recovery::Leading(timestamp),
				Recovery::Continuous | Recovery::Leading(_) => Recovery::Continuous,
			};
		}
		match picture {
			Some(picture) => {
				let frame = Frame::new(timestamp, Surface::PixelBuffer(picture));
				self.reorder.push(timestamp, frame.into(), &mut self.ready);
			}
			// VideoToolbox dropped it.
			None => self.lost += 1,
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// The next access unit rebuilds the session from the parameter sets kept,
		// and the stream that follows starts afresh.
		self.session = None;
		self.recovery = Recovery::AwaitKeyframe;
		self.reorder.drain(&mut self.ready);
		Ok(())
	}

	fn lost(&self) -> u64 {
		self.lost
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The access unit's timestamp as a `CMTime`, refused when unscaled: such a
/// timestamp has no time to order its picture by. VideoToolbox orders nothing
/// by it, so microseconds suffice whatever the track's own scale.
fn presentation_time(timestamp: Timestamp) -> Result<CMTime, TimeOverflow> {
	timestamp.scale().ok_or(TimeOverflow)?;
	let micros = i64::try_from(timestamp.as_micros()?).map_err(|_| TimeOverflow)?;
	Ok(unsafe { CMTime::new(micros, 1_000_000) })
}

/// C callback VideoToolbox invokes from decode for each decoded frame.
/// Retains the NV12 pixel buffer so the picture stays on the GPU.
unsafe extern "C-unwind" fn output_callback(
	refcon: *mut c_void,
	_source_frame_refcon: *mut c_void,
	status: i32,
	_flags: VTDecodeInfoFlags,
	image_buffer: *mut CVImageBuffer,
	pts: CMTime,
	_duration: CMTime,
) {
	// SAFETY: the refcon is the raw-owned sink, which outlives the session (`Drop`
	// tears the session down first), and the callback runs inside a
	// `decode_frame` that holds no other borrow of it.
	let sink = unsafe { &mut *(*(refcon as *mut UnsafeCell<Sink>)).get() };
	if status != 0 {
		sink.failed = Some(status);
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

	sink.frames.push((pts, PixelBuffer::new(pixel_buffer, width, height)));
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

/// The picture a slice NAL codes: H.264 types 1 to 5, H.265 types 0 to 31, of which
/// 6 and 7 are RADL. H.264 does not say which leading pictures are decodable.
fn coded(nal: &[u8], codec: Codec) -> Option<Coded> {
	let b = *nal.first()?;
	match codec {
		Codec::H264 => matches!(b & 0x1f, 1..=5).then_some(Coded::Other),
		Codec::H265 => match (b >> 1) & 0x3f {
			6 | 7 => Some(Coded::Radl),
			0..=31 => Some(Coded::Other),
			_ => None,
		},
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => None,
	}
}

#[cfg(test)]
mod test;
