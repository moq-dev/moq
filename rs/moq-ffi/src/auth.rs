//! What the peer lets a session do.

use crate::error::MoqError;
use crate::ffi::Polled;

/// What the peer lets this side do, in this side's own paths.
///
/// Each entry is a path prefix covering that path and everything beneath it. An empty list
/// grants nothing in that direction; the empty prefix `""` grants everything.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MoqGrant {
	/// The broadcast prefixes this side may publish to the peer.
	pub publish: Vec<String>,
	/// The broadcast prefixes this side may subscribe to from the peer.
	pub subscribe: Vec<String>,
	/// How long until the grant lapses, measured when it was read, or `None` for never.
	pub expires: Option<std::time::Duration>,
}

impl From<moq_net::auth::Grant> for MoqGrant {
	fn from(grant: moq_net::auth::Grant) -> Self {
		let prefixes = |prefixes: &moq_net::Prefixes| prefixes.iter().map(ToString::to_string).collect();
		Self {
			publish: prefixes(&grant.publish),
			subscribe: prefixes(&grant.subscribe),
			expires: grant
				.expires
				.map(|expires| crate::ffi::duration(expires.saturating_duration_since(kio::clock::wall()))),
		}
	}
}

/// Follows the grant a session's peer gave it: the union of every token the session
/// presented.
///
/// Returned by [`MoqSession::grants`](crate::session::MoqSession::grants). AUTH is only on
/// `moq-lite-07`; elsewhere the grant stays `None`.
#[derive(uniffi::Object)]
pub struct MoqGrantConsumer {
	/// The watch behind [`grant`](Self::grant), which reads without the lock.
	peek: moq_net::auth::Watch,
	/// The watch behind [`changed`](Self::changed), which tracks what it last returned.
	changed: Polled<moq_net::auth::Watch>,
}

impl MoqGrantConsumer {
	pub(crate) fn new(handle: &moq_net::auth::Handle) -> Self {
		Self {
			peek: handle.grant(),
			changed: Polled::new(handle.grant()),
		}
	}
}

#[uniffi::export]
impl MoqGrantConsumer {
	/// The grant now, or `None` until the peer first answers a token. A client session reads
	/// `None` while it reconnects.
	pub fn grant(&self) -> Option<MoqGrant> {
		let _guard = crate::ffi::enter();
		self.peek.peek().map(Into::into)
	}

	/// Read the current grant and use it as the baseline for the next change.
	pub fn read(&self) -> Option<MoqGrant> {
		let _guard = crate::ffi::enter();
		self.changed
			.peek_mut(|watch| watch.read())
			.unwrap_or_else(|| self.peek.peek())
			.map(Into::into)
	}

	/// Wait for the grant to differ from the one this last returned, or held when it was
	/// made, returning it.
	///
	/// Errors once nothing will change it again: a client's connection or a server's
	/// session ended, or [`cancel`](Self::cancel). A reconnect is not an end.
	pub async fn changed(&self) -> Result<Option<MoqGrant>, MoqError> {
		self.changed
			.wait(|watch, waiter| {
				watch
					.poll_changed(waiter)
					.map_ok(|grant| grant.map(Into::into))
					.map_err(watch_error)
			})
			.await
	}

	/// Cancel all current and future [`changed`](Self::changed) calls.
	pub fn cancel(&self) {
		self.changed.cancel();
	}
}

/// The peer's latest answer for one token.
#[derive(Clone, Debug, uniffi::Enum)]
pub enum MoqTokenVerdict {
	/// No answer yet, including while the token is unconfigured.
	Pending,
	/// The peer accepted the token.
	Granted,
	/// The token was refused, revoked, or ended with an error.
	Refused {
		/// Why the token ended.
		error: MoqError,
	},
	/// A verdict this version cannot name.
	Unknown,
}

/// One token's verdict and its own grant on the live session.
#[derive(Clone, Debug, uniffi::Record)]
pub struct MoqTokenStatus {
	/// The latest answer, which can outlive the session that gave it.
	pub verdict: MoqTokenVerdict,
	/// Absent until granted, while offline, and once the grant ends.
	pub grant: Option<MoqGrant>,
}

impl From<moq_net::auth::TokenStatus> for MoqTokenStatus {
	fn from(status: moq_net::auth::TokenStatus) -> Self {
		Self {
			verdict: match status.verdict {
				None => MoqTokenVerdict::Pending,
				Some(Ok(())) => MoqTokenVerdict::Granted,
				Some(Err(error)) => MoqTokenVerdict::Refused { error: error.into() },
			},
			grant: status.grant.map(Into::into),
		}
	}
}

/// Follows one token past its first answer, including revocations and reconnects.
#[derive(uniffi::Object)]
pub struct MoqTokenWatch {
	// A snapshot must neither consume a change nor depend on the cancellable wait.
	peek: moq_net::auth::TokenWatch,
	/// The cursor behind [`changed`](Self::changed), which tracks what it last returned.
	changed: Polled<moq_net::auth::TokenWatch>,
}

impl MoqTokenWatch {
	pub(crate) fn new(tokens: &moq_net::auth::Tokens, token: &moq_net::auth::Token) -> Self {
		let mut changed = tokens.watch(token);
		Self {
			peek: tokens.watch(token),
			changed: Polled::new(changed),
		}
	}
}

#[uniffi::export]
impl MoqTokenWatch {
	/// Read the current status without consuming a change, even after cancellation.
	pub fn status(&self) -> MoqTokenStatus {
		let _guard = crate::ffi::enter();
		self.peek.peek().into()
	}

	/// Read the current status and use it as the baseline for the next change.
	pub fn read(&self) -> MoqTokenStatus {
		let _guard = crate::ffi::enter();
		self.changed
			.peek_mut(|watch| watch.read())
			.unwrap_or_else(|| self.peek.peek())
			.into()
	}

	/// Wait for the status to differ from the one this last returned, or held when it was made.
	/// A refusal is a status. The wait errors when the connection ends or the watch is cancelled.
	pub async fn changed(&self) -> Result<MoqTokenStatus, MoqError> {
		self.changed
			.wait(|watch, waiter| watch.poll_changed(waiter).map_ok(Into::into).map_err(watch_error))
			.await
	}

	/// Cancel all current and future waits without withdrawing the token.
	pub fn cancel(&self) {
		self.changed.cancel();
	}
}

// Auth watches end with stream CANCELLED on clean session shutdown.
fn watch_error(error: moq_net::Error) -> MoqError {
	match error {
		moq_net::Error::Stream(moq_net::StreamError::Cancel) => MoqError::Closed,
		error => error.into(),
	}
}

/// A token this side presented on a session, which a route or claim names with `set_auth`.
///
/// Returned by [`MoqSession::credential`](crate::session::MoqSession::credential). It stays
/// presented until [`cancel`](Self::cancel) or the last handle is released and no route or
/// claim names it, answered or not.
#[derive(uniffi::Object)]
pub struct MoqCredential {
	/// The credential itself, released on cancel.
	inner: Polled<moq_net::auth::Credential>,
}

impl MoqCredential {
	pub(crate) fn new(credential: moq_net::auth::Credential) -> Self {
		Self {
			inner: Polled::new(credential),
		}
	}

	/// The credential to name on a route or claim, refused with `Cancelled` once cancelled.
	pub(crate) fn credential(&self) -> Result<moq_net::auth::Credential, MoqError> {
		self.inner.peek(Clone::clone).ok_or(MoqError::Cancelled)
	}
}

#[uniffi::export]
impl MoqCredential {
	/// Wait for the peer's first verdict on the token: `Ok` once a peer accepts it, at once on
	/// moq-transport, where only the requests that name it carry the token.
	///
	/// The peer's refusal is a [`MoqError::Protocol`] carrying its code,
	/// [`MoqError::Unsupported`] when neither the session nor its requests can carry a token
	/// (moq-lite without AUTH), and [`MoqError::Cancelled`] once [`cancel`](Self::cancel) ran.
	pub async fn answered(&self) -> Result<(), MoqError> {
		self.inner
			.wait(|credential, waiter| credential.poll_answered(waiter).map_err(Into::into))
			.await
	}

	/// Release the credential here, not when the handle is: withdrawn at once unless a route
	/// or claim still names it, and every [`answered`](Self::answered) call ends with
	/// `Cancelled`. Terminal.
	pub fn cancel(&self) {
		self.inner.cancel();
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	/// Cancelling releases a wait no grant change will end.
	#[tokio::test]
	async fn cancel_ends_a_pending_wait() {
		let handle = moq_net::auth::Handle::new();
		let grants = std::sync::Arc::new(super::MoqGrantConsumer::new(&handle));
		let waiting = tokio::spawn({
			let grants = grants.clone();
			async move { grants.changed().await }
		});
		// Let the wait park before cancelling it.
		tokio::task::yield_now().await;
		grants.cancel();
		let result = kio::clock::timeout(Duration::from_secs(5), waiting)
			.await
			.expect("the wait outlived its cancel")
			.unwrap();
		assert!(matches!(result, Err(crate::error::MoqError::Cancelled)), "{result:?}");
	}
}
