//! Reading a Jetson decoder's frames on the CPU through NVIDIA's `NvBufSurface` libraries.
//!
//! The Jetson decoder writes NV12 in the hardware's block-linear tiling, which the CPU cannot
//! read as rows. `libnvbufsurftransform` has the VIC engine copy such a surface into a
//! pitch-linear one, and `libnvbufsurface` maps that one into the process. A decoder capture
//! buffer reaches the library as the DMA-BUF descriptor `VIDIOC_EXPBUF` returned for it, which
//! `NvBufSurfaceFromFd` resolves to the surface `libnvv4l2` allocated behind it.
//!
//! Both libraries are loaded at runtime, as `libnvv4l2` is, so a build carries no `NEEDED` on
//! either and behaves as before wherever they are absent. The structs below mirror
//! `nvbufsurface.h` and `nvbufsurftransform.h` from the JetPack 7 (L4T r39.2) Multimedia API;
//! the assertions after each pin the sizes and offsets a compiler on an Orin reported for them.

use std::ffi::{c_int, c_void};
use std::io;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::sync::OnceLock;

use crate::Size;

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

const _: () = assert!(size_of::<PlaneParams>() == 232);
const _: () = assert!(offset_of!(PlaneParams, height) == 20);
const _: () = assert!(offset_of!(PlaneParams, pitch) == 36);
const _: () = assert!(offset_of!(PlaneParams, psize) == 68);
const _: () = assert!(offset_of!(PlaneParams, _reserved) == 104);

/// `NvBufSurfaceMappedAddr`.
#[repr(C)]
struct MappedAddr {
	addr: [*mut c_void; MAX_PLANES],
	egl_image: *mut c_void,
	nvmm_ptr: *mut c_void,
	cuda_ptr: *mut c_void,
	_reserved: [*mut c_void; PADDING],
}

const _: () = assert!(size_of::<MappedAddr>() == 88);
const _: () = assert!(offset_of!(MappedAddr, egl_image) == 32);
const _: () = assert!(offset_of!(MappedAddr, _reserved) == 56);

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

const _: () = assert!(size_of::<Params>() == 416);
const _: () = assert!(offset_of!(Params, layout) == 16);
const _: () = assert!(offset_of!(Params, buffer_desc) == 24);
const _: () = assert!(offset_of!(Params, data_ptr) == 40);
const _: () = assert!(offset_of!(Params, plane_params) == 48);
const _: () = assert!(offset_of!(Params, mapped_addr) == 280);
const _: () = assert!(offset_of!(Params, paramex) == 368);
const _: () = assert!(offset_of!(Params, _reserved) == 384);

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

const _: () = assert!(size_of::<Surface>() == 72);
const _: () = assert!(offset_of!(Surface, num_filled) == 8);
const _: () = assert!(offset_of!(Surface, mem_type) == 16);
const _: () = assert!(offset_of!(Surface, surface_list) == 24);
const _: () = assert!(offset_of!(Surface, _reserved) == 40);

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

const _: () = assert!(size_of::<CreateParams>() == 64);
const _: () = assert!(offset_of!(CreateParams, is_contiguous) == 16);
const _: () = assert!(offset_of!(CreateParams, color_format) == 20);
const _: () = assert!(offset_of!(CreateParams, layout) == 24);
const _: () = assert!(offset_of!(CreateParams, mem_type) == 28);

/// `NvBufSurfaceChromaSubsamplingParams`.
#[repr(C)]
struct ChromaSubsampling {
	loc_horiz: u8,
	loc_vert: u8,
	_reserved: [u8; 6],
}

const _: () = assert!(size_of::<ChromaSubsampling>() == 8);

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

const _: () = assert!(size_of::<AllocateParams>() == 120);
const _: () = assert!(offset_of!(AllocateParams, display_scan_format) == 64);
const _: () = assert!(offset_of!(AllocateParams, chroma_subsampling) == 68);
const _: () = assert!(offset_of!(AllocateParams, memtag) == 76);
const _: () = assert!(offset_of!(AllocateParams, disable_pitch_padding) == 80);
const _: () = assert!(offset_of!(AllocateParams, _reserved) == 88);

/// `NvBufSurfTransformRect`.
#[repr(C)]
struct Rect {
	top: u32,
	left: u32,
	width: u32,
	height: u32,
	_reserved: [*mut c_void; PADDING],
}

const _: () = assert!(size_of::<Rect>() == 48);
const _: () = assert!(offset_of!(Rect, height) == 12);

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

const _: () = assert!(size_of::<TransformParams>() == 64);
const _: () = assert!(offset_of!(TransformParams, transform_filter) == 8);
const _: () = assert!(offset_of!(TransformParams, src_rect) == 16);
const _: () = assert!(offset_of!(TransformParams, dst_rect) == 24);

type Allocate = unsafe extern "C" fn(*mut *mut Surface, u32, *mut AllocateParams) -> c_int;
type Destroy = unsafe extern "C" fn(*mut Surface) -> c_int;
type Map = unsafe extern "C" fn(*mut Surface, c_int, c_int, c_int) -> c_int;
type UnMap = unsafe extern "C" fn(*mut Surface, c_int, c_int) -> c_int;
type SyncForCpu = unsafe extern "C" fn(*mut Surface, c_int, c_int) -> c_int;
type FromFd = unsafe extern "C" fn(c_int, *mut *mut c_void) -> c_int;
type Transform = unsafe extern "C" fn(*mut Surface, *mut Surface, *mut TransformParams) -> c_int;

/// The entry points of `libnvbufsurface` and `libnvbufsurftransform`, kept alongside the
/// libraries that back them.
pub(super) struct Lib {
	allocate: Allocate,
	destroy: Destroy,
	map: Map,
	unmap: UnMap,
	sync_for_cpu: SyncForCpu,
	from_fd: FromFd,
	transform: Transform,
	_transform_library: libloading::Library,
	_surface_library: libloading::Library,
}

/// The process's surface libraries, loaded on first use, or `None` where either is absent.
pub(super) fn lib() -> Option<&'static Lib> {
	static LIB: OnceLock<Option<Lib>> = OnceLock::new();
	LIB.get_or_init(|| match Lib::load() {
		Ok(lib) => Some(lib),
		Err(err) => {
			tracing::debug!(%err, "libnvbufsurface not loaded");
			None
		}
	})
	.as_ref()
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
				_transform_library: transform,
				_surface_library: surface,
			})
		}
	}

	/// Allocate one NV12 surface of `size` in `layout`, as `00_video_decode` does.
	fn allocate(&self, size: Size, layout: c_int) -> io::Result<*mut Surface> {
		let mut params = AllocateParams {
			params: CreateParams {
				gpu_id: 0,
				width: size.width,
				height: size.height,
				size: 0,
				is_contiguous: false,
				color_format: COLOR_FORMAT_NV12,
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

/// Turn a library status into a result naming the call that failed.
fn check(call: &str, status: c_int) -> io::Result<()> {
	match status {
		0 => Ok(()),
		status => Err(io::Error::other(format!("{call} failed ({status})"))),
	}
}

/// A pitch-linear NV12 surface the VIC copies decoded frames into and the CPU reads them from.
///
/// It is allocated and mapped once for a resolution and freed on drop.
pub(super) struct Converter {
	lib: &'static Lib,
	surface: *mut Surface,
	size: Size,
	y: Plane,
	uv: Plane,
}

/// Where one mapped plane of the converter's surface lies.
#[derive(Clone, Copy)]
struct Plane {
	ptr: *const u8,
	len: usize,
	stride: usize,
}

// SAFETY: the surface is allocated by and reachable only through this converter, and the
// surface library keeps no tie between a `NVBUF_MEM_SURFACE_ARRAY` surface and the thread that
// allocated or mapped it, so it may be used and freed from whichever thread holds the converter.
unsafe impl Send for Converter {}

impl Converter {
	/// Allocate and map a pitch-linear NV12 surface of `size`.
	pub(super) fn new(lib: &'static Lib, size: Size) -> io::Result<Self> {
		let surface = lib.allocate(size, LAYOUT_PITCH)?;
		// SAFETY: a surface this library allocated, with one buffer; -1 maps every plane.
		if let Err(err) = check("NvBufSurfaceMap", unsafe { (lib.map)(surface, 0, -1, MAP_READ) }) {
			// SAFETY: the surface was allocated above, is unmapped, and nothing else holds it.
			unsafe { (lib.destroy)(surface) };
			return Err(err);
		}
		// Built here so that an error below unmaps and frees the surface on drop.
		let mut converter = Self {
			lib,
			surface,
			size,
			y: Plane {
				ptr: ptr::null(),
				len: 0,
				stride: 0,
			},
			uv: Plane {
				ptr: ptr::null(),
				len: 0,
				stride: 0,
			},
		};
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
			Ok(Plane { ptr, len, stride })
		};
		converter.y = plane(0, size.height)?;
		converter.uv = plane(1, size.height.div_ceil(2))?;
		Ok(converter)
	}

	/// Copy the block-linear NV12 surface behind `dmabuf_fd`, up to this converter's size, into
	/// the top left of this converter's surface and return CPU-readable views of it, valid until the next call.
	///
	/// `dmabuf_fd` must be the descriptor the library registered for the surface, such as the
	/// one `libnvv4l2` returns from `VIDIOC_EXPBUF`: the library looks a surface up by the
	/// descriptor's number, so a `dup` of it is not found.
	pub(super) fn convert(&mut self, dmabuf_fd: c_int) -> io::Result<Pitch<'_>> {
		let mut source = ptr::null_mut();
		// SAFETY: an out-pointer valid for the call; an unknown descriptor is an error, not UB.
		check("NvBufSurfaceFromFd", unsafe {
			(self.lib.from_fd)(dmabuf_fd, &mut source)
		})?;
		let source = source.cast::<Surface>();
		if source.is_null() {
			return Err(io::Error::other("NvBufSurfaceFromFd returned no surface"));
		}
		// SAFETY: the library's own record for a live surface, which it keeps while the buffer
		// behind the descriptor exists; only its first buffer's size is read.
		let (width, height) = unsafe {
			let params = &*(*source).surface_list;
			(params.width, params.height)
		};
		// The two sizes need not match: on r39 the decoder's surface reports the visible size
		// (1920x1080) while its V4L2 format reports the coded one (1920x1088). Copy the region
		// both cover, unscaled, to the top left; any rows or columns past it are left as they were.
		let (width, height) = (width.min(self.size.width), height.min(self.size.height));
		if width == 0 || height == 0 {
			return Err(io::Error::other("NvBufSurfaceFromFd returned an empty surface"));
		}
		let rect = || Rect {
			top: 0,
			left: 0,
			width,
			height,
			_reserved: [ptr::null_mut(); PADDING],
		};
		let (mut src_rect, mut dst_rect) = (rect(), rect());
		let mut params = TransformParams {
			transform_flag: TRANSFORM_FILTER | TRANSFORM_CROP_SRC | TRANSFORM_CROP_DST,
			transform_flip: FLIP_NONE,
			transform_filter: INTER_NEAREST,
			src_rect: &mut src_rect,
			dst_rect: &mut dst_rect,
			_reserved: [ptr::null_mut(); PADDING],
		};
		// SAFETY: two live surfaces and a whole `NvBufSurfTransformParams` whose rects outlive the
		// call, which returns once the VIC has finished writing the destination.
		check("NvBufSurfTransform", unsafe {
			(self.lib.transform)(source, self.surface, &mut params)
		})?;
		// SAFETY: the converter's mapped surface; -1 syncs every plane of its one buffer.
		check("NvBufSurfaceSyncForCpu", unsafe {
			(self.lib.sync_for_cpu)(self.surface, 0, -1)
		})?;
		// SAFETY: each plane is mapped for reading at `ptr` for `len` bytes until drop, checked
		// against the library's plane size in `new`, and the `&mut self` borrow keeps the next
		// transform from writing it while the views live.
		let (y, uv) = unsafe {
			(
				std::slice::from_raw_parts(self.y.ptr, self.y.len),
				std::slice::from_raw_parts(self.uv.ptr, self.uv.len),
			)
		};
		Ok(Pitch {
			y,
			y_stride: self.y.stride,
			uv,
			uv_stride: self.uv.stride,
		})
	}
}

impl Drop for Converter {
	fn drop(&mut self) {
		// SAFETY: the surface was allocated and mapped in `new`, no view of it outlives `self`,
		// and it is unmapped and freed once, here. An unmap that fails still frees the surface.
		unsafe {
			(self.lib.unmap)(self.surface, 0, -1);
			(self.lib.destroy)(self.surface);
		}
	}
}

/// A converted frame's planes: luma, then interleaved chroma at half the height.
///
/// Each plane is `stride` bytes a row for its whole allocated height, which may run past the
/// converter's size.
pub(super) struct Pitch<'a> {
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
		let source = lib.allocate(Size::new(320, 256), 1).expect("block-linear surface");
		// SAFETY: the surface just allocated, whose one buffer's descriptor the library registered.
		let fd = unsafe { (*(*source).surface_list).buffer_desc } as c_int;
		let mut converter = Converter::new(lib, size).expect("converter");
		let pitch = converter.convert(fd).expect("convert");
		assert!(pitch.y_stride >= 320 && pitch.y.len() >= pitch.y_stride * 240);
		assert!(pitch.uv_stride >= 320 && pitch.uv.len() >= pitch.uv_stride * 120);
		drop(converter);
		// SAFETY: the source is unmapped and nothing else holds it.
		unsafe { (lib.destroy)(source) };
	}
}
