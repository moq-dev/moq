//! The part of `videodev2.h` that drives a Jetson's codecs, since `kodecs-v4l` keeps its own
//! bindings private.
//!
//! An [`Ioctl`] ties a request to the struct it takes. The request's number holds that struct's
//! size, so a mirror of the wrong size does not compile; the offsets asserted beside a struct are
//! the ones padding decides.

use std::ffi::{c_int, c_ulong, c_void};
use std::marker::PhantomData;
#[cfg(target_pointer_width = "64")]
use std::mem::{offset_of, size_of};

use linux_raw_sys::ioctl;

/// A request `libnvv4l2` takes, and the struct it reads or fills.
pub(super) struct Ioctl<T> {
	pub(super) code: c_ulong,
	arg: PhantomData<fn(T)>,
}

impl<T> Ioctl<T> {
	const fn new(code: u32) -> Self {
		// Only 64-bit targets have a Jetson, and the structs below are laid out for them.
		#[cfg(target_pointer_width = "64")]
		assert!((code >> 16) & 0x3fff == size_of::<T>() as u32);
		Self {
			code: code as c_ulong,
			arg: PhantomData,
		}
	}
}

pub(super) const QUERYCAP: Ioctl<Capability> = Ioctl::new(ioctl::VIDIOC_QUERYCAP);
pub(super) const ENUM_FMT: Ioctl<FmtDesc> = Ioctl::new(ioctl::VIDIOC_ENUM_FMT);
pub(super) const G_FMT: Ioctl<Format> = Ioctl::new(ioctl::VIDIOC_G_FMT);
pub(super) const S_FMT: Ioctl<Format> = Ioctl::new(ioctl::VIDIOC_S_FMT);
pub(super) const REQBUFS: Ioctl<RequestBuffers> = Ioctl::new(ioctl::VIDIOC_REQBUFS);
pub(super) const QUERYBUF: Ioctl<Buffer> = Ioctl::new(ioctl::VIDIOC_QUERYBUF);
pub(super) const QBUF: Ioctl<Buffer> = Ioctl::new(ioctl::VIDIOC_QBUF);
pub(super) const DQBUF: Ioctl<Buffer> = Ioctl::new(ioctl::VIDIOC_DQBUF);
pub(super) const EXPBUF: Ioctl<ExportBuffer> = Ioctl::new(ioctl::VIDIOC_EXPBUF);
pub(super) const STREAMON: Ioctl<u32> = Ioctl::new(ioctl::VIDIOC_STREAMON);
pub(super) const STREAMOFF: Ioctl<u32> = Ioctl::new(ioctl::VIDIOC_STREAMOFF);
pub(super) const S_PARM: Ioctl<StreamParm> = Ioctl::new(ioctl::VIDIOC_S_PARM);
pub(super) const G_CTRL: Ioctl<Control> = Ioctl::new(ioctl::VIDIOC_G_CTRL);
pub(super) const S_EXT_CTRLS: Ioctl<ExtControls> = Ioctl::new(ioctl::VIDIOC_S_EXT_CTRLS);
pub(super) const G_CROP: Ioctl<Crop> = Ioctl::new(ioctl::VIDIOC_G_CROP);
pub(super) const DQEVENT: Ioctl<Event> = Ioctl::new(ioctl::VIDIOC_DQEVENT);
pub(super) const SUBSCRIBE_EVENT: Ioctl<EventSubscription> = Ioctl::new(ioctl::VIDIOC_SUBSCRIBE_EVENT);

pub(super) const BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
pub(super) const BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;
pub(super) const MEMORY_MMAP: u32 = 1;
pub(super) const FIELD_NONE: u32 = 1;
pub(super) const CAP_VIDEO_M2M_MPLANE: u32 = 0x4000;
pub(super) const CAP_STREAMING: u32 = 0x0400_0000;
pub(super) const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
pub(super) const BUF_FLAG_ERROR: u32 = 0x40;
pub(super) const BUF_FLAG_TIMESTAMP_COPY: u32 = 0x4000;
pub(super) const BUF_FLAG_LAST: u32 = 0x0010_0000;
pub(super) const EVENT_SOURCE_CHANGE: u32 = 5;

/// A struct an [`Ioctl`] takes.
///
/// # Safety
///
/// All zeros must be a valid value. Every struct in `videodev2.h` is plain data, and the kernel
/// wants the fields it reserves left zero, so each request starts from [`zeroed`](Self::zeroed).
pub(super) unsafe trait Arg: Sized {
	fn zeroed() -> Self {
		// SAFETY: the implementer promises all-zero is a valid value.
		unsafe { std::mem::zeroed() }
	}
}

// SAFETY: each is integers, arrays, raw pointers, and unions of the same.
unsafe impl Arg for Capability {}
unsafe impl Arg for FmtDesc {}
unsafe impl Arg for Format {}
unsafe impl Arg for RequestBuffers {}
unsafe impl Arg for Buffer {}
unsafe impl Arg for ExportBuffer {}
unsafe impl Arg for StreamParm {}
unsafe impl Arg for ExtControl {}
unsafe impl Arg for ExtControls {}
unsafe impl Arg for Crop {}
unsafe impl Arg for Event {}
unsafe impl Arg for EventSubscription {}
unsafe impl<const N: usize> Arg for [Plane; N] {}

/// `v4l2_capability`.
#[repr(C)]
pub(super) struct Capability {
	_names: [u8; 80],
	_version: u32,
	pub capabilities: u32,
	pub device_caps: u32,
	_reserved: [u32; 3],
}

/// `v4l2_fmtdesc`.
#[repr(C)]
pub(super) struct FmtDesc {
	pub index: u32,
	pub type_: u32,
	_flags: u32,
	_description: [u8; 32],
	pub pixelformat: u32,
	_reserved: [u32; 4],
}

/// `v4l2_plane_pix_format`.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(super) struct PlaneFormat {
	pub sizeimage: u32,
	pub bytesperline: u32,
	_reserved: [u16; 6],
}

/// `v4l2_format`, holding a `v4l2_pix_format_mplane`, the only member these queues use. The union
/// it stands in also holds pointers, which align it to 8 bytes.
#[repr(C, align(8))]
pub(super) struct Format {
	pub type_: u32,
	_align: u32,
	pub pix: PixFormat,
	_raw: [u8; 8],
}

/// `v4l2_pix_format_mplane`.
#[repr(C, packed)]
pub(super) struct PixFormat {
	pub width: u32,
	pub height: u32,
	pub pixelformat: u32,
	pub field: u32,
	pub colorspace: u32,
	pub plane_fmt: [PlaneFormat; 8],
	pub num_planes: u8,
	_flags: u8,
	pub ycbcr_enc: u8,
	pub quantization: u8,
	pub xfer_func: u8,
	_reserved: [u8; 7],
}

/// `v4l2_requestbuffers`.
#[repr(C)]
pub(super) struct RequestBuffers {
	pub count: u32,
	pub type_: u32,
	pub memory: u32,
	_reserved: [u32; 2],
}

/// `v4l2_plane`, on an MMAP queue. Its union `m` also holds a pointer, which aligns it to 8 bytes.
#[repr(C, align(8))]
pub(super) struct Plane {
	pub bytesused: u32,
	pub length: u32,
	/// The union `m`, of which an MMAP queue fills the low half.
	pub mem_offset: u32,
	_m: u32,
	pub data_offset: u32,
	_reserved: [u32; 11],
}

/// `v4l2_buffer`, on a multi-planar queue.
#[repr(C)]
pub(super) struct Buffer {
	pub index: u32,
	pub type_: u32,
	_bytesused: u32,
	pub flags: u32,
	_field: u32,
	pub timestamp: libc::timeval,
	_timecode: [u32; 4],
	_sequence: u32,
	pub memory: u32,
	pub planes: *mut Plane,
	/// How many planes `planes` holds, not a byte count.
	pub length: u32,
	_reserved: [u32; 2],
}

/// `v4l2_exportbuffer`.
#[repr(C)]
pub(super) struct ExportBuffer {
	pub type_: u32,
	pub index: u32,
	pub plane: u32,
	pub flags: u32,
	pub fd: c_int,
	_reserved: [u32; 11],
}

/// `v4l2_streamparm`, holding a `v4l2_outputparm`.
#[repr(C)]
pub(super) struct StreamParm {
	pub type_: u32,
	_capability: u32,
	_outputmode: u32,
	/// `timeperframe`, a fraction of a second.
	pub numerator: u32,
	pub denominator: u32,
	_raw: [u32; 46],
}

/// `v4l2_control`.
#[repr(C)]
pub(super) struct Control {
	pub id: u32,
	pub value: i32,
}

/// `v4l2_ext_control`.
#[repr(C, packed)]
pub(super) struct ExtControl {
	pub id: u32,
	_size: u32,
	_reserved: u32,
	pub value: ExtValue,
}

/// What an [`ExtControl`] sets.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) union ExtValue {
	pub value: i32,
	pub pointer: *mut c_void,
}

impl ExtValue {
	/// A plain value, with the rest of the union zeroed, since the library is handed all of it.
	pub(super) fn plain(value: i32) -> Self {
		let mut plain = Self {
			pointer: std::ptr::null_mut(),
		};
		plain.value = value;
		plain
	}
}

/// `v4l2_ext_controls`.
#[repr(C)]
pub(super) struct ExtControls {
	pub ctrl_class: u32,
	pub count: u32,
	_error_idx: u32,
	_request_fd: i32,
	_reserved: u32,
	pub controls: *mut ExtControl,
}

/// `v4l2_crop`.
#[repr(C)]
pub(super) struct Crop {
	pub type_: u32,
	pub left: i32,
	pub top: i32,
	pub width: u32,
	pub height: u32,
}

/// `v4l2_event`.
#[repr(C)]
pub(super) struct Event {
	pub type_: u32,
	_rest: [u64; 16],
}

/// `v4l2_event_subscription`.
#[repr(C)]
pub(super) struct EventSubscription {
	pub type_: u32,
	_rest: [u32; 7],
}

#[cfg(target_pointer_width = "64")]
const _: () = {
	assert!(offset_of!(Capability, capabilities) == 84);
	assert!(offset_of!(FmtDesc, pixelformat) == 44);
	assert!(offset_of!(Format, pix) == 8);
	assert!(size_of::<PixFormat>() == 192);
	assert!(offset_of!(PixFormat, num_planes) == 180);
	assert!(offset_of!(PixFormat, xfer_func) == 184);
	assert!(size_of::<Plane>() == 64);
	assert!(offset_of!(Plane, data_offset) == 16);
	assert!(offset_of!(Buffer, timestamp) == 24);
	assert!(offset_of!(Buffer, memory) == 60);
	assert!(offset_of!(Buffer, planes) == 64);
	assert!(offset_of!(Buffer, length) == 72);
	assert!(offset_of!(ExportBuffer, fd) == 16);
	assert!(offset_of!(StreamParm, numerator) == 12);
	assert!(size_of::<ExtControl>() == 20);
	assert!(offset_of!(ExtControl, value) == 12);
	assert!(offset_of!(ExtControls, controls) == 24);
};
