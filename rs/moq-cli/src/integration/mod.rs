//! Tests that run `moq` as a process.
//!
//! They live in the binary's own test target rather than `tests/`: an integration test
//! makes Cargo compile the whole binary a second time without `cfg(test)`. Instead the
//! test binary runs itself as the CLI, through [`moq`].

mod adapt;
mod auth_serve;
mod echo_shaped;
mod export;
mod files;
mod grant;
mod identities;
mod import;
mod listen;
mod report;
mod rtsp;
mod stack;

/// Set on a child process to run this test binary as `moq` rather than the test harness.
const EXEC: &str = "RUN_AS_MOQ_CLI";

/// The path [`moq`] runs, for a test that builds its own command around it.
fn exe() -> std::path::PathBuf {
	std::env::current_exe().expect("the test binary has a path")
}

/// A `moq` invocation: this test binary, told by [`EXEC`] to run the CLI's `main`.
fn moq() -> tokio::process::Command {
	let mut command = tokio::process::Command::new(exe());
	command.env(EXEC, "1");
	command
}

/// Run the CLI's `main` instead of the test harness when [`moq`] spawned this process.
///
/// Rust's entry point ignores `SIGPIPE` before calling `main`, so this does too: a reader
/// closing stdout then fails the write rather than killing the process. It skips the rest of
/// Rust's startup, so a stack overflow here dies as a bare `SIGSEGV` with no overflow message.
#[ctor::ctor(unsafe)]
fn exec() {
	if std::env::var_os(EXEC).is_none() {
		return;
	}
	#[cfg(unix)]
	// SAFETY: no other thread exists yet to race the disposition change.
	unsafe {
		libc::signal(libc::SIGPIPE, libc::SIG_IGN);
	}
	// The statuses and report a returning or panicking `main` gives.
	let code = match std::panic::catch_unwind(super::main) {
		Ok(Ok(())) => 0,
		Ok(Err(err)) => {
			eprintln!("Error: {err:?}");
			1
		}
		// The panic hook already printed it.
		Err(_) => 101,
	};
	std::process::exit(code);
}
