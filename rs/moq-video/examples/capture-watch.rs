//! Print the capture lists each time they change, to check the watches by
//! hand: plug a camera or a display in and out, and open, retitle, move,
//! minimize, restore, and close windows.
//!
//! ```sh
//! cargo run -p moq-video --features capture --example capture-watch
//! cargo run -p moq-video --features capture --example capture-watch -- accessibility
//! ```
//!
//! The argument picks [`WindowEvents`] on macOS, where this runs the main run
//! loop as an app does, since the camera watch and the Accessibility mode hear
//! of changes through it. The Accessibility mode also needs the terminal
//! granted Accessibility in System Settings.

use moq_video::capture::{Camera, Desktop, Watch, WindowEvents};

fn main() -> anyhow::Result<()> {
	let events = match std::env::args().nth(1).as_deref() {
		None | Some("relist") => WindowEvents::Relist,
		Some("accessibility") => WindowEvents::Accessibility,
		Some(other) => anyhow::bail!("unknown window events {other:?}: relist or accessibility"),
	};
	main_loop::run(move || {
		let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
		runtime.block_on(follow(events))
	})
}

/// Print each list the watches hand out until one fails.
async fn follow(events: WindowEvents) -> anyhow::Result<()> {
	let desktop = Watch::desktop(events).await?;
	let cameras = Watch::cameras().await?;
	tokio::try_join!(
		print_each(desktop, print_desktop),
		print_each(cameras, |cameras: &Vec<Camera>| print_cameras(cameras)),
	)?;
	Ok(())
}

async fn print_each<T: Clone>(mut watch: Watch<T>, print: impl Fn(&T)) -> anyhow::Result<()> {
	loop {
		print(&watch.next().await?);
	}
}

fn print_desktop(desktop: &Desktop) {
	println!("desktop:");
	for display in &desktop.displays {
		println!(
			"  display {}  {} ({}x{})",
			display.id, display.name, display.width, display.height
		);
	}
	for app in &desktop.apps {
		println!("  app {}  {}", app.id, app.name);
		for window in desktop.windows.iter().filter(|window| window.app == app.id) {
			let state = match window.minimized {
				true => "minimized".to_string(),
				false => window
					.placements
					.iter()
					.map(|at| format!("{} at {},{} {}x{}", at.display, at.x, at.y, at.width, at.height))
					.collect::<Vec<_>>()
					.join("; "),
			};
			println!("    window {}  {:?} ({state})", window.id, window.title);
		}
	}
}

fn print_cameras(cameras: &[Camera]) {
	println!("cameras:");
	for camera in cameras {
		println!("  {}  {} ({:?})", camera.id, camera.name, camera.kind);
	}
}

#[cfg(target_os = "macos")]
mod main_loop {
	use std::ffi::c_void;
	use std::sync::Mutex;

	use objc2_core_foundation::{CFAbsoluteTimeGetCurrent, CFRunLoop, CFRunLoopTimer, kCFRunLoopDefaultMode};

	type Job = Box<dyn FnOnce() -> anyhow::Result<()> + Send>;

	static JOB: Mutex<Option<Job>> = Mutex::new(None);
	static RESULT: Mutex<Option<anyhow::Result<()>>> = Mutex::new(None);

	/// Run `job` on its own thread while this thread runs the main run loop,
	/// returning what `job` does.
	pub fn run(job: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<()> {
		*JOB.lock().unwrap() = Some(Box::new(job));
		// The timer fires once the loop runs, so the job starts with the loop
		// running, and its day-long interval keeps the loop from running out of
		// sources.
		// SAFETY: `start` takes no context, so none is passed.
		let timer = unsafe {
			CFRunLoopTimer::new(
				None,
				CFAbsoluteTimeGetCurrent(),
				86_400.0,
				0,
				0,
				Some(start),
				std::ptr::null_mut(),
			)
		}
		.expect("create a timer");
		let main = CFRunLoop::main().expect("the main run loop");
		// SAFETY: kCFRunLoopDefaultMode is a static CFString.
		main.add_timer(Some(&timer), unsafe { kCFRunLoopDefaultMode });
		CFRunLoop::run();
		RESULT.lock().unwrap().take().expect("the job ended")
	}

	unsafe extern "C-unwind" fn start(_: *mut CFRunLoopTimer, _: *mut c_void) {
		let Some(job) = JOB.lock().unwrap().take() else {
			return;
		};
		std::thread::spawn(move || {
			*RESULT.lock().unwrap() = Some(job());
			CFRunLoop::main().expect("the main run loop").stop();
		});
	}
}

#[cfg(not(target_os = "macos"))]
mod main_loop {
	/// Run `job`: nothing else needs this thread.
	pub fn run(job: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
		job()
	}
}
