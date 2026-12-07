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
	/// What this track's own publisher produced or dropped since its last `append_group`,
	/// which skips every key below it that never arrived and was not given up: the producer
	/// moved on. Only keys at or above `appended` are kept.
	pub(super) produced: RangeSet<u64>,
	/// One past the last `append_group`: every key below it arrived, was given up, or was
	/// skipped.
	pub(super) appended: Option<u64>,
	/// The span of keys at or above `appended` this track's own publisher dropped through a
	/// fill, kept as one span rather than per run, so readers asking disjoint keys cost no
	/// state.
	pub(super) dropped_span: Option<ops::Range<u64>>,
}
