//! A debug `moq` fits the 1 MiB main-thread stack Windows gives every process.
//!
//! The pipelines run on the main thread, so every poll frame from `main` down to the
//! decoder stacks there, and a debug build gives each frame room for every temporary.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

const TIMEOUT: Duration = Duration::from_secs(30);
const BBB: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");

/// Listening generates a TLS certificate at startup, the deepest setup path, and the stdin
/// import then runs its decoder to EOF on the main thread.
#[tokio::test]
async fn a_listening_import_fits_a_one_mebibyte_main_stack() {
	let moq = std::env::var_os("CARGO_BIN_EXE_moq").expect("cargo sets CARGO_BIN_EXE_moq");
	// Windows already gives the main thread 1 MiB; elsewhere the limit comes from RLIMIT_STACK.
	#[cfg(windows)]
	let mut command = tokio::process::Command::new(moq);
	#[cfg(not(windows))]
	let mut command = {
		let mut command = tokio::process::Command::new("sh");
		command.args(["-c", r#"ulimit -s 1024 && exec "$0" "$@""#]).arg(moq);
		// Linux caps argv plus environment at a quarter of the stack limit (256 KiB here), which a
		// dev shell's environment alone can exceed, so the child gets only PATH.
		command.env_clear();
		if let Some(path) = std::env::var_os("PATH") {
			command.env("PATH", path);
		}
		command
	};
	// Windows needs its system variables (Winsock reads `SystemRoot`), so drop only what
	// reconfigures the child: the test-only host clock guards, logging, and any `MOQ_*` setting.
	#[cfg(windows)]
	{
		command.env_remove("KIO_DENY_HOST_TIMERS");
		command.env_remove("KIO_DENY_HOST_WALL");
		command.env_remove("RUST_LOG");
		for (var, _) in std::env::vars_os() {
			if var.to_string_lossy().starts_with("MOQ_") {
				command.env_remove(var);
			}
		}
	}
	let mut child = command
		.args([
			"--listen",
			"127.0.0.1:0",
			"--listen-tls-generate",
			"localhost",
			"--auth-public",
			"",
			"--broadcast",
			"demo.hang",
			"import",
			"--linger",
			"0s",
			"ts",
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.expect("spawn moq");

	// Written beside the wait, which drains stderr, so a chatty child never blocks the write.
	let mut stdin = child.stdin.take().expect("stdin");
	let write = async move { stdin.write_all(BBB).await };
	let (output, written) = kio::clock::timeout(TIMEOUT, async { tokio::join!(child.wait_with_output(), write) })
		.await
		.expect("moq exits at stdin EOF");
	let output = output.expect("wait for moq");
	// Checked before the write, so a child that dies early reports why instead of a broken pipe.
	assert!(
		output.status.success(),
		"moq exited with {}: {}",
		output.status,
		String::from_utf8_lossy(&output.stderr)
	);
	written.expect("write stdin");
}
