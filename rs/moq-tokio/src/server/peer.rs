//! Which protocol an accepted connection runs.

use super::{Incoming, Request, Under};
use crate::transport::Carries;

/// What a client connected for, from [`Listener::accept_peer`](super::Listener::accept_peer).
#[cfg_attr(
	feature = "_kixel",
	expect(clippy::large_enum_variant, reason = "moved a few times, once per connection")
)]
#[non_exhaustive]
pub enum Peer {
	/// A MoQ session.
	Moq(Request),
	/// A [`link`](crate::link), which only a server with [`Config::link`](super::Config::link) is asked for.
	#[cfg(feature = "_kixel")]
	Link(crate::link::Request),
}

impl Peer {
	/// Read SETUP on `session` by the accept deadline, the one path every transport takes once
	/// its connection is established, for whichever protocol it negotiated.
	pub(crate) async fn accept<S>(
		server: &moq_net::Server,
		session: S,
		under: Under,
		incoming: Incoming,
	) -> crate::Result<Self>
	where
		S: Carries,
	{
		#[cfg(feature = "_kixel")]
		if moq_net::transport::poll::Session::protocol(&session) == Some(kixel_net::ALPN) {
			let request = crate::link::Request::accept(session.into(), under, server.receive_window(), incoming);
			return Ok(Self::Link(request.await?));
		}
		Ok(Self::Moq(Request::accept(server, session, under, incoming).await?))
	}

	/// [`Self::accept`] a QMux session.
	pub(crate) async fn accept_qmux(
		server: &moq_net::Server,
		session: qmux::Session,
		incoming: Incoming,
	) -> crate::Result<Self> {
		let under = Under::Qmux(session.clone());
		Self::accept(server, session, under, incoming).await
	}

	/// The MoQ session, turning away a link nobody asked to be handed.
	pub(crate) fn moq(self) -> crate::Result<Request> {
		match self {
			Self::Moq(request) => Ok(request),
			#[cfg(feature = "_kixel")]
			Self::Link(request) => {
				tracing::debug!(?request, "refused a link where only MoQ is accepted");
				Err(crate::Error::UnexpectedLink)
			}
		}
	}
}
