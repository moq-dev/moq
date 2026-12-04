//! One WGC session for either a monitor or a window, owned by its MTA thread.

use std::ffi::c_void;
use std::sync::Arc;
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
use windows::Win32::Foundation::{E_ACCESSDENIED, HWND};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::{IInspectable, Interface, factory, h};

use super::super::settle::{Settle, Settled};
use super::super::win32::{self, DpiContext};
use super::super::{Config, FrameChannel, Source, Stream};
use super::{Event, Pace, Signal, Startup, window_handle};
use crate::frame::{Surface, d3d11};
use crate::{Error, FrameRate, Size};

const BUFFERS: i32 = 2;

/// How often an open window capture checks for a minimize, which WGC reports with no event.
const MINIMIZE_POLL: Duration = Duration::from_millis(250);

pub(in crate::capture) async fn open(config: &Config) -> Result<Stream, Error> {
	let rate = framerate(config);
	let chan = FrameChannel::repeating(interval(rate));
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
	Ok(Stream::new(
		chan,
		width,
		height,
		Some(rate),
		label,
		Some(first),
		Box::new(guard),
	))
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

fn interval(rate: FrameRate) -> Duration {
	Duration::from_nanos(1_000_000_000 * u64::from(rate.denominator()) / u64::from(rate.numerator()))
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

struct Apartment;

impl Drop for Apartment {
	fn drop(&mut self) {
		unsafe { RoUninitialize() };
	}
}

fn run(config: &Config, chan: &Arc<FrameChannel>, signal: &Arc<Signal>) -> Result<(), Error> {
	unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|e| error("initialize WinRT", e))?;
	let _apartment = Apartment;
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
				let monitor = win32::monitor(selector.id.as_deref())?;
				(
					unsafe { interop.CreateForMonitor(monitor) }.map_err(|e| error("create WGC monitor item", e))?,
					None,
				)
			}
			Source::Window(selector) => {
				let handle = HWND(window_handle(selector)? as *mut c_void);
				if unsafe { IsIconic(handle) }.as_bool() {
					return Err(Error::SourceUnavailable(
						"cannot start capture from a minimized window".into(),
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
		let interval = interval(framerate(config));
		let mut opened = None;
		let mut settle = None;
		let mut pending: Option<Captured> = None;
		let mut pace = Pace::new(interval, Instant::now());
		loop {
			let resize_deadline = settle.as_ref().and_then(Settle::deadline);
			let deadline = resize_deadline
				.into_iter()
				.chain(startup.deadline)
				.chain(pending.as_ref().map(|_| pace.deadline()))
				.chain(
					self.window
						.and(opened)
						.map(|_| Instant::now().saturating_add(MINIMIZE_POLL)),
				)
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
			startup.check(now)?;
			if self.window.is_some_and(|window| unsafe { IsIconic(window) }.as_bool()) {
				if opened.is_none() {
					return Err(Error::SourceUnavailable(
						"cannot start capture from a minimized window".into(),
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
					Settled::Waiting => {
						pending = None;
						chan.forget();
					}
					Settled::Changed => return Ok(()),
				}
			}
			if settle
				.as_ref()
				.and_then(Settle::deadline)
				.is_some_and(|deadline| now >= deadline)
			{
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

	#[tokio::test]
	#[ignore = "requires a Windows desktop; creates a minimized test window"]
	async fn wgc_minimized_window_is_rejected_before_the_first_frame() {
		use windows::Win32::UI::WindowsAndMessaging::{
			CreateWindowExW, DestroyWindow, WS_MINIMIZE, WS_OVERLAPPEDWINDOW,
		};
		use windows::core::w;

		struct TestWindow(HWND);
		impl Drop for TestWindow {
			fn drop(&mut self) {
				let _ = unsafe { DestroyWindow(self.0) };
			}
		}
		let window = TestWindow(unsafe {
			CreateWindowExW(
				Default::default(),
				w!("STATIC"),
				w!("WGC minimized-window test"),
				WS_OVERLAPPEDWINDOW | WS_MINIMIZE,
				0,
				0,
				640,
				480,
				None,
				None,
				None,
				None,
			)
			.expect("create test window")
		});
		assert!(unsafe { IsIconic(window.0) }.as_bool());
		let config = Config {
			source: Source::Window(format!("window:{}", window.0.0 as usize)),
			..Default::default()
		};
		assert!(matches!(
			open(&config).await,
			Err(Error::SourceUnavailable(message)) if message.contains("minimized")
		));
	}

	#[tokio::test]
	#[ignore = "requires an interactive Windows desktop; captures each enumerated monitor"]
	async fn wgc_displays_reopen_with_cursor_on_and_off() {
		let displays = crate::capture::desktop().await.expect("list displays").displays;
		assert!(!displays.is_empty(), "requires at least one attached monitor");
		for display in displays {
			capture_and_release(display.source()).await;
		}
	}

	#[tokio::test]
	#[ignore = "set MOQ_WGC_WINDOW to an open window:HWND; use an odd-sized visible window"]
	async fn wgc_window_reopens_with_cursor_on_and_off() {
		let selector = std::env::var("MOQ_WGC_WINDOW").expect("set MOQ_WGC_WINDOW=window:HWND from moq devices");
		capture_and_release(Source::Window(selector)).await;
	}

	async fn capture_and_release(source: Source) {
		for cursor in [crate::capture::Cursor::Drawn, crate::capture::Cursor::Hidden] {
			let config = Config {
				source: source.clone(),
				cursor,
				..Default::default()
			};
			let mut stream = open(&config).await.expect("open WGC");
			let frame = stream.read().await.unwrap().expect("first WGC frame");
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
