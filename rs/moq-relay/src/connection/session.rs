//! What a connection runs, whichever protocol its peer speaks.

use std::{sync::Arc, task::Poll};

use kixel_net::{link, stream::Port, transport::Wire};

use crate::auth::{Handle, code};

/// A running session. Clones share it.
#[derive(Clone)]
pub(crate) enum Session {
	/// Closes once the last clone drops.
	Moq(Arc<moq_net::Session>),
	Link(Link),
}

/// A kixel link apart from its transport, which may be pinned to another thread.
///
/// It does not keep the link open: whoever runs its tunnels does.
#[derive(Clone)]
pub(crate) struct Link {
	pub control: link::Control,
	pub port: Port,
	/// What crossed it, where the transport counts.
	pub wire: Option<Wire>,
}

/// Why a session closed.
#[derive(Debug)]
pub(crate) enum Closed {
	Moq(moq_net::Error),
	Link(link::Error),
}

impl From<moq_net::Session> for Session {
	fn from(session: moq_net::Session) -> Self {
		Self::Moq(Arc::new(session))
	}
}

impl Session {
	/// The protocol version negotiated.
	pub fn version(&self) -> String {
		match self {
			Self::Moq(session) => session.version().to_string(),
			Self::Link(_) => kixel_net::ALPN.to_string(),
		}
	}

	/// Decides what the credential it connected with earns.
	pub fn handle(&self) -> Handle {
		match self {
			Self::Moq(session) => Handle::Moq(session.auth()),
			Self::Link(link) => Handle::Link(link.control.clone()),
		}
	}

	/// Wait for it to close.
	pub async fn closed(&self) -> Closed {
		match self {
			Self::Moq(session) => Closed::Moq(session.closed().await),
			Self::Link(link) => Closed::Link(link.control.closed().await),
		}
	}

	/// Close it at once.
	pub fn abort(&self, err: moq_net::Error) {
		match self {
			Self::Moq(session) => session.abort(err),
			Self::Link(link) => link.control.close(code(&(&err).into()), &err.to_string()),
		}
	}

	/// Close it once what it carries is delivered.
	pub async fn close(&self) -> Result<(), Closed> {
		match self {
			Self::Moq(session) => moq_net::Session::clone(session).close().await.map_err(Closed::Moq),
			Self::Link(link) => {
				link.control.close(link::CloseCode::NO_ERROR, "");
				link.control.closed().await;
				Ok(())
			}
		}
	}

	/// Tell the peer to leave.
	pub fn goaway(&self, goaway: moq_net::goaway::Goaway) -> anyhow::Result<()> {
		match self {
			Self::Moq(session) => Ok(session.goaway(goaway)?),
			Self::Link(link) => Ok(link.control.goaway(goaway)?),
		}
	}

	/// Ready while it carries nothing that closing it would cut.
	pub fn poll_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self {
			Self::Moq(session) => session.poll_idle(waiter),
			Self::Link(link) => link.port.poll_idle(waiter),
		}
	}

	/// The transport's own totals, read once at the end so the `end` event carries
	/// what the session moved without the payload path paying for a second meter.
	pub fn bytes(&self) -> moq_auth::Bytes {
		let (sent, received) = match self {
			Self::Moq(session) => {
				let stats = session.stats();
				(stats.bytes_sent, stats.bytes_received)
			}
			Self::Link(link) => link.wire.as_ref().map(crossed).unzip(),
		};
		moq_auth::Bytes {
			sent: sent.unwrap_or_default(),
			received: received.unwrap_or_default(),
		}
	}
}

/// What was sent and received so far.
pub(crate) fn crossed(wire: &Wire) -> (u64, u64) {
	wire.refresh();
	(wire.sent_bytes(), wire.received_bytes())
}

impl Closed {
	/// What the auth server's `end` event says of it.
	pub fn reason(&self) -> String {
		match self {
			Self::Moq(moq_net::Error::Session(moq_net::SessionError::Cancel)) => "closed".to_string(),
			Self::Link(link::Error::Closed { code, .. }) if *code == link::CloseCode::NO_ERROR => "closed".to_string(),
			Self::Moq(err) => err.to_string(),
			Self::Link(err) => err.to_string(),
		}
	}
}

impl From<Closed> for anyhow::Error {
	fn from(closed: Closed) -> Self {
		match closed {
			Closed::Moq(err) => err.into(),
			Closed::Link(err) => err.into(),
		}
	}
}
