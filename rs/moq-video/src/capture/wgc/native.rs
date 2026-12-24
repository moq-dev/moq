//! One WGC session for either a monitor or a window, owned by its MTA thread.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use kio::clock::Instant;

use windows::Foundation::{Metadata::ApiInformation, TypedEventHandler};
use windows::Graphics::Capture::{
	Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
	GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Devices::Display::{
	DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
	DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
	DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
	GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
	EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Threading::{
	OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::{
	DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
	EnumWindows, GWL_EXSTYLE, GetShellWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
	GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{IInspectable, Interface, PWSTR, factory, h};

use super::super::settle::{Settle, Settled};
use super::super::{Config, Cursor, Display, FrameChannel, Source, Stream, Window};
use super::{Event, Pace, Signal, Startup, display_index, window_handle};
use crate::frame::{Surface, d3d11};
use crate::{Error, FrameRate, Size};

mod cursor;

const BUFFERS: i32 = 2;

/// How often a window capture checks whether its window was minimized, hidden, or
/// destroyed. WGC reports a minimize with no event, and Windows 11 raised no
/// `Closed` for a destroyed window to this capture thread either.
const WINDOW_POLL: Duration = Duration::from_millis(250);

pub(in crate::capture) async fn open(config: &Config) -> Result<Stream, Error> {
	let rate = framerate(config);
	let chan = FrameChannel::repeating(rate.interval());
	let signal = Arc::new(Signal::default());
	let label = config.source.label();
	let handle = std::thread::Builder::new()
		.name("moq-wgc".into())
		.spawn({
			let chan = chan.clone();
			let signal = signal.clone();
			let config = config.clone();
			move || {
				// A panic must also release a reader awaiting its first frame.
				let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&config, &chan, &signal)));
				match result {
					Ok(Ok(())) => chan.close(),
					Ok(Err(error)) => chan.fail(error),
					Err(_) => chan.fail(Error::codec(anyhow::anyhow!("WGC capture thread panicked"))),
				}
			}
		})
		.map_err(|error| Error::codec(anyhow::anyhow!("start WGC thread: {error}")))?;
	let guard = Guard {
		signal,
		handle: Some(handle),
	};
	let first = chan
		.recv()
		.await?
		.ok_or_else(|| Error::SourceUnavailable(format!("{label} ended before its first frame")))?;
	let Size { width, height } = first.size();
	tracing::info!(source = %label, width, height, "opened screen capture (WGC)");
	let stream = Stream::new(chan, width, height, Some(rate), label, Some(first), Box::new(guard));
	if config.cursor != Cursor::Separate {
		return Ok(stream);
	}
	let source = config.source.clone();
	stream
		.sample_cursor(move || cursor::follow(&source, Size { width, height }))
		.await
}

fn framerate(config: &Config) -> FrameRate {
	config.framerate.unwrap_or(FrameRate::integer(30))
}

/// The output size that `config` asks for, if any. A dimension it leaves out
/// keeps the `native` one, and one under 2 pixels becomes 2, as on macOS.
fn scaled(config: &Config, native: Size) -> Option<Size> {
	if config.width.is_none() && config.height.is_none() {
		return None;
	}
	Some(Size::new(
		config.width.map_or(native.width, |width| width.max(2)),
		config.height.map_or(native.height, |height| height.max(2)),
	))
}

struct Guard {
	signal: Arc<Signal>,
	handle: Option<JoinHandle<()>>,
}

impl Drop for Guard {
	fn drop(&mut self) {
		self.signal.notify(Event::Stop);
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}

/// Keep the process's multithreaded apartment alive for good, and run each
/// capture thread in it implicitly.
///
/// windows-rs caches WinRT activation factories process-wide. A capture thread
/// that initialized and then uninitialized the last MTA reference would tear the
/// apartment down under those cached factories, and the next capture would call
/// a released one and crash.
fn join_mta() -> Result<(), Error> {
	static MTA: Mutex<bool> = Mutex::new(false);
	let mut pinned = MTA.lock().unwrap();
	if !*pinned {
		// SAFETY: the cookie is deliberately leaked; the MTA must outlive every
		// cached factory, which lives until the process exits. A failure is left
		// uncached so the next capture tries again.
		unsafe { CoIncrementMTAUsage() }.map_err(|e| error("keep the COM MTA alive", e))?;
		*pinned = true;
	}
	Ok(())
}

/// Whether a window shows no picture to capture: minimized, or hidden (as an
/// application that keeps running in the tray hides its window on close).
fn hidden(window: HWND) -> bool {
	unsafe { IsIconic(window).as_bool() || !IsWindowVisible(window).as_bool() }
}

// WGC can deliver a minimized frame after restore and then go quiet. At the
// deadline, let the live item cancel, restart or confirm the pending resize.
fn window_resized(settle: &mut Settle<Size>, item: windows::Graphics::SizeInt32, now: Instant) -> bool {
	let size = Size::new(item.Width.cast_unsigned(), item.Height.cast_unsigned());
	settle.observe(&size, now) == Settled::Changed
}

fn run(config: &Config, chan: &Arc<FrameChannel>, signal: &Arc<Signal>) -> Result<(), Error> {
	join_mta()?;
	if !ApiInformation::IsPropertyPresent(
		h!("Windows.Graphics.Capture.GraphicsCaptureSession"),
		h!("IsCursorCaptureEnabled"),
	)
	.map_err(|e| error("query WGC cursor support", e))?
		|| !GraphicsCaptureSession::IsSupported().map_err(|e| error("query WGC support", e))?
	{
		return Err(Error::Unsupported(
			"Windows.Graphics.Capture requires Windows 10 2004 (build 19041) or newer".into(),
		));
	}
	let mut capture = Capture::new(config, chan, signal)?;
	// Never block this owner thread on a consent dialog: stop must remain usable.
	// The session keeps its border until access completes successfully.
	let access = if ApiInformation::IsPropertyPresent(
		h!("Windows.Graphics.Capture.GraphicsCaptureSession"),
		h!("IsBorderRequired"),
	)
	.map_err(|e| error("query WGC border support", e))?
	{
		match GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
			Ok(access) => {
				let signal = signal.clone();
				if let Err(err) = access.when(move |result| match result {
					Ok(AppCapabilityAccessStatus::Allowed) => signal.notify(Event::Borderless),
					Ok(status) => tracing::debug!(?status, "WGC borderless access not granted; keeping border"),
					Err(err) => tracing::debug!(%err, "WGC borderless request failed; keeping border"),
				}) {
					let _ = access.Cancel();
					tracing::debug!(%err, "WGC borderless callback unavailable; keeping border");
				}
				Some(access)
			}
			Err(err) => {
				tracing::debug!(%err, "WGC borderless unavailable; keeping border");
				None
			}
		}
	} else {
		None
	};
	let result = capture.run(config, chan, signal);
	if let Some(access) = access {
		let _ = access.Cancel();
	}
	result
}

struct Capture {
	item: GraphicsCaptureItem,
	pool: Direct3D11CaptureFramePool,
	session: Option<GraphicsCaptureSession>,
	device: ID3D11Device,
	frame_token: Option<i64>,
	closed_token: Option<i64>,
	window: Option<HWND>,
}

impl Capture {
	fn new(config: &Config, chan: &Arc<FrameChannel>, signal: &Arc<Signal>) -> Result<Self, Error> {
		let _dpi = DpiContext::enter()?;
		let interop =
			factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| error("WGC item factory", e))?;
		let (item, window): (GraphicsCaptureItem, _) = match &config.source {
			Source::Display(selector) => {
				let index = display_index(selector.id.as_deref())?;
				let monitors = monitors()?;
				let monitor = monitors
					.get(index)
					.ok_or_else(|| Error::SourceUnavailable(format!("no display at index {index}")))?;
				(
					unsafe { interop.CreateForMonitor(monitor.handle) }
						.map_err(|e| error("create WGC monitor item", e))?,
					None,
				)
			}
			Source::Window(selector) => {
				let handle = HWND(window_handle(selector)? as *mut c_void);
				if hidden(handle) {
					return Err(Error::SourceUnavailable(
						"cannot start capture from a minimized or hidden window".into(),
					));
				}
				(
					unsafe { interop.CreateForWindow(handle) }.map_err(|e| error("create WGC window item", e))?,
					Some(handle),
				)
			}
			_ => return Err(Error::Unsupported("WGC captures one display or window".into())),
		};
		let size = item.Size().map_err(|e| error("get WGC item size", e))?;
		if size.Width < 2 || size.Height < 2 {
			return Err(Error::SourceUnavailable("WGC item has no capturable area".into()));
		}
		let device = d3d11::create_device(None)?;
		let dxgi: IDXGIDevice = device.cast().map_err(|e| error("query capture DXGI device", e))?;
		let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
			.and_then(|device| device.cast())
			.map_err(|e| error("create WinRT D3D device", e))?;
		let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
			&winrt,
			DirectXPixelFormat::B8G8R8A8UIntNormalized,
			BUFFERS,
			size,
		)
		.map_err(|e| error("create WGC frame pool", e))?;
		let mut capture = Self {
			item,
			pool,
			session: None,
			device,
			frame_token: None,
			closed_token: None,
			window,
		};
		capture.closed_token = Some(
			capture
				.item
				.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new({
					let signal = signal.clone();
					let chan = chan.clone();
					let label = config.source.label();
					move |_, _| {
						chan.fail(Error::SourceUnavailable(format!("{label} closed")));
						signal.notify(Event::Closed);
						Ok(())
					}
				}))
				.map_err(|e| error("register WGC item closed", e))?,
		);
		capture.frame_token = Some(
			capture
				.pool
				.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new({
					let signal = signal.clone();
					move |_, _| {
						signal.notify(Event::Frame);
						Ok(())
					}
				}))
				.map_err(|e| error("register WGC frames", e))?,
		);
		let session = capture
			.pool
			.CreateCaptureSession(&capture.item)
			.map_err(|e| error("create WGC session", e))?;
		capture.session = Some(session);
		capture
			.session
			.as_ref()
			.unwrap()
			.SetIsCursorCaptureEnabled(config.cursor.drawn())
			.map_err(|e| error("configure WGC cursor", e))?;
		Ok(capture)
	}

	fn run(&mut self, config: &Config, chan: &FrameChannel, signal: &Signal) -> Result<(), Error> {
		self.session
			.as_ref()
			.unwrap()
			.StartCapture()
			.map_err(|e| error("start WGC", e))?;
		let mut startup = Startup::new(Instant::now());
		let interval = framerate(config).interval();
		let mut opened = None;
		let mut settle = None;
		let mut pending: Option<Captured> = None;
		// Limit GPU conversions even when the desktop changes every refresh.
		// The channel enforces delivery spacing across both changes and repeats.
		let mut pace = Pace::new(interval, Instant::now());
		loop {
			let resize_deadline = settle.as_ref().and_then(Settle::deadline);
			let deadline = resize_deadline
				.into_iter()
				.chain(startup.deadline)
				.chain(pending.as_ref().map(|_| pace.deadline()))
				.chain(self.window.map(|_| Instant::now().saturating_add(WINDOW_POLL)))
				.min();
			match signal.wait(deadline) {
				Event::Stop => return Ok(()),
				Event::Closed => return Err(Error::SourceUnavailable(format!("{} closed", config.source.label()))),
				Event::Borderless => {
					if let Err(err) = self.session.as_ref().unwrap().SetIsBorderRequired(false) {
						tracing::debug!(%err, "WGC borderless denied; keeping border");
					}
				}
				Event::Frame => {
					// Bound each drain so an active desktop cannot starve shutdown.
					for _ in 0..BUFFERS {
						let Some(frame) = self.next()? else { break };
						pending = Some(frame);
					}
				}
				Event::Deadline => {}
			}
			let now = Instant::now();
			if self
				.window
				.is_some_and(|window| !unsafe { IsWindow(Some(window)) }.as_bool())
			{
				return Err(Error::SourceUnavailable(format!("{} closed", config.source.label())));
			}
			startup.check(now)?;
			if self.window.is_some_and(hidden) {
				if opened.is_none() {
					return Err(Error::SourceUnavailable(
						"cannot start capture from a minimized or hidden window".into(),
					));
				}
				pending = None;
				chan.forget();
				settle = opened.map(Settle::new);
				continue;
			}
			if let Some(frame) = pending.as_ref() {
				let native = frame.0.ContentSize().map_err(|e| error("read WGC content size", e))?;
				if native.Width < 2 || native.Height < 2 {
					pending = None;
					chan.forget();
					settle = opened.map(Settle::new);
					continue;
				}
				let size = Size::new(native.Width as u32, native.Height as u32);
				if opened.is_none() {
					opened = Some(size);
					settle = Some(Settle::new(size));
				}
				match settle.as_mut().unwrap().observe(&size, now) {
					Settled::Open => {}
					Settled::Waiting | Settled::Changed => {
						pending = None;
						chan.forget();
					}
				}
			}
			if let Some(settle) = &mut settle
				&& settle.deadline().is_some_and(|deadline| now >= deadline)
			{
				if self.window.is_some() {
					let item = self.item.Size().map_err(|e| error("get WGC item size", e))?;
					if item.Width < 2 || item.Height < 2 {
						*settle = Settle::new(opened.unwrap());
						continue;
					}
					if !window_resized(settle, item, now) {
						continue;
					}
				}
				tracing::info!(source = %config.source.label(), "WGC source resized; ending capture for reopen");
				return Ok(());
			}
			if let Some(frame) = pending.take_if(|_| pace.take(now)) {
				let ticks = frame
					.0
					.SystemRelativeTime()
					.map_err(|e| error("read WGC timestamp", e))?
					.Duration;
				let micros =
					u64::try_from(ticks).map_err(|_| Error::codec(anyhow::anyhow!("negative WGC timestamp")))? / 10;
				let timestamp = moq_net::Timestamp::from_micros(micros)?;
				let surface = frame.0.Surface().map_err(|e| error("read WGC surface", e))?;
				let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| error("query WGC surface", e))?;
				let texture: ID3D11Texture2D =
					unsafe { access.GetInterface() }.map_err(|e| error("read WGC texture", e))?;
				// An owned NV12 copy, so the channel can hold it to repeat without
				// keeping a WGC pool frame. It has the size the caller asked for,
				// scaled on the GPU along with the conversion.
				let native = opened.unwrap();
				let texture = d3d11::Texture::capture(&self.device, &texture, native, scaled(config, native))?;
				chan.push_native(Surface::Texture(texture), timestamp);
				startup.delivered();
			}
		}
	}

	fn next(&self) -> Result<Option<Captured>, Error> {
		let mut frame = std::ptr::null_mut();
		// The projection rejects S_OK + null, but WGC uses it to mean an empty pool.
		unsafe {
			(self.pool.vtable().TryGetNextFrame)(self.pool.as_raw(), &mut frame)
				.ok()
				.map_err(|e| error("read WGC frame", e))?;
		}
		Ok((!frame.is_null()).then(|| Captured(unsafe { Direct3D11CaptureFrame::from_raw(frame) })))
	}
}

impl Drop for Capture {
	fn drop(&mut self) {
		// No notification mutex is held while calling into callbacks/COM teardown.
		if let Some(token) = self.frame_token.take() {
			let _ = self.pool.RemoveFrameArrived(token);
		}
		if let Some(token) = self.closed_token.take() {
			let _ = self.item.RemoveClosed(token);
		}
		if let Some(session) = self.session.take() {
			let _ = session.Close();
		}
		let _ = self.pool.Close();
	}
}

struct Captured(Direct3D11CaptureFrame);
impl Drop for Captured {
	fn drop(&mut self) {
		let _ = self.0.Close();
	}
}

struct Monitor {
	handle: HMONITOR,
	info: MONITORINFOEXW,
}

fn monitors() -> Result<Vec<Monitor>, Error> {
	let mut handles = Vec::new();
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
	let mut result = Vec::new();
	for handle in handles {
		let mut info = MONITORINFOEXW::default();
		info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
		unsafe { GetMonitorInfoW(handle, &mut info.monitorInfo) }
			.ok()
			.map_err(|e| error("get monitor info", e))?;
		result.push(Monitor { handle, info });
	}
	// MONITORINFOF_PRIMARY = 1. Keep the default display first on hybrid systems.
	result.sort_by_key(|monitor| monitor.info.monitorInfo.dwFlags & 1 == 0);
	Ok(result)
}

unsafe extern "system" fn collect_monitor(
	monitor: HMONITOR,
	_: HDC,
	_: *mut RECT,
	data: LPARAM,
) -> windows::core::BOOL {
	unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) }.push(monitor);
	true.into()
}

fn wide(value: &[u16]) -> String {
	String::from_utf16_lossy(&value[..value.iter().position(|v| *v == 0).unwrap_or(value.len())])
}

/// Join GDI sources to physical targets by active path, independent of the
/// order EnumDisplayMonitors returns them. Remote sessions can lack a topology.
fn display_names() -> windows::core::Result<Vec<(String, String)>> {
	let (mut paths, mut modes) = (0, 0);
	// SAFETY: both counts are writable and size the two arrays passed below.
	unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }.ok()?;
	let mut path_info = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
	let mut mode_info = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
	// SAFETY: counts match the allocated arrays. A changed topology can fail the
	// call, in which case enumeration still has its numbered display labels.
	unsafe {
		QueryDisplayConfig(
			QDC_ONLY_ACTIVE_PATHS,
			&mut paths,
			path_info.as_mut_ptr(),
			&mut modes,
			mode_info.as_mut_ptr(),
			None,
		)
	}
	.ok()?;
	let mut names = Vec::new();
	for path in path_info.into_iter().take(paths as usize) {
		let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
			header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
				r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
				size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
				adapterId: path.sourceInfo.adapterId,
				id: path.sourceInfo.id,
			},
			..Default::default()
		};
		let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
			header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
				r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
				size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
				adapterId: path.targetInfo.adapterId,
				id: path.targetInfo.id,
			},
			..Default::default()
		};
		// SAFETY: each repr(C) packet begins with its matching header and size.
		unsafe {
			if DisplayConfigGetDeviceInfo(&raw mut source.header) != 0
				|| DisplayConfigGetDeviceInfo(&raw mut target.header) != 0
			{
				continue;
			}
		}
		let name = wide(&target.monitorFriendlyDeviceName);
		if !name.trim().is_empty() {
			names.push((wide(&source.viewGdiDeviceName), name));
		}
	}
	Ok(names)
}

pub(in crate::capture) fn displays() -> Result<Vec<Display>, Error> {
	let _dpi = DpiContext::enter()?;
	let names = display_names().unwrap_or_default();
	Ok(monitors()?
		.into_iter()
		.enumerate()
		.map(|(index, monitor)| {
			let rect = monitor.info.monitorInfo.rcMonitor;
			let device = wide(&monitor.info.szDevice);
			Display {
				id: format!("display:{index}"),
				name: names
					.iter()
					.find(|(id, _)| *id == device)
					.map(|(_, name)| name.clone())
					.unwrap_or_else(|| format!("Display {}", index + 1)),
				width: (rect.right - rect.left).max(0) as u32,
				height: (rect.bottom - rect.top).max(0) as u32,
			}
		})
		.collect())
}

pub(in crate::capture) fn windows() -> Result<Vec<Window>, Error> {
	let _dpi = DpiContext::enter()?;
	let mut handles = Vec::new();
	unsafe { EnumWindows(Some(collect_window), LPARAM((&mut handles as *mut Vec<HWND>) as isize)) }
		.map_err(|e| error("enumerate windows", e))?;
	let mut result = Vec::new();
	for handle in handles {
		let mut cloaked = 0u32;
		let mut rect = RECT::default();
		unsafe {
			if DwmGetWindowAttribute(
				handle,
				DWMWA_CLOAKED,
				(&mut cloaked as *mut u32).cast(),
				std::mem::size_of_val(&cloaked) as u32,
			)
			.is_err() || cloaked != 0
				|| DwmGetWindowAttribute(
					handle,
					DWMWA_EXTENDED_FRAME_BOUNDS,
					(&mut rect as *mut RECT).cast(),
					std::mem::size_of_val(&rect) as u32,
				)
				.is_err()
			{
				continue;
			}
		}
		let width = (rect.right - rect.left).max(0) as u32;
		let height = (rect.bottom - rect.top).max(0) as u32;
		let length = unsafe { GetWindowTextLengthW(handle) };
		if width < 2 || height < 2 || length <= 0 {
			continue;
		}
		let mut title = vec![0u16; length as usize + 1];
		let copied = unsafe { GetWindowTextW(handle, &mut title) }.max(0) as usize;
		if copied == 0 {
			continue;
		}
		result.push(Window {
			id: format!("window:{}", handle.0 as usize),
			title: String::from_utf16_lossy(&title[..copied]),
			app: app_name(handle),
			width,
			height,
		});
	}
	Ok(result)
}

unsafe extern "system" fn collect_window(handle: HWND, data: LPARAM) -> windows::core::BOOL {
	// SAFETY: EnumWindows supplied this HWND. A vanished window fails visibility.
	if !hidden(handle)
		&& !shell_or_tool(handle)
		&& unsafe { !MonitorFromWindow(handle, MONITOR_DEFAULTTONULL).0.is_null() }
	{
		// SAFETY: EnumWindows passes the exclusive vector pointer from windows().
		unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(handle);
	}
	true.into()
}

fn shell_or_tool(handle: HWND) -> bool {
	// SAFETY: both queries accept a top-level HWND and retain no references.
	unsafe { handle == GetShellWindow() || GetWindowLongW(handle, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 }
}

fn app_name(handle: HWND) -> String {
	let mut id = 0;
	unsafe { GetWindowThreadProcessId(handle, Some(&mut id)) };
	let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) }) else {
		return String::new();
	};
	let process = Process(process);
	let mut path = vec![0u16; 32_768];
	let mut length = path.len() as u32;
	if unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length) }
		.is_err()
	{
		return String::new();
	}
	let path = String::from_utf16_lossy(&path[..length as usize]);
	std::path::Path::new(&path)
		.file_stem()
		.and_then(|name| name.to_str())
		.unwrap_or_default()
		.to_string()
}

struct Process(HANDLE);
impl Drop for Process {
	fn drop(&mut self) {
		let _ = unsafe { CloseHandle(self.0) };
	}
}

struct DpiContext(DPI_AWARENESS_CONTEXT);
impl DpiContext {
	fn enter() -> Result<Self, Error> {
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
		unsafe { SetThreadDpiAwarenessContext(self.0) };
	}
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
	use super::*;

	use std::sync::OnceLock;

	use windows::Win32::Foundation::{COLORREF, LPARAM, LRESULT, WPARAM};
	use windows::Win32::Graphics::Gdi::CreateSolidBrush;
	use windows::Win32::UI::Accessibility::MOUSEKEYS;
	use windows::Win32::UI::Input::KeyboardAndMouse::{
		INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
	};
	use windows::Win32::UI::WindowsAndMessaging::{
		CURSOR_SHOWING, CURSORINFO, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorInfo, GetMessageW,
		GetSystemMetrics, IDC_ARROW, LoadCursorW, MSG, PostMessageW, PostThreadMessageW, RegisterClassW,
		SM_MOUSEPRESENT, SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, SW_HIDE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_NOMOVE,
		SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_ACTION, SetCursorPos, SetWindowPos, ShowWindow, SystemParametersInfoW,
		TranslateMessage, WINDOW_STYLE, WM_CLOSE, WM_QUIT, WNDCLASSW, WS_MINIMIZE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
	};

	/// The test window's solid client color, so captures can be checked by value.
	const RED: [u8; 3] = [255, 0, 0];

	unsafe extern "system" fn test_window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
		unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
	}

	/// A window class that paints its client area solid [`RED`].
	fn test_window_class() -> windows::core::PCWSTR {
		static CLASS: OnceLock<()> = OnceLock::new();
		let name = windows::core::w!("MoqWgcTestWindow");
		CLASS.get_or_init(|| {
			let class = WNDCLASSW {
				lpfnWndProc: Some(test_window_proc),
				// COLORREF is 0x00BBGGRR.
				hbrBackground: unsafe { CreateSolidBrush(COLORREF(0x0000_00ff)) },
				hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.expect("load arrow cursor"),
				lpszClassName: name,
				..Default::default()
			};
			assert_ne!(unsafe { RegisterClassW(&class) }, 0, "register test window class");
		});
		name
	}

	/// A top-level window with its own message pump, so it repaints, resizes, and
	/// closes the way an application window does while a test captures it.
	pub(super) struct TestWindow {
		hwnd: usize,
		thread: u32,
		pump: Option<JoinHandle<()>>,
	}

	// winuser.h flags the windows crate does not bind.
	const MKF_MOUSEKEYSON: u32 = 0x1;
	const MKF_AVAILABLE: u32 = 0x2;

	/// Keeps a mouse present, since Windows hides the cursor on a desktop without one.
	/// MouseKeys counts as a mouse; the user's own setting returns on drop.
	pub(super) struct Mouse {
		restore: Option<MOUSEKEYS>,
	}

	impl Mouse {
		pub(super) fn present() -> Self {
			if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0 {
				return Self { restore: None };
			}
			let mut keys = MOUSEKEYS {
				cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
				..Default::default()
			};
			Self::parameters(SPI_GETMOUSEKEYS, &mut keys).expect("read MouseKeys");
			let restore = Some(keys);
			keys.dwFlags |= MKF_AVAILABLE | MKF_MOUSEKEYSON;
			Self::parameters(SPI_SETMOUSEKEYS, &mut keys).expect("turn on MouseKeys");
			Self { restore }
		}

		fn parameters(action: SYSTEM_PARAMETERS_INFO_ACTION, keys: &mut MOUSEKEYS) -> windows::core::Result<()> {
			// SAFETY: both actions take a MOUSEKEYS of cbSize bytes and keep no reference.
			// No update flags, so nothing is written to the user's profile.
			unsafe {
				SystemParametersInfoW(
					action,
					keys.cbSize,
					Some((keys as *mut MOUSEKEYS).cast()),
					Default::default(),
				)
			}
		}
	}

	impl Drop for Mouse {
		fn drop(&mut self) {
			if let Some(mut keys) = self.restore.take() {
				let _ = Self::parameters(SPI_SETMOUSEKEYS, &mut keys);
			}
		}
	}

	impl TestWindow {
		pub(super) fn new(style: WINDOW_STYLE, width: i32, height: i32) -> Self {
			// Tests on a real desktop wait in real time.
			kio::clock::host_time();
			let (tx, rx) = std::sync::mpsc::channel();
			let pump = std::thread::spawn(move || {
				// SAFETY: the window belongs to this thread, which pumps its messages
				// until the test posts WM_QUIT.
				unsafe {
					// Physical pixels, as WGC captures them, whatever the display scaling.
					SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
					let hwnd = CreateWindowExW(
						Default::default(),
						test_window_class(),
						windows::core::w!("WGC test window"),
						style,
						100,
						100,
						width,
						height,
						None,
						None,
						None,
						None,
					)
					.expect("create test window");
					// Paint and compose before a test captures it: a window DWM has not yet
					// composed captures as solid black.
					let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
					let _ = windows::Win32::Graphics::Dwm::DwmFlush();
					tx.send((hwnd.0 as usize, windows::Win32::System::Threading::GetCurrentThreadId()))
						.unwrap();
					let mut msg = MSG::default();
					while GetMessageW(&mut msg, None, 0, 0).as_bool() {
						let _ = TranslateMessage(&msg);
						DispatchMessageW(&msg);
					}
				}
			});
			let (hwnd, thread) = rx.recv().unwrap();
			Self {
				hwnd,
				thread,
				pump: Some(pump),
			}
		}

		pub(super) fn hwnd(&self) -> HWND {
			HWND(self.hwnd as *mut c_void)
		}

		pub(super) fn source(&self) -> Source {
			Source::Window(format!("window:{}", self.hwnd))
		}

		pub(super) fn resize(&self, width: i32, height: i32) {
			let _dpi = DpiContext::enter().unwrap();
			unsafe { SetWindowPos(self.hwnd(), None, 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER) }
				.expect("resize test window");
		}

		/// Rest the visible mouse cursor over the red client area.
		pub(super) async fn hover(&self) {
			{
				let _dpi = DpiContext::enter().unwrap();
				unsafe { SetCursorPos(100 + 320, 100 + 260) }.expect("move cursor");
			}
			// Windows suppresses the cursor until the mouse moves, which SetCursorPos
			// does not count as and a desktop without a mouse never sees.
			let motion = INPUT {
				r#type: INPUT_MOUSE,
				Anonymous: INPUT_0 {
					mi: MOUSEINPUT {
						dx: 1,
						dy: 1,
						dwFlags: MOUSEEVENTF_MOVE,
						..Default::default()
					},
				},
			};
			assert_eq!(
				unsafe { SendInput(&[motion], std::mem::size_of::<INPUT>() as i32) },
				1,
				"inject mouse motion: {}",
				windows::core::Error::from_thread()
			);
			let mut last = None;
			for _ in 0..100 {
				let mut info = CURSORINFO {
					cbSize: std::mem::size_of::<CURSORINFO>() as u32,
					..Default::default()
				};
				unsafe { GetCursorInfo(&mut info) }.expect("read cursor state");
				if info.flags == CURSOR_SHOWING {
					return;
				}
				last = Some(info);
				kio::clock::sleep(Duration::from_millis(20)).await;
			}
			panic!("the cursor never showed over the test window: {last:?}");
		}

		fn show(&self, command: windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD) {
			let _ = unsafe { ShowWindow(self.hwnd(), command) };
		}

		/// The visible bounds WGC captures, which exclude the invisible resize border.
		fn visible(&self) -> Size {
			let _dpi = DpiContext::enter().unwrap();
			let mut rect = RECT::default();
			unsafe {
				DwmGetWindowAttribute(
					self.hwnd(),
					DWMWA_EXTENDED_FRAME_BOUNDS,
					(&mut rect as *mut RECT).cast(),
					std::mem::size_of_val(&rect) as u32,
				)
			}
			.expect("read test window bounds");
			Size::new((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32)
		}

		/// A visible window whose captured picture has odd width and height, so the
		/// capture has an edge to crop.
		pub(super) fn odd(width: i32, height: i32) -> Self {
			let window = Self::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, width, height);
			// The invisible border depends on the DPI and theme, so adjust by what it took.
			let visible = window.visible();
			window.resize(
				width + 1 - (visible.width % 2) as i32,
				height + 1 - (visible.height % 2) as i32,
			);
			let visible = window.visible();
			assert_eq!((visible.width % 2, visible.height % 2), (1, 1), "{visible}");
			unsafe {
				let _ = windows::Win32::Graphics::Gdi::UpdateWindow(window.hwnd());
				let _ = windows::Win32::Graphics::Dwm::DwmFlush();
			}
			window
		}

		/// Close the window the way a user does, leaving the pump running.
		fn close(&self) {
			unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) }.expect("close test window");
		}
	}

	impl Drop for TestWindow {
		fn drop(&mut self) {
			let _ = unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
			let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
			if let Some(pump) = self.pump.take() {
				let _ = pump.join();
			}
		}
	}

	/// Read the next frame, failing the test rather than hanging if none comes.
	pub(super) async fn next(stream: &mut Stream) -> Result<Option<crate::Frame>, Error> {
		kio::clock::timeout(Duration::from_secs(10), stream.read())
			.await
			.expect("WGC stream stalled")
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; creates a minimized test window"]
	async fn wgc_minimized_window_is_rejected_before_the_first_frame() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_MINIMIZE, 640, 480);
		assert!(unsafe { IsIconic(window.hwnd()) }.as_bool());
		let config = Config {
			source: window.source(),
			..Default::default()
		};
		// Twice: a refused capture leaves no live session, so the next one must not
		// depend on the apartment the first thread joined.
		for _ in 0..2 {
			assert!(matches!(
				open(&config).await,
				Err(Error::SourceUnavailable(message)) if message.contains("minimized")
			));
		}
	}

	#[tokio::test(flavor = "multi_thread")]
	#[ignore = "requires a Windows desktop; races a minimize against StartCapture"]
	async fn wgc_minimize_during_startup_finishes_opening() {
		let (mut opened, mut refused) = (0, 0);
		// Sweep the minimize across the startup window, from before StartCapture
		// to after the first frame.
		for delay in 0..20 {
			let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
			let config = Config {
				source: window.source(),
				..Default::default()
			};
			let open = tokio::spawn(async move { open(&config).await });
			kio::clock::sleep(Duration::from_millis(delay * 20)).await;
			window.show(SW_MINIMIZE);
			// Startup gives up after 5 s without a frame; either outcome must arrive.
			match kio::clock::timeout(Duration::from_secs(7), open).await {
				Ok(Ok(Ok(_))) => opened += 1,
				Ok(Ok(Err(Error::SourceUnavailable(message)))) => {
					assert!(message.contains("minimized"), "{message}");
					refused += 1
				}
				other => panic!(
					"startup neither opened nor refused: {:?}",
					other.map(|r| r.map(|r| r.err()))
				),
			}
		}
		eprintln!("minimize during startup: {opened} opened, {refused} refused");
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; resizes a test window under capture"]
	async fn wgc_window_resize_ends_for_reopen_at_the_new_size() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
		let config = Config {
			source: window.source(),
			..Default::default()
		};
		let mut stream = open(&config).await.expect("open WGC");
		let before = next(&mut stream).await.unwrap().expect("first frame").size();
		window.resize(901, 701);
		while let Some(frame) = next(&mut stream).await.expect("resize must end cleanly") {
			assert_eq!(frame.size(), before, "no frame at the new size before reopen");
		}
		let mut stream = open(&config).await.expect("reopen WGC");
		let after = next(&mut stream).await.unwrap().expect("first reopened frame").size();
		assert_ne!(after, before);
		assert_eq!((after.width % 2, after.height % 2), (0, 0));
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; minimizes and hides a test window under capture"]
	async fn wgc_window_minimize_or_hide_pauses_and_restore_resumes() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
		let config = Config {
			source: window.source(),
			..Default::default()
		};
		let mut stream = open(&config).await.expect("open WGC");
		let mut last = next(&mut stream).await.unwrap().expect("first frame");
		// Hiding is how a tray application "closes" its window.
		for (pause, resume) in [(SW_MINIMIZE, SW_RESTORE), (SW_HIDE, SW_SHOW)] {
			window.show(pause);
			// A window with no picture must neither end the stream nor repeat the
			// stale one.
			kio::clock::sleep(Duration::from_millis(500)).await;
			while let Ok(frame) = kio::clock::timeout(Duration::from_millis(1), stream.read()).await {
				frame.unwrap().expect("pausing must not end the stream");
			}
			assert!(
				kio::clock::timeout(Duration::from_secs(1), stream.read())
					.await
					.is_err(),
				"{pause:?}: a window with no picture must not deliver frames"
			);
			window.show(resume);
			let resumed = next(&mut stream)
				.await
				.unwrap()
				.expect("showing the window must resume the stream");
			assert_eq!(resumed.size(), last.size());
			assert!(resumed.timestamp > last.timestamp);
			last = resumed;
		}
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; closes a test window under capture"]
	async fn wgc_window_close_fails_the_stream() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
		let config = Config {
			source: window.source(),
			..Default::default()
		};
		let mut stream = open(&config).await.expect("open WGC");
		next(&mut stream).await.unwrap().expect("first frame");
		window.close();
		// WGC raises no Closed event for a destroyed window here,
		// so a stale picture may repeat until the window poll notices.
		let closed = kio::clock::timeout(Duration::from_secs(2), async {
			loop {
				match stream.read().await {
					Ok(Some(_)) => {}
					other => return other.map(|frame| frame.map(|frame| frame.size())),
				}
			}
		})
		.await
		.expect("a closed window must end the stream promptly");
		assert!(
			matches!(&closed, Err(Error::SourceUnavailable(message)) if message.contains("closed")),
			"{closed:?}"
		);
	}

	/// How many pixels of `frame` are not the test window's red.
	fn off_red(frame: &crate::Frame) -> usize {
		let rgba = frame.surface.to_rgba(&crate::convert::Config::default()).unwrap();
		let size = frame.size();
		(0..size.height as usize)
			.flat_map(|y| (0..size.width as usize).map(move |x| (x, y)))
			.filter(|&(x, y)| {
				let at = y * rgba.stride() + x * 4;
				rgba.data()[at..at + 3]
					.iter()
					.zip(RED)
					.any(|(actual, expected)| actual.abs_diff(expected) > 24)
			})
			.count()
	}

	/// Assert the middle of `frame` reads back as the test window's red.
	#[cfg(feature = "openh264")]
	fn assert_red_center(frame: &crate::Frame, what: &str) {
		let rgba = frame.surface.to_rgba(&crate::convert::Config::default()).unwrap();
		let size = frame.size();
		let at = rgba.stride() * (size.height as usize / 2) + size.width as usize / 2 * 4;
		for (channel, expected) in RED.into_iter().enumerate() {
			let actual = rgba.data()[at + channel];
			assert!(
				actual.abs_diff(expected) <= 8,
				"{what} {size}: channel {channel} is {actual}, expected {expected}"
			);
		}
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; moves the mouse cursor over a test window"]
	async fn wgc_cursor_is_drawn_only_when_asked() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
		let _mouse = Mouse::present();
		window.hover().await;
		let mut off = Vec::new();
		for cursor in [Cursor::Drawn, Cursor::Hidden] {
			let config = Config {
				source: window.source(),
				cursor,
				..Default::default()
			};
			let mut stream = open(&config).await.expect("open WGC");
			off.push(off_red(&next(&mut stream).await.unwrap().expect("first frame")));
		}
		eprintln!("non-red pixels with the cursor drawn, hidden: {off:?}");
		// The title bar and borders are the same in both; the arrow is the difference.
		assert!(off[0] > off[1] + 50, "{off:?}");
	}

	#[cfg(feature = "openh264")]
	#[tokio::test]
	#[ignore = "requires a Windows desktop and a Media Foundation hardware H.264 encoder"]
	async fn wgc_window_color_survives_capture_encode_and_decode() {
		// Heights either side of 576 lines, so the capture picks BT.601 then BT.709.
		// Windows clamps a window to the desktop, so both fit a 1024x768 one.
		for (width, height, color) in [(641, 481, crate::Color::BT601), (801, 601, crate::Color::BT709)] {
			let window = TestWindow::odd(width, height);
			let visible = window.visible();
			let config = Config {
				source: window.source(),
				// The pointer may rest over the sampled middle of the window.
				cursor: Cursor::Hidden,
				..Default::default()
			};
			let mut stream = open(&config).await.expect("open WGC");
			let frame = next(&mut stream).await.unwrap().expect("first frame");
			let size = frame.size();
			// The odd right column and bottom row are cropped away.
			assert_eq!(size, Size::new(visible.width & !1, visible.height & !1));
			assert_eq!(frame.surface.color(), Some(color), "{size} capture label");
			assert_red_center(&frame, "capture");
			for backend in ["mediafoundation", "openh264"] {
				let mut encoder = crate::encode::Encoder::new(&crate::encode::Config {
					backend: crate::encode::Backend::Named(backend.into()),
					color: Some(color),
					..crate::encode::Config::new(size.width, size.height, framerate(&config))
				})
				.expect("requested encoder must be available");
				let mut encoded = encoder.encode_all(&frame).expect("encode WGC frame");
				encoded.extend(encoder.flush_all().unwrap());
				// OpenH264 writes the requested description. Media Foundation can
				// omit it, so capture must also work with the size-inferred space.
				if backend == "openh264" {
					assert!(
						encoded
							.iter()
							.any(|unit| crate::encode::backend::test_util::declared_color(&unit.payload).is_some()),
						"{backend} {size}: the SPS must describe its color"
					);
				}

				let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
					in_band: true,
					profile: 0x42,
					constraints: 0xc0,
					level: 0x1f,
				});
				let mut decode = crate::decode::Config::new();
				decode.backend = crate::decode::Backend::Software;
				let mut decoder = crate::decode::Decoder::new(&catalog, &decode).unwrap();
				let mut decoded = Vec::new();
				for unit in &encoded {
					decoded.extend(
						decoder
							.decode_all(&unit.payload, unit.timestamp, unit.keyframe)
							.unwrap(),
					);
				}
				decoded.extend(decoder.flush_all().unwrap());
				let picture = decoded.first().expect("a decoded picture");
				assert_eq!(picture.surface.color(), Some(color), "{backend} {size} decoded label");
				assert_red_center(picture, backend);
			}
		}
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; captures a still test window"]
	async fn wgc_still_window_keeps_delivering_within_the_stall_budget() {
		let window = TestWindow::new(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 641, 481);
		let config = Config {
			source: window.source(),
			..Default::default()
		};
		let mut stream = open(&config).await.expect("open WGC");
		let mut previous = next(&mut stream).await.unwrap().expect("first frame").timestamp;
		let mut gaps = Vec::new();
		for _ in 0..12 {
			let frame = next(&mut stream)
				.await
				.unwrap()
				.expect("a still window must keep delivering");
			assert!(frame.timestamp > previous);
			gaps.push(frame.timestamp.as_micros().unwrap() - previous.as_micros().unwrap());
			previous = frame.timestamp;
		}
		eprintln!("still-window frame gaps (us): {gaps:?}");
		// A player shows a stall after 500 ms without a frame.
		assert!(gaps.iter().all(|&gap| gap < 500_000), "{gaps:?}");
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; captures each enumerated monitor"]
	async fn wgc_displays_reopen_with_cursor_on_and_off() {
		let displays = displays().expect("enumerate monitors");
		assert!(!displays.is_empty(), "requires at least one attached monitor");
		for display in displays {
			capture_and_release(display.source()).await;
		}
	}

	#[tokio::test]
	#[ignore = "requires a Windows desktop; captures an odd-sized test window"]
	async fn wgc_window_reopens_with_cursor_on_and_off() {
		let window = TestWindow::odd(641, 481);
		capture_and_release(window.source()).await;
	}

	async fn capture_and_release(source: Source) {
		for cursor in [Cursor::Drawn, Cursor::Hidden, Cursor::Separate] {
			let config = Config {
				source: source.clone(),
				cursor,
				..Default::default()
			};
			let mut stream = open(&config).await.expect("open WGC");
			let frame = stream.read().await.unwrap().expect("first WGC frame");
			assert_eq!(stream.cursor().is_some(), cursor == Cursor::Separate);
			assert_eq!(frame.size().width % 2, 0);
			assert_eq!(frame.size().height % 2, 0);
			assert!(
				matches!(&frame.surface, Surface::Texture(_)),
				"capture must stay on the GPU"
			);
			let color = stream.color();
			assert_eq!(color, Some(crate::Color::infer(frame.size())));
			// Stop before another frame arrives; the returned pixels must outlive the pool.
			drop(stream);
			let pixels = frame
				.surface
				.to_i420()
				.expect("read owned texture after closing capture");
			assert_eq!(pixels.size(), frame.size());
			assert_eq!(pixels.color(), color);
		}
	}
}

#[cfg(test)]
mod test;
