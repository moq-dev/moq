//! The latest changes to the routes of identities limited to exact paths, read by any number of
//! independently paced sessions.
//!
//! Only such an identity's routes may serve no path a reader can ask for, and whether one does
//! depends on every route of the identity covering the path ([`super::Consumer::serves`]), so a
//! session judging a claim judges it again when any of those changes.

use std::{
	collections::{BTreeMap, HashMap},
	task::{Poll, ready},
};

use crate::{Identity, Path, util::shrink};

/// A route of an identity, at the absolute prefix it is filed at.
type Filing = (Identity, Path);

/// The last change of each filing, so repeated ones cost no more room.
#[derive(Default)]
struct Log {
	revision: u64,
	/// The newest revision dropped: a reader behind it missed a change.
	base: u64,
	edits: BTreeMap<u64, Filing>,
	last: HashMap<Filing, u64>,
}

/// How many holds readers have on each identity (see [`Limited::hold`]).
type Holds = kio::Lock<HashMap<Identity, usize>>;

/// Records the changes, under the route table's lock.
#[derive(Default)]
pub(super) struct Changes {
	log: kio::Producer<Log>,
	/// How many routes limited to exact paths each identity has, live or not.
	limited: HashMap<Identity, usize>,
	held: Holds,
}

impl Changes {
	/// Whether no route is limited and no reader holds an identity, so nothing is recorded.
	pub fn is_empty(&self) -> bool {
		self.limited.is_empty() && self.held.lock().is_empty()
	}

	/// Count a limited route of `identity`.
	pub fn add(&mut self, identity: &Identity) {
		*self.limited.entry(identity.clone()).or_default() += 1;
	}

	/// Undo one [`Self::add`].
	pub fn remove(&mut self, identity: &Identity) {
		if let Some(count) = self.limited.get_mut(identity) {
			*count -= 1;
			if *count == 0 {
				self.limited.remove(identity);
				shrink(&mut self.limited);
			}
		}
	}

	/// Record that what a route of `identity` filed at `prefix` serves changed, unless none of its
	/// routes is limited and no reader holds it. Keeps no more changes than the table has `routes`, so a reader that
	/// missed one judges everything again only after about as many changes as that costs.
	pub fn record(&self, identity: &Identity, prefix: &Path, routes: usize) {
		if !self.limited.contains_key(identity) && !self.held.lock().contains_key(identity) {
			return;
		}
		let Ok(mut log) = self.log.write() else {
			return;
		};
		let log = &mut *log;
		log.revision += 1;
		let filing = (identity.clone(), prefix.clone());
		if let Some(last) = log.last.insert(filing.clone(), log.revision) {
			log.edits.remove(&last);
		}
		log.edits.insert(log.revision, filing);
		while log.edits.len() > routes.max(1)
			&& let Some((revision, filing)) = log.edits.pop_first()
		{
			log.last.remove(&filing);
			log.base = revision;
		}
		shrink(&mut log.last);
	}

	/// Read the changes from here on.
	pub fn subscribe(&self) -> Limited {
		let log = self.log.consume();
		let seen = log.read().revision;
		Limited {
			log,
			seen,
			held: self.held.clone(),
		}
	}
}

/// Reads the changes to the routes of identities limited to exact paths.
pub(crate) struct Limited {
	log: kio::Consumer<Log>,
	seen: u64,
	held: Holds,
}

/// Keeps an identity's changes recorded; see [`Limited::hold`].
pub(crate) struct Hold {
	identity: Identity,
	held: Holds,
}

impl Drop for Hold {
	fn drop(&mut self) {
		let mut held = self.held.lock();
		if let Some(count) = held.get_mut(&self.identity) {
			*count -= 1;
			if *count == 0 {
				held.remove(&self.identity);
				shrink(&mut *held);
			}
		}
	}
}

/// What changed since a [`Limited`] was last read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Affected {
	/// The routes at these absolute prefixes, by identity.
	Filings(Vec<Filing>),
	/// More than was kept: any route may have.
	All,
}

impl Limited {
	/// Record the changes to `identity` even once its last limited route leaves: a claim judged by
	/// that route is judged again by whatever route of the identity arrives next.
	pub fn hold(&self, identity: &Identity) -> Hold {
		*self.held.lock().entry(identity.clone()).or_default() += 1;
		Hold {
			identity: identity.clone(),
			held: self.held.clone(),
		}
	}

	/// The changes since the last read, pending while there are none.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Affected> {
		let seen = self.seen;
		let read = self.log.poll(waiter, |log| {
			if log.revision == seen {
				return Poll::Pending;
			}
			let moved = match seen < log.base {
				true => Affected::All,
				false => Affected::Filings(log.edits.range(seen + 1..).map(|(_, filing)| filing.clone()).collect()),
			};
			Poll::Ready((log.revision, moved))
		});
		match ready!(read) {
			Ok((revision, moved)) => {
				self.seen = revision;
				Poll::Ready(moved)
			}
			// The origin is gone, and every claim ends with it.
			Err(_) => Poll::Pending,
		}
	}
}

#[cfg(test)]
#[path = "limited_test.rs"]
mod test;
