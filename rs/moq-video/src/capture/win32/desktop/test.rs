use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use kio::clock::Instant;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
	CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
	PostThreadMessageW, RegisterClassW, SHOW_WINDOW_CMD, SW_MINIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOSIZE,
	SWP_NOZORDER, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE, WM_QUIT, WNDCLASSW,
	WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use super::*;
use crate::capture::win32::hidden_proc;
use crate::capture::{self, Placement, WindowEvents};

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
				// SAFETY: `message` outlives each call.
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
		self.run(move || {
			// SAFETY: the window is this fixture's.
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
#[cfg(windows_camera)]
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

#[cfg(windows_camera)]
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
