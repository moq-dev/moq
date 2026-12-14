//! Report a fatal signal before a core dump can delay EOF on the host pipe.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicPtr, Ordering};

use super::Response;

const SIGNALS: &[(libc::c_int, &str)] = &[
	(libc::SIGSEGV, "SIGSEGV"),
	(libc::SIGABRT, "SIGABRT"),
	(libc::SIGBUS, "SIGBUS"),
	(libc::SIGILL, "SIGILL"),
	(libc::SIGFPE, "SIGFPE"),
];

struct Reports {
	fd: RawFd,
	frames: Vec<(libc::c_int, Vec<u8>)>,
}

static REPORTS: AtomicPtr<Reports> = AtomicPtr::new(std::ptr::null_mut());

pub(super) fn install(output: File) -> io::Result<&'static File> {
	let mut frames = Vec::new();
	for &(signal, name) in SIGNALS {
		let mut frame = Vec::new();
		Response::Failed {
			message: format!("the plugin crashed ({name})"),
		}
		.write(&mut frame)?;
		frames.push((signal, frame));
	}

	// serve owns the host process. Keep the descriptor and frames valid for
	// handlers on any plugin thread, including during process teardown.
	let output = Box::leak(Box::new(output));
	let reports = Box::new(Reports {
		fd: output.as_raw_fd(),
		frames,
	});
	REPORTS.store(Box::into_raw(reports), Ordering::Release);

	// SAFETY: the stack stays allocated for the host thread's lifetime. The
	// kernel copies the initialized action and mask during each sigaction.
	unsafe {
		let stack = vec![0u8; libc::SIGSTKSZ].leak();
		let mut alt: libc::stack_t = std::mem::zeroed();
		alt.ss_sp = stack.as_mut_ptr().cast();
		alt.ss_size = stack.len();
		if libc::sigaltstack(&alt, std::ptr::null_mut()) != 0 {
			return Err(io::Error::last_os_error());
		}

		let mut action: libc::sigaction = std::mem::zeroed();
		action.sa_sigaction = report as *const () as libc::sighandler_t;
		action.sa_flags = libc::SA_ONSTACK;
		libc::sigemptyset(&mut action.sa_mask);
		for &(signal, _) in SIGNALS {
			if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
				return Err(io::Error::last_os_error());
			}
		}
	}
	Ok(output)
}

extern "C" fn report(signal: libc::c_int) {
	// SAFETY: install publishes immutable, process-lifetime storage before
	// registering this handler. Use only async-signal-safe calls here.
	unsafe {
		let reports = &*REPORTS.load(Ordering::Acquire);
		for (number, frame) in &reports.frames {
			if *number == signal {
				libc::write(reports.fd, frame.as_ptr().cast(), frame.len());
				break;
			}
		}
		// The signal is blocked until we return. Deliver it again with its
		// normal disposition so the OS can still produce a core dump.
		libc::signal(signal, libc::SIG_DFL);
		libc::raise(signal);
	}
}
