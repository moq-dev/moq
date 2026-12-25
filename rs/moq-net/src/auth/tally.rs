//! Count grants and maintain their maximal members, including those uncovered on removal.

use super::Map;
use std::collections::BTreeSet;

use super::Grant;
use crate::{Prefix, Prefixes};

#[derive(Default)]
pub(super) struct Tally {
	/// Changes only with the grant a public watch would see, including its expiry.
	pub(super) revision: u64,
	pub(super) publish: Counts,
	pub(super) subscribe: Counts,
	expires: Map<kio::clock::Wall, usize>,
}

impl Tally {
	/// Replace one grant, reporting even an expiry-only change.
	pub(super) fn replace(&mut self, before: Option<&Grant>, after: Option<&Grant>) -> bool {
		let none = Prefixes::new();
		let publish = self.publish.replace(
			before.map_or(&none, |grant| &grant.publish),
			after.map_or(&none, |grant| &grant.publish),
		);
		let subscribe = self.subscribe.replace(
			before.map_or(&none, |grant| &grant.subscribe),
			after.map_or(&none, |grant| &grant.subscribe),
		);
		let earliest = self.expires.first_key_value().map(|(expires, _)| *expires);
		if let Some(expires) = after.and_then(|grant| grant.expires) {
			self.expires.increment(expires);
		}
		if let Some(expires) = before.and_then(|grant| grant.expires)
			&& let Some(count) = self.expires.get_mut(&expires)
		{
			*count -= 1;
			if *count == 0 {
				self.expires.remove(&expires);
			}
		}
		let changed = publish || subscribe || earliest != self.expires.first_key_value().map(|(expires, _)| *expires);
		if changed {
			self.revision += 1;
		}
		changed
	}

	/// Only public watches need a materialized grant.
	pub(super) fn union(&self) -> Grant {
		let mut union = Grant::default();
		union.publish = self.publish.members.prefixes();
		union.subscribe = self.subscribe.members.prefixes();
		union.expires = self.expires.first_key_value().map(|(expires, _)| *expires);
		union
	}

	#[cfg(test)]
	fn is_empty(&self) -> bool {
		self.publish.counts.len() == 0 && self.subscribe.counts.len() == 0 && self.expires.len() == 0
	}
}

/// A reduced set in segment order. A covering member can only be the predecessor.
#[derive(Clone, Default, Debug)]
pub(crate) struct Members(Map<Prefix, ()>);

impl From<Prefixes> for Members {
	fn from(prefixes: Prefixes) -> Self {
		Self(prefixes.into_iter().collect())
	}
}

impl Members {
	pub(crate) fn prefixes(&self) -> Prefixes {
		self.0.keys().cloned().collect()
	}

	#[cfg(feature = "async")]
	pub(crate) fn paths(&self) -> impl Iterator<Item = crate::Path> + '_ {
		self.0.keys().filter_map(|p| crate::Path::new(p.as_str()).ok())
	}

	/// Initial intersection before a reader starts applying edits.
	#[cfg(feature = "async")]
	pub(crate) fn intersect(&self, other: &Self) -> Self {
		Self(self.0.keys().flat_map(|prefix| other.clip(prefix)).cloned().collect())
	}

	#[cfg(feature = "async")]
	fn clip<'a>(&'a self, prefix: &'a Prefix) -> impl Iterator<Item = &'a Prefix> {
		let covered = self.covers(prefix);
		covered
			.then_some(prefix)
			.into_iter()
			.chain(self.beneath(prefix).take_while(move |_| !covered))
	}

	fn covers(&self, prefix: &Prefix) -> bool {
		self.0.floor(prefix).is_some_and(|p| p.matches(prefix.as_str()))
	}

	pub(crate) fn matches(&self, path: &str) -> bool {
		// A path may contain a literal wildcard, though no grant can. Check the heads
		// before that segment too.
		if self.0.keys().next().is_some_and(Prefix::is_empty) {
			return true;
		}
		let head = match path.split_once('*') {
			Some(_) => kixel_net::path::parts(path)
				.take_while(|part| !part.contains('*'))
				.collect::<Vec<_>>()
				.join("/"),
			None => return Prefix::try_from(path).is_ok_and(|prefix| self.covers(&prefix)),
		};
		Prefix::try_from(head).is_ok_and(|prefix| self.covers(&prefix))
	}

	#[cfg(feature = "async")]
	pub(crate) fn overlaps(&self, path: &str) -> bool {
		self.matches(path) || Prefix::try_from(path).is_ok_and(|p| self.beneath(&p).next().is_some())
	}

	#[cfg(feature = "async")]
	pub(crate) fn beneath<'a>(&'a self, prefix: &'a Prefix) -> impl Iterator<Item = &'a Prefix> {
		self.0
			.range_from(prefix)
			.map(|(p, _)| p)
			.take_while(|p| prefix.matches(p.as_str()))
	}

	#[cfg(feature = "async")]
	pub(crate) fn apply(&mut self, delta: &Delta) {
		for p in &delta.gone {
			self.0.remove(p);
		}
		for p in &delta.came {
			self.0.insert(p.clone(), ());
		}
	}
}

/// Walk two sorted sets together without buffering either side's edits.
fn difference<'a>(
	a: impl Iterator<Item = &'a Prefix>,
	b: impl Iterator<Item = &'a Prefix>,
) -> impl Iterator<Item = &'a Prefix> {
	let mut b = b.peekable();
	a.filter(move |p| {
		while b.peek().is_some_and(|q| q < p) {
			b.next();
		}
		b.peek() != Some(p)
	})
}

/// The exact symmetric difference between two reduced sets.
#[derive(Default, Debug)]
pub(crate) struct Delta {
	pub(crate) gone: BTreeSet<Prefix>,
	pub(crate) came: BTreeSet<Prefix>,
}

impl Delta {
	pub(crate) fn is_empty(&self) -> bool {
		self.gone.is_empty() && self.came.is_empty()
	}

	fn removed(&mut self, prefix: Prefix) {
		if !self.came.remove(&prefix) {
			self.gone.insert(prefix);
		}
	}

	fn added(&mut self, prefix: Prefix) {
		if !self.gone.remove(&prefix) {
			self.came.insert(prefix);
		}
	}

	#[cfg(feature = "async")]
	pub(crate) fn between(before: &Members, after: &Members) -> Self {
		Self {
			gone: difference(before.0.keys(), after.0.keys()).cloned().collect(),
			came: difference(after.0.keys(), before.0.keys()).cloned().collect(),
		}
	}

	/// Append a change through a second, unchanged constraint. Intersections that
	/// survive a parent changing to a child cancel, as do opposite edits in one poll.
	#[cfg(feature = "async")]
	pub(crate) fn intersect(&mut self, change: &Self, other: &Members) {
		for (set, edit) in [
			(&change.gone, Self::removed as fn(&mut Self, Prefix)),
			(&change.came, Self::added),
		] {
			for p in set {
				for member in other.clip(p) {
					edit(self, member.clone());
				}
			}
		}
	}

	/// Follow with `next`, a change from where this one leaves the set: opposite changes cancel,
	/// so the result is the exact change across both.
	#[cfg(feature = "async")]
	pub(crate) fn then(&mut self, next: &Self) {
		for p in &next.gone {
			self.removed(p.clone());
		}
		for p in &next.came {
			self.added(p.clone());
		}
	}
}

/// The latest change to each member, indexed both ways. A reader compares the
/// touched keys with its own state, so arbitrarily many flips coalesce to one.
#[derive(Default)]
pub(super) struct Counts {
	counts: Map<Prefix, usize>,
	pub(super) members: Members,
	pub(super) epoch: u64,
	base_epoch: u64,
	last: Map<Prefix, u64>,
	changes: Map<(u64, Prefix), ()>,
}

impl Counts {
	fn replace(&mut self, before: &Prefixes, after: &Prefixes) -> bool {
		let gone = difference(before.iter(), after.iter());
		let came = difference(after.iter(), before.iter());
		let mut delta = Delta::default();
		// Add first, so a replacement child is already counted when its parent goes.
		for prefix in came {
			if self.counts.increment(prefix.clone()) > 1 || self.members.covers(prefix) {
				continue;
			}
			while let Some(shadowed) = self
				.members
				.0
				.at_or_after(prefix)
				.filter(|p| prefix.matches(p.as_str()))
				.cloned()
			{
				self.members.0.remove(&shadowed);
				delta.removed(shadowed);
			}
			self.members.0.insert(prefix.clone(), ());
			delta.added(prefix.clone());
		}
		for prefix in gone {
			let count = self.counts.get_mut(prefix).expect("counted grant");
			*count -= 1;
			if *count > 0 {
				continue;
			}
			self.counts.remove(prefix);
			if self.members.0.remove(prefix).is_none() {
				continue;
			}
			delta.removed(prefix.clone());
			let mut next = self.counts.at_or_after(prefix);
			while let Some(child) = next.filter(|child| prefix.matches(child.as_str())) {
				self.members.0.insert(child.clone(), ());
				delta.added(child.clone());
				next = self.counts.after(child);
				// Skip the whole shadowed subtree. Appending the lowest code point to the
				// final segment gives the first possible sibling after it, which fits a
				// prefix since the longer descendant does.
				if next.is_some_and(|next| child.matches(next.as_str())) {
					let sibling = Prefix::try_from(format!("{child}\0")).expect("shorter than a descendant");
					next = self.counts.at_or_after(&sibling);
				}
			}
		}
		if delta.is_empty() {
			return false;
		}
		self.epoch += 1;
		for p in delta.gone.into_iter().chain(delta.came) {
			if let Some(old) = self.last.insert(p.clone(), self.epoch) {
				self.changes.remove(&(old, p.clone()));
			}
			self.changes.insert((self.epoch, p), ());
		}
		// At most one old key per current member in addition to the live keys.
		while self.changes.len() > 2 * self.members.0.len() {
			let ((epoch, p), ()) = self.changes.pop_first().expect("past capacity");
			self.last.remove(&p);
			self.base_epoch = epoch;
		}
		true
	}

	#[cfg(feature = "async")]
	pub(super) fn since(&self, seen: &mut Option<u64>, before: &Members) -> Delta {
		let Some(epoch) = seen.replace(self.epoch).filter(|epoch| *epoch >= self.base_epoch) else {
			// First observation, or stalled past a discarded tombstone.
			return Delta::between(before, &self.members);
		};
		let mut delta = Delta::default();
		for (_, p) in self.changes.keys().rev().take_while(|(at, _)| *at > epoch) {
			match (before.0.get(p).is_some(), self.members.0.get(p).is_some()) {
				(true, false) => delta.removed(p.clone()),
				(false, true) => delta.added(p.clone()),
				_ => {}
			}
		}
		delta
	}
}

#[cfg(test)]
mod test;
