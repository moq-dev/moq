//! Hardware H.264 / H.265 / AV1 decode via NVIDIA NVDEC (`kodecs-nvenc`'s cuvid table).
//!
//! Linux only, behind the default-on `nvidia` feature. Everything is dlopen'd at
//! runtime (cudarc loads libcuda, the cuvid table loads libnvcuvid), so the
//! binary links on a GPU-less builder and a driverless host falls back to the
//! next decoder (see [`backend::open`](super::open)).
//!
//! Decoded 8-bit 4:2:0 frames come back as NV12 in CUDA device memory
//! ([`Surface::Cuda`]).
//! Each mapped cuvid surface is copied device-to-device into an owned buffer
//! (surfaces come from a small fixed pool, so holding them across calls would
//! stall the decoder), which the NVENC encode backend then reads on the GPU:
//! the decode -> scale -> encode transcode path never touches the CPU. Scaling
//! rides the decoder itself: [`Config::scale_hint`] maps to cuvid's target size, so
//! the hardware emits frames already at the output resolution.
//!
//! The cuvid parser is driven synchronously: callbacks (sequence / decode /
//! display) fire inside `cuvidParseVideoData` on the calling thread. Each access
//! unit uses `CUVID_PKT_ENDOFPICTURE`, and an explicit end-of-stream packet drains
//! any pictures the display queue still holds. A parser decodes nothing after
//! end-of-stream, so each drain replaces it. Timestamps are threaded through
//! the parser (`ulClockRate` is set to microseconds), so output frames keep
//! correct presentation times even across reordering, and are mapped back to the
//! exact [`Timestamp`] each access unit went in with.

use core::ffi::{c_int, c_uint, c_ulong, c_ulonglong, c_void};
use std::collections::VecDeque;
use std::ptr;
use std::sync::Arc;

use bytes::Bytes;
use cudarc::driver::sys::CUresult;
use cudarc::driver::{CudaContext, CudaStream};
use kodecs_nvenc::cuvid;
use kodecs_nvenc::sys::cuviddec::{
	CUVIDDECODECAPS, CUVIDDECODECREATEINFO, CUVIDPICPARAMS, CUVIDPROCPARAMS, CUvideodecoder, cudaVideoChromaFormat,
	cudaVideoCodec, cudaVideoCreateFlags, cudaVideoDeinterlaceMode, cudaVideoSurfaceFormat,
};
use kodecs_nvenc::sys::nvcuvid::{
	CUVIDEOFORMAT, CUVIDPARSERDISPINFO, CUVIDPARSERPARAMS, CUVIDSOURCEDATAPACKET, CUvideopacketflags, CUvideoparser,
};
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Stream};
use crate::frame::{Surface, cuda};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "nvdec";

fn codec_err(msg: String) -> Error {
	Error::codec(anyhow::anyhow!(msg))
}

/// Succeed on `CUDA_SUCCESS`, else name the failed NVDEC `call` and its status.
fn check(call: &str, status: cuvid::Status) -> Result<(), Error> {
	match CUresult::try_from(status) {
		Ok(CUresult::CUDA_SUCCESS) => Ok(()),
		Ok(result) => Err(codec_err(format!("{call}: {result:?}"))),
		Err(unknown) => Err(codec_err(format!("{call}: {unknown}"))),
	}
}

pub(crate) struct Nvdec {
	/// `None` once a drain could not replace it: the decoder has failed for good.
	parser: Option<CUvideoparser>,
	codec: cudaVideoCodec,
	/// Boxed so its address is stable: the parser holds a raw pointer to it for
	/// the lifetime of the parser (callbacks dereference it during parse).
	state: Box<State>,
	/// Access units the parser has taken, for the timestamp to give their
	/// pictures: cuvid carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures mapped and copied out, waiting for `receive`.
	ready: VecDeque<super::Picture>,
}

/// State shared with the parser's C callbacks via the user-data pointer.
struct State {
	api: &'static cuvid::Api,
	ctx: Arc<CudaContext>,
	/// Where each picture is post-processed and copied out: never the legacy
	/// default stream, which would wait for every other thread's work.
	stream: Arc<CudaStream>,
	/// Requested output size; `None` decodes at the stream's display size.
	resize: Option<crate::Size>,
	deinterlace: crate::Deinterlace,
	decoder: Option<Decoder>,
	/// Pictures the display callback queued, in presentation order. Drained
	/// (mapped and copied out) after each parse call.
	ready: Vec<CUVIDPARSERDISPINFO>,
	/// First error hit inside a callback; callbacks can only return an int, so
	/// the error is surfaced by `decode` after the parse call.
	error: Option<Error>,
}

/// An open cuvid decoder plus the output geometry it was created for.
struct Decoder {
	api: &'static cuvid::Api,
	/// Held so the context outlives the decoder and can be bound in `Drop`:
	/// destroying the decoder after the last context ref is released segfaults.
	ctx: Arc<CudaContext>,
	handle: CUvideodecoder,
	/// The coded size it was created for, to detect reconfigures.
	coded: (u32, u32),
	/// The display crop (left, top, right, bottom) it was created for; a crop
	/// change alone also requires a new decoder.
	display_area: (i32, i32, i32, i32),
	deinterlace_mode: cudaVideoDeinterlaceMode,
	/// Output size: cuvid scales to this while writing the output surface.
	width: u32,
	height: u32,
	/// Decode surfaces it was created with; the parser may index any of the
	/// count it reports, so a larger requirement needs a new decoder.
	surfaces: c_int,
	/// The buffers pictures are copied out into, recycled as their frames drop.
	frames: cuda::Frames,
}

impl Drop for Decoder {
	fn drop(&mut self) {
		// Drop may run on any thread; destroying needs the context current.
		if self.ctx.bind_to_thread().is_ok() {
			// SAFETY: the handle is valid, its context is alive and current, and
			// no frame is mapped (every map is paired with an unmap before decode
			// returns).
			unsafe { (self.api.destroy_decoder)(self.handle) };
		}
	}
}

impl Nvdec {
	pub(crate) fn open(stream: &Stream, config: &super::Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(stream, config)?))
	}

	fn new(stream: &Stream, config: &super::Config) -> Result<Self, Error> {
		let codec = stream.codec;
		let deinterlace = config.deinterlace.for_stream(stream.interlaced);
		// cudarc panics when libcuda is missing, so probe it and turn a missing
		// driver into a recoverable error; the cuvid table already loads fallibly.
		if !driver_libs_present() {
			return Err(codec_err(
				"NVIDIA driver libraries not found (libcuda); NVDEC unavailable".into(),
			));
		}
		let api = cuvid::Api::get().map_err(|e| codec_err(format!("NVDEC unavailable: {e}")))?;

		let cuda_codec = match codec {
			Codec::H264 => cudaVideoCodec::cudaVideoCodec_H264,
			Codec::H265 => cudaVideoCodec::cudaVideoCodec_HEVC,
			Codec::Av1 => cudaVideoCodec::cudaVideoCodec_AV1,
			other => return Err(codec_err(format!("NVDEC {} decode is not wired", other.label()))),
		};

		// `CudaContext::new` retains the device's primary context, the same one
		// the NVENC backend uses, so frames pass between them without a copy.
		let ordinal = cuda::ordinal(&config.device)?.unwrap_or(0);
		let ctx = CudaContext::new(ordinal).map_err(|e| codec_err(format!("CUDA init: {e:?}")))?;
		ctx.bind_to_thread()
			.map_err(|e| codec_err(format!("CUDA bind: {e:?}")))?;
		// The decoder itself waits for the first sequence header, so ask now
		// whether the GPU decodes the codec at all, at the one format this backend
		// outputs and the size the description's SPS pins.
		let coded = match stream.size {
			Some(size) => Coded::AtLeast(size.width, size.height),
			None => Coded::Unknown,
		};
		check_caps(api, cuda_codec, coded)?;

		let stream = ctx.new_stream().map_err(|e| codec_err(format!("CUDA stream: {e:?}")))?;
		let mut state = Box::new(State {
			api,
			stream,
			ctx,
			resize: config.scale_hint,
			deinterlace,
			decoder: None,
			ready: Vec::new(),
			error: None,
		});

		let parser = create_parser(cuda_codec, &mut state)?;
		tracing::info!(decoder = NAME, codec = ?codec, resize = ?config.scale_hint, "opened video decoder");
		Ok(Self {
			parser: Some(parser),
			codec: cuda_codec,
			state,
			submitted: Submitted::new(codec),
			ready: VecDeque::new(),
		})
	}

	/// Submit one parser packet and queue a copy of every picture its display
	/// callback made ready before returning.
	fn parse(&mut self, packet: &mut CUVIDSOURCEDATAPACKET) -> Result<(), Error> {
		// Parser callbacks and the map/copy below all need the CUDA context current
		// on this thread.
		self.state
			.ctx
			.bind_to_thread()
			.map_err(|e| codec_err(format!("CUDA bind: {e:?}")))?;

		let parser = self
			.parser
			.ok_or_else(|| Error::CodecGone("NVDEC parser replacement failed after a drain".into()))?;
		// SAFETY: parser and packet are valid. A non-null payload is owned by the
		// caller for the duration of this synchronous call.
		let result = unsafe { (self.state.api.parse_video_data)(parser, packet) };
		if let Some(error) = self.state.error.take() {
			self.state.ready.clear();
			return Err(error);
		}
		if let Err(error) = check("cuvidParseVideoData", result) {
			self.state.ready.clear();
			return Err(error);
		}

		// Taken out and put back so the callback's buffer keeps its capacity.
		let mut displayed = std::mem::take(&mut self.state.ready);
		// A failed map discards this parse's pictures so an error never precedes them.
		let queued = self.ready.len();
		let mapped = displayed.iter().try_for_each(|disp| {
			// Timestamps rode the parser from `decode` (microseconds, unsigned). Taken before
			// anything can fail, so the error alone reports the picture.
			let timestamp = self.submitted.restore(disp.timestamp.max(0) as u64)?;
			let surface = self.state.map_frame(disp)?;
			self.ready.push_back(super::Picture {
				frame: Frame::new(timestamp, surface),
				scan: super::Scan::Handled,
			});
			Ok(())
		});
		displayed.clear();
		self.state.ready = displayed;
		if mapped.is_err() {
			self.ready.truncate(queued);
		}
		mapped
	}
}

impl Backend for Nvdec {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let key = self.submitted.key(timestamp)?;
		let mut packet = CUVIDSOURCEDATAPACKET {
			// ENDOFPICTURE: each payload is one complete access unit, so the
			// parser sees the picture boundary without waiting for the next AU.
			flags: c_ulong::from(CUvideopacketflags::CUVID_PKT_TIMESTAMP.0)
				| c_ulong::from(CUvideopacketflags::CUVID_PKT_ENDOFPICTURE.0),
			payload_size: access_unit.len() as c_ulong,
			payload: access_unit.as_ptr(),
			// cuvid's clock rate is microseconds (set at parser creation).
			timestamp: key as i64,
		};

		self.submitted.remember(key, timestamp, &access_unit, keyframe);
		let parsed = self.parse(&mut packet);
		if parsed.is_err() {
			self.submitted.forget(key);
		}
		parsed
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		if self.parser.is_none() {
			// A failed replacement ended the session; never install another parser.
			return Err(Error::CodecGone("NVDEC parser replacement failed after a drain".into()));
		}
		let mut packet = CUVIDSOURCEDATAPACKET {
			// NVIDIA requires an explicit EOS packet to release every picture still
			// waiting in display order, even with zero display delay.
			flags: c_ulong::from(CUvideopacketflags::CUVID_PKT_ENDOFSTREAM.0),
			payload_size: 0,
			payload: ptr::null(),
			timestamp: 0,
		};
		let parsed = self.parse(&mut packet);
		// Past end-of-stream the parser accepts data but never decodes it again
		// (CUVID_PKT_DISCONTINUITY does not reopen it), so whatever the drain did,
		// the next access unit goes to a new parser. The cuvid decoder is kept: the
		// new parser's sequence callback reuses it while the format holds.
		self.destroy_parser();
		// The drain released every picture, so none is still owed a timestamp.
		self.submitted.clear();
		let parser = create_parser(self.codec, &mut self.state)
			.map_err(|err| Error::CodecGone(format!("NVDEC parser replacement: {err}")))?;
		self.parser = Some(parser);
		parsed
	}

	fn undecoded(&mut self) -> u64 {
		self.submitted.undecoded()
	}

	fn name(&self) -> &str {
		NAME
	}
}

impl Nvdec {
	fn destroy_parser(&mut self) {
		let Some(parser) = self.parser.take() else { return };
		// Drop may run on a different thread than decode; destroying the parser
		// needs the context current (the decoder binds its own).
		let _ = self.state.ctx.bind_to_thread();
		// SAFETY: the parser is valid and no parse call is in flight (&mut self).
		unsafe { (self.state.api.destroy_video_parser)(parser) };
	}
}

impl Drop for Nvdec {
	fn drop(&mut self) {
		self.destroy_parser();
	}
}

/// A parser for `codec` whose callbacks feed `state`.
fn create_parser(codec: cudaVideoCodec, state: &mut State) -> Result<CUvideoparser, Error> {
	let api = state.api;
	let mut params = CUVIDPARSERPARAMS {
		CodecType: codec,
		// Placeholder until the sequence callback reports the real minimum.
		ulMaxNumDecodeSurfaces: 1,
		// Packet timestamps are in microseconds (default is a 10 MHz clock).
		ulClockRate: 1_000_000,
		// Emit each picture as soon as it decodes (live path, no lookahead).
		ulMaxDisplayDelay: 0,
		pUserData: ptr::from_mut(state).cast(),
		pfnSequenceCallback: Some(sequence_callback),
		pfnDecodePicture: Some(decode_callback),
		pfnDisplayPicture: Some(display_callback),
		..Default::default()
	};

	let mut parser: CUvideoparser = ptr::null_mut();
	// SAFETY: params points at a fully-initialized struct and outlives the call;
	// the user-data pointer stays valid because `state` is boxed and owned by the
	// backend alongside the parser.
	let result = unsafe { (api.create_video_parser)(&mut parser, &mut params) };
	check("cuvidCreateVideoParser", result)?;
	Ok(parser)
}

impl State {
	/// Sequence callback body: (re)create the decoder for the reported format.
	/// Returns the decode-surface count the parser should allocate for.
	fn on_sequence(&mut self, format: &CUVIDEOFORMAT) -> Result<c_int, Error> {
		if format.chroma_format != cudaVideoChromaFormat::cudaVideoChromaFormat_420 {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} decodes 4:2:0 only, not chroma_format_idc {}",
				format.chroma_format.0
			)));
		}
		if format.bit_depth_luma_minus8 != 0 || format.bit_depth_chroma_minus8 != 0 {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} decodes 8-bit only, not {}-bit",
				format.bit_depth_luma_minus8 + 8
			)));
		}
		// Output size: the requested resize, or the display area (the coded size
		// minus cropping). Rounded down to even for NV12.
		let display = crate::Size::new(
			(format.display_area.right - format.display_area.left).max(2) as u32 & !1,
			(format.display_area.bottom - format.display_area.top).max(2) as u32 & !1,
		);
		let crate::Size { width, height } = self.resize.unwrap_or(display);
		let coded = (format.coded_width, format.coded_height);
		let display_area = (
			format.display_area.left,
			format.display_area.top,
			format.display_area.right,
			format.display_area.bottom,
		);

		let surfaces = c_int::from(format.min_num_decode_surfaces.max(1));
		let deinterlace_mode = match self.deinterlace.for_stream(format.progressive_sequence == 0) {
			crate::Deinterlace::Always => cudaVideoDeinterlaceMode::cudaVideoDeinterlaceMode_Bob,
			_ => cudaVideoDeinterlaceMode::cudaVideoDeinterlaceMode_Weave,
		};

		// A repeated sequence header with unchanged geometry (common at every
		// keyframe) keeps the existing decoder. The display crop matters even at
		// the same coded and target sizes: it selects the source rect the scaler
		// reads from.
		if let Some(decoder) = &self.decoder
			&& decoder.coded == coded
			&& decoder.display_area == display_area
			&& decoder.deinterlace_mode == deinterlace_mode
			&& (decoder.width, decoder.height) == (width, height)
			&& decoder.surfaces >= surfaces
		{
			// The parser indexes up to this count, so report what was allocated.
			return Ok(decoder.surfaces);
		}
		self.decoder = None;

		// Only for a new decoder: the answer cannot change for the same coded
		// size, and the driver serializes the query across every process on the
		// GPU at several milliseconds each, while every flush brings a new
		// parser that repeats the sequence header.
		check_caps(
			self.api,
			format.codec,
			Coded::Exact(format.coded_width, format.coded_height),
		)?;

		let mut info = CUVIDDECODECREATEINFO {
			ulWidth: format.coded_width as c_ulong,
			ulHeight: format.coded_height as c_ulong,
			ulNumDecodeSurfaces: surfaces as c_ulong,
			CodecType: format.codec,
			ChromaFormat: format.chroma_format,
			ulCreationFlags: c_ulong::from(cudaVideoCreateFlags::cudaVideoCreate_PreferCUVID.0),
			bitDepthMinus8: 0,
			// We recreate on geometry changes instead of reconfiguring, so no
			// headroom beyond the current coded size is needed.
			ulMaxWidth: format.coded_width as c_ulong,
			ulMaxHeight: format.coded_height as c_ulong,
			OutputFormat: cudaVideoSurfaceFormat::cudaVideoSurfaceFormat_NV12,
			// cuvid reconstructs the field before its built-in scaler runs.
			DeinterlaceMode: deinterlace_mode,
			ulTargetWidth: width as c_ulong,
			ulTargetHeight: height as c_ulong,
			// Each output surface is copied out and unmapped before the next map,
			// so 2 is plenty (1 in flight + 1 being post-processed).
			ulNumOutputSurfaces: 2,
			..Default::default()
		};
		info.display_area.left = format.display_area.left as i16;
		info.display_area.top = format.display_area.top as i16;
		info.display_area.right = format.display_area.right as i16;
		info.display_area.bottom = format.display_area.bottom as i16;
		info.target_rect.right = width as i16;
		info.target_rect.bottom = height as i16;

		let mut handle: CUvideodecoder = ptr::null_mut();
		// SAFETY: info is fully initialized and the CUDA context is current.
		let result = unsafe { (self.api.create_decoder)(&mut handle, &mut info) };
		check("cuvidCreateDecoder", result)?;

		tracing::debug!(
			decoder = NAME,
			coded_width = format.coded_width,
			coded_height = format.coded_height,
			width,
			height,
			"created cuvid decoder"
		);
		self.decoder = Some(Decoder {
			api: self.api,
			ctx: self.ctx.clone(),
			handle,
			coded,
			display_area,
			deinterlace_mode,
			width,
			height,
			surfaces,
			frames: cuda::Frames::new(&self.ctx),
		});
		Ok(surfaces)
	}

	/// Map one decoded picture and copy it device-to-device into a recycled CUDA
	/// buffer, so the fixed surface pool is released before the next decode.
	fn map_frame(&self, disp: &CUVIDPARSERDISPINFO) -> Result<Surface, Error> {
		let decoder = self
			.decoder
			.as_ref()
			.ok_or_else(|| codec_err("display callback fired before a decoder exists".into()))?;

		let mut proc_params = CUVIDPROCPARAMS {
			// Map exactly once, at the first field's presentation time. Force
			// field processing even on mislabelled progressive input in Always.
			progressive_frame: if self.deinterlace == crate::Deinterlace::Always {
				0
			} else {
				disp.progressive_frame
			},
			second_field: 0,
			top_field_first: disp.top_field_first,
			output_stream: self.stream.cu_stream() as _,
			..Default::default()
		};

		let mut dev_ptr: c_ulonglong = 0;
		let mut pitch: c_uint = 0;
		// SAFETY: the decoder handle is valid, the picture index came from the
		// display callback, and the CUDA context is current.
		let result = unsafe {
			(self.api.map_video_frame)(
				decoder.handle,
				disp.picture_index,
				&mut dev_ptr,
				&mut pitch,
				&mut proc_params,
			)
		};
		check("cuvidMapVideoFrame", result)?;

		// The mapped surface is NV12 at the decoder's target size: `height` luma
		// rows of `pitch` bytes, then `height / 2` interleaved-UV rows. Copy it
		// linearly into a buffer with the identical layout, on the stream that
		// post-processed it, and wait before the surface is unmapped.
		let copied = (|| -> Result<cuda::Frame, Error> {
			let frame = decoder
				.frames
				.alloc(crate::Size::new(decoder.width, decoder.height), pitch)?;
			let len = pitch as usize * decoder.height as usize * 3 / 2;
			// SAFETY: both regions are `len` bytes of device memory: the mapped
			// surface by cuvid's layout above, the destination by `alloc`, and
			// both outlive the synchronize below.
			unsafe {
				cudarc::driver::result::memcpy_dtod_async(frame.device_ptr(), dev_ptr, len, self.stream.cu_stream())
			}
			.map_err(|e| codec_err(format!("CUDA device copy: {e:?}")))?;
			self.stream
				.synchronize()
				.map_err(|e| codec_err(format!("CUDA device copy sync: {e:?}")))?;
			Ok(frame)
		})();

		// SAFETY: unmapping the pointer we just mapped, always, even when the
		// copy failed; a leaked mapping would starve the output-surface pool.
		unsafe { (self.api.unmap_video_frame)(decoder.handle, dev_ptr) };

		Ok(Surface::Cuda(copied?))
	}
}

/// How errors name `codec`, which is only a number to the driver.
fn label(codec: cudaVideoCodec) -> &'static str {
	match codec {
		cudaVideoCodec::cudaVideoCodec_H264 => Codec::H264.label(),
		cudaVideoCodec::cudaVideoCodec_HEVC => Codec::H265.label(),
		cudaVideoCodec::cudaVideoCodec_AV1 => Codec::Av1.label(),
		_ => "this codec",
	}
}

/// What [`check_caps`] knows of the coded size.
enum Coded {
	/// Nothing yet: no size pinned before the first sequence header.
	Unknown,
	/// At least this size: the catalog's, which may be cropped below the
	/// macroblock-aligned coded size, so only a maximum it exceeds is certain.
	AtLeast(u32, u32),
	/// A sequence header's macroblock-aligned coded size.
	Exact(u32, u32),
}

/// Ask the GPU whether it decodes `codec` as 8-bit 4:2:0 into NV12, the one
/// format this backend handles, at the `coded` size as far as it is known.
///
/// A no is [`Error::UnsupportedCodec`]: the device answered, and no retry here
/// changes its answer. The CUDA context must be current.
fn check_caps(api: &cuvid::Api, codec: cudaVideoCodec, coded: Coded) -> Result<(), Error> {
	let mut caps = CUVIDDECODECAPS {
		eCodecType: codec,
		eChromaFormat: cudaVideoChromaFormat::cudaVideoChromaFormat_420,
		nBitDepthMinus8: 0,
		..Default::default()
	};
	// SAFETY: caps is fully initialized and the caller made the context current.
	let result = unsafe { (api.get_decoder_caps)(&mut caps) };
	check("cuvidGetDecoderCaps", result)?;
	if caps.bIsSupported == 0 {
		return Err(Error::UnsupportedCodec(format!(
			"this GPU cannot decode {}",
			label(codec)
		)));
	}
	if caps.nOutputFormatMask & (1 << cudaVideoSurfaceFormat::cudaVideoSurfaceFormat_NV12.0) == 0 {
		return Err(Error::UnsupportedCodec(format!(
			"this GPU cannot output {} as NV12",
			label(codec)
		)));
	}
	let (width, height, exact) = match coded {
		Coded::Unknown => return Ok(()),
		Coded::AtLeast(width, height) => (width, height, false),
		Coded::Exact(width, height) => (width, height, true),
	};
	// cuviddec.h's limit: CodedWidth*CodedHeight/256 <= nMaxMBCount. A cropped
	// size only undercounts, so a refusal on it still holds.
	let macroblocks = u64::from(width) * u64::from(height) / 256;
	let too_large = width > caps.nMaxWidth || height > caps.nMaxHeight || macroblocks > u64::from(caps.nMaxMBCount);
	// The coded size can exceed a cropped one, so only an exact size is
	// certainly below the minimum.
	let too_small = exact && (width < u32::from(caps.nMinWidth) || height < u32::from(caps.nMinHeight));
	if too_large || too_small {
		return Err(Error::UnsupportedCodec(format!(
			"{width}x{height} is outside this GPU's {} decode range ({}x{} to {}x{}, {} macroblocks)",
			label(codec),
			caps.nMinWidth,
			caps.nMinHeight,
			caps.nMaxWidth,
			caps.nMaxHeight,
			caps.nMaxMBCount
		)));
	}
	Ok(())
}

/// Sequence callback: a new (or repeated) sequence header. Returns the number of
/// decode surfaces the parser should assume, or 0 on failure.
unsafe extern "C" fn sequence_callback(user: *mut c_void, format: *mut CUVIDEOFORMAT) -> c_int {
	// SAFETY: `user` is the boxed State passed at parser creation, and cuvid
	// invokes callbacks synchronously inside the parse call, so no other
	// reference to it is live.
	let state = unsafe { &mut *(user as *mut State) };
	let format = unsafe { &*format };
	match state.on_sequence(format) {
		Ok(surfaces) => surfaces,
		Err(e) => {
			state.error.get_or_insert(e);
			0
		}
	}
}

/// Decode callback: a picture is ready to be submitted to the hardware.
unsafe extern "C" fn decode_callback(user: *mut c_void, pic: *mut CUVIDPICPARAMS) -> c_int {
	// SAFETY: see `sequence_callback`.
	let state = unsafe { &mut *(user as *mut State) };
	let Some(decoder) = &state.decoder else {
		state
			.error
			.get_or_insert_with(|| codec_err("decode callback fired before a decoder exists".into()));
		return 0;
	};
	// SAFETY: the decoder handle is valid and `pic` comes straight from cuvid.
	let result = unsafe { (state.api.decode_picture)(decoder.handle, pic) };
	if let Err(error) = check("cuvidDecodePicture", result) {
		state.error.get_or_insert(error);
		return 0;
	}
	1
}

/// Display callback: a decoded picture is ready for output, in presentation
/// order. Queue it; `decode` maps and copies it out after the parse call.
unsafe extern "C" fn display_callback(user: *mut c_void, disp: *mut CUVIDPARSERDISPINFO) -> c_int {
	// SAFETY: see `sequence_callback`.
	let state = unsafe { &mut *(user as *mut State) };
	if disp.is_null() {
		// End-of-stream marker; nothing to queue.
		return 1;
	}
	// SAFETY: non-null `disp` points at a valid dispinfo for this call.
	state.ready.push(unsafe { *disp });
	1
}

/// Whether libcuda can be dlopen'd. cudarc loads it lazily and panics if it's
/// absent, so probe first and turn a missing driver into a recoverable `Err`
/// (libnvcuvid is probed by the cuvid table itself).
fn driver_libs_present() -> bool {
	const CUDA: &[&str] = &["libcuda.so.1", "libcuda.so"];
	// SAFETY: we only open the library to test presence and immediately drop the
	// handle; loading runs the driver lib's initializers, which is sound.
	CUDA.iter()
		.any(|name| unsafe { libloading::Library::new(*name) }.is_ok())
}

#[cfg(test)]
#[test]
fn missing_driver_errors_instead_of_panicking() {
	if driver_libs_present() && cuvid::Api::get().is_ok() {
		return;
	}
	assert!(Nvdec::open(&Codec::H264.into(), &crate::decode::Config::new()).is_err());
}

#[cfg(test)]
mod nvidia;
