//! The Unix counterpart of [`super::Listener`], which `axum_server` serves the same way.

use std::io;

use axum_server::{AddrListener, Address};
use moq_tokio::accept::Health;
use tokio::net::{UnixListener, UnixStream};

/// The peer of an accepted connection, which a Unix socket gives no useful address.
#[derive(Clone)]
pub(super) struct Peer;

impl Address for Peer {
	type Stream = UnixStream;
	type Listener = Listener;
}

pub(super) struct Listener {
	inner: UnixListener,
	health: Health,
}

impl Listener {
	pub(super) fn new(listener: std::os::unix::net::UnixListener, health: Health) -> io::Result<Self> {
		Ok(Self {
			inner: UnixListener::from_std(listener)?,
			health,
		})
	}
}

impl AddrListener<UnixStream, Peer> for Listener {
	/// Only reachable through `axum_server::Server::bind`, which nothing here uses.
	async fn bind_to(_: Peer) -> io::Result<Self> {
		Err(io::ErrorKind::Unsupported.into())
	}

	/// Never returns an error, as [`super::Listener`] doesn't.
	async fn accept_stream(&self) -> io::Result<(UnixStream, Peer)> {
		loop {
			match self.inner.accept().await {
				Ok((stream, _)) => {
					self.health.accepted();
					return Ok((stream, Peer));
				}
				Err(err) => {
					if let Some(delay) = self.health.failed(&err) {
						kio::clock::sleep(delay).await;
					}
				}
			}
		}
	}

	fn get_local_addr(&self) -> io::Result<Peer> {
		Ok(Peer)
	}
}
