//! Whose metadata a tunnel carries, among a session's live credentials.

use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex, PoisonError, Weak},
};

use moq_auth::Prefixes;

/// One live credential's `dial` and the metadata its grant carries.
struct Held {
	dial: Prefixes,
	metadata: Arc<BTreeMap<String, String>>,
}

/// The auth server's [metadata](moq_auth::Grant::metadata) for each tunnel a session dials,
/// which [`Lease::metadata`](super::Lease::metadata) hands out.
///
/// It follows the lease as credentials come, go, and are re-checked, without borrowing it or
/// keeping it alive.
#[derive(Clone, Debug)]
pub struct Metadata(Weak<Mutex<Vec<Held>>>);

impl Metadata {
	/// The metadata a tunnel dialed now at `path`, relative to
	/// [`Granted::root`](super::Granted::root), carries: that of the credential the client
	/// presented last among those whose `dial` covers it. A token presented again, as after an
	/// auth server outage, counts from then.
	///
	/// `None` when no live credential covers `path`, or the lease is gone. An empty set is a
	/// connection the auth server said nothing about, never an internal or trusted one.
	pub fn dialed(&self, path: &str) -> Option<Arc<BTreeMap<String, String>>> {
		let live = self.0.upgrade()?;
		let live = live.lock().unwrap_or_else(PoisonError::into_inner);
		let held = live.iter().find(|held| held.dial.matches(path))?;
		Some(held.metadata.clone())
	}
}

/// The lease's side of a [`Metadata`]: what each live credential holds, the last presented first.
#[derive(Clone, Default)]
pub(super) struct Live(Arc<Mutex<Vec<Held>>>);

impl Live {
	/// Replace every credential, given the last presented first.
	pub(super) fn set<'a>(
		&self,
		credentials: impl IntoIterator<Item = (&'a Prefixes, &'a Arc<BTreeMap<String, String>>)>,
	) {
		let held = (credentials.into_iter())
			.filter(|(dial, _)| !dial.is_empty())
			.map(|(dial, metadata)| Held {
				dial: dial.clone(),
				metadata: metadata.clone(),
			})
			.collect();
		*self.0.lock().unwrap_or_else(PoisonError::into_inner) = held;
	}

	pub(super) fn handle(&self) -> Metadata {
		Metadata(Arc::downgrade(&self.0))
	}
}
