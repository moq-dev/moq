//! Standing in for the relay as a service's main process (`handoff.supervise`).
//!
//! Binary-only: it re-executes this binary and exits with the relay, which no
//! embedder of the library wants.

#[cfg(target_os = "linux")]
pub use imp::supervise;

/// The flag that runs a stand-in, which its relay must not see again.
#[cfg(any(target_os = "linux", test))]
const SUPERVISE_FLAG: &str = "--handoff-supervise";

/// The arguments a stand-in starts its relay with: its own, but for the flag that
/// made it a stand-in.
#[cfg(any(target_os = "linux", test))]
fn relay_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
	let mut positional = false;
	args.into_iter()
		.filter(|arg| {
			if positional {
				return true;
			}
			if arg == "--" {
				positional = true;
				return true;
			}
			let Some(arg) = arg.to_str() else {
				return true;
			};
			!(arg == SUPERVISE_FLAG
				|| arg
					.strip_prefix(SUPERVISE_FLAG)
					.is_some_and(|rest| rest.starts_with('=')))
		})
		.collect()
}

#[cfg(target_os = "linux")]
mod imp {
	use std::io;
	use std::path::{Path, PathBuf};

	use anyhow::Context;
	use moq_relay::handoff::Config;

	/// Stand in for the relay as a service's main process, per `handoff.supervise`:
	/// start the relay as a child with this process's arguments, pass it SIGTERM,
	/// SIGINT, and SIGUSR1 (a heap profile's), forward its readiness, and return its
	/// exit code once it exits. On SIGUSR2 pass it on and return 0 at once, leaving the
	/// relay to drain beside the one that replaces it, or on its own once
	/// `drain_timeout` passes with none taking over. Before the relay is ready, SIGUSR2
	/// stops it instead, as it serves nothing a successor could take.
	///
	/// A service manager takes readiness only from its main process, which the relay
	/// no longer is; it also takes it from nothing else, so a relay left draining can
	/// never speak for the service. That needs a service manager's `NOTIFY_SOCKET`.
	pub async fn supervise(config: &Config) -> anyhow::Result<i32> {
		use std::os::unix::process::ExitStatusExt;

		use tokio::signal::unix::{SignalKind, signal};

		let path = config
			.socket
			.as_ref()
			.context("handoff.supervise needs handoff.socket")?;
		// Before the relay starts, so no signal for it is missed.
		let mut terminate = signal(SignalKind::terminate())?;
		let mut interrupt = signal(SignalKind::interrupt())?;
		let mut profile = signal(SignalKind::user_defined1())?;
		let mut leave = signal(SignalKind::user_defined2())?;

		let exe = std::env::current_exe().context("failed to find this binary")?;
		let mut command = tokio::process::Command::new(exe);
		command
			.args(super::relay_args(std::env::args_os().skip(1)))
			.env("MOQ_HANDOFF_SUPERVISE", "false")
			// Its own process group: a signal to the stand-in's group, such as a terminal's
			// Ctrl-C, reaches the relay once, through `pass`, since a second ends its drain.
			.process_group(0);

		let manager = std::env::var_os("NOTIFY_SOCKET")
			.context("handoff.supervise needs a service manager's NOTIFY_SOCKET (systemd Type=notify)")?;
		let mut name = path.clone().into_os_string();
		name.push(format!(".{}.notify", std::process::id()));
		let name = PathBuf::from(name);
		let _ = std::fs::remove_file(&name);
		let socket =
			tokio::net::UnixDatagram::bind(&name).with_context(|| format!("failed to bind {}", name.display()))?;
		command.env("NOTIFY_SOCKET", &name);
		let notify = Notify { name, socket, manager };

		let mut child = command.spawn().context("failed to start the relay")?;
		let pid = child.id().context("the relay exited at once")? as libc::pid_t;
		tracing::info!(pid, "supervising the relay");

		let mut message = [0; 4096];
		// Whether the relay reported READY, and so listens for SIGUSR2.
		let mut ready = false;
		let code = loop {
			tokio::select! {
				status = child.wait() => {
					let status = status.context("failed to wait for the relay")?;
					tracing::info!(%status, "the relay exited");
					// One a signal ended exits as a shell reports it, 128 plus the signal.
					break status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1);
				}
				Some(()) = terminate.recv() => pass(pid, libc::SIGTERM),
				Some(()) = interrupt.recv() => pass(pid, libc::SIGINT),
				Some(()) = profile.recv() => pass(pid, libc::SIGUSR1),
				Some(()) = leave.recv() => {
					if ready {
						tracing::info!(pid, "leaving the relay to drain beside the one replacing it");
						pass(pid, libc::SIGUSR2);
						break 0;
					}
					tracing::info!(pid, "restarted before the relay was ready; stopping it");
					pass(pid, libc::SIGTERM);
				}
				Ok(len) = notify.socket.recv(&mut message) => {
					let message = &message[..len];
					ready |= std::str::from_utf8(message).is_ok_and(|text| text.lines().any(|line| line == "READY=1"));
					if let Err(err) = notify.forward(message) {
						tracing::warn!(%err, "failed to forward the relay's notification");
					}
				}
			}
		};
		let _ = std::fs::remove_file(&notify.name);
		Ok(code)
	}

	/// Pass `signal` to the relay at `pid`. Not yet reaped, since the wait for it has
	/// not returned, so the pid is still its own.
	fn pass(pid: libc::pid_t, signal: libc::c_int) {
		// SAFETY: kill has no memory-safety preconditions.
		if unsafe { libc::kill(pid, signal) } == -1 {
			tracing::warn!(pid, signal, err = %io::Error::last_os_error(), "failed to signal the relay");
		}
	}

	/// Where a stand-in's relay sends its notifications, and the service manager's
	/// socket they are forwarded to.
	struct Notify {
		name: PathBuf,
		socket: tokio::net::UnixDatagram,
		manager: std::ffi::OsString,
	}

	impl Notify {
		/// Send `message` on to the service manager, as this process's own.
		fn forward(&self, message: &[u8]) -> io::Result<()> {
			use std::os::linux::net::SocketAddrExt;
			let socket = std::os::unix::net::UnixDatagram::unbound()?;
			let manager = self.manager.as_encoded_bytes();
			match manager.strip_prefix(b"@") {
				Some(name) => {
					let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
					socket.send_to_addr(message, &addr)?;
				}
				None => {
					socket.send_to(message, Path::new(&self.manager))?;
				}
			}
			Ok(())
		}
	}
}

/// Never called off Linux, where the config refuses `handoff.supervise`.
#[cfg(not(target_os = "linux"))]
pub async fn supervise(_config: &moq_relay::handoff::Config) -> anyhow::Result<i32> {
	anyhow::bail!("handoff.supervise is Linux-only")
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The relay a stand-in starts sees every argument but the one that made it a
	/// stand-in, including after a `--`, where that spelling is a positional.
	#[test]
	fn a_stand_in_starts_its_relay_without_its_flag() {
		let args = [
			"--handoff-supervise",
			"--handoff-socket=/run/h.sock",
			"--handoff-supervise=true",
			"--handoff-supervisor",
			"relay.toml",
			"--",
			"--handoff-supervise",
		];
		let kept = relay_args(args.map(std::ffi::OsString::from));
		assert_eq!(
			kept,
			[
				"--handoff-socket=/run/h.sock",
				"--handoff-supervisor",
				"relay.toml",
				"--",
				"--handoff-supervise"
			]
		);
	}
}
