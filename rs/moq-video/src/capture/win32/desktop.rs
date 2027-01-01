//! Windows displays, windows, apps, and icons, and following them.
//!
//! Listing runs per-monitor DPI aware, so every rectangle is in physical
//! pixels, the space displays and windows share.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;

use windows::Win32::Devices::Display::{
	DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
	DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_MODE_INFO,
	DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
	DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
	DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
	QueryDisplayConfig,
};
use windows::Win32::Foundation::{
	APPMODEL_ERROR_NO_APPLICATION, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HWND, LPARAM, POINT, RECT,
	RPC_E_CHANGED_MODE, SIZE,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
	BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
	EnumDisplayMonitors, GetDIBits, GetMonitorInfoW, GetObjectW, HBITMAP, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY,
	MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
	COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
};
use windows::Win32::System::Threading::{
	OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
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
	CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
	EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_DESKTOPSWITCH,
	EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EnumWindows, GA_ROOT, GWL_EXSTYLE,
	GetAncestor, GetShellWindow, GetWindowLongW, GetWindowPlacement, GetWindowThreadProcessId, InternalGetWindowText,
	IsIconic, IsWindowVisible, OBJID_WINDOW, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WS_EX_TOOLWINDOW,
};
use windows::core::{HSTRING, Interface, PWSTR};

use super::{CHANGED, Hidden, Listener, Owned, error, pump, wide};
use crate::Error;
use crate::capture::list::{self, Bounds, Screen};
use crate::capture::watch::Publisher;
use crate::capture::{Desktop, Display, Icon, Watch, Window};

/// List the displays, windows, and apps.
pub(in crate::capture) fn desktop() -> Result<Desktop, Error> {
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
pub(in crate::capture) fn monitor(id: Option<&str>) -> Result<HMONITOR, Error> {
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
	// SAFETY: takes only the handle; a stale one reads as not visible.
	if unsafe { IsWindowVisible(handle) }.as_bool() {
		// SAFETY: `visible` passes a `Vec<HWND>` it holds across the enumeration.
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

/// The [`App::id`](crate::capture::App::id) of a window's app, with each process's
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
pub(in crate::capture) fn icon(app: &str, size: u32) -> Result<Option<Icon>, Error> {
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

/// Follow the desktop.
pub(in crate::capture) async fn watch_desktop() -> Result<Watch<Desktop>, Error> {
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
	/// The handles of the windows this thread's desktop watch listed last.
	static LISTED: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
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
	if listed
		|| (appeared
			// SAFETY: takes only the handle; a stale one has no ancestor.
			&& unsafe { GetAncestor(handle, GA_ROOT) } == handle
			// SAFETY: as above; a stale one reads as not visible.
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
struct DpiContext(DPI_AWARENESS_CONTEXT);

impl DpiContext {
	fn enter() -> Result<Self, Error> {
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
	// SAFETY: the system returned a NUL-terminated string.
	let text = unsafe { value.to_string() }.unwrap_or_default();
	// SAFETY: the string is ours to free, and is not read again.
	unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
	text
}

#[cfg(test)]
mod test;
