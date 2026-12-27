//! The budget a copy's upstream may judge under. Drive every short run of demands through a
//! session: whatever the SUBSCRIBE and its updates ask, the copy records the narrowest live join
//! asked so far, which `resume/test/stale_model.rs` then takes as given.

use super::*;
use klaw::{Disabled, History};
use std::result::Result;

/// The live joins' budgets one demand asks, beside a range of history or alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Demand {
	live: &'static [Option<u64>],
	history: bool,
}

const LIVE: [&[Option<u64>]; 6] = [
	&[],
	&[None],
	&[Some(0)],
	&[Some(100)],
	&[Some(2000)],
	&[Some(2000), Some(100)],
];

struct Judging;

/// The narrowest budget asked, and what the copy recorded, after every demand.
#[derive(Default)]
struct Seen {
	asked: Option<Duration>,
	recorded: Option<Duration>,
	/// The last demand asks no live join as narrow as an earlier one.
	widened: bool,
}

impl History for Judging {
	type Event = Demand;
	type Observation = Seen;

	fn events(&self, _: &[Demand], _: &Seen, out: &mut Vec<Demand>) {
		for live in LIVE {
			out.extend([false, true].map(|history| Demand { live, history }));
		}
		// It asks for nothing.
		out.retain(|demand| demand.history || !demand.live.is_empty());
	}

	fn replay(&self, demands: &[Demand], _: &mut klaw::ReplayCx) -> Result<Seen, Disabled> {
		kio::clock::sim::run_seeded(0, async {
			let mut h = Harness::new(Version::Lite07);
			let mut sub = Sub::None;
			let mut seen = Seen::default();
			for demand in demands {
				let budgets = demand.live.iter().map(|max| max.map(Duration::from_millis));
				let ranges = budgets
					.clone()
					// Each its own join, or the narrower folds into the wider.
					.enumerate()
					.map(|(lag, max)| {
						let min = Some(Duration::from_secs(lag as u64));
						track::Range::from(track::Start::Live { min, max })
					})
					.chain(demand.history.then(|| track::Range::groups(0..3)));
				let subscription = Subscription::default().with_ranges(ranges);
				h.serve
					.handle_subscription(&mut h.producer, &mut sub, Some(subscription), true)
					.await
					.unwrap();
				let narrowest = budgets.map(|max| max.unwrap_or(Duration::MAX)).min();
				seen.asked = seen.asked.into_iter().chain(narrowest).min();
				seen.recorded = h.producer.consume().judged_under();
				seen.widened = narrowest > seen.asked;
			}
			Ok(seen)
		})
	}

	fn invariant(&self, seen: &Seen) -> Result<(), &'static str> {
		// History alone asks no live join, which no reader's budget is narrower than.
		match seen.recorded.filter(|budget| *budget < Duration::MAX)
			== seen.asked.filter(|budget| *budget < Duration::MAX)
		{
			true => Ok(()),
			false => Err("RecordsNarrowest"),
		}
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays subscription histories")]
fn a_copy_records_the_narrowest_budget_ever_asked() {
	klaw::history(Judging)
		.up_to(3)
		.cover("a wider retune keeps the narrower", |_, seen| {
			seen.widened && seen.asked == Some(Duration::ZERO)
		})
		.cover("no live join", |_, seen| {
			seen.asked.is_none() && seen.recorded.is_some()
		})
		.check()
		.unwrap();
}
