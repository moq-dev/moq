//! What the `moq-relay` binary prints as it starts, or refuses to.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn relay() -> Command {
	let mut command =
		Command::new(std::env::var_os("CARGO_BIN_EXE_moq-relay").expect("cargo sets CARGO_BIN_EXE_moq-relay"));
	for (name, _) in std::env::vars_os() {
		if name.to_string_lossy().starts_with("MOQ_") {
			command.env_remove(name);
		}
	}
	command.env("RUST_LOG", "info");
	command
}

/// A usage failure is rendered once, without a second `Error:` in front, and exits 2.
#[test]
fn usage_failure_has_one_prefix() {
	for output in [
		relay().arg("--bogus").output().unwrap(),
		relay().env("MOQ_BOGUS", "1").output().unwrap(),
	] {
		let stderr = String::from_utf8(output.stderr).unwrap();
		assert!(stderr.starts_with("error: "), "{stderr}");
		assert_eq!(output.status.code(), Some(2), "{stderr}");
	}
}

/// The internal listener logs its address, and warns only when it is not on loopback.
#[test]
fn internal_listener_warns_off_loopback() {
	for (listen, warns) in [("127.0.0.1:0", false), ("0.0.0.0:0", true)] {
		let mut child = relay()
			.args(["--listen", "127.0.0.1:0", "--listen-tls-generate", "localhost"])
			.args(["--auth-public", "", "--internal-listen", listen])
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.spawn()
			.unwrap();
		// The QUIC line is logged after every listener is bound.
		let mut log = Vec::new();
		for line in BufReader::new(child.stderr.take().unwrap()).lines() {
			let line = line.unwrap();
			let last = line.contains("\"quic\"");
			log.push(line);
			if last {
				break;
			}
		}
		child.kill().unwrap();
		child.wait().unwrap();

		let log = log.join("\n");
		assert!(log.contains("internal") && log.contains("listening"), "{log}");
		assert_eq!(log.contains("not on loopback"), warns, "{log}");
	}
}
