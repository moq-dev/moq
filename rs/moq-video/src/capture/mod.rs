//! Enable `capture-camera` for cameras, `capture-screen` for displays, windows
//! and apps, or `capture` for both. Either feature exposes the same [`Source`]
//! variants and [`Config`]. Listing or opening a disabled source returns
//! [`Error::Unsupported`]. The default source is always the camera.
//!
//! - macOS camera -> AVFoundation, screen -> ScreenCaptureKit, both yielding
//!   zero-copy `CVPixelBuffer` surfaces straight to VideoToolbox.
//! - iOS camera -> AVFoundation, this app's own screen ->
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

mod list;
pub use list::{App, Camera, CameraKind, Desktop, Display, Icon, Placement, Window};

mod watch;
pub use watch::{RELIST, Watch, WindowEvents};

/// Type-erased keep-alive for a capture backend, dropped to release the device.
#[cfg(not(target_os = "ios"))]
type Keepalive = Box<dyn std::any::Any + Send>;
#[cfg(target_os = "ios")]
type Keepalive = Box<dyn std::any::Any>;

#[cfg(macos_screen)]
mod appkit;
#[cfg(apple_camera)]
mod avfoundation;
#[cfg(all(target_os = "macos", any(apple_camera, macos_screen)))]
mod runloop;
#[cfg(macos_screen)]
mod screencapture;
#[cfg(apple_capture)]
mod surface;
// This app's own screen through ReplayKit, on iOS.
#[cfg(ios_screen)]
mod replaykit;

// Native V4L2 camera capture on Linux.
#[cfg(linux_camera)]
mod v4l2;
// Shared camera mode selection.
#[cfg(any(linux_camera, windows_camera))]
mod mode;
// Native X11 display and window capture, including the portal fallback.
#[cfg(linux_screen)]
mod x11;
// Following Linux cameras as they come and go.
#[cfg(linux_camera)]
mod cameras_linux;

// Portal + PipeWire screen capture and PipeWire camera capture on Linux.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod pipewire;

#[cfg(any(all(target_os = "linux", feature = "pipewire"), test))]
pub mod portal;

// Native Media Foundation camera capture on Windows.
#[cfg(windows_camera)]
mod mediafoundation;
// Windows displays, windows, apps, and icons, and following them and cameras.
#[cfg(any(windows_camera, windows_screen))]
mod win32;

// The WGC notification state and selector tests also run on headless hosts.
#[cfg(any(windows_screen, all(test, feature = "capture-screen")))]
mod wgc;

// Blocking-device -> async-channel bridge used by V4L2, X11 and Media Foundation.
#[cfg(any(target_os = "linux", windows_camera))]
mod pump;

// Geometry debounce shared by the X11 and Windows window backends. The state
// machine is platform independent, so it is also built under `cfg(test)` to
// keep its tests running on every host.
#[cfg(any(linux_screen, windows_screen, all(test, feature = "capture-screen")))]
mod settle;

/// What to capture, selected by a native identifier or the system picker.
///
/// The identifiers come from [`cameras`] and [`desktop`]; each listed item's
/// `source()` builds the matching variant.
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
	/// The id is the opaque value a [`Display`] reports. Linux supports X11
	/// displays only, including XWayland's `x11:` ids; on Wayland the main
	/// display and any other id are refused, so ask the system picker with
	/// `Source::Portal` instead.
	///
	/// On iOS the main display is this app's own screen, captured through
	/// ReplayKit after the user agrees to a system prompt; no other id exists.
	/// It pauses while the app is in the background and resumes on return; a
	/// call or lock that stops ReplayKit ends it with its error instead.
	Display(DisplaySelection),

	/// A single window, by the id a [`Window`] reports. Supported on macOS,
	/// Windows, and X11.
	Window(String),

	/// Every window belonging to one application, by the id an [`App`] reports:
	/// a bundle identifier, or the executable's path for an app without one.
	/// Every running instance is included, and so are windows that open later.
	/// macOS only; [`App::source`] is `None` elsewhere.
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
	#[cfg(any(macos_screen, ios_screen, windows_screen, test))]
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
	/// The opaque id a [`Display`] reports. `None` selects the main display.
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
	/// Select the display with this id, as a [`Display`] reports it.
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

/// Capture configuration. Dimensions guide mode selection. Cameras keep the
/// selected dimensions unless [`Self::preview`] is set. A requested camera
/// frame rate also caps delivery after mode selection.
///
/// A picker's preview of a [`Display`] or [`Window`] is an ordinary capture
/// opened small and slow: a thumbnail `width` and `height`, a `framerate` of 1,
/// and [`Output::Cpu`]. Desktop pictures fit inside those bounds at their
/// source aspect ratio and never enlarge the source. For one display at one picture per second, this
/// process spends about 0.05% of a core on macOS (1920x1080 pictured at
/// 320x180; the system scales it), 0.6% on Windows (2560x1440 pictured at
/// 320x180, in a debug build), and 1.1% on X11 (1920x1080 pictured at 320x180,
/// plus the X server's copy).
/// Set [`Config::preview`] for a small camera picture. It applies the requested
/// dimensions and frame rate before a picture enters the stream, even when the
/// camera or an existing PipeWire client runs a larger, faster mode. The output
/// keeps the source's aspect ratio and never upscales. If one dimension is
/// omitted, the other follows the first frame's aspect ratio.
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
	/// Preferred exact frame rate. Also limits camera frame delivery.
	pub framerate: Option<FrameRate>,
	/// Apply `width`, `height`, and `framerate` as a bounded camera preview.
	/// Each specified bound must be at least two pixels. Defaults to false,
	/// keeping the mode selected by the camera. Ignored for screen capture.
	pub preview: bool,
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
			preview: false,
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
	#[cfg(desktop_screen)]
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
	#[cfg(desktop_screen)]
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
	#[cfg(any(apple_camera, test))]
	#[cfg_attr(
		target_os = "macos",
		expect(
			dead_code,
			reason = "iOS rotation is part of the capture contract and is driven by the native camera integration"
		)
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
	/// Match the stream metadata to the frames the camera channel delivers.
	fn camera_output(&mut self, config: &Config) {
		if let Some(cap) = config.framerate {
			self.framerate = self.framerate.map(|rate| rate.min(cap));
		}
		// Only V4L2 and Media Foundation report the native mode before any
		// frame. A pending first frame already has its final size and color.
		if !config.preview || self.pending.is_some() || (config.width.is_none() && config.height.is_none()) {
			return;
		}
		let native = crate::Size::new(self.width, self.height);
		let size = channel::preview_size(native, config.width, config.height);
		if size != native {
			// Surface::resize preserves the native color even across the SD/HD boundary.
			self.color.get_or_insert_with(|| crate::Color::infer(native));
			self.width = size.width;
			self.height = size.height;
		}
	}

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
			#[cfg(desktop_screen)]
			_sampler: None,
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			portal: None,
			_backend: backend,
		}
	}

	/// Report the color space negotiated before the first frame, for a backend
	/// that opens without waiting for one. An encoder opens in
	/// [`color`](Self::color) and refuses a frame labelled otherwise.
	#[cfg(linux_camera)]
	fn with_color(mut self, color: Option<crate::Color>) -> Self {
		self.color = color;
		self
	}

	/// Report the turn `rotation` follows.
	#[cfg(any(apple_camera, all(test, feature = "openh264")))]
	fn with_rotation(mut self, rotation: Arc<Rotation>) -> Self {
		self.rotation = Some(rotation);
		self
	}

	/// Report the pointer by sampling it, for a system whose frames do not carry
	/// it. `open` runs on the sampling thread and returns the sampling function.
	#[cfg(desktop_screen)]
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
		self.width = surface.width();
		self.height = surface.height();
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

	/// The negotiated frame rate, capped by a requested camera rate, or `None` if the source reports no rate.
	pub fn framerate(&self) -> Option<FrameRate> {
		self.framerate
	}

	/// The color space the frames are declared in, when the capture backend knows it.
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
	let camera = matches!(config.source, Source::Camera(_));
	if camera && config.preview && [config.width, config.height].into_iter().flatten().any(|side| side < 2) {
		return Err(Error::codec(anyhow::anyhow!(
			"camera preview bounds must be at least two pixels"
		)));
	}
	let mut stream = open_source(config).await?;
	if camera {
		stream.camera_output(config);
	}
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
			#[cfg(apple_camera)]
			{
				avfoundation::open(config, device.as_deref()).await
			}
			#[cfg(linux_camera)]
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
			#[cfg(windows_camera)]
			{
				mediafoundation::open(config, device.as_deref()).await
			}
			#[cfg(not(any(apple_camera, linux_camera, windows_camera)))]
			{
				Err(Error::Unsupported("camera capture".to_string()))
			}
		}
		Source::Display(selection) => {
			selection.validate(cfg!(target_os = "macos"))?;
			#[cfg(macos_screen)]
			{
				screencapture::open_display(config, selection).await
			}
			#[cfg(ios_screen)]
			{
				replaykit::open(config, selection.id.as_deref()).await
			}
			#[cfg(windows_screen)]
			{
				wgc::open(config).await
			}
			#[cfg(linux_screen)]
			{
				x11::open_display(config, selection.id.as_deref()).await
			}
			#[cfg(not(any(desktop_screen, ios_screen)))]
			{
				Err(Error::Unsupported("screen capture".to_string()))
			}
		}
		Source::Window(id) => {
			let _ = id;
			#[cfg(macos_screen)]
			{
				screencapture::open_window(config, id).await
			}
			#[cfg(linux_screen)]
			{
				x11::open_window(config, id).await
			}
			#[cfg(windows_screen)]
			{
				wgc::open(config).await
			}
			#[cfg(not(desktop_screen))]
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
			#[cfg(macos_screen)]
			{
				screencapture::open_app(config, id).await
			}
			#[cfg(not(macos_screen))]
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
	#[cfg(apple_camera)]
	{
		avfoundation::cameras()
	}
	#[cfg(linux_camera)]
	{
		let cameras = blocking(v4l2::cameras).await?;
		#[cfg(feature = "pipewire")]
		let cameras = pipewire::camera::cameras(cameras).await?;
		Ok(cameras)
	}
	#[cfg(windows_camera)]
	{
		blocking(mediafoundation::cameras).await
	}
	#[cfg(not(any(apple_camera, linux_camera, windows_camera)))]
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
	#[cfg(linux_camera)]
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
	#[cfg(not(linux_camera))]
	{
		Err(Error::Unsupported("listing camera modes".to_string()))
	}
}

/// List what is on screen: the displays, the windows, and the apps that own
/// them, as of one moment. [`Watch::desktop`] follows it as it changes.
///
/// macOS lists through ScreenCaptureKit, which needs the Screen Recording
/// permission, Windows through the window manager, and Linux through X11. On a
/// Wayland session the system picker owns windows and displays, so this fails
/// with [`Error::Unsupported`], even with XWayland running: ask the picker with
/// `Source::Portal`.
pub async fn desktop() -> Result<Desktop, Error> {
	#[cfg(macos_screen)]
	{
		screencapture::desktop().await
	}
	#[cfg(windows_screen)]
	{
		blocking(win32::desktop).await
	}
	#[cfg(linux_screen)]
	{
		x11::wayland_refused()?;
		blocking(x11::desktop).await
	}
	#[cfg(not(desktop_screen))]
	{
		Err(Error::Unsupported("listing displays and windows".to_string()))
	}
}

/// The largest icon [`icon`] draws, so its pixels stay a bounded allocation.
const ICON_LIMIT: u32 = 1024;

/// The icon of the app with this [`App::id`], scaled to fit within `size` x
/// `size` pixels, or `None` when the app has none. Never a made-up one, such as a
/// system's generic program icon.
///
/// Fetched apart from the listing, so a caller asks once per app rather than
/// on every change. macOS reads the app bundle's icon, Windows the executable's
/// or package's icon, and X11 the `_NET_WM_ICON` an open window of the app sets,
/// so on X11 the app needs a window open. Wayland refuses, as [`desktop`] does.
/// A `size` over 1024 is refused with [`Error::UnsupportedConfig`].
pub async fn icon(app: &str, size: u32) -> Result<Option<Icon>, Error> {
	#[cfg(linux_screen)]
	x11::wayland_refused()?;
	if size > ICON_LIMIT {
		return Err(Error::UnsupportedConfig(format!(
			"an icon {size} pixels on a side; the most is {ICON_LIMIT}"
		)));
	}
	let app = app.to_string();
	let size = size.max(1);
	#[cfg(macos_screen)]
	{
		appkit::icon(&app, size)
	}
	#[cfg(windows_screen)]
	{
		blocking(move || win32::icon(&app, size)).await
	}
	#[cfg(linux_screen)]
	{
		blocking(move || x11::icon(&app, size)).await
	}
	#[cfg(not(any(macos_screen, windows_screen, linux_screen)))]
	{
		let _ = (app, size);
		Err(Error::Unsupported("app icons".to_string()))
	}
}

/// See [`Watch::cameras`].
async fn watch_cameras() -> Result<Watch<Vec<Camera>>, Error> {
	#[cfg(apple_camera)]
	{
		#[cfg(target_os = "macos")]
		return avfoundation::watch().await;
		#[cfg(target_os = "ios")]
		return Err(Error::Unsupported("watching cameras".to_string()));
	}
	#[cfg(windows_camera)]
	{
		win32::watch_cameras().await
	}
	#[cfg(linux_camera)]
	{
		cameras_linux::watch().await
	}
	#[cfg(not(any(apple_camera, windows_camera, linux_camera)))]
	{
		Err(Error::Unsupported("watching cameras".to_string()))
	}
}

/// See [`Watch::desktop`].
async fn watch_desktop(events: WindowEvents) -> Result<Watch<Desktop>, Error> {
	let _ = events;
	#[cfg(macos_screen)]
	{
		appkit::watch(events).await
	}
	#[cfg(windows_screen)]
	{
		win32::watch_desktop().await
	}
	#[cfg(linux_screen)]
	{
		x11::wayland_refused()?;
		x11::watch().await
	}
	#[cfg(not(any(macos_screen, windows_screen, linux_screen)))]
	{
		Err(Error::Unsupported("watching displays and windows".to_string()))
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
	is_send(&desktop());
	is_send(&icon("", 1));
	is_send(&Watch::<Desktop>::desktop(WindowEvents::Relist));
	is_send(&Watch::<Vec<Camera>>::cameras());
}

/// The id prefix of a PipeWire camera, and on its own the default one.
#[cfg(any(linux_camera, test))]
const PIPEWIRE: &str = "pipewire";

/// The Linux backend a [`Source::Camera`] selector names.
#[cfg(any(linux_camera, test))]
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

#[cfg(any(linux_camera, test))]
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
#[cfg(linux_camera)]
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

	/// A picker starts listings and watches from spawned tasks, which need
	/// their futures `Send` on every platform.
	#[test]
	fn listing_and_watch_futures_are_send() {
		fn send<T: Send>(_: T) {}
		send(cameras());
		send(desktop());
		send(icon("app", 32));
		send(Watch::cameras());
		send(Watch::desktop(WindowEvents::default()));
		send(Watch::desktop(WindowEvents::Accessibility));
	}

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
