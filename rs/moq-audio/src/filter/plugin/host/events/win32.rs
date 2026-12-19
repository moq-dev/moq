//! The Win32 message loop and editor windows.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Arc, Once};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::WindowsAndMessaging::{
	AdjustWindowRectEx, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
	GetWindowLongPtrW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
	RegisterClassExW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
	ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX,
	WS_OVERLAPPED, WS_SYSMENU,
};
use windows::core::{HSTRING, PCWSTR, w};

const CLASS: PCWSTR = w!("moq-audio-plugin-editor");

/// The thread's message loop, which also wakes on [`Waker`].
pub(crate) struct Events {
	waker: Waker,
}

/// Wakes the message loop from any thread.
#[derive(Clone)]
pub(crate) struct Waker(Arc<Event>);

/// An auto-reset event the message loop waits on beside its messages.
struct Event(HANDLE);

// SAFETY: an event handle may be signaled and closed from any thread.
unsafe impl Send for Event {}
// SAFETY: as above; signaling takes no exclusive access.
unsafe impl Sync for Event {}

impl Drop for Event {
	fn drop(&mut self) {
		// SAFETY: the handle is ours and nothing uses it after the last waker drops.
		let _ = unsafe { CloseHandle(self.0) };
	}
}

impl Waker {
	pub(crate) fn wake(&self) {
		// SAFETY: a live event handle.
		let _ = unsafe { SetEvent(self.0.0) };
	}
}

impl Events {
	pub(crate) fn new() -> Result<Self, String> {
		// SAFETY: no name or security attributes; the handle is ours.
		let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
			.map_err(|error| format!("creating the wake event: {error}"))?;
		Ok(Self {
			waker: Waker(Arc::new(Event(event))),
		})
	}

	pub(crate) fn waker(&self) -> Waker {
		self.waker.clone()
	}

	/// Nothing to start: any thread with a message loop can own windows.
	pub(crate) fn start(&mut self) -> Result<(), String> {
		Ok(())
	}

	/// Dispatch every waiting message, waiting for one or a wake first.
	pub(crate) fn pump(&mut self) {
		// SAFETY: a live event handle, and this thread's own message queue.
		unsafe {
			MsgWaitForMultipleObjectsEx(Some(&[self.waker.0.0]), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
			let mut message = MSG::default();
			while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
				let _ = TranslateMessage(&message);
				DispatchMessageW(&message);
			}
		}
	}

	/// A titled window with a client area of `width` by `height` pixels.
	pub(crate) fn window(&mut self, title: &str, width: u32, height: u32) -> Result<Window, String> {
		// SAFETY: the module that holds this code, which stays loaded.
		let instance = unsafe { GetModuleHandleW(None) }.map_err(|error| format!("finding the module: {error}"))?;
		static REGISTER: Once = Once::new();
		REGISTER.call_once(|| {
			let class = WNDCLASSEXW {
				cbSize: size_of::<WNDCLASSEXW>() as u32,
				lpfnWndProc: Some(procedure),
				hInstance: instance.into(),
				lpszClassName: CLASS,
				..Default::default()
			};
			// SAFETY: a fully initialized class; failure shows when creating the window.
			unsafe { RegisterClassExW(&class) };
		});

		let (outer_width, outer_height) = outer(width, height)?;
		let closed = Box::new(Cell::new(false));
		// SAFETY: a registered class, and a title that outlives the call.
		let hwnd = unsafe {
			CreateWindowExW(
				WINDOW_EX_STYLE(0),
				CLASS,
				&HSTRING::from(title),
				STYLE,
				CW_USEDEFAULT,
				CW_USEDEFAULT,
				outer_width,
				outer_height,
				None,
				None,
				Some(instance.into()),
				None,
			)
		}
		.map_err(|error| format!("creating a window: {error}"))?;
		// SAFETY: our window, and the flag lives in `Window` until it destroys the window.
		unsafe {
			SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*closed as *const Cell<bool> as isize);
			let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
		}
		Ok(Window { hwnd, closed })
	}
}

const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0);

/// The outer size of a window whose client area is `width` by `height`.
fn outer(width: u32, height: u32) -> Result<(i32, i32), String> {
	let mut rect = RECT {
		left: 0,
		top: 0,
		right: width.try_into().map_err(|_| "too wide")?,
		bottom: height.try_into().map_err(|_| "too tall")?,
	};
	// SAFETY: a live rectangle.
	unsafe { AdjustWindowRectEx(&mut rect, STYLE, false, WINDOW_EX_STYLE(0)) }
		.map_err(|error| format!("sizing a window: {error}"))?;
	Ok((rect.right - rect.left, rect.bottom - rect.top))
}

extern "system" fn procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	if message == WM_CLOSE {
		// SAFETY: our class's windows hold their `Window`'s flag, or nothing once it is going.
		let closed = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Cell<bool>;
		// SAFETY: as above; the flag outlives the window.
		if let Some(closed) = unsafe { closed.as_ref() } {
			closed.set(true);
		}
		// The editor closes it, once the plugin's view is gone.
		return LRESULT(0);
	}
	// SAFETY: the default handling of a message this window received.
	unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// A top-level window, destroyed when dropped.
pub(crate) struct Window {
	hwnd: HWND,
	closed: Box<Cell<bool>>,
}

impl Window {
	/// The `HWND` a plugin embeds into.
	pub(crate) fn parent(&self) -> *mut c_void {
		self.hwnd.0
	}

	/// Give the client area this size.
	pub(crate) fn resize(&mut self, width: u32, height: u32) {
		let Ok((width, height)) = outer(width, height) else {
			return;
		};
		// SAFETY: our live window.
		let _ = unsafe {
			SetWindowPos(
				self.hwnd,
				None,
				0,
				0,
				width,
				height,
				SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
			)
		};
	}

	/// Whether the user closed it.
	pub(crate) fn closed(&self) -> bool {
		self.closed.get()
	}
}

impl Drop for Window {
	fn drop(&mut self) {
		// SAFETY: our live window, which forgets the flag before it goes.
		unsafe {
			SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
			let _ = DestroyWindow(self.hwnd);
		}
	}
}
