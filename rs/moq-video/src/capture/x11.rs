//! Native X11 display and window capture.
//!
//! Wayland capture goes through the desktop portal because direct global
//! capture is intentionally forbidden there. An X11 session does expose stable
//! monitor and window ids, so this backend enumerates them with RandR and pulls
//! pixels through MIT-SHM, falling back to `GetImage` without local shared
//! memory. It is the only Linux backend for `Source::Display`, so a display
//! that X11 cannot reach is refused rather than handed to the portal.

use kio::clock::Instant;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::{
	AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, Drawable, EventMask, ImageFormat, ImageOrder, MapState,
	VisualClass, Window as XWindow,
};
use x11rb::rust_connection::RustConnection;

use super::channel::FrameChannel;
use super::list::{self, Bounds, Screen};
use super::pump::{self, Geometry};
use super::settle::{Settle, Settled};
use super::watch::{Pace, Publisher};
use super::{Config, Desktop, Display, Icon, Stream, Watch, Window};
use crate::frame::{I420, Surface};
use crate::{Error, Size};

mod cursor;

const DEFAULT_FRAMERATE: u32 = 30;

/// Whether a display selector belongs to X11. A desktop without Wayland also
/// selects X11 by default.
fn selected(selector: Option<&str>) -> bool {
	selects_x11(selector, std::env::var_os("WAYLAND_DISPLAY").is_some())
}

fn selects_x11(selector: Option<&str>, wayland: bool) -> bool {
	selector.is_some_and(|selector| selector.starts_with("x11:")) || !wayland
}

/// Refuse to list on a Wayland session, even with XWayland running: the
/// system picker owns windows and displays there, and XWayland's would pass
/// for the whole desktop.
pub(super) fn wayland_refused() -> Result<(), Error> {
	refuse(std::env::var_os("WAYLAND_DISPLAY").is_some())
}

fn refuse(wayland: bool) -> Result<(), Error> {
	if wayland {
		return Err(Error::Unsupported(
			"listing windows and displays on Wayland, where the system picker owns them; capture through Source::Portal"
				.to_string(),
		));
	}
	Ok(())
}

/// The atoms listing reads.
struct Atoms {
	client_list: u32,
	client_list_stacking: u32,
	name: u32,
	utf8: u32,
	icon: u32,
	wm_state: u32,
}

impl Atoms {
	fn intern(connection: &RustConnection) -> Result<Self, Error> {
		Ok(Self {
			client_list: intern(connection, b"_NET_CLIENT_LIST")?,
			client_list_stacking: intern(connection, b"_NET_CLIENT_LIST_STACKING")?,
			name: intern(connection, b"_NET_WM_NAME")?,
			utf8: intern(connection, b"UTF8_STRING")?,
			icon: intern(connection, b"_NET_WM_ICON")?,
			wm_state: intern(connection, b"WM_STATE")?,
		})
	}
}

/// List the displays, windows, and apps.
pub(super) fn desktop() -> Result<Desktop, Error> {
	let (connection, screen) = connect()?;
	let root = connection.setup().roots[screen].root;
	let atoms = Atoms::intern(&connection)?;
	Ok(list(&connection, root, &atoms)?.0)
}

/// One listing, with every client window it looked at, listed or not.
fn list(connection: &RustConnection, root: XWindow, atoms: &Atoms) -> Result<(Desktop, Clients), Error> {
	let monitors = monitors(connection, root)?;
	let ids: Vec<String> = monitors.iter().map(Monitor::id).collect();
	let screens: Vec<Screen<'_>> = monitors
		.iter()
		.zip(&ids)
		.map(|(monitor, id)| Screen {
			id,
			bounds: Bounds {
				x: f64::from(monitor.x),
				y: f64::from(monitor.y),
				width: f64::from(monitor.width),
				height: f64::from(monitor.height),
			},
			scale: 1.0,
		})
		.collect();
	let clients = clients(connection, root, atoms)?;
	let mut windows = Vec::new();
	for &id in &clients.windows {
		if let Some(window) = window(connection, root, atoms, id, &screens)? {
			windows.push(window);
		}
	}
	let apps = list::apps(&windows, |window| window.app.clone());
	let displays = monitors
		.iter()
		.zip(ids)
		.map(|(monitor, id)| Display {
			id,
			name: monitor.name.clone(),
			width: monitor.width,
			height: monitor.height,
		})
		.collect();
	Ok((
		Desktop {
			display_error: None,
			displays,
			windows,
			apps,
		},
		clients,
	))
}

/// The [`Window`] a client lists as, or `None` for one a picker should not
/// offer: unmapped (minimized, or on another workspace), untitled, classless,
/// empty, or gone.
fn window(
	connection: &RustConnection,
	root: XWindow,
	atoms: &Atoms,
	id: XWindow,
	screens: &[Screen<'_>],
) -> Result<Option<Window>, Error> {
	// A window can go between listing and asking; that is not a failure.
	match connection.get_window_attributes(id).map_err(codec)?.reply() {
		Ok(attributes) if attributes.map_state == MapState::VIEWABLE => {}
		_ => return Ok(None),
	}
	let geometry = match connection.get_geometry(id).map_err(codec)?.reply() {
		Ok(geometry) if geometry.width > 1 && geometry.height > 1 => geometry,
		_ => return Ok(None),
	};
	let Ok(origin) = connection.translate_coordinates(id, root, 0, 0).map_err(codec)?.reply() else {
		return Ok(None);
	};
	let title = title(connection, atoms, id).unwrap_or_default();
	let app = class(connection, id).unwrap_or_default();
	if title.is_empty() || app.is_empty() {
		return Ok(None);
	}
	let bounds = Bounds {
		x: f64::from(origin.dst_x),
		y: f64::from(origin.dst_y),
		width: f64::from(geometry.width),
		height: f64::from(geometry.height),
	};
	Ok(Some(Window {
		id: format!("x11:{id}"),
		title,
		app,
		width: geometry.width.into(),
		height: geometry.height.into(),
		minimized: false,
		placements: list::place(bounds, screens),
	}))
}

fn title(connection: &RustConnection, atoms: &Atoms, window: XWindow) -> Option<String> {
	property(connection, window, atoms.name, atoms.utf8)
		.filter(|title| !title.is_empty())
		.or_else(|| property(connection, window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
}

/// A window's `WM_CLASS` class, the app identity on X11.
fn class(connection: &RustConnection, window: XWindow) -> Option<String> {
	property(connection, window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into()).map(|value| wm_class(&value))
}

/// The most 32-bit units of `_NET_WM_ICON` read: 16 MiB, room for every size
/// up to 1024 pixels square, so a window cannot make listing read without bound.
const ICON_UNITS: u32 = 4 << 20;

/// The icon an open window of the app sets, scaled to fit `size`.
pub(super) fn icon(app: &str, size: u32) -> Result<Option<Icon>, Error> {
	let (connection, screen) = connect()?;
	let root = connection.setup().roots[screen].root;
	let atoms = Atoms::intern(&connection)?;
	let mut open = false;
	for window in clients(&connection, root, &atoms)?.windows {
		if class(&connection, window).as_deref() != Some(app) {
			continue;
		}
		open = true;
		let Ok(reply) = connection
			.get_property(false, window, atoms.icon, AtomEnum::CARDINAL, 0, ICON_UNITS)
			.map_err(codec)?
			.reply()
		else {
			continue;
		};
		let Some(data) = reply.value32() else { continue };
		let data: Vec<u32> = data.collect();
		if let Some((width, height, argb)) = best_icon(&data, size) {
			let rgba: Vec<u8> = argb
				.iter()
				.flat_map(|pixel| {
					let [alpha, red, green, blue] = pixel.to_be_bytes();
					[red, green, blue, alpha]
				})
				.collect();
			return Ok(Some(list::fit(width, height, &rgba, size)));
		}
	}
	if open {
		Ok(None)
	} else {
		Err(Error::SourceUnavailable(format!("no open window of app {app:?}")))
	}
}

/// The image among `_NET_WM_ICON`'s to scale to `size`: the smallest at
/// least that large, else the largest. Each is a width, a height, and that
/// many non-premultiplied ARGB pixels; a malformed one ends the list.
fn best_icon(data: &[u32], size: u32) -> Option<(u32, u32, &[u32])> {
	let mut images = Vec::new();
	let mut rest = data;
	while let [width, height, tail @ ..] = rest {
		let Some(count) = (*width as usize).checked_mul(*height as usize) else {
			break;
		};
		if count == 0 || count > tail.len() {
			break;
		}
		images.push((*width, *height, &tail[..count]));
		rest = &tail[count..];
	}
	let side = |image: &(u32, u32, &[u32])| image.0.max(image.1);
	let larger = images
		.iter()
		.filter(|image| side(image) >= size)
		.min_by_key(|image| side(image));
	larger
		.or_else(|| images.iter().max_by_key(|image| side(image)))
		.copied()
}

/// Follow the desktop.
pub(super) async fn watch() -> Result<Watch<Desktop>, Error> {
	let (connection, screen) = super::blocking(connect).await?;
	// SAFETY: the connection's socket stays open while it is borrowed here.
	let server = unsafe { BorrowedFd::borrow_raw(connection.stream().as_raw_fd()) }
		.try_clone_to_owned()
		.map_err(codec)?;
	let publisher = Arc::new(Publisher::new());
	let (stop, stopped) = UnixStream::pair().map_err(codec)?;
	let thread = std::thread::Builder::new()
		.name("moq-x11-desktop".into())
		.spawn({
			let publisher = publisher.clone();
			move || {
				if let Err(error) = follow(&publisher, &stopped, connection, screen) {
					publisher.fail(error);
				}
			}
		})
		.map_err(codec)?;
	let follower = Follower {
		stop: Some(stop),
		server,
		thread: Some(thread),
	};
	Watch::new(&publisher, Box::new(follower)).started().await
}

/// The desktop watch's thread, stopped by closing its end of a socket pair and
/// joined on drop.
struct Follower {
	stop: Option<UnixStream>,
	/// The thread's connection to the X server, shut down on drop so a reply
	/// that never comes ends the thread too.
	server: OwnedFd,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Follower {
	fn drop(&mut self) {
		drop(self.stop.take());
		// SAFETY: `server` is a socket this owns; shutting it down ends any
		// wait on it, including one in the thread, which reads it as gone.
		unsafe { libc::shutdown(self.server.as_raw_fd(), libc::SHUT_RDWR) };
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Run the desktop watch until `stop` closes: hear the client list, each
/// client's title and geometry, and RandR's monitors change, and list again
/// after each change, paced.
fn follow(
	publisher: &Publisher<Desktop>,
	stop: &UnixStream,
	connection: RustConnection,
	screen: usize,
) -> Result<(), Error> {
	let root = connection.setup().roots[screen].root;
	let atoms = Atoms::intern(&connection)?;
	// The root reports its client list and, without a window manager, its
	// children; with one, their frames moving, appearing, and going.
	connection
		.change_window_attributes(
			root,
			&ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
		)
		.map_err(source)?
		.check()
		.map_err(source)?;
	select_randr(&connection, root)?;
	// The events selected on each client and container, so a retitle is
	// heard even for a window not yet listed.
	let mut selected: std::collections::HashMap<XWindow, u32> = std::collections::HashMap::new();
	let mut pace = Pace::default();
	pace.changed();
	loop {
		while let Some(event) = connection.poll_for_event().map_err(gone)? {
			if let Event::DestroyNotify(destroyed) = &event {
				// The server may hand the id to a new window, which needs selecting.
				selected.remove(&destroyed.window);
			}
			if relevant(&event, &atoms) {
				pace.changed();
			}
		}
		if pace.due(Instant::now()) {
			let (desktop, clients) = list(&connection, root, &atoms)?;
			selected.retain(|window, _| clients.windows.contains(window) || clients.containers.contains(window));
			let client = EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
			// A container also reports the children mapped and unmapped in it.
			let container = client | EventMask::SUBSTRUCTURE_NOTIFY;
			let wanted = (clients.windows.iter().map(|&window| (window, client)))
				.chain(clients.containers.iter().map(|&window| (window, container)));
			for (window, mask) in wanted {
				let had = selected.get(&window).copied().unwrap_or(0);
				let mask = had | u32::from(mask);
				if mask == had {
					continue;
				}
				selected.insert(window, mask);
				// Unchecked: a window gone by now reports an error event, ignored.
				connection
					.change_window_attributes(
						window,
						&ChangeWindowAttributesAux::new().event_mask(EventMask::from(mask)),
					)
					.map_err(gone)?;
				// A change between reading the window and selecting its events
				// went unheard, so list once more.
				pace.changed();
			}
			connection.flush().map_err(gone)?;
			publisher.publish(desktop);
			// Listing may have read events off the socket; take them first.
			continue;
		}
		let timeout = pace.timeout(Instant::now()).map_or(-1, |wait| {
			// Round up, so a wait never ends just short of the deadline.
			i32::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
		});
		let mut fds = [
			libc::pollfd {
				fd: connection.stream().as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			},
			libc::pollfd {
				fd: stop.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			},
		];
		// SAFETY: `fds` holds as many entries as it says, and outlives the call.
		if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() != std::io::ErrorKind::Interrupted {
				return Err(codec(error));
			}
		}
		if fds[1].revents != 0 {
			return Ok(());
		}
	}
}

/// Whether an event can change the listing. A property other than the client
/// list, a title, a class, or `WM_STATE` (such as `_NET_WM_USER_TIME`, which
/// changes on every keypress) cannot.
fn relevant(event: &Event, atoms: &Atoms) -> bool {
	match event {
		Event::PropertyNotify(event) => {
			let atom = event.atom;
			[
				atoms.client_list,
				atoms.client_list_stacking,
				atoms.name,
				atoms.wm_state,
			]
			.contains(&atom)
				|| atom == u32::from(AtomEnum::WM_NAME)
				|| atom == u32::from(AtomEnum::WM_CLASS)
		}
		Event::MapNotify(_)
		| Event::UnmapNotify(_)
		| Event::DestroyNotify(_)
		| Event::ConfigureNotify(_)
		| Event::ReparentNotify(_)
		| Event::RandrScreenChangeNotify(_)
		| Event::RandrNotify(_) => true,
		_ => false,
	}
}

fn gone(error: impl std::fmt::Display) -> Error {
	Error::SourceUnavailable(format!("the X server went away: {error}"))
}

pub(super) async fn open_display(config: &Config, selector: Option<&str>) -> Result<Stream, Error> {
	if !selected(selector) {
		let display = selector.map_or("the main display".to_string(), |selector| {
			format!("display {selector:?}")
		});
		return Err(Error::Unsupported(format!(
			"{display} on Wayland; only XWayland `x11:` displays are capturable by id, and the system portal picker chooses Wayland screens"
		)));
	}
	// A display is named by its RandR monitor, which keeps its name whatever
	// else is plugged in.
	let name = selector.map(|selector| selector.strip_prefix("x11:").unwrap_or(selector).to_string());
	open(config, Target::Display(name)).await
}

pub(super) async fn open_window(config: &Config, selector: &str) -> Result<Stream, Error> {
	if !selected(Some(selector)) {
		return Err(Error::Unsupported("window capture on Wayland".to_string()));
	}
	let id = parse_selector(selector, "x11:")?;
	open(config, Target::Window(id)).await
}

async fn open(config: &Config, target: Target) -> Result<Stream, Error> {
	let separate = config.cursor == super::Cursor::Separate;
	let config = config.clone();
	let chan = FrameChannel::new();
	let ((geometry, region), guard) = pump::spawn(
		chan.clone(),
		move || {
			let capture = Capture::open(&config, target)?;
			let geometry = Geometry {
				width: capture.output.width,
				height: capture.output.height,
				framerate: Some(capture.framerate),
				label: capture.name.clone(),
			};
			let region = cursor::Region {
				window: capture.drawable,
				x: capture.x,
				y: capture.y,
				native: Size::new(capture.width, capture.height),
				output: Size::new(capture.output.width, capture.output.height),
			};
			Ok((capture, (geometry, region)))
		},
		Capture::read,
	)
	.await?;

	let stream = Stream::new(
		chan,
		geometry.width,
		geometry.height,
		geometry.framerate,
		geometry.label,
		None,
		Box::new(guard),
	);
	if !separate {
		return Ok(stream);
	}
	stream.sample_cursor(move || cursor::follow(region)).await
}

#[derive(Clone)]
enum Target {
	/// A monitor by name, or the primary one.
	Display(Option<String>),
	Window(usize),
}

struct Capture {
	connection: Arc<RustConnection>,
	drawable: Drawable,
	x: i16,
	y: i16,
	width: u32,
	height: u32,
	/// The size frames go out at: the size asked for, or the source's.
	output: Size,
	format: PixelFormat,
	shm: Option<SharedMemory>,
	rgb: Vec<u8>,
	observed: Observed,
	framerate: crate::FrameRate,
	interval: Duration,
	next: Instant,
	name: String,
	root: XWindow,
	cursor: bool,
	display: Option<DisplayTarget>,
	settle: Settle<Observed>,
	/// Whether the window was unmapped on the previous read, so the hold is
	/// logged when it starts and ends rather than once per frame.
	unmapped: bool,
}

/// What the backend watches for a change: window size or destruction, or
/// whether the selected monitor is still the one the stream opened with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
	Size(u32, u32),
	Monitor(bool),
	Destroyed,
}

impl Capture {
	fn open(config: &Config, target: Target) -> Result<Self, Error> {
		let (connection, screen_index) = connect()?;
		let connection = Arc::new(connection);
		let (root, root_depth, root_visual) = {
			let screen = &connection.setup().roots[screen_index];
			(screen.root, screen.root_depth, screen.root_visual)
		};
		let (drawable, x, y, width, height, depth, visual, name, display) = match target {
			Target::Display(selector) => {
				watch_display(&connection, root)?;
				let monitors = monitors(&connection, root)?;
				let index = select_monitor(&monitors, selector.as_deref()).ok_or_else(|| match &selector {
					Some(name) => {
						let found: Vec<_> = monitors.iter().map(|monitor| monitor.name.as_str()).collect();
						Error::SourceUnavailable(format!("no X11 display {name:?} (found: {})", found.join(", ")))
					}
					None => Error::SourceUnavailable("no X11 displays".to_string()),
				})?;
				let monitor = &monitors[index];
				(
					root,
					monitor.x,
					monitor.y,
					monitor.width,
					monitor.height,
					root_depth,
					root_visual,
					monitor.id(),
					Some(DisplayTarget {
						selector,
						monitor: monitor.clone(),
					}),
				)
			}
			Target::Window(id) => {
				let drawable =
					u32::try_from(id).map_err(|_| Error::SourceUnavailable(format!("invalid X11 window id {id}")))?;
				// An id is not an identity: X clients allocate window ids out of their
				// own range and reuse freed ones, so a destroyed window can be replaced
				// by one wearing the same id, which then answers `get_geometry` as if
				// nothing happened. StructureNotify is what pins capture to the window
				// the user picked, since DestroyNotify arrives whatever becomes of the
				// id afterwards. Event masks are per-client, so the window's owner sees
				// nothing. Subscribe before reading the window back, so everything
				// below describes a window we are already watching.
				connection
					.change_window_attributes(
						drawable,
						&ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
					)
					.map_err(source)?
					.check()
					.map_err(source)?;
				let attributes = connection
					.get_window_attributes(drawable)
					.map_err(source)?
					.reply()
					.map_err(source)?;
				let geometry = connection
					.get_geometry(drawable)
					.map_err(source)?
					.reply()
					.map_err(source)?;
				(
					drawable,
					0,
					0,
					geometry.width.into(),
					geometry.height.into(),
					geometry.depth,
					attributes.visual,
					format!("x11:{id}"),
					None,
				)
			}
		};
		let width = width & !1;
		let height = height & !1;
		if width == 0 || height == 0 {
			return Err(Error::SourceUnavailable(format!("{name} has no capturable area")));
		}
		let output = picture(config, Size::new(width, height));
		let format = PixelFormat::new(connection.setup(), depth, visual)?;
		let shm = SharedMemory::open(connection.clone(), format.required_len(width, height)?)?;
		tracing::debug!(source = %name, shared_memory = shm.is_some(), "X11 capture opened");
		let framerate = config.framerate.unwrap_or(crate::FrameRate::integer(DEFAULT_FRAMERATE));
		let interval = Duration::from_secs_f64(1.0 / framerate.as_f64());
		let cursor = config.cursor.drawn()
			&& connection
				.xfixes_query_version(5, 0)
				.ok()
				.and_then(|cookie| cookie.reply().ok())
				.is_some();
		let opened = if display.is_some() {
			Observed::Monitor(true)
		} else {
			Observed::Size(width, height)
		};
		Ok(Self {
			connection,
			drawable,
			x,
			y,
			width,
			height,
			output,
			format,
			shm,
			rgb: Vec::new(),
			observed: opened,
			framerate,
			interval,
			next: Instant::now(),
			name,
			root,
			cursor,
			display,
			settle: Settle::new(opened),
			unmapped: false,
		})
	}

	fn read(&mut self) -> Result<pump::Read, Error> {
		let now = Instant::now();
		if self.next > now {
			std::thread::park_timeout(self.next - now);
			if self.next > Instant::now() {
				return Ok(pump::Read::Idle);
			}
		}
		self.next = Instant::now().saturating_add(self.interval);
		// The encoder's geometry is fixed at open, so a settled change ends the
		// stream and the caller reopens against the new size.
		match self.settled()? {
			Settled::Open => {}
			Settled::Waiting => return Ok(pump::Read::Idle),
			Settled::Changed => return Ok(pump::Read::Done),
		}

		let width = u16::try_from(self.width).map_err(|_| Error::codec(anyhow::anyhow!("X11 width is too large")))?;
		let height =
			u16::try_from(self.height).map_err(|_| Error::codec(anyhow::anyhow!("X11 height is too large")))?;
		if let Err(error) = self.capture_image(width, height) {
			// A resize can land after the state check but before the image request.
			// The reply has queued the preceding events; only a confirmed source
			// change can turn a failed read into a hold or an orderly close.
			return match self.settled() {
				Ok(Settled::Waiting) => Ok(pump::Read::Idle),
				Ok(Settled::Changed) => Ok(pump::Read::Done),
				_ => Err(error),
			};
		}
		if self.cursor
			&& let Some(cursor) = self
				.connection
				.xfixes_get_cursor_image()
				.ok()
				.and_then(|cookie| cookie.reply().ok())
		{
			let (x, y) = self.origin()?;
			blend_cursor(&mut self.rgb, self.width, self.height, x, y, &cursor);
		}
		let frame = I420::from_rgb(
			&self.rgb,
			self.width * 3,
			Size::new(self.width, self.height),
			crate::Color::infer(self.output),
		)?;
		let frame = if frame.size() == self.output {
			frame
		} else {
			frame.resize(self.output)?
		};
		Ok(pump::Read::Frame(Surface::I420(frame)))
	}

	fn capture_image(&mut self, width: u16, height: u16) -> Result<(), Error> {
		if let Some(shm) = &mut self.shm {
			let reply = self
				.connection
				.shm_get_image(
					self.drawable,
					self.x,
					self.y,
					width,
					height,
					u32::MAX,
					u8::from(ImageFormat::Z_PIXMAP),
					shm.segment,
					0,
				)
				.map_err(source)?
				.reply()
				.map_err(source)?;
			if reply.size as usize != shm.len {
				return Err(codec("unexpected XShm image size"));
			}
			// The reply fences the server's write. No further SHM request is sent
			// until conversion finishes, and no slice escapes this capture read.
			let data = unsafe { std::slice::from_raw_parts(shm.ptr.as_ptr(), shm.len) };
			self.format.rgb(data, self.width, self.height, &mut self.rgb)
		} else {
			let image = self
				.connection
				.get_image(
					ImageFormat::Z_PIXMAP,
					self.drawable,
					self.x,
					self.y,
					width,
					height,
					u32::MAX,
				)
				.map_err(source)?
				.reply()
				.map_err(source)?;
			self.format.rgb(&image.data, self.width, self.height, &mut self.rgb)
		}
	}

	/// Whether the frame that is due now can be captured, and if not, whether the
	/// source is coming back. Checked before each frame, and again when a read
	/// fails, so a resize or a minimize landing between those two round trips is
	/// absorbed rather than reported as a dead source.
	fn settled(&mut self) -> Result<Settled, Error> {
		// An unmapped window (minimized, or on a workspace that isn't showing) has
		// nothing to copy and GetImage on it fails outright. Hold the capture
		// rather than ending it, so the broadcast resumes when the window returns.
		let hidden = self.hidden()?;
		let current = self.observe()?;
		if current == Observed::Destroyed {
			tracing::info!(source = %self.name, reason = "window destroyed", "X11 source changed; ending capture");
			return Ok(Settled::Changed);
		}
		if hidden {
			if !self.unmapped {
				self.unmapped = true;
				tracing::info!(source = %self.name, "X11 window unmapped; holding capture");
			}
			return Ok(Settled::Waiting);
		}
		if self.unmapped {
			self.unmapped = false;
			tracing::info!(source = %self.name, "X11 window mapped; resuming capture");
		}

		let settled = self.settle.observe(&current, Instant::now());
		if settled == Settled::Changed {
			let reason = match current {
				Observed::Size(width, height) => {
					format!("resized from {}x{} to {width}x{height}", self.width, self.height)
				}
				Observed::Monitor(_) => "monitor layout changed".to_string(),
				Observed::Destroyed => unreachable!("handled above"),
			};
			tracing::info!(source = %self.name, %reason, "X11 source changed; ending capture");
		}
		Ok(settled)
	}

	/// Whether a captured window is currently unmapped. A display target draws
	/// from the root window, which is always mapped. Query attributes rather
	/// than trusting MapNotify: an ancestor may become unmapped without a
	/// notification on the captured child. Its reply also fences queued events.
	fn hidden(&self) -> Result<bool, Error> {
		if self.display.is_some() {
			return Ok(false);
		}
		let attributes = self
			.connection
			.get_window_attributes(self.drawable)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		Ok(attributes.map_state != MapState::VIEWABLE)
	}

	/// Drain every frame, but re-query monitors only after a layout event.
	fn observe(&mut self) -> Result<Observed, Error> {
		let mut layout_changed = false;
		while let Some(event) = self.connection.poll_for_event().map_err(source)? {
			layout_changed |= self.observed.event(&event, self.drawable);
		}
		if layout_changed && let Some(display) = &self.display {
			self.observed = Observed::Monitor(display.matches(&monitors(&self.connection, self.root)?));
		}
		Ok(self.observed)
	}

	fn origin(&self) -> Result<(i32, i32), Error> {
		if self.drawable == self.root {
			return Ok((self.x.into(), self.y.into()));
		}
		let translated = self
			.connection
			.translate_coordinates(self.drawable, self.root, self.x, self.y)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		Ok((translated.dst_x.into(), translated.dst_y.into()))
	}
}

/// The server owns the fd-backed segment; dropping capture detaches it and
/// unmaps our view even when opening or conversion fails.
struct SharedMemory {
	connection: Arc<RustConnection>,
	segment: shm::Seg,
	ptr: NonNull<u8>,
	len: usize,
}

impl SharedMemory {
	fn open(connection: Arc<RustConnection>, len: usize) -> Result<Option<Self>, Error> {
		// DISPLAY's spelling is not a transport check (localhost may be SSH
		// forwarding). FD segments work only across a Unix-domain connection.
		let mut domain: libc::c_int = 0;
		let mut size = std::mem::size_of_val(&domain) as libc::socklen_t;
		// SAFETY: both output pointers name live, correctly sized integers.
		let status = unsafe {
			libc::getsockopt(
				connection.stream().as_raw_fd(),
				libc::SOL_SOCKET,
				libc::SO_DOMAIN,
				(&mut domain as *mut libc::c_int).cast(),
				&mut size,
			)
		};
		if status != 0 {
			return Err(codec(std::io::Error::last_os_error()));
		}
		if domain != libc::AF_UNIX
			|| connection
				.extension_information(shm::X11_EXTENSION_NAME)
				.map_err(source)?
				.is_none()
		{
			return Ok(None);
		}
		let version = connection
			.shm_query_version()
			.map_err(source)?
			.reply()
			.map_err(source)?;
		if (version.major_version, version.minor_version) < (1, 2) {
			return Ok(None);
		}
		let size = u32::try_from(len).map_err(|_| codec("XShm frame is too large"))?;
		let segment = connection.generate_id().map_err(source)?;
		let reply = connection
			.shm_create_segment(segment, size, false)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		// SAFETY: the server returned an owned fd for this size. The mapping is
		// read only here; shm_get_image writes through the server's mapping.
		let mapped = unsafe {
			libc::mmap(
				std::ptr::null_mut(),
				len,
				libc::PROT_READ,
				libc::MAP_SHARED,
				reply.shm_fd.as_raw_fd(),
				0,
			)
		};
		if mapped == libc::MAP_FAILED {
			let error = std::io::Error::last_os_error();
			let _ = connection.shm_detach(segment);
			let _ = connection.flush();
			return Err(codec(error));
		}
		let Some(ptr) = NonNull::new(mapped.cast::<u8>()) else {
			// SAFETY: even address zero is a successful mapping, but Rust slices
			// cannot represent it. Release both sides before refusing capture.
			unsafe {
				libc::munmap(mapped, len);
			}
			let _ = connection.shm_detach(segment);
			let _ = connection.flush();
			return Err(codec("XShm mapped a null address"));
		};
		Ok(Some(Self {
			connection,
			segment,
			ptr,
			len,
		}))
	}
}

impl Drop for SharedMemory {
	fn drop(&mut self) {
		// All reads wait for their reply, so no server write is outstanding.
		let _ = self.connection.shm_detach(self.segment);
		let _ = self.connection.flush();
		// SAFETY: this object uniquely owns the mapping returned by mmap.
		unsafe {
			libc::munmap(self.ptr.as_ptr().cast(), self.len);
		}
	}
}

struct DisplayTarget {
	selector: Option<String>,
	monitor: Monitor,
}

impl DisplayTarget {
	/// Whether the selector still picks a monitor where the opened one was. A
	/// monitor named outright keeps its name when others come and go, but the
	/// primary may become another monitor.
	fn matches(&self, monitors: &[Monitor]) -> bool {
		select_monitor(monitors, self.selector.as_deref())
			.and_then(|index| monitors.get(index))
			.is_some_and(|monitor| self.monitor.same_region(monitor))
	}
}

#[derive(Clone)]
struct Monitor {
	x: i16,
	y: i16,
	width: u32,
	height: u32,
	name: String,
	primary: bool,
}

impl Monitor {
	/// The [`Display::id`]: RandR names each monitor after its output, such as
	/// `DP-1`, unique on the screen.
	fn id(&self) -> String {
		format!("x11:{}", self.name)
	}

	fn same_region(&self, other: &Self) -> bool {
		(self.x, self.y, self.width, self.height, &self.name)
			== (other.x, other.y, other.width, other.height, &other.name)
	}
}

fn monitors(connection: &RustConnection, root: XWindow) -> Result<Vec<Monitor>, Error> {
	let reply = connection.randr_get_monitors(root, true).map_err(codec)?.reply();
	if let Ok(reply) = reply {
		let mut result = Vec::new();
		for monitor in reply.monitors {
			let name = connection
				.get_atom_name(monitor.name)
				.map_err(codec)?
				.reply()
				.map_err(codec)
				.map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
				.unwrap_or_else(|_| format!("Monitor {}", result.len() + 1));
			result.push(Monitor {
				x: monitor.x,
				y: monitor.y,
				width: monitor.width.into(),
				height: monitor.height.into(),
				name,
				primary: monitor.primary,
			});
		}
		if !result.is_empty() {
			result.sort_by_key(|monitor| !monitor.primary);
			return Ok(result);
		}
	}

	let geometry = connection.get_geometry(root).map_err(codec)?.reply().map_err(codec)?;
	Ok(vec![Monitor {
		x: 0,
		y: 0,
		width: geometry.width.into(),
		height: geometry.height.into(),
		// What Xvfb's RandR names its one output.
		name: "screen".to_string(),
		primary: true,
	}])
}

/// The monitor `name` names, or with no name the primary one, else the first.
fn select_monitor(monitors: &[Monitor], name: Option<&str>) -> Option<usize> {
	match name {
		Some(name) => monitors.iter().position(|monitor| monitor.name == name),
		None => monitors
			.iter()
			.position(|monitor| monitor.primary)
			.or_else(|| (!monitors.is_empty()).then_some(0)),
	}
}

/// The size a capture of a `native`-sized source sends: the size asked for,
/// where a missing side follows the source's aspect, rounded to even.
fn picture(config: &Config, native: Size) -> Size {
	super::channel::preview_size(native, config.width, config.height)
}

impl Observed {
	/// Update window state, or mark the monitor snapshot dirty. Destruction is
	/// terminal even if the server reuses the XID before the next capture read.
	fn event(&mut self, event: &Event, drawable: Drawable) -> bool {
		if *self == Self::Destroyed {
			return false;
		}
		match event {
			Event::DestroyNotify(event) if event.window == drawable => *self = Self::Destroyed,
			Event::ConfigureNotify(event) if event.window == drawable => {
				if matches!(self, Self::Monitor(_)) {
					return true;
				}
				*self = Self::Size(u32::from(event.width) & !1, u32::from(event.height) & !1);
			}
			Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
				return matches!(self, Self::Monitor(_));
			}
			_ => {}
		}
		false
	}
}

fn watch_display(connection: &RustConnection, root: XWindow) -> Result<(), Error> {
	// Also watch the root for servers without RandR. Subscribe before reading
	// the initial geometry, so a change during open cannot go unnoticed.
	connection
		.change_window_attributes(
			root,
			&ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
		)
		.map_err(source)?
		.check()
		.map_err(source)?;
	select_randr(connection, root)
}

/// Hear RandR's monitor changes on `root`, where the server has RandR.
fn select_randr(connection: &RustConnection, root: XWindow) -> Result<(), Error> {
	if connection
		.extension_information(randr::X11_EXTENSION_NAME)
		.map_err(source)?
		.is_some()
	{
		let version = connection
			.randr_query_version(1, 5)
			.map_err(source)?
			.reply()
			.map_err(source)?;
		let mut mask = randr::NotifyMask::SCREEN_CHANGE;
		if (version.major_version, version.minor_version) >= (1, 2) {
			mask |= randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE;
		}
		if (version.major_version, version.minor_version) >= (1, 4) {
			mask |= randr::NotifyMask::RESOURCE_CHANGE;
		}
		connection
			.randr_select_input(root, mask)
			.map_err(source)?
			.check()
			.map_err(source)?;
	}
	Ok(())
}

/// The client windows, and the windows looked inside to find them.
#[derive(Default)]
struct Clients {
	/// Front to back.
	windows: Vec<XWindow>,
	/// Without the window manager's client lists: each window looked inside,
	/// such as a frame, whose new children and `WM_STATE` the watch hears of.
	containers: Vec<XWindow>,
}

/// The client windows, front to back: the window manager's stacking list
/// reversed, else its client list, else the clients the root's children hold,
/// top first.
fn clients(connection: &RustConnection, root: XWindow, atoms: &Atoms) -> Result<Clients, Error> {
	let read = |atom| -> Result<Vec<XWindow>, Error> {
		Ok(connection
			.get_property(false, root, atom, AtomEnum::WINDOW, 0, u32::MAX)
			.map_err(codec)?
			.reply()
			.map_err(codec)?
			.value32()
			.map(|windows| windows.collect())
			.unwrap_or_default())
	};
	let mut stacking = read(atoms.client_list_stacking)?;
	if !stacking.is_empty() {
		stacking.reverse();
		return Ok(Clients {
			windows: stacking,
			containers: Vec::new(),
		});
	}
	let windows = read(atoms.client_list)?;
	if !windows.is_empty() {
		return Ok(Clients {
			windows,
			containers: Vec::new(),
		});
	}
	let mut children = connection
		.query_tree(root)
		.map_err(codec)?
		.reply()
		.map_err(codec)?
		.children;
	children.reverse();
	let mut clients = Clients::default();
	for child in children {
		held(connection, atoms, child, &mut clients)?;
	}
	Ok(clients)
}

/// Add the clients a top-level window holds, front to back: each window at or
/// beneath it with `WM_STATE`, which a window manager sets on each client it
/// manages, without looking inside a client. A window manager without the
/// client lists frames each client in a window of its own, and may hold
/// several frames in a virtual root. Holding none, as under no window
/// manager, it is its own client.
fn held(connection: &RustConnection, atoms: &Atoms, window: XWindow, clients: &mut Clients) -> Result<(), Error> {
	// A window can go while this looks; it then holds nothing.
	let managed = |window| -> Result<bool, Error> {
		Ok(connection
			.get_property(false, window, atoms.wm_state, AtomEnum::ANY, 0, 0)
			.map_err(codec)?
			.reply()
			.is_ok_and(|reply| reply.type_ != u32::from(AtomEnum::NONE)))
	};
	let found = clients.windows.len();
	let mut pending = vec![window];
	while let Some(next) = pending.pop() {
		if managed(next)? {
			clients.windows.push(next);
			continue;
		}
		clients.containers.push(next);
		let Ok(tree) = connection.query_tree(next).map_err(codec)?.reply() else {
			continue;
		};
		// Children come bottom first, and the stack hands back the last first.
		pending.extend(tree.children);
	}
	if clients.windows.len() == found {
		clients.windows.push(window);
	}
	Ok(())
}

fn blend_cursor(rgb: &mut [u8], width: u32, height: u32, origin_x: i32, origin_y: i32, cursor: &GetCursorImageReply) {
	let cursor_x = i32::from(cursor.x) - i32::from(cursor.xhot);
	let cursor_y = i32::from(cursor.y) - i32::from(cursor.yhot);
	for (index, pixel) in cursor.cursor_image.iter().copied().enumerate() {
		let x = cursor_x + (index % usize::from(cursor.width)) as i32 - origin_x;
		let y = cursor_y + (index / usize::from(cursor.width)) as i32 - origin_y;
		if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
			continue;
		}
		let alpha = (pixel >> 24) as u8;
		if alpha == 0 {
			continue;
		}
		let offset = (y as usize * width as usize + x as usize) * 3;
		let source = [
			((pixel >> 16) & 0xff) as u8,
			((pixel >> 8) & 0xff) as u8,
			(pixel & 0xff) as u8,
		];
		for (target, source) in rgb[offset..offset + 3].iter_mut().zip(source) {
			*target = source.saturating_add(blend_background(*target, alpha));
		}
	}
}

fn blend_background(value: u8, alpha: u8) -> u8 {
	((u16::from(value) * u16::from(255 - alpha) + 127) / 255) as u8
}

struct PixelFormat {
	byte_order: ImageOrder,
	bits_per_pixel: u8,
	scanline_pad: u8,
	red_mask: u32,
	green_mask: u32,
	blue_mask: u32,
}

impl PixelFormat {
	fn new(setup: &x11rb::protocol::xproto::Setup, depth: u8, visual_id: u32) -> Result<Self, Error> {
		let visual = setup
			.roots
			.iter()
			.flat_map(|screen| &screen.allowed_depths)
			.flat_map(|depth| &depth.visuals)
			.find(|visual| visual.visual_id == visual_id)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("X11 root visual is missing")))?;
		if visual.class != VisualClass::TRUE_COLOR {
			return Err(Error::codec(anyhow::anyhow!(
				"unsupported X11 visual class: {:?}",
				visual.class
			)));
		}
		let format = setup
			.pixmap_formats
			.iter()
			.find(|format| format.depth == depth)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("X11 pixel format for depth {depth} is missing")))?;
		Ok(Self {
			byte_order: setup.image_byte_order,
			bits_per_pixel: format.bits_per_pixel,
			scanline_pad: format.scanline_pad,
			red_mask: visual.red_mask,
			green_mask: visual.green_mask,
			blue_mask: visual.blue_mask,
		})
	}

	fn stride(&self, width: u32) -> Result<usize, Error> {
		if !matches!(self.bits_per_pixel, 16 | 24 | 32) || !matches!(self.scanline_pad, 8 | 16 | 32) {
			return Err(codec("unsupported X11 pixel layout"));
		}
		let row_bits = (width as usize)
			.checked_mul(usize::from(self.bits_per_pixel))
			.ok_or_else(|| codec("X11 row size overflow"))?;
		let pad = usize::from(self.scanline_pad);
		row_bits
			.div_ceil(pad)
			.checked_mul(pad / 8)
			.ok_or_else(|| codec("X11 row size overflow"))
	}

	fn required_len(&self, width: u32, height: u32) -> Result<usize, Error> {
		self.stride(width)?
			.checked_mul(height as usize)
			.filter(|len| *len > 0)
			.ok_or_else(|| codec("invalid X11 frame size"))
	}

	fn rgb(&self, data: &[u8], width: u32, height: u32, rgb: &mut Vec<u8>) -> Result<(), Error> {
		let pixel_bytes = usize::from(self.bits_per_pixel / 8);
		let stride = self.stride(width)?;
		let required = self.required_len(width, height)?;
		if data.len() < required {
			return Err(Error::codec(anyhow::anyhow!(
				"short X11 frame: got {} bytes, need {required}",
				data.len()
			)));
		}

		let len = (width as usize)
			.checked_mul(height as usize)
			.and_then(|len| len.checked_mul(3))
			.ok_or_else(|| codec("X11 RGB size overflow"))?;
		rgb.clear();
		rgb.reserve(len);
		for row in data[..required].chunks_exact(stride) {
			for bytes in row[..width as usize * pixel_bytes].chunks_exact(pixel_bytes) {
				let mut pixel = 0u32;
				match self.byte_order {
					ImageOrder::LSB_FIRST => {
						for (shift, byte) in bytes.iter().enumerate() {
							pixel |= u32::from(*byte) << (shift * 8);
						}
					}
					_ => {
						for byte in bytes {
							pixel = (pixel << 8) | u32::from(*byte);
						}
					}
				}
				rgb.push(component(pixel, self.red_mask));
				rgb.push(component(pixel, self.green_mask));
				rgb.push(component(pixel, self.blue_mask));
			}
		}
		Ok(())
	}
}

fn component(pixel: u32, mask: u32) -> u8 {
	if mask == 0 {
		return 0;
	}
	let shift = mask.trailing_zeros();
	let maximum = mask >> shift;
	let value = (pixel & mask) >> shift;
	((u64::from(value) * 255 + u64::from(maximum) / 2) / u64::from(maximum)) as u8
}

fn connect() -> Result<(RustConnection, usize), Error> {
	x11rb::connect(None).map_err(|error| Error::SourceUnavailable(format!("X11 display: {error}")))
}

fn parse_selector(selector: &str, prefix: &str) -> Result<usize, Error> {
	selector
		.strip_prefix(prefix)
		.unwrap_or(selector)
		.parse()
		.map_err(|_| Error::SourceUnavailable(format!("invalid X11 selector {selector:?}")))
}

fn intern(connection: &RustConnection, name: &[u8]) -> Result<u32, Error> {
	Ok(connection
		.intern_atom(false, name)
		.map_err(codec)?
		.reply()
		.map_err(codec)?
		.atom)
}

fn property(connection: &RustConnection, window: XWindow, property: u32, kind: u32) -> Option<String> {
	connection
		.get_property(false, window, property, kind, 0, 4096)
		.ok()?
		.reply()
		.ok()
		.map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
}

/// `WM_CLASS` is `instance\0class\0`; the class is the application name, which
/// is what the other platforms report.
fn wm_class(value: &str) -> String {
	let mut parts = value.split('\0').filter(|part| !part.is_empty());
	let instance = parts.next().unwrap_or_default();
	parts.next().unwrap_or(instance).to_string()
}

fn codec(error: impl std::fmt::Display) -> Error {
	Error::codec(anyhow::anyhow!("X11: {error}"))
}

fn source(error: impl std::fmt::Display) -> Error {
	Error::SourceUnavailable(format!("X11 source: {error}"))
}

#[cfg(test)]
mod tests {
	use x11rb::protocol::xproto::DestroyNotifyEvent;

	use super::*;

	fn monitor(primary: bool) -> Monitor {
		Monitor {
			x: 0,
			y: 0,
			width: 1920,
			height: 1080,
			name: String::new(),
			primary,
		}
	}

	#[test]
	fn displays_open_by_name_and_default_to_the_primary_one() {
		let mut monitors = [monitor(false), monitor(true), monitor(false)];
		for (monitor, name) in monitors.iter_mut().zip(["DP-1", "eDP-1", "HDMI-1"]) {
			monitor.name = name.to_string();
		}
		assert_eq!(select_monitor(&monitors, None), Some(1));
		assert_eq!(select_monitor(&monitors, Some("HDMI-1")), Some(2));
		assert_eq!(select_monitor(&monitors, Some("DP-2")), None);
		// Unplugging the first keeps the name pointing at the same monitor.
		assert_eq!(select_monitor(&monitors[1..], Some("HDMI-1")), Some(1));
		assert_eq!(monitors[0].id(), "x11:DP-1");
	}

	#[test]
	fn wayland_refuses_listing_even_with_xwayland() {
		assert!(matches!(refuse(true), Err(Error::Unsupported(message)) if message.contains("Wayland")));
		assert!(refuse(false).is_ok());
	}

	#[test]
	fn a_picture_takes_the_asked_size_and_a_missing_side_follows_the_aspect() {
		let native = Size::new(1920, 1080);
		let config = |width, height| Config {
			width,
			height,
			..Default::default()
		};
		assert_eq!(picture(&config(None, None), native), native);
		assert_eq!(picture(&config(Some(320), Some(180)), native), Size::new(320, 180));
		assert_eq!(picture(&config(Some(321), None), native), Size::new(320, 180));
		assert_eq!(picture(&config(None, Some(90)), native), Size::new(160, 90));
		assert_eq!(
			picture(&config(Some(1920), Some(1080)), Size::new(640, 480)),
			Size::new(640, 480)
		);
		assert_eq!(
			picture(&config(Some(640), Some(480)), Size::new(1920, 1080)),
			Size::new(640, 360)
		);
	}

	#[test]
	fn the_icon_nearest_above_the_asked_size_wins_and_bad_data_ends_the_list() {
		let image = |side: u32| {
			let mut data = vec![side, side];
			data.extend(std::iter::repeat_n(side, (side * side) as usize));
			data
		};
		let data = [image(16), image(48), image(32)].concat();
		assert_eq!(best_icon(&data, 24).map(|icon| icon.0), Some(32));
		assert_eq!(best_icon(&data, 48).map(|icon| icon.0), Some(48));
		assert_eq!(best_icon(&data, 64).map(|icon| icon.0), Some(48), "else the largest");
		// A size that overruns the data, or none at all, ends the list there.
		let truncated = [image(16), vec![64, 64, 1, 2, 3], image(48)].concat();
		assert_eq!(best_icon(&truncated, 48).map(|icon| icon.0), Some(16));
		assert_eq!(best_icon(&[u32::MAX, u32::MAX], 16), None);
		assert_eq!(best_icon(&[], 16), None);
	}

	#[test]
	fn only_list_changes_wake_the_watch() {
		let atoms = Atoms {
			client_list: 1,
			client_list_stacking: 2,
			name: 3,
			utf8: 4,
			icon: 5,
			wm_state: 6,
		};
		let property = |atom| {
			Event::PropertyNotify(x11rb::protocol::xproto::PropertyNotifyEvent {
				atom,
				..Default::default()
			})
		};
		for atom in [1, 2, 3, 6, AtomEnum::WM_NAME.into(), AtomEnum::WM_CLASS.into()] {
			assert!(relevant(&property(atom), &atoms), "{atom}");
		}
		// `_NET_WM_USER_TIME` and the like change on every keypress.
		assert!(!relevant(&property(99), &atoms));
		assert!(
			!relevant(&property(5), &atoms),
			"an icon is fetched apart from the list"
		);
		assert!(relevant(&configure(7, 640, 480), &atoms));
		assert!(!relevant(&Event::Unknown(Vec::new()), &atoms));
	}

	#[test]
	fn display_target_detects_geometry_and_selection_changes() {
		let initial = [monitor(true), monitor(false)];
		let target = DisplayTarget {
			selector: None,
			monitor: initial[0].clone(),
		};
		assert!(target.matches(&initial));

		let mut resized = initial.clone();
		resized[0].width = 1280;
		assert!(!target.matches(&resized));

		let mut primary_changed = initial;
		primary_changed[1].name = "HDMI-1".to_string();
		primary_changed[0].primary = false;
		primary_changed[1].primary = true;
		assert!(!target.matches(&primary_changed));
	}

	#[test]
	fn a_destroyed_window_ends_capture_even_when_its_id_lives_on() {
		let destroy = |window| {
			Event::DestroyNotify(DestroyNotifyEvent {
				event: window,
				window,
				..Default::default()
			})
		};
		let mut observed = Observed::Size(640, 480);
		observed.event(&destroy(0x40_0002), 0x40_0001);
		assert_eq!(observed, Observed::Size(640, 480));
		observed.event(&destroy(0x40_0001), 0x40_0001);
		assert_eq!(observed, Observed::Destroyed);
		observed.event(&Event::Unknown(Vec::new()), 0x40_0001);
		assert_eq!(observed, Observed::Destroyed);
	}

	#[test]
	fn xwayland_is_capturable_without_becoming_the_default() {
		assert!(!selects_x11(None, true));
		assert!(selects_x11(Some("x11:0"), true));
		// A non-X11 id under Wayland is refused, never handed to the portal picker.
		assert!(!selects_x11(Some("0"), true));
	}

	#[test]
	fn cursor_is_cropped_and_alpha_blended() {
		let mut rgb = vec![100; 2 * 2 * 3];
		let cursor = GetCursorImageReply {
			x: 1,
			y: 1,
			width: 3,
			height: 1,
			xhot: 1,
			yhot: 0,
			cursor_image: vec![0, 0x8080_0000, 0xff00_00ff],
			..Default::default()
		};
		blend_cursor(&mut rgb, 2, 2, 1, 0, &cursor);
		assert_eq!(&rgb[..3], &[100; 3]);
		assert_eq!(&rgb[6..9], &[178, 50, 50]);
		assert_eq!(&rgb[9..12], &[0, 0, 255]);
	}

	#[test]
	fn wm_class_reports_the_application_class() {
		assert_eq!(wm_class("navigator\0Firefox\0"), "Firefox");
		assert_eq!(wm_class("xterm\0"), "xterm");
		assert_eq!(wm_class(""), "");
	}

	#[test]
	fn rgb_decodes_sixteen_bit_true_color() {
		let format = PixelFormat {
			byte_order: ImageOrder::LSB_FIRST,
			bits_per_pixel: 16,
			scanline_pad: 32,
			red_mask: 0xf800,
			green_mask: 0x07e0,
			blue_mask: 0x001f,
		};
		let mut rgb = Vec::new();
		format.rgb(&[0x00, 0xf8, 0xe0, 0x07], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
	}
	fn configure(window: XWindow, width: u16, height: u16) -> Event {
		Event::ConfigureNotify(x11rb::protocol::xproto::ConfigureNotifyEvent {
			event: window,
			window,
			width,
			height,
			..Default::default()
		})
	}

	#[test]
	fn window_events_update_geometry_without_reviving_a_destroyed_source() {
		let mut observed = Observed::Size(640, 480);
		assert!(!observed.event(&configure(7, 801, 603), 7));
		assert_eq!(observed, Observed::Size(800, 602));
		observed.event(&configure(8, 320, 240), 7);
		assert_eq!(observed, Observed::Size(800, 602));
		observed.event(
			&Event::DestroyNotify(DestroyNotifyEvent {
				window: 7,
				..Default::default()
			}),
			7,
		);
		observed.event(&configure(7, 640, 480), 7);
		assert_eq!(observed, Observed::Destroyed);
	}

	#[test]
	fn a_window_resize_settles_without_another_event() {
		let now = Instant::now();
		let mut observed = Observed::Size(640, 480);
		let mut settle = Settle::new(observed);
		observed.event(&configure(7, 800, 600), 7);
		assert_eq!(settle.observe(&observed, now), Settled::Waiting);
		assert_eq!(
			settle.observe(&observed, now.saturating_add(super::super::settle::HOLD)),
			Settled::Changed
		);
		observed.event(&configure(7, 640, 480), 7);
		assert_eq!(settle.observe(&observed, now), Settled::Open);
	}

	#[test]
	fn only_layout_events_invalidate_the_monitor_snapshot() {
		let screen = Event::RandrScreenChangeNotify(Default::default());
		let resource = Event::RandrNotify(randr::NotifyEvent {
			response_type: 0,
			sequence: 0,
			sub_code: randr::Notify::RESOURCE_CHANGE,
			u: randr::ResourceChange::default().into(),
		});
		let mut display = Observed::Monitor(true);
		assert!(!display.event(&Event::Unknown(Vec::new()), 1));
		assert!(!display.event(&configure(2, 1280, 720), 1));
		assert!(display.event(&configure(1, 1280, 720), 1));
		assert!(display.event(&screen, 1));
		assert!(display.event(&resource, 1));
		assert_eq!(display, Observed::Monitor(true));
		let mut window = Observed::Size(640, 480);
		assert!(!window.event(&screen, 2));
		assert!(!window.event(&resource, 2));
	}

	fn bgra() -> PixelFormat {
		PixelFormat {
			byte_order: ImageOrder::LSB_FIRST,
			bits_per_pixel: 32,
			scanline_pad: 32,
			red_mask: 0xff0000,
			green_mask: 0xff00,
			blue_mask: 0xff,
		}
	}

	#[test]
	fn rgb_reuses_storage_and_overwrites_the_previous_frame() {
		let format = bgra();
		let mut rgb = Vec::new();
		format.rgb(&[0, 0, 255, 0, 0, 255, 0, 0], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
		let ptr = rgb.as_ptr();
		let capacity = rgb.capacity();
		format.rgb(&[255, 0, 0, 0, 255, 255, 255, 0], 2, 1, &mut rgb).unwrap();
		assert_eq!(rgb, [0, 0, 255, 255, 255, 255]);
		assert_eq!(rgb.as_ptr(), ptr);
		assert_eq!(rgb.capacity(), capacity);
	}

	#[test]
	fn rgb_handles_row_padding_and_big_endian_pixels() {
		let mut format = bgra();
		format.byte_order = ImageOrder::MSB_FIRST;
		format.bits_per_pixel = 24;
		let mut rgb = Vec::new();
		assert_eq!(format.required_len(1, 2).unwrap(), 8);
		format.rgb(&[255, 0, 0, 99, 0, 255, 0, 99], 1, 2, &mut rgb).unwrap();
		assert_eq!(rgb, [255, 0, 0, 0, 255, 0]);
		assert!(format.rgb(&[0; 7], 1, 2, &mut rgb).is_err());
		assert!(format.required_len(0, 1).is_err());
		format.scanline_pad = 0;
		assert!(format.required_len(1, 1).is_err());
	}

	// The display must be a dedicated local server with a >=1920x1080 screen.
	// Xvfb exercises the actual protocol and shared segment, not GPU capture.
	#[test]
	#[ignore = "local X11 capture benchmark; run with just rs x11-bench (also run nightly)"]
	fn x11_capture_workload() {
		use x11rb::protocol::xproto::{CreateGCAux, CreateWindowAux, Rectangle, WindowClass};

		const WARMUP: usize = 8;
		const SAMPLES: usize = 41;
		let (drawing, screen) = connect().expect("a dedicated local X11 display is required");
		let screen = &drawing.setup().roots[screen];
		assert!(
			screen.width_in_pixels >= 1920 && screen.height_in_pixels >= 1080,
			"the X11 benchmark needs a screen of at least 1920x1080"
		);
		let config = Config {
			cursor: crate::capture::Cursor::Hidden,
			..Default::default()
		};
		for (width, height) in [(640u16, 480u16), (1280, 720), (1920, 1080)] {
			let window = drawing.generate_id().unwrap();
			drawing
				.create_window(
					screen.root_depth,
					window,
					screen.root,
					0,
					0,
					width,
					height,
					0,
					WindowClass::INPUT_OUTPUT,
					screen.root_visual,
					&CreateWindowAux::new().override_redirect(1).background_pixel(0),
				)
				.unwrap()
				.check()
				.unwrap();
			drawing.map_window(window).unwrap().check().unwrap();
			let mut shared = Capture::open(&config, Target::Window(window as usize)).unwrap();
			assert!(
				shared.shm.is_some(),
				"the benchmark requires active MIT-SHM, not fallback"
			);
			let mut socket = Capture::open(&config, Target::Window(window as usize)).unwrap();
			// Select the existing production fallback on the same server and drawable.
			drop(socket.shm.take());
			let black = drawing.generate_id().unwrap();
			let white = drawing.generate_id().unwrap();
			drawing
				.create_gc(black, window, &CreateGCAux::new().foreground(0))
				.unwrap()
				.check()
				.unwrap();
			drawing
				.create_gc(
					white,
					window,
					&CreateGCAux::new()
						.foreground(shared.format.red_mask | shared.format.green_mask | shared.format.blue_mask),
				)
				.unwrap()
				.check()
				.unwrap();
			let expected: Vec<_> = [false, true]
				.into_iter()
				.map(|inverted| {
					let rgb: Vec<_> = (0..height)
						.flat_map(|_| (0..width).flat_map(|x| [if (x < width / 2) ^ inverted { 0 } else { 255 }; 3]))
						.collect();
					let frame = I420::from_rgb(
						&rgb,
						u32::from(width) * 3,
						crate::Size::new(width.into(), height.into()),
						crate::Color::infer(crate::Size::new(width.into(), height.into())),
					)
					.unwrap();
					(rgb, frame)
				})
				.collect();
			for mode in ["static", "dynamic"] {
				let mut shared_times = Vec::with_capacity(SAMPLES);
				let mut socket_times = Vec::with_capacity(SAMPLES);
				for sample in 0..WARMUP + SAMPLES {
					let inverted = mode == "dynamic" && !sample.is_multiple_of(2);
					// Drawing and its server round-trip are outside both measured reads.
					// Static samples leave the drawable untouched after the first draw.
					if sample == 0 || mode == "dynamic" {
						for (x, gc) in [
							(0, if inverted { white } else { black }),
							(width / 2, if inverted { black } else { white }),
						] {
							drawing
								.poly_fill_rectangle(
									window,
									gc,
									&[Rectangle {
										x: x as i16,
										y: 0,
										width: width / 2,
										height,
									}],
								)
								.unwrap();
						}
						drawing.get_input_focus().unwrap().reply().unwrap();
					}
					let (shared_read, socket_read) = if sample.is_multiple_of(2) {
						(measure_capture(&mut shared), measure_capture(&mut socket))
					} else {
						let socket_read = measure_capture(&mut socket);
						(measure_capture(&mut shared), socket_read)
					};
					let (rgb, frame) = &expected[usize::from(inverted)];
					assert!(&shared.rgb == rgb, "SHM pixels differ from the drawn pattern");
					assert!(&socket.rgb == rgb, "GetImage pixels differ from the drawn pattern");
					assert_eq!(shared_read.1.size(), frame.size());
					assert_eq!(socket_read.1.size(), frame.size());
					assert!(shared_read.1.data() == frame.data(), "SHM output differs");
					assert!(socket_read.1.data() == frame.data(), "GetImage output differs");
					if sample >= WARMUP {
						shared_times.push(shared_read.0.as_nanos());
						socket_times.push(socket_read.0.as_nanos());
					}
				}
				shared_times.sort_unstable();
				socket_times.sort_unstable();
				let shm = shared_times[SAMPLES / 2];
				let get_image = socket_times[SAMPLES / 2];
				// Keep the paired baseline instead of asserting a machine-specific time.
				println!(
					"X11_CAPTURE_BENCH {{\"width\":{width},\"height\":{height},\"mode\":\"{mode}\",\"samples\":{SAMPLES},\"shm_median_ns\":{shm},\"get_image_median_ns\":{get_image},\"shm_over_get_image\":{:.6}}}",
					shm as f64 / get_image as f64
				);
			}
			drop(shared);
			drop(socket);
			drawing.free_gc(black).unwrap().check().unwrap();
			drawing.free_gc(white).unwrap().check().unwrap();
			drawing.destroy_window(window).unwrap().check().unwrap();
		}
	}

	/// Against a private X server with no window manager, as `just rs x11-list`
	/// runs under Xvfb: windows are the root's children, placed where asked.
	/// The tests share the server, so each keeps its windows apart from the
	/// others', or a window on top would show in another's picture.
	mod xvfb {
		use x11rb::protocol::xproto::{ConfigureWindowAux, CreateWindowAux, PropMode, Rectangle, WindowClass};
		use x11rb::wrapper::ConnectionExt as _;

		use super::*;
		use crate::capture::{Placement, Source};

		struct Client {
			connection: RustConnection,
			screen: usize,
			atoms: Atoms,
		}

		impl Client {
			fn new() -> Self {
				let (connection, screen) = connect().expect("an X server; run with just rs x11-list");
				let atoms = Atoms::intern(&connection).unwrap();
				Self {
					connection,
					screen,
					atoms,
				}
			}

			/// Open a window of `class` filled with `pixel`.
			fn open(&self, class: &str, title: &str, at: Rectangle, pixel: u32) -> XWindow {
				let root = self.connection.setup().roots[self.screen].root;
				self.open_in(root, class, title, at, pixel)
			}

			fn root(&self) -> XWindow {
				self.connection.setup().roots[self.screen].root
			}

			/// Open a client inside a frame in `parent`, as a window manager
			/// without the EWMH client lists does: the frame, then the client.
			fn framed(&self, parent: XWindow, class: &str, title: &str, at: Rectangle) -> (XWindow, XWindow) {
				let frame = self.open_in(parent, "", "", at, 0);
				let client = self.open_in(frame, class, title, inside(at), 0);
				self.manage(client);
				(frame, client)
			}

			/// Mark `window` a client the window manager manages.
			fn manage(&self, window: XWindow) {
				// `NormalState` and no icon window.
				self.connection
					.change_property32(
						PropMode::REPLACE,
						window,
						self.atoms.wm_state,
						self.atoms.wm_state,
						&[1, 0],
					)
					.unwrap()
					.check()
					.unwrap();
			}

			fn open_in(&self, parent: XWindow, class: &str, title: &str, at: Rectangle, pixel: u32) -> XWindow {
				let screen = &self.connection.setup().roots[self.screen];
				let window = self.connection.generate_id().unwrap();
				self.connection
					.create_window(
						screen.root_depth,
						window,
						parent,
						at.x,
						at.y,
						at.width,
						at.height,
						0,
						WindowClass::INPUT_OUTPUT,
						screen.root_visual,
						&CreateWindowAux::new().background_pixel(pixel),
					)
					.unwrap()
					.check()
					.unwrap();
				let class = format!("{}\0{class}\0", class.to_lowercase());
				self.connection
					.change_property8(
						PropMode::REPLACE,
						window,
						AtomEnum::WM_CLASS,
						AtomEnum::STRING,
						class.as_bytes(),
					)
					.unwrap();
				self.retitle(window, title);
				self.connection.map_window(window).unwrap().check().unwrap();
				window
			}

			fn retitle(&self, window: XWindow, title: &str) {
				self.connection
					.change_property8(
						PropMode::REPLACE,
						window,
						self.atoms.name,
						self.atoms.utf8,
						title.as_bytes(),
					)
					.unwrap()
					.check()
					.unwrap();
			}

			/// Set a square icon of one ARGB color.
			fn icon(&self, window: XWindow, side: u32, argb: u32) {
				let mut data = vec![side, side];
				data.extend(std::iter::repeat_n(argb, (side * side) as usize));
				self.connection
					.change_property32(PropMode::REPLACE, window, self.atoms.icon, AtomEnum::CARDINAL, &data)
					.unwrap()
					.check()
					.unwrap();
			}

			fn move_to(&self, window: XWindow, x: i32, y: i32) {
				self.connection
					.configure_window(window, &ConfigureWindowAux::new().x(x).y(y))
					.unwrap()
					.check()
					.unwrap();
			}

			fn close(&self, window: XWindow) {
				self.connection.destroy_window(window).unwrap().check().unwrap();
			}
		}

		/// Where a frame at `at` holds its client: below a 20-pixel title bar.
		fn inside(at: Rectangle) -> Rectangle {
			Rectangle {
				x: 0,
				y: 20,
				width: at.width,
				height: at.height - 20,
			}
		}

		fn listed(desktop: &Desktop, window: XWindow) -> Option<&Window> {
			let id = format!("x11:{window}");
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

		#[test]
		#[ignore = "needs an X server without a window manager; run with just rs x11-list (also run in the X11 lane)"]
		fn xvfb_lists_two_windows_of_one_class_as_one_app_with_its_icon() {
			let client = Client::new();
			let first = client.open(
				"MoqList",
				"first",
				Rectangle {
					x: 700,
					y: 20,
					width: 320,
					height: 240,
				},
				0,
			);
			let second = client.open(
				"MoqList",
				"second",
				Rectangle {
					x: 1100,
					y: 300,
					width: 200,
					height: 100,
				},
				0,
			);
			for window in [first, second] {
				client.icon(window, 16, 0xffff_0000);
			}
			let desktop = desktop().unwrap();
			let (one, two) = (listed(&desktop, first).unwrap(), listed(&desktop, second).unwrap());
			assert_eq!((one.app.as_str(), two.app.as_str()), ("MoqList", "MoqList"));
			let apps: Vec<_> = desktop.apps.iter().filter(|app| app.id == "MoqList").collect();
			assert_eq!(apps.len(), 1, "two windows of one class list one app");
			assert_eq!(apps[0].name, "MoqList");
			assert!(apps[0].source().is_none(), "app capture is macOS-only");
			let display = &desktop.displays[0];
			assert_eq!((display.width, display.height), (1920, 1080));
			assert_eq!(
				one.placements,
				[Placement {
					display: display.id.clone(),
					x: 700,
					y: 20,
					width: 320,
					height: 240,
				}]
			);
			// The display opens by the id it lists under.
			let mut monitors =
				monitors(&client.connection, client.connection.setup().roots[client.screen].root).unwrap();
			assert_eq!(monitors.remove(0).id(), display.id);

			for size in [16, 32] {
				let icon = icon("MoqList", size).unwrap().expect("the windows' icon");
				assert_eq!((icon.width, icon.height), (size, size));
				assert!(
					icon.rgba
						.as_chunks::<4>()
						.0
						.iter()
						.all(|pixel| *pixel == [255, 0, 0, 255])
				);
			}
			client.close(first);
			assert!(icon("MoqList", 16).unwrap().is_some(), "the other window still has it");
			client.close(second);
			assert!(matches!(icon("MoqList", 16), Err(Error::SourceUnavailable(_))));
		}

		#[test]
		#[ignore = "needs an X server without a window manager; run with just rs x11-list (also run in the X11 lane)"]
		fn xvfb_lists_the_clients_inside_frames_and_a_virtual_root() {
			let client = Client::new();
			let (frame, window) = client.framed(
				client.root(),
				"MoqFramed",
				"framed",
				Rectangle {
					x: 300,
					y: 600,
					width: 300,
					height: 220,
				},
			);
			// A virtual root holds a frame per client.
			let at = |x| Rectangle {
				x,
				y: 0,
				width: 300,
				height: 220,
			};
			let virtual_root = client.open_in(
				client.root(),
				"",
				"",
				Rectangle {
					x: 700,
					y: 830,
					width: 700,
					height: 240,
				},
				0,
			);
			let (_, left) = client.framed(virtual_root, "MoqVirtual", "left", at(0));
			let (_, right) = client.framed(virtual_root, "MoqVirtual", "right", at(350));
			let desktop = desktop().unwrap();
			assert!(
				listed(&desktop, frame).is_none(),
				"the frame is not a window of its own"
			);
			let framed = listed(&desktop, window).expect("the client inside the frame");
			assert_eq!((framed.app.as_str(), framed.title.as_str()), ("MoqFramed", "framed"));
			assert_eq!(
				framed.placements.first().map(|at| (at.x, at.y, at.width, at.height)),
				Some((300, 620, 300, 200))
			);
			let titles = [left, right].map(|window| listed(&desktop, window).map(|listed| listed.title.as_str()));
			assert_eq!(
				titles,
				[Some("left"), Some("right")],
				"both clients in the virtual root"
			);
			client.close(frame);
			client.close(virtual_root);
		}

		#[tokio::test]
		#[ignore = "needs an X server without a window manager; run with just rs x11-list (also run in the X11 lane)"]
		async fn xvfb_watch_hears_a_client_managed_inside_an_open_frame() {
			kio::clock::host_time();
			let client = Client::new();
			let at = Rectangle {
				x: 20,
				y: 830,
				width: 300,
				height: 220,
			};
			let frame = client.open_in(client.root(), "", "", at, 0);
			let mut watch = watch().await.unwrap();
			watch.next().await.unwrap();
			// The listing that follows the first selections comes within a
			// pace; past it, only the frame's own events can report the client.
			kio::clock::sleep(crate::capture::watch::PACE * 3).await;
			// The window manager maps the client into its frame, then marks it
			// managed, with nothing on the root to hear.
			let window = client.open_in(frame, "MoqManaged", "managed", inside(at), 0);
			client.manage(window);
			until(&mut watch, "the managed client", |desktop| {
				listed(desktop, window).is_some()
			})
			.await;
			client.close(frame);
			until(&mut watch, "the frame close", |desktop| {
				listed(desktop, window).is_none()
			})
			.await;
		}

		#[tokio::test]
		#[ignore = "needs an X server without a window manager; run with just rs x11-list (also run in the X11 lane)"]
		async fn xvfb_a_window_of_one_color_pictures_in_that_color_at_the_asked_size() {
			kio::clock::host_time();
			let client = Client::new();
			let green = 0x0000_c800;
			let window = client.open(
				"MoqPicture",
				"picture",
				Rectangle {
					x: 0,
					y: 0,
					width: 640,
					height: 480,
				},
				green,
			);
			let config = Config {
				source: Source::Window(format!("x11:{window}")),
				width: Some(160),
				height: Some(120),
				framerate: Some(crate::FrameRate::integer(2)),
				cursor: crate::capture::Cursor::Hidden,
				..Default::default()
			};
			let mut stream = open_window(&config, &format!("x11:{window}")).await.unwrap();
			let frame = stream.read().await.unwrap().expect("a picture");
			let size = Size::new(160, 120);
			let Surface::I420(picture) = &frame.surface else {
				panic!("X11 pictures are CPU pixels");
			};
			assert_eq!(picture.size(), size);
			let expected =
				I420::from_rgb(&[0, 200, 0].repeat(160 * 120), 160 * 3, size, crate::Color::infer(size)).unwrap();
			let off = picture
				.data()
				.iter()
				.zip(expected.data())
				.filter(|(got, want)| got.abs_diff(**want) > 2)
				.count();
			assert_eq!(off, 0, "every sample is the window's color");
			drop(stream);
			client.close(window);
		}

		/// This process's CPU time, user plus system.
		fn cpu() -> Duration {
			let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
			// SAFETY: `usage` is writable and RUSAGE_SELF is valid.
			assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) }, 0);
			// SAFETY: getrusage filled it.
			let usage = unsafe { usage.assume_init() };
			let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
			time(usage.ru_utime) + time(usage.ru_stime)
		}

		#[tokio::test]
		#[ignore = "measures for five seconds; run with just rs x11-picture-cost"]
		async fn xvfb_picture_cost() {
			kio::clock::host_time();
			let config = Config {
				width: Some(320),
				height: Some(180),
				framerate: Some(crate::FrameRate::integer(1)),
				cursor: crate::capture::Cursor::Hidden,
				..Default::default()
			};
			let mut stream = open_display(&config, None).await.unwrap();
			// The first frame comes at open; time the steady ones after it.
			stream.read().await.unwrap().expect("a picture");
			let start = (Instant::now(), cpu());
			let mut frames = 0;
			while Instant::now().saturating_duration_since(start.0) < Duration::from_secs(5) {
				let frame = stream.read().await.unwrap().expect("a picture");
				assert_eq!(frame.size(), Size::new(320, 180));
				frames += 1;
			}
			let elapsed = Instant::now().saturating_duration_since(start.0);
			let share = (cpu() - start.1).as_secs_f64() / elapsed.as_secs_f64();
			eprintln!(
				"X11 1920x1080 display picture at 320x180, 1 fps: {frames} frames, {:.2}% of a core",
				share * 100.0
			);
		}

		#[tokio::test]
		#[ignore = "needs an X server without a window manager; run with just rs x11-list (also run in the X11 lane)"]
		async fn xvfb_watch_sees_a_window_open_retitle_move_and_close() {
			kio::clock::host_time();
			let client = Client::new();
			let mut watch = watch().await.unwrap();
			let start = watch.next().await.unwrap();
			let window = client.open(
				"MoqWatch",
				"opened",
				Rectangle {
					x: 1300,
					y: 50,
					width: 300,
					height: 200,
				},
				0,
			);
			assert!(listed(&start, window).is_none());
			until(&mut watch, "the window open", |desktop| {
				listed(desktop, window).is_some()
			})
			.await;
			client.retitle(window, "retitled");
			until(&mut watch, "the retitle", |desktop| {
				listed(desktop, window).is_some_and(|listed| listed.title == "retitled")
			})
			.await;
			client.move_to(window, 1500, 700);
			until(&mut watch, "the move", |desktop| {
				listed(desktop, window)
					.and_then(|listed| listed.placements.first())
					.is_some_and(|placement| (placement.x, placement.y) == (1500, 700))
			})
			.await;
			client.close(window);
			until(&mut watch, "the close", |desktop| listed(desktop, window).is_none()).await;
		}
	}

	fn measure_capture(capture: &mut Capture) -> (Duration, I420) {
		// Bypass only frame-rate sleeping; geometry checks, transport, buffer reuse
		// and RGB-to-I420 conversion remain on the production Capture::read path.
		capture.next = Instant::now();
		let start = Instant::now();
		let result = capture.read().expect("X11 capture read failed");
		let elapsed = start.elapsed();
		let pump::Read::Frame(Surface::I420(frame)) = result else {
			panic!("the unchanged benchmark window must yield an I420 frame");
		};
		(elapsed, frame)
	}

	#[test]
	#[ignore = "conversion benchmark; run with just rs x11-rgb-bench"]
	fn x11_rgb_workload() {
		use std::hint::black_box;
		let format = bgra();
		for (width, height) in [(640, 480), (1280, 720), (1920, 1080)] {
			let data = [0x12, 0x34, 0x56, 0].repeat(width * height);
			let mut rgb = Vec::new();
			format.rgb(&data, width as u32, height as u32, &mut rgb).unwrap();
			let expected = rgb.clone();
			for reuse in [false, true] {
				let start = Instant::now();
				for _ in 0..32 {
					if !reuse {
						rgb = Vec::new();
					}
					format
						.rgb(black_box(&data), width as u32, height as u32, &mut rgb)
						.unwrap();
					black_box(&rgb);
				}
				let elapsed = start.elapsed();
				assert_eq!(rgb, expected);
				eprintln!("X11 RGB {width}x{height}, reuse={reuse}: 32 frames in {elapsed:?}");
			}
		}
	}
}
