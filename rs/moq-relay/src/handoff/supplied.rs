use std::collections::HashMap;
use std::net::{TcpListener, UdpSocket};

use super::Role;
use crate::runtime::{self, Workers};

/// The sockets an embedder bound, each held until the listener it is for takes it.
///
/// The counterpart of a predecessor's: nothing here is steered or handed on, and one that
/// no listener takes is an error rather than dropped.
#[derive(Default)]
pub(crate) struct Supplied {
	/// One socket per QUIC worker, in worker order.
	#[cfg(target_os = "linux")]
	pub(super) workers: Option<Vec<UdpSocket>>,
	sockets: HashMap<Role, Socket>,
}

enum Socket {
	Udp(UdpSocket),
	Tcp(TcpListener),
	#[cfg(unix)]
	Unix(std::os::unix::net::UnixListener),
}

impl Supplied {
	pub(crate) fn with_udp(&mut self, role: Role, socket: UdpSocket) {
		self.sockets.insert(role, Socket::Udp(socket));
	}

	pub(crate) fn with_tcp(&mut self, role: Role, listener: TcpListener) {
		self.sockets.insert(role, Socket::Tcp(listener));
	}

	#[cfg(unix)]
	pub(crate) fn with_unix(&mut self, role: Role, listener: std::os::unix::net::UnixListener) {
		self.sockets.insert(role, Socket::Unix(listener));
	}

	#[cfg(target_os = "linux")]
	pub(crate) fn with_workers(&mut self, sockets: Vec<UdpSocket>) {
		self.workers = Some(sockets);
	}

	/// Whether the QUIC workers have their sockets, and so an address without `listen.bind`.
	pub(crate) fn has_workers(&self) -> bool {
		self.workers().is_some()
	}

	/// How many QUIC worker sockets were supplied, if any list was.
	fn workers(&self) -> Option<usize> {
		#[cfg(target_os = "linux")]
		return self.workers.as_ref().map(Vec::len);
		#[cfg(not(target_os = "linux"))]
		None
	}

	/// The builder method behind each socket still held, and the setting its listener needs.
	fn held(&self) -> Vec<&'static str> {
		let mut held: Vec<_> = self
			.sockets
			.keys()
			.map(|role| match role {
				Role::Quic => "with_quic_socket (--listen)",
				Role::Cluster => "with_cluster_socket (--cluster-listen)",
				Role::Tcp => "with_tcp_socket (--listen-tcp-bind)",
				Role::Unix => "with_unix_socket (--listen-unix-bind)",
				Role::WebHttp => "with_http_socket (--web-http-listen)",
				Role::WebHttps => "with_https_socket (--web-https-listen)",
				Role::Internal => "with_internal_socket (--internal-listen)",
				Role::Control => unreachable!("no builder method supplies the handoff socket"),
			})
			.collect();
		if self.has_workers() {
			held.push("with_quic_worker_sockets (--runtime-workers)");
		}
		held.sort_unstable();
		held
	}

	/// Check the sockets against `handoff.socket` and the runtime, and settle
	/// `runtime.workers` to serve them: a list of sockets sets the count unless one is
	/// given, and a single socket is served from the shared runtime.
	pub(crate) fn settle(
		&self,
		handoff: &super::Config,
		runtime: &mut runtime::Config,
		cids: bool,
	) -> anyhow::Result<()> {
		let held = self.held();
		anyhow::ensure!(
			held.is_empty() || handoff.socket.is_none(),
			"handoff.socket takes every socket from the relay it replaces: it cannot be combined with {}",
			held.join(", ")
		);

		let single = self.sockets.contains_key(&Role::Quic);
		if let Some(count) = self.workers() {
			anyhow::ensure!(
				!single,
				"with_quic_socket and with_quic_worker_sockets both supply the QUIC listener: use one"
			);
			anyhow::ensure!(count > 0, "with_quic_worker_sockets needs at least one socket");
			anyhow::ensure!(
				cids,
				"with_quic_worker_sockets needs with_listen_cids: each worker's connection IDs must steer back to its socket"
			);
			let supplied = u16::try_from(count)
				.ok()
				.and_then(std::num::NonZeroU16::new)
				.ok_or_else(|| anyhow::anyhow!("with_quic_worker_sockets takes at most {} sockets", u16::MAX))?;
			match runtime.workers {
				Workers::Shared | Workers::Auto => runtime.workers = Workers::Count(supplied),
				Workers::Count(configured) => anyhow::ensure!(
					configured == supplied,
					"runtime.workers asks for {configured} workers, but with_quic_worker_sockets supplies {supplied} sockets"
				),
			}
		} else if single {
			anyhow::ensure!(
				!runtime.io_uring() && !matches!(runtime.workers, Workers::Count(_)),
				"with_quic_socket supplies one socket for the shared runtime, not for QUIC workers (runtime.workers, runtime.io_uring): give each worker its own with with_quic_worker_sockets"
			);
			runtime.workers = Workers::Shared;
		}
		Ok(())
	}

	/// The UDP socket for `role`, if one was supplied.
	pub(super) fn udp(&mut self, role: Role) -> anyhow::Result<Option<UdpSocket>> {
		match self.sockets.remove(&role) {
			Some(Socket::Udp(socket)) => {
				socket.set_nonblocking(true)?;
				Ok(Some(socket))
			}
			Some(_) => unreachable!("the builder supplies {role:?} as UDP"),
			None => Ok(None),
		}
	}

	/// The TCP listener for `role`, if one was supplied.
	pub(super) fn tcp(&mut self, role: Role) -> anyhow::Result<Option<TcpListener>> {
		match self.sockets.remove(&role) {
			Some(Socket::Tcp(listener)) => {
				listener.set_nonblocking(true)?;
				Ok(Some(listener))
			}
			Some(_) => unreachable!("the builder supplies {role:?} as TCP"),
			None => Ok(None),
		}
	}

	/// The Unix listener for `role`, if one was supplied.
	#[cfg(unix)]
	pub(super) fn unix(&mut self, role: Role) -> anyhow::Result<Option<std::os::unix::net::UnixListener>> {
		match self.sockets.remove(&role) {
			Some(Socket::Unix(listener)) => {
				listener.set_nonblocking(true)?;
				Ok(Some(listener))
			}
			Some(_) => unreachable!("the builder supplies {role:?} as Unix"),
			None => Ok(None),
		}
	}

	/// Refuse a socket whose listener is not enabled.
	pub(super) fn finish(&self) -> anyhow::Result<()> {
		let held = self.held();
		anyhow::ensure!(
			held.is_empty(),
			"a socket was supplied for a listener that is not enabled: {}",
			held.join(", ")
		);
		Ok(())
	}
}
