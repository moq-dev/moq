//! Whose metadata a tunnel or a push carries, among a session's live credentials.

use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex, PoisonError, Weak},
};

use moq_auth::Prefixes;

/// Where one live credential may dial and push, and the metadata its grant carries.
pub(super) struct Held {
	dial: Prefixes,
	push: Prefixes,
	metadata: Arc<BTreeMap<String, String>>,
}

impl Held {
	pub(super) fn new(dial: &Prefixes, push: &Prefixes, metadata: &Arc<BTreeMap<String, String>>) -> Self {
		Self {
			dial: dial.clone(),
			push: push.clone(),
			metadata: metadata.clone(),
		}
	}
}

/// The auth server's [metadata](moq_auth::Grant::metadata) for each tunnel a session dials and
/// track it pushes, which [`Lease::metadata`](super::Lease::metadata) hands out.
///
/// It follows the lease as credentials come, go, and are re-checked, without borrowing it or
/// keeping it alive.
#[derive(Clone, Debug)]
pub struct Metadata(Weak<Mutex<BTreeMap<u64, Held>>>);

impl Metadata {
	/// The metadata a tunnel dialed now at `path`, relative to
	/// [`Granted::root`](super::Granted::root), carries: that of the credential the client
	/// presented last among those whose `dial` covers it. A token presented again, as after an
	/// auth server outage, counts from then.
	///
	/// `None` when no live credential covers `path`, or the lease is gone. An empty set is a
	/// connection the auth server said nothing about, never an internal or trusted one.
	pub fn dialed(&self, path: &str) -> Option<Arc<BTreeMap<String, String>>> {
		self.last(|held| held.dial.matches(path))
	}

	/// As [`dialed`](Self::dialed), for a track pushed now to `path`, by the credentials' `push`.
	pub(crate) fn pushed(&self, path: &str) -> Option<Arc<BTreeMap<String, String>>> {
		self.last(|held| held.push.matches(path))
	}

	/// What the credential presented last among those that `covers` says.
	fn last(&self, covers: impl Fn(&Held) -> bool) -> Option<Arc<BTreeMap<String, String>>> {
		let live = self.0.upgrade()?;
		let live = live.lock().unwrap_or_else(PoisonError::into_inner);
		let held = live.values().rev().find(|held| covers(held))?;
		Some(held.metadata.clone())
	}
}

/// The lease's side of a [`Metadata`]: what each live credential holds, by when the client last
/// presented it.
#[derive(Clone, Default)]
pub(super) struct Live(Arc<Mutex<BTreeMap<u64, Held>>>);

impl Live {
	/// Replace every credential, each with when the client last presented it.
	pub(super) fn set(&self, credentials: impl IntoIterator<Item = (u64, Held)>) {
		let held = (credentials.into_iter())
			.filter(|(_, held)| !held.dial.is_empty() || !held.push.is_empty())
			.collect();
		*self.0.lock().unwrap_or_else(PoisonError::into_inner) = held;
	}

	/// Move the credential last presented at `before` to `now`.
	pub(super) fn presented(&self, before: u64, now: u64) {
		if before == now {
			return;
		}
		let mut live = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		// A credential that neither dials nor pushes anywhere is not held.
		if let Some(held) = live.remove(&before) {
			live.insert(now, held);
		}
	}

	pub(super) fn handle(&self) -> Metadata {
		Metadata(Arc::downgrade(&self.0))
	}
}
