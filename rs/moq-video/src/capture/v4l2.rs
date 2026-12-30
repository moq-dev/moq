//! Native V4L2 webcam capture (Linux), replacing nokhwa.
//!
//! Streams MMAP buffers through the [`kodecs_v4l`] crate and converts each frame to CPU
//! [`I420`] for the encoder. Two source formats cover essentially all UVC
//! webcams: YUYV (raw 4:2:2, resampled directly) and MJPEG (decoded to RGB with
//! the pure-Rust [`zune_jpeg`], then converted). This is the CPU path feeding
//! NVENC / VAAPI / openh264; there's no GPU surface here.

use std::io;
use std::num::NonZeroU32;
use std::time::Duration;

use kodecs_v4l::capability::Flags;
use kodecs_v4l::format::{Code, ColorSpace, Colorimetry, Encoding, Quantization, Transfer};
use kodecs_v4l::frameinterval::FrameIntervalEnum;
use kodecs_v4l::framesize::FrameSizeEnum;
use kodecs_v4l::io::mmap::Stream as MmapStream;
use kodecs_v4l::parameters::Parameters;
use kodecs_v4l::{Device, Format, FourCC};

use super::channel::FrameChannel;
use super::mode::{self, DEFAULT_HEIGHT, DEFAULT_WIDTH, Request};
use super::pump::{self, Geometry};
use super::{Config, FrameRate, Mode, Stream};
use crate::color::{Matrix, Range};
use crate::frame::{I420, Surface};
use crate::{Color, Error, Size};

/// List V4L2 capture nodes that [`open`] can negotiate, by the paths [`open_device`] accepts.
pub(super) fn cameras() -> Result<Vec<super::Camera>, Error> {
	let mut nodes = kodecs_v4l::context::enum_devices();
	nodes.sort_by_key(kodecs_v4l::context::Node::index);

	let cameras = nodes
		.into_iter()
		.filter_map(|node| {
			let path = node.path().to_string_lossy().into_owned();
			let device = match Device::with_path(node.path()) {
				Ok(device) => device,
				Err(err) => {
					tracing::debug!(device = %path, error = %err, "could not inspect V4L2 node");
					return None;
				}
			};
			let capabilities = match device.query_caps() {
				Ok(capabilities) => capabilities,
				Err(err) => {
					tracing::debug!(device = %path, error = %err, "could not query V4L2 node");
					return None;
				}
			};
			if !capabilities.capabilities.contains(Flags::VIDEO_CAPTURE)
				|| !capabilities.capabilities.contains(Flags::STREAMING)
			{
				return None;
			}
			// A device with no YUYV or MJPEG would list an id `open` refuses.
			match convertible(&device) {
				Ok(true) => {}
				Ok(false) => {
					tracing::debug!(device = %path, "V4L2 node offers no YUYV or MJPEG");
					return None;
				}
				Err(err) => {
					tracing::debug!(device = %path, error = %err, "could not list V4L2 formats");
					return None;
				}
			}

			let name = node.name().filter(|name| !name.is_empty()).unwrap_or(capabilities.card);
			let kind = kind(&capabilities.driver, node.path());
			Some(super::Camera { id: path, name, kind })
		})
		.collect();
	Ok(cameras)
}

/// What kind of camera a V4L2 node is, as its driver and the kernel's device
/// model say: a driver that makes frames in software is virtual, and a USB
/// camera's port says whether it is wired into the computer or plugged in.
fn kind(driver: &str, path: &std::path::Path) -> Option<super::CameraKind> {
	if VIRTUAL.contains(&driver) {
		return Some(super::CameraKind::Virtual);
	}
	let device = std::fs::canonicalize(
		std::path::Path::new("/sys/class/video4linux")
			.join(path.file_name()?)
			.join("device"),
	)
	.ok()?;
	// A UVC node's device is a USB interface, whose parent is the USB device.
	if !device.to_string_lossy().contains("/usb") {
		return None;
	}
	removable(&std::fs::read_to_string(device.parent()?.join("removable")).ok()?)
}

/// The V4L2 drivers that make frames in software rather than from a sensor.
const VIRTUAL: [&str; 2] = ["vivid", "v4l2 loopback"];

/// A USB device's `removable` attribute as a camera kind: its port is wired
/// into the computer, or one a device is plugged into. Ports the firmware does
/// not describe read `unknown`, which says nothing.
fn removable(value: &str) -> Option<super::CameraKind> {
	match value.trim() {
		"fixed" => Some(super::CameraKind::BuiltIn),
		"removable" => Some(super::CameraKind::External),
		_ => None,
	}
}

/// Whether the device offers a capture format [`Source`] converts.
fn convertible(device: &Device) -> Result<bool, Error> {
	any_convertible(device.formats().map(|format| format.map(|format| format.fourcc)))
}

/// Stops at the first convertible format instead of listing them all.
fn any_convertible(formats: impl IntoIterator<Item = io::Result<FourCC>>) -> Result<bool, Error> {
	for fourcc in formats {
		if Source::from_fourcc(fourcc.map_err(enumeration)?).is_some() {
			return Ok(true);
		}
	}
	Ok(false)
}

/// List the modes a V4L2 camera reports, for the formats this backend converts.
///
/// `VIDIOC_ENUM_FRAMESIZES` and `VIDIOC_ENUM_FRAMEINTERVALS` describe a device
/// without configuring it, which is what makes this answerable before the camera
/// opens. `VIDIOC_S_FMT` cannot: it asks and applies in one step, which is why
/// [`negotiate`] has to probe.
///
/// Only YUYV and MJPEG are enumerated, so what comes back is what [`open`] could
/// negotiate rather than everything the driver advertises. Sizes reported for
/// both formats are merged, and their rates with them: the encoder sees I420
/// either way, so which format carried a mode is not something a caller can act
/// on.
pub(super) fn modes(selector: Option<&str>) -> Result<Vec<Mode>, Error> {
	let (device, _) = open_device(selector)?;
	let mut reported = Vec::new();

	for candidate in Source::ALL {
		let fourcc = candidate.fourcc();
		for size in device.frame_sizes(fourcc) {
			for (width, height) in reported_sizes(size.map_err(enumeration)?) {
				let size = Size::new(width, height);
				reported.push((size, framerates(&device, fourcc, size)?));
			}
		}
	}
	Ok(mode::modes(reported))
}

/// The sizes worth reporting from one `VIDIOC_ENUM_FRAMESIZES` entry.
///
/// A discrete entry is one size. A stepwise or continuous entry describes a
/// whole rectangle of them, which on a driver with a one-pixel step is millions,
/// so only its smallest and largest I420-compatible sizes are reported.
fn reported_sizes(size: FrameSizeEnum) -> Vec<(u32, u32)> {
	let sizes = match size {
		FrameSizeEnum::Discrete(discrete) => vec![(discrete.width, discrete.height)],
		FrameSizeEnum::Stepwise(stepwise) => {
			let Some((min_width, max_width)) = bounds(stepwise.min_width, stepwise.max_width, stepwise.step_width)
			else {
				return Vec::new();
			};
			let Some((min_height, max_height)) = bounds(stepwise.min_height, stepwise.max_height, stepwise.step_height)
			else {
				return Vec::new();
			};
			let smallest = (min_width, min_height);
			let largest = (max_width, max_height);
			if smallest == largest {
				vec![smallest]
			} else {
				vec![smallest, largest]
			}
		}
	};
	sizes
		.into_iter()
		.filter(|&(width, height)| Size::new(width, height).validate("camera resolution").is_ok())
		.collect()
}

/// First and last nonzero even values on the driver's step grid.
pub(super) fn bounds(min: u32, max: u32, step: u32) -> Option<(u32, u32)> {
	if min == max {
		return (min != 0 && min.is_multiple_of(2)).then_some((min, min));
	}
	if min > max || step == 0 {
		return None;
	}
	let mut first = if min == 0 { step } else { min };
	let mut last = min + (max - min) / step * step;
	if !first.is_multiple_of(2) {
		if step.is_multiple_of(2) {
			return None;
		}
		first = first.checked_add(step)?;
	}
	if !last.is_multiple_of(2) {
		last = last.checked_sub(step)?;
	}
	(first <= last).then_some((first, last))
}

fn enumeration(error: io::Error) -> Error {
	Error::SourceUnavailable(format!("V4L2 enumeration: {error}"))
}

/// Exact discrete rates; continuous and stepwise intervals have no finite list.
fn framerates(device: &Device, fourcc: FourCC, size: Size) -> Result<Vec<FrameRate>, Error> {
	let mut rates = Vec::new();
	for interval in device.frame_intervals(fourcc, size.width, size.height) {
		if let FrameIntervalEnum::Discrete(interval) = interval.map_err(enumeration)? {
			rates.push(rate(interval)?);
		}
	}
	Ok(rates)
}

fn rate(interval: kodecs_v4l::Fraction) -> Result<FrameRate, Error> {
	FrameRate::new(interval.denominator, interval.numerator)
		.map_err(|error| Error::codec(anyhow::anyhow!("invalid V4L2 frame interval: {error}")))
}

/// Open a V4L2 camera and stream its frames over a pump thread.
pub(super) async fn open(config: &Config, device: Option<&str>) -> Result<Stream, Error> {
	let config = config.clone();
	let native = if config.preview {
		Config {
			width: None,
			height: None,
			..config.clone()
		}
	} else {
		config.clone()
	};
	// The camera opens on the pump thread, so the selector has to be owned.
	let device = device.map(str::to_string);
	let chan = FrameChannel::new();
	chan.preview(&config);
	let ((geo, color), guard) = pump::spawn(
		chan.clone(),
		move || {
			let camera = Camera::open(&native, device.as_deref())?;
			let geometry = Geometry {
				width: camera.width,
				height: camera.height,
				framerate: camera.framerate,
				label: camera.name.clone(),
			};
			let color = camera.color;
			Ok((camera, (geometry, color)))
		},
		Camera::read,
	)
	.await?;

	Ok(Stream::new(
		chan,
		geo.width,
		geo.height,
		geo.framerate,
		geo.label,
		None,
		Box::new(guard),
	)
	.with_color(color))
}

/// Driver buffers to keep in flight; a small ring lets capture overlap encode.
const BUFFER_COUNT: NonZeroU32 = NonZeroU32::new(4).unwrap();

/// How long one read waits for a frame before it hands control back to the
/// pump, which then checks its stop flag. A camera that opens and never
/// streams would otherwise block the read, and the pump's join, forever.
const READ_TIMEOUT: Duration = Duration::from_secs(1);

/// The negotiated source format, chosen once at open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
	/// Raw 4:2:2; resampled to I420 with no color-space conversion.
	Yuyv,
	/// Motion-JPEG; decoded per frame.
	Mjpeg,
}

impl Source {
	/// Every format we can convert, cheapest first. The order only breaks ties
	/// between modes that fit the requested size and rate equally well.
	const ALL: [Self; 2] = [Self::Yuyv, Self::Mjpeg];

	fn fourcc(self) -> FourCC {
		FourCC::new(match self {
			Self::Yuyv => b"YUYV",
			Self::Mjpeg => b"MJPG",
		})
	}

	fn from_fourcc(fourcc: FourCC) -> Option<Self> {
		Self::ALL.into_iter().find(|source| source.fourcc() == fourcc)
	}

	fn cost(self) -> u8 {
		match self {
			Self::Yuyv => 0,
			Self::Mjpeg => 1,
		}
	}
}

pub(crate) struct Camera {
	stream: MmapStream,
	source: Source,
	width: u32,
	height: u32,
	/// Bytes per row of the YUYV buffer (`bytesperline`); unused for MJPEG.
	stride: u32,
	/// The color space the driver reports for YUYV; `None` for MJPEG, whose
	/// decode labels its own frames.
	color: Option<Color>,
	framerate: Option<FrameRate>,
	name: String,
	/// Damaged frames already logged, out of the stream's running count.
	damaged: u64,
}

impl Camera {
	fn open(config: &Config, selector: Option<&str>) -> Result<Self, Error> {
		let (device, name) = open_device(selector)?;
		let width = config.width.unwrap_or(DEFAULT_WIDTH);
		let height = config.height.unwrap_or(DEFAULT_HEIGHT);

		let (format, source, rate) = negotiate(
			&device,
			&name,
			Request {
				size: Size::new(width, height),
				framerate: config.framerate,
			},
		)?;

		let (width, height, stride) = (format.width, format.height, format.stride);
		let size = Size::new(width, height);
		size.validate("camera resolution")?;
		let color = match source {
			Source::Yuyv => yuyv_color(format.color(), size)?,
			Source::Mjpeg => None,
		};

		let framerate = rate;

		// The stream shares the device's fd, which stays open after `device` drops
		// here; the mmap'd buffers live with the stream.
		let stream = MmapStream::new(&device, BUFFER_COUNT, Some(READ_TIMEOUT))
			.map_err(|error| Error::SourceUnavailable(format!("V4L2 camera {name}: start stream: {error}")))?;

		tracing::info!(device = %name, width, height, ?color, "opened V4L2 capture");
		Ok(Self {
			stream,
			source,
			width,
			height,
			stride,
			color,
			framerate,
			name,
			damaged: 0,
		})
	}

	/// Pull the next frame. Blocks one frame interval, or at most [`READ_TIMEOUT`];
	/// the pump thread calls this in a loop and checks its stop flag between calls.
	///
	/// The stream skips frames the driver flagged as damaged, so none reach the encoder.
	fn read(&mut self) -> Result<pump::Read, Error> {
		// Covers the previous call, whose frame borrowed the stream.
		let damaged = self.stream.damaged_frames();
		if damaged > self.damaged {
			tracing::debug!(device = %self.name, skipped = damaged - self.damaged, total = damaged, "skipped damaged V4L2 frames");
			self.damaged = damaged;
		}

		let (buf, meta) = match self.stream.next_frame() {
			Ok(next) => next,
			// No frame yet. The stream stays open, so a slow camera can still start.
			Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(pump::Read::Idle),
			Err(error) => {
				return Err(Error::SourceUnavailable(format!("V4L2 camera {}: {error}", self.name)));
			}
		};

		let i420 = match self.source {
			Source::Yuyv => {
				let i420 = I420::from_yuyv(buf, self.stride, crate::Size::new(self.width, self.height))?;
				match self.color {
					Some(color) => i420.with_color(color),
					None => i420,
				}
			}
			Source::Mjpeg => I420::from_mjpeg(buf, crate::Size::new(self.width, self.height))?,
		};
		let timestamp = Duration::try_from(meta.timestamp)
			.ok()
			.and_then(|timestamp| u64::try_from(timestamp.as_micros()).ok())
			.and_then(|micros| moq_net::Timestamp::from_micros(micros).ok());
		Ok(match timestamp {
			Some(timestamp) => pump::Read::FrameAt(Surface::I420(i420), timestamp),
			None => pump::Read::Frame(Surface::I420(i420)),
		})
	}
}

/// The color space a driver reports for its YUYV samples, or `None` when it
/// names neither a matrix nor a range, leaving the guess to [`Color::infer`].
///
/// Follows the PipeWire backend's camera policy. The matrix and range decide how
/// the samples decode, and VA-API can only signal the classic SDR pairings, so
/// the primaries follow the matrix: a UVC webcam usually pairs a BT.601 matrix
/// with BT.709 primaries. HDR, wide gamut, and matrices [`Color`] cannot hold are
/// refused rather than labelled as BT.601 or BT.709.
///
/// A default code resolves the way `V4L2_MAP_YCBCR_ENC_DEFAULT` and
/// `V4L2_MAP_QUANTIZATION_DEFAULT` do, and a code without a name counts as one.
fn yuyv_color(reported: Colorimetry, size: Size) -> Result<Option<Color>, Error> {
	let unsupported = || Error::codec(anyhow::anyhow!("unsupported V4L2 camera color {reported:?}"));

	if matches!(
		reported.space,
		Code::Known(ColorSpace::Bt2020 | ColorSpace::DciP3 | ColorSpace::Oprgb)
	) || reported.transfer == Code::Known(Transfer::Pq)
	{
		return Err(unsupported());
	}

	let matrix = match reported.encoding {
		Code::Known(Encoding::Bt601 | Encoding::Xv601 | Encoding::Sycc) => Some(Matrix::Bt601),
		Code::Known(Encoding::Bt709 | Encoding::Xv709) => Some(Matrix::Bt709),
		Code::Known(_) => return Err(unsupported()),
		Code::Default | Code::Unknown(_) => match reported.space {
			Code::Known(ColorSpace::Bt709) => Some(Matrix::Bt709),
			Code::Known(ColorSpace::Smpte240m) => return Err(unsupported()),
			// Sensor samples with no encoding of their own to default to.
			Code::Known(ColorSpace::Raw) => None,
			// sRGB among them, which is what most webcams report.
			Code::Known(_) => Some(Matrix::Bt601),
			Code::Default | Code::Unknown(_) => None,
		},
	};
	let range = match reported.quantization {
		Code::Known(Quantization::Full) => Some(Range::Full),
		Code::Known(Quantization::Limited) => Some(Range::Limited),
		_ if reported.space == Code::Known(ColorSpace::Jpeg) => Some(Range::Full),
		_ => None,
	};
	if matrix.is_none() && range.is_none() {
		return Ok(None);
	}

	let color = match matrix {
		Some(Matrix::Bt601) => Color::BT601,
		Some(_) => Color::BT709,
		None => Color::infer(size),
	};
	Ok(Some(color.with_range(range.unwrap_or(Range::Limited))))
}

/// Open `device`: a bare integer selects `/dev/videoN` by index, anything
/// else is a device path. `None` opens index 0.
fn open_device(device: Option<&str>) -> Result<(Device, String), Error> {
	match device {
		None => {
			let device = Device::new(0).map_err(|error| open_error("/dev/video0", error))?;
			Ok((device, "/dev/video0".to_string()))
		}
		Some(spec) => match spec.parse::<usize>() {
			Ok(index) => {
				let name = format!("/dev/video{index}");
				let device = Device::new(index).map_err(|error| open_error(&name, error))?;
				Ok((device, format!("/dev/video{index}")))
			}
			Err(_) => {
				let device = Device::with_path(spec).map_err(|error| open_error(spec, error))?;
				Ok((device, spec.to_string()))
			}
		},
	}
}

fn open_error(device: &str, error: io::Error) -> Error {
	match error.kind() {
		io::ErrorKind::PermissionDenied => Error::PermissionDenied(format!("{device}: {error}")),
		_ => Error::SourceUnavailable(format!("{device}: {error}")),
	}
}

/// Negotiate the format we can convert to I420 that lands closest to `want`.
///
/// V4L2's non-mutating `VIDIOC_TRY_FMT` is optional, so use the required
/// `VIDIOC_S_FMT`. It asks and applies in one step, substituting the driver's
/// nearest supported mode for anything it doesn't have. Each format we handle
/// is applied in turn and scored against the requested geometry and frame rate, then the
/// winner is applied again to leave the device on it.
///
/// Taking the first reply instead would pin most laptop webcams to VGA: USB
/// bandwidth doesn't fit uncompressed 4:2:2 above that, so they offer YUYV only
/// at small sizes and reach HD through MJPEG alone. Asking such a camera for
/// YUYV at 1080p gets 640x480 back, which is a valid YUYV mode and nowhere near
/// what the caller asked for.
fn negotiate(device: &Device, name: &str, want: Request) -> Result<(Format, Source, Option<FrameRate>), Error> {
	let framerate = want.framerate;
	negotiate_with(name, want, |format| {
		let format = set_format(device, format)?;
		if let Some(fps) = framerate {
			let interval = kodecs_v4l::Fraction::new(fps.denominator(), fps.numerator());
			match device.set_params(&Parameters::new(interval)) {
				Ok(_) => {}
				Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) => {}
				Err(error) => return Err(open_error(name, error)),
			}
		}
		let rate = match device.params() {
			Ok(params) if params.interval.numerator != 0 && params.interval.denominator != 0 => {
				Some(rate(params.interval)?)
			}
			Ok(_) => None,
			Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) => None,
			Err(error) => return Err(open_error(name, error)),
		};
		Ok((format, rate))
	})
}

fn negotiate_with(
	name: &str,
	want: Request,
	mut apply: impl FnMut(Format) -> Result<(Format, Option<FrameRate>), Error>,
) -> Result<(Format, Source, Option<FrameRate>), Error> {
	let mut replies = Vec::with_capacity(Source::ALL.len());
	let mut offered = Vec::new();
	let mut probe_error = None;
	for candidate in Source::ALL {
		let (got, rate) = match apply(Format::new(want.size.width, want.size.height, candidate.fourcc())) {
			Ok(got) => got,
			Err(error) => {
				probe_error = Some(error);
				continue;
			}
		};
		let description = format!("{}x{} {}", got.width, got.height, got.fourcc);
		if !offered.contains(&description) {
			offered.push(description);
		}
		if let Some(source) = Source::from_fourcc(got.fourcc) {
			replies.push((got, source, rate));
		}
	}

	let Some((best, source, _)) = closest(replies, want) else {
		if offered.is_empty() {
			let Some(error) = probe_error else {
				return Err(Error::codec(anyhow::anyhow!("camera {name} has no formats to probe")));
			};
			return Err(error);
		}
		let offered = offered.join(", ");
		let wanted = Source::ALL.map(|source| source.fourcc().to_string()).join(", ");
		return Err(Error::codec(anyhow::anyhow!(
			"camera {name} has no encodable {wanted} mode (the driver returned {offered})"
		)));
	};

	// A successful probe may have left the device on another candidate.
	let (applied, rate) = apply(Format::new(best.width, best.height, best.fourcc))?;
	if applied.fourcc != best.fourcc || applied.width != best.width || applied.height != best.height {
		return Err(Error::codec(anyhow::anyhow!(
			"camera {name} would not re-apply the {}x{} {} mode it just negotiated",
			best.width,
			best.height,
			best.fourcc
		)));
	}
	Ok((applied, source, rate))
}

/// Prefer geometry, then the accepted rate nearest the request, then conversion cost.
fn closest(
	replies: impl IntoIterator<Item = (Format, Source, Option<FrameRate>)>,
	want: Request,
) -> Option<(Format, Source, Option<FrameRate>)> {
	mode::nearest(replies, want, |(format, source, rate)| mode::Candidate {
		size: Size::new(format.width, format.height),
		framerate: *rate,
		cost: source.cost(),
	})
}

fn set_format(device: &Device, format: Format) -> Result<Format, Error> {
	device
		.set_format(&format)
		.map_err(|e| Error::codec(anyhow::anyhow!("V4L2 set format: {e}")))
}

#[cfg(test)]
mod tests {
	use super::*;

	use kodecs_v4l::framesize::{Discrete, Stepwise};

	fn request(width: u32, height: u32) -> Request {
		Request {
			size: Size::new(width, height),
			framerate: None,
		}
	}

	fn reply(width: u32, height: u32, source: Source) -> (Format, Source, Option<FrameRate>) {
		(Format::new(width, height, source.fourcc()), source, None)
	}

	fn stepwise(min: (u32, u32), max: (u32, u32), step: u32) -> FrameSizeEnum {
		FrameSizeEnum::Stepwise(Stepwise {
			min_width: min.0,
			max_width: max.0,
			step_width: step,
			min_height: min.1,
			max_height: max.1,
			step_height: step,
		})
	}

	const SD: Size = Size {
		width: 640,
		height: 480,
	};
	const HD: Size = Size {
		width: 1280,
		height: 720,
	};

	fn reported(space: Code<ColorSpace>, encoding: Code<Encoding>, quantization: Code<Quantization>) -> Colorimetry {
		let mut color = Colorimetry::default();
		color.space = space;
		color.encoding = encoding;
		color.quantization = quantization;
		color
	}

	/// Each case at the size whose guess is the other matrix, so a label that fell
	/// back to [`Color::infer`] fails.
	#[test]
	fn yuyv_color_follows_the_driver() {
		use Code::{Default, Known, Unknown};

		let full = |color: Color| color.with_range(Range::Full);
		for (space, encoding, quantization, size, expected) in [
			// JPEG defaults to full range, unless the driver says otherwise.
			(Known(ColorSpace::Jpeg), Default, Default, HD, full(Color::BT601)),
			(
				Known(ColorSpace::Jpeg),
				Default,
				Known(Quantization::Limited),
				HD,
				Color::BT601,
			),
			(Known(ColorSpace::Smpte170m), Default, Default, HD, Color::BT601),
			(Known(ColorSpace::Bt470bg), Default, Default, HD, Color::BT601),
			(
				Known(ColorSpace::Smpte170m),
				Default,
				Known(Quantization::Full),
				HD,
				full(Color::BT601),
			),
			(Default, Known(Encoding::Bt601), Default, HD, Color::BT601),
			(Known(ColorSpace::Bt709), Default, Default, SD, Color::BT709),
			(
				Default,
				Known(Encoding::Bt709),
				Known(Quantization::Limited),
				SD,
				Color::BT709,
			),
			(
				Known(ColorSpace::Bt709),
				Default,
				Known(Quantization::Full),
				SD,
				full(Color::BT709),
			),
			// BT.601 matrix with BT.709 primaries, spelled out and as sRGB's default.
			(
				Known(ColorSpace::Bt709),
				Known(Encoding::Bt601),
				Default,
				HD,
				Color::BT601,
			),
			(
				Known(ColorSpace::Srgb),
				Known(Encoding::Bt601),
				Default,
				HD,
				Color::BT601,
			),
			(Known(ColorSpace::Srgb), Default, Default, HD, Color::BT601),
			// The matrix wins over the primaries the other way round too.
			(
				Known(ColorSpace::Smpte170m),
				Known(Encoding::Bt709),
				Default,
				SD,
				Color::BT709,
			),
			(
				Known(ColorSpace::Smpte240m),
				Known(Encoding::Bt709),
				Default,
				SD,
				Color::BT709,
			),
			(
				Known(ColorSpace::Srgb),
				Known(Encoding::Sycc),
				Default,
				HD,
				Color::BT601,
			),
			(
				Known(ColorSpace::Bt709),
				Known(Encoding::Xv709),
				Default,
				SD,
				Color::BT709,
			),
			// An unnamed code counts as a default one.
			(Known(ColorSpace::Bt709), Unknown(99), Unknown(99), SD, Color::BT709),
			// A range alone keeps the matrix guessed for the size.
			(Default, Default, Known(Quantization::Full), SD, full(Color::BT601)),
			(
				Known(ColorSpace::Raw),
				Default,
				Known(Quantization::Full),
				HD,
				full(Color::BT709),
			),
		] {
			let reported = reported(space, encoding, quantization);
			assert_eq!(yuyv_color(reported, size).unwrap(), Some(expected), "{reported:?}");
		}
	}

	#[test]
	fn unspecified_yuyv_color_is_left_to_inference() {
		use Code::{Default, Known, Unknown};

		for space in [Default, Unknown(99), Known(ColorSpace::Raw)] {
			for encoding in [Default, Unknown(99)] {
				for quantization in [Default, Unknown(99)] {
					let mut reported = reported(space, encoding, quantization);
					reported.transfer = Known(Transfer::Bt709);
					assert_eq!(yuyv_color(reported, HD).unwrap(), None, "{reported:?}");
				}
			}
		}
	}

	/// Labelling these BT.601 or BT.709 would be false, and VA-API has no other pairing.
	#[test]
	fn unrepresentable_yuyv_color_is_refused() {
		use Code::{Default, Known};

		let mut pq = reported(Known(ColorSpace::Bt709), Default, Default);
		pq.transfer = Known(Transfer::Pq);
		for reported in [
			pq,
			reported(Known(ColorSpace::Bt2020), Default, Default),
			reported(Known(ColorSpace::Bt2020), Known(Encoding::Bt709), Default),
			reported(Known(ColorSpace::DciP3), Default, Default),
			reported(Known(ColorSpace::Oprgb), Default, Default),
			reported(Known(ColorSpace::Smpte240m), Default, Default),
			reported(Known(ColorSpace::Bt709), Known(Encoding::Bt2020), Default),
			reported(Default, Known(Encoding::Bt2020ConstLuma), Default),
			reported(Default, Known(Encoding::Smpte240m), Default),
		] {
			assert!(yuyv_color(reported, HD).is_err(), "{reported:?}");
		}
	}

	/// A discrete entry is the one mode it names.
	#[test]
	fn a_discrete_frame_size_is_reported_as_itself() {
		let size = FrameSizeEnum::Discrete(Discrete {
			width: 1280,
			height: 720,
		});
		assert_eq!(reported_sizes(size), vec![(1280, 720)]);
	}

	#[test]
	fn unencodable_frame_sizes_are_not_reported() {
		for (width, height) in [(0, 480), (640, 0), (641, 480), (640, 481)] {
			assert!(reported_sizes(FrameSizeEnum::Discrete(Discrete { width, height })).is_empty());
		}
	}

	#[test]
	fn rates_preserve_fractional_and_sub_one_fps_intervals() {
		let ntsc = rate(kodecs_v4l::Fraction::new(1001, 30000)).unwrap();
		assert_eq!(ntsc.numerator(), 30000);
		assert_eq!(ntsc.rounded(), 30);
		assert_eq!(ntsc.denominator(), 1001);
		let slow = rate(kodecs_v4l::Fraction::new(2, 1)).unwrap();
		assert_eq!(slow.numerator(), 1);
		assert_eq!(slow.rounded(), 1);
		assert_eq!(slow.denominator(), 2);
		assert!(slow < ntsc);
		assert!(rate(kodecs_v4l::Fraction::new(0, 30)).is_err());
		assert!(rate(kodecs_v4l::Fraction::new(1, 0)).is_err());
	}

	#[test]
	fn equivalent_rates_deduplicate_and_sort_numerically() {
		use std::collections::BTreeSet;

		let rates: BTreeSet<_> = [(1001, 30000), (1, 30), (2, 60), (2, 1)]
			.into_iter()
			.map(|(n, d)| rate(kodecs_v4l::Fraction::new(n, d)).unwrap())
			.collect();
		assert_eq!(rates.len(), 3);
		assert_eq!(*rates.last().unwrap(), rate(kodecs_v4l::Fraction::new(1, 30)).unwrap());
		assert_eq!(*rates.first().unwrap(), rate(kodecs_v4l::Fraction::new(2, 1)).unwrap());
	}

	#[test]
	fn negotiation_selects_and_reapplies_the_format_accepting_the_requested_rate() {
		let mut formats = Vec::new();
		let want = Request {
			size: Size::new(1280, 720),
			framerate: Some(FrameRate::new(60, 1).unwrap()),
		};
		let (_, source, accepted) = negotiate_with("camera", want, |format| {
			formats.push(format.fourcc);
			let fps = if format.fourcc == Source::Yuyv.fourcc() { 30 } else { 60 };
			Ok((format, Some(rate(kodecs_v4l::Fraction::new(1, fps)).unwrap())))
		})
		.unwrap();
		assert_eq!(source, Source::Mjpeg);
		assert_eq!(accepted.unwrap().rounded(), 60);
		assert_eq!(
			formats,
			[Source::Yuyv.fourcc(), Source::Mjpeg.fourcc(), Source::Mjpeg.fourcc()]
		);
	}

	/// A one-pixel step over a 4K range is 8 million modes, and reporting them
	/// would say nothing the two corners do not.
	#[test]
	fn a_stepwise_frame_size_is_reported_as_its_corners() {
		let size = stepwise((32, 32), (3840, 2160), 1);
		assert_eq!(reported_sizes(size), vec![(32, 32), (3840, 2160)]);
	}

	/// A range whose corners coincide is one mode, not the same one twice.
	#[test]
	fn a_stepwise_frame_size_of_one_mode_is_reported_once() {
		let size = stepwise((640, 480), (640, 480), 1);
		assert_eq!(reported_sizes(size), vec![(640, 480)]);
	}

	#[test]
	fn stepwise_sizes_keep_even_interior_endpoints() {
		assert_eq!(
			reported_sizes(stepwise((1, 1), (1919, 1079), 1)),
			vec![(2, 2), (1918, 1078)]
		);
		assert_eq!(reported_sizes(stepwise((1, 1), (20, 20), 3)), vec![(4, 4), (16, 16)]);
		assert_eq!(reported_sizes(stepwise((0, 0), (3, 3), 1)), vec![(2, 2)]);
		assert!(reported_sizes(stepwise((1, 1), (19, 19), 2)).is_empty());
	}

	#[test]
	fn stepwise_bounds_match_the_enumerated_grid() {
		for min in 0..8 {
			for max in min..16 {
				for step in 1..8 {
					let values: Vec<_> = (min..=max)
						.step_by(step as usize)
						.filter(|value| *value != 0 && value % 2 == 0)
						.collect();
					let expected = values.first().zip(values.last()).map(|(&first, &last)| (first, last));
					assert_eq!(bounds(min, max, step), expected, "{min}..={max}, step {step}");
				}
			}
		}
		assert_eq!(bounds(u32::MAX - 4, u32::MAX, 3), Some((u32::MAX - 1, u32::MAX - 1)));
		assert_eq!(bounds(0, u32::MAX, u32::MAX), None);
		assert_eq!(bounds(2, 2, 0), Some((2, 2)));
		assert_eq!(bounds(2, 4, 0), None);
		assert_eq!(bounds(4, 2, 1), None);
	}

	/// The case that motivates scoring at all, taken from a real UVC webcam:
	/// YUYV tops out at VGA while MJPEG reaches 720p, so a 720p request has to
	/// land on MJPEG even though YUYV is probed first and answers successfully.
	#[test]
	fn prefers_the_nearer_mode_over_the_cheaper_one() {
		let replies = [reply(640, 480, Source::Yuyv), reply(1280, 720, Source::Mjpeg)];
		let (format, source, _) = closest(replies, request(1280, 720)).expect("a reply is usable");
		assert_eq!(source, Source::Mjpeg);
		assert_eq!((format.width, format.height), (1280, 720));
	}

	/// When both formats reach the requested size, the cheaper one wins regardless
	/// of probe order: YUYV resamples, MJPEG costs a full JPEG decode per frame.
	#[test]
	fn breaks_ties_toward_the_cheaper_format() {
		let replies = [reply(640, 480, Source::Mjpeg), reply(640, 480, Source::Yuyv)];
		let (_, source, _) = closest(replies, request(640, 480)).expect("a reply is usable");
		assert_eq!(source, Source::Yuyv);
	}

	/// An exact odd mode cannot feed I420, so a nearby even mode has to win rather
	/// than letting `Camera::open` reject the selected result.
	#[test]
	fn ignores_a_nearer_mode_the_pipeline_cannot_encode() {
		let replies = [reply(1279, 719, Source::Mjpeg), reply(1280, 720, Source::Yuyv)];
		let (format, source, _) = closest(replies, request(1279, 719)).expect("an even reply is usable");
		assert_eq!(source, Source::Yuyv);
		assert_eq!((format.width, format.height), (1280, 720));
	}

	/// A YUYV-only driver may reject MJPEG instead of substituting its supported
	/// mode, which must not discard the valid reply from the first probe.
	#[test]
	fn keeps_a_valid_mode_when_another_probe_fails() {
		let mut calls = 0;
		let (format, source, _) = negotiate_with("camera", request(640, 480), |requested| {
			calls += 1;
			match calls {
				1 => Ok((Format::new(640, 480, Source::Yuyv.fourcc()), None)),
				2 => Err(Error::codec(anyhow::anyhow!("MJPEG is unsupported"))),
				3 => Ok((requested, None)),
				_ => panic!("unexpected format probe"),
			}
		})
		.expect("the YUYV reply is usable");

		assert_eq!(calls, 3);
		assert_eq!(source, Source::Yuyv);
		assert_eq!((format.width, format.height), (640, 480));
	}

	/// When every candidate is rejected, preserve the last real driver error.
	#[test]
	fn returns_an_error_when_every_probe_fails() {
		let mut calls = 0;
		let error = negotiate_with("camera", request(640, 480), |_| {
			calls += 1;
			Err(Error::codec(anyhow::anyhow!("probe {calls} failed")))
		})
		.expect_err("no format probe succeeded");

		assert_eq!(calls, Source::ALL.len());
		assert_eq!(error.to_string(), "probe 2 failed");
	}

	/// Zero and odd dimensions cannot feed I420, so they leave nothing to score.
	#[test]
	fn no_usable_reply_is_none() {
		let replies = [reply(0, 720, Source::Yuyv), reply(1279, 719, Source::Mjpeg)];
		assert!(closest(replies, request(1280, 720)).is_none());
	}

	#[test]
	fn only_devices_offering_a_converted_format_are_cameras() {
		let offers = |formats: &[&[u8; 4]]| any_convertible(formats.iter().map(|format| Ok(FourCC::new(format))));
		assert!(!offers(&[]).unwrap());
		assert!(!offers(&[b"NV12", b"RGB3"]).unwrap());
		assert!(offers(&[b"NV12", b"MJPG"]).unwrap());
		assert!(offers(&[b"YUYV"]).unwrap());

		let failed = || Err(io::Error::from_raw_os_error(libc::EIO));
		assert!(any_convertible([failed()]).is_err());
		// A format past the one that settles it is never read.
		assert!(any_convertible([Ok(FourCC::new(b"YUYV")), failed()]).unwrap());
	}

	/// Every format we advertise round-trips through its fourcc, which is what
	/// lets `negotiate` recognize the driver's substitution.
	#[test]
	fn fourcc_round_trips() {
		for source in Source::ALL {
			assert_eq!(Source::from_fourcc(source.fourcc()), Some(source));
		}
		assert_eq!(Source::from_fourcc(FourCC::new(b"GREY")), None);
	}

	/// Against the kernel's `vivid` virtual capture driver, which nightly loads
	/// with `modprobe vivid`; run with `just rs v4l2`. Its default input is a
	/// webcam with discrete sizes and rates in raw formats only, so these cover
	/// the YUYV path; MJPEG decode is tested on a fixture in `frame`.
	mod vivid {
		use super::*;

		/// Frames to stream per open, enough to cycle the driver's buffer ring.
		const FRAMES: usize = BUFFER_COUNT.get() as usize * 2;

		/// The `vivid` capture node, found by driver name rather than a fixed
		/// `/dev/videoN`, which depends on what else the host has. A host without
		/// one skips, unless CI_STRICT makes that a failure.
		fn node() -> Option<String> {
			let node = cameras().expect("list V4L2 cameras").into_iter().find_map(|camera| {
				let device = Device::with_path(&camera.id).ok()?;
				(device.query_caps().ok()?.driver == "vivid").then_some(camera.id)
			});
			if node.is_none() {
				assert!(
					std::env::var_os("CI_STRICT").is_none(),
					"no vivid capture node; load it with `sudo modprobe vivid`"
				);
				eprintln!("skipping: no vivid capture node; load it with `sudo modprobe vivid`");
			}
			node
		}

		fn config(width: u32, height: u32) -> Config {
			Config {
				width: Some(width),
				height: Some(height),
				..Default::default()
			}
		}

		/// Stream [`FRAMES`] frames and check each converted to the negotiated size.
		fn stream(camera: &mut Camera) {
			let size = Size::new(camera.width, camera.height);
			for index in 0..FRAMES {
				let surface = match camera.read().expect("read a frame") {
					pump::Read::Frame(surface) | pump::Read::FrameAt(surface, _) => surface,
					_ => panic!("frame {index}: V4L2 never idles or ends a live capture"),
				};
				let Surface::I420(frame) = surface else {
					panic!("frame {index}: V4L2 capture converts to I420");
				};
				assert_eq!(frame.size(), size, "frame {index}");
				assert_eq!(frame.data().len(), I420::len(size).unwrap(), "frame {index}");
				// The driver reports sRGB with a default encoding, so BT.601.
				assert_eq!(frame.color(), Some(Color::BT601), "frame {index}");
			}
		}

		#[test]
		#[ignore = "needs the vivid kernel module; run with just rs v4l2 (also run nightly)"]
		fn enumerates_formats_sizes_and_rates() {
			let Some(node) = node() else { return };
			let device = Device::with_path(&node).unwrap();
			let caps = device.query_caps().unwrap();
			assert!(caps.capabilities.contains(Flags::VIDEO_CAPTURE | Flags::STREAMING));

			let formats: Vec<_> = device.formats().map(|format| format.unwrap().fourcc).collect();
			assert!(formats.contains(&Source::Yuyv.fourcc()), "{formats:?}");
			assert!(convertible(&device).unwrap());

			let sizes: Vec<_> = device.frame_sizes(Source::Yuyv.fourcc()).map(Result::unwrap).collect();
			assert!(
				sizes.iter().all(|size| matches!(size, FrameSizeEnum::Discrete(_))),
				"the webcam input lists discrete sizes: {sizes:?}"
			);
			let vga = Size::new(640, 480);
			assert!(
				sizes.iter().any(|size| matches!(
					size,
					FrameSizeEnum::Discrete(size) if (size.width, size.height) == (vga.width, vga.height)
				)),
				"{sizes:?}"
			);
			assert!(!framerates(&device, Source::Yuyv.fourcc(), vga).unwrap().is_empty());

			let modes = modes(Some(&node)).unwrap();
			let mode = modes
				.iter()
				.find(|mode| (mode.width, mode.height) == (vga.width, vga.height))
				.expect("a VGA mode");
			assert!(mode.max_framerate().is_some(), "{mode:?}");
		}

		/// Negotiate, MMAP-stream, close, and reopen at another size: the close
		/// has to release the buffers, or the second `VIDIOC_REQBUFS` fails EBUSY.
		#[test]
		#[ignore = "needs the vivid kernel module; run with just rs v4l2 (also run nightly)"]
		fn streams_yuyv_then_reopens() {
			let Some(node) = node() else { return };
			for (width, height) in [(640, 480), (1280, 720), (640, 480)] {
				let mut camera = Camera::open(&config(width, height), Some(&node)).expect("open vivid");
				assert_eq!(camera.source, Source::Yuyv);
				assert_eq!((camera.width, camera.height), (width, height));
				stream(&mut camera);
			}
		}

		/// The same through the public API: the pump thread opens the camera, and
		/// dropping the stream joins it and closes the device.
		#[tokio::test]
		#[ignore = "needs the vivid kernel module; run with just rs v4l2 (also run nightly)"]
		async fn streams_through_the_pump() {
			let Some(node) = node() else { return };
			for _ in 0..2 {
				let mut capture = open(&config(640, 480), Some(&node)).await.expect("open vivid");
				assert_eq!((capture.width(), capture.height()), (640, 480));
				assert_eq!(capture.color(), Some(Color::BT601));
				for index in 0..FRAMES {
					let frame = capture.read().await.expect("read").expect("a live stream");
					assert_eq!(frame.size(), Size::new(640, 480), "frame {index}");
					assert_eq!(frame.surface.color(), capture.color(), "frame {index}");
				}
			}
		}
	}
}
