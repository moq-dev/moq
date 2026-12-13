//! Reachability for [`sim_sometimes!`](crate::sim_sometimes): sites a sweep must reach, and the
//! hits its simulated runs recorded, in this process or in [`Replay`](super::Replay)'s.

use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet},
};

/// Hits per site, by site name.
pub(super) type Hits = BTreeMap<String, u64>;

thread_local! {
	/// The hits of the innermost [`Assertions::observe`] on this thread; unset outside one.
	static OBSERVED: RefCell<Option<Hits>> = const { RefCell::new(None) };
}

/// Record a hit for `site` when the calling thread is inside a simulated run, for an
/// [`Assertions`] observing it; [`sim_sometimes!`](crate::sim_sometimes) expands to this.
pub fn hit(site: &'static str) {
	if super::is_running() {
		merge([(site, 1)]);
	}
}

/// Add `hits` to the innermost [`Assertions::observe`] on this thread, if any.
pub(super) fn merge<'a>(hits: impl IntoIterator<Item = (&'a str, u64)>) {
	OBSERVED.with_borrow_mut(|observed| {
		let Some(observed) = observed else { return };
		for (site, count) in hits {
			match observed.get_mut(site) {
				Some(total) => *total += count,
				None => {
					observed.insert(site.to_string(), count);
				}
			}
		}
	});
}

/// Run `f`, returning the hits recorded on this thread meanwhile; an enclosing
/// [`Assertions::observe`] sees them too, even when `f` panics.
pub(super) fn collect<R>(f: impl FnOnce() -> R) -> (R, Hits) {
	/// Puts the enclosing observation back, adding this one's hits to it.
	struct Restore(Option<Option<Hits>>);

	impl Drop for Restore {
		fn drop(&mut self) {
			let outer = self.0.take().expect("restored once");
			let inner = OBSERVED.replace(outer).unwrap_or_default();
			merge(inner.iter().map(|(site, count)| (site.as_str(), *count)));
		}
	}

	let restore = Restore(Some(OBSERVED.replace(Some(Hits::new()))));
	let output = f();
	let hits = OBSERVED.with_borrow(|observed| observed.clone().unwrap_or_default());
	drop(restore);
	(output, hits)
}

/// The [`sim_sometimes!`](crate::sim_sometimes) sites a sweep must reach, and the hits its
/// runs recorded.
///
/// [`observe`](Self::observe) counts the hits of every simulated run inside it on this
/// thread, including each case [`Replay::run`](super::Replay::run) runs in fresh
/// processes, and [`verify`](Self::verify) fails naming each expected site no run hit, so a
/// refactor that leaves a recovery branch dead fails the sweep instead of quietly testing
/// less.
///
/// ```ignore
/// let mut sites = kio::clock::sim::Assertions::new(["retry", "reconnect"]);
/// sites.observe(|| {
///     for seed in 0..16 {
///         kio::clock::sim::run_seeded(seed, run_case(seed));
///     }
/// });
/// sites.verify();
/// ```
#[derive(Debug, Clone, Default)]
pub struct Assertions {
	expected: BTreeSet<String>,
	hits: Hits,
}

impl Assertions {
	/// Expect each of `sites` to be hit.
	pub fn new<S: Into<String>>(sites: impl IntoIterator<Item = S>) -> Self {
		Self {
			expected: sites.into_iter().map(Into::into).collect(),
			hits: Hits::new(),
		}
	}

	/// Run `f`, counting the hits of every simulated run it makes on this thread.
	pub fn observe<R>(&mut self, f: impl FnOnce() -> R) -> R {
		let (output, hits) = collect(f);
		for (site, count) in hits {
			*self.hits.entry(site).or_default() += count;
		}
		output
	}

	/// The hits `site` recorded across every [`observe`](Self::observe) so far.
	pub fn hits(&self, site: &str) -> u64 {
		self.hits.get(site).copied().unwrap_or(0)
	}

	/// Fail unless every expected site recorded a hit.
	///
	/// # Panics
	///
	/// When an expected site recorded none, naming each such site.
	#[track_caller]
	pub fn verify(&self) {
		let missed: Vec<&str> = self
			.expected
			.iter()
			.filter(|site| self.hits(site) == 0)
			.map(String::as_str)
			.collect();
		assert!(
			missed.is_empty(),
			"kio::clock::sim::Assertions: no simulated run hit {missed:?}"
		);
	}
}

#[cfg(test)]
mod test;
