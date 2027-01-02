//! Windows camera and desktop listings, and the thread a watch of either runs.
//!
//! A watch hears of changes through window messages: WinEvent hooks for
//! windows, `WM_DISPLAYCHANGE` for displays, and device interface notifications
//! for cameras.

use std::cell::Cell;
use std::sync::Arc;
use std::thread::JoinHandle;

use kio::clock::Instant;
use windows::Win32::Foundation::{
	CloseHandle, E_ACCESSDENIED, HANDLE, HWND, LPARAM, LRESULT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG,
	MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW,
	TranslateMessage, WM_DEVICECHANGE, WM_DISPLAYCHANGE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::watch::{Pace, Publisher};
use crate::Error;

#[cfg(windows_camera)]
mod camera;
#[cfg(windows_camera)]
pub(super) use camera::{camera_kind, watch_cameras};

#[cfg(windows_screen)]
mod desktop;
#[cfg(windows_screen)]
pub(super) use desktop::{desktop, icon, monitor, watch_desktop};

thread_local! {
	/// Set by this thread's hooks and window when something changed, and taken
	/// by its [`pump`].
	static CHANGED: Cell<bool> = const { Cell::new(false) };
}

/// Run a watch's thread until `stop` is signaled: dispatch window messages,
/// through which its hooks and window note changes, and list after each
/// change, paced, publishing what differs.
fn pump(stop: HANDLE, mut list: impl FnMut() -> Result<(), Error>) -> Result<(), Error> {
	let mut pace = Pace::default();
	// The first list goes out at once.
	pace.changed();
	loop {
		if CHANGED.take() {
			pace.changed();
		}
		if pace.due(Instant::now()) {
			list()?;
			// Listing can dispatch window events, as a COM call pumps messages;
			// check for them before sleeping.
			continue;
		}
		let timeout = pace.timeout(Instant::now()).map_or(INFINITE, |wait| {
			// Round up, so a wait never ends just short of the deadline.
			u32::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(INFINITE - 1)
		});
		// SAFETY: the listener keeps `stop` open until this thread is joined.
		let woke = unsafe { MsgWaitForMultipleObjectsEx(Some(&[stop]), timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
		if woke == WAIT_OBJECT_0 {
			return Ok(());
		}
		if woke == WAIT_FAILED {
			return Err(error("wait for window messages", windows::core::Error::from_thread()));
		}
		let mut message = MSG::default();
		// SAFETY: `message` outlives each call; dispatching runs this thread's
		// hooks and window procedure, which touch only its thread locals.
		while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
			// SAFETY: as above.
			unsafe {
				let _ = TranslateMessage(&message);
				let _ = DispatchMessageW(&message);
			}
		}
	}
}

/// A watch's thread, stopped and joined on drop.
struct Listener {
	stop: Arc<Owned>,
	thread: Option<JoinHandle<()>>,
}

impl Listener {
	fn spawn<T: PartialEq + Send + Sync + 'static>(
		name: &str,
		publisher: Arc<Publisher<T>>,
		run: impl FnOnce(HANDLE, &Publisher<T>) -> Result<(), Error> + Send + 'static,
	) -> Result<Self, Error> {
		let stop = Arc::new(Owned(
			// SAFETY: an unnamed manual-reset event borrows nothing.
			unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| error("create a stop event", e))?,
		));
		let thread = std::thread::Builder::new()
			.name(name.into())
			.spawn({
				let stop = stop.clone();
				move || {
					if let Err(error) = run(stop.0, &publisher) {
						publisher.fail(error);
					}
				}
			})
			.map_err(|e| Error::codec(anyhow::anyhow!("start the {name} thread: {e}")))?;
		Ok(Self {
			stop,
			thread: Some(thread),
		})
	}
}

impl Drop for Listener {
	fn drop(&mut self) {
		// SAFETY: the event stays open while this holds it.
		let _ = unsafe { SetEvent(self.stop.0) };
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// A kernel handle, closed on drop.
struct Owned(HANDLE);

// SAFETY: a process or event handle may be used and closed from any thread.
unsafe impl Send for Owned {}
// SAFETY: as above; waiting on and signaling an event are thread-safe.
unsafe impl Sync for Owned {}

impl Drop for Owned {
	fn drop(&mut self) {
		// SAFETY: the handle is ours to close, once.
		let _ = unsafe { CloseHandle(self.0) };
	}
}

/// A window never shown, so its thread hears what Windows tells only windows:
/// `WM_DISPLAYCHANGE`, which goes to top-level windows alone, and device
/// notifications. Destroyed on drop, on the thread that made it.
struct Hidden(HWND);

impl Hidden {
	fn create() -> Result<Self, Error> {
		let class = w!("moq-capture-watch");
		// SAFETY: a null name asks for this executable's module.
		let instance = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|e| error("find this module", e))?;
		// Registering again fails harmlessly; creating the window reports a
		// class that is truly missing.
		// SAFETY: the class name and procedure are statics.
		unsafe {
			RegisterClassW(&WNDCLASSW {
				lpfnWndProc: Some(hidden_proc),
				hInstance: instance.into(),
				lpszClassName: class,
				..Default::default()
			})
		};
		// SAFETY: the class is registered above; the window is never shown.
		let window = unsafe {
			CreateWindowExW(
				WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
				class,
				w!("moq capture watch"),
				WS_POPUP,
				0,
				0,
				0,
				0,
				None,
				None,
				Some(instance.into()),
				None,
			)
		}
		.map_err(|e| error("create a watch window", e))?;
		Ok(Self(window))
	}
}

impl Drop for Hidden {
	fn drop(&mut self) {
		// SAFETY: this thread made the window, and nothing else destroys it.
		let _ = unsafe { DestroyWindow(self.0) };
	}
}

unsafe extern "system" fn hidden_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
	let device = matches!(wparam.0 as u32, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE);
	if (cfg!(windows_screen) && message == WM_DISPLAYCHANGE)
		|| (cfg!(windows_camera) && message == WM_DEVICECHANGE && device)
	{
		CHANGED.set(true);
	}
	// SAFETY: forwards the message as received.
	unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A NUL-terminated wide string in a fixed buffer.
fn wide(buffer: &[u16]) -> String {
	let length = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
	String::from_utf16_lossy(&buffer[..length])
}

fn error(context: &str, error: windows::core::Error) -> Error {
	if error.code() == E_ACCESSDENIED {
		Error::PermissionDenied(format!("{context}: {error}"))
	} else {
		Error::codec(anyhow::anyhow!("{context}: {error}"))
	}
}
