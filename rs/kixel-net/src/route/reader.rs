//! What a node's announcement reader sees, and the events it logs as that changes:
//! one implementation for every route rule, keyed by whatever names a claim's owner
//! there (a publisher under the path rule, an Identity under the relay rule).

use std::collections::BTreeMap;

use crate::Path;

use super::prefix::ancestors;
use super::{Event, Id, Kind, Shown};

/// How the reader sees each claim, and the events not yet taken.
#[derive(Clone, Debug)]
pub struct Reader<A, K = Id> {
	shown: BTreeMap<(K, Path), Shown<A>>,
	events: Vec<Event<A, K>>,
}

impl<A, K> Default for Reader<A, K> {
	fn default() -> Self {
		Self {
			shown: BTreeMap::new(),
			events: Vec::new(),
		}
	}
}

impl<A: Clone + Eq + std::fmt::Debug, K: Clone + Ord + std::fmt::Debug> Reader<A, K> {
	/// Every claim currently visible to the reader, keyed by `(id, path)`.
	pub fn shown(&self) -> &BTreeMap<(K, Path), Shown<A>> {
		&self.shown
	}

	/// How the reader sees `claim` of `id`.
	pub fn get(&self, id: K, claim: &Path) -> Option<&Shown<A>> {
		self.shown.get(&(id, claim.clone()))
	}

	/// Whether taking events would change this reader.
	#[cfg(test)]
	pub(super) fn has_events(&self) -> bool {
		!self.events.is_empty()
	}

	/// Take the events, in order.
	pub fn events(&mut self) -> Vec<Event<A, K>> {
		std::mem::take(&mut self.events)
	}

	/// The reader now sees each claim of `id` in `now` as it says, where `watched`. Log
	/// each change. A claim no longer shown ended if `ended` says the origin withdrew it
	/// as far as this node knows, and went offline if the node let go of it instead.
	pub fn apply(
		&mut self,
		id: K,
		watched: impl Fn(&Path) -> bool,
		now: BTreeMap<Path, Option<Shown<A>>>,
		ended: impl Fn(&Path) -> bool,
	) {
		let shown = |claim: &Path| match now.get(claim) {
			Some(now) => now.as_ref(),
			None => self.get(id.clone(), claim),
		};
		let mut events = Vec::new();
		for (claim, now) in &now {
			let Some(was) = self.get(id.clone(), claim) else {
				continue;
			};
			match now {
				Some(now) => {
					if was.item != now.item {
						events.push((claim, Kind::Update, &now.item));
					}
					if was.available != now.available {
						let kind = match now.available {
							true => Kind::Available,
							false => Kind::Unavailable,
						};
						events.push((claim, kind, &now.item));
					}
				}
				None => {
					// A claim presented at a narrower region moved up to the claim it
					// stood for, which is still shown. That claim may have changed
					// meanwhile, so a presented claim needs only something shown above it.
					// A claim its origin announced there is its own, whatever is above it.
					let moved = was.presented
						&& ancestors(claim)
							.filter(|above| above != claim)
							.any(|above| shown(&above).is_some());
					let kind = if !watched(claim) {
						Kind::Unwatched
					} else if !moved && ended(claim) {
						Kind::End
					} else {
						Kind::Offline
					};
					events.push((claim, kind, &was.item));
				}
			}
		}
		for (claim, now) in &now {
			if let Some(now) = now
				&& self.get(id.clone(), claim).is_none()
			{
				events.push((claim, Kind::Start, &now.item));
			}
		}
		let events: Vec<(Path, Kind, A)> = (events.into_iter())
			.map(|(claim, kind, item)| (claim.clone(), kind, item.clone()))
			.collect();
		for (claim, kind, item) in events {
			self.log(id.clone(), claim, kind, item);
		}
		for (claim, now) in now {
			let key = (id.clone(), claim);
			match now {
				Some(now) => {
					self.shown.insert(key, now);
				}
				None => {
					self.shown.remove(&key);
				}
			};
		}
	}

	fn log(&mut self, id: K, claim: Path, kind: Kind, item: A) {
		self.events.push(Event { id, claim, kind, item });
	}
}

#[cfg(test)]
mod tests;
