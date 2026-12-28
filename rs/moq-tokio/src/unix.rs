//! Unix-domain-socket qmux transport, reachable via the `unix://` URL scheme.
//!
//! Runs the QMux wire format over an `AF_UNIX` stream. Unlike the `tcp://`
//! transport, the kernel reports the connecting process's credentials
//! (`SO_PEERCRED` / `LOCAL_PEERCRED`), so a server can authenticate the peer's
//! uid/gid/pid without a shared secret. Unix-only.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{fs, io};

use url::Url;

/// The QMux wire-format version both ends speak. Fixed (not negotiated) since a
/// raw stream has no TLS ALPN to carry it.
const WIRE_VERSION: qmux::Version = qmux::Version::QMux01;

/// Plaintext Unix-socket qmux listener settings, with an optional
/// peer-credential allowlist.
///
/// Flattened onto [`crate::listen::Config::unix`].
// The derived arg group is named after the struct, so it needs an explicit id to
// stay unique across the flattened sections.
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// Bind a plaintext qmux Unix-socket listener at this path.
	#[usage(
		long = "listen-unix-bind",
		name = "listen-unix-bind",
		env = "MOQ_LISTEN_UNIX_BIND",
		setting = "listen.unix.bind"
	)]
	#[usage(value_hint = usage_rs::ValueHint::AnyPath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bind: Option<PathBuf>,

	/// Peer-credential allowlist. An empty allowlist enforces nothing, so the
	/// parent directory's permissions are the only filesystem gate.
	#[usage(flatten)]
	#[serde(default, skip_serializing_if = "Allow::is_empty")]
	pub allow: Allow,

	/// The released `--server-unix-*` spellings and their env vars, folded in by
	/// [`Config::resolved`].
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) legacy: Legacy,
}

/// The `--server-unix-*` flags from before the accept side was named `listen`.
///
/// Separate args rather than Usage aliases, since an alias renames the flag but
/// leaves its env var behind.
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct Legacy {
	#[usage(
		long = "server-unix-bind",
		name = "server-unix-bind",
		env = "MOQ_SERVER_UNIX_BIND",
		hide = true
	)]
	bind: Option<PathBuf>,

	#[usage(
		long = "server-unix-allow-uid",
		name = "server-unix-allow-uid",
		env = "MOQ_SERVER_UNIX_ALLOW_UID",
		delimiter = ',',
		hide = true
	)]
	uid: Vec<u32>,

	#[usage(
		long = "server-unix-allow-gid",
		name = "server-unix-allow-gid",
		env = "MOQ_SERVER_UNIX_ALLOW_GID",
		delimiter = ',',
		hide = true
	)]
	gid: Vec<u32>,

	#[usage(
		long = "server-unix-allow-pid",
		name = "server-unix-allow-pid",
		env = "MOQ_SERVER_UNIX_ALLOW_PID",
		delimiter = ',',
		hide = true
	)]
	pid: Vec<i32>,
}

impl Config {
	/// The released spellings in use, each paired with what replaced it. Reached
	/// through [`crate::listen::Config::deprecated`].
	pub(crate) fn deprecated(&self) -> crate::cli::Deprecated {
		let legacy = &self.legacy;
		let mut found = crate::cli::Deprecated::default();

		for (used, old, env, new) in [
			(
				legacy.bind.is_some(),
				"--server-unix-bind",
				"MOQ_SERVER_UNIX_BIND",
				"--listen-unix-bind / MOQ_LISTEN_UNIX_BIND",
			),
			(
				!legacy.uid.is_empty(),
				"--server-unix-allow-uid",
				"MOQ_SERVER_UNIX_ALLOW_UID",
				"--listen-unix-allow-uid / MOQ_LISTEN_UNIX_ALLOW_UID",
			),
			(
				!legacy.gid.is_empty(),
				"--server-unix-allow-gid",
				"MOQ_SERVER_UNIX_ALLOW_GID",
				"--listen-unix-allow-gid / MOQ_LISTEN_UNIX_ALLOW_GID",
			),
			(
				!legacy.pid.is_empty(),
				"--server-unix-allow-pid",
				"MOQ_SERVER_UNIX_ALLOW_PID",
				"--listen-unix-allow-pid / MOQ_LISTEN_UNIX_ALLOW_PID",
			),
		] {
			if used {
				found.flag(old, Some(env), new);
			}
		}
		found
	}
}

/// Peer-credential allowlist for a `unix://` listener.
///
/// The kernel reports the connecting process's credentials. Each populated list
/// constrains the corresponding credential (AND across the three, OR within
/// each); all empty means no check.
#[derive(usage_rs::Args, Clone, PartialEq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Allow {
	/// Allowed peer user IDs. Empty means any uid.
	#[usage(
		long = "listen-unix-allow-uid",
		name = "listen-unix-allow-uid",
		env = "MOQ_LISTEN_UNIX_ALLOW_UID",
		delimiter = ',',
		setting = "listen.unix.allow.uid"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub uid: Vec<u32>,

	/// Allowed peer group IDs. Empty means any gid.
	#[usage(
		long = "listen-unix-allow-gid",
		name = "listen-unix-allow-gid",
		env = "MOQ_LISTEN_UNIX_ALLOW_GID",
		delimiter = ',',
		setting = "listen.unix.allow.gid"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub gid: Vec<u32>,

	/// Allowed peer PIDs. Empty means any pid; a populated list rejects peers
	/// whose PID the platform doesn't report.
	#[usage(
		long = "listen-unix-allow-pid",
		name = "listen-unix-allow-pid",
		env = "MOQ_LISTEN_UNIX_ALLOW_PID",
		delimiter = ',',
		setting = "listen.unix.allow.pid"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pid: Vec<i32>,
}

impl Allow {
	/// Whether any field is populated (i.e. the allowlist enforces something).
	pub(crate) fn is_empty(&self) -> bool {
		self.uid.is_empty() && self.gid.is_empty() && self.pid.is_empty()
	}

	/// Whether `cred` satisfies every populated field (AND across fields, OR
	/// within a field). A required pid is unsatisfiable when the platform
	/// reports none.
	fn permits(&self, cred: &PeerCred) -> bool {
		let uid_ok = self.uid.is_empty() || self.uid.contains(&cred.uid);
		let gid_ok = self.gid.is_empty() || self.gid.contains(&cred.gid);
		let pid_ok = self.pid.is_empty() || cred.pid.is_some_and(|pid| self.pid.contains(&pid));
		uid_ok && gid_ok && pid_ok
	}
}

/// Errors specific to the Unix-domain-socket qmux transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The socket failed to bind, accept, connect, or chmod.
	#[error(transparent)]
	Io(#[from] io::Error),

	/// The `unix://` URL had no socket path.
	#[error("missing socket path in unix:// URL")]
	MissingPath,

	/// The qmux handshake failed while dialing.
	#[error("qmux connect failed: {0}")]
	Connect(String),

	/// The qmux handshake failed while accepting.
	#[error("qmux accept failed: {0}")]
	Accept(String),

	/// The bind path already exists and is not a socket, so we refuse to unlink it.
	#[error("refusing to replace existing non-socket file at {0}")]
	NotASocket(PathBuf),
}

type Result<T> = std::result::Result<T, Error>;

/// Credentials of a connected Unix-socket peer.
///
/// `pid` is `None` on platforms that don't report it (e.g. some macOS versions);
/// `uid`/`gid` are always available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PeerCred {
	/// The peer process's effective user ID.
	pub uid: u32,
	/// The peer process's effective group ID.
	pub gid: u32,
	/// The peer process's PID, if the platform reports it.
	pub pid: Option<i32>,
}

/// Dial a `unix://<path>` URL, advertising `protocols` for in-band ALPN
/// negotiation. Returns a qmux session over the socket.
///
/// The path is taken from the URL path, so use a triple slash for an absolute
/// path: `unix:///run/moq/internal.sock`.
pub(crate) async fn connect(url: Url, protocols: &[&str], session: &qmux::Config) -> Result<qmux::Session> {
	let path = socket_path(&url).ok_or(Error::MissingPath)?;
	tracing::debug!(peer = %crate::connect::Endpoint(&url), "connecting via Unix socket");
	let mut config = session.clone();
	config.version = WIRE_VERSION;
	config.protocol = qmux::Protocol::Negotiate(protocols.iter().map(|p| (*p).to_owned()).collect());
	qmux::unix::connect(path, config)
		.await
		.map(crate::spawn_qmux)
		.map_err(|err| Error::Connect(crate::error::message(err)))
}

fn socket_path(url: &Url) -> Option<PathBuf> {
	let path = url.path();
	if path.is_empty() {
		None
	} else {
		Some(PathBuf::from(path))
	}
}

/// Listens for incoming qmux connections on a Unix domain socket.
///
/// Credentials are checked against the server's allowlist before the qmux handshake.
/// The socket file is removed on drop when this listener bound it.
pub(crate) struct Listener {
	listener: tokio::net::UnixListener,
	path: PathBuf,
	/// Whether this listener bound the socket file, and so removes it on drop.
	owned: bool,
	protocols: Vec<String>,
	health: crate::accept::Health,
	/// The settings each accepted qmux session starts with.
	session: qmux::Config,
	/// The sockets whose handshakes have not finished.
	pre_handshake: crate::source::Limit,
}

impl Listener {
	/// Bind a Unix socket at `path`, replacing a stale socket file left by a
	/// previous run.
	///
	/// Refuses to unlink the path if it exists and is not a socket, to avoid
	/// clobbering an unrelated file.
	pub(crate) async fn bind(path: impl AsRef<Path>) -> Result<Self> {
		let path = path.as_ref().to_path_buf();
		let at_path = |err| crate::error::bind(path.display(), err);

		// A leftover socket from a crashed run would make bind() fail with
		// EADDRINUSE, so unlink it first. Anything that isn't a socket we leave
		// alone and error out.
		match fs::symlink_metadata(&path) {
			Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path).map_err(at_path)?,
			Ok(_) => return Err(Error::NotASocket(path)),
			Err(err) if err.kind() == io::ErrorKind::NotFound => {}
			Err(err) => return Err(at_path(err).into()),
		}

		let listener = tokio::net::UnixListener::bind(&path).map_err(at_path)?;
		Ok(Self {
			listener,
			path,
			owned: true,
			protocols: Vec::new(),
			health: crate::accept::Health::new("unix"),
			session: crate::qmux_default(),
			pre_handshake: crate::source::Limit::pre_handshake_shared(),
		})
	}

	/// Serve a listening socket the caller bound at `path`, such as one taken over
	/// from the process this one replaces. The path stays the caller's, so it is
	/// left in place on drop.
	pub(crate) fn from_std(listener: std::os::unix::net::UnixListener, path: impl AsRef<Path>) -> Result<Self> {
		listener.set_nonblocking(true)?;
		Ok(Self {
			listener: tokio::net::UnixListener::from_std(listener)?,
			path: path.as_ref().to_path_buf(),
			owned: false,
			protocols: Vec::new(),
			health: crate::accept::Health::new("unix"),
			session: crate::qmux_default(),
			pre_handshake: crate::source::Limit::pre_handshake_shared(),
		})
	}

	/// Report into `health` instead of the one this listener made for itself.
	///
	/// For an owner that has to hand the handle out *before* the listener exists:
	/// [`crate::Server`] binds these lazily (they bind asynchronously), but an embedder
	/// registering them with a metrics endpoint does so at startup.
	pub(crate) fn with_accept_health(mut self, health: crate::accept::Health) -> Self {
		self.health = health;
		self
	}

	/// Open each accepted session with `quic`'s windows and stream count, the `[quic]`
	/// section, rather than its defaults.
	pub(crate) fn with_quic(mut self, quic: &crate::quic::Resolved) -> Self {
		self.session = crate::qmux_config(quic);
		self
	}

	/// Advertise these application protocols (moq ALPNs) for in-band negotiation,
	/// in preference order. The first server entry the client also offers wins.
	pub(crate) fn with_protocols<I, S>(mut self, protocols: I) -> Self
	where
		I: IntoIterator<Item = S>,
		S: Into<String>,
	{
		self.protocols = protocols.into_iter().map(Into::into).collect();
		self
	}

	/// Set the socket file's permission bits (e.g. `0o660`).
	pub(crate) fn set_mode(&self, mode: u32) -> Result<()> {
		fs::set_permissions(&self.path, fs::Permissions::from_mode(mode))?;
		Ok(())
	}

	/// Accept a socket and return its independently driven qmux handshake.
	pub(crate) async fn accept_pending(
		&self,
		allow: Option<&Allow>,
	) -> impl Future<Output = Result<(qmux::Session, PeerCred)>> + use<> {
		let (stream, permit) = self.accept_socket().await;
		let allow = allow.cloned();
		let mut config = self.session.clone();
		config.version = WIRE_VERSION;
		config.protocol = qmux::Protocol::Negotiate(self.protocols.clone());
		async move {
			// Released once the handshake ends, however it does.
			let _permit = permit;
			let cred = stream.peer_cred()?;
			let cred = PeerCred {
				uid: cred.uid(),
				gid: cred.gid(),
				pid: cred.pid(),
			};
			// Qmux negotiates in-band, so enforce credentials before it can read or
			// write any bytes, rather than after it returns a session.
			if let Some(allow) = &allow
				&& !allow.permits(&cred)
			{
				return Err(io::Error::new(
					io::ErrorKind::PermissionDenied,
					format!(
						"unix peer outside allow list: uid={}, gid={}, pid={:?}",
						cred.uid, cred.gid, cred.pid
					),
				)
				.into());
			}
			let session = qmux::unix::accept(stream, config)
				.await
				.map(crate::spawn_qmux)
				.map_err(|err| Error::Accept(crate::error::message(err)))?;
			Ok((session, cred))
		}
	}

	/// The `accept(2)` half: keep asking until a connection comes back within the bound on
	/// unfinished handshakes, closing those past it.
	async fn accept_socket(&self) -> (tokio::net::UnixStream, crate::source::Permit) {
		loop {
			match self.listener.accept().await {
				Ok((stream, _addr)) => {
					self.health.accepted();
					match self.pre_handshake.enter(None) {
						Ok(permit) => return (stream, permit),
						Err(err) => tracing::debug!(%err, "dropped a Unix connection before its handshake"),
					}
				}
				Err(err) => {
					if let Some(delay) = self.health.failed(&err) {
						kio::clock::sleep(delay).await;
					}
				}
			}
		}
	}
}

impl Drop for Listener {
	fn drop(&mut self) {
		// Best-effort: don't leave a stale socket file behind.
		if self.owned {
			let _ = fs::remove_file(&self.path);
		}
	}
}

#[cfg(test)]
mod legacy_tests {
	use super::*;
	#[derive(usage_rs::Cli)]
	#[usage(unknown_flags = "error", args_override_self = false)]
	#[usage(settings)]
	struct Cli {
		#[usage(flatten)]
		unix: Config,
	}

	fn parse(args: &[&str]) -> Config {
		let argv = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
		Cli::parse_from(&argv).unwrap().unix
	}

	/// The released `--server-unix-*` spellings parse so the process can name their
	/// replacements, and configure nothing.
	///
	/// The allowlist is the sharp one: the three credential lists are ANDed, so a
	/// released `uid` quietly dropped next to a canonical `gid` would *widen* access
	/// from one user to a whole group. Refusing the command line outright is the
	/// only answer that can't get that wrong.
	#[test]
	fn released_spellings_are_reported_not_applied() {
		let config = parse(&["--server-unix-bind", "/tmp/moq.sock", "--server-unix-allow-uid", "501"]);
		assert_eq!(config.bind, None);
		assert!(config.allow.uid.is_empty());

		let reported = config.deprecated().to_string();
		assert!(
			reported.contains("--server-unix-bind / MOQ_SERVER_UNIX_BIND -> --listen-unix-bind / MOQ_LISTEN_UNIX_BIND"),
			"{reported}"
		);
		assert!(reported.contains("--server-unix-allow-uid"), "{reported}");
	}

	/// A canonical flag next to a released one does not excuse it.
	#[test]
	fn a_canonical_spelling_does_not_excuse_a_released_one() {
		let config = parse(&[
			"--listen-unix-bind",
			"/tmp/new.sock",
			"--server-unix-bind",
			"/tmp/old.sock",
		]);
		assert_eq!(config.bind, Some(PathBuf::from("/tmp/new.sock")));
		assert!(config.deprecated().to_string().contains("--server-unix-bind"));
	}

	/// The canonical allowlist, which is what `--help` teaches.
	#[test]
	fn canonical_allowlist_applies() {
		let config = parse(&["--listen-unix-allow-gid", "20", "--listen-unix-allow-uid", "501"]);
		assert!(config.deprecated().is_empty());
		assert_eq!(config.allow.uid, vec![501]);
		assert_eq!(config.allow.gid, vec![20]);
	}
}

#[cfg(test)]
mod test;
