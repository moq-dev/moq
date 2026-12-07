//! Screen, window, and application capture via ScreenCaptureKit (macOS), the
//! zero-copy path.
//!
//! `SCStream` delivers IOSurface-backed `CVPixelBuffer`s to an `SCStreamOutput`
//! delegate, the same surface VideoToolbox encodes directly. Content enumeration
//! and capture start are async (completion handlers) and bridged to `await`;
//! per-frame delivery flows through the shared [`FrameChannel`].
//!
//! The three sources differ only in the `SCContentFilter` they build; everything
//! downstream (configuration, delegate, stream, guard) is shared by [`open`].
//!
//! Not covered by tests: capture needs the Screen Recording TCC grant and a real
//! display, so it can't run headless. Exercise it with `moq devices` plus
//! `moq import capture --display/--window/--app`.

use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFRetained, CFUUID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
	SCContentFilter, SCDisplay, SCFrameStatus, SCRunningApplication, SCShareableContent, SCStream,
	SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::list::{self, Bounds, Screen};
use super::surface::surface_frame;
use super::{Config, Desktop, Display, FrameChannel, Stream, Window};
use crate::Error;

const DEFAULT_FRAMERATE: i32 = 30;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const ASYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Only capture normal application windows. Layer 0 is the standard window
/// level; the dock, menu bar, and other chrome live on higher layers and would
/// otherwise flood the list with things nobody means by "a window".
const NORMAL_WINDOW_LAYER: isize = 0;

/// Open a whole-display capture. `device` is a display id (`None` = main).
pub(super) async fn open_display(config: &Config, device: Option<&str>) -> Result<Stream, Error> {
	init_core_graphics();
	ensure_screen_access().await?;
	let content = shareable_content().await?;
	let display = find_display(&content, device)?;

	// An empty exclusion list captures the display as-is, including the desktop
	// background and dock.
	let excluded = NSArray::<SCWindow>::new();
	let filter =
		unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &excluded) };

	let (width, height) = display_size(&display);
	let size = capture_size(width, height);
	open(config, &filter, size).await
}

/// Open a single-window capture. Follows the window as it moves and resizes.
pub(super) async fn open_window(config: &Config, id: &str) -> Result<Stream, Error> {
	init_core_graphics();
	ensure_screen_access().await?;
	let content = shareable_content().await?;
	let window = find_window(&content, id)?;

	let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };

	let frame = unsafe { window.frame() };
	let size = capture_size(frame.size.width, frame.size.height);
	open(config, &filter, size).await
}

/// Open an application capture: every window owned by every running instance
/// of `id` (an [`App::id`](super::App::id)), including ones opened later.
pub(super) async fn open_app(config: &Config, id: &str) -> Result<Stream, Error> {
	init_core_graphics();
	ensure_screen_access().await?;
	let content = shareable_content().await?;
	let apps = find_app(&content, id)?;

	// An application's windows can span displays, but a filter is display-scoped,
	// so the app is captured as it appears on the main display.
	let display = find_display(&content, None)?;
	let apps = NSArray::from_retained_slice(&apps);
	let excepting = NSArray::<SCWindow>::new();
	let filter = unsafe {
		SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
			SCContentFilter::alloc(),
			&display,
			&apps,
			&excepting,
		)
	};

	let (width, height) = display_size(&display);
	let size = capture_size(width, height);
	open(config, &filter, size).await
}

/// A display's size in points.
fn display_size(display: &SCDisplay) -> (f64, f64) {
	(unsafe { display.width() } as f64, unsafe { display.height() } as f64)
}

/// Connect the process to the window server.
///
/// `SCContentFilter::initWithDesktopIndependentWindow` asserts on an
/// uninitialized CoreGraphics (`CGS_REQUIRE_INIT`), which aborts the process
/// rather than returning an error. A plain CLI never establishes that
/// connection, and unlike an app there's no AppKit to do it for us; any public
/// CG call does, so make one first. `initWithDisplay:` happens not to need it,
/// which is why display capture survived without this.
fn init_core_graphics() {
	static ONCE: std::sync::Once = std::sync::Once::new();
	ONCE.call_once(|| {
		objc2_core_graphics::CGMainDisplayID();
	});
}

/// Request Screen Recording access before building a stream, so denial is a
/// typed error rather than an empty source list or first-frame timeout.
async fn ensure_screen_access() -> Result<(), Error> {
	if objc2_core_graphics::CGPreflightScreenCaptureAccess() {
		return Ok(());
	}

	let granted = tokio::task::spawn_blocking(|| objc2_core_graphics::CGRequestScreenCaptureAccess())
		.await
		.map_err(|error| Error::codec(anyhow::anyhow!("screen permission request failed: {error}")))?;
	if granted {
		Ok(())
	} else {
		Err(Error::PermissionDenied(
			"screen recording access; enable it in System Settings > Privacy & Security > Screen & System Audio Recording"
				.to_string(),
		))
	}
}

/// Start a stream for `filter`. `size` is the source's native pixel size, used
/// unless the caller overrode width/height.
async fn open(config: &Config, filter: &SCContentFilter, size: (u32, u32)) -> Result<Stream, Error> {
	let fps = config
		.framerate
		.map(|rate| rate.rounded() as i32)
		.unwrap_or(DEFAULT_FRAMERATE)
		.max(1);
	let configuration = unsafe { SCStreamConfiguration::new() };
	// `size` is already even; an override might not be.
	let width = config.width.map(|w| even(w as f64)).unwrap_or(size.0);
	let height = config.height.map(|h| even(h as f64)).unwrap_or(size.1);
	unsafe {
		configuration.setWidth(width as usize);
		configuration.setHeight(height as usize);
		configuration.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
		configuration.setMinimumFrameInterval(CMTime::new(1, fps));
		configuration.setShowsCursor(config.cursor.drawn());
	}

	// A still screen delivers only image-less buffers, which carry nothing to
	// encode, so the channel repeats the last picture instead.
	let chan = FrameChannel::repeating(Duration::from_micros(1_000_000 / fps as u64));
	let delegate = Delegate::new(chan.clone());
	let dispatch = DispatchQueue::new("dev.moq.video.screen", None);

	// Register as the stream delegate too, so a stream that dies on its own (the
	// user hit "Stop Sharing", the grant was revoked, the display went away) closes
	// the channel instead of leaving the encode loop parked on a read forever.
	let stream = unsafe {
		let proto = ProtocolObject::from_ref(&*delegate);
		SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, &configuration, Some(proto))
	};
	unsafe {
		let proto = ProtocolObject::from_ref(&*delegate);
		stream
			.addStreamOutput_type_sampleHandlerQueue_error(proto, SCStreamOutputType::Screen, Some(&dispatch))
			.map_err(|e| Error::codec(anyhow::anyhow!("add screen output: {e:?}")))?;
	}

	start_capture(&stream).await?;

	// The stream keeps capturing until dropped; this guard stops it and closes
	// the channel when the Stream goes away.
	let guard = StreamGuard {
		stream,
		chan: chan.clone(),
		_delegate: delegate,
		_dispatch: dispatch,
	};

	let label = config.source.label();
	let first = match kio::clock::timeout(FIRST_FRAME_TIMEOUT, chan.recv()).await {
		Ok(Ok(Some(frame))) => frame,
		Ok(Err(error)) => return Err(error),
		Ok(Ok(None)) | Err(_) => {
			return Err(Error::codec(anyhow::anyhow!(
				"no frames from {label} within {FIRST_FRAME_TIMEOUT:?} (screen recording permission?)"
			)));
		}
	};
	let crate::Size { width, height } = first.size();

	tracing::info!(source = %label, width, height, "opened screen capture (ScreenCaptureKit)");

	Ok(Stream::new(
		chan,
		width,
		height,
		None,
		label,
		Some(first),
		Box::new(guard),
	))
}

/// List the displays, the on-screen windows, and the apps that own them.
pub(super) async fn desktop() -> Result<Desktop, Error> {
	init_core_graphics();
	let content = shareable_content().await?;
	Ok(snapshot(&content))
}

/// The displays, windows, and apps `content` holds.
///
/// Only on-screen windows at the normal window layer are listed, so a minimized
/// window, or one on another Space, drops out of the list and comes back under
/// the same id. A window whose app has no identity (no owner, or a process
/// whose executable cannot be read) is left out, since its app could not be
/// named.
pub(super) fn snapshot(content: &SCShareableContent) -> Desktop {
	let main = objc2_core_graphics::CGMainDisplayID();
	let mut ids: Vec<u32> = {
		let displays = unsafe { content.displays() };
		(0..displays.count())
			.map(|index| unsafe { displays.objectAtIndex(index).displayID() })
			.collect()
	};
	// The main display first, as `DisplaySelection::default` opens it.
	ids.sort_by_key(|&id| id != main);
	let ids: Vec<(u32, String)> = ids
		.into_iter()
		.filter_map(|id| match display_uuid(id) {
			Some(uuid) => Some((id, uuid)),
			None => {
				tracing::warn!(
					display = id,
					"a display without a UUID cannot be named, so it is not listed"
				);
				None
			}
		})
		.collect();
	let screens: Vec<Screen<'_>> = ids
		.iter()
		.map(|(id, name)| {
			let bounds = objc2_core_graphics::CGDisplayBounds(*id);
			let points = bounds.size.width;
			let pixels = objc2_core_graphics::CGDisplayCopyDisplayMode(*id)
				.map(|mode| objc2_core_graphics::CGDisplayMode::pixel_width(Some(&mode)) as f64)
				.filter(|pixels| *pixels > 0.0);
			Screen {
				id: name,
				bounds: Bounds {
					x: bounds.origin.x,
					y: bounds.origin.y,
					width: bounds.size.width,
					height: bounds.size.height,
				},
				scale: match pixels {
					Some(pixels) if points > 0.0 => pixels / points,
					_ => 1.0,
				},
			}
		})
		.collect();
	let displays = ids
		.iter()
		.zip(&screens)
		.map(|((id, _), screen)| {
			let (width, height) = screen.pixels();
			Display {
				id: screen.id.to_string(),
				name: if objc2_core_graphics::CGDisplayIsBuiltin(*id) {
					"Built-in Display".to_string()
				} else {
					format!("Display {id}")
				},
				width,
				height,
			}
		})
		.collect();

	let windows = unsafe { content.windows() };
	let mut identities = std::collections::HashMap::new();
	let mut names = std::collections::HashMap::new();
	let windows: Vec<Window> = (0..windows.count())
		.map(|index| windows.objectAtIndex(index))
		.filter(|window| unsafe { window.isOnScreen() } && unsafe { window.windowLayer() } == NORMAL_WINDOW_LAYER)
		.filter_map(|window| {
			let owner = unsafe { window.owningApplication() }?;
			let pid = unsafe { owner.processID() };
			let app = identities.entry(pid).or_insert_with(|| identity(&owner)).clone()?;
			names
				.entry(app.clone())
				.or_insert_with(|| unsafe { owner.applicationName() }.to_string());
			let frame = unsafe { window.frame() };
			let bounds = Bounds {
				x: frame.origin.x,
				y: frame.origin.y,
				width: frame.size.width,
				height: frame.size.height,
			};
			Some(Window {
				id: unsafe { window.windowID() }.to_string(),
				title: unsafe { window.title() }.map(|t| t.to_string()).unwrap_or_default(),
				app,
				width: frame.size.width as u32,
				height: frame.size.height as u32,
				minimized: false,
				placements: list::place(bounds, &screens),
			})
		})
		.collect();
	let apps = list::apps(&windows, |window| names[&window.app].clone());
	Desktop {
		displays,
		windows,
		apps,
	}
}

/// The [`App::id`](super::App::id) of a running application: its bundle
/// identifier, or its executable's path when it has none. `None` when neither
/// can be read, so an app is never named by an empty id.
fn identity(app: &SCRunningApplication) -> Option<String> {
	let bundle = unsafe { app.bundleIdentifier() }.to_string();
	if !bundle.is_empty() {
		return Some(bundle);
	}
	executable(unsafe { app.processID() })
}

/// The path of the executable process `pid` runs.
fn executable(pid: i32) -> Option<String> {
	let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
	// SAFETY: `path` is writable for its whole length, which is the size passed.
	let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
	if length <= 0 {
		tracing::debug!(pid, error = %std::io::Error::last_os_error(), "could not read an app's executable path");
		return None;
	}
	path.truncate(length as usize);
	String::from_utf8(path).ok()
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
	/// Declared in ColorSync's `ColorSyncDevice.h`, which objc2 does not bind.
	fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> Option<NonNull<CFUUID>>;
}

/// A display's [`Display::id`]: its UUID, which names the monitor across
/// reconnects and restarts, where its `CGDirectDisplayID` may change.
fn display_uuid(display: u32) -> Option<String> {
	// SAFETY: takes a plain id, and returns a +1 reference or null.
	let uuid = unsafe { CGDisplayCreateUUIDFromDisplayID(display) }?;
	// SAFETY: the reference is +1 and ours.
	let uuid = unsafe { CFRetained::from_raw(uuid) };
	CFUUID::new_string(None, Some(&uuid)).map(|uuid| uuid.to_string())
}

/// Resolve a display by the id [`snapshot`] reports (`None` = the main display).
fn find_display(content: &SCShareableContent, device: Option<&str>) -> Result<Retained<SCDisplay>, Error> {
	let displays = unsafe { content.displays() };
	let main = objc2_core_graphics::CGMainDisplayID();
	(0..displays.count())
		.map(|index| displays.objectAtIndex(index))
		.find(|display| {
			let id = unsafe { display.displayID() };
			match device {
				None => id == main,
				Some(device) => display_uuid(id).is_some_and(|uuid| uuid.eq_ignore_ascii_case(device)),
			}
		})
		.ok_or_else(|| match device {
			None => Error::SourceUnavailable("no main display".to_string()),
			Some(id) => Error::SourceUnavailable(format!("no display with id {id} (was it disconnected?)")),
		})
}

/// Resolve a window by the id [`snapshot`] reports.
fn find_window(content: &SCShareableContent, id: &str) -> Result<Retained<SCWindow>, Error> {
	let wanted: u32 = id
		.parse()
		.map_err(|_| Error::codec(anyhow::anyhow!("invalid window id {id:?}")))?;

	let windows = unsafe { content.windows() };
	(0..windows.count())
		.map(|index| windows.objectAtIndex(index))
		.find(|window| unsafe { window.windowID() } == wanted)
		.ok_or_else(|| Error::SourceUnavailable(format!("no window with id {id} (did it close?)")))
}

/// Resolve every running instance of the app with this identity.
fn find_app(content: &SCShareableContent, id: &str) -> Result<Vec<Retained<SCRunningApplication>>, Error> {
	if id.is_empty() {
		return Err(Error::SourceUnavailable("an app id cannot be empty".to_string()));
	}
	let apps = unsafe { content.applications() };
	let found: Vec<_> = (0..apps.count())
		.map(|index| apps.objectAtIndex(index))
		.filter(|app| identity(app).as_deref() == Some(id))
		.collect();
	if found.is_empty() {
		return Err(Error::SourceUnavailable(format!("no running application {id:?}")));
	}
	Ok(found)
}

/// Capture size for a source measured in points.
///
/// ScreenCaptureKit reports geometry in points, so this captures a retina
/// display at its logical resolution rather than its native pixels: a 2x Mac
/// gives 1710x1106, not 3420x2214. That's what the screen looks like to its
/// owner, and it keeps the derived bitrate sane (the default is a flat
/// bits-per-pixel, so native would quadruple it). Pass `--width`/`--height` for
/// native pixels.
///
/// Rounded down to even: the encoders reject odd dimensions (4:2:0 subsampling
/// halves each axis), and a display can well be an odd number of points tall.
fn capture_size(width: f64, height: f64) -> (u32, u32) {
	(even(width), even(height))
}
/// Round down to a non-zero even number of pixels.
fn even(value: f64) -> u32 {
	((value as u32) & !1).max(2)
}

/// Keeps the capture stream alive; stops it on drop and closes the channel so a
/// parked read returns.
struct StreamGuard {
	stream: Retained<SCStream>,
	chan: Arc<FrameChannel>,
	_delegate: Retained<Delegate>,
	_dispatch: DispatchRetained<DispatchQueue>,
}

impl Drop for StreamGuard {
	fn drop(&mut self) {
		// Fire-and-forget stop; closing the channel unblocks any parked read.
		unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
		self.chan.close();
	}
}

/// Await the async `getShareableContent` to learn the available displays.
pub(super) async fn shareable_content() -> Result<Retained<SCShareableContent>, Error> {
	let (tx, rx) = tokio::sync::oneshot::channel();
	request_content(move |result| {
		let _ = tx.send(result);
	});
	match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
		Ok(Ok(result)) => content_result(result),
		Ok(Err(_)) => Err(Error::codec(anyhow::anyhow!("shareable content handler dropped"))),
		Err(_) => Err(content_timeout()),
	}
}

/// [`shareable_content`] for a plain thread: blocks until ScreenCaptureKit answers.
pub(super) fn shareable_content_blocking() -> Result<Retained<SCShareableContent>, Error> {
	let (tx, rx) = std::sync::mpsc::sync_channel(1);
	request_content(move |result| {
		let _ = tx.send(result);
	});
	match rx.recv_timeout(ASYNC_TIMEOUT) {
		Ok(result) => content_result(result),
		Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
			Err(Error::codec(anyhow::anyhow!("shareable content handler dropped")))
		}
		Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(content_timeout()),
	}
}

type ContentResult = Result<SendObj<SCShareableContent>, String>;

/// Ask ScreenCaptureKit for the shareable content, handing the answer to
/// `done` on its own queue.
fn request_content(done: impl FnOnce(ContentResult) + Send + 'static) {
	let done = std::sync::Mutex::new(Some(done));
	let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
		let result = match unsafe { Retained::retain(content) } {
			Some(content) => Ok(SendObj(content)),
			None => Err(error_message(error)),
		};
		if let Some(done) = done.lock().unwrap().take() {
			done(result);
		}
	});
	unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
}

fn content_result(result: ContentResult) -> Result<Retained<SCShareableContent>, Error> {
	result
		.map(|content| content.0)
		.map_err(|msg| Error::codec(anyhow::anyhow!("shareable content: {msg}")))
}

fn content_timeout() -> Error {
	Error::codec(anyhow::anyhow!(
		"timed out listing shareable content (screen recording permission?)"
	))
}

/// Await the async `startCapture`, surfacing any error.
async fn start_capture(stream: &SCStream) -> Result<(), Error> {
	let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
	let tx = std::sync::Mutex::new(Some(tx));
	let handler = RcBlock::new(move |error: *mut NSError| {
		let result = (!error.is_null()).then(|| error_message(error));
		if let Some(tx) = tx.lock().unwrap().take() {
			let _ = tx.send(result);
		}
	});
	unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };

	match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
		Ok(Ok(None)) => Ok(()),
		Ok(Ok(Some(msg))) => Err(Error::codec(anyhow::anyhow!("start capture: {msg}"))),
		Ok(Err(_)) => Err(Error::codec(anyhow::anyhow!("start-capture handler dropped"))),
		Err(_) => Err(Error::codec(anyhow::anyhow!("timed out starting screen capture"))),
	}
}

fn error_message(error: *mut NSError) -> String {
	match unsafe { error.as_ref() } {
		Some(error) => error.localizedDescription().to_string(),
		None => "unknown error".to_string(),
	}
}

/// Carries a `Retained` from the completion handler's queue to the awaiting
/// task. The objc object is reference-counted and safe to move between threads.
struct SendObj<T>(Retained<T>);
unsafe impl<T> Send for SendObj<T> {}

struct DelegateIvars {
	chan: Arc<FrameChannel>,
}

define_class!(
	#[unsafe(super(NSObject))]
	#[name = "MoqVideoScreenDelegate"]
	#[ivars = DelegateIvars]
	struct Delegate;

	unsafe impl NSObjectProtocol for Delegate {}

	unsafe impl SCStreamDelegate for Delegate {
		#[unsafe(method(stream:didStopWithError:))]
		unsafe fn did_stop(&self, _stream: &SCStream, error: &NSError) {
			self.ivars()
				.chan
				.fail(Error::SourceUnavailable(error.localizedDescription().to_string()));
		}
	}

	unsafe impl SCStreamOutput for Delegate {
		#[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
		unsafe fn did_output(&self, _stream: &SCStream, sample_buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
			if kind.0 == SCStreamOutputType::Screen.0 {
				// ScreenCaptureKit calls this even when nothing changed, handing back an
				// image-less buffer: drop it, and let the channel repeat the last picture.
				// A blank or suspended source no longer shows that picture, so it stops
				// repeating until the next one.
				let status = frame_status(sample_buffer);
				if status == Some(SCFrameStatus::Blank) || status == Some(SCFrameStatus::Suspended) {
					self.ivars().chan.forget();
				} else if let Some(frame) = surface_frame(sample_buffer) {
					self.ivars().chan.push(frame);
				}
			}
		}
	}
);

/// The frame status ScreenCaptureKit attached to a sample, if any.
fn frame_status(sample_buffer: &CMSampleBuffer) -> Option<SCFrameStatus> {
	let attachments = unsafe { sample_buffer.sample_attachments_array(false) }?;
	// SAFETY: CFArray and CFDictionary are toll-free bridged to their Foundation
	// counterparts, and the retained array outlives these borrows.
	let attachments: &NSArray<NSDictionary<NSString, AnyObject>> =
		unsafe { &*(CFRetained::as_ptr(&attachments).as_ptr() as *const NSArray<NSDictionary<NSString, AnyObject>>) };
	let status = attachments
		.firstObject()?
		.objectForKey(unsafe { SCStreamFrameInfoStatus })?
		.downcast::<NSNumber>()
		.ok()?;
	Some(SCFrameStatus(status.integerValue()))
}

impl Delegate {
	fn new(chan: Arc<FrameChannel>) -> Retained<Self> {
		let this = Self::alloc().set_ivars(DelegateIvars { chan });
		unsafe { msg_send![super(this), init] }
	}
}
