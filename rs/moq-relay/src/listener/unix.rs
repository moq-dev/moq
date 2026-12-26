//! The Unix counterpart of [`super::Listener`], which `axum_server` serves the same way.

use std::io;

use axum_server::{AddrListener, Address};
use moq_tokio::{accept::Health, source};
use tokio::net::{UnixListener, UnixStream};

use super::{Accepted, Pending};

/// The peer of an accepted connection, which a Unix socket gives no useful address.
#[derive(Clone)]
pub(super) struct Peer;

impl Address for Peer {
	type Stream = Accepted<UnixStream>;
	type Listener = Listener;
}

pub(super) struct Listener {
	inner: UnixListener,
	health: Health,
	pre_handshake: source::Limit,
}

impl Listener {
	pub(super) fn new(
		listener: std::os::unix::net::UnixListener,
		health: Health,
		pre_handshake: source::Limit,
	) -> io::Result<Self> {
		Ok(Self {
			inner: UnixListener::from_std(listener)?,
			health,
			pre_handshake,
		})
	}
}

impl AddrListener<Accepted<UnixStream>, Peer> for Listener {
	/// Only reachable through `axum_server::Server::bind`, which nothing here uses.
	async fn bind_to(_: Peer) -> io::Result<Self> {
		Err(io::ErrorKind::Unsupported.into())
	}

	/// Never returns an error, as [`super::Listener`] doesn't.
	async fn accept_stream(&self) -> io::Result<(Accepted<UnixStream>, Peer)> {
		loop {
			match self.inner.accept().await {
				Ok((stream, _)) => {
					self.health.accepted();
					match self.pre_handshake.enter(None) {
						Ok(permit) => {
							let accepted = Accepted {
								stream,
								admission: None,
								pending: Pending::new(permit),
							};
							return Ok((accepted, Peer));
						}
						Err(err) => tracing::debug!(%err, "dropped an HTTP connection before its handshake"),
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

	fn get_local_addr(&self) -> io::Result<Peer> {
		Ok(Peer)
	}
}
