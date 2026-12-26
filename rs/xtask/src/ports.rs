use anyhow::{Context, Result, ensure};
use std::{
	collections::HashMap,
	fs::{self, File},
	net::{Ipv4Addr, TcpListener, UdpSocket},
	path::{Path, PathBuf},
	process::Command,
};

#[cfg(test)]
mod test;

#[derive(usage_rs::Args)]
pub(crate) struct Reservation {
	pub(crate) root: PathBuf,
	pub(crate) owner: u32,
	pub(crate) run: PathBuf,
	pub(crate) count: usize,
	#[usage(long, default = "4500")]
	pub(crate) base: u16,
	#[usage(long)]
	pub(crate) cursor: Option<u16>,
	#[usage(long)]
	pub(crate) wanted: Option<u16>,
}

// Use the same identity as worktrees still running the shell allocator.
pub(crate) fn identity(pid: u32) -> Result<Option<String>> {
	let output = Command::new("ps")
		.args(["-o", "state=", "-o", "lstart=", "-p", &pid.to_string()])
		.output()?;
	let row = std::str::from_utf8(&output.stdout)?.trim();
	if row.is_empty() {
		#[cfg(unix)]
		// SAFETY: signal zero checks existence without sending a signal.
		if unsafe { libc::kill(pid.try_into()?, 0) } == 0
			|| std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
		{
			return Ok(Some(String::new()));
		}
		return Ok(None);
	}
	Ok((!row.starts_with('Z')).then(|| {
		row.split_once(char::is_whitespace)
			.map_or("", |(_, time)| time.trim())
			.to_owned()
	}))
}

fn lock(root: &Path, port: u16) -> Result<File> {
	let file = File::options()
		.create(true)
		.append(true)
		.open(root.join(format!(".lock-{port}")))?;
	file.lock()?;
	Ok(file)
}

// Detach before recursive cleanup so interruption cannot leave a half-deleted claim.
fn retire(target: &Path) -> Result<()> {
	let stale = tempfile::tempdir_in(target.parent().context("missing port root")?)?;
	fs::rename(target, stale.path().join("old")).with_context(|| target.display().to_string())?;
	Ok(())
}

// A concurrent scan must see either the entire claim or no claim.
pub(crate) fn release(run: &Path, targets: impl IntoIterator<Item = PathBuf>) -> Result<()> {
	for target in targets {
		let port = target
			.file_name()
			.and_then(|name| name.to_str())
			.context("missing port")?
			.parse()?;
		let _guard = lock(target.parent().context("missing port root")?, port)?;
		ensure!(
			fs::read_to_string(target.join("run"))? == format!("{}\n", run.display()),
			"reservation changed owners"
		);
		retire(&target)?;
	}
	Ok(())
}

/// Check that nothing already binds `port` on loopback TCP or UDP (such as a leaked harness child).
fn available(port: u16) -> bool {
	let addr = (Ipv4Addr::LOCALHOST, port);
	TcpListener::bind(addr).is_ok() && UdpSocket::bind(addr).is_ok()
}

impl Reservation {
	fn validate(&self) -> Result<()> {
		ensure!(self.base >= 1024, "base must be at least 1024");
		if let Some(wanted) = self.wanted {
			ensure!(wanted >= 1024, "wanted must be at least 1024");
		}
		Ok(())
	}

	fn candidates(&self) -> impl Iterator<Item = u16> {
		let base = self.wanted.unwrap_or(self.base);
		let last = self.wanted.unwrap_or_else(|| base.saturating_add(8191));
		let first = self.cursor.filter(|port| (base..=last).contains(port)).unwrap_or(base);
		(first..=last).chain(base..first)
	}

	fn reserve(&self, mut on_visit: impl FnMut(u16), mut available: impl FnMut(u16) -> bool) -> Result<Vec<u16>> {
		ensure!(self.count > 0 && self.count <= 8192, "invalid batch size");
		let start = identity(self.owner)?.context("reservation owner exited")?;
		let mut owners = HashMap::new();
		let mut ports = Vec::new();
		let result = (|| {
			for port in self.candidates() {
				on_visit(port);
				let _guard = lock(&self.root, port)?;
				let target = self.root.join(port.to_string());
				if target.try_exists()? {
					ensure!(
						target.symlink_metadata()?.is_dir(),
						"malformed reservation {}",
						target.display()
					);
					// Older harnesses could be interrupted halfway through removing the claim.
					let pid_file = target.join("pid");
					if pid_file.try_exists()?
						&& let Ok(pid) = fs::read_to_string(&pid_file)
							.with_context(|| pid_file.display().to_string())?
							.trim()
							.parse::<u32>()
					{
						if let std::collections::hash_map::Entry::Vacant(entry) = owners.entry(pid) {
							entry.insert(identity(pid)?);
						}
						if let Some(Some(current)) = owners.get(&pid) {
							let previous = fs::read_to_string(target.join("identity")).unwrap_or_default();
							if current.is_empty() || previous.trim().is_empty() || current == previous.trim() {
								continue;
							}
						}
					}
					retire(&target)?;
				}
				// Probe only after ruling out a live claim so we never race another harness's bind.
				if !available(port) {
					continue;
				}
				let claim = tempfile::tempdir_in(&self.root)?;
				fs::write(claim.path().join("pid"), format!("{}\n", self.owner))?;
				fs::write(claim.path().join("identity"), format!("{start}\n"))?;
				fs::write(claim.path().join("run"), format!("{}\n", self.run.display()))?;
				fs::rename(claim.path(), target)?;
				ports.push(port);
				if ports.len() == self.count {
					return Ok(());
				}
			}
			anyhow::bail!(
				"no free ports for request {:?} under {}",
				self.wanted,
				self.root.display()
			)
		})();
		if result.is_err() {
			release(&self.run, ports.iter().map(|port| self.root.join(port.to_string())))?;
		}
		result?;
		Ok(ports)
	}

	pub(crate) fn run(self) -> Result<()> {
		self.validate()?;
		for port in self.reserve(|_| {}, available)? {
			println!("{port}");
		}
		Ok(())
	}
}
