//! Integration tests of the `moq` commands.
//!
//! They live in the binary's own test target rather than `tests/`: an integration test
//! makes Cargo compile the whole binary a second time without `cfg(test)`. Instead the
//! test binary runs itself as the CLI, through [`moq`].

mod adapt;
mod auth_serve;
mod export;
mod files;
mod grant;
mod identities;
mod import;
mod listen;
mod report;
mod rtsp;
mod stack;
mod testsrc;

/// Media that has crossed each worker thread, in pictures and sample frames.
#[derive(Default)]
pub(crate) struct Progress {
	pub encoded: u64,
	pub captured: u64,
	pub flushed: bool,
	pub presented: u64,
	pub mixed: u64,
}

tokio::task_local! {
	/// Only the in-process test with a manual clock observes these steps.
	pub(crate) static PROGRESS: kio::Shared<Progress>;
}

pub(crate) fn progress(update: impl FnOnce(&mut Progress)) {
	let _ = PROGRESS.try_with(|state| update(&mut state.lock()));
}

/// The arguments for dialing a running test relay from a subprocess.
struct Relay {
	url: String,
	fingerprint: String,
}

impl Relay {
	async fn start(mut config: moq_relay::Config) -> Self {
		kio::clock::host_time(); // real sockets and processes
		moq_tokio::crypto::install_default();
		config.cache.pins = Some((1u64 << 20).into());
		let fixture = moq_relay::TestRelay::start(config).await.unwrap();
		let ready = fixture.relay.ready();
		tokio::spawn(fixture.relay.run());
		ready.wait().await.expect("relay ready");
		Self {
			url: fixture.url.to_string(),
			fingerprint: fixture.fingerprint,
		}
	}

	fn connect(&self) -> [String; 2] {
		[
			format!("--connect={}", self.url),
			format!("--connect-tls-fingerprint={}", self.fingerprint),
		]
	}
}

/// Set on a child process to run this test binary as `moq` rather than the test harness.
pub(crate) const EXEC: &str = "RUN_AS_MOQ_CLI";

/// The path [`moq`] runs, for a test that builds its own command around it.
fn exe() -> std::path::PathBuf {
	std::env::current_exe().expect("the test binary has a path")
}

/// A `moq` invocation: this test binary, told by [`EXEC`] to run the CLI's `main`.
fn moq() -> tokio::process::Command {
	let mut command = tokio::process::Command::new(exe());
	command.env(EXEC, "1").kill_on_drop(true);
	// Neither the harness's clock guards nor local CLI settings belong to the child.
	command.env_remove("KIO_DENY_HOST_TIMERS");
	command.env_remove("KIO_DENY_HOST_WALL");
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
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
