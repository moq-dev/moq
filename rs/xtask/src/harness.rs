#![expect(
	clippy::disallowed_types,
	clippy::disallowed_methods,
	reason = "readiness measures external processes on real sockets"
)]
use crate::{ports, run};
use anyhow::{Result, bail, ensure};
use std::{
	fs,
	net::{TcpListener, UdpSocket},
	path::Path,
	process::{Command, Stdio},
	time::{Duration, Instant},
};

#[derive(usage_rs::Subcommands)]
pub(crate) enum Action {
	Reserve(ports::Reservation),
	Release {
		run: std::path::PathBuf,
		targets: Vec<std::path::PathBuf>,
	},
	Port {
		start: u16,
	},
	Ca,
	Cert {
		name: String,
	},
	Localhost,
	Key,
	Wait {
		url: String,
		seconds: u64,
		pid: Option<u32>,
	},
	Owns {
		pid: u32,
		port: u16,
		transport: String,
	},
	#[cfg(unix)]
	Lock {
		path: std::path::PathBuf,
		fd: i32,
		pid: u32,
		#[usage(required, trailing_var_arg, allow_hyphen_values)]
		command: Vec<String>,
	},
	#[cfg(unix)]
	Spawn {
		program: String,
		#[usage(trailing_var_arg, allow_hyphen_values)]
		args: Vec<String>,
	},
	#[cfg(unix)]
	Stop {
		pid: i32,
		#[usage(long)]
		force: bool,
	},
}

#[derive(usage_rs::Args)]
pub(crate) struct Args {
	#[usage(subcommand)]
	pub(crate) action: Action,
}

impl Args {
	pub(crate) fn run(self) -> Result<()> {
		self.action.run()
	}
}

fn listener(pid: u32, port: u16, udp: bool) -> Result<bool> {
	let mut cmd = Command::new("lsof");
	cmd.args(["-nP", "-a", "-p", &pid.to_string()]);
	if udp {
		cmd.arg(format!("-iUDP:{port}"));
	} else {
		cmd.arg(format!("-iTCP:{port}")).arg("-sTCP:LISTEN");
	}
	Ok(cmd.stdout(Stdio::null()).status()?.success())
}

impl Action {
	pub(crate) fn run(self) -> Result<()> {
		match self {
			Self::Reserve(r) => r.run(),
			Self::Release { run, targets } => ports::release(&run, targets),
			Self::Port { start } => {
				for port in start..=u16::MAX {
					if let Ok(_tcp) = TcpListener::bind(("::", port))
						&& UdpSocket::bind(("::", port)).is_ok()
					{
						println!("{port}");
						return Ok(());
					}
				}
				bail!("no available TCP/UDP port")
			}
			Self::Wait { url, seconds, pid } => {
				let start = Instant::now();
				let budget = Duration::from_secs(seconds);
				while let Some(left) = budget.checked_sub(start.elapsed()) {
					let ready = Command::new("curl")
						.args(["-sf", "--max-time", &left.as_secs_f64().max(0.001).to_string(), &url])
						.stdout(Stdio::null())
						.status()?
						.success();
					if let Some(pid) = pid {
						ensure!(ports::identity(pid)?.is_some(), "process {pid} exited before readiness");
						if ready {
							let authority = url
								.split_once("://")
								.and_then(|(_, rest)| rest.split('/').next())
								.and_then(|host| host.rsplit_once(':'))
								.ok_or_else(|| anyhow::anyhow!("missing port in {url}"))?;
							ensure!(
								listener(pid, authority.1.parse()?, false)?,
								"process {pid} does not own {url}"
							);
						}
					}
					if ready {
						return Ok(());
					}
					std::thread::sleep(Duration::from_millis(if pid.is_some() { 50 } else { 1000 }));
				}
				bail!("timed out waiting for {url}")
			}
			Self::Owns { pid, port, transport } => {
				let extra = matches!(transport.as_str(), "wss" | "tcp" | "tls");
				ensure!(
					listener(pid, port, false)?
						&& listener(pid, port, true)?
						&& (!extra
							|| listener(
								pid,
								port.checked_add(2).ok_or_else(|| anyhow::anyhow!("port overflow"))?,
								false
							)?),
					"relay {pid} does not own its listeners"
				);
				Ok(())
			}
			#[cfg(unix)]
			Self::Spawn { program, args } => {
				use std::os::unix::process::CommandExt;
				Err(Command::new(program).args(args).process_group(0).exec().into())
			}
			#[cfg(unix)]
			Self::Stop { pid, force } => {
				ensure!(pid > 1, "invalid group");
				// SAFETY: callers retain the spawned group leader until they reap it.
				let rc = unsafe { libc::kill(-pid, if force { libc::SIGKILL } else { libc::SIGTERM }) };
				if rc != 0 {
					return Err(std::io::Error::last_os_error().into());
				}
				Ok(())
			}
			#[cfg(unix)]
			Self::Lock { path, fd, pid, command } => lock(&path, fd, pid, command),
			Self::Key => {
				if Path::new("root.jwk").is_file() {
					return Ok(());
				}
				for entry in fs::read_dir(".")? {
					let file = entry?.path();
					if file.extension().is_some_and(|ext| ext == "jwt") {
						fs::remove_file(file)?;
					}
				}
				run(Command::new("cargo").args(["run", "--bin", "moq", "--", "auth", "generate", "--out", "root.jwk"]))
			}
			Self::Ca | Self::Localhost | Self::Cert { .. } => {
				let mut req = Command::new("openssl");
				req.env("OPENSSL_CONF", "ca.cnf").args([
					"req",
					"-newkey",
					"ec",
					"-pkeyopt",
					"ec_paramgen_curve:prime256v1",
					"-nodes",
					"-sha256",
				]);
				if let Self::Cert { name } = self {
					let csr = tempfile::NamedTempFile::new()?;
					run(req
						.args([
							"-subj",
							&format!("/CN={name}"),
							"-keyout",
							&format!("{name}.key"),
							"-out",
						])
						.arg(csr.path()))?;
					let ext = tempfile::NamedTempFile::new()?;
					fs::write(ext.path(), "subjectAltName=DNS:localhost\n")?;
					return run(Command::new("openssl")
						.env("OPENSSL_CONF", "ca.cnf")
						.args(["x509", "-req", "-sha256", "-in"])
						.arg(csr.path())
						.args([
							"-CA",
							"ca.pem",
							"-CAkey",
							"ca.key",
							"-CAcreateserial",
							"-days",
							"14",
							"-extfile",
						])
						.arg(ext.path())
						.args(["-out", &format!("{name}.crt")]));
				}
				if matches!(self, Self::Ca) {
					if Path::new("ca.pem").is_file() && Path::new("ca.key").is_file() {
						return Ok(());
					}
					req.args([
						"-days",
						"365",
						"-subj",
						"/CN=moq cluster CA",
						"-addext",
						"basicConstraints=critical,CA:TRUE",
						"-addext",
						"keyUsage=critical,keyCertSign,cRLSign",
						"-keyout",
						"ca.key",
						"-out",
						"ca.pem",
					]);
				} else {
					req.args([
						"-days",
						"1",
						"-subj",
						"/CN=localhost",
						"-addext",
						"subjectAltName=DNS:localhost,IP:127.0.0.1",
						"-keyout",
						"localhost.key",
						"-out",
						"localhost.crt",
					]);
				}
				fs::write("ca.cnf", "[req]\ndistinguished_name = req_dn\n[req_dn]\n")?;
				run(req.arg("-x509"))
			}
		}
	}
}

#[cfg(unix)]
fn lock(path: &Path, fd: i32, pid: u32, command: Vec<String>) -> Result<()> {
	use std::{
		io::{Read, Write},
		os::{fd::FromRawFd, unix::fs::MetadataExt},
	};
	#[derive(serde::Serialize, serde::Deserialize)]
	struct Holder {
		pid: u32,
		started: String,
		cwd: String,
		command: Vec<String>,
	}
	// SAFETY: dup gives us a new owned descriptor sharing the shell's open file description.
	let copy = unsafe { libc::dup(fd) };
	if copy < 0 {
		return Err(std::io::Error::last_os_error().into());
	}
	// SAFETY: the successful dup above transferred ownership of copy to this process.
	let mut file = unsafe { fs::File::from_raw_fd(copy) };
	let entry = path.symlink_metadata()?;
	let opened = file.metadata()?;
	ensure!(
		entry.is_file() && entry.dev() == opened.dev() && entry.ino() == opened.ino(),
		"{} is not a regular file of its own",
		path.display()
	);
	if let Err(error) = file.try_lock() {
		// scan:allow(error-branch, api): distinguish file lock contention from a failed syscall
		if let fs::TryLockError::Error(error) = error {
			return Err(error.into());
		}
		let mut record = Vec::new();
		Read::by_ref(&mut file).take(65536).read_to_end(&mut record)?;
		let description = if let Ok(h) = serde_json::from_slice::<Holder>(&record) {
			let state = if ports::identity(h.pid)?.is_none() {
				" (exited; a process it started still holds the lock)"
			} else {
				""
			};
			let args = h
				.command
				.iter()
				.map(|s| {
					if s.contains(char::is_whitespace) {
						format!("'{s}'")
					} else {
						s.clone()
					}
				})
				.collect::<Vec<_>>()
				.join(" ");
			format!("PID {}{state}, started {} in {}: {args}", h.pid, h.started, h.cwd)
		} else {
			"an unrecorded holder".into()
		};
		eprintln!("waiting for the benchmark session holding the host lock: {description}");
		file.lock()?;
	}
	use std::io::Seek;
	file.rewind()?;
	file.set_len(0)?;
	let started = String::from_utf8(Command::new("date").args(["-u", "+%FT%TZ"]).output()?.stdout)?;
	serde_json::to_writer(
		&mut file,
		&Holder {
			pid,
			started: started.trim().into(),
			cwd: std::env::current_dir()?.display().to_string(),
			command,
		},
	)?;
	writeln!(file)?;
	Ok(())
}
