//! The Unix event loop, which also serves a plugin's own descriptors and
//! timers, and X11 editor windows.
//!
//! Plugin editors on Linux run on the host's loop rather than their own: CLAP
//! through its `timer-support` and `posix-fd-support` extensions, VST3 through
//! `IRunLoop`. Both land in a [`Registry`], which the loop polls beside its
//! wake pipe and the X11 connection.

use std::cell::RefCell;
use std::ffi::c_void;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// The main thread's event loop.
pub(crate) struct Events {
	/// The read end of the wake pipe.
	wake: OwnedFd,
	waker: Waker,
	registry: Registry,
	/// The X server, once an editor first opens a window.
	display: Option<Rc<Display>>,
}

/// Wakes the event loop from any thread.
#[derive(Clone)]
pub(crate) struct Waker(Arc<OwnedFd>);

impl Waker {
	pub(crate) fn wake(&self) {
		// A full pipe already wakes the loop.
		// SAFETY: one byte from a live buffer into our own non-blocking pipe.
		let _ = unsafe { libc::write(self.0.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
	}
}

/// What a plugin asked the event loop to watch a descriptor for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Interest {
	pub read: bool,
	pub write: bool,
	pub error: bool,
}

/// A descriptor or timer that a plugin asked to hear about, now due.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Fired {
	/// The descriptor is ready for what it is watched for.
	Fd(RawFd, Interest),
	Timer(u32),
}

/// The descriptors and timers plugins asked the main thread's loop to serve.
#[derive(Clone, Default)]
pub(crate) struct Registry(Rc<RefCell<Watched>>);

#[derive(Default)]
struct Watched {
	fds: Vec<(RawFd, Interest)>,
	timers: Vec<Timer>,
	/// The id the next timer gets.
	next: u32,
}

struct Timer {
	id: u32,
	period: Duration,
	due: Instant,
}

impl Registry {
	/// Watch `fd`, or fail when it already is.
	pub(crate) fn watch(&self, fd: RawFd, interest: Interest) -> bool {
		let mut watched = self.0.borrow_mut();
		if watched.fds.iter().any(|(watched, _)| *watched == fd) {
			return false;
		}
		watched.fds.push((fd, interest));
		true
	}

	/// Watch `fd` for something else, or fail when it is not watched.
	pub(crate) fn modify(&self, fd: RawFd, interest: Interest) -> bool {
		let mut watched = self.0.borrow_mut();
		let Some(entry) = watched.fds.iter_mut().find(|(watched, _)| *watched == fd) else {
			return false;
		};
		entry.1 = interest;
		true
	}

	pub(crate) fn unwatch(&self, fd: RawFd) -> bool {
		let mut watched = self.0.borrow_mut();
		let before = watched.fds.len();
		watched.fds.retain(|(watched, _)| *watched != fd);
		watched.fds.len() != before
	}

	/// Fire every `period` from now on, under the returned id.
	pub(crate) fn timer(&self, period: Duration) -> u32 {
		let mut watched = self.0.borrow_mut();
		let id = watched.next;
		watched.next = watched.next.wrapping_add(1);
		// A zero period would spin the loop.
		let period = period.max(Duration::from_millis(1));
		watched.timers.push(Timer {
			id,
			period,
			due: kio::clock::now().saturating_add(period),
		});
		id
	}

	pub(crate) fn cancel(&self, id: u32) -> bool {
		let mut watched = self.0.borrow_mut();
		let before = watched.timers.len();
		watched.timers.retain(|timer| timer.id != id);
		watched.timers.len() != before
	}
}

/// A connection to the X server and the atoms a window needs.
struct Display {
	connection: RustConnection,
	root: u32,
	black: u32,
	protocols: u32,
	delete: u32,
	name: u32,
	utf8: u32,
	/// Windows the user asked to close.
	closed: RefCell<Vec<u32>>,
}

impl Display {
	fn connect() -> Result<Self, String> {
		let (connection, screen) =
			x11rb::connect(None).map_err(|error| format!("connecting to the X server: {error}"))?;
		let screen = &connection.setup().roots[screen];
		let (root, black) = (screen.root, screen.black_pixel);
		let atom = |name: &[u8]| -> Result<u32, String> {
			let failed = |error: &dyn std::fmt::Display| format!("asking the X server for an atom: {error}");
			let cookie = connection.intern_atom(false, name).map_err(|error| failed(&error))?;
			Ok(cookie.reply().map_err(|error| failed(&error))?.atom)
		};
		Ok(Self {
			protocols: atom(b"WM_PROTOCOLS")?,
			delete: atom(b"WM_DELETE_WINDOW")?,
			name: atom(b"_NET_WM_NAME")?,
			utf8: atom(b"UTF8_STRING")?,
			connection,
			root,
			black,
			closed: RefCell::default(),
		})
	}

	fn window(&self, title: &str, width: u32, height: u32) -> Result<u32, x11rb::errors::ReplyOrIdError> {
		let connection = &self.connection;
		let window = connection.generate_id()?;
		connection.create_window(
			x11rb::COPY_DEPTH_FROM_PARENT,
			window,
			self.root,
			0,
			0,
			width.clamp(1, u16::MAX.into()) as u16,
			height.clamp(1, u16::MAX.into()) as u16,
			0,
			WindowClass::INPUT_OUTPUT,
			0,
			&CreateWindowAux::new()
				.background_pixel(self.black)
				.event_mask(EventMask::STRUCTURE_NOTIFY),
		)?;
		connection.change_property8(
			PropMode::REPLACE,
			window,
			AtomEnum::WM_NAME,
			AtomEnum::STRING,
			title.as_bytes(),
		)?;
		connection.change_property8(PropMode::REPLACE, window, self.name, self.utf8, title.as_bytes())?;
		connection.change_property32(
			PropMode::REPLACE,
			window,
			self.protocols,
			AtomEnum::ATOM,
			&[self.delete],
		)?;
		connection.map_window(window)?;
		connection.flush()?;
		Ok(window)
	}

	/// Take every event the server has sent.
	fn drain(&self) {
		while let Ok(Some(event)) = self.connection.poll_for_event() {
			if let Event::ClientMessage(message) = event
				&& message.format == 32
				&& message.type_ == self.protocols
				&& message.data.as_data32()[0] == self.delete
			{
				self.closed.borrow_mut().push(message.window);
			}
		}
	}
}

impl Events {
	pub(crate) fn new() -> Result<Self, String> {
		let mut fds = [0; 2];
		// SAFETY: `fds` holds the two descriptors `pipe2` writes.
		if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
			return Err(format!("creating the wake pipe: {}", std::io::Error::last_os_error()));
		}
		// SAFETY: `pipe2` just opened both, and nothing else owns them.
		let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
		Ok(Self {
			wake: read,
			waker: Waker(Arc::new(write)),
			registry: Registry::default(),
			display: None,
		})
	}

	pub(crate) fn waker(&self) -> Waker {
		self.waker.clone()
	}

	/// Where a plugin registers the descriptors and timers it needs served.
	pub(crate) fn registry(&self) -> Registry {
		self.registry.clone()
	}

	/// Whether a plugin has descriptors or timers for [`pump`](Self::pump) to serve.
	pub(crate) fn serving(&self) -> bool {
		let watched = self.registry.0.borrow();
		!watched.fds.is_empty() || !watched.timers.is_empty()
	}

	/// Nothing to start: a floating editor brings its own connection.
	pub(crate) fn start(&mut self) -> Result<(), String> {
		Ok(())
	}

	/// Wait for a wake, the X server, a watched descriptor, or a timer, and
	/// hand each descriptor or timer that came due to `fired`.
	pub(crate) fn pump(&mut self, fired: &mut dyn FnMut(Fired)) {
		if let Some(display) = &self.display {
			let _ = display.connection.flush();
		}
		let now = kio::clock::now();
		let (mut polls, timeout) = {
			let watched = self.registry.0.borrow();
			let mut polls = vec![poll(self.wake.as_raw_fd(), libc::POLLIN)];
			if let Some(display) = &self.display {
				polls.push(poll(display.connection.stream().as_raw_fd(), libc::POLLIN));
			}
			polls.extend(watched.fds.iter().map(|(fd, interest)| {
				let mut events = 0;
				if interest.read {
					events |= libc::POLLIN;
				}
				if interest.write {
					events |= libc::POLLOUT;
				}
				poll(*fd, events)
			}));
			let next = watched.timers.iter().map(|timer| timer.due).min();
			(polls, next.map(|due| due.saturating_duration_since(now)))
		};
		// Rounded up, so a timer due in under a millisecond waits for it rather than spinning.
		let timeout = timeout.map_or(-1, |wait| {
			wait.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
		});
		// SAFETY: `polls` holds `polls.len()` initialized entries. An interrupted
		// wait just dispatches nothing this time.
		unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout) };

		let mut drained = [0u8; 64];
		// SAFETY: reads into a live buffer from our own non-blocking pipe, until it is empty.
		while unsafe { libc::read(self.wake.as_raw_fd(), drained.as_mut_ptr().cast(), drained.len()) } > 0 {}
		if let Some(display) = &self.display {
			display.drain();
		}

		// Collected first, so a plugin may change its registrations as it handles them.
		let first = if self.display.is_some() { 2 } else { 1 };
		let mut due: Vec<Fired> = polls[first..]
			.iter()
			.filter(|poll| poll.revents != 0)
			.map(|poll| {
				let interest = Interest {
					read: poll.revents & libc::POLLIN != 0,
					write: poll.revents & libc::POLLOUT != 0,
					error: poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0,
				};
				Fired::Fd(poll.fd, interest)
			})
			.collect();
		let now = kio::clock::now();
		for timer in &mut self.registry.0.borrow_mut().timers {
			if timer.due <= now {
				due.push(Fired::Timer(timer.id));
				// Skips what it missed rather than firing in a burst.
				timer.due = now.saturating_add(timer.period);
			}
		}
		for fired_now in due {
			fired(fired_now);
		}
	}

	/// A titled window of `width` by `height` pixels.
	pub(crate) fn window(&mut self, title: &str, width: u32, height: u32) -> Result<Window, String> {
		let display = match &self.display {
			Some(display) => display.clone(),
			None => self.display.insert(Rc::new(Display::connect()?)).clone(),
		};
		let id = display
			.window(title, width, height)
			.map_err(|error| format!("creating a window: {error}"))?;
		Ok(Window { display, id })
	}
}

fn poll(fd: RawFd, events: libc::c_short) -> libc::pollfd {
	libc::pollfd { fd, events, revents: 0 }
}

/// A top-level window, destroyed when dropped.
pub(crate) struct Window {
	display: Rc<Display>,
	id: u32,
}

impl Window {
	/// The window id a plugin embeds into, as a pointer-sized value.
	pub(crate) fn parent(&self) -> *mut c_void {
		self.id as usize as *mut c_void
	}

	/// The window id, for CLAP.
	pub(crate) fn id(&self) -> u32 {
		self.id
	}

	/// Give the window this size.
	pub(crate) fn resize(&mut self, width: u32, height: u32) {
		let aux = x11rb::protocol::xproto::ConfigureWindowAux::new()
			.width(width)
			.height(height);
		let _ = self.display.connection.configure_window(self.id, &aux);
		let _ = self.display.connection.flush();
	}

	/// Whether the user closed it.
	pub(crate) fn closed(&self) -> bool {
		self.display.closed.borrow().contains(&self.id)
	}
}

impl Drop for Window {
	fn drop(&mut self) {
		self.display.closed.borrow_mut().retain(|id| *id != self.id);
		let _ = self.display.connection.destroy_window(self.id);
		let _ = self.display.connection.flush();
	}
}
