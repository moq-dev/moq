//! Terminal input stays on the playback future. Dropping it cancels the read
//! before restoring the line discipline, even while waiting for the first key.

use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;

use super::Pane;

pub(super) struct Console {
	stderr: Option<OwnedFd>,
	input: Option<(AsyncFd<OwnedFd>, libc::termios)>,
}

impl Console {
	pub fn open() -> io::Result<Self> {
		let input = if io::stdin().is_terminal() {
			let stdin = io::stdin().as_fd().try_clone_to_owned()?;
			// SAFETY: AsyncFd owns this descriptor until deregistration.
			let fd = unsafe { AsyncFd::register_with_interest(stdin, tokio::io::Interest::READABLE)? };
			// SAFETY: tcgetattr initializes the whole value on success. Only stdin
			// is changed, and the original attributes are retained for Drop.
			unsafe {
				let mut attrs = std::mem::MaybeUninit::uninit();
				if libc::tcgetattr(libc::STDIN_FILENO, attrs.as_mut_ptr()) != 0 {
					return Err(io::Error::last_os_error());
				}
				let original = attrs.assume_init();
				let mut raw = original;
				libc::cfmakeraw(&mut raw);
				raw.c_oflag = original.c_oflag;
				// An empty read must never park the runtime on stale readiness.
				raw.c_cc[libc::VMIN] = 0;
				raw.c_cc[libc::VTIME] = 0;
				if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
					return Err(io::Error::last_os_error());
				}
				Some((fd, original))
			}
		} else {
			None
		};
		let mut console = Self { input, stderr: None };
		// ALSA and libva can print directly to fd 2, bypassing tracing and
		// overwriting cells the next frame's diff will leave untouched.
		if io::stderr().is_terminal() {
			let original = io::stderr().as_fd().try_clone_to_owned()?;
			let null = std::fs::File::options().write(true).open("/dev/null")?;
			// SAFETY: dup2 atomically replaces standard error with a writable
			// descriptor. The owned copy keeps the original open until Drop.
			if unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
				return Err(io::Error::last_os_error());
			}
			console.stderr = Some(original);
		}
		Ok(console)
	}

	pub async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
		let Some((fd, _)) = &self.input else {
			return std::future::pending().await;
		};
		loop {
			let mut ready = fd.readable().await?;
			// SAFETY: the buffer is writable for its length, stdin stays open,
			// and VMIN and VTIME are both zero for this guard's lifetime.
			let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
			if n < 0 {
				return Err(io::Error::last_os_error());
			}
			if n > 0 || ready.ready().is_read_closed() {
				return Ok(n as usize);
			}
			ready.clear_ready();
		}
	}
}

impl Drop for Console {
	fn drop(&mut self) {
		if let Some(original) = &self.stderr {
			// SAFETY: the saved descriptor remains open for this call.
			unsafe {
				libc::dup2(original.as_raw_fd(), libc::STDERR_FILENO);
			}
		}
		if let Some((_, original)) = &self.input {
			// SAFETY: restore the attributes saved from this terminal in open.
			unsafe {
				libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, original);
			}
		}
	}
}

pub(super) fn size() -> io::Result<Pane> {
	// SAFETY: TIOCGWINSZ writes a winsize to the supplied pointer on success.
	let size = unsafe {
		let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
		if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) != 0 {
			return Err(io::Error::last_os_error());
		}
		size.assume_init()
	};
	Ok(Pane::new(size.ws_col, size.ws_row, size.ws_xpixel, size.ws_ypixel))
}
