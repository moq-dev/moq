//! macOS app icons, and following what is on screen.
//!
//! Listing itself is ScreenCaptureKit's ([`screencapture::snapshot`]); this
//! decides when to list again. [`WindowEvents::Relist`] lists every
//! [`RELIST`] on its own thread, which needs nothing beyond Screen Recording.
//! [`WindowEvents::Accessibility`] lists again when something reports a
//! change: each app's windows through an `AXObserver`, apps launching and
//! quitting through `NSWorkspace`, and displays through CoreGraphics. The
//! last two deliver only while the main run loop runs, as an app's does, so
//! that mode checks for one at setup.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXObserver, AXUIElement};
use objc2_core_foundation::{
	CFArray, CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, CFString, CFType, kCFRunLoopCommonModes,
	kCFRunLoopDefaultMode,
};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGColorSpace, CGContext, CGDirectDisplayID, CGDisplayChangeSummaryFlags,
	CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGImageAlphaInfo,
	kCGColorSpaceSRGB,
};
use objc2_foundation::{
	NSBundle, NSNotification, NSNotificationName, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

use super::screencapture;
use super::watch::{Pace, Publisher};
use super::{Desktop, Icon, RELIST, Watch, WindowEvents};
use crate::Error;

/// The icon of the app with this id, as [`super::icon`] describes.
pub(super) fn icon(app: &str, size: u32) -> Result<Option<Icon>, Error> {
	let Some(bundle) = bundle(app)? else {
		return Ok(None);
	};
	// An app bundle without an icon of its own gets the system's generic app
	// icon from NSWorkspace, which is a made-up one.
	let info = NSBundle::bundleWithPath(&NSString::from_str(&bundle));
	let declared = info.is_some_and(|info| {
		["CFBundleIconFile", "CFBundleIconName", "CFBundleIcons"]
			.iter()
			.any(|key| info.objectForInfoDictionaryKey(&NSString::from_str(key)).is_some())
	});
	if !declared {
		return Ok(None);
	}
	let image = NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(&bundle));
	let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size as f64, size as f64));
	// SAFETY: `rect` outlives the call; no context or hints are passed.
	let Some(picture) = (unsafe { image.CGImageForProposedRect_context_hints(&mut rect, None, None) }) else {
		return Ok(None);
	};
	draw(&picture, size).map(Some)
}

/// The app bundle an app id names: a running instance's, or for a bundle
/// identifier the one LaunchServices would launch. An executable's path names
/// the bundle that contains it, or none.
fn bundle(app: &str) -> Result<Option<String>, Error> {
	if app.starts_with('/') {
		return Ok(Path::new(app)
			.ancestors()
			.skip(1)
			.find(|path| path.extension().is_some_and(|extension| extension == "app"))
			.map(|path| path.to_string_lossy().into_owned()));
	}
	let id = NSString::from_str(app);
	let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&id);
	let url = running
		.firstObject()
		.and_then(|app| app.bundleURL())
		.or_else(|| NSWorkspace::sharedWorkspace().URLForApplicationWithBundleIdentifier(&id));
	match url.and_then(|url| url.path()) {
		Some(path) => Ok(Some(path.to_string())),
		None => Err(Error::SourceUnavailable(format!(
			"no app with bundle identifier {app:?}"
		))),
	}
}

/// Draw `picture` into `size` x `size` straight-alpha sRGB pixels, keeping its
/// aspect.
fn draw(picture: &objc2_core_graphics::CGImage, size: u32) -> Result<Icon, Error> {
	let (source_width, source_height) = (
		objc2_core_graphics::CGImage::width(Some(picture)) as f64,
		objc2_core_graphics::CGImage::height(Some(picture)) as f64,
	);
	let scale = f64::from(size) / source_width.max(source_height).max(1.0);
	let width = ((source_width * scale).round() as u32).max(1);
	let height = ((source_height * scale).round() as u32).max(1);
	// `icon` bounds `size`, so these sides are small, but the buffer handed to
	// CoreGraphics must hold what its dimensions say whatever the caller.
	let length = (width as usize)
		.checked_mul(height as usize)
		.and_then(|pixels| pixels.checked_mul(4))
		.ok_or_else(|| Error::UnsupportedConfig(format!("a {width}x{height} icon")))?;
	let mut rgba = vec![0u8; length];
	// SAFETY: kCGColorSpaceSRGB is a static CFString.
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
		.ok_or_else(|| Error::codec(anyhow::anyhow!("no sRGB color space")))?;
	// SAFETY: `rgba` holds `height` rows of `width * 4` bytes and outlives the
	// context, which is dropped at the end of this function.
	let context = unsafe {
		CGBitmapContextCreate(
			rgba.as_mut_ptr().cast(),
			width as usize,
			height as usize,
			8,
			width as usize * 4,
			Some(&space),
			CGImageAlphaInfo::PremultipliedLast.0,
		)
	}
	.ok_or_else(|| Error::codec(anyhow::anyhow!("create a {width}x{height} bitmap context")))?;
	let bounds = objc2_core_foundation::CGRect::new(
		objc2_core_foundation::CGPoint::new(0.0, 0.0),
		objc2_core_foundation::CGSize::new(width as f64, height as f64),
	);
	CGContext::draw_image(Some(&context), bounds, Some(picture));
	drop(context);
	// CoreGraphics draws only premultiplied alpha; undo it.
	for pixel in rgba.as_chunks_mut::<4>().0 {
		let alpha = u32::from(pixel[3]);
		if alpha != 0 && alpha != 255 {
			for channel in &mut pixel[..3] {
				*channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
			}
		}
	}
	Ok(Icon { width, height, rgba })
}

/// How long [`main_run_loop`] waits for the main run loop to take a turn.
const MAIN_RUN_LOOP: std::time::Duration = std::time::Duration::from_secs(5);

/// Fail unless the main run loop is running, naming `what` needs it.
///
/// AVFoundation, `NSWorkspace`, and CoreGraphics deliver their change
/// notifications through it, so without one a watch would stay silent. A loop
/// inside a turn passes at once, which includes a call from one of its own
/// callbacks. Otherwise, since an app's main thread spends part of each turn
/// outside the loop handling the event it took, this asks the loop to run a
/// block rather than refusing on one sample.
pub(super) async fn main_run_loop(what: &str) -> Result<(), Error> {
	let refused = || {
		Error::Unsupported(format!(
			"{what} on macOS needs the main run loop running, as an app's is, since the system reports those changes through it"
		))
	};
	let turned = match main_loop() {
		None => return Err(refused()),
		Some(MainLoop::Running) => return Ok(()),
		Some(MainLoop::Probe(turned)) => turned,
	};
	let turned = kio::wait(|waiter| {
		turned
			.poll(waiter, |ran| match **ran {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|ran| ran.is_ok())
	});
	match kio::clock::timeout(MAIN_RUN_LOOP, turned).await {
		Ok(true) => Ok(()),
		Ok(false) | Err(_) => Err(refused()),
	}
}

/// What [`main_loop`] found.
enum MainLoop {
	/// Inside a turn now, such as when asked from one of its callbacks.
	Running,
	/// Turns true once the loop runs the probe's block.
	Probe(kio::Consumer<bool>),
}

/// The probe still queued on the main run loop, shared by every watch waiting
/// on it, so a process whose loop never turns holds one block however often
/// it asks.
static PROBE: Mutex<Option<kio::Consumer<bool>>> = Mutex::new(None);

/// Whether the main run loop is turning now, else a probe of its next turn;
/// `None` without one. Synchronous, so no block or run loop is held across
/// the caller's wait.
fn main_loop() -> Option<MainLoop> {
	let main = CFRunLoop::main()?;
	if main.current_mode().is_some() {
		return Some(MainLoop::Running);
	}
	let mut probe = PROBE.lock().unwrap();
	// One that ran says only that the loop turned then, so ask again.
	if let Some(queued) = probe.as_ref().filter(|queued| !*queued.read()) {
		return Some(MainLoop::Probe(queued.clone()));
	}
	let ran = kio::Producer::new(false);
	let turned = ran.consume();
	let ran = Mutex::new(Some(ran));
	let block = block2::RcBlock::new(move || {
		if let Some(ran) = ran.lock().unwrap().take()
			&& let Ok(mut ran) = ran.write()
		{
			*ran = true;
		}
	});
	// SAFETY: kCFRunLoopCommonModes is a static CFString, and the run loop
	// copies the block, which captures only owned, thread-safe values.
	unsafe { main.perform_block(kCFRunLoopCommonModes.map(|mode| &**mode), Some(&block)) };
	main.wake_up();
	*probe = Some(turned.clone());
	Some(MainLoop::Probe(turned))
}

/// Follow the desktop, learning of window changes as `events` says.
pub(super) async fn watch(events: WindowEvents) -> Result<Watch<Desktop>, Error> {
	if events == WindowEvents::Accessibility {
		// SAFETY: takes no arguments and only reads this process's trust.
		if !unsafe { AXIsProcessTrusted() } {
			return Err(Error::Unsupported(
				"following windows through the Accessibility API needs this process to be granted Accessibility in System Settings > Privacy & Security > Accessibility"
					.to_string(),
			));
		}
		main_run_loop("following apps and displays through the Accessibility API").await?;
	}
	let publisher = Publisher::new();
	publisher.publish(screencapture::desktop().await?);
	let publisher = Arc::new(publisher);
	let backend: Box<dyn std::any::Any + Send> = match events {
		WindowEvents::Relist => Box::new(Relist::spawn(publisher.clone())?),
		WindowEvents::Accessibility => Box::new(Observe::spawn(publisher.clone())?),
	};
	Ok(Watch::new(&publisher, backend))
}

/// [`WindowEvents::Relist`]'s thread, stopped and joined on drop.
struct Relist {
	stop: Arc<(Mutex<bool>, Condvar)>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Relist {
	fn spawn(publisher: Arc<Publisher<Desktop>>) -> Result<Self, Error> {
		let stop = Arc::new((Mutex::new(false), Condvar::new()));
		let thread = std::thread::Builder::new()
			.name("moq-relist".into())
			.spawn({
				let stop = stop.clone();
				move || {
					let (stopped, wake) = &*stop;
					loop {
						let guard = stopped.lock().unwrap();
						let (guard, _) = wake.wait_timeout_while(guard, RELIST, |stopped| !*stopped).unwrap();
						if *guard {
							return;
						}
						drop(guard);
						let listed = objc2::rc::autoreleasepool(|_| {
							screencapture::shareable_content_blocking()
								.map(|content| publisher.publish(screencapture::snapshot(&content)))
						});
						if let Err(error) = listed
							&& !relist_failed(&publisher, error)
						{
							return;
						}
					}
				}
			})
			.map_err(|error| Error::codec(anyhow::anyhow!("start the relist thread: {error}")))?;
		Ok(Self {
			stop,
			thread: Some(thread),
		})
	}
}

impl Drop for Relist {
	fn drop(&mut self) {
		let (stopped, wake) = &*self.stop;
		*stopped.lock().unwrap() = true;
		wake.notify_one();
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Handle a listing a watch could not take: end the watch if Screen Recording
/// was taken away, and otherwise keep the last list to try again, since a
/// listing also fails while another process asks ScreenCaptureKit at the same
/// moment. Returns whether the watch goes on.
fn relist_failed(publisher: &Publisher<Desktop>, error: Error) -> bool {
	if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
		publisher.fail(Error::PermissionDenied(
			"Screen Recording was taken away while following windows".to_string(),
		));
		return false;
	}
	tracing::warn!(%error, "could not list windows; keeping the last list and trying again");
	true
}

/// What other threads tell [`WindowEvents::Accessibility`]'s thread.
struct Signal {
	/// Something changed, so list again.
	changed: AtomicBool,
	/// The watch was dropped.
	stop: AtomicBool,
	/// Wakes the thread's run loop. Set once the loop is running.
	wake: Mutex<Option<Wake>>,
}

impl Signal {
	fn notify(&self) {
		if let Some(wake) = &*self.wake.lock().unwrap() {
			wake.0.signal();
			wake.1.wake_up();
		}
	}
}

/// The thread's wake-up source and run loop.
struct Wake(CFRetained<CFRunLoopSource>, CFRetained<CFRunLoop>);
// SAFETY: CFRunLoopSourceSignal and CFRunLoopWakeUp are the documented way
// to wake a run loop from another thread, and the retains are atomic.
unsafe impl Send for Wake {}

/// [`WindowEvents::Accessibility`]'s thread and the observers that wake it,
/// all removed on drop.
struct Observe {
	signal: Arc<Signal>,
	thread: Option<std::thread::JoinHandle<()>>,
	_workspace: Observers,
}

impl Observe {
	fn spawn(publisher: Arc<Publisher<Desktop>>) -> Result<Self, Error> {
		let signal = Arc::new(Signal {
			changed: AtomicBool::new(false),
			stop: AtomicBool::new(false),
			wake: Mutex::new(None),
		});
		let (ready, started) = std::sync::mpsc::sync_channel(1);
		let thread = std::thread::Builder::new()
			.name("moq-ax".into())
			.spawn({
				let signal = signal.clone();
				move || observe(&publisher, &signal, ready)
			})
			.map_err(|error| Error::codec(anyhow::anyhow!("start the Accessibility thread: {error}")))?;
		let mut this = Self {
			signal: signal.clone(),
			thread: Some(thread),
			_workspace: Observers::default(),
		};
		started
			.recv()
			.map_err(|_| Error::codec(anyhow::anyhow!("the Accessibility thread exited at start")))?;
		// Apps launching and quitting, and a switch of Space, which changes
		// which windows are on screen without any window changing. NSWorkspace
		// posts these on the main thread.
		let center = NSWorkspace::sharedWorkspace().notificationCenter();
		for name in [
			"NSWorkspaceDidLaunchApplicationNotification",
			"NSWorkspaceDidTerminateApplicationNotification",
			"NSWorkspaceActiveSpaceDidChangeNotification",
		] {
			let signal = signal.clone();
			this._workspace.observe(&center, &NSString::from_str(name), move || {
				signal.changed.store(true, Ordering::Release);
				signal.notify();
			});
		}
		Ok(this)
	}
}

impl Drop for Observe {
	fn drop(&mut self) {
		self.signal.stop.store(true, Ordering::Release);
		self.signal.notify();
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Run [`WindowEvents::Accessibility`]'s thread: list again whenever an
/// observer reports a change, paced, until stopped.
fn observe(publisher: &Publisher<Desktop>, signal: &Arc<Signal>, ready: std::sync::mpsc::SyncSender<()>) {
	let Some(run_loop) = CFRunLoop::current() else {
		return publisher.fail(Error::codec(anyhow::anyhow!("no run loop on the Accessibility thread")));
	};
	// A source only other threads signal: it wakes the loop, and keeps a loop
	// with no app to observe from returning at once.
	let mut context = CFRunLoopSourceContext {
		version: 0,
		info: std::ptr::null_mut(),
		retain: None,
		release: None,
		copyDescription: None,
		equal: None,
		hash: None,
		schedule: None,
		cancel: None,
		perform: Some(nothing),
	};
	// SAFETY: the context is copied at creation and names no info pointer.
	let Some(source) = (unsafe { CFRunLoopSource::new(None, 0, &mut context) }) else {
		return publisher.fail(Error::codec(anyhow::anyhow!("create a run loop source")));
	};
	// SAFETY: kCFRunLoopDefaultMode is a static CFString.
	let mode = unsafe { kCFRunLoopDefaultMode };
	run_loop.add_source(Some(&source), mode);
	*signal.wake.lock().unwrap() = Some(Wake(source.clone(), run_loop.clone()));

	let info = Arc::as_ptr(signal) as *mut c_void;
	// SAFETY: `info` points at `signal`, which outlives the registration: it is
	// removed below before this function returns.
	let registered = unsafe { CGDisplayRegisterReconfigurationCallback(Some(display_changed), info) };
	if registered.0 != 0 {
		return publisher.fail(Error::codec(anyhow::anyhow!(
			"register for display changes: CGError {}",
			registered.0
		)));
	}
	let _ = ready.send(());

	let mut observers: HashMap<i32, Observer> = HashMap::new();
	let mut pace = Pace::default();
	// When to list again after a listing failed.
	let mut retry: Option<kio::clock::Instant> = None;
	// Observe the apps already running before the first change.
	pace.changed();
	loop {
		if signal.stop.load(Ordering::Acquire) {
			break;
		}
		let now = kio::clock::Instant::now();
		if signal.changed.swap(false, Ordering::AcqRel) || retry.take_if(|at| now >= *at).is_some() {
			pace.changed();
		}
		if pace.due(now) {
			let listed = objc2::rc::autoreleasepool(|_| {
				screencapture::shareable_content_blocking().map(|content| {
					publisher.publish(screencapture::snapshot(&content));
					sync(&mut observers, &content, info);
				})
			});
			if let Err(error) = listed {
				if !relist_failed(publisher, error) {
					break;
				}
				retry = Some(now.saturating_add(RELIST));
			}
			continue;
		}
		let wait = [pace.timeout(now), retry.map(|at| at.saturating_duration_since(now))]
			.into_iter()
			.flatten()
			.min();
		let seconds = wait.map_or(3600.0, |wait| wait.as_secs_f64());
		CFRunLoop::run_in_mode(mode, seconds, true);
	}
	// SAFETY: removes the registration made above with the same arguments.
	unsafe { CGDisplayRemoveReconfigurationCallback(Some(display_changed), info) };
	for (_, observer) in observers.drain() {
		run_loop.remove_source(Some(&observer.source), mode);
	}
	source.invalidate();
	*signal.wake.lock().unwrap() = None;
}

unsafe extern "C-unwind" fn nothing(_: *mut c_void) {}

/// The window changes an `AXObserver` asks each app's element for.
const NOTIFICATIONS: [&str; 7] = [
	"AXWindowCreated",
	"AXWindowMoved",
	"AXWindowResized",
	"AXWindowMiniaturized",
	"AXWindowDeminiaturized",
	"AXApplicationHidden",
	"AXApplicationShown",
];

/// The changes asked of each window's own element: asked of the app's, they
/// would come for every label it retitles and every menu it closes.
const WINDOW_NOTIFICATIONS: [&str; 2] = ["AXTitleChanged", "AXUIElementDestroyed"];

/// How long an Accessibility call waits on an app, so a hung app holds up a
/// listing for a moment rather than the system's default of about 6 s a call.
const AX_TIMEOUT: f32 = 0.25;

/// One app's observer, kept while the app runs.
struct Observer {
	observer: CFRetained<AXObserver>,
	element: CFRetained<AXUIElement>,
	source: CFRetained<CFRunLoopSource>,
	/// The notifications the app refused for now, such as while it is still
	/// launching, asked for again on each listing.
	missing: Vec<&'static str>,
	/// The windows asked for [`WINDOW_NOTIFICATIONS`].
	windows: Vec<CFRetained<AXUIElement>>,
}

impl Observer {
	/// Ask for each missing notification, keeping those the app refused for
	/// now.
	fn register(&mut self, pid: i32, info: *mut c_void) {
		self.missing.retain(|name| {
			let notification = CFString::from_str(name);
			// SAFETY: `info` points at the signal, which outlives the observer.
			let error = unsafe { self.observer.add_notification(&self.element, &notification, info) };
			match error {
				AXError::Success | AXError::NotificationAlreadyRegistered => false,
				// This app never sends it, so asking again is wasted.
				AXError::NotificationUnsupported => false,
				_ => {
					tracing::trace!(
						pid,
						notification = name,
						error = error.0,
						"could not observe an app notification"
					);
					true
				}
			}
		});
	}

	/// Ask each window the app lists that is not followed yet for
	/// [`WINDOW_NOTIFICATIONS`], and forget windows it no longer lists.
	fn follow_windows(&mut self, pid: i32, info: *mut c_void) {
		let attribute = CFString::from_static_str("AXWindows");
		let mut value: *const CFType = std::ptr::null();
		// SAFETY: `value` is a valid out pointer.
		let error = unsafe { self.element.copy_attribute_value(&attribute, NonNull::from(&mut value)) };
		let Some(value) = NonNull::new(value.cast_mut()).filter(|_| error == AXError::Success) else {
			return;
		};
		// SAFETY: AXUIElementCopyAttributeValue returned a +1 reference.
		let value = unsafe { CFRetained::from_raw(value) };
		let Ok(windows) = value.downcast::<CFArray>() else {
			return;
		};
		// SAFETY: `AXWindows` is an array of window elements.
		let windows = unsafe { CFRetained::cast_unchecked::<CFArray<AXUIElement>>(windows) }.to_vec();
		self.windows.retain(|known| windows.contains(known));
		for window in windows {
			if self.windows.contains(&window) {
				continue;
			}
			// SAFETY: the observer and window are valid, and `info` points at the
			// signal, which outlives the observer.
			match unsafe { follow_window(&self.observer, &window, info) } {
				true => self.windows.push(window),
				// Asked again on the next listing.
				false => tracing::trace!(pid, "could not observe a window"),
			}
		}
	}
}

/// Observe every app `content` lists that is not observed yet, and drop the
/// observers of apps that quit.
fn sync(
	observers: &mut HashMap<i32, Observer>,
	content: &objc2_screen_capture_kit::SCShareableContent,
	info: *mut c_void,
) {
	let Some(run_loop) = CFRunLoop::current() else {
		return;
	};
	// SAFETY: kCFRunLoopDefaultMode is a static CFString.
	let mode = unsafe { kCFRunLoopDefaultMode };
	let apps = unsafe { content.applications() };
	let running: Vec<i32> = (0..apps.count())
		.map(|index| unsafe { apps.objectAtIndex(index).processID() })
		.collect();
	observers.retain(|pid, observer| {
		let keep = running.contains(pid);
		if !keep {
			run_loop.remove_source(Some(&observer.source), mode);
		}
		keep
	});
	for pid in running {
		if let Some(observer) = observers.get_mut(&pid) {
			if !observer.missing.is_empty() {
				observer.register(pid, info);
			}
			observer.follow_windows(pid, info);
			continue;
		}
		let mut raw = std::ptr::null_mut();
		// SAFETY: `raw` is a valid out pointer and `window_changed` matches
		// AXObserverCallback.
		let error = unsafe { AXObserver::create(pid, Some(window_changed), NonNull::from(&mut raw)) };
		let Some(observer) = NonNull::new(raw).filter(|_| error.0 == 0) else {
			// An app that is not scriptable, such as a background agent, has
			// nothing to observe.
			tracing::trace!(pid, error = error.0, "could not observe an app's windows");
			continue;
		};
		// SAFETY: AXObserverCreate returned a +1 reference.
		let observer = unsafe { CFRetained::from_raw(observer) };
		// SAFETY: `pid` is a running process; the element is a +1 reference.
		let element: CFRetained<AXUIElement> = unsafe { AXUIElement::new_application(pid) };
		// SAFETY: the element is valid; the timeout covers every call made through it.
		unsafe { element.set_messaging_timeout(AX_TIMEOUT) };
		// SAFETY: the observer is valid; the source is a +0 reference retained here.
		let source = unsafe { observer.run_loop_source() };
		run_loop.add_source(Some(&source), mode);
		let mut observer = Observer {
			observer,
			element,
			source,
			missing: NOTIFICATIONS.to_vec(),
			windows: Vec::new(),
		};
		// What the app accepts is heard at once; what it refuses, such as
		// while it is still launching, is asked for again on the next listing.
		observer.register(pid, info);
		observer.follow_windows(pid, info);
		observers.insert(pid, observer);
	}
}

/// Ask a window for each of [`WINDOW_NOTIFICATIONS`], returning whether every
/// one is settled: registered, or one the window never sends.
///
/// # Safety
///
/// `info` must point at the `Signal` that outlives `observer`.
unsafe fn follow_window(observer: &AXObserver, window: &AXUIElement, info: *mut c_void) -> bool {
	// SAFETY: the element is valid; the timeout belongs to the element it is set on.
	unsafe { window.set_messaging_timeout(AX_TIMEOUT) };
	// Each is asked for on its own, so a refused title doesn't leave a close unheard.
	let settled: Vec<bool> = WINDOW_NOTIFICATIONS
		.iter()
		.map(|name| {
			// SAFETY: as the caller promises.
			let error = unsafe { observer.add_notification(window, &CFString::from_str(name), info) };
			matches!(
				error,
				AXError::Success | AXError::NotificationAlreadyRegistered | AXError::NotificationUnsupported
			)
		})
		.collect();
	settled.into_iter().all(|settled| settled)
}

unsafe extern "C-unwind" fn window_changed(
	observer: NonNull<AXObserver>,
	element: NonNull<AXUIElement>,
	notification: NonNull<CFString>,
	info: *mut c_void,
) {
	// A new window is followed at once, so a title it takes before the
	// listing this starts is still heard; the listing keeps it followed.
	// SAFETY: the callback's arguments are valid for its duration.
	if unsafe { notification.as_ref() }.to_string() == "AXWindowCreated" {
		// SAFETY: as above, and `info` is the signal the observer was made with.
		unsafe { follow_window(observer.as_ref(), element.as_ref(), info) };
	}
	// SAFETY: `info` is the `Signal` the observer was registered with, which
	// outlives every observer.
	let signal = unsafe { &*(info as *const Signal) };
	signal.changed.store(true, Ordering::Release);
}

unsafe extern "C-unwind" fn display_changed(_: CGDirectDisplayID, _: CGDisplayChangeSummaryFlags, info: *mut c_void) {
	// SAFETY: `info` is the `Signal` the callback was registered with, which
	// outlives the registration.
	let signal = unsafe { &*(info as *const Signal) };
	signal.changed.store(true, Ordering::Release);
	signal.notify();
}

/// Notification observers, removed on drop.
#[derive(Default)]
pub(super) struct Observers(Vec<(Retained<objc2_foundation::NSNotificationCenter>, Token)>);

/// What `addObserverForName:object:queue:usingBlock:` hands back.
type Token = Retained<ProtocolObject<dyn NSObjectProtocol>>;

// SAFETY: NSNotificationCenter is thread-safe, including removeObserver:, and
// the tokens are only handed back to it.
unsafe impl Send for Observers {}

impl Observers {
	/// Call `changed` on each `name` posted to `center`, on the posting thread.
	pub fn observe(
		&mut self,
		center: &objc2_foundation::NSNotificationCenter,
		name: &NSNotificationName,
		changed: impl Fn() + 'static,
	) {
		let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| changed());
		// SAFETY: the block is copied by the center and takes the declared argument.
		let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
		self.0.push((center.retain(), token));
	}
}

impl Drop for Observers {
	fn drop(&mut self) {
		for (center, token) in self.0.drain(..) {
			// SAFETY: `token` came from this center's addObserverForName.
			unsafe { center.removeObserver(token.as_ref()) };
		}
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;
	use crate::capture::{App, Config, Source, Window};

	/// An app without a bundle: `osascript` showing one solid red window, whose
	/// title follows a control file and which quits when the file says `quit`.
	struct Unbundled {
		child: std::process::Child,
		control: std::path::PathBuf,
	}

	const SCRIPT: &str = r#"
ObjC.import('Cocoa');
function run(argv) {
	var control = argv[0];
	var app = $.NSApplication.sharedApplication;
	app.setActivationPolicy($.NSApplicationActivationPolicyRegular);
	var w = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(200, 200, 320, 240), 15, 2, false);
	w.title = argv[1];
	w.backgroundColor = $.NSColor.redColor;
	w.makeKeyAndOrderFront(null);
	$.NSTimer.scheduledTimerWithTimeIntervalRepeatsBlock(0.05, true, function(timer) {
		var s = $.NSString.stringWithContentsOfFileEncodingError(control, $.NSUTF8StringEncoding, null);
		if (s.isNil()) { return; }
		s = s.js.trim();
		if (s == "quit") { $.NSApp.terminate(null); }
		else if (s.length > 0 && s != w.title.js) { w.title = s; }
	});
	app.run;
}
"#;

	impl Unbundled {
		fn open(title: &str) -> Self {
			let control = std::env::temp_dir().join(format!("moq-video-window-{}-{title}", std::process::id()));
			std::fs::write(&control, "").unwrap();
			let child = std::process::Command::new("/usr/bin/osascript")
				.args(["-l", "JavaScript", "-e", SCRIPT])
				.arg(&control)
				.arg(title)
				.spawn()
				.expect("run osascript");
			Self { child, control }
		}

		fn send(&self, line: &str) {
			std::fs::write(&self.control, line).unwrap();
		}
	}

	impl Drop for Unbundled {
		fn drop(&mut self) {
			let _ = self.child.kill();
			let _ = self.child.wait();
			let _ = std::fs::remove_file(&self.control);
		}
	}

	const OSASCRIPT: &str = "/usr/bin/osascript";

	/// Wait for the watch to hand out a desktop matching `want`.
	async fn until(watch: &mut Watch<Desktop>, want: impl Fn(&Desktop) -> bool) -> Desktop {
		let wait = async {
			loop {
				let desktop = watch.next().await.expect("watch");
				if want(&desktop) {
					return desktop;
				}
			}
		};
		kio::clock::timeout(Duration::from_secs(10), wait)
			.await
			.expect("the watch reported the change")
	}

	fn titled<'a>(desktop: &'a Desktop, title: &str) -> Vec<&'a Window> {
		desktop.windows.iter().filter(|window| window.title == title).collect()
	}

	#[tokio::test]
	#[ignore = "needs a macOS desktop session with Screen Recording granted; opens test windows"]
	async fn mac_groups_bundled_and_unbundled_apps_with_icons_and_placements() {
		kio::clock::host_time();
		let _one = Unbundled::open("moq list one");
		let _two = Unbundled::open("moq list two");
		let mut watch = Watch::desktop(WindowEvents::Relist).await.expect("watch");
		let desktop = until(&mut watch, |desktop| {
			titled(desktop, "moq list one").len() == 1 && titled(desktop, "moq list two").len() == 1
		})
		.await;
		println!("{desktop:#?}");

		// Two processes of one unbundled executable are one app, named by its path.
		let unbundled: Vec<&App> = desktop.apps.iter().filter(|app| app.id == OSASCRIPT).collect();
		assert_eq!(unbundled.len(), 1);
		for title in ["moq list one", "moq list two"] {
			let window = titled(&desktop, title)[0];
			assert_eq!(window.app, OSASCRIPT);
			assert!(!window.minimized);
			assert_eq!(window.placements.len(), 1, "{window:?}");
			let placement = &window.placements[0];
			let display = desktop
				.displays
				.iter()
				.find(|display| display.id == placement.display)
				.expect("placed on a listed display");
			assert!(placement.x + placement.width <= display.width);
			assert!(placement.y + placement.height <= display.height);
		}
		for window in &desktop.windows {
			assert!(desktop.apps.iter().any(|app| app.id == window.app), "{window:?}");
		}

		// An unbundled executable has no icon of its own.
		assert_eq!(crate::capture::icon(OSASCRIPT, 64).await.unwrap(), None);
		// A bundled app has its bundle's, drawn at the size asked.
		let icon = crate::capture::icon("com.apple.finder", 64)
			.await
			.unwrap()
			.expect("Finder has an icon");
		assert_eq!((icon.width, icon.height), (64, 64));
		assert_eq!(icon.rgba.len(), 64 * 64 * 4);
		assert!(icon.rgba.chunks(4).any(|pixel| pixel[3] == 255), "some of it is opaque");
		assert!(crate::capture::icon("dev.moq.no-such-app", 64).await.is_err());
	}

	#[tokio::test]
	#[ignore = "needs a macOS desktop session with Screen Recording granted; opens a test window"]
	async fn mac_relist_watch_sees_a_window_open_retitle_and_close() {
		kio::clock::host_time();
		let mut watch = Watch::desktop(WindowEvents::Relist).await.expect("watch");
		let first = watch.next().await.expect("the current list at once");
		assert!(titled(&first, "moq watch").is_empty());

		let window = Unbundled::open("moq watch");
		let opened = until(&mut watch, |desktop| titled(desktop, "moq watch").len() == 1).await;
		let id = titled(&opened, "moq watch")[0].id.clone();

		window.send("moq watch retitled");
		let retitled = until(&mut watch, |desktop| titled(desktop, "moq watch retitled").len() == 1).await;
		assert_eq!(
			titled(&retitled, "moq watch retitled")[0].id,
			id,
			"the id outlives a retitle"
		);

		window.send("quit");
		until(&mut watch, |desktop| {
			desktop.windows.iter().all(|window| window.id != id)
		})
		.await;
	}

	#[tokio::test]
	#[ignore = "needs a macOS desktop session with Screen Recording granted; opens a test window"]
	async fn mac_captures_an_unbundled_app_by_its_identity() {
		kio::clock::host_time();
		let _window = Unbundled::open("moq capture app");
		let mut watch = Watch::desktop(WindowEvents::Relist).await.expect("watch");
		let desktop = until(&mut watch, |desktop| titled(desktop, "moq capture app").len() == 1).await;
		let app = desktop.apps.iter().find(|app| app.id == OSASCRIPT).unwrap();
		let config = Config {
			source: app.source().expect("apps capture on macOS"),
			width: Some(320),
			height: Some(180),
			output: crate::Output::Cpu,
			..Default::default()
		};
		let mut stream = crate::capture::open(&config).await.expect("open the app");
		let frame = stream.read().await.unwrap().expect("a frame");
		assert_eq!(frame.size(), crate::Size::new(320, 180));
		// An empty id never selects an app.
		let empty = Config {
			source: Source::App(String::new()),
			..Default::default()
		};
		assert!(crate::capture::open(&empty).await.is_err());
	}

	/// This process's CPU time, user plus system.
	fn cpu() -> Duration {
		let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
		// SAFETY: `usage` is writable and RUSAGE_SELF is valid.
		assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) }, 0);
		// SAFETY: getrusage filled it.
		let usage = unsafe { usage.assume_init() };
		let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
		time(usage.ru_utime) + time(usage.ru_stime)
	}

	/// Read a picture stream of `source` at a picker's size and rate for
	/// `span`, returning the frames read and this process's CPU share.
	async fn picture(source: Source, width: u32, height: u32, span: Duration) -> (usize, f64) {
		let config = Config {
			source,
			width: Some(width),
			height: Some(height),
			framerate: Some(crate::FrameRate::integer(1)),
			output: crate::Output::Cpu,
			..Default::default()
		};
		let mut stream = crate::capture::open(&config).await.expect("open a picture");
		let start = (kio::clock::Instant::now(), cpu());
		let mut frames = 0;
		while kio::clock::Instant::now().saturating_duration_since(start.0) < span {
			let frame = stream.read().await.unwrap().expect("a frame");
			assert!(
				matches!(frame.surface, crate::Surface::I420(_)),
				"pictures are CPU pixels"
			);
			assert!(frame.size().width <= width && frame.size().height <= height);
			frames += 1;
		}
		let elapsed = kio::clock::Instant::now().saturating_duration_since(start.0);
		let share = (cpu() - start.1).as_secs_f64() / elapsed.as_secs_f64();
		(frames, share)
	}

	#[tokio::test]
	#[ignore = "needs a macOS desktop session with Screen Recording granted; measures for 20 seconds"]
	async fn mac_picture_cost() {
		kio::clock::host_time();
		let _window = Unbundled::open("moq picture");
		let mut watch = Watch::desktop(WindowEvents::Relist).await.expect("watch");
		let desktop = until(&mut watch, |desktop| titled(desktop, "moq picture").len() == 1).await;
		drop(watch);
		let display = &desktop.displays[0];
		let window = titled(&desktop, "moq picture")[0];
		let span = Duration::from_secs(10);
		let (frames, share) = picture(display.source(), 320, 320 * display.height / display.width, span).await;
		println!(
			"display {}x{} as 320 wide at 1 fps: {frames} frames, {:.2}% of a core",
			display.width,
			display.height,
			share * 100.0
		);
		let (frames, share) = picture(window.source(), 160, 160 * window.height / window.width, span).await;
		println!(
			"window {}x{} as 160 wide at 1 fps: {frames} frames, {:.2}% of a core",
			window.width,
			window.height,
			share * 100.0
		);
	}

	#[tokio::test(start_paused = true)]
	async fn watches_needing_the_main_run_loop_refuse_without_one() {
		// A test thread runs no main run loop, and a CI runner grants no
		// Accessibility, so both refuse at setup whichever check comes first.
		assert!(matches!(
			Watch::desktop(WindowEvents::Accessibility).await,
			Err(Error::Unsupported(_))
		));
		assert!(matches!(Watch::cameras().await, Err(Error::Unsupported(_))));
	}
}
