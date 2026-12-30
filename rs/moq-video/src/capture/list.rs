//! What can be captured: the items [`cameras`](super::cameras) and
//! [`desktop`](super::desktop) list, and the geometry they share.

use super::{DisplaySelection, Source};

/// A camera reported by [`cameras`](super::cameras).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Camera {
	/// Opaque identifier: pass to [`Source::Camera`].
	pub id: String,
	/// Human-readable name, e.g. "FaceTime HD Camera".
	pub name: String,
	/// What kind of device the system says this is, or `None` where it does not
	/// say. Never guessed from the name.
	pub kind: Option<CameraKind>,
}

impl Camera {
	/// The [`Source`] that captures this camera.
	pub fn source(&self) -> Source {
		Source::Camera(Some(self.id.clone()))
	}
}

/// What kind of device a [`Camera`] is, as the system reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CameraKind {
	/// Part of the computer or its display, such as a laptop's camera.
	BuiltIn,
	/// Plugged in, such as a USB webcam. A USB capture card reports this too,
	/// since it uses the same device class as a webcam.
	External,
	/// A phone used as a camera, such as Continuity Camera.
	Phone,
	/// Made by software rather than a sensor, such as a virtual camera.
	Virtual,
}

/// Everything on screen that can be captured, as of one moment: the displays,
/// the windows, and the apps that own them.
///
/// Each [`Window`] names its [`App`] and the [`Display`]s it shows on by the
/// ids listed beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Desktop {
	/// Why the current display topology could not be refreshed, while windows
	/// and apps remain listed. During a temporary denial, `displays` and window
	/// placements may contain the last successfully read values and must be
	/// treated as stale. `None` means the display topology was readable.
	pub display_error: Option<String>,
	/// The displays, the main one first.
	pub displays: Vec<Display>,
	/// The windows, front to back where the system says.
	pub windows: Vec<Window>,
	/// The apps that own at least one listed window, each once.
	pub apps: Vec<App>,
}

/// A display reported by [`desktop`](super::desktop).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Display {
	/// Opaque identifier: pass to [`Source::Display`]. It names this display
	/// for as long as it stays connected, whatever else is plugged in or out.
	pub id: String,
	/// Human-readable name, e.g. "Built-in Retina Display".
	pub name: String,
	/// Width in the display's own pixels, which [`Placement`]s are measured in.
	pub width: u32,
	/// Height in the display's own pixels.
	pub height: u32,
}

impl Display {
	/// The [`Source`] that captures this display.
	pub fn source(&self) -> Source {
		Source::Display(DisplaySelection::new(self.id.clone()))
	}
}

/// A window reported by [`desktop`](super::desktop).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Window {
	/// Opaque identifier: pass to [`Source::Window`].
	pub id: String,
	/// The window title, empty if it has none.
	pub title: String,
	/// The [`App::id`] of the app that owns the window.
	pub app: String,
	/// Width in platform window coordinates: points on macOS and pixels on
	/// Windows and X11.
	pub width: u32,
	/// Height in platform window coordinates: points on macOS and pixels on
	/// Windows and X11.
	pub height: u32,
	/// Whether the window is minimized. It shows on no display, so it has no
	/// [`placements`](Self::placements), and its picture is unavailable until
	/// it is restored, which a [`Watch`](super::Watch) reports. Windows lists
	/// minimized windows; macOS and X11 list only windows that are on screen.
	pub minimized: bool,
	/// The part of the window on each display it shows on, one per display. A
	/// window spanning two displays has two; one off screen has none.
	pub placements: Vec<Placement>,
}

impl Window {
	/// The [`Source`] that captures this window.
	pub fn source(&self) -> Source {
		Source::Window(self.id.clone())
	}
}

/// Where part of a [`Window`] shows on one [`Display`]: the window's rectangle
/// clipped to that display, in the display's own pixels from its top-left
/// corner.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Placement {
	/// The [`Display::id`] of the display.
	pub display: String,
	/// Left edge, in display pixels from the display's left edge.
	pub x: u32,
	/// Top edge, in display pixels from the display's top edge.
	pub y: u32,
	/// Width in display pixels.
	pub width: u32,
	/// Height in display pixels.
	pub height: u32,
}

/// An app that owns at least one window [`desktop`](super::desktop) lists.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct App {
	/// An identity that stays the same when the app restarts: the bundle
	/// identifier on macOS, or the executable's path for an app without one;
	/// the application user model id of a packaged app on Windows, or the
	/// executable's path; and the `WM_CLASS` class on X11.
	pub id: String,
	/// Human-readable name, e.g. "Safari".
	pub name: String,
}

impl App {
	/// The [`Source`] that captures every window of this app, or `None` where
	/// app capture is unsupported (everywhere but macOS). Capture a window
	/// instead there.
	pub fn source(&self) -> Option<Source> {
		cfg!(target_os = "macos").then(|| Source::App(self.id.clone()))
	}
}

/// An app's icon, from [`icon`](super::icon).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Icon {
	/// Width in pixels.
	pub width: u32,
	/// Height in pixels.
	pub height: u32,
	/// Row-major sRGB pixels, four bytes each (red, green, blue, alpha), with
	/// straight rather than premultiplied alpha and no row padding.
	pub rgba: Vec<u8>,
}

/// A rectangle in a desktop's global coordinate space: points on macOS, and
/// pixels on Windows and X11.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Bounds {
	pub x: f64,
	pub y: f64,
	pub width: f64,
	pub height: f64,
}

/// A display's place in the global coordinate space, for [`place`].
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(super) struct Screen<'a> {
	/// The display's [`Display::id`].
	pub id: &'a str,
	/// Where the display sits, in global coordinates.
	pub bounds: Bounds,
	/// How many of the display's pixels one global unit spans: its backing
	/// scale factor on macOS, and 1 where global coordinates are pixels.
	pub scale: f64,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
impl Screen<'_> {
	/// The display's size in its own pixels.
	pub fn pixels(&self) -> (u32, u32) {
		(
			pixels(self.bounds.width * self.scale),
			pixels(self.bounds.height * self.scale),
		)
	}
}

/// The part of `window` on each of `screens`, in that display's pixels.
///
/// Each edge rounds to the nearest display pixel and stays on the display, so
/// a window touching a display only along an edge, or by less than half a
/// pixel, is not on it.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(super) fn place(window: Bounds, screens: &[Screen<'_>]) -> Vec<Placement> {
	screens
		.iter()
		.filter_map(|screen| {
			let display = screen.bounds;
			let (width, height) = screen.pixels();
			let edge = |global: f64, origin: f64, limit: u32| {
				pixels(((global - origin) * screen.scale).clamp(0.0, f64::from(limit)))
			};
			let left = edge(window.x, display.x, width);
			let right = edge(window.x + window.width, display.x, width);
			let top = edge(window.y, display.y, height);
			let bottom = edge(window.y + window.height, display.y, height);
			(right > left && bottom > top).then(|| Placement {
				display: screen.id.to_string(),
				x: left,
				y: top,
				width: right - left,
				height: bottom - top,
			})
		})
		.collect()
}

/// A non-negative length rounded to whole pixels.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
fn pixels(value: f64) -> u32 {
	value.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

/// The apps that own `windows`, each listed once and in the order its first
/// window appears, named by `name`.
///
/// `name` is asked only for an app's first window, so a backend can resolve
/// names lazily.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(super) fn apps(windows: &[Window], mut name: impl FnMut(&Window) -> String) -> Vec<App> {
	let mut apps: Vec<App> = Vec::new();
	for window in windows {
		if !apps.iter().any(|app| app.id == window.app) {
			apps.push(App {
				id: window.app.clone(),
				name: name(window),
			});
		}
	}
	apps
}

/// Scale straight-alpha RGBA pixels to fit within `size` x `size`, keeping
/// their aspect, by averaging each output pixel's footprint (weighted by alpha,
/// so transparent pixels lend no color). An icon no larger than `size` is
/// scaled up the same way, by repeating pixels.
#[cfg(any(target_os = "linux", test))]
pub(super) fn fit(width: u32, height: u32, rgba: &[u8], size: u32) -> Icon {
	let size = size.max(1);
	let scale = f64::from(size) / f64::from(width.max(height).max(1));
	let out_width = pixels(f64::from(width) * scale).max(1);
	let out_height = pixels(f64::from(height) * scale).max(1);
	let mut out = Vec::with_capacity((out_width * out_height * 4) as usize);
	for oy in 0..out_height {
		let y0 = f64::from(oy) / scale;
		let y1 = (f64::from(oy + 1) / scale).min(f64::from(height));
		for ox in 0..out_width {
			let x0 = f64::from(ox) / scale;
			let x1 = (f64::from(ox + 1) / scale).min(f64::from(width));
			// Area-weighted sums over the source pixels this output pixel covers.
			let mut sum = [0.0f64; 4];
			let mut area = 0.0;
			let mut y = y0.floor();
			while y < y1 {
				let height_part = (y + 1.0).min(y1) - y.max(y0);
				let mut x = x0.floor();
				while x < x1 {
					let width_part = (x + 1.0).min(x1) - x.max(x0);
					let weight = width_part * height_part;
					let at = ((y as u32 * width + x as u32) * 4) as usize;
					let alpha = f64::from(rgba[at + 3]);
					for channel in 0..3 {
						sum[channel] += f64::from(rgba[at + channel]) * alpha * weight;
					}
					sum[3] += alpha * weight;
					area += weight;
					x += 1.0;
				}
				y += 1.0;
			}
			let alpha = sum[3];
			for channel in sum.iter().take(3) {
				let value = if alpha > 0.0 { channel / alpha } else { 0.0 };
				out.push(value.round().clamp(0.0, 255.0) as u8);
			}
			out.push((alpha / area.max(f64::EPSILON)).round().clamp(0.0, 255.0) as u8);
		}
	}
	Icon {
		width: out_width,
		height: out_height,
		rgba: out,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn bounds(x: f64, y: f64, width: f64, height: f64) -> Bounds {
		Bounds { x, y, width, height }
	}

	fn placement(display: &str, x: u32, y: u32, width: u32, height: u32) -> Placement {
		Placement {
			display: display.to_string(),
			x,
			y,
			width,
			height,
		}
	}

	#[test]
	fn a_window_spanning_mixed_density_displays_has_a_rectangle_on_each() {
		// A 2x laptop panel of 1512x982 points with a 1x monitor to its right.
		let screens = [
			Screen {
				id: "laptop",
				bounds: bounds(0.0, 0.0, 1512.0, 982.0),
				scale: 2.0,
			},
			Screen {
				id: "monitor",
				bounds: bounds(1512.0, -200.0, 1920.0, 1080.0),
				scale: 1.0,
			},
		];
		assert_eq!(screens[0].pixels(), (3024, 1964));
		let placed = place(bounds(1312.0, 100.0, 400.0, 300.0), &screens);
		assert_eq!(
			placed,
			[
				placement("laptop", 2624, 200, 400, 600),
				placement("monitor", 0, 300, 200, 300),
			]
		);
	}

	#[test]
	fn an_off_screen_window_has_no_placement() {
		let screens = [Screen {
			id: "main",
			bounds: bounds(0.0, 0.0, 1920.0, 1080.0),
			scale: 1.0,
		}];
		// Minimized windows on Windows sit at -32000.
		assert!(place(bounds(-32000.0, -32000.0, 160.0, 28.0), &screens).is_empty());
		// Touching an edge is not showing on it.
		assert!(place(bounds(1920.0, 0.0, 100.0, 100.0), &screens).is_empty());
		assert!(place(bounds(0.0, -100.0, 100.0, 100.0), &screens).is_empty());
	}

	#[test]
	fn a_window_larger_than_its_display_is_clipped_to_it() {
		let screens = [Screen {
			id: "main",
			bounds: bounds(-1920.0, 0.0, 1920.0, 1080.0),
			scale: 1.0,
		}];
		assert_eq!(
			place(bounds(-2000.0, -10.0, 5000.0, 2000.0), &screens),
			[placement("main", 0, 0, 1920, 1080)]
		);
	}

	#[test]
	fn fractional_points_round_to_display_pixels() {
		let screens = [Screen {
			id: "main",
			bounds: bounds(0.0, 0.0, 100.0, 100.0),
			scale: 1.5,
		}];
		// 10.3 * 1.5 = 15.45 -> 15, (10.3 + 20.2) * 1.5 = 45.75 -> 46.
		assert_eq!(
			place(bounds(10.3, 0.0, 20.2, 10.0), &screens),
			[placement("main", 15, 0, 31, 15)]
		);
		// Less than half a pixel on the display rounds away.
		assert!(place(bounds(99.9, 0.0, 10.0, 10.0), &screens).is_empty());
	}

	fn window(id: &str, app: &str) -> Window {
		Window {
			id: id.to_string(),
			title: String::new(),
			app: app.to_string(),
			width: 1,
			height: 1,
			minimized: false,
			placements: Vec::new(),
		}
	}

	#[test]
	fn apps_are_listed_once_in_order_of_their_first_window() {
		let windows = [window("1", "b"), window("2", "a"), window("3", "b")];
		let mut asked = Vec::new();
		let apps = apps(&windows, |window| {
			asked.push(window.id.clone());
			window.app.to_uppercase()
		});
		assert_eq!(
			apps,
			[
				App {
					id: "b".into(),
					name: "B".into()
				},
				App {
					id: "a".into(),
					name: "A".into()
				},
			]
		);
		assert_eq!(asked, ["1", "2"]);
	}

	#[test]
	fn fit_averages_by_alpha_and_keeps_aspect() {
		// 4x2: left half opaque red, right half transparent green.
		let mut rgba = Vec::new();
		for _ in 0..2 {
			for x in 0..4 {
				rgba.extend_from_slice(if x < 2 { &[255, 0, 0, 255] } else { &[0, 255, 0, 0] });
			}
		}
		let icon = fit(4, 2, &rgba, 2);
		assert_eq!((icon.width, icon.height), (2, 1));
		assert_eq!(icon.rgba, [255, 0, 0, 255, 0, 0, 0, 0]);
		// Averaging across the edge keeps red, at half the coverage.
		let icon = fit(4, 2, &rgba, 1);
		assert_eq!((icon.width, icon.height), (1, 1));
		assert_eq!(icon.rgba, [255, 0, 0, 128]);
		// Scaling up repeats pixels.
		let icon = fit(1, 1, &[1, 2, 3, 4], 3);
		assert_eq!((icon.width, icon.height), (3, 3));
		assert_eq!(icon.rgba, [1, 2, 3, 4].repeat(9));
	}
}
