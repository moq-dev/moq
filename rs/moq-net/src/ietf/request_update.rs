//! The MAX_REQUEST_UPDATES Setup Option (draft-ietf-moq-transport-22).
//!
//! A request stream (SUBSCRIBE, PUBLISH_NAMESPACE, ...) can be refreshed in place with
//! REQUEST_UPDATE messages. Each is outstanding from when the peer sends it until its
//! REQUEST_OK or REQUEST_ERROR, and MAX_REQUEST_UPDATES caps how many a peer may leave
//! outstanding on one stream at once. We verify a request token asynchronously, so a slow
//! acceptor holds one renewal unanswered while more pile up behind it; this bound is what
//! stops that queue from growing without limit.
//!
//! The option is draft-22 (Option Type 0x08); advertising it lets a conforming peer
//! self-limit. Every draft holds a peer to the same bound, and exceeding it ends only that
//! request: the draft's session close (TOO_MANY_REQUEST_UPDATES) would cost every other
//! request on the session for one peer's flood.

use std::{collections::VecDeque, task::Poll};

use super::Version;
use crate::auth;

/// MAX_REQUEST_UPDATES Setup Option (Option Type 0x08). Even, so the value is a bare varint.
pub const OPTION: u64 = 0x08;

/// The most unacknowledged REQUEST_UPDATEs we accept on one request stream, counting the one
/// being verified, and the credit we advertise on drafts that define the option.
pub const MAX_REQUEST_UPDATES: u64 = 16;

/// Whether this version defines MAX_REQUEST_UPDATES. Draft-22 section 9.1.7 added it; the
/// drafts below carry no such Setup Option.
pub fn supported(version: Version) -> bool {
	!matches!(version, Version::Draft18)
}

/// A request's in-band renewal: the verdict on the token being verified, and the updates that
/// arrived behind it.
///
/// An answer names no Request ID, so updates are answered in arrival order: one
/// behind a pending verdict waits here until the verdict ahead of it resolves. The queue is
/// bounded by MAX_REQUEST_UPDATES, counting the one being verified.
pub(super) struct Renewal<T> {
	pending: Option<auth::RequestVerdict>,
	queued: VecDeque<T>,
}

impl<T> Default for Renewal<T> {
	fn default() -> Self {
		Self {
			pending: None,
			queued: VecDeque::new(),
		}
	}
}

/// An update past [`MAX_REQUEST_UPDATES`], which ends its request.
pub(super) struct Overflow;

impl<T> Renewal<T> {
	/// Whether a verdict is pending, so a new update must wait behind it.
	pub fn pending(&self) -> bool {
		self.pending.is_some()
	}

	/// Wait on `verdict`, the renewal an update carried.
	pub fn verify(&mut self, verdict: auth::RequestVerdict) {
		debug_assert!(self.pending.is_none(), "one renewal is verified at a time");
		self.pending = Some(verdict);
	}

	/// Queue `update` behind the pending verdict, counting it against the bound.
	pub fn queue(&mut self, update: T) -> Result<(), Overflow> {
		// Outstanding counts the one being verified plus those already queued.
		if self.queued.len() as u64 + 1 >= MAX_REQUEST_UPDATES {
			return Err(Overflow);
		}
		self.queued.push_back(update);
		Ok(())
	}

	/// The next queued update, once no verdict is pending.
	pub fn next(&mut self) -> Option<T> {
		match self.pending {
			Some(_) => None,
			None => self.queued.pop_front(),
		}
	}

	/// `Ready` with the pending verdict once it resolves.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Verdict> {
		let Some(verdict) = &self.pending else {
			return Poll::Pending;
		};
		let grant = std::task::ready!(verdict.poll_grant(waiter));
		let verdict = self.pending.take().expect("a pending renewal");
		Poll::Ready(Verdict { verdict, grant })
	}
}

/// A renewal's resolved verdict.
pub(super) struct Verdict {
	/// What renews the request grant, if the grant covers it.
	pub verdict: auth::RequestVerdict,
	/// The acceptor's grant, or its refusal.
	pub grant: Result<auth::Grant, auth::Refusal>,
}

/// Advertise our MAX_REQUEST_UPDATES credit, on versions that define the option.
pub fn into_setup(params: &mut super::Parameters, version: Version) {
	if supported(version) {
		params.set_varint(super::ParameterVarInt::MaxRequestUpdates, MAX_REQUEST_UPDATES);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The option rides SETUP only on the drafts that define it; an older peer sees nothing,
	/// which is what keeps the bound a negotiated contract rather than a surprise.
	#[test]
	fn advertised_only_on_draft_22() {
		let mut params = super::super::Parameters::default();
		into_setup(&mut params, Version::Draft22);
		assert_eq!(
			params.get_varint(super::super::ParameterVarInt::MaxRequestUpdates),
			Some(MAX_REQUEST_UPDATES)
		);

		let version = Version::Draft18;
		let mut params = super::super::Parameters::default();
		into_setup(&mut params, version);
		assert_eq!(
			params.get_varint(super::super::ParameterVarInt::MaxRequestUpdates),
			None,
			"{version} has no MAX_REQUEST_UPDATES option to advertise"
		);
	}
}
