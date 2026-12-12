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
//! stall the decoder), which the NVENC encode backend then registers directly:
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
	CUVIDDECODECAPS, CUVIDDECODECREATEINFO, CUVIDPICPARAMS, CUVIDPROCPARAMS, CUVIDRECONFIGUREDECODERINFO,
	CUvideodecoder, cudaVideoChromaFormat, cudaVideoCodec, cudaVideoCreateFlags, cudaVideoDeinterlaceMode,
	cudaVideoSurfaceFormat,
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

/// Decode surfaces a pooled decoder is created with, enough for any H.264 or H.265 DPB, so a
/// reused decoder never needs more than it holds.
const POOL_SURFACES: c_int = 20;

/// A cuvid decoder with no stream, kept in a [`Pool`](crate::decode::Pool) for the next one.
pub(crate) struct Idle {
	api: &'static cuvid::Api,
	ctx: Arc<CudaContext>,
	handle: CUvideodecoder,
	codec: cudaVideoCodec,
	/// The largest coded picture it was created for.
	max: crate::Size,
}

// SAFETY: a cuvid decoder belongs to its CUDA context, not to a thread; every call on it
// binds that context first.
unsafe impl Send for Idle {}

impl Idle {
	/// Whether it can decode `codec` at `coded` on device `ordinal` once reconfigured.
	fn fits(&self, codec: cudaVideoCodec, ordinal: usize, coded: (u32, u32)) -> bool {
		self.codec == codec && self.ctx.ordinal() == ordinal && coded.0 <= self.max.width && coded.1 <= self.max.height
	}

	/// The decoder handle, now owned by the caller.
	fn into_handle(self) -> CUvideodecoder {
		let idle = std::mem::ManuallyDrop::new(self);
		// SAFETY: `idle` is never used or dropped again, so the context reference is read out once.
		drop(unsafe { ptr::read(&idle.ctx) });
		idle.handle
	}
}

impl Drop for Idle {
	fn drop(&mut self) {
		// Drop may run on any thread; destroying needs the context current.
		if self.ctx.bind_to_thread().is_ok() {
			// SAFETY: the handle is valid, its context is alive and current, and no frame is
			// mapped (every map is paired with an unmap before decode returns).
			unsafe { (self.api.destroy_decoder)(self.handle) };
		}
	}
}

type Reconfigure = unsafe extern "C" fn(CUvideodecoder, *mut CUVIDRECONFIGUREDECODERINFO) -> cuvid::Status;

/// `cuvidReconfigureDecoder`, which the cuvid table does not load.
fn reconfigure_fn() -> Option<Reconfigure> {
	static FN: std::sync::OnceLock<Option<Reconfigure>> = std::sync::OnceLock::new();
	*FN.get_or_init(|| {
		// SAFETY: the library handle is leaked so the pointer stays valid, and the signature
		// is the one cuviddec.h declares.
		unsafe {
			let library = ["libnvcuvid.so.1", "libnvcuvid.so"]
				.iter()
				.find_map(|name| libloading::Library::new(*name).ok())?;
			let library: &'static libloading::Library = Box::leak(Box::new(library));
			library
				.get::<Reconfigure>(b"cuvidReconfigureDecoder\0")
				.ok()
				.map(|symbol| *symbol)
		}
	})
}

/// One idle decoder for `codec` on `device` with room for pictures up to `max`, or `None`
/// when NVDEC does not pool that codec or this host has no NVIDIA driver.
pub(crate) fn prewarm(codec: Codec, device: &crate::Device, max: crate::Size) -> Result<Option<Idle>, Error> {
	let cuda_codec = match codec {
		Codec::H264 => cudaVideoCodec::cudaVideoCodec_H264,
		Codec::H265 => cudaVideoCodec::cudaVideoCodec_HEVC,
		_ => return Ok(None),
	};
	if !driver_libs_present() || reconfigure_fn().is_none() {
		return Ok(None);
	}
	let api = cuvid::Api::get().map_err(|e| codec_err(format!("NVDEC unavailable: {e}")))?;
	let ordinal = cuda::ordinal(device)?.unwrap_or(0);
	let ctx = CudaContext::new(ordinal).map_err(|e| codec_err(format!("CUDA init: {e:?}")))?;
	ctx.bind_to_thread()
		.map_err(|e| codec_err(format!("CUDA bind: {e:?}")))?;
	let coded = (max.width, max.height);
	check_caps(api, cuda_codec, ordinal, Coded::Exact(coded.0, coded.1))?;
	let display_area = (0, 0, coded.0 as i32, coded.1 as i32);
	let mut info = create_info(cuda_codec, coded, coded, display_area, coded, POOL_SURFACES);
	let mut handle: CUvideodecoder = ptr::null_mut();
	// SAFETY: info is fully initialized and the CUDA context is current.
	let result = unsafe { (api.create_decoder)(&mut handle, &mut info) };
	check("cuvidCreateDecoder", result)?;
	Ok(Some(Idle {
		api,
		ctx,
		handle,
		codec: cuda_codec,
		max,
	}))
}

/// The create parameters for a decoder of `coded` size, with room for pictures up to `max`,
/// cropped to `display_area` and scaled to `target`.
fn create_info(
	codec: cudaVideoCodec,
	coded: (u32, u32),
	max: (u32, u32),
	display_area: (i32, i32, i32, i32),
	target: (u32, u32),
	surfaces: c_int,
) -> CUVIDDECODECREATEINFO {
	let mut info = CUVIDDECODECREATEINFO {
		ulWidth: coded.0 as c_ulong,
		ulHeight: coded.1 as c_ulong,
		ulNumDecodeSurfaces: surfaces as c_ulong,
		CodecType: codec,
		ChromaFormat: cudaVideoChromaFormat::cudaVideoChromaFormat_420,
		ulCreationFlags: cudaVideoCreateFlags::cudaVideoCreate_PreferCUVID as c_ulong,
		bitDepthMinus8: 0,
		ulMaxWidth: max.0 as c_ulong,
		ulMaxHeight: max.1 as c_ulong,
		OutputFormat: cudaVideoSurfaceFormat::cudaVideoSurfaceFormat_NV12,
		DeinterlaceMode: cudaVideoDeinterlaceMode::cudaVideoDeinterlaceMode_Weave,
		ulTargetWidth: target.0 as c_ulong,
		ulTargetHeight: target.1 as c_ulong,
		ulNumOutputSurfaces: 2,
		..Default::default()
	};
	info.display_area.left = display_area.0 as i16;
	info.display_area.top = display_area.1 as i16;
	info.display_area.right = display_area.2 as i16;
	info.display_area.bottom = display_area.3 as i16;
	info.target_rect.right = target.0 as i16;
	info.target_rect.bottom = target.1 as i16;
	info
}

/// Reconfigure `idle` to a stream of `coded` size cropped to `display_area` and scaled to
/// `target`, handing it back as a live handle. `None` destroys it: the driver refused.
fn reconfigure(
	idle: Idle,
	coded: (u32, u32),
	display_area: (i32, i32, i32, i32),
	target: (u32, u32),
) -> Option<CUvideodecoder> {
	let reconfigure = reconfigure_fn()?;
	let mut info = CUVIDRECONFIGUREDECODERINFO {
		ulWidth: coded.0,
		ulHeight: coded.1,
		ulTargetWidth: target.0,
		ulTargetHeight: target.1,
		ulNumDecodeSurfaces: POOL_SURFACES as c_uint,
		..Default::default()
	};
	info.display_area.left = display_area.0 as i16;
	info.display_area.top = display_area.1 as i16;
	info.display_area.right = display_area.2 as i16;
	info.display_area.bottom = display_area.3 as i16;
	info.target_rect.right = target.0 as i16;
	info.target_rect.bottom = target.1 as i16;
	// SAFETY: the handle is a valid idle decoder created with room for `coded`, and its
	// context is current on this thread (the caller's state shares it).
	let result = unsafe { reconfigure(idle.handle, &mut info) };
	if let Err(err) = check("cuvidReconfigureDecoder", result) {
		tracing::warn!(decoder = NAME, %err, "could not reconfigure a pooled decoder");
		return None;
	}
	Some(idle.into_handle())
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
	ready: VecDeque<Frame>,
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
	/// Where decoders come from and go back to, when the config names a pool.
	pool: Option<crate::decode::Pool>,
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
	/// Output size: cuvid scales to this while writing the output surface.
	width: u32,
	height: u32,
	/// Decode surfaces it was created with; the parser may index any of the
	/// count it reports, so a larger requirement needs a new decoder.
	surfaces: c_int,
	/// The buffers pictures are copied out into, recycled as their frames drop.
	frames: cuda::Frames,
	codec: cudaVideoCodec,
	/// The largest coded picture it was created for.
	max: crate::Size,
	/// The pool it goes back to when it closes, if it was created at the pool's size.
	pool: Option<crate::decode::Pool>,
}

impl Drop for Decoder {
	fn drop(&mut self) {
		let idle = Idle {
			api: self.api,
			ctx: self.ctx.clone(),
			handle: self.handle,
			codec: self.codec,
			max: self.max,
		};
		// An idle decoder the pool has no room for is destroyed as it drops.
		if let Some(pool) = &self.pool {
			drop(pool.give(idle));
		}
	}
}

impl Nvdec {
	pub(crate) fn open(stream: &Stream, config: &super::Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(stream, config)?))
	}

	fn new(stream: &Stream, config: &super::Config) -> Result<Self, Error> {
		let codec = stream.codec;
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
		check_caps(api, cuda_codec, ordinal, coded)?;

		let stream = ctx.new_stream().map_err(|e| codec_err(format!("CUDA stream: {e:?}")))?;
		let mut state = Box::new(State {
			api,
			stream,
			ctx,
			resize: config.scale_hint,
			pool: config.pool.clone(),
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
			submitted: Submitted::default(),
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
			let surface = self.state.map_frame(disp)?;
			// Timestamps rode the parser from `decode` (microseconds, unsigned).
			let timestamp = self.submitted.restore(disp.timestamp.max(0) as u64)?;
			self.ready.push_back(Frame::new(timestamp, surface));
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
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
		let key = self.submitted.key(timestamp)?;
		let mut packet = CUVIDSOURCEDATAPACKET {
			// ENDOFPICTURE: each payload is one complete access unit, so the
			// parser sees the picture boundary without waiting for the next AU.
			flags: (CUvideopacketflags::CUVID_PKT_TIMESTAMP as c_ulong)
				| (CUvideopacketflags::CUVID_PKT_ENDOFPICTURE as c_ulong),
			payload_size: access_unit.len() as c_ulong,
			payload: access_unit.as_ptr(),
			// cuvid's clock rate is microseconds (set at parser creation).
			timestamp: key as i64,
		};

		self.submitted.remember(key, timestamp);
		self.parse(&mut packet)
	}

	fn receive(&mut self) -> Result<Option<Frame>, Error> {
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
			flags: CUvideopacketflags::CUVID_PKT_ENDOFSTREAM as c_ulong,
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
				"{NAME} decodes 4:2:0 only, not {:?}",
				format.chroma_format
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

		// A repeated sequence header with unchanged geometry (common at every
		// keyframe) keeps the existing decoder. The display crop matters even at
		// the same coded and target sizes: it selects the source rect the scaler
		// reads from.
		if let Some(decoder) = &self.decoder
			&& decoder.coded == coded
			&& decoder.display_area == display_area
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
		let ordinal = self.ctx.ordinal();
		check_caps(
			self.api,
			format.codec,
			ordinal,
			Coded::Exact(format.coded_width, format.coded_height),
		)?;

		// A pooled decoder is created with room for the pool's largest picture and enough
		// surfaces for any stream, so whichever stream takes it next only reconfigures it.
		let pool = self.pool.as_ref().filter(|pool| {
			let max = pool.config().max_picture;
			coded.0 <= max.width && coded.1 <= max.height && surfaces <= POOL_SURFACES
		});
		let (max, surfaces) = match pool {
			Some(pool) => (pool.config().max_picture, POOL_SURFACES),
			None => (crate::Size::new(coded.0, coded.1), surfaces),
		};
		let reused = pool
			.and_then(|pool| pool.take(|idle| idle.fits(format.codec, ordinal, coded)))
			.and_then(|idle| {
				let max = idle.max;
				Some((reconfigure(idle, coded, display_area, (width, height))?, max))
			});
		let pooled = pool.cloned();
		let reused_one = reused.is_some();
		let (handle, max) = match reused {
			Some(reused) => reused,
			None => {
				let mut info = create_info(
					format.codec,
					coded,
					(max.width, max.height),
					display_area,
					(width, height),
					surfaces,
				);
				let mut handle: CUvideodecoder = ptr::null_mut();
				// SAFETY: info is fully initialized and the CUDA context is current.
				let result = unsafe { (self.api.create_decoder)(&mut handle, &mut info) };
				check("cuvidCreateDecoder", result)?;
				(handle, max)
			}
		};

		tracing::debug!(
			decoder = NAME,
			coded_width = format.coded_width,
			coded_height = format.coded_height,
			width,
			height,
			reused = reused_one,
			"cuvid decoder ready"
		);
		self.decoder = Some(Decoder {
			api: self.api,
			ctx: self.ctx.clone(),
			handle,
			coded,
			display_area,
			width,
			height,
			surfaces,
			frames: cuda::Frames::new(&self.ctx),
			codec: format.codec,
			max,
			pool: pooled,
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
			progressive_frame: disp.progressive_frame,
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
/// changes its answer. The CUDA context of device `ordinal` must be current.
///
/// The driver serializes the query across every process on the GPU at several
/// milliseconds each, and a device's answer never changes, so each device is asked
/// once per codec.
fn check_caps(api: &cuvid::Api, codec: cudaVideoCodec, ordinal: usize, coded: Coded) -> Result<(), Error> {
	static CAPS: std::sync::Mutex<Vec<(usize, CUVIDDECODECAPS)>> = std::sync::Mutex::new(Vec::new());
	let cached = CAPS
		.lock()
		.unwrap_or_else(|err| err.into_inner())
		.iter()
		.find(|(device, caps)| *device == ordinal && caps.eCodecType == codec)
		.map(|(_, caps)| *caps);
	let caps = match cached {
		Some(caps) => caps,
		None => {
			let mut caps = CUVIDDECODECAPS {
				eCodecType: codec,
				eChromaFormat: cudaVideoChromaFormat::cudaVideoChromaFormat_420,
				nBitDepthMinus8: 0,
				..Default::default()
			};
			// SAFETY: caps is fully initialized and the caller made the context current.
			let result = unsafe { (api.get_decoder_caps)(&mut caps) };
			check("cuvidGetDecoderCaps", result)?;
			CAPS.lock().unwrap_or_else(|err| err.into_inner()).push((ordinal, caps));
			caps
		}
	};
	if caps.bIsSupported == 0 {
		return Err(Error::UnsupportedCodec(format!("this GPU cannot decode {codec:?}")));
	}
	if caps.nOutputFormatMask & (1 << cudaVideoSurfaceFormat::cudaVideoSurfaceFormat_NV12 as u16) == 0 {
		return Err(Error::UnsupportedCodec(format!(
			"this GPU cannot output {codec:?} as NV12"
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
			"{width}x{height} is outside this GPU's {codec:?} decode range ({}x{} to {}x{}, {} macroblocks)",
			caps.nMinWidth, caps.nMinHeight, caps.nMaxWidth, caps.nMaxHeight, caps.nMaxMBCount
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
mod tests {
	use super::*;
	use crate::decode::{Backend as DecodeBackend, Config as DecodeConfig};
	use crate::encode::{Backend as EncodeBackend, Codec as EncodeCodec, Config as EncodeConfig, Encoder};
	use crate::frame::I420;

	/// Real hardware only: skip (return) on a box without the NVIDIA driver, so
	/// these are no-ops on GPU-less CI and validate on a Linux + NVIDIA box.
	fn hw_available() -> bool {
		driver_libs_present() && cuvid::Api::get().is_ok()
	}

	/// On a host without the NVIDIA driver, opening NVDEC must return an `Err`
	/// (so `Backend::Auto` falls back to openh264) rather than panicking in cudarc
	/// or the cuvid loader. On a box that does have the driver this is a no-op.
	#[test]
	fn missing_driver_errors_instead_of_panicking() {
		if hw_available() {
			return;
		}
		assert!(Nvdec::open(&Codec::H264.into(), &decode_config(None)).is_err());
	}

	/// A GPU that can't decode a stream says so, which is the stream's refusal
	/// rather than a fault: a size past every NVDEC's range, and each codec this
	/// backend takes either opening or being refused (AV1 before Ampere).
	#[test]
	fn the_gpu_refuses_what_it_cannot_decode() {
		if !hw_available() {
			return;
		}

		let oversized = Stream {
			size: Some(crate::Size::new(16384, 16384)),
			..Codec::H264.into()
		};
		match Nvdec::open(&oversized, &decode_config(None)) {
			Err(Error::UnsupportedCodec(reason)) => assert!(reason.contains("decode range"), "{reason}"),
			Err(other) => panic!("expected a refusal, got {other:?}"),
			Ok(_) => panic!("opened a 16384x16384 H.264 decoder"),
		}

		for codec in [Codec::H264, Codec::H265, Codec::Av1] {
			match Nvdec::open(&codec.into(), &decode_config(None)) {
				Ok(_) => {}
				Err(Error::UnsupportedCodec(reason)) => assert!(reason.contains("cannot decode"), "{reason}"),
				Err(other) => panic!("{codec:?} faulted on a working driver: {other:?}"),
			}
		}
	}

	fn decode_config(scale_hint: Option<crate::Size>) -> DecodeConfig {
		DecodeConfig {
			backend: DecodeBackend::Named(NAME.into()),
			scale_hint,
			..DecodeConfig::new()
		}
	}

	/// A static RGBA gradient that varies in both axes, so the chroma planes have
	/// spatial structure and a pitch/layout bug corrupts the decoded image.
	fn gradient_rgba(width: u32, height: u32) -> Vec<u8> {
		let (w, h) = (width as usize, height as usize);
		let mut buf = vec![0u8; w * h * 4];
		for y in 0..h {
			for x in 0..w {
				let i = (y * w + x) * 4;
				buf[i] = (x * 255 / w) as u8;
				buf[i + 1] = (y * 255 / h) as u8;
				buf[i + 2] = ((x + y) * 255 / (w + h)) as u8;
				buf[i + 3] = 255;
			}
		}
		buf
	}

	/// Wrap a gradient RGBA buffer as the `index`th frame of a 30fps stream.
	fn gradient_frame(rgba: &[u8], w: u32, h: u32, index: u64) -> crate::Frame {
		let surface = crate::Surface::rgba(rgba, crate::Size::new(w, h)).unwrap();
		crate::Frame::new(Timestamp::from_micros(index * 33_333).unwrap(), surface)
	}

	/// Mean absolute error between two equal-length planes.
	fn mae(a: &[u8], b: &[u8]) -> u64 {
		assert_eq!(a.len(), b.len());
		a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() / a.len() as u64
	}

	/// Encode `frames` gradient frames with `encoder` and decode them through
	/// NVDEC, returning the downloaded I420 pictures with their timestamps.
	fn round_trip(mut encoder: Encoder, mut decoder: Box<dyn Backend>, w: u32, h: u32) -> Vec<(u64, I420)> {
		let rgba = gradient_rgba(w, h);
		let mut out = Vec::new();
		for i in 0..10u64 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			for encoded in encoder.encode_all(&gradient_frame(&rgba, w, h, i)).unwrap() {
				for decoded in decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
					let i420 = decoded.surface.to_i420().unwrap().into_owned();
					out.push((decoded.timestamp.as_micros().unwrap() as u64, i420));
				}
			}
		}
		for decoded in decoder.flush_all().unwrap() {
			let i420 = decoded.surface.to_i420().unwrap().into_owned();
			out.push((decoded.timestamp.as_micros().unwrap() as u64, i420));
		}
		assert!(!out.is_empty(), "NVDEC produced no frames");
		out
	}

	thread_local! {
		/// `cuvidCreateDecoder` calls this thread made through [`counting_api`].
		static CREATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
	}

	unsafe extern "C" fn counting_create(
		decoder: *mut CUvideodecoder,
		info: *mut CUVIDDECODECREATEINFO,
	) -> cuvid::Status {
		CREATES.set(CREATES.get() + 1);
		// SAFETY: forwards the caller's pointers unchanged to the real entry point.
		unsafe { (cuvid::Api::get().unwrap().create_decoder)(decoder, info) }
	}

	/// The driver's entry points, counting `cuvidCreateDecoder` calls in [`CREATES`]. The
	/// parser calls back on the thread feeding it, so a test counts only its own decoders.
	fn counting_api() -> &'static cuvid::Api {
		Box::leak(Box::new(cuvid::Api {
			create_decoder: counting_create,
			..*cuvid::Api::get().unwrap()
		}))
	}

	/// The transcode feed drains at every group end, so a drain must leave the
	/// decoder decoding the next keyframe and everything behind it, without
	/// creating the decoder again: the driver serializes that across every
	/// process on the GPU, at tens of milliseconds each.
	#[test]
	fn nvdec_decodes_after_a_flush() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let mut encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let mut decoder = Nvdec::new(&Codec::H264.into(), &decode_config(None)).expect("NVDEC H.264 decoder");
		decoder.state.api = counting_api();
		let created = CREATES.get();
		let rgba = gradient_rgba(w, h);

		let mut decoded = Vec::new();
		for group in 0..3u64 {
			let mut timestamps = Vec::new();
			encoder.cut().unwrap();
			for i in 0..10u64 {
				for encoded in encoder
					.encode_all(&gradient_frame(&rgba, w, h, group * 10 + i))
					.unwrap()
				{
					let frames = decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap();
					timestamps.extend(frames.iter().map(|frame| frame.timestamp.as_micros().unwrap() as u64));
				}
			}
			let frames = decoder.flush_all().unwrap();
			timestamps.extend(frames.iter().map(|frame| frame.timestamp.as_micros().unwrap() as u64));
			// A second flush lands on a parser that has seen no packet yet.
			assert!(
				decoder.flush_all().unwrap().is_empty(),
				"a repeated flush hands back nothing"
			);
			decoded.push(timestamps);
		}

		for (group, timestamps) in decoded.iter().enumerate() {
			let expected: Vec<u64> = (0..10).map(|i| (group as u64 * 10 + i) * 33_333).collect();
			assert_eq!(timestamps, &expected, "group {group} after {group} flushes");
		}
		assert_eq!(
			CREATES.get() - created,
			1,
			"the first keyframe created the decoder, and no flush created another"
		);
	}

	/// A stream given a pool takes its idle decoder instead of creating one, decodes as a
	/// fresh decoder would, and gives the decoder back when it closes, for the next stream.
	#[test]
	fn a_pooled_decoder_serves_one_stream_after_another() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let pool = crate::decode::Pool::new(crate::decode::PoolConfig::new(2));
		assert!(
			pool.prewarm(Codec::H264, &crate::Device::Auto).unwrap(),
			"prewarm created a decoder"
		);
		assert_eq!(pool.idle(), 1);
		let config = DecodeConfig {
			pool: Some(pool.clone()),
			..decode_config(None)
		};
		let expected = I420::from_rgba(&gradient_rgba(w, h), w * 4, crate::Size::new(w, h)).unwrap();
		let api = counting_api();
		let created = CREATES.get();

		for stream in 0..3 {
			let encoder = Encoder::new(&EncodeConfig {
				backend: EncodeBackend::Software,
				..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
			})
			.unwrap();
			let mut decoder = Nvdec::new(&Codec::H264.into(), &config).expect("NVDEC H.264 decoder");
			decoder.state.api = api;
			let decoded = round_trip(encoder, Box::new(decoder), w, h);
			assert_eq!(decoded.len(), 10, "stream {stream}");
			for (timestamp, i420) in &decoded {
				assert_eq!((i420.width, i420.height), (w, h), "stream {stream} at {timestamp}");
				assert!(mae(i420.y(), expected.y()) < 8, "stream {stream}: Y plane corrupt");
				assert!(mae(i420.u(), expected.u()) < 8, "stream {stream}: U plane corrupt");
			}
			assert_eq!(pool.idle(), 1, "stream {stream} gave the one decoder back");
		}
		assert_eq!(CREATES.get(), created, "every stream took the prewarmed decoder");
	}

	/// A stream larger than the pool's pictures creates a decoder of its own and leaves the
	/// pool as it was, also when it closes.
	#[test]
	fn a_stream_past_the_pool_picture_bypasses_the_pool() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let pool = crate::decode::Pool::new(crate::decode::PoolConfig {
			max_idle: 2,
			max_picture: crate::Size::new(160, 128),
		});
		let config = DecodeConfig {
			pool: Some(pool.clone()),
			..decode_config(None)
		};
		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let decoder = Nvdec::open(&Codec::H264.into(), &config).expect("NVDEC H.264 decoder");
		assert_eq!(round_trip(encoder, decoder, w, h).len(), 10);
		assert_eq!(pool.idle(), 0, "a decoder sized to one stream never joins the pool");
	}

	/// H.264 through the real hardware: openh264 encodes a gradient (Annex-B,
	/// inline SPS/PPS) and NVDEC decodes it. Asserts the downloaded NV12 -> I420
	/// picture matches the input (a layout bug shears a plane and blows the MAE)
	/// and that timestamps ride the parser through 1:1.
	#[test]
	fn nvdec_h264_round_trip() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let decoder = Nvdec::open(&Codec::H264.into(), &decode_config(None)).expect("NVDEC H.264 decoder");

		let expected = I420::from_rgba(&gradient_rgba(w, h), w * 4, crate::Size::new(w, h)).unwrap();
		let decoded = round_trip(encoder, decoder, w, h);

		for (i, (timestamp, i420)) in decoded.iter().enumerate() {
			// Zero display delay and no B-frames: one-in one-out, in order.
			assert_eq!(*timestamp, i as u64 * 33_333, "timestamp did not ride the parser");
			assert_eq!((i420.width, i420.height), (w, h));
			assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
			assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
			assert!(mae(i420.v(), expected.v()) < 8, "V plane corrupt");
		}
	}

	/// The decoder-side scaler: decode 320x240 at a 160x120 target and compare
	/// against a CPU downscale of the input. Loose MAE bound (two different
	/// scaling kernels), but a plane swap or a pitch bug still blows it up.
	#[test]
	fn nvdec_resize_scales_output() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		let decoder = Nvdec::open(&Codec::H264.into(), &decode_config(Some(crate::Size::new(160, 120))))
			.expect("NVDEC H.264 decoder");

		// Nearest-neighbor reference downscale of the expected picture.
		let full = I420::from_rgba(&gradient_rgba(w, h), w * 4, crate::Size::new(w, h)).unwrap();
		let sample = |plane: &[u8], pw: usize, x: usize, y: usize| plane[y * 2 * pw + x * 2];
		let mut expected_y = vec![0u8; 160 * 120];
		for y in 0..120 {
			for x in 0..160 {
				expected_y[y * 160 + x] = sample(full.y(), w as usize, x, y);
			}
		}

		let decoded = round_trip(encoder, decoder, w, h);
		for (_, i420) in &decoded {
			assert_eq!((i420.width, i420.height), (160, 120), "resize was not applied");
			assert!(mae(i420.y(), &expected_y) < 12, "scaled Y plane corrupt");
		}
	}

	/// H.265 has no software encoder, so the HEVC round trip rides NVENC on the
	/// encode side and NVDEC on the decode side.
	#[test]
	fn nvdec_h265_round_trip() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		let Ok(encoder) = Encoder::new(&EncodeConfig {
			codec: EncodeCodec::H265,
			backend: EncodeBackend::Named("nvenc".into()),
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		}) else {
			// Driver present but NVENC unusable (e.g. GPU busy); don't fail.
			return;
		};
		let decoder = Nvdec::open(&Codec::H265.into(), &decode_config(None)).expect("NVDEC H.265 decoder");

		let expected = I420::from_rgba(&gradient_rgba(w, h), w * 4, crate::Size::new(w, h)).unwrap();
		let decoded = round_trip(encoder, decoder, w, h);
		for (_, i420) in &decoded {
			assert_eq!((i420.width, i420.height), (w, h));
			assert!(mae(i420.y(), expected.y()) < 8, "Y plane corrupt");
			assert!(mae(i420.u(), expected.u()) < 8, "U plane corrupt");
			assert!(mae(i420.v(), expected.v()) < 8, "V plane corrupt");
		}
	}

	/// The full zero-copy loop: NVDEC decodes to CUDA frames, NVENC re-encodes
	/// them straight from device memory (the registered-resource path), and a
	/// software decode of the re-encoded stream still matches the original
	/// picture. No CPU pixels exist between NVDEC and NVENC.
	#[test]
	fn nvdec_to_nvenc_zero_copy() {
		if !hw_available() {
			return;
		}
		let (w, h) = (320u32, 240u32);
		// Source stream: software-encoded gradient.
		let source = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(w, h, crate::FrameRate::new(30, 1).unwrap())
		})
		.unwrap();
		// Decode at half size so the hardware scaler is in the loop too.
		let decoder =
			Nvdec::open(&Codec::H264.into(), &decode_config(Some(crate::Size::new(160, 120)))).expect("NVDEC decoder");

		let mut nvenc = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("nvenc".into()),
			..EncodeConfig::new(160, 120, crate::FrameRate::new(30, 1).unwrap())
		})
		.expect("NVENC encoder");

		// GPU transcode: every decoded frame must be CUDA-resident.
		let decoded = {
			let rgba = gradient_rgba(w, h);
			let mut source = source;
			let mut decoder = decoder;
			let mut frames = Vec::new();
			for i in 0..10u64 {
				if i == 0 {
					source.cut().unwrap();
				}
				for encoded in source.encode_all(&gradient_frame(&rgba, w, h, i)).unwrap() {
					frames.extend(decoder.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap());
				}
			}
			frames
		};
		assert!(!decoded.is_empty());

		let mut packets = Vec::new();
		for (i, out) in decoded.into_iter().enumerate() {
			assert!(
				matches!(out.surface, Surface::Cuda(_)),
				"NVDEC produced a non-CUDA frame; the zero-copy path is not exercised"
			);
			if i == 0 {
				nvenc.cut().unwrap();
			}
			packets.extend(nvenc.encode_all(&out).unwrap());
		}
		packets.extend(nvenc.flush_all().unwrap());
		assert!(!packets.is_empty(), "NVENC produced no packets from CUDA frames");

		// Decode the re-encoded stream in software and compare to the source.
		let expected = {
			let full = I420::from_rgba(&gradient_rgba(w, h), w * 4, crate::Size::new(w, h)).unwrap();
			let mut y = vec![0u8; 160 * 120];
			for row in 0..120 {
				for col in 0..160 {
					y[row * 160 + col] = full.y()[row * 2 * w as usize + col * 2];
				}
			}
			y
		};
		let mut check = crate::decode::backend::open(
			&crate::decode::backend::Codec::H264.into(),
			&DecodeConfig {
				backend: DecodeBackend::Software,
				..DecodeConfig::new()
			},
		)
		.unwrap();
		let mut last = None;
		for (i, encoded) in packets.into_iter().enumerate() {
			for out in check.decode_all(encoded.payload, encoded.timestamp, i == 0).unwrap() {
				last = Some(out.surface.to_i420().unwrap().into_owned());
			}
		}
		let last = last.expect("software decoder produced no frames");
		assert_eq!((last.width, last.height), (160, 120));
		assert!(mae(last.y(), &expected) < 16, "transcoded Y plane corrupt");
	}
}
