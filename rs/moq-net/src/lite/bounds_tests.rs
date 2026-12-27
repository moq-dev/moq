//! Model checks that what a lite-07 peer grows on a session stays within the bound the wire
//! gives it.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use klaw::{Disabled, Machine};

use super::{Anchor, Applied, LiveRanges, Range, RangeEdit, Retune, Version, range_size};
use crate::track::{Order, Policy};

/// A subscription's ranges on a lite-07 publisher, edited by a hostile subscriber.
///
/// The publisher resolves each SUBSCRIBE_UPDATE against its [`LiveRanges`], and until its
/// reply starts folds the resolved edits into one ([`Applied::then`]), which `Deliver`
/// hands to the reply. A refused edit fails the stream, which ends the model.
#[derive(Clone, Debug)]
struct Ranges {
	live: LiveRanges,
	/// The resolved edits not yet delivered, folded into one.
	pending: Option<Applied>,
	/// The ranges the reply serves, as it reads them off each delivered edit.
	served: BTreeMap<u64, Range>,
	/// Edits the subscriber has left to send.
	edits: u8,
	/// The publisher refused an edit, which fails the stream.
	failed: bool,
}

/// The ranges a hostile subscriber adds: one with no max age, and a live join with one.
#[derive(Clone, Copy, Debug)]
enum Add {
	Open,
	Live,
}

#[derive(Clone, Debug)]
enum Event {
	/// A SUBSCRIBE_UPDATE.
	Edit(RangeEdit),
	/// The reply starts, taking the folded edit.
	Deliver,
}

impl Add {
	fn ranges(self) -> Vec<Range> {
		match self {
			Self::Open => vec![Range::OPEN],
			Self::Live => vec![Range {
				start: Some(Anchor::live(None)),
				..Range::OPEN
			}],
		}
	}
}

impl Ranges {
	fn new(edits: u8) -> Self {
		Self {
			live: LiveRanges::new(Version::Lite07, &[Range::OPEN]),
			pending: None,
			served: BTreeMap::from([(0, Range::OPEN)]),
			edits,
			failed: false,
		}
	}

	/// What the reply serves once it takes `pending`.
	fn delivered(&self) -> BTreeMap<u64, Range> {
		let mut served = self.served.clone();
		match &self.pending {
			None => {}
			Some(Applied::Edit {
				retired,
				added,
				retuned,
			}) => {
				for id in retired {
					served.remove(id);
				}
				served.extend(added.iter().chain(retuned).copied());
			}
			Some(Applied::Replace(ranges)) => served = ranges.iter().copied().collect(),
		}
		served
	}
}

impl PartialEq for Ranges {
	fn eq(&self, other: &Self) -> bool {
		self.failed == other.failed
			&& self.edits == other.edits
			&& self.live.next() == other.live.next()
			&& self.live.size() == other.live.size()
			&& self.live.iter().eq(other.live.iter())
			&& self.pending == other.pending
			&& self.served == other.served
	}
}

impl Eq for Ranges {}

impl Hash for Ranges {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.failed.hash(state);
		self.edits.hash(state);
		self.live.next().hash(state);
		self.live.size().hash(state);
		self.live.iter().for_each(|entry| entry.hash(state));
		match &self.pending {
			None => 0.hash(state),
			Some(Applied::Edit {
				retired,
				added,
				retuned,
			}) => (1, retired, added, retuned).hash(state),
			Some(Applied::Replace(ranges)) => (2, ranges).hash(state),
		}
		self.served.hash(state);
	}
}

impl Machine for Ranges {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if self.failed {
			return Err(Disabled);
		}
		match event {
			Event::Deliver => {
				if self.pending.is_none() {
					return Err(Disabled);
				}
				let next = cx.mutate();
				next.served = self.delivered();
				next.pending = None;
			}
			Event::Edit(edit) => {
				let edits = self.edits.checked_sub(1).ok_or(Disabled)?;
				let next = cx.mutate();
				next.edits = edits;
				match next.live.apply(edit) {
					Ok(applied) => {
						next.pending = Some(match next.pending.take() {
							Some(earlier) => earlier.then(applied),
							None => applied,
						})
					}
					// The stream fails, so nothing about the ranges matters any more.
					Err(_) => {
						*next = Self {
							failed: true,
							..Self::new(0)
						}
					}
				}
			}
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if self.failed {
			return Ok(());
		}
		let form = Version::Lite07.into();
		let size = self
			.live
			.iter()
			.map(|(_, range)| range_size(range, form).unwrap())
			.sum::<usize>();
		if size != self.live.size() {
			return Err("SizeCounted");
		}
		if self.live.iter().next().is_none() {
			return Err("NeverEmpty");
		}
		// The fold names each Range ID at most once, its adds in Range ID order, which
		// `Applied::then` searches by, and only ranges live or served.
		if let Some(Applied::Edit {
			retired,
			added,
			retuned,
		}) = &self.pending
		{
			if !added.is_sorted_by(|(a, _), (b, _)| a < b) {
				return Err("AddedInOrder");
			}
			let named = retired.iter().chain(added.iter().chain(retuned).map(|(id, _)| id));
			let mut seen = std::collections::BTreeSet::new();
			if !named.copied().all(|id| seen.insert(id)) {
				return Err("PendingNamesEachOnce");
			}
			if !retired
				.iter()
				.all(|id| self.served.contains_key(id) && self.live.get(*id).is_none())
			{
				return Err("RetiresOnlyServed");
			}
		}
		// The folded edit leaves the reply where each edit in turn would have.
		let live: BTreeMap<u64, Range> = self.live.iter().map(|(id, range)| (id, *range)).collect();
		if self.delivered() != live {
			return Err("FoldMatchesSequence");
		}
		Ok(())
	}

	/// The model ends only once the stream fails or the subscriber has sent every edit and the
	/// reply has taken them.
	fn quiet(&self) -> Result<(), &'static str> {
		if self.failed || (self.edits == 0 && self.pending.is_none()) {
			Ok(())
		} else {
			Err("Deadlock")
		}
	}

	fn events(&self, out: &mut Vec<Event>) {
		if self.failed {
			return;
		}
		out.push(Event::Deliver);
		if self.edits == 0 {
			return;
		}
		let next = self.live.next();
		// Ids live, retired, and never assigned.
		let ids = [0, next.saturating_sub(1), next];
		let policy = Policy {
			priority: 1,
			order: Order::Ascending,
		};
		let retune = |id, max| (id, Retune { policy, max });
		let mut retunes = vec![Vec::new()];
		for id in ids {
			retunes.push(vec![retune(id, None)]);
			retunes.push(vec![retune(id, Some(Duration::from_millis(5)))]);
			retunes.push(vec![retune(id, None), retune(id, None)]);
		}
		let mut removes = vec![Vec::new()];
		removes.extend(ids.map(|id| vec![id]));
		removes.push(vec![0, 0]);
		for remove in &removes {
			for add in [None, Some(Add::Open), Some(Add::Live)] {
				for retune in &retunes {
					out.push(Event::Edit(RangeEdit::Edit {
						remove: remove.clone(),
						add: add.map(Add::ranges).unwrap_or_default(),
						retune: retune.clone(),
					}));
				}
			}
		}
	}
}

/// Every sequence of up to four hostile SUBSCRIBE_UPDATEs, delivered between any of them,
/// counts the live ranges' size exactly, which `LiveRanges::apply` holds to one SUBSCRIBE
/// (`lite07_refuses_edits_it_cannot_apply` reaches that bound), and folds into the edit that
/// serves what applying each in turn would.
#[test]
#[cfg_attr(miri, ignore = "explores thousands of states")]
fn live_ranges_stay_within_one_subscribe() {
	klaw::checker(Ranges::new(4)).check().unwrap();
}
