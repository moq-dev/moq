//! Handing a relay's sockets to the relay that replaces it.
//!
//! An upgrade starts the new relay beside the old one rather than after it. With
//! `handoff.socket` set, a starting relay first connects to that Unix socket. When
//! an older relay answers, the new one takes every listening socket the old one
//! holds by file descriptor instead of binding its own: nothing queued on them is
//! lost, and the QUIC port's reuseport group keeps the numbering its connection IDs
//! name (see
#![cfg_attr(target_os = "linux", doc = "[`kuic_sock::shard`]).")]
#![cfg_attr(not(target_os = "linux"), doc = "`kuic_sock::shard`).")]
//! The new relay then serves, takes every new QUIC handshake, and tells the old
//! one, which stops accepting and drains: each session gets a GOAWAY and stays
//! until it leaves or the drain deadline passes. A cluster
//! peer that redials (see [`moq_tokio::Restart::Handoff`]) reaches the new relay, so the
//! drain no longer waits on inbound peers.
//!
//! A session that ignores its GOAWAY stays on the old relay after those peers left it,
//! so the two relays link as cluster peers until the old one exits, and routes cross
//! between them as between any two nodes. The new relay opens the link before it serves, and
//! holds back only its word that it serves until it has the old one's routes: a peer the
//! drain moves over finds there what it was reading. Serving never waits for them, and a link
//! that fails or takes longer than `drain_timeout` holds up nothing, so neither does a wedged
//! predecessor. The link closes once the old relay's accepted sessions have left and nothing reads through it.
//!
//! The two relays share the node's stats name for the length of the drain, and nothing
//! else: each routes under its own Relay ID, which is what lets routes cross. Each
//! serves its own sessions on its own origin, so a session is counted and named by
//! the one that holds it. The new relay holds its stats broadcast back until the old
//! one exits, so the node's broadcast has one identity at a time and the old one's
//! last counters are read before the new one replaces it. The link leaves the old one's
//! stats out: a collector reading them through it would hold the drain to its deadline.
//!
//! A relay with a predecessor still serving beside it refuses a successor: the
//! group has room for two generations. Either relay exiting leaves the other's
//! sessions alone, since each holds every socket. A successor that dies while its
//! predecessor still drains hands new handshakes back to it, and the next successor
//! takes over from it.
//!
//! # Protocol
//!
//! Over the stream socket, the old relay sends a big-endian `u32` length and a JSON
//! hello, then one byte per batch of at most
#![cfg_attr(target_os = "linux", doc = "[`kuic_sock::fd::MAX`] descriptors,")]
#![cfg_attr(not(target_os = "linux"), doc = "`kuic_sock::fd::MAX` descriptors,")]
//! each batch attached to its byte, in the order the hello lists them. When the hello
//! says so, one more byte follows with one end of a socket pair to run the link over;
//! a relay from before the link never reads it. The new relay answers with one byte
//! once it serves and has the old one's routes, and both hold the connection open: its end is how each learns the
//! other exited. Both check that the peer runs as the same user.

#[cfg(target_os = "linux")]
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

mod supplied;
pub(crate) use supplied::Supplied;

/// Handing this relay's sockets to the relay that replaces it. Linux only.
#[derive(usage_rs::Args, Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct Config {
	/// A Unix socket where this relay serves its sockets to the relay that replaces
	/// it, and where it first looks for the relay it replaces. Unset disables handoff.
	/// Refuses `runtime.workers = "shared"`, since the QUIC port is handed on as a reuseport group.
	#[usage(
		long = "handoff-socket",
		name = "handoff-socket",
		env = "MOQ_HANDOFF_SOCKET",
		setting = "handoff.socket"
	)]
	#[usage(value_hint = usage_rs::ValueHint::AnyPath)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub socket: Option<PathBuf>,

	/// Run the relay as the child of a process that stands in for it as a service's
	/// main process. The stand-in passes SIGTERM and SIGINT on, forwards readiness, and
	/// exits with the relay; on SIGUSR2 it exits at once and leaves the relay running,
	/// which drains anyway if no successor takes over within `drain_timeout`.
	/// A systemd unit with `KillMode=process` and `RestartKillSignal=SIGUSR2` then
	/// restarts by starting the next relay beside this one, which takes over through
	/// `handoff.socket`. Needs `handoff.socket` and a service manager's `NOTIFY_SOCKET`.
	#[usage(
		long = "handoff-supervise",
		env = "MOQ_HANDOFF_SUPERVISE",
		setting = "handoff.supervise",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub supervise: Option<bool>,
}

/// What one handed-on socket serves, which is how the successor finds it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Role {
	/// The QUIC port's reuseport group, or an embedder's lone socket.
	Quic,
	/// `cluster.listen.bind`, which is never handed on.
	Cluster,
	/// `listen.tcp.bind`.
	Tcp,
	/// `listen.unix.bind`.
	Unix,
	/// `web.http.listen`.
	WebHttp,
	/// `web.https.listen`.
	WebHttps,
	/// `internal.listen`.
	Internal,
	/// `handoff.socket` itself.
	Control,
}

#[cfg(target_os = "linux")]
/// The protocol version a [`Hello`] speaks; a successor refuses any other.
const VERSION: u32 = 1;

#[cfg(target_os = "linux")]
/// The byte a successor sends once it serves, for its predecessor to drain.
const TOOK: u8 = b'T';

#[cfg(target_os = "linux")]
/// The byte the successor's end of the link rides on, after every [`BATCH`].
const LINK: u8 = b'L';

#[cfg(target_os = "linux")]
/// The byte each batch of descriptors rides on.
const BATCH: u8 = b'F';

#[cfg(target_os = "linux")]
/// What the old relay sends first.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Hello {
	version: u32,
	/// Why the old relay will not hand off, in place of sockets.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	refused: Option<String>,
	/// Whether a [`LINK`] follows the sockets, without a descriptor if it could not be sent. Not from a relay that predates the link, or
	/// that could not open one.
	#[serde(default)]
	link: bool,
	#[serde(default)]
	sockets: Vec<Entry>,
}

#[cfg(target_os = "linux")]
/// One handed-on socket, or the QUIC group's members.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
	role: Role,
	/// The address an internet socket is bound to.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	addr: Option<SocketAddr>,
	/// The path a Unix socket is bound at.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	path: Option<PathBuf>,
	/// The QUIC group's shape.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	group: Option<Group>,
	/// How many descriptors this entry carries, after the previous entry's.
	fds: usize,
}

#[cfg(target_os = "linux")]
/// A reuseport group's shape, beside its members' descriptors.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Group {
	/// Members per generation.
	count: u16,
	/// The generation the sender serves.
	generation: u16,
	/// Whether the port lock follows the members.
	lock: bool,
}

/// What a serving [`Handoff`] tells the rest of the relay.
#[cfg_attr(
	not(target_os = "linux"),
	expect(dead_code, reason = "off Linux no Handoff exists to read them")
)]
pub(crate) struct Events {
	/// Linked with a successor while this relay drains.
	pub cluster: crate::cluster::Cluster,
	/// Set once a successor took over: stop accepting and drain.
	pub handed: tokio::sync::watch::Sender<bool>,
	/// Dropped once no predecessor serves beside this relay.
	pub alone: Option<tokio::sync::oneshot::Sender<()>>,
	/// Starts this relay's drain.
	pub drain: crate::shutdown::Trigger,
	/// SIGUSR2, which a stand-in passes on as it leaves this relay to its successor.
	#[cfg(unix)]
	pub left: Option<tokio::signal::unix::Signal>,
	/// How long a successor has to take over once the stand-in left, before this
	/// relay drains anyway: `drain_timeout`.
	pub window: std::time::Duration,
}

#[cfg(target_os = "linux")]
/// Whether a socket bound to `held` serves a listener configured for `requested`:
/// the same address, where an ephemeral request takes whatever port was resolved.
fn serves(held: SocketAddr, requested: SocketAddr) -> bool {
	held.ip() == requested.ip() && (requested.port() == 0 || requested.port() == held.port())
}

#[cfg(target_os = "linux")]
pub(crate) use imp::{Handoff, Sockets};

/// What holds the QUIC workers' port for as long as they serve.
#[cfg(target_os = "linux")]
#[expect(dead_code, reason = "held only to keep the sockets bound")]
pub(crate) enum Held {
	/// The steered group this relay bound or took over.
	Steered(kuic_sock::shard::Bound),
	/// The sockets an embedder bound.
	Supplied(moq_tokio::worker::External),
}

/// The relay's tokio QUIC workers, however their sockets were bound.
#[cfg(target_os = "linux")]
pub(crate) type Workers = moq_tokio::worker::Workers<Held>;
#[cfg(not(target_os = "linux"))]
pub(crate) type Workers = moq_tokio::worker::Workers;

/// The group serving [`Workers`].
#[cfg(target_os = "linux")]
pub(crate) type WorkerGroup = moq_tokio::worker::Group<Held>;
#[cfg(not(target_os = "linux"))]
pub(crate) type WorkerGroup = moq_tokio::worker::Group;

#[cfg(target_os = "linux")]
mod imp {
	use std::collections::HashMap;
	use std::io;
	use std::net::SocketAddr;
	use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
	use std::path::{Path, PathBuf};
	use std::sync::Arc;

	use anyhow::Context;
	use futures_util::{FutureExt as _, future::BoxFuture};
	use kuic_sock::shard;
	use tokio::io::Interest;
	use tokio::net::UnixStream;
	use tokio::sync::oneshot;
	use tokio::task::JoinSet;

	use super::{BATCH, Config, Entry, Events, Held, Hello, LINK, Role, Supplied, TOOK, VERSION, serves};
	use crate::cluster::{Cluster, beside::Beside};

	/// The connection to the relay this one replaces.
	struct Predecessor {
		stream: Arc<UnixStream>,
		/// This relay's end of the link, until [`Handoff::link`] runs it.
		link: Option<UnixStream>,
		/// Closes once the link brought the predecessor's routes here, or ended without them.
		linking: Option<oneshot::Receiver<()>>,
	}

	/// The sockets a starting relay binds or takes over, and the copies it keeps to
	/// hand on in turn. Without `handoff.socket` nothing is handed on, and each listener
	/// serves the socket an embedder supplied or, given `None`, binds as it always has.
	pub(crate) struct Sockets {
		/// `None` when handoff is off.
		path: Option<PathBuf>,
		/// What an embedder bound and nothing has taken yet, empty when handoff is on.
		supplied: Supplied,
		/// What the predecessor handed over and nothing has taken yet.
		inherited: HashMap<Role, (Entry, Vec<OwnedFd>)>,
		/// What a successor gets, in the order it is sent.
		exports: Vec<(Entry, Vec<OwnedFd>)>,
		/// Steers this relay's generation of the QUIC group.
		steering: Option<shard::Steering>,
		predecessor: Option<Predecessor>,
	}

	impl Sockets {
		/// Handoff off: every listener binds as it always has.
		pub(crate) fn disabled() -> Self {
			Self {
				path: None,
				supplied: Supplied::default(),
				inherited: HashMap::new(),
				exports: Vec::new(),
				steering: None,
				predecessor: None,
			}
		}

		/// Find the relay this one replaces, taking its sockets when one answers. Without
		/// handoff, serve the `supplied` ones instead; [`Supplied::settle`] refused both.
		pub(crate) async fn open(config: &Config, supplied: Supplied) -> anyhow::Result<Self> {
			let Some(path) = &config.socket else {
				return Ok(Self {
					supplied,
					..Self::disabled()
				});
			};
			let mut sockets = Self {
				path: Some(path.clone()),
				..Self::disabled()
			};

			let stream = match UnixStream::connect(path).await {
				Ok(stream) => stream,
				// Nobody serves there: this relay is the first.
				Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
					tracing::info!(path = %path.display(), "no relay to take over from; binding every listener");
					return Ok(sockets);
				}
				Err(err) => {
					return Err(err).with_context(|| format!("failed to reach the relay at {}", path.display()));
				}
			};
			same_user(&stream).context("refusing the relay at the handoff socket")?;

			let (hello, fds, link) = receive(&stream)
				.await
				.with_context(|| format!("failed to take over from the relay at {}", path.display()))?;
			let link = match link {
				Some(link) => {
					let link = std::os::unix::net::UnixStream::from(link);
					link.set_nonblocking(true)?;
					Some(UnixStream::from_std(link).context("failed to take the handoff link")?)
				}
				None => None,
			};
			let mut fds = fds.into_iter();
			for entry in hello.sockets {
				let taken = fds.by_ref().take(entry.fds).collect();
				sockets.inherited.insert(entry.role, (entry, taken));
			}
			tracing::info!(
				path = %path.display(),
				sockets = ?sockets.inherited.keys().collect::<Vec<_>>(),
				"taking over from the relay already serving"
			);
			sockets.predecessor = Some(Predecessor {
				stream: Arc::new(stream),
				link,
				linking: None,
			});
			Ok(sockets)
		}

		/// Whether handoff is on.
		pub(crate) fn enabled(&self) -> bool {
			self.path.is_some()
		}

		/// Whether this relay took over from one still serving.
		pub(crate) fn replacing(&self) -> bool {
			self.predecessor.is_some()
		}

		/// The predecessor's socket for `role`, if it serves `requested`. One that
		/// serves something else is dropped, and the listener binds afresh.
		fn take(&mut self, role: Role, requested: impl Fn(&Entry) -> bool) -> Option<(Entry, Vec<OwnedFd>)> {
			let (entry, fds) = self.inherited.remove(&role)?;
			if requested(&entry) {
				return Some((entry, fds));
			}
			tracing::warn!(
				?role,
				?entry,
				"the predecessor's socket serves a different address; binding afresh"
			);
			None
		}

		/// Keep a copy of `socket` to hand on as `entry`.
		fn export(&mut self, entry: Entry, socket: BorrowedFd<'_>) -> anyhow::Result<()> {
			let fd = socket
				.try_clone_to_owned()
				.context("failed to keep a copy to hand on")?;
			self.exports.push((Entry { fds: 1, ..entry }, vec![fd]));
			Ok(())
		}

		/// The QUIC port's reuseport group on `addr`: the predecessor's, or a fresh one
		/// of `count` members with room for a successor.
		pub(crate) fn group(
			&mut self,
			addr: SocketAddr,
			count: std::num::NonZeroU16,
		) -> anyhow::Result<Option<shard::Bound>> {
			if !self.enabled() {
				return Ok(None);
			}
			// Both generations share the one byte the steering filter reads.
			let most = std::num::NonZeroU16::new(shard::MAX_SHARDS / 2).expect("a group holds at least two");
			if count > most {
				tracing::warn!(count, most, "serving fewer workers, to leave room for a successor");
			}
			let count = count.min(most);
			let inherited = self.take(Role::Quic, |entry| {
				entry.addr.is_some_and(|held| serves(held, addr)) && entry.group.is_some()
			});
			let bound = match inherited {
				Some((entry, mut fds)) => {
					let group = entry.group.expect("checked by take");
					let lock = match group.lock {
						true => fds.pop(),
						false => None,
					};
					if group.count != count.get() {
						tracing::warn!(
							predecessor = group.count,
							configured = count,
							"serving the predecessor's worker count: a group's size cannot change across a handoff"
						);
					}
					let handoff = shard::Handoff {
						addr: entry.addr.expect("checked by take"),
						count: group.count,
						generation: group.generation,
						sockets: fds,
						lock,
					};
					shard::Bound::adopt(handoff).context("failed to adopt the predecessor's QUIC sockets")?
				}
				None => {
					let mut config = shard::Config::new(addr, count);
					config.handoff = true;
					config
						.bind()
						.with_context(|| format!("failed to bind the reuseport group on {addr}"))?
				}
			};

			let handoff = bound.handoff().context("failed to keep the QUIC sockets to hand on")?;
			let lock = handoff.lock.is_some();
			let mut fds = handoff.sockets;
			fds.extend(handoff.lock);
			self.exports.push((
				Entry {
					role: Role::Quic,
					addr: Some(handoff.addr),
					path: None,
					group: Some(super::Group {
						count: handoff.count,
						generation: handoff.generation,
						lock,
					}),
					fds: fds.len(),
				},
				fds,
			));
			self.steering = Some(bound.steering().context("failed to steer the QUIC sockets")?);
			Ok(Some(bound))
		}

		/// The QUIC worker sockets an embedder bound, with the generators `cids` builds.
		pub(crate) fn external(
			&mut self,
			cids: Option<moq_tokio::quic::Cids>,
		) -> anyhow::Result<Option<moq_tokio::worker::External>> {
			let Some(sockets) = self.supplied.workers.take() else {
				return Ok(None);
			};
			for socket in &sockets {
				socket.set_nonblocking(true)?;
			}
			let cids = cids.context("externally bound QUIC workers need connection ID generators")?;
			Ok(Some(moq_tokio::worker::External::new(sockets, cids)?))
		}

		/// The tokio QUIC workers: on an embedder's sockets, on the predecessor's group,
		/// or a fresh one with room for a successor when handoff is on.
		pub(crate) fn workers(
			&mut self,
			mut server: moq_tokio::server::Config,
			config: moq_tokio::worker::Config,
		) -> anyhow::Result<super::Workers> {
			if let Some(external) = self.external(server.listen.cids.clone())? {
				server.listen.cids = None;
				let workers = moq_tokio::worker::ExternalWorkers::from_external(server, external, config.pin)?;
				return Ok(workers.map_sockets(Held::Supplied));
			}
			if !self.enabled() {
				let workers = moq_tokio::worker::Workers::bind(server, config)?;
				return Ok(workers.map_sockets(Held::Steered));
			}
			let addr = match &server.listen.bind {
				Some(bind) => bind.resolve().context("failed to resolve listen.bind")?,
				None => moq_tokio::server::DEFAULT_BIND,
			};
			let group = self.group(addr, config.count)?.expect("handoff is on");
			let workers = moq_tokio::worker::Workers::from_group(server, group, config.pin)?;
			Ok(workers.map_sockets(Held::Steered))
		}

		/// The UDP socket an embedder bound for `role`, which is never handed on.
		pub(crate) fn udp(&mut self, role: Role) -> anyhow::Result<Option<std::net::UdpSocket>> {
			self.supplied.udp(role)
		}

		/// A TCP listener for `role` on `addr`: the predecessor's, or a fresh one. Without
		/// handoff, the embedder's.
		pub(crate) fn tcp(&mut self, role: Role, addr: SocketAddr) -> anyhow::Result<Option<std::net::TcpListener>> {
			if !self.enabled() {
				return self.supplied.tcp(role);
			}
			let listener = match self.take(role, |entry| entry.addr.is_some_and(|held| serves(held, addr))) {
				Some((_, mut fds)) => {
					let fd = fds.pop().context("the predecessor sent no socket")?;
					let listener = std::net::TcpListener::from(fd);
					listener.set_nonblocking(true)?;
					listener
				}
				None => moq_tokio::bind::tcp(addr).with_context(|| format!("failed to bind {addr}"))?,
			};
			let entry = Entry {
				role,
				addr: Some(listener.local_addr()?),
				path: None,
				group: None,
				fds: 1,
			};
			self.export(entry, listener.as_fd())?;
			Ok(Some(listener))
		}

		/// A Unix listener for `role` at `path`: the predecessor's, or a fresh one. Without
		/// handoff, the embedder's.
		pub(crate) fn unix(
			&mut self,
			role: Role,
			path: &Path,
		) -> anyhow::Result<Option<std::os::unix::net::UnixListener>> {
			if !self.enabled() {
				return self.supplied.unix(role);
			}
			let listener = match self.take(role, |entry| entry.path.as_deref() == Some(path)) {
				Some((_, mut fds)) => {
					std::os::unix::net::UnixListener::from(fds.pop().context("the predecessor sent no socket")?)
				}
				None => {
					let listener = bind_unix(path)?;
					if role == Role::Unix {
						// As the listener sets on a path it binds itself: the parent directory or
						// the uid/gid/pid allowlist is the access gate. `Control` stays private.
						use std::os::unix::fs::PermissionsExt as _;
						std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))
							.with_context(|| format!("failed to set the mode of {}", path.display()))?;
					}
					listener
				}
			};
			listener.set_nonblocking(true)?;
			let entry = Entry {
				role,
				addr: None,
				path: Some(path.to_path_buf()),
				group: None,
				fds: 1,
			};
			self.export(entry, listener.as_fd())?;
			Ok(Some(listener))
		}

		/// Take the handoff socket itself, ready to serve a successor. `None` without
		/// handoff. Fails if an embedder's socket was left without a listener.
		pub(crate) fn finish(mut self) -> anyhow::Result<Option<Handoff>> {
			self.supplied.finish()?;
			let Some(path) = self.path.clone() else {
				return Ok(None);
			};
			#[cfg(not(feature = "web"))]
			{
				let unavailable = self
					.inherited
					.keys()
					.filter(|role| matches!(role, Role::WebHttp | Role::WebHttps | Role::Internal))
					.collect::<Vec<_>>();
				anyhow::ensure!(
					unavailable.is_empty(),
					"cannot take over {unavailable:?} without the `web` feature; build with `web` or stop the predecessor without handoff"
				);
			}
			let control = self.unix(Role::Control, &path)?.expect("handoff is on");
			// Whatever the predecessor held that this relay no longer serves stays with
			// the predecessor until it exits.
			for (role, _) in self.inherited.drain() {
				tracing::info!(?role, "not serving a listener the predecessor held");
			}
			Ok(Some(Handoff {
				control,
				exports: self.exports,
				steering: self.steering,
				predecessor: self.predecessor,
				links: JoinSet::new(),
			}))
		}
	}

	/// Bind a Unix listener at `path`, replacing a socket file nothing listens on.
	///
	/// Only called once a connect to the path found nobody, or for a listener the
	/// predecessor did not hold, so a stale file is a crashed relay's.
	fn bind_unix(path: &Path) -> anyhow::Result<std::os::unix::net::UnixListener> {
		use std::os::unix::fs::FileTypeExt;
		match std::fs::symlink_metadata(path) {
			Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path)
				.with_context(|| format!("failed to remove the stale socket at {}", path.display()))?,
			Ok(_) => anyhow::bail!("{} exists and is not a socket", path.display()),
			Err(err) if err.kind() == io::ErrorKind::NotFound => {}
			Err(err) => return Err(err).with_context(|| format!("failed to inspect {}", path.display())),
		}
		std::os::unix::net::UnixListener::bind(path).with_context(|| format!("failed to bind {}", path.display()))
	}

	/// The relay taking over from this one.
	enum Successor<'a> {
		/// None has connected, or the last one failed or exited.
		Absent,
		/// Being sent every socket. Resolves to its connection and this relay's end of the link.
		Offered(BoxFuture<'a, anyhow::Result<(UnixStream, Option<UnixStream>)>>),
		/// Holds every socket and has not said that it serves.
		Starting(UnixStream),
		/// Took over.
		Serving(UnixStream),
	}

	/// What [`Successor::next`] moved past.
	enum Step {
		/// Every socket is sent, and this end of the link is ready to run, if there is one.
		Sent(Option<UnixStream>),
		/// It serves.
		Took,
		/// It failed before it served.
		Failed(anyhow::Error),
		/// It exited after it took over.
		Exited,
	}

	impl Successor<'_> {
		/// Wait for the next step and move to its state; never while [`Absent`](Self::Absent).
		/// Cancel safe.
		async fn next(&mut self) -> Step {
			let step = match self {
				Self::Absent => std::future::pending().await,
				Self::Offered(offer) => match offer.await {
					Ok((stream, link)) => {
						*self = Self::Starting(stream);
						return Step::Sent(link);
					}
					Err(err) => Step::Failed(err),
				},
				Self::Starting(stream) => match answered(stream).await {
					Ok(()) => {
						let Self::Starting(stream) = std::mem::replace(self, Self::Absent) else {
							unreachable!("matched above");
						};
						*self = Self::Serving(stream);
						return Step::Took;
					}
					Err(err) => Step::Failed(err),
				},
				Self::Serving(stream) => {
					closed(Some(stream)).await;
					Step::Exited
				}
			};
			*self = Self::Absent;
			step
		}
	}

	/// A relay's handoff while it serves: the sockets it hands on, how it steers new
	/// handshakes, and the relay it replaces.
	pub(crate) struct Handoff {
		control: std::os::unix::net::UnixListener,
		exports: Vec<(Entry, Vec<OwnedFd>)>,
		steering: Option<shard::Steering>,
		predecessor: Option<Predecessor>,
		/// The links to the relays beside this one, which end with it.
		links: JoinSet<()>,
	}

	impl Handoff {
		/// Link this relay's cluster with the relay it replaces, so routes cross between
		/// the two until that one exits. Returns without waiting for the link, and does
		/// nothing without a predecessor that sent one.
		pub(crate) fn link(&mut self, cluster: &Cluster) {
			let Some(predecessor) = &mut self.predecessor else {
				return;
			};
			match predecessor.link.take() {
				Some(link) => {
					let (linking, linked) = oneshot::channel();
					predecessor.linking = Some(linked);
					spawn_link(&mut self.links, cluster, link, Beside::Predecessor, Some(linking));
				}
				None => tracing::warn!(
					"the relay this one replaces sent no handoff link; sessions that stay on it may lose the cluster"
				),
			}
		}

		/// Take every new QUIC handshake. On a fresh group this also restores sole
		/// ownership after copying the sockets for future offers.
		pub(crate) fn steer_here(&self) -> anyhow::Result<()> {
			let steer = match self.predecessor {
				Some(_) => shard::Steer::Beside,
				None => shard::Steer::Alone,
			};
			self.steer(steer).context("failed to steer new handshakes here")
		}

		/// Tell the relay this one replaces that this one serves, so it stops
		/// accepting and drains. A no-op without one.
		///
		/// Its cluster peers move here as it drains, and one that found the routes of the
		/// sessions staying there missing would cut off whoever reads them. So this waits for
		/// the link to bring them, for up to `drain_timeout`, unless `shutdown` starts first.
		pub(crate) fn took(&mut self, mut shutdown: crate::shutdown::Observer) -> BoxFuture<'static, ()> {
			let Some(predecessor) = &mut self.predecessor else {
				return std::future::ready(()).boxed();
			};
			let stream = predecessor.stream.clone();
			let linking = predecessor.linking.take();
			async move {
				if let Some(linking) = linking {
					let window = shutdown.drain_timeout;
					tokio::select! {
						biased;
						// Nothing is ever sent: the link drops its end.
						_ = linking => {}
						() = shutdown.started() => {}
						() = kio::clock::sleep(window) => tracing::warn!(
							?window,
							"the relay this one replaces has not linked; sessions that stay on it may lose the cluster"
						),
					}
				}
				// A predecessor gone already is noticed as the connection's end.
				match send(&stream, &[TOOK], &[]).await {
					Ok(()) => tracing::info!(
						"serving beside the relay this one replaces; it will drain once its stream listeners stop"
					),
					Err(err) => tracing::warn!(%err, "the relay this one replaces is gone"),
				}
			}
			.boxed()
		}

		/// Steer this relay's generation, when it serves QUIC.
		fn steer(&self, steer: shard::Steer) -> io::Result<()> {
			match &self.steering {
				Some(steering) => steering.steer(steer),
				None => Ok(()),
			}
		}

		/// Serve successors and watch the relay this one replaces, for as long as
		/// this relay runs. Only an error returns.
		pub(crate) async fn run(mut self, events: Events) -> anyhow::Result<std::convert::Infallible> {
			let Events {
				cluster,
				handed,
				mut alone,
				drain,
				mut left,
				window,
			} = events;
			// When this relay drains if no successor took over since its stand-in left.
			let mut takeover: Option<kio::clock::Instant> = None;
			let control = tokio::net::UnixListener::from_std(self.control.try_clone()?)
				.context("failed to serve the handoff socket")?;
			let mut links = std::mem::take(&mut self.links);
			let mut predecessor = self.predecessor.as_ref().map(|predecessor| &*predecessor.stream);
			if predecessor.is_none() {
				alone.take();
			}
			let mut successor = Successor::Absent;

			loop {
				tokio::select! {
					() = closed(predecessor), if predecessor.is_some() => {
						tracing::info!("the relay this one replaced exited");
						predecessor = None;
						alone.take();
						if let Err(err) = self.steer(shard::Steer::Alone) {
							tracing::warn!(%err, "failed to take back the replaced relay's connections");
						}
					}
					Some(()) = signaled(left.as_mut()), if !matches!(successor, Successor::Serving(_)) && takeover.is_none() => {
						tracing::info!(?window, "left by the stand-in; draining unless a relay takes over first");
						takeover = Some(kio::clock::Instant::now().saturating_add(window));
					}
					() = until(takeover), if !matches!(successor, Successor::Serving(_)) && takeover.is_some() => {
						// A failed upgrade: the service no longer tracks this relay, so it must not
						// serve on indefinitely, holding the port the next start needs.
						tracing::warn!(?window, "no relay took over after the stand-in left; draining");
						takeover = None;
						drain.start();
					}
					// Beside the others, so a successor that hangs holds up neither them nor the drain.
					step = successor.next(), if !matches!(successor, Successor::Absent) => match step {
						Step::Sent(Some(link)) => spawn_link(&mut links, &cluster, link, Beside::Successor, None),
						Step::Sent(None) => {}
						Step::Took => {
							handed.send_replace(true);
						}
						Step::Failed(err) => {
							tracing::warn!(err = %format!("{err:#}"), "a relay failed to take over");
							// It may have steered new handshakes to itself before failing. Not when
							// refused for serving beside a predecessor, which still holds the other
							// generation's connections.
							if predecessor.is_none()
								&& let Err(err) = self.steer(shard::Steer::Alone)
							{
								tracing::warn!(%err, "failed to take new handshakes back");
							}
						}
						Step::Exited => {
							tracing::warn!("the relay that took over exited before this one; taking new handshakes back");
							if let Err(err) = self.steer(shard::Steer::Alone) {
								tracing::warn!(%err, "failed to take new handshakes back");
							}
						}
					},
					Some(ended) = links.join_next() => {
						if let Err(err) = ended {
							tracing::error!(%err, "handoff link stopped");
						}
					}
					accepted = control.accept(), if matches!(successor, Successor::Absent) => {
						let stream = match accepted {
							Ok((stream, _)) => stream,
							Err(err) => {
								tracing::warn!(%err, "failed to accept on the handoff socket");
								continue;
							}
						};
						successor = Successor::Offered(Box::pin(self.offer(stream, predecessor.is_some())));
					}
				}
			}
		}

		/// Hand every socket to the relay on `stream`. Returns the connection and this
		/// relay's end of the link, when it could be sent.
		async fn offer(&self, stream: UnixStream, beside: bool) -> anyhow::Result<(UnixStream, Option<UnixStream>)> {
			same_user(&stream)?;
			let mut hello = Hello {
				version: VERSION,
				..Default::default()
			};
			if beside {
				hello.refused = Some(
					"the relay there still serves beside the one it replaced; retry once that one exits".to_string(),
				);
				let body = serde_json::to_vec(&hello)?;
				send(&stream, &frame(&body), &[]).await?;
				anyhow::bail!("refused: still serving beside the relay this one replaced");
			}

			// A relay out of descriptors can still hand its sockets on, only without the link.
			let link = UnixStream::pair()
				.inspect_err(
					|err| tracing::warn!(%err, "failed to open the handoff link; sessions that stay here may lose the cluster"),
				)
				.ok();
			hello.link = link.is_some();
			hello.sockets = self.exports.iter().map(|(entry, _)| entry.clone()).collect();
			let body = serde_json::to_vec(&hello)?;
			// The successor can issue IDs as soon as it has the sockets, before TOOK.
			// A failed offer or the successor's exit restores Steer::Alone.
			if let Some(steering) = &self.steering {
				steering.share();
			}
			send(&stream, &frame(&body), &[]).await?;
			let fds: Vec<BorrowedFd<'_>> = self
				.exports
				.iter()
				.flat_map(|(_, fds)| fds.iter().map(AsFd::as_fd))
				.collect();
			for batch in fds.chunks(kuic_sock::fd::MAX) {
				send(&stream, &[BATCH], batch).await?;
			}
			tracing::info!(sockets = fds.len(), "handed every socket to the relay taking over");

			let Some((ours, theirs)) = link else {
				return Ok((stream, None));
			};
			if let Err(err) = send(&stream, &[LINK], &[theirs.as_fd()]).await {
				// Such as too many descriptors in flight. The successor still waits for the byte.
				tracing::warn!(%err, "failed to send the handoff link; sessions that stay here may lose the cluster");
				send(&stream, &[LINK], &[]).await?;
				return Ok((stream, None));
			}
			Ok((stream, Some(ours)))
		}
	}

	/// Wait until the relay on `stream`, sent every socket, serves. Cancel safe.
	async fn answered(stream: &UnixStream) -> anyhow::Result<()> {
		let mut answer = Vec::new();
		anyhow::ensure!(
			recv(stream, &mut answer, &mut Vec::new()).await? > 0,
			"it exited before serving"
		);
		anyhow::ensure!(answer == [TOOK], "it answered {answer:?}");
		tracing::info!("the relay that took over serves; draining");
		Ok(())
	}

	/// Run the link with the relay `beside` this one on a task of `links`.
	fn spawn_link(
		links: &mut JoinSet<()>,
		cluster: &Cluster,
		stream: UnixStream,
		beside: Beside,
		linking: Option<oneshot::Sender<()>>,
	) {
		links.spawn(crate::task::boxed(cluster.clone().link_beside(stream, beside, linking)));
	}

	/// Prefix `body` with its big-endian length.
	pub(super) fn frame(body: &[u8]) -> Vec<u8> {
		let mut framed = u32::try_from(body.len())
			.expect("a hello fits u32")
			.to_be_bytes()
			.to_vec();
		framed.extend_from_slice(body);
		framed
	}

	/// Read a [`Hello`], every descriptor it lists, and the link's if one came.
	pub(super) async fn receive(stream: &UnixStream) -> anyhow::Result<(Hello, Vec<OwnedFd>, Option<OwnedFd>)> {
		let mut data = Vec::new();
		let mut fds = Vec::new();
		let hello = loop {
			if data.len() >= 4 {
				let len = u32::from_be_bytes(data[..4].try_into().expect("four bytes")) as usize;
				if data.len() >= 4 + len {
					let hello: Hello = serde_json::from_slice(&data[4..4 + len]).context("unreadable hello")?;
					data.drain(..4 + len);
					break hello;
				}
			}
			anyhow::ensure!(recv(stream, &mut data, &mut fds).await? > 0, "it closed the connection");
		};
		anyhow::ensure!(
			hello.version == VERSION,
			"it speaks handoff version {}, not {VERSION}",
			hello.version
		);
		if let Some(refused) = hello.refused {
			anyhow::bail!("it refused: {refused}");
		}

		let sockets: usize = hello.sockets.iter().map(|entry| entry.fds).sum();
		// Descriptors arrive with the byte they ride on, so every byte read is every one sent.
		let batches = sockets.div_ceil(kuic_sock::fd::MAX) + usize::from(hello.link);
		while data.len() < batches {
			anyhow::ensure!(
				recv(stream, &mut data, &mut fds).await? > 0,
				"it closed the connection with {} of {sockets} sockets sent",
				fds.len()
			);
		}
		let link = match hello.link && fds.len() > sockets {
			true => fds.pop(),
			false => None,
		};
		anyhow::ensure!(fds.len() == sockets, "it sent {} sockets, not {sockets}", fds.len());
		Ok((hello, fds, link))
	}

	/// Send all of `data`, with `fds` riding on its first byte.
	pub(super) async fn send(stream: &UnixStream, mut data: &[u8], mut fds: &[BorrowedFd<'_>]) -> io::Result<()> {
		while !data.is_empty() {
			stream.writable().await?;
			match stream.try_io(Interest::WRITABLE, || kuic_sock::fd::send(stream.as_fd(), data, fds)) {
				Ok(sent) => {
					data = &data[sent..];
					fds = &[];
				}
				Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
				Err(err) => return Err(err),
			}
		}
		Ok(())
	}

	/// Read what is available into `data`, and any descriptors into `fds`. Zero at
	/// the end of the stream.
	async fn recv(stream: &UnixStream, data: &mut Vec<u8>, fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
		let mut buf = [0; 4096];
		loop {
			stream.readable().await?;
			match stream.try_io(Interest::READABLE, || {
				kuic_sock::fd::recv(stream.as_fd(), &mut buf, fds)
			}) {
				Ok(read) => {
					data.extend_from_slice(&buf[..read]);
					return Ok(read);
				}
				Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
				Err(err) => return Err(err),
			}
		}
	}

	/// The next SIGUSR2; never without the handler.
	async fn signaled(signal: Option<&mut tokio::signal::unix::Signal>) -> Option<()> {
		match signal {
			Some(signal) => signal.recv().await,
			None => std::future::pending().await,
		}
	}

	/// Wait for `deadline`; never without one.
	async fn until(deadline: Option<kio::clock::Instant>) {
		match deadline {
			Some(deadline) => kio::clock::sleep_until(deadline).await,
			None => std::future::pending().await,
		}
	}

	/// Resolve once the relay on `stream` is gone; never without one.
	async fn closed(stream: Option<&UnixStream>) {
		let Some(stream) = stream else {
			return std::future::pending().await;
		};
		let mut data = Vec::new();
		let mut fds = Vec::new();
		// Anything it sends after the handoff is ignored; only its end counts.
		while let Ok(read) = recv(stream, &mut data, &mut fds).await {
			if read == 0 {
				return;
			}
			data.clear();
			fds.clear();
		}
	}

	/// Refuse a peer that runs as another user: the sockets are this user's.
	fn same_user(stream: &UnixStream) -> anyhow::Result<()> {
		let peer = stream.peer_cred().context("failed to read the peer's credentials")?;
		// SAFETY: geteuid has no preconditions and cannot fail.
		let euid = unsafe { libc::geteuid() };
		anyhow::ensure!(peer.uid() == euid, "it runs as uid {}, not {euid}", peer.uid());
		Ok(())
	}
}

/// Off Linux, handoff is refused when configured, and otherwise does nothing.
#[cfg(not(target_os = "linux"))]
mod imp {
	use super::{Config, Role, Supplied};

	/// Handoff is Linux-only: each method has only what an embedder supplied.
	pub(crate) struct Sockets(Supplied);

	impl Sockets {
		pub(crate) async fn open(config: &Config, supplied: Supplied) -> anyhow::Result<Self> {
			anyhow::ensure!(config.socket.is_none(), "handoff.socket is Linux-only");
			Ok(Self(supplied))
		}

		pub(crate) fn replacing(&self) -> bool {
			false
		}

		pub(crate) fn workers(
			&mut self,
			server: moq_tokio::server::Config,
			config: moq_tokio::worker::Config,
		) -> anyhow::Result<super::Workers> {
			Ok(moq_tokio::worker::Workers::bind(server, config)?)
		}

		pub(crate) fn udp(&mut self, role: Role) -> anyhow::Result<Option<std::net::UdpSocket>> {
			self.0.udp(role)
		}

		pub(crate) fn tcp(
			&mut self,
			role: Role,
			_addr: std::net::SocketAddr,
		) -> anyhow::Result<Option<std::net::TcpListener>> {
			self.0.tcp(role)
		}

		#[cfg(unix)]
		pub(crate) fn unix(
			&mut self,
			role: Role,
			_path: &std::path::Path,
		) -> anyhow::Result<Option<std::os::unix::net::UnixListener>> {
			self.0.unix(role)
		}

		pub(crate) fn finish(self) -> anyhow::Result<Option<Handoff>> {
			self.0.finish()?;
			Ok(None)
		}
	}

	/// Never built off Linux.
	pub(crate) enum Handoff {}

	impl Handoff {
		pub(crate) fn link(&mut self, _cluster: &crate::cluster::Cluster) {
			match *self {}
		}

		pub(crate) fn steer_here(&self) -> anyhow::Result<()> {
			match *self {}
		}

		pub(crate) fn took(
			&mut self,
			_shutdown: crate::shutdown::Observer,
		) -> futures_util::future::BoxFuture<'static, ()> {
			match *self {}
		}

		pub(crate) async fn run(self, _events: super::Events) -> anyhow::Result<std::convert::Infallible> {
			match self {}
		}
	}
}

#[cfg(not(target_os = "linux"))]
pub(crate) use imp::{Handoff, Sockets};

#[cfg(all(test, target_os = "linux"))]
mod test;
