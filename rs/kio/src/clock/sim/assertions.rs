//! Invariants and reachability across simulated runs and [`Replay`](super::Replay) cases.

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

/// Panic at the caller and fail the current run even if the panic is caught.
///
/// [`sim_always!`](crate::sim_always) calls this when its condition is false.
#[cold]
#[track_caller]
pub fn fail(message: std::fmt::Arguments<'_>) -> ! {
	let message = message.to_string();
	if let Some(runtime) = super::current() {
		let location = std::panic::Location::caller();
		runtime.failure.get_or_init(|| format!("{message} at {location}"));
	}
	panic!("{message}");
}

/// Record a hit for [`Assertions`] on the run's thread, excluding probe re-polls.
/// [`sim_sometimes!`](crate::sim_sometimes) expands to this.
pub fn hit(site: &'static str) {
	if super::is_running() && !super::probing() {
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
	struct Restore<'a> {
		outer: Option<Hits>,
		hits: &'a mut Hits,
	}

	impl Drop for Restore<'_> {
		fn drop(&mut self) {
			*self.hits = OBSERVED.replace(self.outer.take()).unwrap_or_default();
			merge(self.hits.iter().map(|(site, count)| (site.as_str(), *count)));
		}
	}

	let mut hits = Hits::new();
	let restore = Restore {
		outer: OBSERVED.replace(Some(Hits::new())),
		hits: &mut hits,
	};
	let output = f();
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
	///
	/// In-process hits count even if `f` catches a run's panic. Only passing
	/// [`Replay`](super::Replay) cases return hits to this thread.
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
			"kio::clock::sim::Assertions: no simulated run on the observing thread hit {missed:?}"
		);
	}
}

#[cfg(test)]
mod test;
