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
//! Capture needs the Screen Recording TCC grant and a real display, so it can't
//! run headless. `just rs macos-cursor` runs the ignored tests on a desktop, of a
//! display and a window with the cursor drawn and apart. Exercise the rest with
//! `moq devices` plus `moq import capture --display/--window/--app`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFDictionary, CFRetained, CGRect};
use objc2_core_graphics::CGRectMakeWithDictionaryRepresentation;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
	SCContentFilter, SCDisplay, SCFrameStatus, SCRunningApplication, SCShareableContent, SCStream,
	SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoContentRect, SCStreamFrameInfoContentScale,
	SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::channel::FIRST_FRAME_TIMEOUT;
use super::surface::surface_frame;
use super::{App, Config, Cursor, Display, DisplaySelection, FrameChannel, Stream, Window};
use crate::{Error, Size};

mod cursor;
use cursor::{Layout, Target};

const DEFAULT_FRAMERATE: u32 = 30;
const ASYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Only capture normal application windows. Layer 0 is the standard window
/// level; the dock, menu bar, and other chrome live on higher layers and would
/// otherwise flood the list with things nobody means by "a window".
const NORMAL_WINDOW_LAYER: isize = 0;

/// Open a whole-display capture, whose id is a display index (`None` = main).
pub(super) async fn open_display(config: &Config, selection: &DisplaySelection) -> Result<Stream, Error> {
	open(config, |content| {
		let display = find_display(content, selection.id.as_deref())?;

		// Either filter keeps the desktop background and dock.
		let windows = NSArray::<SCWindow>::new();
		let filter = if selection.exclude_self {
			// Naming the application also leaves out the windows it opens later.
			let apps = NSArray::from_retained_slice(&[find_process(content, std::process::id())?]);
			unsafe {
				SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
					SCContentFilter::alloc(),
					&display,
					&apps,
					&windows,
				)
			}
		} else {
			unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &windows) }
		};

		let (width, height) = display_size(&display);
		let size = capture_size(width, height);
		let target = Target::Display(unsafe { display.displayID() });
		build(config, &filter, size, target)
	})
	.await
}

/// Open a single-window capture. Follows the window as it moves and resizes.
pub(super) async fn open_window(config: &Config, id: &str) -> Result<Stream, Error> {
	open(config, |content| {
		let window = find_window(content, id)?;

		let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };

		let frame = unsafe { window.frame() };
		let size = capture_size(frame.size.width, frame.size.height);
		let target = Target::Window(unsafe { window.windowID() });
		build(config, &filter, size, target)
	})
	.await
}

/// Open an application capture: every window owned by `id` (a bundle
/// identifier), including ones opened later.
pub(super) async fn open_app(config: &Config, id: &str) -> Result<Stream, Error> {
	open(config, |content| {
		let app = find_app(content, id)?;

		// An application's windows can span displays, but a filter is display-scoped,
		// so the app is captured as it appears on the main display.
		let display = find_display(content, None)?;
		let apps = NSArray::from_retained_slice(&[app]);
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
		let target = Target::Display(unsafe { display.displayID() });
		build(config, &filter, size, target)
	})
	.await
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

async fn open(
	config: &Config,
	select: impl FnOnce(&SCShareableContent) -> Result<StreamGuard, Error>,
) -> Result<Stream, Error> {
	init_core_graphics();
	ensure_screen_access().await?;
	let guard = {
		let content = shareable_content().await?;
		select(&content)?
	};
	start_capture(&guard.stream).await?;

	let chan = guard.chan.clone();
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
	let size = first.size();
	let Size { width, height } = size;

	tracing::info!(source = %label, width, height, "opened screen capture (ScreenCaptureKit)");

	let (target, layout) = (guard.target, guard.layout.clone());
	let stream = Stream::new(chan, width, height, None, label, Some(first), Box::new(guard));
	if config.cursor != Cursor::Separate {
		return Ok(stream);
	}
	stream.sample_cursor(move || cursor::follow(target, layout, size)).await
}

/// Build synchronously so the listing, filter and configuration never cross a wait.
fn build(config: &Config, filter: &SCContentFilter, size: (u32, u32), target: Target) -> Result<StreamGuard, Error> {
	let rate = config.framerate.unwrap_or(crate::FrameRate::integer(DEFAULT_FRAMERATE));
	let configuration = unsafe { SCStreamConfiguration::new() };
	// `size` is already even; an override might not be.
	let width = config.width.map(|w| even(w as f64)).unwrap_or(size.0);
	let height = config.height.map(|h| even(h as f64)).unwrap_or(size.1);
	unsafe {
		configuration.setWidth(width as usize);
		configuration.setHeight(height as usize);
		configuration.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
		// Core Media uses a signed 32-bit timescale. For larger numerators
		// request a rate above the target and let the channel enforce it.
		let interval = match i32::try_from(rate.numerator()) {
			Ok(scale) => CMTime::new(i64::from(rate.denominator()), scale),
			Err(_) => CMTime::new(1, rate.numerator().div_ceil(rate.denominator()) as i32),
		};
		configuration.setMinimumFrameInterval(interval);
		configuration.setShowsCursor(config.cursor.drawn());
	}

	// A still screen delivers only image-less buffers, which carry nothing to
	// encode, so the channel repeats the last picture instead.
	let chan = FrameChannel::repeating(rate.interval());
	let layout = Arc::new(Mutex::new(None));
	let delegate = Delegate::new(chan.clone(), layout.clone());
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

	Ok(StreamGuard {
		stream,
		chan,
		target,
		layout,
		_delegate: delegate,
		_dispatch: dispatch,
	})
}

/// List the displays.
pub(super) async fn displays() -> Result<Vec<Display>, Error> {
	let content = shareable_content().await?;
	let displays = unsafe { content.displays() };
	Ok((0..displays.count())
		.map(|index| {
			let display = displays.objectAtIndex(index);
			Display {
				id: index.to_string(),
				name: format!("Display {}", unsafe { display.displayID() }),
				width: unsafe { display.width() } as u32,
				height: unsafe { display.height() } as u32,
			}
		})
		.collect())
}

/// List the on-screen application windows.
pub(super) async fn windows() -> Result<Vec<Window>, Error> {
	let content = shareable_content().await?;
	let windows = unsafe { content.windows() };
	Ok((0..windows.count())
		.map(|index| windows.objectAtIndex(index))
		.filter(|window| unsafe { window.isOnScreen() } && unsafe { window.windowLayer() } == NORMAL_WINDOW_LAYER)
		.map(|window| {
			let frame = unsafe { window.frame() };
			Window {
				id: unsafe { window.windowID() }.to_string(),
				title: unsafe { window.title() }.map(|t| t.to_string()).unwrap_or_default(),
				app: unsafe { window.owningApplication() }
					.map(|app| unsafe { app.applicationName() }.to_string())
					.unwrap_or_default(),
				width: frame.size.width as u32,
				height: frame.size.height as u32,
			}
		})
		.collect())
}

/// List the applications owning at least one on-screen window.
///
/// Derived from the window list rather than `content.applications()`, which also
/// reports background processes that have nothing to capture.
pub(super) async fn apps() -> Result<Vec<App>, Error> {
	let content = shareable_content().await?;
	let windows = unsafe { content.windows() };

	let mut apps = Vec::new();
	let mut seen = std::collections::HashSet::new();
	for index in 0..windows.count() {
		let window = windows.objectAtIndex(index);
		if !unsafe { window.isOnScreen() } || unsafe { window.windowLayer() } != NORMAL_WINDOW_LAYER {
			continue;
		}
		let Some(app) = (unsafe { window.owningApplication() }) else {
			continue;
		};
		let id = unsafe { app.bundleIdentifier() }.to_string();
		if seen.insert(id.clone()) {
			apps.push(App {
				id,
				name: unsafe { app.applicationName() }.to_string(),
			});
		}
	}
	Ok(apps)
}

/// Resolve a display index (`None` = the main display, which ScreenCaptureKit
/// reports first).
fn find_display(content: &SCShareableContent, device: Option<&str>) -> Result<Retained<SCDisplay>, Error> {
	let displays = unsafe { content.displays() };
	// Accept a bare index or the `display:{index}` form a label reports, and
	// reject anything else rather than silently using display 0.
	let index = match device {
		None => 0,
		Some(spec) => spec
			.strip_prefix("display:")
			.unwrap_or(spec)
			.parse::<usize>()
			.map_err(|_| Error::codec(anyhow::anyhow!("invalid display selector {spec:?}")))?,
	};
	if index >= displays.count() {
		return Err(Error::SourceUnavailable(format!("no display at index {index}")));
	}
	Ok(displays.objectAtIndex(index))
}

/// Resolve a window by the id [`windows`] reports.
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

/// Resolve an application by bundle identifier.
fn find_app(content: &SCShareableContent, id: &str) -> Result<Retained<SCRunningApplication>, Error> {
	let apps = unsafe { content.applications() };
	(0..apps.count())
		.map(|index| apps.objectAtIndex(index))
		.find(|app| unsafe { app.bundleIdentifier() }.to_string() == id)
		.ok_or_else(|| Error::SourceUnavailable(format!("no running application with bundle id {id:?}")))
}

/// Resolve the application a process runs as.
fn find_process(content: &SCShareableContent, pid: u32) -> Result<Retained<SCRunningApplication>, Error> {
	let apps = unsafe { content.applications() };
	(0..apps.count())
		.map(|index| apps.objectAtIndex(index))
		.find(|app| unsafe { app.processID() }.cast_unsigned() == pid)
		.ok_or_else(|| Error::SourceUnavailable(format!("no running application with process id {pid}")))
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
	target: Target,
	/// Where the last picture shows the target.
	layout: Arc<Mutex<Option<Layout>>>,
	_delegate: Retained<Delegate>,
	_dispatch: DispatchRetained<DispatchQueue>,
}

// SAFETY: setup through startCapture runs in one poll. After a move, the only
// native call is the asynchronous stopCapture request, allowed from any thread,
// including while startup is pending. Callbacks on the dispatch queue share
// only the synchronized FrameChannel and layout. The delegate has no thread-bound state,
// and Objective-C and dispatch references can be released on any thread.
unsafe impl Send for StreamGuard {}

impl Drop for StreamGuard {
	fn drop(&mut self) {
		// Fire-and-forget stop; closing the channel unblocks any parked read.
		unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
		self.chan.close();
	}
}

/// Await the async `getShareableContent` to learn the available displays.
async fn shareable_content() -> Result<Retained<SCShareableContent>, Error> {
	let (tx, rx) = tokio::sync::oneshot::channel::<Result<Listing, String>>();
	// The completion block is not `Send`; scope it so it is released before the await.
	{
		let tx = std::sync::Mutex::new(Some(tx));
		let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
			let result = match unsafe { Retained::retain(content) } {
				Some(content) => Ok(Listing(content)),
				None => Err(error_message(error)),
			};
			if let Some(tx) = tx.lock().unwrap().take() {
				let _ = tx.send(result);
			}
		});
		unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
	}

	match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
		Ok(Ok(Ok(content))) => Ok(content.0),
		Ok(Ok(Err(msg))) => Err(Error::codec(anyhow::anyhow!("shareable content: {msg}"))),
		Ok(Err(_)) => Err(Error::codec(anyhow::anyhow!("shareable content handler dropped"))),
		Err(_) => Err(Error::codec(anyhow::anyhow!(
			"timed out listing shareable content (screen recording permission?)"
		))),
	}
}

/// Await the async `startCapture`, surfacing any error.
fn start_capture(stream: &SCStream) -> impl Future<Output = Result<(), Error>> + Send + use<> {
	let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
	let tx = std::sync::Mutex::new(Some(tx));
	let handler = RcBlock::new(move |error: *mut NSError| {
		let result = (!error.is_null()).then(|| error_message(error));
		if let Some(tx) = tx.lock().unwrap().take() {
			let _ = tx.send(result);
		}
	});
	unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };

	async move {
		match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
			Ok(Ok(None)) => Ok(()),
			Ok(Ok(Some(msg))) => Err(Error::codec(anyhow::anyhow!("start capture: {msg}"))),
			Ok(Err(_)) => Err(Error::codec(anyhow::anyhow!("start-capture handler dropped"))),
			Err(_) => Err(Error::codec(anyhow::anyhow!("timed out starting screen capture"))),
		}
	}
}

fn error_message(error: *mut NSError) -> String {
	match unsafe { error.as_ref() } {
		Some(error) => error.localizedDescription().to_string(),
		None => "unknown error".to_string(),
	}
}

struct Listing(Retained<SCShareableContent>);

// SAFETY: the completion queue hands off an immutable snapshot. The receiver
// reads it once and may release it on any thread, including on cancellation.
unsafe impl Send for Listing {}

struct DelegateIvars {
	chan: Arc<FrameChannel>,
	layout: Arc<Mutex<Option<Layout>>>,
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
				let info = frame_info(sample_buffer);
				let status = info.as_deref().and_then(frame_status);
				if status == Some(SCFrameStatus::Blank) || status == Some(SCFrameStatus::Suspended) {
					self.ivars().chan.forget();
				} else if let Some((frame, captured)) = surface_frame(sample_buffer) {
					*self.ivars().layout.lock().unwrap() = info.as_deref().and_then(frame_layout);
					self.ivars().chan.push_at(frame, captured);
				}
			}
		}
	}
);

/// What ScreenCaptureKit attached to a sample, by `SCStreamFrameInfo` key.
type FrameInfo = NSDictionary<NSString, AnyObject>;

fn frame_info(sample_buffer: &CMSampleBuffer) -> Option<Retained<FrameInfo>> {
	let attachments = unsafe { sample_buffer.sample_attachments_array(false) }?;
	// SAFETY: CFArray and CFDictionary are toll-free bridged to their Foundation
	// counterparts, and the retained array outlives this borrow.
	let attachments = unsafe { &*CFRetained::as_ptr(&attachments).as_ptr().cast::<NSArray<FrameInfo>>() };
	attachments.firstObject()
}

fn frame_status(info: &FrameInfo) -> Option<SCFrameStatus> {
	let status = info.objectForKey(unsafe { SCStreamFrameInfoStatus })?;
	Some(SCFrameStatus(status.downcast::<NSNumber>().ok()?.integerValue()))
}

fn frame_layout(info: &FrameInfo) -> Option<Layout> {
	let number = |key| Some(info.objectForKey(key)?.downcast::<NSNumber>().ok()?.doubleValue());
	let content = info.objectForKey(unsafe { SCStreamFrameInfoContentRect })?;
	Layout::new(
		rect(&*content.downcast::<NSDictionary>().ok()?)?,
		number(unsafe { SCStreamFrameInfoContentScale })?,
		number(unsafe { SCStreamFrameInfoScaleFactor })?,
	)
}

/// Read a rectangle that CoreGraphics wrote as a dictionary.
fn rect(dictionary: &NSDictionary) -> Option<CGRect> {
	let mut rect = CGRect::ZERO;
	// SAFETY: NSDictionary is toll-free bridged to CFDictionary, `rect` is
	// writable, and entries that do not make a rectangle fail the call.
	let read = unsafe {
		CGRectMakeWithDictionaryRepresentation(Some(&*(&raw const *dictionary).cast::<CFDictionary>()), &mut rect)
	};
	read.then_some(rect)
}

impl Delegate {
	fn new(chan: Arc<FrameChannel>, layout: Arc<Mutex<Option<Layout>>>) -> Retained<Self> {
		let this = Self::alloc().set_ivars(DelegateIvars { chan, layout });
		unsafe { msg_send![super(this), init] }
	}
}
