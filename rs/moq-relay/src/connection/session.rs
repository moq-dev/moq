//! What a connection runs, whichever protocol its peer speaks.

use std::{ops::Deref, sync::Arc};

use crate::auth::Handle;

/// A running session, whether it has its connection to itself or shares a kixel link with the
/// peer's tunnels. Clones share it, and it closes once the last one drops.
#[derive(Clone)]
pub(crate) struct Session(Arc<moq_net::Session>);

impl From<moq_net::Session> for Session {
	fn from(session: moq_net::Session) -> Self {
		Self(Arc::new(session))
	}
}

impl Deref for Session {
	type Target = moq_net::Session;

	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

impl Session {
	/// The table keeps no session open.
	pub fn downgrade(&self) -> std::sync::Weak<moq_net::Session> {
		Arc::downgrade(&self.0)
	}

	/// The protocol negotiated.
	pub fn protocol(&self) -> String {
		match self.link() {
			Some(_) => kixel_net::ALPN.to_owned(),
			None => self.version().to_string(),
		}
	}

	/// Decides what the credential it connected with earns. A link's covers its tunnels too.
	pub fn handle(&self) -> Handle {
		match self.link() {
			Some(link) => Handle::Link(link.clone()),
			None => Handle::Moq(self.auth()),
		}
	}

	/// Close it once what it carries is delivered.
	pub async fn close(&self) -> Result<(), moq_net::Error> {
		moq_net::Session::clone(self).close().await
	}

	/// The transport's own totals, read once at the end so the `end` event carries
	/// what the session moved without the payload path paying for a second meter.
	pub fn bytes(&self) -> moq_auth::Bytes {
		let stats = self.stats();
		moq_auth::Bytes {
			sent: stats.bytes_sent.unwrap_or_default(),
			received: stats.bytes_received.unwrap_or_default(),
		}
	}
}

/// What the auth server's `end` event says of why a session closed.
// scan:allow(error-branch, edge): words the logged reason a session closed
pub(crate) fn reason(closed: &moq_net::Error) -> String {
	match closed {
		moq_net::Error::Session(moq_net::SessionError::Cancel) => "closed".to_string(),
		err => err.to_string(),
	}
}
