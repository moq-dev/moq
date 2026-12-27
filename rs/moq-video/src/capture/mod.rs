//! Surface capture. [`Config`] is shared; the implementation is per-platform and
//! per-source:
//! - macOS camera -> AVFoundation, screen -> ScreenCaptureKit, both yielding
//!   zero-copy `CVPixelBuffer` surfaces straight to VideoToolbox.
//! - iOS (`capture` feature) camera -> AVFoundation, this app's own screen ->
//!   ReplayKit, the same zero-copy surfaces. A camera reports the turn that
//!   shows its pictures upright as the phone rotates.
//! - Linux camera -> native V4L2 (YUYV / MJPEG -> CPU I420), or a PipeWire
//!   camera node (`pipewire` feature), X11 display and window -> X11, and a
//!   system-picked screen or window -> xdg-desktop-portal + PipeWire (`pipewire`
//!   feature).
//! - Windows camera -> native Media Foundation (`IMFSourceReader`), display and
//!   window -> Windows.Graphics.Capture (GPU NV12, Windows 10 2004 or newer).
//!
//! [`encode::publish_capture`](crate::encode::publish_capture) consumes [`Config`].

use std::sync::Arc;

use crate::{Error, Frame, FrameRate, Output};

mod channel;
use channel::FrameChannel;

pub mod cursor;

/// Type-erased keep-alive for a capture backend, dropped to release the device.
#[cfg(not(target_os = "ios"))]
type Keepalive = Box<dyn std::any::Any + Send>;
#[cfg(target_os = "ios")]
type Keepalive = Box<dyn std::any::Any>;

#[cfg(apple_capture)]
mod avfoundation;
#[cfg(target_os = "macos")]
mod screencapture;
#[cfg(apple_capture)]
mod surface;
// This app's own screen through ReplayKit, on iOS.
#[cfg(ios_capture)]
mod replaykit;

// Native V4L2 camera capture on Linux.
#[cfg(target_os = "linux")]
mod v4l2;
// Shared camera mode selection.
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod mode;
// Native X11 display and window capture, including the portal fallback.
#[cfg(target_os = "linux")]
mod x11;

// Portal + PipeWire screen capture and PipeWire camera capture on Linux.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod pipewire;

#[cfg(any(all(target_os = "linux", feature = "pipewire"), test))]
pub mod portal;

// Native Media Foundation camera capture on Windows.
#[cfg(target_os = "windows")]
mod mediafoundation;

// The WGC notification state and selector tests also run on headless hosts.
#[cfg(any(target_os = "windows", test))]
mod wgc;

// Blocking-device -> async-channel bridge used by V4L2 / Media Foundation.
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod pump;

// Geometry debounce shared by the X11 and Windows window backends. The state
// machine is platform independent, so it is also built under `cfg(test)` to
// keep its tests running on every host.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
mod settle;

/// What to capture, selected by a native identifier or the system picker.
///
/// The identifiers come from [`cameras`], [`displays`], [`windows`], and
/// [`apps`]; each listed item's `source()` builds the matching variant.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
	/// A camera / webcam. `None` opens the default camera, the back camera on
	/// an iPhone.
	///
	/// The identifiers from [`cameras`] are an AVFoundation `uniqueID` on macOS
	/// and iOS, a Media Foundation symbolic link on Windows, and on Linux a `/dev/videoN`
	/// path or, with the `pipewire` feature, a `pipewire:<node name>` id. Bare
	/// numeric indices remain accepted on Linux and Windows.
	///
	/// With the `pipewire` feature, Linux lists a webcam that a PipeWire node
	/// fronts by the node's id, since PipeWire shares the camera with other
	/// clients while a V4L2 open holds it exclusively. Only devices no node
	/// fronts list as `/dev/videoN`. `pipewire` alone opens the listed camera
	/// with the highest session priority, which the session manager treats as
	/// default.
	///
	/// The id picks the backend: a `/dev/videoN` path always opens V4L2, listed
	/// or not, so an id saved from an earlier listing keeps working, and a
	/// `pipewire` id always opens PipeWire.
	///
	/// With the `pipewire` feature, `None` opens PipeWire's default camera when
	/// PipeWire lists a camera, and `/dev/video0` otherwise, such as on a host
	/// without a PipeWire session. Inside a sandbox (Flatpak or Snap) it always
	/// goes through the camera portal. Without the feature, `None` opens
	/// `/dev/video0`.
	Camera(Option<String>),

	/// A whole display. [`DisplaySelection::default`] opens the main display.
	///
	/// The id is the opaque value [`displays`] reports. Linux supports X11
	/// displays only, including XWayland's `x11:` ids; on Wayland the main
	/// display and any other id are refused, so ask the system picker with
	/// `Source::Portal` instead.
	///
	/// On iOS the main display is this app's own screen, captured through
	/// ReplayKit after the user agrees to a system prompt; no other id exists.
	/// It pauses while the app is in the background and resumes on return; a
	/// call or lock that stops ReplayKit ends it with its error instead.
	Display(DisplaySelection),

	/// A single window, by the id [`windows`] reports. Supported on macOS,
	/// Windows, and X11.
	Window(String),

	/// Every window belonging to one application, by the id [`apps`] reports
	/// (a bundle identifier). Windows that open later are included. macOS only.
	App(String),

	/// A screen or window chosen through the Linux system picker.
	///
	/// Clone the selection to reopen the same source, as an on-demand capture
	/// does for each viewer; create a new one to ask for a different source.
	/// Restoration depends on compositor support.
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	Portal(portal::Selection),

	/// A screen or window on a Linux portal session the caller already started,
	/// so one consent dialog can cover both seeing and controlling it.
	///
	/// [`Config::cursor`] must match the session's
	/// [cursor mode](portal::CursorMode): [`Cursor::Drawn`] needs `Embedded`,
	/// [`Cursor::Hidden`] needs `Hidden` or `Metadata`, and [`Cursor::Separate`]
	/// needs `Metadata`.
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	PortalSession(portal::Session),
}

/// The default camera, matching the historical `Config::default()`.
impl Default for Source {
	fn default() -> Self {
		Self::Camera(None)
	}
}

impl Source {
	/// A short human-readable name for the source, used in logs and as the
	/// captured device label.
	///
	/// ScreenCaptureKit and WGC serve multiple source kinds, so they name the
	/// source from the config. The other backends label a stream
	/// with the device they resolved (`/dev/video0`, a Media Foundation friendly
	/// name), which the config doesn't know.
	#[cfg(any(target_os = "macos", target_os = "windows", ios_capture, test))]
	pub(crate) fn label(&self) -> String {
		match self {
			Self::Camera(None) => "camera".to_string(),
			Self::Camera(Some(id)) => format!("camera:{id}"),
			Self::Display(selection) => match &selection.id {
				None => "display".to_string(),
				Some(id) => format!("display:{}", id.strip_prefix("display:").unwrap_or(id)),
			},
			Self::Window(id) => format!("window:{}", id.strip_prefix("window:").unwrap_or(id)),
			Self::App(id) => format!("app:{id}"),
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			Self::Portal(selection) => format!("portal:{:?}", selection.kind()),
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			Self::PortalSession(session) => format!("portal:{}", session.stream().node_id),
		}
	}
}

/// Which display [`Source::Display`] captures.
///
/// `#[non_exhaustive]`: build it with [`DisplaySelection::new`] or
/// [`DisplaySelection::default`], so a capture option can join it without
/// breaking callers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DisplaySelection {
	/// The opaque id [`displays`] reports. `None` selects the main display.
	pub id: Option<String>,
	/// Leave out every window of the current process, including ones it opens
	/// after the capture starts, showing whatever is behind them. Defaults to
	/// `false`, which captures the whole display.
	///
	/// macOS only: elsewhere [`open`] fails with [`Error::Unsupported`] before
	/// it starts the capture. On macOS it fails with [`Error::SourceUnavailable`]
	/// when the system does not list this process among its applications, rather
	/// than capture windows it was asked to leave out.
	pub exclude_self: bool,
}

impl DisplaySelection {
	/// Select the display with this id, as [`displays`] reports it.
	pub fn new(id: impl Into<String>) -> Self {
		Self {
			id: Some(id.into()),
			..Default::default()
		}
	}

	/// Refuse an option this display backend cannot apply. `excludes_self` is
	/// whether it can leave out this process's windows.
	fn validate(&self, excludes_self: bool) -> Result<(), Error> {
		if self.exclude_self && !excludes_self {
			return Err(Error::Unsupported(
				"excluding this process's windows from a display capture".to_string(),
			));
		}
		Ok(())
	}
}

/// A camera reported by [`cameras`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Camera {
	/// Opaque identifier: pass to [`Source::Camera`].
	pub id: String,
	/// Human-readable name, e.g. "FaceTime HD Camera".
	pub name: String,
}

impl Camera {
	/// The [`Source`] that captures this camera.
	pub fn source(&self) -> Source {
		Source::Camera(Some(self.id.clone()))
	}
}

/// A capture mode a source reports: one frame size and its exact frame rates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mode {
	/// Frame width in pixels.
	pub width: u32,
	/// Frame height in pixels.
	pub height: u32,
	/// The exact frame rates offered at this size, highest first.
	///
	/// Empty when the driver describes a continuous range instead of listing
	/// rates, or cannot enumerate intervals for this size.
	pub framerates: Vec<FrameRate>,
}

impl Mode {
	/// The highest rate this mode offers, or `None` when the driver listed none.
	pub fn max_framerate(&self) -> Option<FrameRate> {
		self.framerates.first().copied()
	}
}

/// A display reported by [`displays`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Display {
	/// Opaque identifier: pass to [`Source::Display`].
	pub id: String,
	/// Human-readable name, e.g. "Display 1".
	pub name: String,
	/// Width in the platform's desktop coordinate space: points on macOS and
	/// desktop pixels on Windows and X11.
	pub width: u32,
	/// Height in the platform's desktop coordinate space: points on macOS and
	/// desktop pixels on Windows and X11.
	pub height: u32,
}

impl Display {
	/// The [`Source`] that captures this display.
	pub fn source(&self) -> Source {
		Source::Display(DisplaySelection::new(self.id.clone()))
	}
}

/// A window reported by [`windows`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Window {
	/// Opaque identifier: pass to [`Source::Window`].
	pub id: String,
	/// The window title, empty if it has none.
	pub title: String,
	/// The name of the application owning the window.
	pub app: String,
	/// Width in platform window coordinates: points on macOS and pixels on
	/// Windows and X11.
	pub width: u32,
	/// Height in platform window coordinates: points on macOS and pixels on
	/// Windows and X11.
	pub height: u32,
}

impl Window {
	/// The [`Source`] that captures this window.
	pub fn source(&self) -> Source {
		Source::Window(self.id.clone())
	}
}

/// An application reported by [`apps`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct App {
	/// Bundle identifier: pass to [`Source::App`].
	pub id: String,
	/// Human-readable name, e.g. "Safari".
	pub name: String,
}

impl App {
	/// The [`Source`] that captures every window of this application.
	pub fn source(&self) -> Source {
		Source::App(self.id.clone())
	}
}

/// Capture configuration. All fields are hints; the backend picks the closest
/// supported mode.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields, so
/// new options can be added without breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// What to capture.
	pub source: Source,
	/// Preferred output width in pixels.
	pub width: Option<u32>,
	/// Preferred output height in pixels.
	pub height: Option<u32>,
	/// Preferred exact frame rate.
	pub framerate: Option<FrameRate>,
	/// What happens to the mouse cursor. Cameras have none, so they ignore it but
	/// refuse [`Cursor::Separate`]. Defaults to [`Cursor::Drawn`].
	pub cursor: Cursor,
	/// Where captured pixels live. Defaults to [`Output::Native`]: whatever the
	/// platform captures into, a GPU surface or CPU pixels.
	pub output: Output,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			source: Source::default(),
			width: None,
			height: None,
			framerate: None,
			cursor: Cursor::default(),
			output: Output::Native,
		}
	}
}

/// What a screen, window, or app capture does with the mouse cursor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Cursor {
	/// Drawn into each frame where it sits.
	#[default]
	Drawn,
	/// Left out of the frames.
	Hidden,
	/// Left out of the frames and reported beside them, through
	/// [`Stream::cursor`], so a viewer can draw it without waiting for a frame.
	///
	/// [`open`] fails with [`Error::Unsupported`] where the system cannot report
	/// the cursor's position and shape:
	/// - A camera, and iOS, have no cursor.
	/// - On X11, the server needs the XFixes extension. XWayland's `x11:` ids are
	///   refused, since it only sees the pointer over its own windows.
	/// - A desktop portal needs the metadata cursor mode, which GNOME and KDE
	///   have and wlroots does not. A caller's own session must have been started
	///   with it.
	/// - macOS reports other applications' cursors only through a deprecated API,
	///   so a later version may refuse this.
	Separate,
}

impl Cursor {
	/// Whether the platform should draw the cursor into the frame. iOS has no
	/// cursor to draw.
	#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
	pub(crate) fn drawn(self) -> bool {
		match self {
			Self::Drawn => true,
			Self::Hidden | Self::Separate => false,
		}
	}
}

/// A live, async frame source opened via [`open`].
///
/// Every backend delivers frames through the same latest-frame channel, so the
/// consumer just `read().await`s regardless of platform. Dropping the stream
/// releases the device (stops the macOS `AVCaptureSession`, joins the V4L2 /
/// Media Foundation pump thread). That is the whole point: because `read` is a
/// real await, cancelling the capture future drops this and the camera turns off
/// promptly, with no blocking task left pinned to the runtime.
pub struct Stream {
	chan: Arc<FrameChannel>,
	width: u32,
	height: u32,
	framerate: Option<FrameRate>,
	color: Option<crate::Color>,
	label: String,
	/// [`Config::output`], applied to each frame as it is read.
	output: Output,
	/// First frame captured during [`open`] (some backends learn their geometry
	/// only from a frame); returned by the first [`read`](Self::read).
	pending: Option<Frame>,
	/// The turn that shows the pictures upright, as the backend follows it, or
	/// `None` when the backend reports none.
	rotation: Option<Arc<Rotation>>,
	/// The pointer of a [`Cursor::Separate`] capture.
	cursor: Option<cursor::Consumer>,
	/// Follows that pointer, on a system whose frames do not carry it.
	#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
	_sampler: Option<cursor::Sampler>,
	/// The stream the portal described, for a portal capture.
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	portal: Option<portal::Stream>,
	/// Keeps the backend alive and releases it on drop. Type-erased because it
	/// differs per platform (objc session + delegate, or pump-thread guard).
	_backend: Keepalive,
}

/// The clockwise quarter turns that show a source's pictures upright, which a
/// backend updates from its own thread as the device turns.
#[derive(Debug, Default)]
pub(crate) struct Rotation(std::sync::atomic::AtomicU8);

impl Rotation {
	/// Follow a clockwise turn in degrees, rounded to the nearest quarter. A
	/// non-finite angle, which no system reports, is ignored.
	#[cfg_attr(
		not(any(ios_capture, test)),
		expect(dead_code, reason = "only iOS backends report a turn")
	)]
	pub(crate) fn set(&self, degrees: f64) {
		if !degrees.is_finite() {
			return;
		}
		let quarters = (degrees / 90.0).round().rem_euclid(4.0) as u8;
		self.0.store(quarters, std::sync::atomic::Ordering::Relaxed);
	}

	/// The turn in degrees: 0, 90, 180, or 270.
	pub(crate) fn degrees(&self) -> u16 {
		u16::from(self.0.load(std::sync::atomic::Ordering::Relaxed)) * 90
	}
}

impl Stream {
	/// Build a stream from a backend's channel, geometry, and keep-alive guard.
	fn new(
		chan: Arc<FrameChannel>,
		width: u32,
		height: u32,
		framerate: Option<FrameRate>,
		label: String,
		pending: Option<Frame>,
		backend: Keepalive,
	) -> Self {
		let color = pending.as_ref().and_then(|frame| frame.surface.color());
		Self {
			chan,
			width,
			height,
			framerate,
			color,
			label,
			output: Output::Native,
			pending,
			rotation: None,
			cursor: None,
			#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
			_sampler: None,
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			portal: None,
			_backend: backend,
		}
	}

	/// Report the turn `rotation` follows.
	#[cfg(any(apple_capture, all(test, feature = "openh264")))]
	fn with_rotation(mut self, rotation: Arc<Rotation>) -> Self {
		self.rotation = Some(rotation);
		self
	}

	/// Report the pointer by sampling it, for a system whose frames do not carry
	/// it. `open` runs on the sampling thread and returns the sampling function.
	#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
	async fn sample_cursor<S>(mut self, open: impl FnOnce() -> Result<S, Error> + Send + 'static) -> Result<Self, Error>
	where
		S: FnMut() -> Result<Option<cursor::Pointer>, Error>,
	{
		let (sampler, cursor) = cursor::Sampler::spawn(self.chan.clone(), open).await?;
		self.cursor = Some(cursor);
		self._sampler = Some(sampler);
		Ok(self)
	}

	/// The clockwise turn in degrees (0, 90, 180, or 270) that shows the
	/// pictures upright as of now, changing as the device turns; `None` from
	/// every backend but the iOS camera, which reports no turn.
	pub(crate) fn rotation(&self) -> Option<u16> {
		self.rotation.as_ref().map(|rotation| rotation.degrees())
	}

	/// Await the next frame, or `None` once the source ends.
	///
	/// `None` is recoverable: the source stopped for a benign reason (it
	/// resized, the compositor renegotiated the format, the device went idle)
	/// and reopening is expected to work. An `Err` is terminal for this
	/// selection: the source is gone or was refused.
	///
	/// Dropping this future cancels only the pending read. Dropping the stream
	/// releases the capture source.
	pub async fn read(&mut self) -> Result<Option<Frame>, Error> {
		let frame = match self.pending.take() {
			Some(frame) => frame,
			None => match self.chan.recv().await? {
				Some(frame) => frame,
				None => return Ok(None),
			},
		};
		let surface = self.output.convert(frame.surface)?;
		Ok(Some(Frame::new(frame.timestamp, surface)))
	}

	/// How many captured frames no [`read`](Self::read) returned, because a newer one replaced
	/// them while the reader was busy.
	pub(crate) fn skipped(&self) -> u64 {
		self.chan.skipped()
	}

	/// Width of the captured frames in pixels.
	pub fn width(&self) -> u32 {
		self.width
	}

	/// Height of the captured frames in pixels.
	pub fn height(&self) -> u32 {
		self.height
	}

	/// The negotiated frame rate, or `None` if the source doesn't report one.
	pub fn framerate(&self) -> Option<FrameRate> {
		self.framerate
	}

	/// The first frame's declared color space, when its capture backend knows it.
	pub fn color(&self) -> Option<crate::Color> {
		self.color
	}

	/// Human-readable label for the selected capture source.
	pub fn label(&self) -> &str {
		&self.label
	}

	/// The pointer over the captured area, in the frames' pixels and on their
	/// timeline. `None` unless [`Config::cursor`] is [`Cursor::Separate`].
	///
	/// It moves between frames, so read it from a task of its own.
	pub fn cursor(&self) -> Option<cursor::Consumer> {
		self.cursor.clone()
	}

	/// The portal's description of the captured stream, whose
	/// [`mapping_id`](portal::Stream::mapping_id),
	/// [`position`](portal::Stream::position), and [`size`](portal::Stream::size)
	/// place the frames in the compositor's coordinate space. `None` unless the
	/// source is [`Source::Portal`] or [`Source::PortalSession`].
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	pub fn portal(&self) -> Option<&portal::Stream> {
		self.portal.as_ref()
	}

	/// Current time in this stream's private capture timeline.
	pub(crate) fn now(&self) -> moq_net::Timestamp {
		self.chan.now()
	}
}

/// A test-driven capture device: fixtures push frames at explicit acquisition
/// instants or device timestamps, standing in for a camera behind a [`Stream`].
#[cfg(all(test, feature = "openh264"))]
pub(crate) struct Synthetic {
	chan: Arc<FrameChannel>,
	/// The turn a phone reports, for a device opened [turning](Self::open_turning).
	rotation: Option<Arc<Rotation>>,
}

#[cfg(all(test, feature = "openh264"))]
impl Synthetic {
	/// Open a synthetic device with the given geometry, returning it and the stream reading it.
	pub(crate) fn open(size: crate::Size, framerate: FrameRate) -> (Self, Stream) {
		let chan = FrameChannel::new();
		let stream = Stream::new(
			chan.clone(),
			size.width,
			size.height,
			Some(framerate),
			"synthetic".to_string(),
			None,
			Box::new(()),
		);
		(Self { chan, rotation: None }, stream)
	}

	/// [`open`](Self::open) a device that reports its turn, as an iPhone's camera does.
	pub(crate) fn open_turning(size: crate::Size, framerate: FrameRate) -> (Self, Stream) {
		let (mut device, stream) = Self::open(size, framerate);
		let rotation = Arc::new(Rotation::default());
		device.rotation = Some(rotation.clone());
		(device, stream.with_rotation(rotation))
	}

	/// Turn the device, as a phone does when it rotates.
	pub(crate) fn turn(&self, degrees: f64) {
		self.rotation.as_ref().expect("a turning device").set(degrees);
	}

	/// Deliver a frame acquired at `captured`.
	pub(crate) fn push_at(&self, surface: crate::frame::Surface, captured: kio::clock::Instant) {
		self.chan.push_at(surface, captured);
	}

	/// Deliver a frame stamped on the device's own timeline, like V4L2 and Media Foundation.
	pub(crate) fn push_native(&self, surface: crate::frame::Surface, source: moq_net::Timestamp) {
		self.chan.push_native(surface, source);
	}

	/// Whether the stream read the last frame delivered.
	pub(crate) fn taken(&self) -> bool {
		self.chan.taken()
	}

	/// End the stream, as a device that stops delivering does.
	pub(crate) fn close(&self) {
		self.chan.close();
	}

	/// Whether the stream reading this device was dropped, as a closed camera is.
	pub(crate) fn released(&self) -> bool {
		Arc::strong_count(&self.chan) == 1
	}
}

/// Open the capture source described by `config`.
pub async fn open(config: &Config) -> Result<Stream, Error> {
	let mut stream = open_source(config).await?;
	stream.output = config.output;
	Ok(stream)
}

async fn open_source(config: &Config) -> Result<Stream, Error> {
	// Every screen backend decides for itself whether it can report the cursor.
	if config.cursor == Cursor::Separate {
		if let Source::Camera(_) = config.source {
			return Err(Error::Unsupported("a camera has no cursor to report".to_string()));
		}
		#[cfg(target_os = "ios")]
		return Err(Error::Unsupported("iOS has no cursor to report".to_string()));
	}
	match &config.source {
		Source::Camera(device) => {
			let _ = device;
			#[cfg(apple_capture)]
			{
				avfoundation::open(config, device.as_deref()).await
			}
			#[cfg(target_os = "linux")]
			{
				match LinuxCamera::select(device.as_deref(), sandboxed()) {
					LinuxCamera::V4l2(device) => v4l2::open(config, device).await,
					LinuxCamera::Default => {
						#[cfg(feature = "pipewire")]
						if pipewire::camera::present().await {
							return pipewire::camera::open(config, None).await;
						}
						v4l2::open(config, None).await
					}
					#[cfg(feature = "pipewire")]
					LinuxCamera::PipeWire(node) => pipewire::camera::open(config, node).await,
					#[cfg(not(feature = "pipewire"))]
					LinuxCamera::PipeWire(_) => Err(Error::Unsupported(
						"PipeWire camera capture without the `pipewire` feature".to_string(),
					)),
				}
			}
			#[cfg(target_os = "windows")]
			{
				mediafoundation::open(config, device.as_deref()).await
			}
			#[cfg(not(any(apple_capture, target_os = "linux", target_os = "windows")))]
			{
				Err(Error::Unsupported("camera capture".to_string()))
			}
		}
		Source::Display(selection) => {
			selection.validate(cfg!(target_os = "macos"))?;
			#[cfg(target_os = "macos")]
			{
				screencapture::open_display(config, selection).await
			}
			#[cfg(ios_capture)]
			{
				replaykit::open(config, selection.id.as_deref()).await
			}
			#[cfg(target_os = "windows")]
			{
				wgc::open(config).await
			}
			#[cfg(target_os = "linux")]
			{
				x11::open_display(config, selection.id.as_deref()).await
			}
			#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux", ios_capture)))]
			{
				Err(Error::Unsupported("screen capture".to_string()))
			}
		}
		Source::Window(id) => {
			let _ = id;
			#[cfg(target_os = "macos")]
			{
				screencapture::open_window(config, id).await
			}
			#[cfg(target_os = "linux")]
			{
				x11::open_window(config, id).await
			}
			#[cfg(target_os = "windows")]
			{
				wgc::open(config).await
			}
			#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
			{
				Err(Error::Unsupported("window capture".to_string()))
			}
		}
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		Source::Portal(selection) => pipewire::open(config, selection).await,
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		Source::PortalSession(session) => pipewire::open_session(config, session).await,
		Source::App(id) => {
			let _ = id;
			#[cfg(target_os = "macos")]
			{
				screencapture::open_app(config, id).await
			}
			#[cfg(not(target_os = "macos"))]
			{
				Err(Error::Unsupported("application capture".to_string()))
			}
		}
	}
}

/// List the available cameras and the identifiers [`Source::Camera`] accepts.
///
/// On Linux, V4L2 lists only devices offering YUYV or MJPEG. With the `pipewire`
/// feature, PipeWire camera nodes come first, and a V4L2 device that a listed
/// node fronts is listed only as that node, since PipeWire shares the device
/// with other clients while a V4L2 open holds it exclusively. V4L2 devices no
/// node fronts remain visible. A session without PipeWire, or one whose daemon
/// does not answer, lists V4L2 alone. Inside a sandbox the PipeWire nodes come
/// through the camera portal, which may ask the user for camera access.
pub async fn cameras() -> Result<Vec<Camera>, Error> {
	#[cfg(apple_capture)]
	{
		avfoundation::cameras()
	}
	#[cfg(target_os = "linux")]
	{
		let cameras = blocking(v4l2::cameras).await?;
		#[cfg(feature = "pipewire")]
		let cameras = pipewire::camera::cameras(cameras).await?;
		Ok(cameras)
	}
	#[cfg(target_os = "windows")]
	{
		blocking(mediafoundation::cameras).await
	}
	#[cfg(not(any(apple_capture, target_os = "linux", target_os = "windows")))]
	{
		Err(Error::Unsupported("listing cameras".to_string()))
	}
}

/// List the modes a camera reports, largest size first.
///
/// `camera` selects the device exactly as [`Source::Camera`] does. Only the
/// formats this crate can convert are enumerated, so the modes that come back
/// are ones [`open`] could negotiate rather than everything the driver
/// advertises.
///
/// Linux only (V4L2, and PipeWire cameras with the `pipewire` feature); other
/// platforms return [`Error::Unsupported`].
/// Rates are exact device reports and [`Config::framerate`] accepts the same type.
/// Both Linux backends prefer the closest geometry, then the accepted rate
/// nearest that request, then the cheaper conversion format.
///
/// An empty list is not a failure: it means the driver enumerated nothing this
/// crate can convert.
pub async fn camera_modes(camera: Option<&str>) -> Result<Vec<Mode>, Error> {
	let _ = camera;
	#[cfg(target_os = "linux")]
	{
		match LinuxCamera::select(camera, sandboxed()) {
			LinuxCamera::V4l2(camera) => {
				let camera = camera.map(str::to_string);
				blocking(move || v4l2::modes(camera.as_deref())).await
			}
			LinuxCamera::Default => {
				#[cfg(feature = "pipewire")]
				if pipewire::camera::present().await {
					return pipewire::camera::modes(None).await;
				}
				blocking(|| v4l2::modes(None)).await
			}
			#[cfg(feature = "pipewire")]
			LinuxCamera::PipeWire(node) => pipewire::camera::modes(node).await,
			#[cfg(not(feature = "pipewire"))]
			LinuxCamera::PipeWire(_) => Err(Error::Unsupported(
				"PipeWire camera modes without the `pipewire` feature".to_string(),
			)),
		}
	}
	#[cfg(not(target_os = "linux"))]
	{
		Err(Error::Unsupported("listing camera modes".to_string()))
	}
}

/// List the available displays and the identifiers [`Source::Display`] accepts.
///
/// On Wayland the xdg-desktop-portal picker owns display selection, so there is
/// no portal list or stable identifier to expose. When XWayland is available,
/// its native displays are listed with X11 ids, which are enumeration indices
/// and renumber when a monitor is added or removed. iOS has nothing to list,
/// only this app's screen, so it fails with [`Error::Unsupported`]; capture it
/// with the default [`Source::Display`].
pub async fn displays() -> Result<Vec<Display>, Error> {
	#[cfg(target_os = "macos")]
	{
		screencapture::displays().await
	}
	#[cfg(target_os = "windows")]
	{
		blocking(wgc::displays).await
	}
	#[cfg(target_os = "linux")]
	{
		blocking(x11::displays).await
	}
	#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
	{
		Err(Error::Unsupported("listing displays".to_string()))
	}
}

/// List the on-screen windows.
pub async fn windows() -> Result<Vec<Window>, Error> {
	#[cfg(target_os = "macos")]
	{
		screencapture::windows().await
	}
	#[cfg(target_os = "linux")]
	{
		blocking(x11::windows).await
	}
	#[cfg(target_os = "windows")]
	{
		blocking(wgc::windows).await
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
	{
		Err(Error::Unsupported("listing windows".to_string()))
	}
}

/// List the applications with at least one on-screen window. macOS only.
pub async fn apps() -> Result<Vec<App>, Error> {
	#[cfg(target_os = "macos")]
	{
		screencapture::apps().await
	}
	#[cfg(not(target_os = "macos"))]
	{
		Err(Error::Unsupported("listing applications".to_string()))
	}
}

#[cfg(not(target_os = "ios"))]
#[expect(dead_code, reason = "compile-time Send assertions")]
fn assert_capture_send(config: &Config, stream: Stream) {
	fn is_send<T: Send>(_: &T) {}
	is_send(&open(config));
	is_send(&stream);
	is_send(&stream.cursor());
}

/// Listing futures must stay spawnable on a multi-threaded runtime on every backend.
#[expect(dead_code, reason = "compile-time Send assertions, never called")]
fn assert_listing_send() {
	fn is_send<T: Send>(_: &T) {}
	is_send(&cameras());
	is_send(&camera_modes(None));
	is_send(&displays());
	is_send(&windows());
	is_send(&apps());
}

/// The id prefix of a PipeWire camera, and on its own the default one.
#[cfg(any(target_os = "linux", test))]
const PIPEWIRE: &str = "pipewire";

/// The Linux backend a [`Source::Camera`] selector names.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
enum LinuxCamera<'a> {
	/// No camera named, outside a sandbox: PipeWire's default camera when the
	/// `pipewire` feature is on and PipeWire lists a camera, else `/dev/video0`.
	Default,
	/// A V4L2 device, by path or index. `None` opens `/dev/video0`.
	V4l2(Option<&'a str>),
	/// A PipeWire camera, by `node.name`. `None` picks the listed camera with
	/// the highest session priority, the one the session manager links by
	/// default.
	PipeWire(Option<&'a str>),
}

#[cfg(any(target_os = "linux", test))]
impl<'a> LinuxCamera<'a> {
	/// Parse a camera selector. A sandbox has no V4L2 devices to open by
	/// default, so its default camera is PipeWire's, reached through the portal.
	fn select(selector: Option<&'a str>, sandboxed: bool) -> Self {
		match selector {
			None if sandboxed => Self::PipeWire(None),
			None => Self::Default,
			Some(PIPEWIRE) => Self::PipeWire(None),
			Some(selector) => match selector.strip_prefix(PIPEWIRE).and_then(|rest| rest.strip_prefix(':')) {
				Some(name) => Self::PipeWire(Some(name)),
				None => Self::V4l2(Some(selector)),
			},
		}
	}
}

/// Whether this process runs in a Flatpak or Snap sandbox. Without the
/// `pipewire` feature there is no portal to use, so it never matters.
#[cfg(target_os = "linux")]
fn sandboxed() -> bool {
	#[cfg(feature = "pipewire")]
	{
		ashpd::is_sandboxed()
	}
	#[cfg(not(feature = "pipewire"))]
	{
		false
	}
}

/// Run synchronous platform enumeration off the async runtime's worker threads.
#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn blocking<T, F>(f: F) -> Result<T, Error>
where
	F: FnOnce() -> Result<T, Error> + Send + 'static,
	T: Send + 'static,
{
	#[cfg(target_os = "linux")]
	{
		tokio::task::spawn_blocking(f)
			.await
			.map_err(|err| Error::codec(anyhow::anyhow!("capture enumeration thread failed: {err}")))?
	}
	#[cfg(target_os = "windows")]
	{
		// WASAPI can leave a shared blocking worker in STA. A fresh thread
		// lets Media Foundation open its MTA, while Win32 listings need no COM.
		let (tx, rx) = tokio::sync::oneshot::channel();
		std::thread::Builder::new()
			.name("moq-video-enumeration".into())
			.spawn(move || {
				let _ = tx.send(f());
			})
			.map_err(|err| Error::codec(anyhow::anyhow!("spawn capture enumeration thread: {err}")))?;
		rx.await
			.map_err(|_| Error::codec(anyhow::anyhow!("capture enumeration thread exited without a result")))?
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_rotation_rounds_to_the_nearest_quarter_turn() {
		let rotation = Rotation::default();
		assert_eq!(rotation.degrees(), 0);
		for (degrees, expected) in [
			(90.0, 90),
			(180.0, 180),
			(270.0, 270),
			(360.0, 0),
			(-90.0, 270),
			(89.4, 90),
			(44.0, 0),
			(46.0, 90),
			(720.0 + 180.0, 180),
		] {
			rotation.set(degrees);
			assert_eq!(rotation.degrees(), expected, "{degrees}");
		}
		rotation.set(f64::NAN);
		assert_eq!(rotation.degrees(), 180, "a non-finite angle keeps the last turn");
	}

	#[test]
	fn source_labels_add_the_source_kind() {
		assert_eq!(Source::Camera(None).label(), "camera");
		assert_eq!(Source::Camera(Some("camera-id".into())).label(), "camera:camera-id");
		assert_eq!(Source::Display(DisplaySelection::default()).label(), "display");
		assert_eq!(Source::Display(DisplaySelection::new("0")).label(), "display:0");
		assert_eq!(Source::Window("123".into()).label(), "window:123");
		assert_eq!(Source::App("com.example.app".into()).label(), "app:com.example.app");
	}

	#[test]
	fn a_display_selection_captures_every_window_by_default() {
		assert!(!DisplaySelection::default().exclude_self);
		assert!(!DisplaySelection::new("0").exclude_self);
	}

	#[test]
	fn only_a_filtering_backend_accepts_excluding_this_process() {
		for mut selection in [DisplaySelection::default(), DisplaySelection::new("0")] {
			assert!(selection.validate(false).is_ok());
			assert!(selection.validate(true).is_ok());
			selection.exclude_self = true;
			assert!(matches!(selection.validate(false), Err(Error::Unsupported(_))));
			assert!(selection.validate(true).is_ok());
		}
	}

	/// The display does not exist, so a backend that started would say so instead.
	#[cfg(not(target_os = "macos"))]
	#[tokio::test]
	async fn excluding_this_process_is_refused_before_a_backend_starts() {
		let mut selection = DisplaySelection::new("no such display");
		selection.exclude_self = true;
		let config = Config {
			source: Source::Display(selection),
			..Default::default()
		};
		assert!(matches!(open(&config).await, Err(Error::Unsupported(_))));
	}

	#[test]
	fn source_labels_preserve_prefixed_display_ids() {
		assert_eq!(Source::Display(DisplaySelection::new("display:0")).label(), "display:0");
	}

	#[test]
	fn source_labels_preserve_prefixed_window_ids() {
		assert_eq!(Source::Window("window:123".into()).label(), "window:123");
	}

	#[test]
	fn camera_selectors_name_their_backend() {
		assert_eq!(LinuxCamera::select(None, false), LinuxCamera::Default);
		assert_eq!(LinuxCamera::select(None, true), LinuxCamera::PipeWire(None));
		for sandboxed in [false, true] {
			assert_eq!(
				LinuxCamera::select(Some("/dev/video2"), sandboxed),
				LinuxCamera::V4l2(Some("/dev/video2"))
			);
			assert_eq!(LinuxCamera::select(Some("1"), sandboxed), LinuxCamera::V4l2(Some("1")));
			assert_eq!(
				LinuxCamera::select(Some("pipewire"), sandboxed),
				LinuxCamera::PipeWire(None)
			);
			assert_eq!(
				LinuxCamera::select(Some("pipewire:v4l2_input.pci-0000_00_14.0-usb-0_4_1.0"), sandboxed),
				LinuxCamera::PipeWire(Some("v4l2_input.pci-0000_00_14.0-usb-0_4_1.0"))
			);
		}
		// Only the whole prefix selects PipeWire; anything else is a device path.
		assert_eq!(
			LinuxCamera::select(Some("pipewired"), false),
			LinuxCamera::V4l2(Some("pipewired"))
		);
	}
}
