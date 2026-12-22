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

/// The cuvid codec for `codec`, or `None` when this backend does not decode it.
fn cuda_codec(codec: Codec) -> Option<cudaVideoCodec> {
	match codec {
		Codec::H264 => Some(cudaVideoCodec::cudaVideoCodec_H264),
		Codec::H265 => Some(cudaVideoCodec::cudaVideoCodec_HEVC),
		Codec::Av1 => Some(cudaVideoCodec::cudaVideoCodec_AV1),
		_ => None,
	}
}

/// Whether [`POOL_SURFACES`] covers every stream of `codec`, so its decoders can be pooled.
fn pools(codec: cudaVideoCodec) -> bool {
	matches!(
		codec,
		cudaVideoCodec::cudaVideoCodec_H264 | cudaVideoCodec::cudaVideoCodec_HEVC
	)
}

/// The mode a decoder is created with, which reconfiguring it cannot change.
fn deinterlace_mode(deinterlace: crate::Deinterlace, interlaced: bool) -> cudaVideoDeinterlaceMode {
	match deinterlace.for_stream(interlaced) {
		crate::Deinterlace::Always => cudaVideoDeinterlaceMode::cudaVideoDeinterlaceMode_Bob,
		_ => cudaVideoDeinterlaceMode::cudaVideoDeinterlaceMode_Weave,
	}
}

/// What a cuvid decoder is created for and keeps when reconfigured.
#[derive(Clone, Copy, PartialEq)]
struct Kind {
	codec: cudaVideoCodec,
	deinterlace: cudaVideoDeinterlaceMode,
}

/// The picture a cuvid decoder is configured for, which reconfiguring it changes.
#[derive(Clone, Copy, PartialEq)]
struct Picture {
	/// The coded size.
	coded: (u32, u32),
	/// The display crop (left, top, right, bottom): the source rect the scaler reads from.
	display_area: (i32, i32, i32, i32),
	/// Output size: cuvid scales to this while writing the output surface.
	target: crate::Size,
}

/// An open cuvid decoder, destroyed as it drops. A [`Pool`](crate::decode::Pool) keeps ones
/// with no stream for the next stream to take.
pub(crate) struct Cuvid {
	api: &'static cuvid::Api,
	/// Held so the context outlives the decoder and can be bound in `Drop`:
	/// destroying the decoder after the last context ref is released segfaults.
	ctx: Arc<CudaContext>,
	handle: CUvideodecoder,
	kind: Kind,
	/// The largest coded picture it was created for.
	max: crate::Size,
}

// SAFETY: a cuvid decoder belongs to its CUDA context, not to a thread; every call on it
// binds that context first.
unsafe impl Send for Cuvid {}

impl Drop for Cuvid {
	fn drop(&mut self) {
		// Drop may run on any thread; destroying needs the context current.
		if self.ctx.bind_to_thread().is_ok() {
			// SAFETY: the handle is valid, its context is alive and current, and no frame is
			// mapped (every map is paired with an unmap before decode returns).
			unsafe { (self.api.destroy_decoder)(self.handle) };
		}
	}
}

impl Cuvid {
	/// Create a decoder for `picture` with room to reconfigure it up to `max`. The CUDA
	/// context must be current.
	fn create(
		api: &'static cuvid::Api,
		ctx: &Arc<CudaContext>,
		kind: Kind,
		picture: Picture,
		max: crate::Size,
		surfaces: c_int,
	) -> Result<Self, Error> {
		let mut info = CUVIDDECODECREATEINFO {
			ulWidth: picture.coded.0 as c_ulong,
			ulHeight: picture.coded.1 as c_ulong,
			ulNumDecodeSurfaces: surfaces as c_ulong,
			CodecType: kind.codec,
			ChromaFormat: cudaVideoChromaFormat::cudaVideoChromaFormat_420,
			ulCreationFlags: cudaVideoCreateFlags::cudaVideoCreate_PreferCUVID as c_ulong,
			bitDepthMinus8: 0,
			ulMaxWidth: max.width as c_ulong,
			ulMaxHeight: max.height as c_ulong,
			OutputFormat: cudaVideoSurfaceFormat::cudaVideoSurfaceFormat_NV12,
			// cuvid reconstructs the field before its built-in scaler runs.
			DeinterlaceMode: kind.deinterlace,
			ulTargetWidth: picture.target.width as c_ulong,
			ulTargetHeight: picture.target.height as c_ulong,
			// Each output surface is copied out and unmapped before the next map,
			// so 2 is plenty (1 in flight + 1 being post-processed).
			ulNumOutputSurfaces: 2,
			..Default::default()
		};
		info.display_area.left = picture.display_area.0 as i16;
		info.display_area.top = picture.display_area.1 as i16;
		info.display_area.right = picture.display_area.2 as i16;
		info.display_area.bottom = picture.display_area.3 as i16;
		info.target_rect.right = picture.target.width as i16;
		info.target_rect.bottom = picture.target.height as i16;

		let mut handle: CUvideodecoder = ptr::null_mut();
		// SAFETY: info is fully initialized and the CUDA context is current.
		let result = unsafe { (api.create_decoder)(&mut handle, &mut info) };
		check("cuvidCreateDecoder", result)?;
		Ok(Self {
			api,
			ctx: ctx.clone(),
			handle,
			kind,
			max,
		})
	}

	/// Whether [`Self::reconfigure`] can turn it into a decoder of this kind for `coded`
	/// pictures on device `ordinal`.
	fn fits(&self, kind: Kind, ordinal: usize, coded: (u32, u32)) -> bool {
		self.kind == kind && self.ctx.ordinal() == ordinal && holds(self.max, coded)
	}

	/// Configure a pooled decoder for another `picture`. The CUDA context must be current.
	fn reconfigure(&mut self, picture: Picture) -> Result<(), Error> {
		let reconfigure =
			reconfigure_fn().ok_or_else(|| codec_err("the driver has no cuvidReconfigureDecoder".into()))?;
		let mut info = CUVIDRECONFIGUREDECODERINFO {
			ulWidth: picture.coded.0,
			ulHeight: picture.coded.1,
			ulTargetWidth: picture.target.width,
			ulTargetHeight: picture.target.height,
			ulNumDecodeSurfaces: POOL_SURFACES as c_uint,
			..Default::default()
		};
		info.display_area.left = picture.display_area.0 as i16;
		info.display_area.top = picture.display_area.1 as i16;
		info.display_area.right = picture.display_area.2 as i16;
		info.display_area.bottom = picture.display_area.3 as i16;
		info.target_rect.right = picture.target.width as i16;
		info.target_rect.bottom = picture.target.height as i16;
		// SAFETY: the handle is a valid decoder with no frame mapped, `fits` checked it has
		// room for the picture, and its context is current.
		let result = unsafe { reconfigure(self.handle, &mut info) };
		check("cuvidReconfigureDecoder", result)
	}
}

/// Whether a decoder created for pictures up to `max` has room for `coded` ones.
fn holds(max: crate::Size, coded: (u32, u32)) -> bool {
	coded.0 <= max.width && coded.1 <= max.height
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

/// One idle decoder a stream of `codec` opened with `config` could take, with room for
/// pictures up to `max`, or `None` when no such stream would take one here: the codec does
/// not pool, the device is not NVIDIA's, or this host has no NVIDIA driver.
pub(crate) fn prewarm(codec: Codec, config: &super::Config, max: crate::Size) -> Result<Option<Cuvid>, Error> {
	let Some(codec) = cuda_codec(codec).filter(|codec| pools(*codec)) else {
		return Ok(None);
	};
	// As backend selection does, which passes over NVDEC for a device of another kind.
	if !config.device.takes(crate::device::Drives::Nvidia)? {
		return Ok(None);
	}
	if !driver_libs_present() || reconfigure_fn().is_none() {
		return Ok(None);
	}
	let api = cuvid::Api::get().map_err(|e| codec_err(format!("NVDEC unavailable: {e}")))?;
	let ordinal = cuda::ordinal(&config.device)?.unwrap_or(0);
	let ctx = CudaContext::new(ordinal).map_err(|e| codec_err(format!("CUDA init: {e:?}")))?;
	ctx.bind_to_thread()
		.map_err(|e| codec_err(format!("CUDA bind: {e:?}")))?;
	check_caps(api, codec, ordinal, Coded::Exact(max.width, max.height))?;
	let kind = Kind {
		codec,
		// An interlaced stream under `Auto` needs another mode, which only its header tells.
		deinterlace: deinterlace_mode(config.deinterlace, false),
	};
	let picture = Picture {
		coded: (max.width, max.height),
		display_area: (0, 0, max.width as i32, max.height as i32),
		target: max,
	};
	Cuvid::create(api, &ctx, kind, picture, max, POOL_SURFACES).map(Some)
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
	/// Where decoders come from and go back to, when the config names a pool.
	pool: Option<crate::decode::Pool>,
	deinterlace: crate::Deinterlace,
	decoder: Option<Decoder>,
	/// Pictures the display callback queued, in presentation order. Drained
	/// (mapped and copied out) after each parse call.
	ready: Vec<CUVIDPARSERDISPINFO>,
	/// First error hit inside a callback; callbacks can only return an int, so
	/// the error is surfaced by `decode` after the parse call.
	error: Option<Error>,
}

/// The decoder a stream holds, and the picture it is configured for.
struct Decoder {
	cuvid: Cuvid,
	picture: Picture,
	/// Decode surfaces it was created with; the parser may index any of the
	/// count it reports, so a larger requirement needs a new decoder.
	surfaces: c_int,
	/// The buffers pictures are copied out into, recycled as their frames drop.
	frames: cuda::Frames,
	/// The pool it goes back to when it closes, if it was created at the pool's size and
	/// has not failed.
	pool: Option<crate::decode::Pool>,
}

impl State {
	/// Let go of the open decoder: back to its pool, or destroyed.
	fn close(&mut self) {
		if let Some(Decoder {
			cuvid,
			pool: Some(pool),
			..
		}) = self.decoder.take()
		{
			pool.give(cuvid);
		}
	}
}

impl Drop for State {
	fn drop(&mut self) {
		self.close();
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

		let cuda_codec =
			cuda_codec(codec).ok_or_else(|| codec_err(format!("NVDEC {} decode is not wired", codec.label())))?;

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
			submitted: Submitted::default(),
			ready: VecDeque::new(),
		})
	}

	/// Submit one parser packet and queue a copy of every picture its display
	/// callback made ready before returning.
	fn parse(&mut self, packet: &mut CUVIDSOURCEDATAPACKET) -> Result<(), Error> {
		let parsed = self.submit(packet);
		// A decoder that failed is destroyed as it closes, never handed to another stream.
		if parsed.is_err()
			&& let Some(decoder) = &mut self.state.decoder
		{
			decoder.pool = None;
		}
		parsed
	}

	fn submit(&mut self, packet: &mut CUVIDSOURCEDATAPACKET) -> Result<(), Error> {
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
		let picture = Picture {
			coded: (format.coded_width, format.coded_height),
			display_area: (
				format.display_area.left,
				format.display_area.top,
				format.display_area.right,
				format.display_area.bottom,
			),
			target: self.resize.unwrap_or(display),
		};
		let kind = Kind {
			codec: format.codec,
			deinterlace: deinterlace_mode(self.deinterlace, format.progressive_sequence == 0),
		};
		let surfaces = c_int::from(format.min_num_decode_surfaces.max(1));

		// A repeated sequence header with unchanged geometry (common at every
		// keyframe) keeps the existing decoder. The display crop matters even at
		// the same coded and target sizes: it selects the source rect the scaler
		// reads from.
		if let Some(decoder) = &self.decoder
			&& decoder.picture == picture
			&& decoder.cuvid.kind == kind
			&& decoder.surfaces >= surfaces
		{
			// The parser indexes up to this count, so report what was allocated.
			return Ok(decoder.surfaces);
		}
		self.close();

		let ordinal = self.ctx.ordinal();
		let supports = |(width, height)| check_caps(self.api, kind.codec, ordinal, Coded::Exact(width, height));
		supports(picture.coded)?;

		// A pooled decoder is created with room for the pool's largest picture and enough
		// surfaces for any stream, so whichever stream takes it next only reconfigures it.
		// A largest picture past what the device decodes pools nothing: creating at that size
		// would fail streams the device does decode.
		let pool = self
			.pool
			.as_ref()
			.filter(|pool| {
				let max = pool.config().max_picture;
				pools(kind.codec)
					&& surfaces <= POOL_SURFACES
					&& holds(max, picture.coded)
					&& supports((max.width, max.height)).is_ok()
			})
			.cloned();
		let (max, surfaces) = match &pool {
			Some(pool) => (pool.config().max_picture, POOL_SURFACES),
			None => (crate::Size::new(picture.coded.0, picture.coded.1), surfaces),
		};
		let idle = pool
			.as_ref()
			.and_then(|pool| pool.take(|idle| idle.fits(kind, ordinal, picture.coded)))
			.and_then(|mut idle| match idle.reconfigure(picture) {
				Ok(()) => Some(idle),
				Err(err) => {
					tracing::warn!(decoder = NAME, %err, "could not reconfigure a pooled decoder");
					None
				}
			});
		let reused = idle.is_some();
		let cuvid = match idle {
			Some(idle) => idle,
			None => Cuvid::create(self.api, &self.ctx, kind, picture, max, surfaces)?,
		};

		tracing::debug!(
			decoder = NAME,
			coded_width = format.coded_width,
			coded_height = format.coded_height,
			width = picture.target.width,
			height = picture.target.height,
			reused,
			"cuvid decoder ready"
		);
		self.decoder = Some(Decoder {
			cuvid,
			picture,
			surfaces,
			frames: cuda::Frames::new(&self.ctx),
			pool,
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
				decoder.cuvid.handle,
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
			let frame = decoder.frames.alloc(decoder.picture.target, pitch)?;
			let len = pitch as usize * decoder.picture.target.height as usize * 3 / 2;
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
		unsafe { (self.api.unmap_video_frame)(decoder.cuvid.handle, dev_ptr) };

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
	let result = unsafe { (state.api.decode_picture)(decoder.cuvid.handle, pic) };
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
