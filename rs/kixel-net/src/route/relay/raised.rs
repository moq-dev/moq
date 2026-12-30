//! The filings that stand for a claim broader than their own path, the only ones that a
//! request may follow a claim filed above for instead.
//!
//! A publisher may file one claim at any number of paths, so a change above looks only at
//! those below that it may matter to. A request at a filing whose claims all lead the same
//! way, there and above, goes that way or nowhere whichever of them it follows.

use std::collections::{BTreeMap, BTreeSet};

use super::{Broadcast, Holder, Id, Item, Key, NodeName, Router, ancestors, within_set};
use crate::{Path, route::below};

/// Where a claim leads, and whom it is kept from: one of the same stem has a way for whoever
/// the other has one for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Stem<N> {
	origin: NodeName,
	/// Who gave this node its own claim.
	giver: Option<N>,
	marked: bool,
	chain: Vec<Id>,
}

/// The stems of the claims of one Identity from a path up.
enum Stems<N> {
	/// There are none.
	Nothing,
	One(Stem<N>),
	/// They are of several, or some claim has no way for now.
	Mixed,
}

#[derive(Clone)]
pub(super) struct Raised<N, I> {
	of: BTreeMap<I, Filings<N>>,
}

/// Those of one Identity.
#[derive(Clone)]
struct Filings<N> {
	/// Each with the stem that its claims and those above it share, or `None` if there may be
	/// several.
	all: BTreeMap<Path, Option<Stem<N>>>,
	/// Those of one stem, by it.
	stems: BTreeMap<Stem<N>, BTreeSet<Path>>,
	/// The others.
	mixed: BTreeSet<Path>,
}

impl<N, I> Default for Raised<N, I> {
	fn default() -> Self {
		Self { of: BTreeMap::new() }
	}
}

impl<N> Default for Filings<N> {
	fn default() -> Self {
		Self {
			all: BTreeMap::new(),
			stems: BTreeMap::new(),
			mixed: BTreeSet::new(),
		}
	}
}

impl<N: Key, I: Ord + Clone> Raised<N, I> {
	pub(super) fn is_empty(&self) -> bool {
		self.of.is_empty()
	}

	fn remove(&mut self, (path, identity): &Broadcast<I>) {
		let Some(filings) = self.of.get_mut(identity) else {
			return;
		};
		match filings.all.remove(path) {
			Some(Some(stem)) => {
				if let Some(paths) = filings.stems.get_mut(&stem) {
					paths.remove(path);
					if paths.is_empty() {
						filings.stems.remove(&stem);
					}
				}
			}
			Some(None) => _ = filings.mixed.remove(path),
			None => {}
		}
		if filings.all.is_empty() {
			self.of.remove(identity);
		}
	}

	fn insert(&mut self, (path, identity): &Broadcast<I>, stem: Option<Stem<N>>) {
		let filings = self.of.entry(identity.clone()).or_default();
		match &stem {
			Some(stem) => _ = filings.stems.entry(stem.clone()).or_default().insert(path.clone()),
			None => _ = filings.mixed.insert(path.clone()),
		}
		filings.all.insert(path.clone(), stem);
	}

	/// Those that may have several ways.
	pub(super) fn mixed(&self) -> impl Iterator<Item = (&I, &Path)> {
		(self.of.iter()).flat_map(|(identity, filings)| filings.mixed.iter().map(move |path| (identity, path)))
	}

	/// Those below `broadcast`'s path that a change of its claims, of `stems` from there up,
	/// may matter to.
	fn below(&self, (path, identity): &Broadcast<I>, stems: &Stems<N>) -> Vec<Path> {
		let Some(filings) = self.of.get(identity) else {
			return Vec::new();
		};
		let Stems::One(stem) = stems else {
			return match stems {
				Stems::Mixed => below(&filings.all, path).map(|(at, _)| at.clone()).collect(),
				_ => within_set(&filings.mixed, path).cloned().collect(),
			};
		};
		let others = (filings.stems.iter()).filter(|(other, _)| *other != stem);
		(others.map(|(_, paths)| paths).chain([&filings.mixed]))
			.flat_map(|paths| within_set(paths, path))
			.cloned()
			.collect()
	}

	/// Every one of them.
	#[cfg(test)]
	pub(super) fn filings(&self) -> BTreeSet<(I, Path)> {
		(self.of.iter())
			.flat_map(|(identity, filings)| filings.all.keys().map(|path| (identity.clone(), path.clone())))
			.collect()
	}
}

impl<N: Key, I: Ord + Clone + std::fmt::Debug, A: Item> Router<N, I, A> {
	/// The stems of the claims that a request at `broadcast` may follow.
	fn stems(&self, (path, identity): &Broadcast<I>) -> Stems<N> {
		let mut found = Stems::Nothing;
		for above in ancestors(path) {
			let claim = (above, identity.clone());
			let origins = self.claimants_of(&claim);
			// Lost, and shown until its debounce ends, it may yet outrank the others.
			if origins.is_empty() && self.reader.get(identity.clone(), &claim.0).is_some() {
				return Stems::Mixed;
			}
			if self.refused.contains_key(&claim) {
				return Stems::Mixed;
			}
			for origin in origins {
				let Some(stem) = self.stem(origin, &claim) else {
					return Stems::Mixed;
				};
				match &found {
					Stems::One(other) if *other != stem => return Stems::Mixed,
					_ => found = Stems::One(stem),
				}
			}
		}
		found
	}

	/// The stem of `origin`'s `claim`, unless it may have other ways or none.
	fn stem(&self, origin: NodeName, claim: &Broadcast<I>) -> Option<Stem<N>> {
		let held = self.claim_of(origin, claim)?;
		if held.unavailable || self.stale_copy(claim, held, Holder::Origin(origin)) {
			return None;
		}
		let giver = match self.is_self(origin) {
			true => {
				let givers = self.givers.get(claim)?;
				Some(*givers.keys().next().filter(|_| givers.len() == 1)?)
			}
			false => None,
		};
		let offers = self.heard.get(&origin).into_iter().flat_map(BTreeMap::values);
		if giver.is_none() && offers.into_iter().any(|heard| heard.reach.contains_key(claim)) {
			return None;
		}
		Some(Stem {
			origin,
			giver,
			marked: held.marked,
			chain: held.chain.clone(),
		})
	}

	/// The filings below `broadcast`'s path that it may outrank or be outranked by there, for a
	/// request that would then go elsewhere: those of a claim that stands for one at or above
	/// that path.
	pub(super) fn filings_below(&self, broadcast: &Broadcast<I>) -> Vec<Broadcast<I>> {
		if self.raised.is_empty() {
			return Vec::new();
		}
		let (path, identity) = broadcast;
		let below = self.raised.below(broadcast, &self.stems(broadcast));
		(below.into_iter())
			.filter(|at| at != path && self.is_raised(identity, at, path))
			.map(|at| (at, identity.clone()))
			.collect()
	}

	/// [`Self::filings_below`], once the reader shows what changed, which brings `raised` in line
	/// for each of them. Any earlier, a filing would no longer be found when its turn comes.
	pub(super) fn presented_below(&mut self, broadcast: &Broadcast<I>) -> Vec<Broadcast<I>> {
		let below = self.filings_below(broadcast);
		for broadcast in &below {
			self.raise(broadcast);
		}
		below
	}

	/// Whether the claim that the reader shows of `identity` at `at` stands for one as broad as
	/// `path`, which covers it.
	pub(super) fn is_raised(&self, identity: &I, at: &Path, path: &Path) -> bool {
		let by = (at.parts().count() - path.parts().count()) as u64;
		(self.reader.get(identity.clone(), at)).is_some_and(|shown| shown.item.above() >= by)
	}

	/// Keep `raised` in line with what the reader shows of `broadcast`, and with the claims there
	/// and above.
	pub(super) fn raise(&mut self, broadcast: &Broadcast<I>) {
		let (path, identity) = broadcast;
		let shown = self.reader.get(identity.clone(), path);
		let is_raised = shown.is_some_and(|shown| shown.item.above() > 0);
		if !self.raised.is_empty() {
			self.raised.remove(broadcast);
		}
		if is_raised {
			let stem = match self.stems(broadcast) {
				Stems::One(stem) => Some(stem),
				Stems::Nothing | Stems::Mixed => None,
			};
			self.raised.insert(broadcast, stem);
		}
	}
}
