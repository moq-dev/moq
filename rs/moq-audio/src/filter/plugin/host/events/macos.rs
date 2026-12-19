//! The Cocoa event loop and editor windows.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
	NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent, NSEventMask, NSEventModifierFlags,
	NSEventType, NSView, NSWindow, NSWindowStyleMask, NSWindowWillCloseNotification,
};
use objc2_foundation::{
	NSDate, NSDefaultRunLoopMode, NSNotification, NSNotificationCenter, NSObjectProtocol, NSPoint, NSRect, NSSize,
	NSString,
};

/// The main thread's Cocoa application, started when the first editor opens.
pub(crate) struct Events {
	/// The main thread, which Cocoa needs, when the host serves on it.
	main: Option<MainThreadMarker>,
	app: Option<Retained<NSApplication>>,
	waker: Waker,
}

/// Wakes the event loop from any thread.
#[derive(Clone, Default)]
pub(crate) struct Waker {
	/// A wake is on its way to the main thread.
	queued: Arc<AtomicBool>,
}

impl Waker {
	pub(crate) fn wake(&self) {
		// One wake waiting is enough, and keeps a main thread that is not
		// running the event loop from piling them up.
		if self.queued.swap(true, Ordering::AcqRel) {
			return;
		}
		let queued = self.queued.clone();
		// The main queue runs inside the event loop, where an event of our own ends its wait.
		DispatchQueue::main().exec_async(move || {
			queued.store(false, Ordering::Release);
			let Some(main) = MainThreadMarker::new() else { return };
			let event =
				NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
					NSEventType::ApplicationDefined,
					NSPoint::ZERO,
					NSEventModifierFlags::empty(),
					0.0,
					0,
					None,
					0,
					0,
					0,
				);
			if let Some(event) = event {
				NSApplication::sharedApplication(main).postEvent_atStart(&event, false);
			}
		});
	}
}

impl Events {
	pub(crate) fn new() -> Result<Self, String> {
		Ok(Self {
			main: MainThreadMarker::new(),
			app: None,
			waker: Waker::default(),
		})
	}

	pub(crate) fn waker(&self) -> Waker {
		self.waker.clone()
	}

	/// Start the application, which any window a plugin opens needs.
	pub(crate) fn start(&mut self) -> Result<(), String> {
		let main = self
			.main
			.ok_or("an editor needs the plugin host to serve on its main thread")?;
		if self.app.is_none() {
			let app = NSApplication::sharedApplication(main);
			// No dock icon or menu bar: the window belongs to the application that asked for it.
			app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
			app.finishLaunching();
			self.app = Some(app);
		}
		Ok(())
	}

	/// Dispatch the next event, waiting for one or a wake.
	pub(crate) fn pump(&mut self) {
		let Some(app) = &self.app else { return };
		// SAFETY: an immutable string constant AppKit defines.
		let mode = unsafe { NSDefaultRunLoopMode };
		let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
			NSEventMask::Any,
			Some(&NSDate::distantFuture()),
			mode,
			true,
		);
		if let Some(event) = event {
			app.sendEvent(&event);
		}
	}

	/// A titled window with a content view of `width` by `height` points.
	pub(crate) fn window(&mut self, title: &str, width: u32, height: u32) -> Result<Window, String> {
		self.start()?;
		let main = self.main.ok_or("no main thread")?;
		let rect = NSRect::new(NSPoint::ZERO, NSSize::new(width.into(), height.into()));
		let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
		// SAFETY: a new window, with every argument valid for it.
		let window = unsafe {
			NSWindow::initWithContentRect_styleMask_backing_defer(
				NSWindow::alloc(main),
				rect,
				style,
				NSBackingStoreType::Buffered,
				false,
			)
		};
		// SAFETY: closing the window then leaves it to our reference, which `Window` releases.
		unsafe { window.setReleasedWhenClosed(false) };
		window.setTitle(&NSString::from_str(title));
		let view = window.contentView().ok_or("the window has no content view")?;

		let closed = Arc::new(AtomicBool::new(false));
		let flag = closed.clone();
		let waker = self.waker.clone();
		// A close may come with no event of its own, as when the plugin closes the
		// window, so wake the loop that waits for one.
		let block = RcBlock::new(move |_: NonNull<NSNotification>| {
			flag.store(true, Ordering::Release);
			waker.wake();
		});
		let object: &AnyObject = &window;
		// SAFETY: the window posts this on the main thread, and the block only sets an atomic and wakes the loop.
		let observer = unsafe {
			NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
				Some(NSWindowWillCloseNotification),
				Some(object),
				None,
				&block,
			)
		};

		window.center();
		window.makeKeyAndOrderFront(None);
		if let Some(app) = &self.app {
			#[expect(deprecated, reason = "its replacement, activate, needs macOS 14")]
			app.activateIgnoringOtherApps(true);
		}
		Ok(Window {
			window,
			view,
			observer,
			closed,
		})
	}
}

/// A top-level window, closed when dropped.
pub(crate) struct Window {
	window: Retained<NSWindow>,
	view: Retained<NSView>,
	observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
	closed: Arc<AtomicBool>,
}

impl Window {
	/// The `NSView` a plugin embeds into.
	pub(crate) fn parent(&self) -> *mut c_void {
		Retained::as_ptr(&self.view).cast_mut().cast()
	}

	/// Give the content view this size.
	pub(crate) fn resize(&mut self, width: u32, height: u32) {
		self.window.setContentSize(NSSize::new(width.into(), height.into()));
	}

	/// Whether the user closed it.
	pub(crate) fn closed(&self) -> bool {
		self.closed.load(Ordering::Acquire)
	}
}

impl Drop for Window {
	fn drop(&mut self) {
		let observer: &AnyObject = self.observer.as_ref();
		// SAFETY: the observer this window's notification was registered with.
		unsafe { NSNotificationCenter::defaultCenter().removeObserver(observer) };
		if !self.closed() {
			self.window.close();
		}
	}
}
