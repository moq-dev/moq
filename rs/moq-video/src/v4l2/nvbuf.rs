//! A Jetson's frames in NVMM, through NVIDIA's `NvBufSurface` libraries.
//!
//! The Jetson decoder writes NV12 in the hardware's block-linear tiling, which the CPU cannot
//! read as rows. `libnvbufsurftransform` has the VIC engine copy such a surface into a
//! pitch-linear one from a [`Pool`], and `libnvbufsurface` maps that one into the process. The
//! same engine scales one pooled surface into another and copies one into an encoder's buffer,
//! so a transcode's frames never pass through the CPU. A codec buffer reaches the library as
//! the DMA-BUF descriptor `VIDIOC_EXPBUF` returned for it, which `NvBufSurfaceFromFd` resolves
//! to the surface `libnvv4l2` allocated behind it.
//!
//! Both libraries are loaded at runtime, as `libnvv4l2` is, so a build carries no `NEEDED` on
//! either and behaves as before wherever they are absent. The structs below mirror
//! `nvbufsurface.h` and `nvbufsurftransform.h` from the JetPack 7 (L4T r39.2) Multimedia API;
//! the assertions after each pin the sizes and offsets a compiler on an Orin reported for them.
//! JetPack 6 (r36.4) declares every field read here at the same offset; some of its structs end
//! sooner, so the padding JetPack 7 added reaches that library only as zeros it never reads.

use std::cell::Cell;
use std::ffi::{c_int, c_uint, c_void};
use std::io;
#[cfg(target_pointer_width = "64")]
use std::mem::{offset_of, size_of};
use std::os::fd::{BorrowedFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use crate::Size;
use crate::frame::Cache;

/// The surface library, with no version suffix and then with the one JetPack ships.
const SURFACE: [&str; 2] = ["libnvbufsurface.so", "libnvbufsurface.so.1.0.0"];
/// The transform library, named the same way.
const TRANSFORM: [&str; 2] = ["libnvbufsurftransform.so", "libnvbufsurftransform.so.1.0.0"];

/// `NVBUF_MAX_PLANES`.
const MAX_PLANES: usize = 4;
/// `STRUCTURE_PADDING`, the reserved pointers trailing most structs.
const PADDING: usize = 4;

/// `NVBUF_COLOR_FORMAT_NV12`, limited-range BT.601 semi-planar 4:2:0.
const COLOR_FORMAT_NV12: c_int = 6;
/// `NVBUF_COLOR_FORMAT_NV12_ER`, the same in full ("extended") range.
const COLOR_FORMAT_NV12_ER: c_int = 7;
/// `NVBUF_COLOR_FORMAT_NV12_709`, limited-range BT.709.
const COLOR_FORMAT_NV12_709: c_int = 33;
/// `NVBUF_COLOR_FORMAT_NV12_709_ER`, full-range BT.709.
const COLOR_FORMAT_NV12_709_ER: c_int = 34;
/// `NVBUF_COLOR_FORMAT_NV12_2020`, BT.2020.
const COLOR_FORMAT_NV12_2020: c_int = 36;
/// The 8-bit semi-planar 4:2:0 formats a pooled surface takes. They share one layout and differ
/// only in the colorimetry they declare, which `NvBufSurfTransform` converts between when a
/// source and destination disagree.
const NV12_FORMATS: [c_int; 5] = [
	COLOR_FORMAT_NV12,
	COLOR_FORMAT_NV12_ER,
	COLOR_FORMAT_NV12_709,
	COLOR_FORMAT_NV12_709_ER,
	COLOR_FORMAT_NV12_2020,
];

/// The same five at 10 bits: `NVBUF_COLOR_FORMAT_NV12_10LE`, `_10LE_ER`, `_10LE_709`,
/// `_10LE_709_ER` and `_10LE_2020`, in the order of [`NV12_FORMATS`].
const NV12_10_FORMATS: [c_int; 5] = [29, 37, 38, 39, 40];
/// The same five at 12 bits: `NVBUF_COLOR_FORMAT_NV12_12LE`, `_12LE_ER`, `_12LE_709`,
/// `_12LE_709_ER` and `_12LE_2020`.
const NV12_12_FORMATS: [c_int; 5] = [30, 85, 86, 87, 49];

/// The member of [`NV12_FORMATS`] declaring the colorimetry `format` declares, for an NV12
/// format of any depth.
fn eight_bit(format: c_int) -> Option<c_int> {
	[NV12_FORMATS, NV12_10_FORMATS, NV12_12_FORMATS]
		.iter()
		.find_map(|formats| formats.iter().position(|&known| known == format))
		.map(|at| NV12_FORMATS[at])
}

/// `NVBUF_LAYOUT_PITCH`, rows the CPU can read.
const LAYOUT_PITCH: c_int = 0;
/// `NVBUF_MEM_SURFACE_ARRAY`, the Jetson's native memory, which `NvBufSurfaceMap` can map and
/// the VIC can write. The Multimedia API's `00_video_decode` allocates its pitch-linear
/// conversion target as this.
const MEM_SURFACE_ARRAY: c_int = 4;
/// `NvBufSurfaceTag_VIDEO_CONVERT`, the tag `00_video_decode` gives its conversion target.
const TAG_VIDEO_CONVERT: c_int = 0xf01;
/// `NVBUF_MAP_READ`.
const MAP_READ: c_int = 0;
/// `NVBUFSURF_TRANSFORM_CROP_SRC`: read only `src_rect` of the source.
const TRANSFORM_CROP_SRC: u32 = 1;
/// `NVBUFSURF_TRANSFORM_CROP_DST`: write only `dst_rect` of the destination.
const TRANSFORM_CROP_DST: u32 = 1 << 1;
/// `NVBUFSURF_TRANSFORM_FILTER`: use `transform_filter`.
const TRANSFORM_FILTER: u32 = 1 << 2;
/// `NvBufSurfTransform_None`.
const FLIP_NONE: c_int = 0;
/// `NvBufSurfTransformInter_Nearest`, which for an unscaled copy is exact.
const INTER_NEAREST: c_int = 0;
/// `NvBufSurfTransformInter_Default`, the VIC's own choice of filter for scaling.
const INTER_DEFAULT: c_int = 6;
/// `NvBufSurfTransformCompute_Default`, the VIC on a Jetson.
const COMPUTE_DEFAULT: c_int = 0;
/// `NvBufSurfTransformCompute_GPU`.
const COMPUTE_GPU: c_int = 1;
/// The newest L4T major release whose VIC is not exact in an unscaled copy (JetPack 6).
const INEXACT_VIC_RELEASE: u32 = 36;
/// Where L4T records its release, as `# R36 (release), REVISION: 4.3, ...`.
const TEGRA_RELEASE: &str = "/etc/nv_tegra_release";

/// `NvBufSurfacePlaneParams`.
#[repr(C)]
struct PlaneParams {
	num_planes: u32,
	width: [u32; MAX_PLANES],
	height: [u32; MAX_PLANES],
	pitch: [u32; MAX_PLANES],
	offset: [u32; MAX_PLANES],
	psize: [u32; MAX_PLANES],
	bytes_per_pix: [u32; MAX_PLANES],
	_reserved: [*mut c_void; PADDING * MAX_PLANES],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<PlaneParams>() == 232);
	assert!(offset_of!(PlaneParams, height) == 20);
	assert!(offset_of!(PlaneParams, pitch) == 36);
	assert!(offset_of!(PlaneParams, psize) == 68);
	assert!(offset_of!(PlaneParams, _reserved) == 104);
};

/// `NvBufSurfaceMappedAddr`.
#[repr(C)]
struct MappedAddr {
	addr: [*mut c_void; MAX_PLANES],
	egl_image: *mut c_void,
	nvmm_ptr: *mut c_void,
	cuda_ptr: *mut c_void,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<MappedAddr>() == 88);
	assert!(offset_of!(MappedAddr, egl_image) == 32);
	assert!(offset_of!(MappedAddr, _reserved) == 56);
};

/// `NvBufSurfaceParams`, one buffer of a batch.
#[repr(C)]
struct Params {
	width: u32,
	height: u32,
	pitch: u32,
	color_format: c_int,
	layout: c_int,
	buffer_desc: u64,
	data_size: u32,
	data_ptr: *mut c_void,
	plane_params: PlaneParams,
	mapped_addr: MappedAddr,
	paramex: *mut c_void,
	cuda_buffer: *mut c_void,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<Params>() == 416);
	assert!(offset_of!(Params, layout) == 16);
	assert!(offset_of!(Params, buffer_desc) == 24);
	assert!(offset_of!(Params, data_ptr) == 40);
	assert!(offset_of!(Params, plane_params) == 48);
	assert!(offset_of!(Params, mapped_addr) == 280);
	assert!(offset_of!(Params, paramex) == 368);
	assert!(offset_of!(Params, _reserved) == 384);
};

/// `NvBufSurface`, a batch of buffers.
#[repr(C)]
struct Surface {
	gpu_id: u32,
	batch_size: u32,
	num_filled: u32,
	is_contiguous: bool,
	mem_type: c_int,
	surface_list: *mut Params,
	is_imported_buf: bool,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<Surface>() == 72);
	assert!(offset_of!(Surface, num_filled) == 8);
	assert!(offset_of!(Surface, mem_type) == 16);
	assert!(offset_of!(Surface, surface_list) == 24);
	assert!(offset_of!(Surface, _reserved) == 40);
};

/// `NvBufSurfaceCreateParams`.
#[repr(C)]
struct CreateParams {
	gpu_id: u32,
	width: u32,
	height: u32,
	size: u32,
	is_contiguous: bool,
	color_format: c_int,
	layout: c_int,
	mem_type: c_int,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<CreateParams>() == 64);
	assert!(offset_of!(CreateParams, is_contiguous) == 16);
	assert!(offset_of!(CreateParams, color_format) == 20);
	assert!(offset_of!(CreateParams, layout) == 24);
	assert!(offset_of!(CreateParams, mem_type) == 28);
};

/// `NvBufSurfaceChromaSubsamplingParams`.
#[repr(C)]
struct ChromaSubsampling {
	loc_horiz: u8,
	loc_vert: u8,
	_reserved: [u8; 6],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<ChromaSubsampling>() == 8);
};

/// `NvBufSurfaceAllocateParams`, the extended form `00_video_decode` allocates with.
#[repr(C)]
struct AllocateParams {
	params: CreateParams,
	display_scan_format: c_int,
	chroma_subsampling: ChromaSubsampling,
	memtag: c_int,
	disable_pitch_padding: bool,
	_reserved_param: u32,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<AllocateParams>() == 120);
	assert!(offset_of!(AllocateParams, display_scan_format) == 64);
	assert!(offset_of!(AllocateParams, chroma_subsampling) == 68);
	assert!(offset_of!(AllocateParams, memtag) == 76);
	assert!(offset_of!(AllocateParams, disable_pitch_padding) == 80);
	assert!(offset_of!(AllocateParams, _reserved) == 88);
};

/// `NvBufSurfTransformRect`.
#[repr(C)]
struct Rect {
	top: u32,
	left: u32,
	width: u32,
	height: u32,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<Rect>() == 48);
	assert!(offset_of!(Rect, height) == 12);
};

/// `NvBufSurfTransformParams`.
#[repr(C)]
struct TransformParams {
	transform_flag: u32,
	transform_flip: c_int,
	transform_filter: c_int,
	src_rect: *mut Rect,
	dst_rect: *mut Rect,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<TransformParams>() == 64);
	assert!(offset_of!(TransformParams, transform_filter) == 8);
	assert!(offset_of!(TransformParams, src_rect) == 16);
	assert!(offset_of!(TransformParams, dst_rect) == 24);
};

type Allocate = unsafe extern "C" fn(*mut *mut Surface, u32, *mut AllocateParams) -> c_int;
type Destroy = unsafe extern "C" fn(*mut Surface) -> c_int;
type Map = unsafe extern "C" fn(*mut Surface, c_int, c_int, c_int) -> c_int;
type UnMap = unsafe extern "C" fn(*mut Surface, c_int, c_int) -> c_int;
type SyncForCpu = unsafe extern "C" fn(*mut Surface, c_int, c_int) -> c_int;
/// `NvBufSurfTransformConfigParams`. JetPack 6's ends at `cuda_stream`; the library reads no
/// further than that, so the padding JetPack 7 added is only ever extra zeros there.
#[repr(C)]
struct ConfigParams {
	compute_mode: c_int,
	gpu_id: i32,
	cuda_stream: *mut c_void,
	_reserved: [*mut c_void; PADDING],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(size_of::<ConfigParams>() == 48);
	assert!(offset_of!(ConfigParams, cuda_stream) == 8);
};

type FromFd = unsafe extern "C" fn(c_int, *mut *mut c_void) -> c_int;
type Transform = unsafe extern "C" fn(*mut Surface, *mut Surface, *mut TransformParams) -> c_int;
type SetSessionParams = unsafe extern "C" fn(*mut ConfigParams) -> c_int;

/// The entry points of `libnvbufsurface` and `libnvbufsurftransform`, kept alongside the
/// libraries that back them.
pub(crate) struct Lib {
	allocate: Allocate,
	destroy: Destroy,
	map: Map,
	unmap: UnMap,
	sync_for_cpu: SyncForCpu,
	from_fd: FromFd,
	transform: Transform,
	/// Set only where unscaled copies go to the GPU: see [`Lib::choose_engine`].
	set_session: Option<SetSessionParams>,
	_transform_library: libloading::Library,
	_surface_library: libloading::Library,
}

/// The process's surface libraries, loaded on first use, or `None` where either is absent.
/// Only aarch64 looks for them: the structs above are JetPack's aarch64 layouts.
pub(crate) fn lib() -> Option<&'static Lib> {
	static LIB: OnceLock<Option<Lib>> = OnceLock::new();
	if !cfg!(target_arch = "aarch64") {
		return None;
	}
	LIB.get_or_init(|| match Lib::load() {
		Ok(lib) => Some(lib),
		Err(err) => {
			tracing::debug!(%err, "libnvbufsurface not loaded");
			None
		}
	})
	.as_ref()
}

/// Whether CUDA finds the GPU, asked once per process, or why not.
///
/// `NvBufSurfTransform` asks CUDA about the GPU even for a copy the VIC makes, and exits the
/// process where there is none (seen on JetPack 7), as in a container given the codecs without
/// the GPU's nodes. So CUDA is asked first, before any surface is copied.
pub(crate) fn gpu() -> Result<(), &'static str> {
	static GPU: OnceLock<Result<(), String>> = OnceLock::new();
	let found = GPU.get_or_init(|| {
		// SAFETY: loading runs the library's initializers, which `libnvbufsurftransform` runs in
		// this process in any case.
		let cuda = unsafe { libloading::Library::new("libcuda.so.1") }.map_err(|err| err.to_string())?;
		// CUDA starts threads of its own, so it stays loaded.
		let cuda = std::mem::ManuallyDrop::new(cuda);
		type Init = unsafe extern "C" fn(c_uint) -> c_int;
		type GetCount = unsafe extern "C" fn(*mut c_int) -> c_int;
		let mut count = 0;
		// SAFETY: each type is the prototype `cuda.h` declares for the symbol, with `CUresult` as a
		// `c_int`, and the out-pointer is valid for its call.
		unsafe {
			let init = cuda.get::<Init>(b"cuInit\0").map_err(|err| err.to_string())?;
			let devices = cuda
				.get::<GetCount>(b"cuDeviceGetCount\0")
				.map_err(|err| err.to_string())?;
			check("cuInit", init(0)).map_err(|err| err.to_string())?;
			check("cuDeviceGetCount", devices(&mut count)).map_err(|err| err.to_string())?;
		}
		match count {
			0 => Err("CUDA finds no device".to_owned()),
			_ => Ok(()),
		}
	});
	match found {
		Ok(()) => Ok(()),
		Err(err) => Err(err),
	}
}

/// Whether this is an L4T release whose VIC is not exact in an unscaled copy, read from
/// [`TEGRA_RELEASE`]. Anything unreadable is taken as a newer release, which keeps the VIC.
fn copies_on_gpu() -> bool {
	let release = std::fs::read_to_string(TEGRA_RELEASE).ok().and_then(|text| {
		let rest = text.strip_prefix("# R")?;
		rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse::<u32>().ok()
	});
	matches!(release, Some(major) if major <= INEXACT_VIC_RELEASE)
}

/// Open the first of `names` that loads.
fn open(names: [&str; 2]) -> Result<libloading::Library, libloading::Error> {
	// SAFETY: loading runs the library's initializers, which for NVIDIA's surface libraries
	// only register their allocators; nothing else in the process depends on their order.
	unsafe { libloading::Library::new(names[0]) }.or_else(|_| unsafe { libloading::Library::new(names[1]) })
}

impl Lib {
	fn load() -> Result<Self, libloading::Error> {
		// The transform library links the surface library, so load that one first.
		let surface = open(SURFACE)?;
		let transform = open(TRANSFORM)?;
		// SAFETY: each type is the prototype `nvbufsurface.h` and `nvbufsurftransform.h` declare
		// for the symbol, with C enums as `c_int` and the structs mirrored above.
		unsafe {
			Ok(Self {
				allocate: *surface.get::<Allocate>(b"NvBufSurfaceAllocate\0")?,
				destroy: *surface.get::<Destroy>(b"NvBufSurfaceDestroy\0")?,
				map: *surface.get::<Map>(b"NvBufSurfaceMap\0")?,
				unmap: *surface.get::<UnMap>(b"NvBufSurfaceUnMap\0")?,
				sync_for_cpu: *surface.get::<SyncForCpu>(b"NvBufSurfaceSyncForCpu\0")?,
				from_fd: *surface.get::<FromFd>(b"NvBufSurfaceFromFd\0")?,
				transform: *transform.get::<Transform>(b"NvBufSurfTransform\0")?,
				set_session: match copies_on_gpu() {
					true => transform
						.get::<SetSessionParams>(b"NvBufSurfTransformSetSessionParams\0")
						.ok()
						.map(|f| *f),
					false => None,
				},
				_transform_library: transform,
				_surface_library: surface,
			})
		}
	}

	/// The colour format a pooled surface copied out of the surface behind `fd` takes: the
	/// source's own, so that the copy moves the samples unchanged.
	///
	/// `libnvv4l2` tags a decoder's buffers with the colorimetry it read from the stream, and
	/// `00_video_decode` (`video_decode_main.cpp`, `query_and_set_capture`) allocates its
	/// pitch-linear target in the matching format for the same reason. A 10- or 12-bit source
	/// takes the 8-bit format of the same colorimetry, so the copy only drops the extra bits.
	/// Anything else keeps the plain NV12 the pool always used, converted to on the way.
	pub(crate) fn pooled_format(&self, fd: c_int) -> io::Result<c_int> {
		let format = color_format(self.surface_of(fd)?);
		Ok(match eight_bit(format) {
			Some(format) => format,
			None => {
				tracing::debug!(format, "a Jetson surface outside the NV12 formats; pooling it as NV12");
				COLOR_FORMAT_NV12
			}
		})
	}

	/// The surface the library registered behind `fd`.
	fn surface_of(&self, fd: c_int) -> io::Result<*mut Surface> {
		let mut surface = ptr::null_mut();
		// SAFETY: an out-pointer valid for the call; an unknown descriptor is an error, not UB.
		check("NvBufSurfaceFromFd", unsafe { (self.from_fd)(fd, &mut surface) })?;
		match surface.is_null() {
			true => Err(io::Error::other("NvBufSurfaceFromFd returned no surface")),
			false => Ok(surface.cast()),
		}
	}

	/// Point this thread's transforms at the engine for a copy that is `unscaled` or not.
	///
	/// The VIC, except for an unscaled copy on JetPack 6: there it rounds the chroma of a
	/// block-linear surface it copies to pitch-linear (luma exact, chroma a mean of 1 to 3.5 off
	/// the reference decode on R36.4.3, whatever the filter or flags), so a decoded picture would
	/// not be the one in the stream. Its GPU path is exact, as JetPack 7's VIC is. The library
	/// keeps the engine per thread, so the last choice made on each is remembered to skip the
	/// call when it has not changed.
	fn choose_engine(&self, unscaled: bool) {
		let Some(set_session) = self.set_session else {
			return;
		};
		thread_local! {
			static ENGINE: Cell<Option<c_int>> = const { Cell::new(None) };
		}
		let mode = match unscaled {
			true => COMPUTE_GPU,
			false => COMPUTE_DEFAULT,
		};
		if ENGINE.get() == Some(mode) {
			return;
		}
		let mut config = ConfigParams {
			compute_mode: mode,
			gpu_id: 0,
			cuda_stream: ptr::null_mut(),
			_reserved: [ptr::null_mut(); PADDING],
		};
		// SAFETY: a whole `NvBufSurfTransformConfigParams`, read during the call.
		match check("NvBufSurfTransformSetSessionParams", unsafe {
			set_session(&mut config)
		}) {
			Ok(()) => ENGINE.set(Some(mode)),
			// The copy still happens on whichever engine the thread had, a little off in chroma
			// at worst, which is better than no picture.
			Err(err) => tracing::warn!(%err, mode, "could not choose the NvBufSurfTransform engine"),
		}
	}

	/// Have the VIC copy `src` of `source` onto `dst` of `target`, scaling if they differ in size.
	fn transform(
		&self,
		source: *mut Surface,
		src: super::Rect,
		target: *mut Surface,
		dst: super::Rect,
	) -> io::Result<()> {
		if src.size.width == 0 || src.size.height == 0 {
			return Err(io::Error::other("NvBufSurfTransform given an empty source"));
		}
		let rect = |at: super::Rect| Rect {
			top: at.top,
			left: at.left,
			width: at.size.width,
			height: at.size.height,
			_reserved: [ptr::null_mut(); PADDING],
		};
		let (mut src_rect, mut dst_rect) = (rect(src), rect(dst));
		self.choose_engine(src.size == dst.size);
		let mut params = TransformParams {
			transform_flag: TRANSFORM_FILTER | TRANSFORM_CROP_SRC | TRANSFORM_CROP_DST,
			transform_flip: FLIP_NONE,
			transform_filter: match src.size == dst.size {
				true => INTER_NEAREST,
				false => INTER_DEFAULT,
			},
			src_rect: &mut src_rect,
			dst_rect: &mut dst_rect,
			_reserved: [ptr::null_mut(); PADDING],
		};
		// SAFETY: two live surfaces and a whole `NvBufSurfTransformParams` whose rects outlive the
		// call, which returns once the VIC has finished writing the destination.
		check("NvBufSurfTransform", unsafe {
			(self.transform)(source, target, &mut params)
		})
	}

	/// Allocate one surface of `size` in `layout` and the NV12 colour `format`, as `00_video_decode`
	/// does.
	fn allocate(&self, size: Size, layout: c_int, format: c_int) -> io::Result<*mut Surface> {
		let mut params = AllocateParams {
			params: CreateParams {
				gpu_id: 0,
				width: size.width,
				height: size.height,
				size: 0,
				is_contiguous: false,
				color_format: format,
				layout,
				mem_type: MEM_SURFACE_ARRAY,
				_reserved: [ptr::null_mut(); PADDING],
			},
			display_scan_format: 0,
			chroma_subsampling: ChromaSubsampling {
				loc_horiz: 0,
				loc_vert: 0,
				_reserved: [0; 6],
			},
			memtag: TAG_VIDEO_CONVERT,
			disable_pitch_padding: false,
			_reserved_param: 0,
			_reserved: [ptr::null_mut(); PADDING],
		};
		let mut surface = ptr::null_mut();
		// SAFETY: `params` is a whole, zero-reserved `NvBufSurfaceAllocateParams` and `surface` an
		// out-pointer, both valid for the call.
		check("NvBufSurfaceAllocate", unsafe {
			(self.allocate)(&mut surface, 1, &mut params)
		})?;
		if surface.is_null() {
			return Err(io::Error::other("NvBufSurfaceAllocate returned no surface"));
		}
		// SAFETY: a batch of one the library just allocated, which only this caller holds.
		// `00_video_decode` marks its one buffer filled the same way; the transform and the
		// sync act only on filled buffers.
		unsafe { (*surface).num_filled = 1 };
		Ok(surface)
	}
}

/// The colour format of `surface`'s first buffer.
fn color_format(surface: *mut Surface) -> c_int {
	// SAFETY: a live surface the library allocated or registered, whose first buffer it filled in.
	unsafe { (*(*surface).surface_list).color_format }
}

/// Turn a library status into a result naming the call that failed.
fn check(call: &str, status: c_int) -> io::Result<()> {
	match status {
		0 => Ok(()),
		status => Err(io::Error::other(format!("{call} failed ({status})"))),
	}
}

/// Where one mapped plane of a pooled surface lies.
#[derive(Clone, Copy)]
struct Plane {
	ptr: *const u8,
	len: usize,
	stride: usize,
	offset: u32,
}

/// A surface pointer, which the pool moves between threads.
struct Owned(*mut Surface);

// SAFETY: the surface library keeps no tie between a `NVBUF_MEM_SURFACE_ARRAY` surface and the
// thread that allocated or mapped it, so one may be used and freed from whichever thread holds it.
unsafe impl Send for Owned {}

/// Surfaces a pool keeps for reuse once their frames are dropped: a decoder's worth of pictures
/// in flight, beyond which a returned surface is freed instead.
const IDLE_LIMIT: usize = 8;

/// Sizes a pool keeps scaled surfaces for, the count the other platforms' scalers keep: enough
/// for a large rendition ladder, without retaining every size a resized window went through.
const SCALED_LIMIT: usize = 16;

/// Pitch-linear NV12 surfaces of one size and colour format, which the VIC copies Jetson pictures
/// into: decoded frames out of the decoder's block-linear buffers, and scaled frames out of other
/// surfaces. The format is the source's (see [`Lib::pooled_format`]), so neither copy converts
/// colour.
///
/// Each surface is mapped for reading once, when allocated, so a frame read back on the CPU pays
/// a cache sync rather than a map.
pub(crate) struct Pool {
	lib: &'static Lib,
	size: Size,
	format: c_int,
	idle: Mutex<Vec<Owned>>,
	/// Pools of this one's surfaces scaled to other sizes, freed with it when its stream ends.
	scaled: Mutex<Cache<Size, Arc<Pool>>>,
}

impl Pool {
	pub(crate) fn new(lib: &'static Lib, size: Size, format: c_int) -> Arc<Self> {
		Arc::new(Self {
			lib,
			size,
			format,
			idle: Mutex::new(Vec::new()),
			scaled: Mutex::new(Cache::new(SCALED_LIMIT)),
		})
	}

	/// The pool for this one's surfaces scaled to `size`, in the same colour format, so the VIC
	/// scales the samples without converting them.
	fn scaled(&self, size: Size) -> Arc<Pool> {
		let mut scaled = self.scaled.lock().unwrap_or_else(|poison| poison.into_inner());
		let Ok(pool) = scaled.get_or_insert_with(size, || {
			Ok::<_, std::convert::Infallible>(Pool::new(self.lib, size, self.format))
		});
		let pool = pool.lock().unwrap_or_else(|poison| poison.into_inner());
		pool.clone()
	}

	/// The colour format of every surface the pool hands out.
	pub(crate) fn format(&self) -> c_int {
		self.format
	}

	/// A surface no frame holds, reused or newly allocated.
	pub(crate) fn take(self: &Arc<Self>) -> io::Result<Nvmm> {
		let reused = self.idle.lock().unwrap_or_else(|poison| poison.into_inner()).pop();
		let surface = match reused {
			Some(Owned(surface)) => surface,
			None => self.allocate()?,
		};
		// SAFETY: a surface this pool allocated and mapped, checked when it was.
		let planes = unsafe { planes(surface, self.size) };
		match planes {
			Ok((y, uv)) => Ok(Nvmm {
				pool: self.clone(),
				surface,
				y,
				uv,
				cpu: Mutex::new(()),
			}),
			Err(err) => {
				self.free(surface);
				Err(err)
			}
		}
	}

	fn allocate(&self) -> io::Result<*mut Surface> {
		let surface = self.lib.allocate(self.size, LAYOUT_PITCH, self.format)?;
		// SAFETY: a surface this library allocated, with one buffer; -1 maps every plane.
		if let Err(err) = check("NvBufSurfaceMap", unsafe { (self.lib.map)(surface, 0, -1, MAP_READ) }) {
			// SAFETY: the surface was allocated above, is unmapped, and nothing else holds it.
			unsafe { (self.lib.destroy)(surface) };
			return Err(err);
		}
		Ok(surface)
	}

	/// Unmap and free a surface no frame holds.
	fn free(&self, surface: *mut Surface) {
		// SAFETY: a surface this pool allocated and mapped, which nothing holds any more. An unmap
		// that fails still frees the surface.
		unsafe {
			(self.lib.unmap)(surface, 0, -1);
			(self.lib.destroy)(surface);
		}
	}
}

impl Drop for Pool {
	fn drop(&mut self) {
		let idle = std::mem::take(self.idle.get_mut().unwrap_or_else(|poison| poison.into_inner()));
		for Owned(surface) in idle {
			self.free(surface);
		}
	}
}

/// Read the mapped planes of a pooled surface of `size`.
///
/// # Safety
///
/// `surface` must be one a [`Pool`] allocated and mapped, and still live.
unsafe fn planes(surface: *mut Surface, size: Size) -> io::Result<(Plane, Plane)> {
	// SAFETY: the library filled in the surface's one buffer when allocating and mapping it.
	let params = unsafe { &*(*surface).surface_list };
	let planes = &params.plane_params;
	if planes.num_planes != 2 {
		return Err(io::Error::other(format!(
			"NvBufSurfaceAllocate gave NV12 {} planes",
			planes.num_planes
		)));
	}
	let plane = |index: usize, rows: u32| -> io::Result<Plane> {
		let stride = planes.pitch[index] as usize;
		let height = planes.height[index];
		let ptr = params.mapped_addr.addr[index] as *const u8;
		let len = stride * height as usize;
		let row = planes.width[index] as usize * planes.bytes_per_pix[index] as usize;
		if ptr.is_null() || height < rows || stride < row || len > planes.psize[index] as usize {
			return Err(io::Error::other(format!(
				"NvBufSurfaceMap gave plane {index} unusable: {stride} x {height} in {} bytes",
				planes.psize[index]
			)));
		}
		Ok(Plane {
			ptr,
			len,
			stride,
			offset: planes.offset[index],
		})
	};
	Ok((plane(0, size.height)?, plane(1, size.height.div_ceil(2))?))
}

/// One pitch-linear NV12 surface out of a [`Pool`], back in the pool once dropped.
///
/// This is NVMM: memory the VIC, the encoder, and the CPU (through the mapping) all reach,
/// so a frame in it goes from decode through scaling to encode without a copy on the CPU.
pub(crate) struct Nvmm {
	pool: Arc<Pool>,
	surface: *mut Surface,
	y: Plane,
	uv: Plane,
	/// Held across a cache sync and the read after it, so two readers cannot interleave them.
	cpu: Mutex<()>,
}

// SAFETY: the surface belongs to this value alone until it drops (see `Owned`), the VIC writes it
// only through `&mut self` or before the value is shared, and CPU reads are serialised by `cpu`.
unsafe impl Send for Nvmm {}
// SAFETY: as above; every `&self` method only reads the surface.
unsafe impl Sync for Nvmm {}

impl Nvmm {
	/// The surface's size, which is its pool's.
	pub(crate) fn size(&self) -> Size {
		self.pool.size
	}

	/// An unwritten surface of `size` to scale this one into, in this one's colour format.
	pub(crate) fn take_scaled(&self, size: Size) -> io::Result<Nvmm> {
		self.pool.scaled(size).take()
	}

	/// The surface's colour format, which is its pool's.
	pub(crate) fn format(&self) -> c_int {
		self.pool.format
	}

	/// The byte offset and row stride of the luma and then the chroma plane within the
	/// surface's one DMA-BUF.
	pub(crate) fn planes(&self) -> [(u32, u32); 2] {
		[
			(self.y.offset, self.y.stride as u32),
			(self.uv.offset, self.uv.stride as u32),
		]
	}

	/// A descriptor of the surface's DMA-BUF that the caller owns.
	///
	/// A duplicate, which `NvBufSurfaceFromFd` does not resolve: the library looks surfaces up
	/// by the number it registered. Consumers on the Jetson take the surface itself instead.
	pub(crate) fn export(&self) -> io::Result<OwnedFd> {
		// SAFETY: the surface is live while `self` is, and its descriptor with it.
		let fd = unsafe { (*(*self.surface).surface_list).buffer_desc } as RawFd;
		// SAFETY: borrowed only to duplicate it; the surface keeps the original open.
		unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
	}

	/// Copy `src` of the surface behind `fd`, such as a decoder buffer's `VIDIOC_EXPBUF`
	/// descriptor, onto the whole of this surface, scaling if the sizes differ.
	pub(crate) fn fill_from_fd(&mut self, fd: c_int, src: super::Rect) -> io::Result<()> {
		let source = self.pool.lib.surface_of(fd)?;
		// SAFETY: the library's own record for a live surface, which it keeps while the buffer
		// behind the descriptor exists; only its first buffer's size is read.
		let (width, height) = unsafe {
			let params = &*(*source).surface_list;
			(params.width, params.height)
		};
		// The source's own size can fall short of the rectangle: on r39 a decoder's surface
		// reports the visible size (1920x1080) while its V4L2 format reports the coded one
		// (1920x1088). Read only what it holds.
		let src = super::Rect {
			left: src.left,
			top: src.top,
			size: Size::new(
				src.size.width.min(width.saturating_sub(src.left)),
				src.size.height.min(height.saturating_sub(src.top)),
			),
		};
		self.pool
			.lib
			.transform(source, src, self.surface, super::Rect::whole(self.size()))
	}

	/// Copy the whole of `source` onto the whole of this surface, scaling if the sizes differ.
	pub(crate) fn fill_from(&mut self, source: &Nvmm) -> io::Result<()> {
		self.pool.lib.transform(
			source.surface,
			super::Rect::whole(source.size()),
			self.surface,
			super::Rect::whole(self.size()),
		)
	}

	/// Copy the whole of this surface onto the top left of the surface behind `fd`, such as an
	/// encoder buffer's `VIDIOC_EXPBUF` descriptor, if that surface has this one's colour format.
	///
	/// Returns `false`, copying nothing, when it has another: the VIC would convert the samples
	/// between the two colorimetries, while the frame's [`Color`](crate::Color) describes them as
	/// they are. `libnvv4l2` formats an encoder's buffers from the colorspace it was configured
	/// with, as `01_video_encode` (`video_encode_main.cpp`) chooses its own buffers' format.
	pub(crate) fn copy_to_fd(&self, fd: c_int) -> io::Result<bool> {
		let target = self.pool.lib.surface_of(fd)?;
		if color_format(target) != self.format() {
			return Ok(false);
		}
		let whole = super::Rect::whole(self.size());
		self.pool.lib.transform(self.surface, whole, target, whole)?;
		Ok(true)
	}

	/// Run `read` on CPU views of the surface's planes, after the VIC's writes are visible.
	pub(crate) fn read<R>(&self, read: impl FnOnce(Pitch<'_>) -> R) -> io::Result<R> {
		let _cpu = self.cpu.lock().unwrap_or_else(|poison| poison.into_inner());
		// SAFETY: a mapped surface of this pool; -1 syncs every plane of its one buffer.
		check("NvBufSurfaceSyncForCpu", unsafe {
			(self.pool.lib.sync_for_cpu)(self.surface, 0, -1)
		})?;
		// SAFETY: each plane is mapped for reading at `ptr` for `len` bytes while the surface
		// lives, checked against the library's plane size when taken, and nothing writes it
		// while it is shared.
		let (y, uv) = unsafe {
			(
				std::slice::from_raw_parts(self.y.ptr, self.y.len),
				std::slice::from_raw_parts(self.uv.ptr, self.uv.len),
			)
		};
		Ok(read(Pitch {
			y,
			y_stride: self.y.stride,
			uv,
			uv_stride: self.uv.stride,
		}))
	}
}

impl Drop for Nvmm {
	fn drop(&mut self) {
		let mut idle = self.pool.idle.lock().unwrap_or_else(|poison| poison.into_inner());
		if idle.len() < IDLE_LIMIT {
			idle.push(Owned(self.surface));
		} else {
			drop(idle);
			self.pool.free(self.surface);
		}
	}
}

/// A surface's planes: luma, then interleaved chroma at half the height.
///
/// Each plane is `stride` bytes a row for its whole allocated height, which may run past the
/// surface's size.
pub(crate) struct Pitch<'a> {
	pub y: &'a [u8],
	pub y_stride: usize,
	pub uv: &'a [u8],
	pub uv_stride: usize,
}

#[cfg(test)]
mod tests {
	use super::*;

	/// On a Jetson with the libraries, a block-linear surface converts to a pitch-linear one
	/// whose planes cover the frame; elsewhere the libraries are absent and nothing runs.
	#[test]
	fn a_block_linear_surface_converts() {
		let Some(lib) = lib() else {
			return;
		};
		let size = Size::new(320, 240);
		let source = lib
			.allocate(Size::new(320, 256), 1, COLOR_FORMAT_NV12_709_ER)
			.expect("block-linear surface");
		// SAFETY: the surface just allocated, whose one buffer's descriptor the library registered.
		let fd = unsafe { (*(*source).surface_list).buffer_desc } as c_int;
		let format = lib.pooled_format(fd).expect("the source's format");
		assert_eq!(
			format, COLOR_FORMAT_NV12_709_ER,
			"a pooled copy would convert the source"
		);
		let pool = Pool::new(lib, size, format);
		let mut target = pool.take().expect("pooled surface");
		target
			.fill_from_fd(fd, super::super::Rect::whole(size))
			.expect("convert");
		let (y_stride, uv_stride) = target
			.read(|pitch| {
				assert!(pitch.y.len() >= pitch.y_stride * 240 && pitch.uv.len() >= pitch.uv_stride * 120);
				(pitch.y_stride, pitch.uv_stride)
			})
			.expect("read");
		assert!(y_stride >= 320 && uv_stride >= 320);
		drop(target);
		drop(pool);
		// SAFETY: the source is unmapped and nothing else holds it.
		unsafe { (lib.destroy)(source) };
	}
}
