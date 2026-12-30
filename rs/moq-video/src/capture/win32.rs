//! Windows displays, windows, apps, and icons, and following them and cameras.
//!
//! Listing runs per-monitor DPI aware, so every rectangle is in physical
//! pixels, the space displays and windows share. A watch runs its own thread,
//! which hears of changes through window messages: WinEvent hooks for windows,
//! `WM_DISPLAYCHANGE` for displays, and device interface notifications for
//! cameras.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;

use kio::clock::Instant;
#[cfg(windows_camera)]
use windows::Win32::Devices::DeviceAndDriverInstallation::{
	CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW,
	CONFIGRET, CR_SUCCESS,
};
use windows::Win32::Devices::Display::{
	DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
	DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_MODE_INFO,
	DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
	DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
	DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
	QueryDisplayConfig,
};
use windows::Win32::Devices::Properties::{
	DEVPKEY_Device_EnumeratorName, DEVPKEY_Device_InLocalMachineContainer, DEVPKEY_Device_InstanceId,
	DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::{
	APPMODEL_ERROR_NO_APPLICATION, CloseHandle, DEVPROPKEY, E_ACCESSDENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS,
	HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, RPC_E_CHANGED_MODE, SIZE, WAIT_FAILED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
	BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
	EnumDisplayMonitors, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY,
	MONITORINFOEXW, MonitorFromPoint,
};
#[cfg(windows_camera)]
use windows::Win32::Media::KernelStreaming::{KSCATEGORY_VIDEO, KSCATEGORY_VIDEO_CAMERA};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
	COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
	CreateEventW, INFINITE, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
	QueryFullProcessImageNameW, SetEvent,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
	DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
	ExtractIconExW, IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY,
	SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
	CHILDID_SELF, CreateWindowExW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE,
	DEV_BROADCAST_DEVICEINTERFACE_W, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
	EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
	EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_DESKTOPSWITCH,
	EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EnumWindows, GA_ROOT, GWL_EXSTYLE,
	GetAncestor, GetShellWindow, GetWindowLongW, GetWindowPlacement, GetWindowThreadProcessId, HDEVNOTIFY,
	InternalGetWindowText, IsIconic, IsWindowVisible, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx,
	OBJID_WINDOW, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW, RegisterDeviceNotificationW, TranslateMessage,
	UnregisterDeviceNotification, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WM_DEVICECHANGE, WM_DISPLAYCHANGE, WNDCLASSW,
	WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, w};

use super::list::{self, Bounds, Screen};
use super::watch::{Pace, Publisher};
#[cfg(windows_camera)]
use super::{Camera, CameraKind};
use super::{Desktop, Display, Icon, Watch, Window};
use crate::Error;

/// List the displays, windows, and apps.
pub(super) fn desktop() -> Result<Desktop, Error> {
	let _com = Com::enter()?;
	let _dpi = DpiContext::enter()?;
	Ok(list(&mut Names::default(), monitors()?)?.0)
}

/// One listing, with the handles of the windows it lists.
fn list(names: &mut Names, monitors: Option<Vec<Monitor>>) -> Result<(Desktop, HashSet<isize>), Error> {
	let screens: Vec<Screen<'_>> = monitors
		.as_deref()
		.unwrap_or_default()
		.iter()
		.map(|monitor| Screen {
			id: &monitor.id,
			bounds: bounds(monitor.rect),
			scale: 1.0,
		})
		.collect();
	// SAFETY: takes nothing.
	let shell = unsafe { GetShellWindow() };
	let mut processes = HashMap::new();
	let mut windows = Vec::new();
	let mut handles = HashSet::new();
	for handle in visible()? {
		// The desktop itself, which Windows lists as "Program Manager".
		if handle == shell || shell_or_tool(handle) {
			continue;
		}
		let Some(window) = window(handle, &screens, &mut processes) else {
			continue;
		};
		handles.insert(handle.0 as isize);
		windows.push(window);
	}
	let apps = list::apps(&windows, |window| names.name(&window.app));
	names.0.retain(|id, _| apps.iter().any(|app| &app.id == id));
	let display_error = monitors.is_none().then(|| no_targets().to_string());
	let displays = monitors
		.unwrap_or_default()
		.into_iter()
		.map(|monitor| Display {
			width: (monitor.rect.right - monitor.rect.left).max(0) as u32,
			height: (monitor.rect.bottom - monitor.rect.top).max(0) as u32,
			id: monitor.id,
			name: monitor.name,
		})
		.collect();
	Ok((
		Desktop {
			display_error,
			displays,
			windows,
			apps,
		},
		handles,
	))
}

fn bounds(rect: RECT) -> Bounds {
	Bounds {
		x: f64::from(rect.left),
		y: f64::from(rect.top),
		width: f64::from(rect.right - rect.left),
		height: f64::from(rect.bottom - rect.top),
	}
}

/// A connected display.
struct Monitor {
	handle: HMONITOR,
	/// The [`Display::id`].
	id: String,
	name: String,
	/// Where it sits on the virtual screen, in physical pixels on a per-monitor
	/// DPI aware thread.
	rect: RECT,
}

/// The connected displays, the main one first.
///
/// Each is named by the output it shows on: its adapter's device path and the
/// adapter's target id for the connector. Both stay the same while the monitor
/// sleeps, which empties its own device path, and across reboots, whatever
/// else is plugged in: the GDI device name (`\\.\DISPLAY1`) follows the
/// output the system assigns, which a newly connected monitor can reshuffle.
fn monitors() -> Result<Option<Vec<Monitor>>, Error> {
	// The topology can change between the configuration and GDI queries during
	// a hotplug. Re-read a bounded number of times before reporting that the
	// current topology cannot be named.
	for _ in 0..3 {
		let Some(mut targets) = targets()? else {
			return Ok(None);
		};
		let mut handles = Vec::new();
		// SAFETY: `handles` outlives the enumeration, which calls `collect_monitor`
		// only before returning.
		unsafe {
			EnumDisplayMonitors(
				None,
				None,
				Some(collect_monitor),
				LPARAM((&mut handles as *mut Vec<HMONITOR>) as isize),
			)
		}
		.ok()
		.map_err(|e| error("enumerate monitors", e))?;
		let mut monitors = Vec::with_capacity(handles.len());
		let mut mismatch = false;
		for handle in handles {
			let mut info = MONITORINFOEXW::default();
			info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
			// SAFETY: `cbSize` says `info` is the extended struct, which outlives the call.
			// A monitor unplugged since the enumeration is gone, not an error.
			if !unsafe { GetMonitorInfoW(handle, &mut info.monitorInfo) }.as_bool() {
				continue;
			}
			let device = wide(&info.szDevice);
			let primary = info.monitorInfo.dwFlags & 1 != 0; // MONITORINFOF_PRIMARY
			let rect = info.monitorInfo.rcMonitor;
			// A display with no stable target identity cannot be listed: its GDI name
			// can be reassigned after a topology change.
			let Some(target) = targets.remove(&device) else {
				mismatch = true;
				break;
			};
			let (id, name) = (target.id, target.name);
			monitors.push((!primary, Monitor { handle, id, name, rect }));
		}
		if mismatch {
			continue;
		}
		monitors.sort_by_key(|(secondary, _)| *secondary);
		return Ok(Some(monitors.into_iter().map(|(_, monitor)| monitor).collect()));
	}
	Ok(None)
}

unsafe extern "system" fn collect_monitor(
	monitor: HMONITOR,
	_: HDC,
	_: *mut RECT,
	data: LPARAM,
) -> windows::core::BOOL {
	// SAFETY: `monitors` passes a `Vec<HMONITOR>` it holds across the enumeration.
	unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) }.push(monitor);
	true.into()
}

/// The output behind a GDI device.
struct Target {
	/// The [`Display::id`]: the adapter's device path and the target's id on it.
	id: String,
	name: String,
}

/// The output shown on each active GDI device, by the device's name.
///
/// `None` when this process may not read the display configuration: in a
/// Remote Desktop session, or while the lock screen or UAC's secure desktop
/// shows.
fn targets() -> Result<Option<HashMap<String, Target>>, Error> {
	let unavailable = |what: &str, error: &windows::core::Error| {
		tracing::debug!(%error, "the display configuration is unavailable; stable monitor identities cannot be listed");
		tracing::trace!(what = what, "display topology query failed");
		Ok(None)
	};
	let paths = loop {
		let (mut path_count, mut mode_count) = (0u32, 0u32);
		// SAFETY: both counts outlive the call.
		let sized = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) };
		if let Err(error) = sized.ok() {
			return unavailable("size the display configuration", &error);
		}
		let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
		let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
		// SAFETY: each array holds as many entries as its count says.
		let result = unsafe {
			QueryDisplayConfig(
				QDC_ONLY_ACTIVE_PATHS,
				&mut path_count,
				paths.as_mut_ptr(),
				&mut mode_count,
				modes.as_mut_ptr(),
				None,
			)
		};
		// The configuration grew between the two calls; size it again.
		if result == ERROR_INSUFFICIENT_BUFFER {
			continue;
		}
		if let Err(error) = result.ok() {
			return unavailable("read the display configuration", &error);
		}
		paths.truncate(path_count as usize);
		break paths;
	};
	let mut targets = HashMap::new();
	for path in paths {
		let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
		source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
		source.header.size = std::mem::size_of_val(&source) as u32;
		source.header.adapterId = path.sourceInfo.adapterId;
		source.header.id = path.sourceInfo.id;
		let mut adapter = DISPLAYCONFIG_ADAPTER_NAME::default();
		adapter.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME;
		adapter.header.size = std::mem::size_of_val(&adapter) as u32;
		adapter.header.adapterId = path.targetInfo.adapterId;
		let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
		target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
		target.header.size = std::mem::size_of_val(&target) as u32;
		target.header.adapterId = path.targetInfo.adapterId;
		target.header.id = path.targetInfo.id;
		// SAFETY: each header's size says which struct it heads, and all three
		// outlive the calls.
		let found = unsafe {
			DisplayConfigGetDeviceInfo(&mut source.header) == ERROR_SUCCESS.0 as i32
				&& DisplayConfigGetDeviceInfo(&mut adapter.header) == ERROR_SUCCESS.0 as i32
		};
		let adapter = wide(&adapter.adapterDevicePath);
		if !found || adapter.is_empty() {
			continue;
		}
		// The adapter's LUID changes each boot; its device path and the
		// connector's target id do not.
		let id = format!("{adapter}#{}", path.targetInfo.id);
		// The monitor's own name, which a sleeping monitor may not report.
		// SAFETY: as above.
		let friendly = match unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } == ERROR_SUCCESS.0 as i32 {
			true => wide(&target.monitorFriendlyDeviceName),
			false => String::new(),
		};
		let internal = [
			DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
			DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
			DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
		]
		.contains(&path.targetInfo.outputTechnology);
		let device = wide(&source.viewGdiDeviceName);
		let name = match (friendly.is_empty(), internal) {
			(false, _) => friendly,
			(true, true) => "Built-in Display".to_string(),
			(true, false) => device.trim_start_matches(r"\\.\").to_string(),
		};
		// A mirrored output shows on several monitors; the first names it.
		targets.entry(device).or_insert(Target { id, name });
	}
	Ok(Some(targets))
}

fn no_targets() -> Error {
	Error::Unsupported("Windows cannot provide stable display identities in this desktop session".into())
}

/// The monitor a [`Display::id`] names, or the main one for `None`.
pub(super) fn monitor(id: Option<&str>) -> Result<HMONITOR, Error> {
	let Some(id) = id else {
		// The primary display contains the origin even in a Remote Desktop
		// session, where Windows denies access to the topology.
		// SAFETY: the point and flags are passed by value.
		let primary = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
		return (!primary.is_invalid())
			.then_some(primary)
			.ok_or_else(|| Error::SourceUnavailable("no display connected".into()));
	};
	monitors()?
		.ok_or_else(no_targets)?
		.into_iter()
		.find(|monitor| monitor.id == id)
		.map(|monitor| monitor.handle)
		.ok_or_else(|| Error::SourceUnavailable(format!("no display {id}")))
}

/// The visible top-level windows, front to back.
fn visible() -> Result<Vec<HWND>, Error> {
	let mut handles = Vec::new();
	// SAFETY: `handles` outlives the enumeration, which calls `collect_window`
	// only before returning.
	unsafe { EnumWindows(Some(collect_window), LPARAM((&mut handles as *mut Vec<HWND>) as isize)) }
		.map_err(|e| error("enumerate windows", e))?;
	Ok(handles)
}

fn shell_or_tool(handle: HWND) -> bool {
	// SAFETY: both queries accept a top-level HWND and retain no references.
	unsafe { handle == GetShellWindow() || GetWindowLongW(handle, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 }
}

unsafe extern "system" fn collect_window(handle: HWND, data: LPARAM) -> windows::core::BOOL {
	// SAFETY: `visible` passes a `Vec<HWND>` it holds across the enumeration.
	if unsafe { IsWindowVisible(handle) }.as_bool() {
		unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(handle);
	}
	true.into()
}

/// The [`Window`] a visible top-level window lists as, or `None` for one a
/// picker should not offer: cloaked (on another virtual desktop, or a
/// suspended app's), untitled, empty, or gone.
fn window(handle: HWND, screens: &[Screen<'_>], processes: &mut HashMap<u32, Option<String>>) -> Option<Window> {
	let mut cloaked = 0u32;
	// SAFETY: `cloaked` is the attribute's size and outlives the call.
	unsafe {
		DwmGetWindowAttribute(
			handle,
			DWMWA_CLOAKED,
			(&mut cloaked as *mut u32).cast(),
			std::mem::size_of_val(&cloaked) as u32,
		)
	}
	.ok()?;
	if cloaked != 0 {
		return None;
	}
	let title = title(handle)?;
	// SAFETY: takes only the handle; a stale one reports not minimized.
	let minimized = unsafe { IsIconic(handle) }.as_bool();
	let (width, height, placements) = if minimized {
		// A minimized window keeps the size it restores to.
		let mut placement = WINDOWPLACEMENT {
			length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
			..Default::default()
		};
		// SAFETY: `length` says the struct's size, and it outlives the call.
		unsafe { GetWindowPlacement(handle, &mut placement) }.ok()?;
		let rect = placement.rcNormalPosition;
		(rect.right - rect.left, rect.bottom - rect.top, Vec::new())
	} else {
		let mut rect = RECT::default();
		// SAFETY: `rect` is the attribute's size and outlives the call.
		unsafe {
			DwmGetWindowAttribute(
				handle,
				DWMWA_EXTENDED_FRAME_BOUNDS,
				(&mut rect as *mut RECT).cast(),
				std::mem::size_of_val(&rect) as u32,
			)
		}
		.ok()?;
		(
			rect.right - rect.left,
			rect.bottom - rect.top,
			list::place(bounds(rect), screens),
		)
	};
	if width < 2 || height < 2 {
		return None;
	}
	let Some(app) = app(handle, processes) else {
		tracing::debug!(window = ?handle, %title, "skipping a window whose app cannot be identified");
		return None;
	};
	Some(Window {
		id: format!("window:{}", handle.0 as usize),
		title,
		app,
		width: width as u32,
		height: height as u32,
		minimized,
		placements,
	})
}

/// A window's title, or `None` if it has none.
///
/// Read without a message: `GetWindowTextW` sends `WM_GETTEXT` to a window of
/// this process, so a busy UI thread here would stall the listing (and a
/// WinEvent hook, which runs between messages, must not wait on another
/// thread). Titles longer than the buffer are cut short.
fn title(handle: HWND) -> Option<String> {
	let mut title = [0u16; 512];
	// SAFETY: writes at most the buffer's length, which it is told.
	let copied = unsafe { InternalGetWindowText(handle, &mut title) }.max(0) as usize;
	(copied > 0).then(|| String::from_utf16_lossy(&title[..copied]))
}

/// The [`App::id`](super::App::id) of a window's app, with each process's
/// identity looked up once per listing.
fn app(handle: HWND, processes: &mut HashMap<u32, Option<String>>) -> Option<String> {
	let mut pid = 0;
	// SAFETY: `pid` outlives the call.
	unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
	let id = processes.entry(pid).or_insert_with(|| identity(pid)).clone()?;
	// A packaged app's windows belong to ApplicationFrameHost, which tags each
	// with the hosted app's id, the one the taskbar groups it by.
	let hosted = Path::new(&id)
		.file_name()
		.is_some_and(|name| name.eq_ignore_ascii_case("ApplicationFrameHost.exe"));
	if hosted { hosted_app(handle) } else { Some(id) }
}

/// The app a process belongs to, by an identity that is the same after it
/// restarts: a packaged app's application user model id, otherwise the
/// executable's path. `None` if the process is gone or not ours to query.
fn identity(pid: u32) -> Option<String> {
	// SAFETY: opening a process by id borrows nothing.
	let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
	// `APPLICATION_USER_MODEL_ID_MAX_LENGTH`, including the terminator.
	let mut buffer = [0u16; 130];
	let mut length = buffer.len() as u32;
	// SAFETY: `length` is the buffer's length, and both outlive the call.
	match unsafe { GetApplicationUserModelId(process.0, &mut length, Some(PWSTR(buffer.as_mut_ptr()))) } {
		ERROR_SUCCESS => Some(wide(&buffer)),
		// The documented answer for a process with no package identity.
		APPMODEL_ERROR_NO_APPLICATION => executable(&process),
		_ => None,
	}
}

/// A process's executable path.
fn executable(process: &Owned) -> Option<String> {
	let mut path = vec![0u16; 32_768];
	let mut length = path.len() as u32;
	// SAFETY: `length` is the buffer's length, and both outlive the call.
	unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length) }.ok()?;
	Some(String::from_utf16_lossy(&path[..length as usize]))
}

/// The application user model id ApplicationFrameHost tags a window with.
fn hosted_app(handle: HWND) -> Option<String> {
	// SAFETY: takes only the handle; this thread is in a COM apartment.
	let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(handle) }.ok()?;
	// SAFETY: the key is a static.
	let value = unsafe { store.GetValue(&PKEY_AppUserModel_ID) }.ok()?;
	// SAFETY: `value` outlives the call; the string it returns is ours to free.
	let id = take(unsafe { PropVariantToStringAlloc(&value) }.ok()?);
	(!id.is_empty()).then_some(id)
}

/// Whether an app id is a packaged app's application user model id rather
/// than an executable's path.
fn packaged(app: &str) -> bool {
	!Path::new(app).is_absolute()
}

/// App names by id, kept across a watch's listings: reading one opens a file,
/// and an app's name does not change while it runs.
#[derive(Default)]
struct Names(HashMap<String, String>);

impl Names {
	fn name(&mut self, app: &str) -> String {
		self.0.entry(app.to_string()).or_insert_with(|| name(app)).clone()
	}
}

/// What the shell calls an app: a packaged app's display name, or an
/// executable's file description, falling back to its file name.
fn name(app: &str) -> String {
	let named = if packaged(app) {
		shell_item(app).ok().and_then(|item| {
			// SAFETY: the returned string is ours to free.
			unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }.ok().map(take)
		})
	} else {
		description(app)
	};
	named.filter(|name| !name.is_empty()).unwrap_or_else(|| {
		Path::new(app)
			.file_stem()
			.map_or_else(|| app.to_string(), |stem| stem.to_string_lossy().into_owned())
	})
}

/// The `FileDescription` an executable's version resource gives, such as
/// "Google Chrome" for `chrome.exe`.
fn description(path: &str) -> Option<String> {
	let path = HSTRING::from(path);
	// SAFETY: reads the named file.
	let size = unsafe { GetFileVersionInfoSizeW(&path, None) };
	if size == 0 {
		return None;
	}
	let mut data = vec![0u8; size as usize];
	// SAFETY: `data` holds the `size` bytes it is told of.
	unsafe { GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()) }.ok()?;
	// `length` counts a string value's 16-bit units, and a `binary` value's
	// bytes, which `Translation` holds as 16-bit units.
	let query = |key: &str, binary: bool| -> Option<&[u16]> {
		let mut value: *mut c_void = std::ptr::null_mut();
		let mut length = 0u32;
		// SAFETY: `data` is a version resource, which the returned pointer
		// points into.
		let found = unsafe { VerQueryValueW(data.as_ptr().cast(), &HSTRING::from(key), &mut value, &mut length) };
		let units = match binary {
			true => length as usize / 2,
			false => length as usize,
		};
		// SAFETY: the value holds `units` 16-bit units, inside `data`.
		(found.as_bool() && !value.is_null()).then(|| unsafe { std::slice::from_raw_parts(value.cast::<u16>(), units) })
	};
	// Pairs of language and code page; a description is under the first.
	let translation = query(r"\VarFileInfo\Translation", true)?;
	let (language, page) = (*translation.first()?, *translation.get(1)?);
	let description = query(
		&format!(r"\StringFileInfo\{language:04x}{page:04x}\FileDescription"),
		false,
	)?;
	Some(wide(description).trim().to_string())
}

/// The shell item for a packaged app, by its application user model id.
fn shell_item(app: &str) -> windows::core::Result<IShellItem> {
	// SAFETY: the path is a NUL-terminated string; no bind context.
	unsafe { SHCreateItemFromParsingName(&HSTRING::from(format!(r"shell:AppsFolder\{app}")), None::<&IBindCtx>) }
}

/// The icon of the app with this id.
pub(super) fn icon(app: &str, size: u32) -> Result<Option<Icon>, Error> {
	let _com = Com::enter()?;
	let Some(bitmap) = image(app, size)? else {
		return Ok(None);
	};
	let (width, height, bgra) = bitmap.bgra()?;
	Ok(Some(Icon {
		width,
		height,
		rgba: rgba(bgra),
	}))
}

/// The shell's drawing of an app's icon, `size` pixels square, or `None` when
/// the app has no icon of its own.
fn image(app: &str, size: u32) -> Result<Option<Bitmap>, Error> {
	let item = if packaged(app) {
		shell_item(app).map_err(|e| Error::SourceUnavailable(format!("no app {app:?}: {e}")))?
	} else {
		if !Path::new(app).is_file() {
			return Err(Error::SourceUnavailable(format!("no app {app:?}")));
		}
		let path = HSTRING::from(app);
		// An executable without an icon of its own shows the shell's generic
		// program icon, which is a made-up one.
		// SAFETY: with no output arrays, this only counts the file's icons.
		if unsafe { ExtractIconExW(&path, -1, None, None, 0) } == 0 {
			return Ok(None);
		}
		// SAFETY: the path is a NUL-terminated string; no bind context.
		unsafe { SHCreateItemFromParsingName(&path, None::<&IBindCtx>) }.map_err(|e| error("open the app's file", e))?
	};
	let factory: IShellItemImageFactory = item.cast().map_err(|e| error("draw the app's icon", e))?;
	let side = i32::try_from(size).unwrap_or(i32::MAX);
	// SAFETY: takes the size by value; the bitmap it returns is ours to delete.
	let bitmap = unsafe { factory.GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY) }
		.map_err(|e| error("draw the app's icon", e))?;
	Ok(Some(Bitmap(bitmap)))
}

/// A GDI bitmap, deleted on drop.
struct Bitmap(HBITMAP);

impl Bitmap {
	/// The bitmap's size and its pixels as BGRA, top row first.
	fn bgra(&self) -> Result<(u32, u32, Vec<u8>), Error> {
		let mut info = BITMAP::default();
		// SAFETY: `info` is the size it is said to be and outlives the call.
		let read = unsafe {
			GetObjectW(
				self.0.into(),
				std::mem::size_of::<BITMAP>() as i32,
				Some((&mut info as *mut BITMAP).cast()),
			)
		};
		if read == 0 {
			return Err(Error::codec(anyhow::anyhow!("read the icon's size")));
		}
		let (width, height) = (info.bmWidth.unsigned_abs(), info.bmHeight.unsigned_abs());
		let mut header = BITMAPINFO {
			bmiHeader: BITMAPINFOHEADER {
				biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: width as i32,
				// Negative for rows top to bottom.
				biHeight: -(height as i32),
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB.0,
				..Default::default()
			},
			..Default::default()
		};
		let mut pixels = vec![0u8; width as usize * height as usize * 4];
		// SAFETY: a memory DC selects nothing, so the bitmap is free to read;
		// `pixels` holds `height` rows of 32-bit pixels, as `header` says.
		let lines = unsafe {
			let dc = CreateCompatibleDC(None);
			let lines = GetDIBits(
				dc,
				self.0,
				0,
				height,
				Some(pixels.as_mut_ptr().cast()),
				&mut header,
				DIB_RGB_COLORS,
			);
			let _ = DeleteDC(dc);
			lines
		};
		if lines != height as i32 {
			return Err(Error::codec(anyhow::anyhow!("read the icon's {width}x{height} pixels")));
		}
		Ok((width, height, pixels))
	}
}

impl Drop for Bitmap {
	fn drop(&mut self) {
		// SAFETY: the bitmap is ours and selected into no DC.
		let _ = unsafe { DeleteObject(self.0.into()) };
	}
}

/// RGBA from the shell's BGRA, whose alpha is straight, as an icon's is. An
/// image with no alpha at all, as an old icon without a mask converts to, is
/// opaque.
fn rgba(mut pixels: Vec<u8>) -> Vec<u8> {
	let opaque = pixels.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0);
	for pixel in pixels.as_chunks_mut::<4>().0 {
		pixel.swap(0, 2);
		if opaque {
			pixel[3] = 255;
		}
	}
	pixels
}

/// What kind of camera the device behind a Media Foundation symbolic link is,
/// as its device node says, or `None` where it does not say.
#[cfg(windows_camera)]
pub(super) fn camera_kind(link: &str) -> Option<CameraKind> {
	let link = HSTRING::from(link);
	let instance = string(&property(DEVPROP_TYPE_STRING, |kind, buffer, size| {
		// SAFETY: forwards `property`'s buffer and its size.
		unsafe { CM_Get_Device_Interface_PropertyW(&link, &DEVPKEY_Device_InstanceId, kind, buffer, size, 0) }
	})?);
	let mut node = 0u32;
	// SAFETY: `node` outlives the call; the id is a NUL-terminated string.
	let located = unsafe { CM_Locate_DevNodeW(&mut node, &HSTRING::from(instance), CM_LOCATE_DEVNODE_NORMAL) };
	if located != CR_SUCCESS {
		return None;
	}
	let node_property = |key: &DEVPROPKEY, expected: DEVPROPTYPE| {
		property(expected, |kind, buffer, size| {
			// SAFETY: forwards `property`'s buffer and its size.
			unsafe { CM_Get_DevNode_PropertyW(node, key, kind, buffer, size, 0) }
		})
	};
	let enumerator = node_property(&DEVPKEY_Device_EnumeratorName, DEVPROP_TYPE_STRING).map(|name| string(&name));
	// A software device, such as a camera made with `MFCreateVirtualCamera`,
	// which also sits in the computer's own container.
	if enumerator
		.as_deref()
		.is_some_and(|name| name.eq_ignore_ascii_case("SWD"))
	{
		return Some(CameraKind::Virtual);
	}
	// Part of the computer, such as a laptop's camera, whatever bus it is on.
	let built_in = node_property(&DEVPKEY_Device_InLocalMachineContainer, DEVPROP_TYPE_BOOLEAN)
		.is_some_and(|value| value.first().is_some_and(|value| *value != 0));
	if built_in {
		return Some(CameraKind::BuiltIn);
	}
	enumerator
		.is_some_and(|name| name.eq_ignore_ascii_case("USB"))
		.then_some(CameraKind::External)
}

/// Read a device property of the `expected` type through `get`, which takes
/// the type to fill, the buffer, and its size, as the `CM_Get_*_PropertyW`
/// functions do.
#[cfg(windows_camera)]
fn property(
	expected: DEVPROPTYPE,
	get: impl Fn(*mut DEVPROPTYPE, Option<*mut u8>, *mut u32) -> CONFIGRET,
) -> Option<Vec<u8>> {
	let mut kind = DEVPROPTYPE::default();
	let mut size = 0u32;
	// The first call only sizes the value.
	get(&mut kind, None, &mut size);
	if size == 0 {
		return None;
	}
	let mut buffer = vec![0u8; size as usize];
	(get(&mut kind, Some(buffer.as_mut_ptr()), &mut size) == CR_SUCCESS && kind == expected).then_some(buffer)
}

/// A `DEVPROP_TYPE_STRING` value: NUL-terminated UTF-16, in little-endian bytes.
#[cfg(windows_camera)]
fn string(bytes: &[u8]) -> String {
	let units: Vec<u16> = bytes
		.as_chunks::<2>()
		.0
		.iter()
		.map(|pair| u16::from_le_bytes(*pair))
		.collect();
	wide(&units)
}

/// Follow the cameras.
#[cfg(windows_camera)]
pub(super) async fn watch_cameras() -> Result<Watch<Vec<Camera>>, Error> {
	let publisher = Arc::new(Publisher::new());
	let listener = Listener::spawn("moq-cameras", publisher.clone(), follow_cameras)?;
	Watch::new(&publisher, Box::new(listener)).started().await
}

#[cfg(windows_camera)]
fn follow_cameras(stop: HANDLE, publisher: &Publisher<Vec<Camera>>) -> Result<(), Error> {
	let window = Hidden::create()?;
	// Media Foundation lists both classes: cameras, and older video capture
	// drivers that register only as video devices.
	let _notifications = [KSCATEGORY_VIDEO_CAMERA, KSCATEGORY_VIDEO]
		.into_iter()
		.map(|class| Notification::register(&window, class))
		.collect::<Result<Vec<_>, _>>()?;
	pump(stop, || {
		publisher.publish(super::mediafoundation::cameras()?);
		Ok(())
	})
}

/// Follow the desktop.
pub(super) async fn watch_desktop() -> Result<Watch<Desktop>, Error> {
	let publisher = Arc::new(Publisher::new());
	let listener = Listener::spawn("moq-desktop", publisher.clone(), follow_desktop)?;
	Watch::new(&publisher, Box::new(listener)).started().await
}

fn follow_desktop(stop: HANDLE, publisher: &Publisher<Desktop>) -> Result<(), Error> {
	let _com = Com::enter()?;
	let _dpi = DpiContext::enter()?;
	// Displays change through a broadcast only top-level windows hear.
	let _window = Hidden::create()?;
	let _hooks = Hooks::set()?;
	let mut names = Names::default();
	let mut last: Option<Desktop> = None;
	pump(stop, || {
		let (mut desktop, handles) = list(&mut names, monitors()?)?;
		if desktop.display_error.is_some()
			&& let Some(previous) = &last
		{
			desktop.displays = previous.displays.clone();
			for window in &mut desktop.windows {
				if !window.minimized
					&& let Some(old) = previous.windows.iter().find(|old| old.id == window.id)
				{
					window.placements = old.placements.clone();
				}
			}
		}
		LISTED.set(handles);
		last = Some(desktop.clone());
		publisher.publish(desktop);
		Ok(())
	})
}

thread_local! {
	/// Set by this thread's hooks and window when something changed, and taken
	/// by its [`pump`].
	static CHANGED: Cell<bool> = const { Cell::new(false) };
	/// The handles of the windows this thread's desktop watch listed last.
	static LISTED: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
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
		// SAFETY: an unnamed manual-reset event borrows nothing.
		let stop = Arc::new(Owned(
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
	if message == WM_DISPLAYCHANGE || (message == WM_DEVICECHANGE && device) {
		CHANGED.set(true);
	}
	// SAFETY: forwards the message as received.
	unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// A device interface notification to a [`Hidden`] window, unregistered on drop.
struct Notification(HDEVNOTIFY);

impl Notification {
	fn register(window: &Hidden, class: GUID) -> Result<Self, Error> {
		let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
			dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
			dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
			dbcc_classguid: class,
			..Default::default()
		};
		// SAFETY: `filter` is the size it says and outlives the call.
		unsafe {
			RegisterDeviceNotificationW(
				HANDLE(window.0.0),
				(&filter as *const DEV_BROADCAST_DEVICEINTERFACE_W).cast(),
				DEVICE_NOTIFY_WINDOW_HANDLE,
			)
		}
		.map(Self)
		.map_err(|e| error("register for camera notifications", e))
	}
}

impl Drop for Notification {
	fn drop(&mut self) {
		// SAFETY: the registration is ours, and ends once.
		let _ = unsafe { UnregisterDeviceNotification(self.0) };
	}
}

/// The window events that can change a listing, as ranges to hook.
const EVENTS: [(u32, u32); 6] = [
	(EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
	(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
	(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
	(EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
	(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE),
	(EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
];

/// WinEvent hooks on every window, delivered to this thread's messages, and
/// removed on drop.
struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
	fn set() -> Result<Self, Error> {
		let mut hooks = Self(Vec::with_capacity(EVENTS.len()));
		for (min, max) in EVENTS {
			// SAFETY: an out-of-context hook calls `window_event`, a static, on
			// this thread while it dispatches messages.
			let hook = unsafe { SetWinEventHook(min, max, None, Some(window_event), 0, 0, WINEVENT_OUTOFCONTEXT) };
			if hook.is_invalid() {
				return Err(Error::codec(anyhow::anyhow!("hook window events {min:#x}..={max:#x}")));
			}
			hooks.0.push(hook);
		}
		Ok(hooks)
	}
}

impl Drop for Hooks {
	fn drop(&mut self) {
		for hook in self.0.drain(..) {
			// SAFETY: each hook is ours, and is removed once, on its thread.
			let _ = unsafe { UnhookWinEvent(hook) };
		}
	}
}

unsafe extern "system" fn window_event(
	_: HWINEVENTHOOK,
	event: u32,
	handle: HWND,
	object: i32,
	child: i32,
	_: u32,
	_: u32,
) {
	// A desktop switch has no associated window handle.
	if event == EVENT_SYSTEM_DESKTOPSWITCH {
		CHANGED.set(true);
		return;
	}
	if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 || handle.is_invalid() {
		return;
	}
	let listed = LISTED.with_borrow(|listed| listed.contains(&(handle.0 as isize)));
	// A window appearing or gaining a title may start being listed; anything
	// else matters only for a window that is.
	let appeared = matches!(
		event,
		EVENT_OBJECT_SHOW | EVENT_OBJECT_NAMECHANGE | EVENT_OBJECT_UNCLOAKED
	);
	// SAFETY: each takes only the handle; a stale one reads as no window.
	if listed
		|| (appeared
			&& unsafe { GetAncestor(handle, GA_ROOT) } == handle
			&& unsafe { IsWindowVisible(handle) }.as_bool()
			&& title(handle).is_some())
	{
		CHANGED.set(true);
	}
}

/// Joins this thread to a single-threaded COM apartment while held, as the
/// shell's items and property stores expect. A thread already in the
/// multithreaded apartment stays there, where they work too.
struct Com(bool);

impl Com {
	fn enter() -> Result<Self, Error> {
		// SAFETY: paired with `CoUninitialize` on drop, on this thread.
		let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
		if result == RPC_E_CHANGED_MODE {
			return Ok(Self(false));
		}
		result.ok().map_err(|e| error("initialize COM", e))?;
		Ok(Self(true))
	}
}

impl Drop for Com {
	fn drop(&mut self) {
		if self.0 {
			// SAFETY: pairs the successful `CoInitializeEx` in `enter`.
			unsafe { CoUninitialize() };
		}
	}
}

/// Runs this thread per-monitor DPI aware while held, so window and monitor
/// rectangles come back in physical pixels.
pub(super) struct DpiContext(DPI_AWARENESS_CONTEXT);

impl DpiContext {
	pub fn enter() -> Result<Self, Error> {
		// SAFETY: changes only this thread's awareness, restored on drop.
		let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
		if previous.0.is_null() {
			return Err(error(
				"enable per-monitor DPI awareness",
				windows::core::Error::from_thread(),
			));
		}
		Ok(Self(previous))
	}
}

impl Drop for DpiContext {
	fn drop(&mut self) {
		// SAFETY: restores the awareness `enter` replaced, on the same thread.
		unsafe { SetThreadDpiAwarenessContext(self.0) };
	}
}

/// A string the system allocated with `CoTaskMemAlloc`, freed after reading.
fn take(value: PWSTR) -> String {
	// SAFETY: the system returned a NUL-terminated string, which nothing else frees.
	let text = unsafe { value.to_string() }.unwrap_or_default();
	unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
	text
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

#[cfg(test)]
mod tests {
	use std::sync::mpsc;
	use std::time::Duration;

	use windows::Win32::System::Threading::GetCurrentThreadId;
	use windows::Win32::UI::WindowsAndMessaging::{
		GetMessageW, PM_NOREMOVE, PostMessageW, PostThreadMessageW, SHOW_WINDOW_CMD, SW_MINIMIZE, SW_RESTORE,
		SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, SetWindowTextW, ShowWindow, WM_APP, WM_CLOSE, WM_QUIT,
		WS_OVERLAPPEDWINDOW, WS_VISIBLE,
	};

	use super::*;
	use crate::capture::{self, Placement, WindowEvents};
	use windows::core::w;

	#[test]
	fn picker_distinguishes_tool_and_shell_windows_from_app_windows() {
		// SAFETY: these windows use a system class and belong to this thread.
		unsafe {
			let create = |style| {
				CreateWindowExW(
					style,
					w!("STATIC"),
					w!("capture picker test"),
					WS_POPUP,
					0,
					0,
					32,
					32,
					None,
					None,
					None,
					None,
				)
				.unwrap()
			};
			let normal = create(WS_EX_NOACTIVATE);
			let tool = create(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW);
			assert_eq!((shell_or_tool(normal), shell_or_tool(tool)), (false, true));
			DestroyWindow(tool).unwrap();
			DestroyWindow(normal).unwrap();
			if !GetShellWindow().0.is_null() {
				assert!(shell_or_tool(GetShellWindow()));
			}
		}
	}

	/// Top-level windows owned by a thread that keeps pumping their messages,
	/// as an app's UI thread does, so the system never ghosts them as hung.
	struct Fixture {
		thread: u32,
		commands: mpsc::Sender<Box<dyn FnOnce() + Send>>,
		handle: Option<JoinHandle<()>>,
	}

	impl Fixture {
		fn new() -> Self {
			let (commands, received) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
			let (ready, started) = mpsc::channel();
			let handle = std::thread::spawn(move || {
				// Placed in physical pixels, as the listing reports them.
				let _dpi = DpiContext::enter().unwrap();
				let mut message = MSG::default();
				// SAFETY: makes this thread's message queue before it is posted to.
				unsafe {
					let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
					ready.send(GetCurrentThreadId()).unwrap();
				}
				// SAFETY: `message` outlives each call.
				while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
					if message.message == WM_APP {
						while let Ok(command) = received.try_recv() {
							command();
						}
					}
					unsafe {
						let _ = TranslateMessage(&message);
						let _ = DispatchMessageW(&message);
					}
				}
			});
			Self {
				thread: started.recv().unwrap(),
				commands,
				handle: Some(handle),
			}
		}

		/// Run `command` on the windows' thread and return what it returns.
		fn run<R: Send + 'static>(&self, command: impl FnOnce() -> R + Send + 'static) -> R {
			let (done, result) = mpsc::channel();
			self.commands
				.send(Box::new(move || {
					let _ = done.send(command());
				}))
				.unwrap();
			// SAFETY: posts to a thread whose queue exists.
			unsafe { PostThreadMessageW(self.thread, WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
			result.recv().unwrap()
		}

		/// Open a visible window, returning its handle.
		fn open(&self, title: &str, x: i32, y: i32, width: i32, height: i32) -> usize {
			let title = HSTRING::from(title);
			self.run(move || {
				let class = w!("moq-capture-test");
				// SAFETY: as in `Hidden::create`.
				unsafe {
					let instance = GetModuleHandleW(PCWSTR::null()).unwrap();
					RegisterClassW(&WNDCLASSW {
						lpfnWndProc: Some(hidden_proc),
						hInstance: instance.into(),
						lpszClassName: class,
						..Default::default()
					});
					let window = CreateWindowExW(
						Default::default(),
						class,
						&title,
						WS_OVERLAPPEDWINDOW | WS_VISIBLE,
						x,
						y,
						width,
						height,
						None,
						None,
						Some(instance.into()),
						None,
					)
					.unwrap();
					window.0 as usize
				}
			})
		}

		fn retitle(&self, window: usize, title: &str) {
			let title = HSTRING::from(title);
			// SAFETY: the window is this fixture's.
			self.run(move || unsafe { SetWindowTextW(HWND(window as *mut c_void), &title) }.unwrap());
		}

		fn move_to(&self, window: usize, x: i32, y: i32) {
			let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
			// SAFETY: the window is this fixture's.
			self.run(move || unsafe { SetWindowPos(HWND(window as *mut c_void), None, x, y, 0, 0, flags) }.unwrap());
		}

		fn show(&self, window: usize, command: SHOW_WINDOW_CMD) {
			// SAFETY: the window is this fixture's.
			self.run(move || {
				let _ = unsafe { ShowWindow(HWND(window as *mut c_void), command) };
			});
		}

		fn close(&self, window: usize) {
			// SAFETY: the window is this fixture's.
			self.run(move || unsafe { DestroyWindow(HWND(window as *mut c_void)) }.unwrap());
		}
	}

	impl Drop for Fixture {
		fn drop(&mut self) {
			// SAFETY: posts to a thread whose queue exists; its windows go with it.
			let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
			if let Some(handle) = self.handle.take() {
				let _ = handle.join();
			}
		}
	}

	/// A window's visible frame, in physical pixels.
	fn frame(window: usize) -> RECT {
		let _dpi = DpiContext::enter().unwrap();
		let mut rect = RECT::default();
		// SAFETY: `rect` is the attribute's size and outlives the call.
		unsafe {
			DwmGetWindowAttribute(
				HWND(window as *mut c_void),
				DWMWA_EXTENDED_FRAME_BOUNDS,
				(&mut rect as *mut RECT).cast(),
				std::mem::size_of_val(&rect) as u32,
			)
		}
		.unwrap();
		rect
	}

	/// The main display's rectangle on the virtual screen.
	fn main_display() -> RECT {
		let _dpi = DpiContext::enter().unwrap();
		monitors().unwrap().expect("stable display identities")[0].rect
	}

	fn listed(desktop: &Desktop, window: usize) -> Option<&Window> {
		let id = format!("window:{window}");
		desktop.windows.iter().find(|listed| listed.id == id)
	}

	/// Wait for a list `check` accepts, failing after ten seconds.
	async fn until(watch: &mut Watch<Desktop>, what: &str, check: impl Fn(&Desktop) -> bool) -> Desktop {
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let left = deadline.saturating_duration_since(Instant::now());
			let desktop = kio::clock::timeout(left, watch.next())
				.await
				.unwrap_or_else(|_| panic!("the watch never saw {what}"))
				.unwrap();
			if check(&desktop) {
				return desktop;
			}
		}
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; opens test windows"]
	async fn windows_lists_one_app_for_two_windows_and_places_them() {
		kio::clock::host_time();
		let fixture = Fixture::new();
		let first = fixture.open("moq capture-list first", 100, 100, 400, 300);
		let second = fixture.open("moq capture-list second", 200, 150, 300, 200);
		let desktop = capture::desktop().await.unwrap();

		let main = &desktop.displays[0];
		assert!(main.id.starts_with(r"\\?\"), "a monitor's device path: {}", main.id);
		let rect = main_display();
		assert_eq!(
			(main.width, main.height),
			((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32)
		);

		let (one, two) = (listed(&desktop, first).unwrap(), listed(&desktop, second).unwrap());
		let exe = std::env::current_exe().unwrap();
		// The test runner may start the executable through a link; the listing
		// names the file it resolves to.
		assert_eq!(
			std::fs::canonicalize(&one.app).unwrap(),
			std::fs::canonicalize(&exe).unwrap()
		);
		assert_eq!(one.app, two.app);
		let apps: Vec<_> = desktop.apps.iter().filter(|app| app.id == one.app).collect();
		assert_eq!(apps.len(), 1, "two windows of one app list it once");
		assert_eq!(apps[0].name, exe.file_stem().unwrap().to_string_lossy());
		assert!(apps[0].source().is_none(), "app capture is macOS-only");
		// The test executable has no icon resource, only the shell's made-up one.
		assert_eq!(capture::icon(&one.app, 64).await.unwrap(), None);

		let visible = frame(first);
		assert_eq!(
			one.placements,
			[Placement {
				display: main.id.clone(),
				x: (visible.left - rect.left) as u32,
				y: (visible.top - rect.top) as u32,
				width: (visible.right - visible.left) as u32,
				height: (visible.bottom - visible.top) as u32,
			}]
		);
		assert_eq!(
			(one.width, one.height),
			(one.placements[0].width, one.placements[0].height)
		);
		assert!(!one.minimized);

		fixture.show(first, SW_MINIMIZE);
		let desktop = capture::desktop().await.unwrap();
		let minimized = listed(&desktop, first).expect("a minimized window stays listed");
		assert!(minimized.minimized);
		assert!(minimized.placements.is_empty());
		assert_eq!(
			(minimized.width, minimized.height),
			(400, 300),
			"the size it restores to"
		);
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; opens test windows"]
	async fn windows_watch_sees_a_window_open_retitle_move_minimize_restore_and_close() {
		kio::clock::host_time();
		let fixture = Fixture::new();
		let mut watch = Watch::desktop(WindowEvents::default()).await.unwrap();
		let start = watch.next().await.unwrap();
		let window = fixture.open("moq watch", 300, 300, 400, 300);
		assert!(listed(&start, window).is_none());

		until(&mut watch, "the window open", |desktop| {
			listed(desktop, window).is_some()
		})
		.await;
		fixture.retitle(window, "moq watch retitled");
		until(&mut watch, "the retitle", |desktop| {
			listed(desktop, window).is_some_and(|listed| listed.title == "moq watch retitled")
		})
		.await;
		let before = frame(window);
		fixture.move_to(window, 500, 400);
		until(&mut watch, "the move", |desktop| {
			listed(desktop, window)
				.and_then(|listed| listed.placements.first())
				.is_some_and(|placement| placement.x != (before.left - main_display().left) as u32)
		})
		.await;
		fixture.show(window, SW_MINIMIZE);
		until(&mut watch, "the minimize", |desktop| {
			listed(desktop, window).is_some_and(|listed| listed.minimized)
		})
		.await;
		fixture.show(window, SW_RESTORE);
		until(&mut watch, "the restore", |desktop| {
			listed(desktop, window).is_some_and(|listed| !listed.minimized && !listed.placements.is_empty())
		})
		.await;
		fixture.close(window);
		until(&mut watch, "the close", |desktop| listed(desktop, window).is_none()).await;
	}

	const CALCULATOR: &str = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";

	/// Every top-level window, shown, hidden, or cloaked.
	fn every_window() -> Vec<HWND> {
		unsafe extern "system" fn collect(handle: HWND, data: LPARAM) -> windows::core::BOOL {
			// SAFETY: `every_window` passes a `Vec<HWND>` it holds across the enumeration.
			unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(handle);
			true.into()
		}
		let mut handles: Vec<HWND> = Vec::new();
		// SAFETY: `handles` outlives the enumeration, which calls `collect`
		// only before returning.
		unsafe { EnumWindows(Some(collect), LPARAM((&mut handles as *mut Vec<HWND>) as isize)) }.unwrap();
		handles
	}

	/// Every top-level window of process `pid`.
	fn windows_of(pid: u32) -> Vec<HWND> {
		every_window()
			.into_iter()
			.filter(|&handle| {
				let mut owner = 0;
				// SAFETY: `owner` outlives the call.
				unsafe { GetWindowThreadProcessId(handle, Some(&mut owner)) };
				owner == pid
			})
			.collect()
	}

	/// Ask a window to close, as its close button does.
	fn close(handle: HWND) {
		// SAFETY: posting a message borrows nothing; a window gone since is an error we ignore.
		let _ = unsafe { PostMessageW(Some(handle), WM_CLOSE, WPARAM(0), LPARAM(0)) };
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; opens Character Map and Calculator"]
	async fn windows_names_and_icons_unpackaged_and_packaged_apps() {
		kio::clock::host_time();
		let mut watch = Watch::desktop(WindowEvents::default()).await.unwrap();
		watch.next().await.unwrap();
		// Calculator runs one instance: launching it may bring back a window the
		// user had, even a cloaked one under its old handle. Any Calculator
		// window before the launch makes every one after it the user's to keep.
		let calculator_before = {
			let _com = Com::enter().unwrap();
			let mut processes = HashMap::new();
			every_window()
				.into_iter()
				.any(|handle| app(handle, &mut processes).is_some_and(|app| app.eq_ignore_ascii_case(CALCULATOR)))
		};
		let charmap = r"C:\Windows\System32\charmap.exe";
		let mut child = std::process::Command::new(charmap).spawn().unwrap();
		// Explorer hands the launch to the app and exits.
		let _ = std::process::Command::new("explorer.exe")
			.arg(format!(r"shell:AppsFolder\{CALCULATOR}"))
			.status()
			.unwrap();
		// Ready once the spawned Character Map lists a window and Calculator's
		// app is listed, whichever window it chose to show.
		let pid = child.id();
		let desktop = until(&mut watch, "Character Map and Calculator listed", |desktop| {
			let spawned = windows_of(pid);
			desktop.windows.iter().any(|window| {
				spawned
					.iter()
					.any(|handle| window.id == format!("window:{}", handle.0 as usize))
			}) && [charmap, CALCULATOR]
				.iter()
				.all(|app| desktop.apps.iter().any(|listed| listed.id.eq_ignore_ascii_case(app)))
		})
		.await;

		for (app, name) in [(charmap, "Character Map"), (CALCULATOR, "Calculator")] {
			let listed = desktop
				.apps
				.iter()
				.find(|listed| listed.id.eq_ignore_ascii_case(app))
				.unwrap();
			assert_eq!(listed.name, name);
			let icon = capture::icon(&listed.id, 48)
				.await
				.unwrap()
				.expect("an icon of its own");
			assert_eq!((icon.width, icon.height), (48, 48));
			let opaque = icon
				.rgba
				.as_chunks::<4>()
				.0
				.iter()
				.filter(|pixel| pixel[3] == 255)
				.count();
			assert!(opaque > 48 * 48 / 10, "{name}: only {opaque} opaque pixels");
			// The conversion takes the shell's alpha as straight, which only a
			// partly transparent pixel brighter than its alpha can show.
			let _com = Com::enter().unwrap();
			let (_, _, bgra) = image(&listed.id, 48).unwrap().unwrap().bgra().unwrap();
			let pixels = bgra.as_chunks::<4>().0;
			let partial = pixels.iter().filter(|pixel| pixel[3] != 0 && pixel[3] != 255);
			assert!(
				partial.clone().count() == 0
					|| partial
						.clone()
						.any(|pixel| pixel[..3].iter().any(|channel| *channel > pixel[3])),
				"{name}: the shell's icon looks premultiplied"
			);
			eprintln!("{name}: {app}, {opaque} of {} pixels opaque", 48 * 48);
		}

		// Character Map's windows are the spawned process's own. Calculator's
		// window belongs to ApplicationFrameHost, yet lists as Calculator's; it
		// is ours only when it is the one Calculator window and none was open
		// before the launch.
		let mut closing: Vec<String> = windows_of(pid)
			.into_iter()
			.map(|handle| format!("window:{}", handle.0 as usize))
			.collect();
		let calculator: Vec<&Window> = desktop
			.windows
			.iter()
			.filter(|window| window.app.eq_ignore_ascii_case(CALCULATOR))
			.collect();
		match (calculator_before, calculator.as_slice()) {
			(false, [window]) => closing.push(window.id.clone()),
			_ => eprintln!("leaving Calculator open: it may be the user's"),
		}
		for id in &closing {
			let handle: usize = id.trim_start_matches("window:").parse().unwrap();
			close(HWND(handle as *mut c_void));
		}
		until(&mut watch, "our windows close", |desktop| {
			!desktop.windows.iter().any(|window| closing.contains(&window.id))
		})
		.await;
		child.wait().unwrap();
	}

	/// Open a small, slow picture of `source` and read one frame of it.
	async fn picture(source: capture::Source) -> Result<crate::Frame, Error> {
		let config = capture::Config {
			source,
			width: Some(160),
			height: Some(120),
			framerate: Some(crate::FrameRate::integer(1)),
			output: crate::Output::Cpu,
			..Default::default()
		};
		let mut stream = capture::open(&config).await?;
		let frame = stream.read().await?.expect("a picture");
		assert!(
			matches!(frame.surface, crate::Surface::I420(_)),
			"pictures are CPU pixels"
		);
		Ok(frame)
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop and a camera; opens a test window and the camera"]
	async fn windows_pictures_a_window_restored_from_minimized_and_a_camera() {
		kio::clock::host_time();
		let fixture = Fixture::new();
		let window = fixture.open("moq capture-list picture", 300, 300, 640, 480);
		fixture.show(window, SW_MINIMIZE);
		let mut watch = Watch::desktop(WindowEvents::default()).await.unwrap();
		let desktop = until(&mut watch, "the window minimized", |desktop| {
			listed(desktop, window).is_some_and(|listed| listed.minimized)
		})
		.await;
		// A picker shows a minimized window without a picture until it is restored.
		let source = listed(&desktop, window).unwrap().source();
		assert!(matches!(
			picture(source.clone()).await,
			Err(Error::SourceUnavailable(_))
		));
		fixture.show(window, SW_RESTORE);
		until(&mut watch, "the window restored", |desktop| {
			listed(desktop, window).is_some_and(|listed| !listed.minimized)
		})
		.await;
		let frame = picture(source).await.unwrap();
		eprintln!("window pictured at {:?}", frame.size());

		let cameras = capture::cameras().await.unwrap();
		let camera = cameras.first().expect("requires a camera");
		let frame = picture(camera.source()).await.unwrap();
		eprintln!("{} pictured at {:?}", camera.name, frame.size());
	}

	/// This process's CPU time, user plus kernel.
	fn cpu() -> Duration {
		use windows::Win32::Foundation::FILETIME;
		use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
		let (mut creation, mut exit, mut kernel, mut user) = Default::default();
		// SAFETY: the pseudo handle needs no closing, and every out pointer is writable.
		unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) }.unwrap();
		let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
		Duration::from_nanos((ticks(kernel) + ticks(user)) * 100)
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; measures for ten seconds"]
	async fn windows_picture_cost() {
		kio::clock::host_time();
		let desktop = capture::desktop().await.unwrap();
		let display = &desktop.displays[0];
		let config = capture::Config {
			source: display.source(),
			width: Some(320),
			height: Some(320 * display.height / display.width),
			framerate: Some(crate::FrameRate::integer(1)),
			output: crate::Output::Cpu,
			..Default::default()
		};
		let mut stream = capture::open(&config).await.expect("open a picture");
		// The first frame comes at open; time the steady ones after it.
		let first = stream.read().await.unwrap().expect("a picture");
		let start = (kio::clock::Instant::now(), cpu());
		let mut frames = 0;
		while kio::clock::Instant::now().saturating_duration_since(start.0) < Duration::from_secs(10) {
			let frame = stream.read().await.unwrap().expect("a picture");
			assert!(
				matches!(frame.surface, crate::Surface::I420(_)),
				"pictures are CPU pixels"
			);
			frames += 1;
		}
		let elapsed = kio::clock::Instant::now().saturating_duration_since(start.0);
		let share = (cpu() - start.1).as_secs_f64() / elapsed.as_secs_f64();
		eprintln!(
			"display {}x{} pictured at {:?}, 1 fps: {frames} frames, {:.2}% of a core",
			display.width,
			display.height,
			first.size(),
			share * 100.0
		);
	}

	#[tokio::test]
	#[ignore = "requires a Windows camera"]
	#[cfg(windows_camera)]
	async fn windows_cameras_report_their_kind_and_the_watch_starts_with_them() {
		kio::clock::host_time();
		let cameras = capture::cameras().await.unwrap();
		assert!(!cameras.is_empty(), "requires a camera");
		for camera in &cameras {
			eprintln!("{}: {:?} ({})", camera.name, camera.kind, camera.id);
			if camera.id.to_ascii_lowercase().starts_with(r"\\?\usb#") {
				assert!(
					matches!(camera.kind, Some(CameraKind::External | CameraKind::BuiltIn)),
					"a USB camera is plugged in or part of the computer: {camera:?}"
				);
			}
		}
		let mut watch = Watch::cameras().await.unwrap();
		assert_eq!(watch.next().await.unwrap(), cameras);
	}
}
