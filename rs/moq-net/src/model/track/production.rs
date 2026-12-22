use super::*;

/// Arrival ledger and local-producer append bookkeeping: tracks what keys arrived, were
/// appended, or were dropped through a fill.
#[derive(Default)]
pub(super) struct Production {
	/// The keys the live feed delivered, and the drops a reclaim forgot: what a pending
	/// tail is judged by. Fetched copies never count, and eviction never touches it. A gap
	/// folds away a subscription's grace after a later arrival opened it, as the session's
	/// tail does, so this holds only the gaps still worth waiting for.
	pub(super) arrivals: Ledger,
	/// What `arrivals` bills to the pool, [`ledger::RUN_OVERHEAD`] per gap. Paying eviction
	/// debt folds its oldest gaps early, so an unbounded grace holds no more gaps than the
	/// pool would.
	pub(super) arrivals_bill: cache::Extra,
	/// What `arrivals` bills instead once the copy is proven, until it aborts: it folds no gap,
	/// so its subscription ends if the pool can't hold them.
	pub(super) arrivals_proof: Option<cache::Proof>,
	/// What this track's own publisher produced or dropped since its last `append_group`, which
	/// skips every key below it that never arrived and was not given up: the producer moved on.
	/// Arrivals cannot say so, since a gap folds into them once nobody waits for it, and a drop
	/// the cache let go of says nothing either. Only keys at or above `appended` are kept, so it
	/// holds the runs created or dropped since then.
	pub(super) produced: RangeSet<u64>,
	/// One past the last `append_group`: every key below it arrived, was given up, or was
	/// skipped.
	pub(super) appended: Option<u64>,
	/// A history read asks its handler again. Only write admission remembers these
	/// skips, failing open outside the bounded window so old groups remain writable.
	pub(super) retired_skips: RangeSet<u64>,
	pub(super) retired_fresh: drops::Fresh,
	/// The span of keys at or above `appended` this track's own publisher dropped through a fill,
	/// kept as one span rather than per run, so readers asking disjoint keys cost no state. The
	/// cache may forget those drops, so settling the head or a released handle reports what in
	/// it nothing produced or gave up not found rather than skipped: whether it existed is not
	/// known.
	pub(super) dropped_span: Option<ops::Range<u64>>,
}

impl Production {
	pub(super) fn trim_retired(&mut self, now: crate::clock::Instant) {
		self.retired_fresh.prune(now);
		while self.retired_skips.len() > MAX_FINAL_RUNS {
			let runs = self.retired_skips.overlapping(self.retired_fresh.scan_from..u64::MAX);
			let Some(run) = self.retired_fresh.victim(runs, u64::MAX, None) else {
				break;
			};
			self.retired_skips.remove(run);
		}
	}
}
