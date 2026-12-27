//! FoldRule, EffectivePolicy and JudgedWidest. Check all multisets of up
//! to three readers. Decisions are pointwise, so testing each group's ages
//! independently also covers every monotone vector of those ages.

use super::*;
use crate::model::subscription::{Unheld, Window};
use crate::track::Order;
use klaw::{Disabled, Machine};
use std::num::NonZeroUsize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Fold(Vec<Held>);

impl Machine for Fold {
	type Event = Held;

	fn step(&self, event: Held, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		cx.mutate().0.push(event);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut demand = Subscriptions::default();
		let contribution = Contribution {
			feed: true,
			resume: None,
			cap: None,
		};
		for held in &self.0 {
			demand
				.replace(None, Some(contribution), (&[], std::slice::from_ref(held)))
				.wake();
		}
		let Some(combined) = demand.combined() else {
			return if self.0.is_empty() {
				Ok(())
			} else {
				Err("MissingDemand")
			};
		};
		let window = Window::keyed_placed(
			(0..).zip(combined.ranges),
			|id| combined.placed.get(&id).copied(),
			false,
			Some(2),
			&Unheld,
		);
		let budget = window.budget();
		for key in 0..3 {
			let covering = self
				.0
				.iter()
				.filter(|(range, at)| at.is_none_or(|lo| lo <= key) && range.end.is_none_or(|hi| key <= hi));
			let widest = covering.clone().map(|(range, _)| range.budget()).max();
			let mut actual = window
				.reads()
				.filter(|(.., span)| span.contains(&key))
				.map(|(range, ..)| *range)
				.peekable();
			if actual.peek().is_some() != widest.is_some() {
				return Err("FoldRule");
			}
			if widest.is_some_and(|max| budget.at(key) != max) {
				return Err("JudgedWidest");
			}
			let scheduled = crate::lite::scheduled(actual);
			for (age, policy) in scheduled.into_iter().enumerate() {
				let expected = covering
					.clone()
					.filter(|(range, _)| match range.start {
						Start::Live { max: Some(max), .. } => Duration::from_secs(age as u64) <= max,
						_ => true,
					})
					.map(|(range, _)| (range.priority, range.order))
					.max();
				if policy != expected {
					return Err("EffectivePolicy");
				}
			}
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Held>) {
		if self.0.len() == 3 {
			return;
		}
		for priority in 0..3 {
			for order in [Order::Ascending, Order::Descending] {
				let range = Range {
					priority,
					order,
					..Range::ALL
				};
				for key in 0..3 {
					out.push((
						Range {
							end: (key < 2).then_some(key),
							..range
						},
						None,
					));
					for max in [Some(Duration::ZERO), Some(Duration::from_secs(1)), None] {
						let start = Start::live(max);
						out.push((Range { start, ..range }, Some(key)));
					}
				}
			}
		}
		out.retain(|next| self.0.last().is_none_or(|last| next >= last));
	}

	fn quiet(&self) -> Result<(), &'static str> {
		if self.0.len() == 3 { Ok(()) } else { Err("MissingMix") }
	}
}

#[test]
#[cfg_attr(miri, ignore = "all triples of ranges")]
fn every_policy_mix_survives_folding() {
	let stats = klaw::checker(Fold::default())
		// `.config/nextest.toml` reserves as many threads.
		.threads(NonZeroUsize::new(4).unwrap())
		.check()
		.unwrap()
		.stats;
	// 72 choices, with replacement and without regard to reader identity.
	assert_eq!(stats.distinct, 1 + 72 + 72 * 73 / 2 + 72 * 73 * 74 / 6);
}
