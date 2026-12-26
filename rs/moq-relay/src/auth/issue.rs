//! What a session's credentials earn it, whichever protocol presents them.

use bytes::Bytes;
use futures_util::future::Either;
use kixel_net::link;
use moq_net::{SessionError, auth};

/// The code a link closes or refuses with, which shares its registry with MoQ sessions.
pub(crate) fn code(code: &SessionError) -> link::CloseCode {
	link::CloseCode(code.to_code())
}

/// Turns a link away as a MoQ session is with `why`.
pub(crate) fn refusal(why: &SessionError, reason: impl Into<String>) -> link::Refusal {
	link::Refusal::new(code(why), reason)
}

/// Decides what the credential a session connected with earns.
pub(crate) enum Handle {
	Moq(auth::Handle),
	Link(link::Control),
}

impl From<auth::Handle> for Handle {
	fn from(handle: auth::Handle) -> Self {
		Self::Moq(handle)
	}
}

impl Handle {
	pub(super) fn authorize(&self, grant: &auth::Grant) {
		match self {
			Self::Moq(handle) => handle.authorize(grant),
			Self::Link(link) => link.grant(grant.clone()),
		}
	}
}

/// The credentials a session presents once it runs.
pub(crate) enum Requests {
	Moq(auth::Requests),
	Link(link::Control),
}

impl From<auth::Requests> for Requests {
	fn from(requests: auth::Requests) -> Self {
		Self::Moq(requests)
	}
}

impl Requests {
	/// The next one, or `None` once no more come.
	pub(super) async fn next(&mut self) -> Option<Request> {
		match self {
			Self::Moq(requests) => requests.next().await.map(Request::Moq),
			Self::Link(link) => link.auth().await.ok().map(Request::Link),
		}
	}
}

/// A credential waiting for what it earns.
pub(super) enum Request {
	Moq(auth::Request),
	Link(link::Auth),
}

impl Request {
	/// The credential, or `None` when it asks for what the session connected with.
	pub fn token(&self) -> Option<&Bytes> {
		match self {
			Self::Moq(request) => Some(request.token()).filter(|token| !token.is_empty()),
			Self::Link(request) => Some(request.credential().as_bytes()),
		}
	}

	/// Whether the peer no longer waits for the answer.
	pub fn withdrawn(&self) -> bool {
		use futures_util::FutureExt as _;
		match self {
			Self::Moq(request) => request.closed().now_or_never().is_some(),
			Self::Link(request) => request.poll_withdrawn(&kio::Waiter::noop()).is_ready(),
		}
	}

	pub fn accept(self, grant: auth::Grant) -> Issued {
		match self {
			Self::Moq(request) => Issued::Moq(request.accept(grant)),
			Self::Link(request) => Issued::Link(request.grant(grant)),
		}
	}

	pub fn reject(self, code: SessionError, reason: impl Into<String>) {
		match self {
			Self::Moq(request) => request.reject(code, reason),
			Self::Link(request) => request.refuse(refusal(&code, reason)),
		}
	}
}

/// What a credential earned, until this drops.
pub(super) enum Issued {
	Moq(auth::Issued),
	Link(link::Issued),
}

impl Issued {
	pub fn update(&self, grant: auth::Grant) {
		match self {
			Self::Moq(issued) => issued.update(grant),
			Self::Link(issued) => issued.grant(grant),
		}
	}

	pub fn revoke(self, code: SessionError, reason: impl Into<String>) {
		match self {
			Self::Moq(issued) => issued.revoke(code, reason),
			Self::Link(issued) => issued.revoke(refusal(&code, reason)),
		}
	}

	/// Wait for the peer to withdraw the credential, or for the session to close.
	pub fn withdrawn(&self) -> impl Future<Output = ()> + Send + 'static {
		use futures_util::FutureExt as _;
		match self {
			Self::Moq(issued) => Either::Left(issued.closed().map(drop)),
			Self::Link(issued) => Either::Right(issued.withdrawn()),
		}
	}
}
