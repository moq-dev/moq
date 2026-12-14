//! The union of several grants, kept as each one changes.

use std::collections::BTreeMap;

use super::Grant;
use crate::{Prefix, Prefixes};

/// How many grants hold each prefix and each expiry, so replacing one grant costs work in
/// its own prefixes rather than in every grant's: a peer re-granting one small token while
/// others hold large grants re-reads only the small one.
#[derive(Default)]
pub(super) struct Tally {
	publish: Counts,
	subscribe: Counts,
	expires: BTreeMap<kio::clock::Wall, usize>,
}

impl Tally {
	/// Count `after` in place of `before`, either absent. Returns whether the union may have
	/// changed: some prefix came or went with nothing above it still counted, or the earliest
	/// expiry moved.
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
			*self.expires.entry(expires).or_default() += 1;
		}
		if let Some(expires) = before.and_then(|grant| grant.expires)
			&& let Some(count) = self.expires.get_mut(&expires)
		{
			*count -= 1;
			if *count == 0 {
				self.expires.remove(&expires);
			}
		}
		let expires = earliest != self.expires.first_key_value().map(|(expires, _)| *expires);
		publish || subscribe || expires
	}

	/// The paths any counted grant allows, lapsing at the earliest expiry: what
	/// [`Grant::union`] of them all returns.
	pub(super) fn union(&self) -> Grant {
		let mut union = Grant::default();
		union.publish = self.publish.prefixes();
		union.subscribe = self.subscribe.prefixes();
		union.expires = self.expires.first_key_value().map(|(expires, _)| *expires);
		union
	}

	/// Whether no grant holds anything.
	pub(super) fn is_empty(&self) -> bool {
		self.publish.0.is_empty() && self.subscribe.0.is_empty() && self.expires.is_empty()
	}
}

/// How many grants hold each prefix.
#[derive(Default)]
struct Counts(BTreeMap<Prefix, usize>);

impl Counts {
	/// Count `after` in place of `before`, walking both once in their shared canonical order so
	/// a prefix in both costs nothing. Returns whether what they cover changed.
	fn replace(&mut self, before: &Prefixes, after: &Prefixes) -> bool {
		let mut changed = false;
		let mut before = before.iter().peekable();
		let mut after = after.iter().peekable();
		loop {
			let order = match (before.peek(), after.peek()) {
				(None, None) => return changed,
				(Some(_), None) => std::cmp::Ordering::Less,
				(None, Some(_)) => std::cmp::Ordering::Greater,
				(Some(left), Some(right)) => left.cmp(right),
			};
			match order {
				std::cmp::Ordering::Equal => {
					before.next();
					after.next();
				}
				std::cmp::Ordering::Less => {
					let prefix = before.next().expect("peeked");
					changed |= self.remove(prefix);
				}
				std::cmp::Ordering::Greater => {
					let prefix = after.next().expect("peeked");
					changed |= self.add(prefix);
				}
			}
		}
	}

	/// Count `prefix` once more. Returns whether it covers more than before.
	fn add(&mut self, prefix: &Prefix) -> bool {
		let count = self.0.entry(prefix.clone()).or_default();
		*count += 1;
		*count == 1 && !self.above(prefix)
	}

	/// Count `prefix` once less. Returns whether it covers less than before.
	fn remove(&mut self, prefix: &Prefix) -> bool {
		let Some(count) = self.0.get_mut(prefix) else {
			debug_assert!(false, "{prefix:?} was never counted");
			return false;
		};
		*count -= 1;
		if *count > 0 {
			return false;
		}
		self.0.remove(prefix);
		!self.above(prefix)
	}

	/// Whether a prefix strictly above `prefix` is counted, so it covers `prefix` either way.
	fn above(&self, prefix: &Prefix) -> bool {
		let text = prefix.as_str();
		// The text before each segment: the empty prefix first, then each one longer.
		let ends = std::iter::once(0).chain(kixel_net::path::parts(text).scan(0, |end, part| {
			*end += part.len() + usize::from(*end > 0);
			Some(*end)
		}));
		ends.take_while(|end| *end < text.len())
			.filter_map(|end| Prefix::try_from(&text[..end]).ok())
			.any(|above| self.0.contains_key(&above))
	}

	/// The counted prefixes, reduced. Already in canonical order, so collecting sorts nothing
	/// out of place.
	fn prefixes(&self) -> Prefixes {
		self.0.keys().cloned().collect()
	}
}

#[cfg(test)]
mod test;
