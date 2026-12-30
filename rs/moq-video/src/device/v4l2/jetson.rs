//! An NVIDIA Jetson's codecs, which the kernel's V4L2 calls do not reach.
//!
//! On a Jetson, `/dev/v4l2-nvdec` and `/dev/v4l2-nvenc` are placeholders: character device 1,3,
//! the same as `/dev/null`, so the kernel never sees an ioctl meant for the codec. `libnvv4l2`
//! opens them and routes every V4L2 call on the descriptor it returns to the hardware in
//! userspace, so a node it opened is driven only through its `v4l2_*` entry points, which
//! `kodecs-v4l` cannot be pointed at. Its buffers are the exception: each plane is exported as a
//! DMA-BUF, which maps like any other.
//!
//! It departs from the kernel's V4L2 in enough ways (controls, drains, waits, timestamps, the
//! layout of a decoded picture) that the Jetson has this device layer and backends of its own,
//! and the kernel codecs' code knows nothing of it. What a call here answers when there is
//! nothing to report was learned from a board, so a listing, an event or a rectangle that fails
//! reads as the end of the list, as no event or as no rectangle, whatever the error.
//!
//! NVIDIA's libraries are loaded at runtime, the way the NVDEC, NVENC and VA-API backends load
//! theirs, so a build carries no `NEEDED` on them and a host without them has no Jetson.

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use kodecs_v4l::FourCC;
use kodecs_v4l::m2m::{Rect, Request};

use crate::{Error, Size};

mod nv;
mod nvbuf;
mod picture;
mod queue;
mod sys;

pub(crate) use nvbuf::Nvmm;
pub(crate) use picture::{Reader, nvmm, resize, semi_planar, write_nvmm};
pub(crate) use queue::{Dequeue, Queue};

use sys::Arg as _;

/// An H.265 elementary stream, as `libnvv4l2` names it.
pub(crate) const H265: FourCC = FourCC::new(b"H265");
/// AV1 temporal units, as `libnvv4l2` names them.
pub(crate) const AV1: FourCC = FourCC::new(b"AV10");
/// NV12 with each plane in a buffer of its own, the raw format a Jetson's encoder takes.
pub(crate) const NM12: FourCC = FourCC::new(b"NM12");

/// The base `libnvv4l2`'s own controls are numbered from: `V4L2_CID_MPEG_BASE`, which its
/// `v4l2_nv_extensions.h` adds an offset to.
pub(crate) const CONTROL_BASE: u32 = 0x0099_0900;

/// Bounds the quantizer (`V4L2_CID_MPEG_VIDEOENC_QP_RANGE`), through a [`QpRange`].
const QP_RANGE: u32 = CONTROL_BASE + 539;

/// `QP_RETAIN_VAL`, which keeps a bound as it was.
const QP_RETAIN: u32 = u32::MAX;

/// `v4l2_ctrl_video_qp_range`: a minimum and maximum per frame type.
#[repr(C)]
struct QpRange {
	i: [u32; 2],
	p: [u32; 2],
	b: [u32; 2],
	_reserved: [u8; 8],
}

/// The longest [`Device::wait`] parks.
const WAIT: Duration = Duration::from_millis(2);

/// One of a Jetson's two codec engines.
pub(crate) struct Engine {
	node: &'static str,
	works: OnceLock<Result<(), String>>,
}

pub(crate) static DECODER: Engine = Engine::new("/dev/v4l2-nvdec");
pub(crate) static ENCODER: Engine = Engine::new("/dev/v4l2-nvenc");

impl Engine {
	const fn new(node: &'static str) -> Self {
		Self {
			node,
			works: OnceLock::new(),
		}
	}

	/// The Jetson node that a caller who named `device`, or nothing, is after: this engine's where
	/// the host has it. `None` leaves the call to the kernel's codecs.
	pub(crate) fn node(&self, device: Option<&Path>) -> Option<&'static Path> {
		match device {
			// Either node is `libnvv4l2`'s alone, so the wrong one is refused there for its formats.
			Some(named) => [&DECODER, &ENCODER]
				.map(|engine| Path::new(engine.node))
				.into_iter()
				.find(|node| *node == named),
			None => Some(Path::new(self.node)).filter(|node| node.exists()),
		}
	}

	/// Whether the hardware behind the node works, by `test`, which runs once per process: later
	/// calls share the verdict, and calls made meanwhile wait for it.
	///
	/// A container can hold the nodes and the libraries without the engines: opening, formats and
	/// buffers all succeed there, and only a coded frame tells. Automatic selection has to know
	/// before it settles on this backend, so the first open pays for one frame.
	pub(crate) fn check(&self, test: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
		self.works
			.get_or_init(|| test().map_err(|err| err.to_string()))
			.clone()
			.map_err(|err| Error::codec(anyhow::anyhow!("the Jetson's codec engine does not work: {err}")))
	}
}

/// `libnvv4l2`, where it and the surface libraries a Jetson's pictures go through all load, or
/// which is missing. A node opened without the surface libraries would fail only at its first
/// picture, after an `Auto` backend search had settled on it.
fn lib() -> io::Result<&'static nv::Lib> {
	let missing = |what: &'static str| io::Error::new(io::ErrorKind::Unsupported, what);
	let lib = nv::lib().ok_or_else(|| missing("libnvv4l2 is not loaded"))?;
	nvbuf::lib().ok_or_else(|| missing("libnvbufsurface or libnvbufsurftransform is not loaded"))?;
	Ok(lib)
}

/// Whether this host has a Jetson's codecs: both nodes, and the libraries that reach them. The
/// hardware tests skip without them.
#[cfg(test)]
pub(crate) fn present() -> bool {
	lib().is_ok() && [&DECODER, &ENCODER].iter().all(|engine| engine.node(None).is_some())
}

/// Which queue of a node, named the way V4L2 names them: from the driver's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
	/// What feeds the engine: raw frames to the encoder, coded bytes to the decoder.
	Output,
	/// What the engine hands back: coded bytes from the encoder, pictures from the decoder.
	Capture,
}

impl Dir {
	fn buf_type(self) -> u32 {
		match self {
			Dir::Output => sys::BUF_TYPE_VIDEO_OUTPUT_MPLANE,
			Dir::Capture => sys::BUF_TYPE_VIDEO_CAPTURE_MPLANE,
		}
	}
}

/// The format a queue settled on, which may differ from the request in every field.
#[derive(Clone, Debug)]
pub(crate) struct Format {
	pub fourcc: FourCC,
	/// The coded size, at least the picture's and rounded up to what the hardware aligns to.
	pub size: Size,
	/// Bytes between the starts of adjacent rows, one entry per plane.
	pub strides: Vec<u32>,
	/// Bytes a picture takes, one entry per plane.
	pub sizes: Vec<u32>,
}

/// An open codec node.
pub(crate) struct Device {
	fd: nv::Fd,
	path: &'static Path,
}

impl Device {
	/// Open the node at `path`, failing unless its queues take one of `input` and give one of
	/// `output`.
	pub(crate) fn open(path: &'static Path, input: &[FourCC], output: &[FourCC]) -> Result<Self, Error> {
		// Non-blocking, so a dequeue with nothing ready says so instead of parking the thread.
		let fd = lib()
			.and_then(|lib| {
				nv::reachable(Path::new("/dev"))?;
				nv::Fd::open(lib, path, libc::O_RDWR | libc::O_NONBLOCK)
			})
			.map_err(|err| Error::codec(anyhow::anyhow!("{}: open: {err}", path.display())))?;
		let device = Self { fd, path };

		let mut caps = sys::Capability::zeroed();
		// SAFETY: `v4l2_capability` holds no pointer.
		unsafe { device.fd.ioctl(sys::QUERYCAP, &mut caps) }.map_err(device.err("QUERYCAP"))?;
		// One driver registers several nodes, so what this one does is in `device_caps`.
		let caps = match caps.capabilities & sys::CAP_DEVICE_CAPS {
			0 => caps.capabilities,
			_ => caps.device_caps,
		};
		if caps & sys::CAP_VIDEO_M2M_MPLANE == 0 || caps & sys::CAP_STREAMING == 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"{}: not a multi-planar M2M device with streaming I/O",
				path.display()
			)));
		}

		for (dir, wanted) in [(Dir::Output, input), (Dir::Capture, output)] {
			let offered = device.formats(dir);
			if !Self::supports(&offered, wanted) {
				return Err(Error::codec(anyhow::anyhow!(
					"{}: offers {} where {} is needed",
					path.display(),
					super::join(&offered),
					super::join(wanted)
				)));
			}
		}
		Ok(device)
	}

	pub(crate) fn supports(offered: &[FourCC], wanted: &[FourCC]) -> bool {
		wanted.iter().any(|code| offered.contains(code))
	}

	/// The node path, for logs.
	pub(crate) fn path(&self) -> &Path {
		self.path
	}

	/// Wrap a failure with the node and the operation that failed.
	fn err(&self, what: impl std::fmt::Display) -> impl FnOnce(io::Error) -> Error {
		let path = self.path;
		move |err| Error::codec(anyhow::anyhow!("{}: {what}: {err}", path.display()))
	}

	/// Every format a queue offers. A decoder's CAPTURE answer narrows once the stream has been
	/// parsed.
	pub(crate) fn formats(&self, dir: Dir) -> Vec<FourCC> {
		(0..)
			.map_while(|index| {
				let mut desc = sys::FmtDesc::zeroed();
				desc.index = index;
				desc.type_ = dir.buf_type();
				// SAFETY: `v4l2_fmtdesc` holds no pointer.
				unsafe { self.fd.ioctl(sys::ENUM_FMT, &mut desc) }.ok()?;
				Some(FourCC::from(desc.pixelformat))
			})
			.collect()
	}

	/// A queue's current format, which is how a decoder learns the size of the stream's pictures.
	pub(crate) fn format(&self, dir: Dir) -> Result<Format, Error> {
		Ok(read_format(&self.raw_format(dir)?))
	}

	/// Negotiate a queue's format, returning what the library settled on.
	pub(crate) fn set_format(&self, dir: Dir, request: &Request) -> Result<Format, Error> {
		let mut format = self.raw_format(dir)?;
		let pix = &mut format.pix;
		pix.width = request.width;
		pix.height = request.height;
		pix.pixelformat = request.fourcc.into();
		pix.field = sys::FIELD_NONE;
		// `libnvv4l2` refuses a count that does not match the format.
		pix.num_planes = match &request.fourcc.repr {
			b"NM12" => 2,
			b"YM12" => 3,
			_ => 1,
		};
		// Zero asks for a plane to be sized by the library. The current sizes belong to the format
		// being replaced.
		for plane in &mut pix.plane_fmt {
			plane.bytesperline = 0;
			plane.sizeimage = 0;
		}
		if let Some(size) = request.size {
			pix.plane_fmt[0].sizeimage = size;
		}
		if let Some(color) = request.color {
			pix.colorspace = color.space as u32;
			// Each of these enums has fewer than 256 values.
			pix.ycbcr_enc = color.encoding as u8;
			pix.xfer_func = color.transfer as u8;
			pix.quantization = color.quantization as u8;
		}
		// SAFETY: `v4l2_format` holds no pointer for a multi-planar type.
		unsafe { self.fd.ioctl(sys::S_FMT, &mut format) }.map_err(self.err(format_args!("S_FMT {dir:?}")))?;
		Ok(read_format(&format))
	}

	fn raw_format(&self, dir: Dir) -> Result<sys::Format, Error> {
		let mut format = sys::Format::zeroed();
		format.type_ = dir.buf_type();
		// SAFETY: `v4l2_format` holds no pointer for a multi-planar type.
		unsafe { self.fd.ioctl(sys::G_FMT, &mut format) }.map_err(self.err("G_FMT"))?;
		Ok(format)
	}

	/// The part of each decoded buffer that is the picture, or `None` where the library does not
	/// say. It reports the rectangle only through the older `G_CROP`.
	pub(crate) fn visible(&self) -> Option<Rect> {
		let mut crop = sys::Crop::zeroed();
		crop.type_ = Dir::Capture.buf_type();
		// SAFETY: `v4l2_crop` holds no pointer.
		unsafe { self.fd.ioctl(sys::G_CROP, &mut crop) }.ok()?;
		(crop.width != 0 && crop.height != 0).then(|| Rect {
			left: crop.left.max(0) as u32,
			top: crop.top.max(0) as u32,
			width: crop.width,
			height: crop.height,
		})
	}

	/// Ask for resolution changes, which is how a decoder announces the picture size.
	pub(crate) fn subscribe_source_change(&self) -> Result<(), Error> {
		let mut subscription = sys::EventSubscription::zeroed();
		subscription.type_ = sys::EVENT_SOURCE_CHANGE;
		// SAFETY: `v4l2_event_subscription` holds no pointer.
		unsafe { self.fd.ioctl(sys::SUBSCRIBE_EVENT, &mut subscription) }.map_err(self.err("SUBSCRIBE_EVENT"))
	}

	/// Take every pending event, reporting whether a source change was among them.
	pub(crate) fn take_source_change(&self) -> bool {
		let mut changed = false;
		loop {
			let mut event = sys::Event::zeroed();
			// SAFETY: `v4l2_event` holds no pointer.
			if unsafe { self.fd.ioctl(sys::DQEVENT, &mut event) }.is_err() {
				return changed;
			}
			changed |= event.type_ == sys::EVENT_SOURCE_CHANGE;
		}
	}

	/// Declare the input framerate, which rate control uses to spend the bitrate.
	pub(crate) fn set_framerate(&self, framerate: crate::FrameRate) -> Result<(), Error> {
		let mut parm = sys::StreamParm::zeroed();
		parm.type_ = Dir::Output.buf_type();
		parm.numerator = framerate.denominator();
		parm.denominator = framerate.numerator();
		// SAFETY: `v4l2_streamparm` holds no pointer.
		unsafe { self.fd.ioctl(sys::S_PARM, &mut parm) }.map_err(self.err("S_PARM"))
	}

	/// Read a control's current value.
	pub(crate) fn control(&self, id: u32) -> Result<i32, Error> {
		let mut control = sys::Control { id, value: 0 };
		// SAFETY: `v4l2_control` holds no pointer.
		unsafe { self.fd.ioctl(sys::G_CTRL, &mut control) }.map_err(self.err(format_args!("G_CTRL {id:#x}")))?;
		Ok(control.value)
	}

	/// Set a control. `libnvv4l2` refuses `VIDIOC_S_CTRL`, though it answers `VIDIOC_G_CTRL`.
	pub(crate) fn set_control(&self, id: u32, value: i32) -> Result<(), Error> {
		// SAFETY: a plain value points at nothing.
		unsafe { self.set_ext(id, sys::ExtValue::plain(value)) }
			.map_err(self.err(format_args!("S_EXT_CTRLS {id:#x} = {value}")))
	}

	/// Set a control the library is allowed not to have, returning whether it took.
	pub(crate) fn try_control(&self, id: u32, value: i32) -> bool {
		match self.set_control(id, value) {
			Ok(()) => true,
			Err(err) => {
				tracing::debug!(control = format!("{id:#x}"), value, %err, "V4L2 control not supported");
				false
			}
		}
	}

	/// Bound the quantizer of every frame type the encoder codes. `None` keeps the encoder's own
	/// bound. Taken only between the formats and the buffers.
	pub(crate) fn set_qp_range(&self, min: Option<u8>, max: Option<u8>) -> Result<(), Error> {
		let bounds = [min, max].map(|bound| bound.map_or(QP_RETAIN, u32::from));
		let mut range = QpRange {
			i: bounds,
			p: bounds,
			b: bounds,
			_reserved: [0; 8],
		};
		let pointer = (&raw mut range).cast::<c_void>();
		// SAFETY: the control takes a `v4l2_ctrl_video_qp_range`, which outlives the call.
		unsafe { self.set_ext(QP_RANGE, sys::ExtValue { pointer }) }.map_err(self.err("S_EXT_CTRLS QP_RANGE"))
	}

	/// Set one control through `VIDIOC_S_EXT_CTRLS`.
	///
	/// # Safety
	///
	/// A control that takes a pointer must be given one to the struct it is defined for, valid for
	/// the call.
	unsafe fn set_ext(&self, id: u32, value: sys::ExtValue) -> io::Result<()> {
		let mut control = sys::ExtControl::zeroed();
		control.id = id;
		control.value = value;
		let mut controls = sys::ExtControls::zeroed();
		controls.ctrl_class = id & 0xffff_0000;
		controls.count = 1;
		controls.controls = &raw mut control;
		// SAFETY: the one control lives for the call, and the caller vouches for its value.
		unsafe { self.fd.ioctl(sys::S_EXT_CTRLS, &mut controls) }
	}

	/// Start or stop a queue.
	fn stream(&self, dir: Dir, on: bool) -> Result<(), Error> {
		let (request, what) = match on {
			true => (sys::STREAMON, "STREAMON"),
			false => (sys::STREAMOFF, "STREAMOFF"),
		};
		let mut buf_type = dir.buf_type();
		// SAFETY: both read an `int`.
		unsafe { self.fd.ioctl(request, &mut buf_type) }.map_err(self.err(what))
	}

	/// Park for up to `timeout`, or a moment.
	///
	/// `libnvv4l2` keeps its queues in userspace, and the descriptor under them is the placeholder
	/// node, which polls ready at once. So the wait is a short sleep, which costs a loop when
	/// nothing is ready yet rather than a spin.
	#[expect(
		clippy::disallowed_methods,
		reason = "the device thread runs outside any runtime, so it blocks on the host clock"
	)]
	pub(crate) fn wait(&self, timeout: Duration) {
		std::thread::sleep(timeout.min(WAIT));
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// `libnvv4l2`'s close joins its codec thread, which waits for as long as a queue streams, so
		// a node dropped with its queues running would never close. Stopping one that never
		// started fails harmlessly.
		for dir in [Dir::Output, Dir::Capture] {
			let _ = self.stream(dir, false);
		}
	}
}

fn read_format(format: &sys::Format) -> Format {
	let pix = &format.pix;
	// The struct is packed, so copy the array out before slicing it.
	let planes = pix.plane_fmt;
	let count = usize::from(pix.num_planes).clamp(1, queue::MAX_PLANES);
	Format {
		fourcc: FourCC::from(pix.pixelformat),
		size: Size::new(pix.width, pix.height),
		strides: planes[..count].iter().map(|plane| plane.bytesperline).collect(),
		sizes: planes[..count].iter().map(|plane| plane.sizeimage).collect(),
	}
}

#[cfg(test)]
mod test;
