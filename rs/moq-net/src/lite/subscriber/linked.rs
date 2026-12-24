//! The claims of a session over a link, whose Route Streams the link runs.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
	task::Poll,
};

use super::{
	Subscriber,
	routed::{coarsen, widest},
	served::Served,
};
use crate::{
	Path,
	auth::{Direction, View},
	discovery::Change,
	lite::link::{Keep, Rights},
	model::{Owed, Snapshot},
	route::{self, relay::Edit},
};

/// Feeds the origin the claims the link serves, asking for what its readers want.
pub(super) struct Linked {
	subscriber: Subscriber,
	rights: Arc<Rights>,
	/// What the peer may publish here, as last read.
	permit: View,
	served: Served,
	/// What the origin wants, relative to its root, and what holds its readers unsynced until
	/// the peer sent all it claims there.
	wants: BTreeMap<Path, Option<Snapshot>>,
	/// What the link was asked for, relative to the root.
	asking: BTreeSet<Path>,
	/// What the peer has yet to send all it claims within, in the origin's own paths. `None`
	/// before the link starts asking.
	unsynced: Option<BTreeSet<Path>>,
	/// Held until the peer answers every token and what they grant was read, as a prefix answered may
	/// still have more to show, and until it sent what it claims of the link's other services, which
	/// a session this one replaces may be the only way to.
	owed: Option<Owed>,
	/// Lets go of what the link serves, once every claim is left behind.
	keeper: Box<dyn Keep>,
	/// The link closed, or the peer runs no MoQ over it.
	over: bool,
}

impl Linked {
	pub(super) fn new(subscriber: Subscriber, rights: Arc<Rights>, keeper: Box<dyn Keep>) -> Self {
		Self {
			permit: subscriber.auth.view(Direction::Subscribe),
			served: Served::new(&subscriber),
			owed: Some(subscriber.origin.owe()),
			subscriber,
			rights,
			wants: BTreeMap::new(),
			asking: BTreeSet::new(),
			unsynced: None,
			keeper,
			over: false,
		}
	}

	pub(super) fn update(&mut self, changes: impl Iterator<Item = Change>) {
		for change in changes {
			match change {
				Change::Open(prefix, snapshot) => _ = self.wants.insert(prefix, Some(snapshot)),
				Change::Close(prefix) => _ = self.wants.remove(&prefix),
			}
		}
		if self.over {
			self.wants.values_mut().for_each(|snapshot| *snapshot = None);
		} else if self.unsynced.is_some() {
			self.ask();
		}
	}

	pub(super) fn poll(&mut self, waiter: &kio::Waiter) {
		if self.over {
			return;
		}
		if self.poll_claims(waiter).is_ready() {
			self.over = true;
			// It never delivers the rest.
			self.subscriber.origin.unsync();
			self.owed = None;
		}
	}

	/// Ready once the link serves nothing more.
	fn poll_claims(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Both are read ahead of the claims, so whatever they say arrived is served below before
		// anything is released.
		let answered = self.subscriber.auth.poll_answered(waiter).is_ready();
		while let Poll::Ready(unsynced) = self.rights.link.poll_unsynced(waiter, self.unsynced.as_ref()) {
			let Ok(unsynced) = unsynced else {
				return Poll::Ready(());
			};
			if self.unsynced.replace(unsynced).is_none() {
				self.ask();
			}
		}
		while let Poll::Ready(output) = self.rights.link.poll_serve(waiter) {
			let Ok(output) = output else {
				return Poll::Ready(());
			};
			// The link served it under a grant the session may have yet to read.
			self.rights.poll(waiter);
			let auth = &self.subscriber.auth;
			while let Poll::Ready(change) = auth.poll_changes(Direction::Subscribe, &mut self.permit, waiter) {
				self.permit.granted.apply(&change.granted);
				self.permit.limit.apply(&change.limit);
			}
			let link = &self.rights.link;
			(self.served).output(output, &self.permit.limit, |origin, broadcast, ok| {
				link.serving(origin, broadcast, ok)
			});
		}
		self.served.trim();
		if answered && self.owed.is_some() && self.rights.link.poll_synced(waiter).is_ready() {
			self.owed = None;
		}
		self.release();
		self.served.poll(waiter);
		Poll::Pending
	}

	/// Ask the peer for what the origin wants now, where that changed.
	fn ask(&mut self) {
		let wanted = coarsen(widest(&self.wants.keys().cloned().collect()), &BTreeSet::new());
		let edit = Edit {
			remove: self.asking.difference(&wanted).cloned().collect(),
			add: wanted.difference(&self.asking).cloned().collect(),
		};
		if edit.remove.is_empty() && edit.add.is_empty() {
			return;
		}
		// A want too long for a path names nothing to ask for, and `coarsen` keeps the rest
		// within what one request carries.
		if let Err(err) = self.rights.link.watch(edit) {
			tracing::debug!(%err, "asking the link for claims");
			return;
		}
		self.asking = wanted;
	}

	/// Release each want the peer sent everything it claims within.
	fn release(&mut self) {
		let root = self.subscriber.origin.root();
		let Some(unsynced) = &self.unsynced else { return };
		// Asked for more coarsely, a want lies within what is missing.
		let missing: BTreeSet<Path> = unsynced.iter().filter_map(|path| path.strip_prefix(root)).collect();
		for (want, snapshot) in &mut self.wants {
			if snapshot.is_some()
				&& !route::within_any(want, &missing)
				&& route::within_set(&missing, want).next().is_none()
			{
				*snapshot = None;
			}
		}
	}
}

impl Drop for Linked {
	fn drop(&mut self) {
		let keeper = &self.keeper;
		(self.served).orphan(|origin, broadcast, left| keeper.orphan(origin, broadcast, left));
	}
}
