//! `DisplaySelection::exclude_self` on a real display, run by `just rs macos-exclude-self`
//! on an unlocked Mac whose terminal may record the screen.
//!
//! AppKit opens windows on the main thread only, which libtest keeps to itself, so this has
//! no libtest harness: `main` answers what a test runner asks of one instead.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
	const NAME: &str = "windows_of_this_process_are_left_out_of_a_display_capture";
	let asked = |flag: &str| std::env::args().any(|arg| arg == flag);
	if asked("--list") {
		println!("{NAME}: test");
	} else if asked("--ignored") || asked("--include-ignored") {
		macos::run();
	} else {
		println!("test {NAME} ... ignored, needs an unlocked Mac that may record its screen");
	}
}

#[cfg(target_os = "macos")]
mod macos {
	use std::panic::catch_unwind;
	use std::process::{Child, Command, exit};
	use std::time::Duration;

	use dispatch2::DispatchQueue;
	use moq_video::Frame;
	use moq_video::capture::{self, Config, DisplaySelection, Source, Stream};
	use objc2::rc::Retained;
	use objc2::{MainThreadMarker, MainThreadOnly};
	use objc2_app_kit::{
		NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSFloatingWindowLevel, NSWindow,
		NSWindowStyleMask,
	};
	use objc2_core_foundation::{CGPoint, CGRect, CGSize};

	/// Run the test beside AppKit's event loop, which never returns.
	pub fn run() -> ! {
		let app = NSApplication::sharedApplication(MainThreadMarker::new().expect("the main thread"));
		app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
		std::thread::spawn(|| {
			let passed = catch_unwind(|| {
				tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
					.unwrap()
					.block_on(test())
			});
			exit(if passed.is_ok() { 0 } else { 101 });
		});
		app.run();
		unreachable!("AppKit's event loop ended");
	}

	/// A square of solid color in the bottom left of the main display, in points.
	#[derive(Clone, Copy, Debug)]
	struct Square {
		left: u32,
		/// The index of its only color among red, green, and blue.
		channel: usize,
	}

	const BOTTOM: u32 = 200;
	const SIDE: u32 = 150;

	/// This process's window from before the capture.
	const EARLY: Square = Square { left: 100, channel: 0 };
	/// This process's window from during it.
	const LATE: Square = Square { left: 300, channel: 2 };
	/// Another process's window, opened last.
	const OTHER: Square = Square { left: 500, channel: 1 };

	impl Square {
		fn rgb(self) -> [f64; 3] {
			std::array::from_fn(|channel| if channel == self.channel { 1.0 } else { 0.0 })
		}

		/// The red, green, and blue that the display shows at its center.
		fn center(self, frame: &Frame) -> [u8; 3] {
			let rgba = frame.surface.to_rgba(&Default::default()).unwrap();
			let (x, y) = (self.left + SIDE / 2, rgba.height() - BOTTOM - SIDE / 2);
			let pixel = &rgba.data()[y as usize * rgba.stride() + x as usize * 4..];
			[pixel[0], pixel[1], pixel[2]]
		}

		/// Whether the display shows it.
		fn shown(self, frame: &Frame) -> bool {
			let pixel = self.center(frame);
			(0..3)
				.filter(|channel| *channel != self.channel)
				.all(|channel| pixel[self.channel].saturating_sub(pixel[channel]) > 80)
		}

		/// Whether the display shows the backdrop in its place.
		fn vacant(self, frame: &Frame) -> bool {
			self.center(frame).iter().all(|value| value.abs_diff(128) < 30)
		}

		/// Open it as a window of this process, which stays until the process exits.
		fn open(self) {
			DispatchQueue::main().exec_async(move || {
				let mtm = MainThreadMarker::new().expect("the main queue");
				let side = f64::from(SIDE);
				let rect = CGRect::new(
					CGPoint::new(f64::from(self.left), f64::from(BOTTOM)),
					CGSize::new(side, side),
				);
				// SAFETY: a new window, on the main thread, with the default backing store.
				let window = unsafe {
					NSWindow::initWithContentRect_styleMask_backing_defer(
						NSWindow::alloc(mtm),
						rect,
						NSWindowStyleMask::Borderless,
						NSBackingStoreType::Buffered,
						false,
					)
				};
				let [red, green, blue] = self.rgb();
				let color = NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, 1.0);
				window.setBackgroundColor(Some(&color));
				window.setLevel(NSFloatingWindowLevel);
				window.orderFrontRegardless();
				let _ = Retained::into_raw(window);
			});
		}

		/// Open it as a window of another process.
		fn open_elsewhere(self) -> Process {
			Process::open([self.left, BOTTOM, SIDE, SIDE], self.rgb(), NSFloatingWindowLevel)
		}
	}

	/// Another process, showing one window.
	struct Process(Child);

	impl Process {
		/// Put gray behind every square, whatever the desktop shows there.
		fn backdrop() -> Self {
			let right = OTHER.left + SIDE + EARLY.left;
			Self::open([0, BOTTOM, right, SIDE], [0.5; 3], NSFloatingWindowLevel - 1)
		}

		fn open([left, bottom, width, height]: [u32; 4], [red, green, blue]: [f64; 3], level: isize) -> Self {
			let script = format!(
				r#"ObjC.import("Cocoa");
				const app = $.NSApplication.sharedApplication;
				app.setActivationPolicy($.NSApplicationActivationPolicyAccessory);
				const window = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer(
					$.NSMakeRect({left}, {bottom}, {width}, {height}),
					$.NSWindowStyleMaskBorderless,
					$.NSBackingStoreBuffered,
					false,
				);
				window.backgroundColor = $.NSColor.colorWithSRGBRedGreenBlueAlpha({red}, {green}, {blue}, 1);
				window.level = {level};
				window.orderFrontRegardless;
				app.run;"#
			);
			let mut command = Command::new("osascript");
			command.args(["-l", "JavaScript", "-e", &script]);
			Self(command.spawn().unwrap())
		}
	}

	impl Drop for Process {
		fn drop(&mut self) {
			let _ = self.0.kill();
			let _ = self.0.wait();
		}
	}

	async fn open(exclude_self: bool) -> Stream {
		let mut selection = DisplaySelection::default();
		selection.exclude_self = exclude_self;
		let mut config = Config::default();
		config.source = Source::Display(selection);
		capture::open(&config).await.expect("open ScreenCaptureKit")
	}

	/// Read until a frame is `wanted`, checking each one up to it.
	async fn until(stream: &mut Stream, what: &str, wanted: impl Fn(&Frame) -> bool, check: impl Fn(&Frame)) {
		kio::clock::timeout(Duration::from_secs(10), async {
			loop {
				let frame = stream.read().await.unwrap().expect("a live capture");
				check(&frame);
				if wanted(&frame) {
					return;
				}
			}
		})
		.await
		.unwrap_or_else(|_| panic!("never showed {what}"));
	}

	async fn test() {
		let _backdrop = Process::backdrop();
		// The whole display shows when each window of this process is up.
		let mut whole = open(false).await;
		let vacant = |frame: &Frame| [EARLY, LATE, OTHER].iter().all(|square| square.vacant(frame));
		until(&mut whole, "the backdrop", vacant, |_| {}).await;
		EARLY.open();
		until(&mut whole, "the early window", |frame| EARLY.shown(frame), |_| {}).await;

		let mut excluded = open(true).await;
		LATE.open();
		until(&mut whole, "the late window", |frame| LATE.shown(frame), |_| {}).await;

		// A frame with the last window follows both of the others.
		let _other = OTHER.open_elsewhere();
		let other = |frame: &Frame| OTHER.shown(frame);
		until(&mut excluded, "the other process's window", other, |frame| {
			assert!(EARLY.vacant(frame), "a window from before the capture");
			assert!(LATE.vacant(frame), "a window from during the capture");
		})
		.await;
	}
}
