//! Finding and opening the V4L2 memory-to-memory node that runs a codec.
//!
//! M2M is the kernel interface an ARM SoC exposes its video codec through: one
//! device node with two queues, OUTPUT for what userspace feeds in and CAPTURE
//! for what the hardware hands back. An encoder takes raw frames on OUTPUT and
//! returns an elementary stream on CAPTURE; a decoder runs the same node the
//! other way around. `kodecs_v4l::m2m` drives the queues, and the encode and
//! decode backends share what is here: which node to drive.

use std::fmt::Debug;
use std::io;
use std::path::{Path, PathBuf};

use kodecs_v4l::control::{Control, Value};
use kodecs_v4l::m2m::{self, Queue};
use kodecs_v4l::{Device, FourCC};

use crate::Error;

pub(crate) mod jetson;

/// An H.264 elementary stream, one access unit per buffer.
pub(crate) const H264: FourCC = FourCC::new(b"H264");

/// Semi-planar 4:2:0, luma then interleaved chroma, in one buffer.
pub(crate) const NV12: FourCC = FourCC::new(b"NV12");

/// The raw formats either backend can read and write, in preference order: NV12,
/// planar 4:2:0, and each again with its planes in buffers of their own.
///
/// All four are 8-bit 4:2:0, which is what `Surface::I420` converts to and from
/// without resampling, and all that [`m2m::Layout`] places. Which one a driver
/// picks is its business: the Raspberry Pi's `bcm2835-codec` answers an NV12
/// request with `YU12` on some firmware revisions.
pub(crate) const RAW: &[FourCC] = &[NV12, FourCC::new(b"NM12"), FourCC::new(b"YU12"), FourCC::new(b"YM12")];

/// How to recognize the M2M node for one codec, since node numbering is per SoC.
pub(crate) struct Role {
	/// Formats the OUTPUT queue has to accept, any one of them.
	pub input: &'static [FourCC],
	/// Formats the CAPTURE queue has to produce, any one of them.
	pub output: &'static [FourCC],
}

/// An open codec node and where it was found.
pub(crate) struct Node {
	pub device: Device,
	path: PathBuf,
}

impl Node {
	/// Open the M2M node for `role`, searching every V4L2 node for one that
	/// converts what the role names, and the `codec` on it.
	///
	/// The path is per SoC (`/dev/video11` encodes on a Raspberry Pi, and other SoCs
	/// number theirs differently), so the node is identified by what it converts
	/// rather than by a table of guesses. A `named` node skips the search and is
	/// the only one tried.
	pub(crate) fn open<C>(
		role: &Role,
		named: Option<&Path>,
		codec: impl Fn(&Device) -> io::Result<C>,
	) -> Result<(Self, C), Error> {
		if let Some(path) = named {
			return Self::open_at(role, path, codec);
		}

		let mut nodes = kodecs_v4l::context::enum_devices();
		nodes.sort_by_key(kodecs_v4l::context::Node::index);

		let mut refused = Vec::new();
		for node in nodes {
			match Self::open_at(role, node.path(), &codec) {
				Ok(opened) => return Ok(opened),
				// Most nodes on a box are cameras or metadata nodes, so a miss is the
				// common case and only interesting when the search finds nothing.
				Err(err) => refused.push(err.to_string()),
			}
		}

		Err(Error::codec(anyhow::anyhow!(
			"no V4L2 M2M node converts {} to {} (name one in the config; tried {})",
			join(role.input),
			join(role.output),
			match refused.is_empty() {
				true => "no nodes".to_owned(),
				false => refused.join(", "),
			}
		)))
	}

	fn open_at<C>(role: &Role, path: &Path, codec: impl Fn(&Device) -> io::Result<C>) -> Result<(Self, C), Error> {
		let failed = |what: &str, err: io::Error| Error::codec(anyhow::anyhow!("{}: {what}: {err}", path.display()));

		let device = Device::with_path(path).map_err(|err| failed("open", err))?;
		let codec = codec(&device).map_err(|err| failed("open codec", err))?;
		for (queue, wanted) in [(Queue::Output, role.input), (Queue::Capture, role.output)] {
			let offered = formats(&device, queue).map_err(|err| failed("list formats", err))?;
			if !wanted.iter().any(|code| offered.contains(code)) {
				return Err(Error::codec(anyhow::anyhow!(
					"{}: offers {} where {} is needed",
					path.display(),
					join(&offered),
					join(wanted)
				)));
			}
		}

		let node = Self {
			device,
			path: path.to_path_buf(),
		};
		Ok((node, codec))
	}

	/// The node path, for logs.
	pub(crate) fn path(&self) -> &Path {
		&self.path
	}

	/// Wrap a failure with the node and the operation that failed.
	pub(crate) fn err(&self, what: &'static str) -> impl FnOnce(io::Error) -> Error + '_ {
		move |err| Error::codec(anyhow::anyhow!("{}: {what}: {err}", self.path.display()))
	}

	/// Every format a queue offers.
	///
	/// A decoder's CAPTURE answer narrows once the stream has been parsed: what
	/// comes back then is what the driver supports for that stream, which is a
	/// subset of what it offered at open.
	pub(crate) fn formats(&self, queue: Queue) -> Result<Vec<FourCC>, Error> {
		formats(&self.device, queue).map_err(self.err("list formats"))
	}

	/// Set a control the driver is allowed not to have, returning whether it took.
	///
	/// Optional by design rather than by accident: the two ways to ask for
	/// repeated parameter sets are each supported by only some drivers, so both
	/// are offered and whichever lands wins.
	pub(crate) fn try_control<T: Value + Copy + Debug>(&self, control: Control<T>, value: T) -> bool {
		match self.device.set_control(control, value) {
			Ok(()) => true,
			Err(err) => {
				tracing::debug!(?control, ?value, %err, "V4L2 control not supported");
				false
			}
		}
	}
}

fn formats(device: &Device, queue: Queue) -> io::Result<Vec<FourCC>> {
	m2m::formats(device, queue)
		.map(|format| format.map(|format| format.fourcc))
		.collect()
}

/// Render formats as their ASCII spelling for an error message.
fn join(formats: &[FourCC]) -> String {
	formats.iter().map(FourCC::to_string).collect::<Vec<_>>().join("/")
}
