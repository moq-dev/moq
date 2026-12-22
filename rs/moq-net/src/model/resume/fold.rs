use super::*;

/// Each reader's ranges as [`Held`] asks for them: by reader, the revision of its preferences
/// folded and the key each of its ranges has in the held subscription.
#[derive(Default)]
pub(super) struct Fold {
	pub(super) readers: std::collections::HashMap<u64, Folded>,
	/// The next key the held subscription gives a range.
	pub(super) next: u64,
	/// The feed the held subscription was asked with, which only asking it whole changes.
	pub(super) feed: bool,
}

pub(super) struct Folded {
	pub(super) revision: u64,
	/// The held key of each of the reader's ranges, by the reader's key.
	pub(super) keys: BTreeMap<u64, u64>,
}

impl Fold {
	/// Fold in every range of the reader `locked`, or the ranges keyed `keys` it still holds,
	/// returning each under the held key it now has.
	pub(super) fn fold(&mut self, locked: &mut Reader, keys: Option<BTreeSet<u64>>) -> Vec<(u64, AskedRange)> {
		let (preferences, revision) = {
			let current = locked.subscription.read();
			let preferences: Vec<_> = match &keys {
				Some(keys) => keys
					.iter()
					.filter_map(|key| Some((*key, (current.range(*key)?, current.placed(*key)))))
					.collect(),
				None => current
					.ranges()
					.map(|(key, range)| (key, (range, current.placed(key))))
					.collect(),
			};
			(preferences, current.revision)
		};
		let resumed = locked.resumed(&preferences);
		let folded = self.readers.entry(locked.id).or_insert_with(|| Folded {
			revision,
			keys: BTreeMap::new(),
		});
		folded.revision = revision;
		resumed
			.into_iter()
			.map(|(key, range)| {
				let held = self.next;
				self.next += 1;
				folded.keys.insert(key, held);
				(held, range)
			})
			.collect()
	}

	/// What `reader` changed since it was last folded in: its id, the held keys of the ranges
	/// it retired or replaced, and the ranges it added, under new held keys.
	pub(super) fn refold(&mut self, reader: &Arc<ReaderLock>) -> (u64, Vec<u64>, Vec<(u64, AskedRange)>) {
		let mut locked = reader.lock().unwrap_or_else(PoisonError::into_inner);
		let id = locked.id;
		let Some(folded) = self.readers.get_mut(&id) else {
			return (id, Vec::new(), self.fold(&mut locked, None));
		};
		let changes = {
			let current = locked.subscription.read();
			if current.revision == folded.revision {
				return (id, Vec::new(), Vec::new());
			}
			current.changes(folded.revision)
		};
		// Each range refolds where the reader's copy resolved it, so an overflowed log refolds
		// them all rather than diffing.
		let changes = match changes {
			track::Changes::Keys(keys) => Some(keys),
			track::Changes::Overflowed | track::Changes::Restated => None,
		};
		let retire = match &changes {
			Some(keys) => keys.iter().filter_map(|key| folded.keys.remove(key)).collect(),
			None => std::mem::take(&mut folded.keys).into_values().collect(),
		};
		(id, retire, self.fold(&mut locked, changes))
	}
}

/// A reader's preferences as its copies are asked for them, each range by the key the
/// reader's own preferences give it.
#[derive(Clone, Default)]
pub(super) struct Mirrored {
	pub(super) feed: bool,
	/// See [`Subscription::history`]: each copy judges the reader's read against what it holds.
	pub(super) history: bool,
	ranges: BTreeMap<u64, track::Range>,
	/// Each range's policy, counted, so [`Self::policy`] reads the top without a walk.
	policies: BTreeMap<track::Policy, usize>,
	/// Each non-empty range's staleness budget, counted, so [`Self::widest`] reads it without
	/// a walk.
	budgets: BTreeMap<Duration, usize>,
	/// How each live join range is placed in the reader's own preferences: at the group it was
	/// already placed at, which each copy is asked to place it at too, or from the join tick it
	/// was added at, which each copy asked for it places it from: an answer the copy recorded
	/// since then.
	pub(super) joining: BTreeMap<u64, Joining>,
}

impl Mirrored {
	/// The ranges, by the key the reader's own preferences give each.
	pub(super) fn ranges(&self) -> &BTreeMap<u64, track::Range> {
		&self.ranges
	}

	pub(super) fn insert(&mut self, key: u64, range: track::Range, joining: Joining) {
		self.retune(key, range);
		match (range.join(), joining) {
			(Some(_), _) | (_, Joining::At(_)) => _ = self.joining.insert(key, joining),
			(None, Joining::Since(_)) => _ = self.joining.remove(&key),
		}
	}

	/// Replace the range keyed `key` with `range`, which keeps how it joins.
	pub(super) fn retune(&mut self, key: u64, range: track::Range) {
		if let Some(old) = self.ranges.insert(key, range) {
			self.uncount(&old);
		}
		count(&mut self.policies, range.policy());
		if !range.is_empty() {
			count(&mut self.budgets, range.budget());
		}
	}

	pub(super) fn remove(&mut self, key: u64) {
		if let Some(old) = self.ranges.remove(&key) {
			self.uncount(&old);
		}
		self.joining.remove(&key);
	}

	/// Drop every range.
	pub(super) fn clear(&mut self) {
		self.ranges.clear();
		self.policies.clear();
		self.budgets.clear();
		// Only bounds memory: every read of an entry goes by a key of `ranges`.
		self.joining.clear();
	}

	fn uncount(&mut self, range: &track::Range) {
		uncount(&mut self.policies, range.policy());
		if !range.is_empty() {
			uncount(&mut self.budgets, range.budget());
		}
	}

	/// The join tick each live join not yet placed was added at, by key: see
	/// [`track::Preferences::stamp`].
	pub(super) fn stamps(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
		self.joining.iter().filter_map(|(key, joining)| match joining {
			Joining::Since(since) => Some((*key, *since)),
			Joining::At(_) => None,
		})
	}

	/// The group the range keyed `key` was already placed at, if it was.
	pub(super) fn placed(&self, key: u64) -> Option<u64> {
		match self.joining.get(&key)? {
			Joining::At(group) => Some(*group),
			Joining::Since(_) => None,
		}
	}

	/// The range keyed `key` as a copy asked from `floor` through the exclusive `end` asks for
	/// it, where `resolved` places it: see [`asked`].
	pub(super) fn asked(
		&self,
		key: u64,
		floor: Option<u64>,
		end: Option<u64>,
		resolved: Option<Resolved>,
	) -> Option<AskedRange> {
		Some(asked(self.ranges.get(&key)?, self.placed(key), floor, end, resolved))
	}

	/// The widest budget any group gets: none while a history range is asked for, else the
	/// widest live join's `max`.
	pub(super) fn widest(&self) -> Duration {
		self.budgets
			.last_key_value()
			.map_or(Duration::ZERO, |(budget, _)| *budget)
	}

	/// The priority and order the ranges ask as a whole: see [`track::Policy::of`].
	pub(super) fn policy(&self) -> track::Policy {
		self.policies
			.last_key_value()
			.map(|(policy, _)| *policy)
			.unwrap_or_default()
	}

	/// These preferences with `ranges` instead.
	pub(super) fn with_ranges(&self, ranges: Vec<track::Range>) -> Subscription {
		Subscription {
			ranges,
			feed: self.feed,
			history: self.history,
			resume: None,
			placed: BTreeMap::new(),
			cap: None,
			asks: Vec::new(),
			joins: Vec::new(),
		}
	}

	/// These preferences with the ranges keyed `keys`, in that order, each live join placed
	/// where the reader placed it, so a copy resolves it there rather than afresh.
	pub(super) fn subscription(&self, keys: impl IntoIterator<Item = u64>) -> Subscription {
		let (ranges, placed) =
			split((keys.into_iter()).filter_map(|key| Some((*self.ranges.get(&key)?, self.placed(key)))));
		Subscription {
			placed,
			..self.with_ranges(ranges)
		}
	}

	/// [`Self::subscription`] from no earlier than `floor` and through no later than the
	/// exclusive `end`, each range asked where `resolved` places it; see [`track::Range::asked`].
	pub(super) fn wire(
		&self,
		floor: Option<u64>,
		end: Option<u64>,
		resolved: &BTreeMap<u64, Resolved>,
	) -> Subscription {
		let (ranges, placed) =
			split((self.ranges.keys()).filter_map(|key| self.asked(*key, floor, end, resolved.get(key).copied())));
		Subscription {
			placed,
			..self.with_ranges(ranges)
		}
	}
}

/// A range as a copy is asked for it, with the group a live join was placed at: see
/// [`track::Range::asked`].
pub(super) type AskedRange = (track::Range, Option<u64>);

/// `range`, a live join `placed` at that group if it was, as a copy asked from `floor`
/// through the exclusive `end` asks for it, where `resolved` places it: a placed join starts
/// no earlier than where it was placed, and stays placed whatever the bounds.
pub(super) fn asked(
	range: &track::Range,
	placed: Option<u64>,
	floor: Option<u64>,
	end: Option<u64>,
	resolved: Option<Resolved>,
) -> AskedRange {
	let Some(group) = placed else {
		return range.asked(floor, end, resolved);
	};
	let resolved = resolved.unwrap_or(Resolved {
		start: group,
		end: None,
		floored: true,
		reach: None,
	});
	let (asked, keep) = range.asked(floor.max(Some(group)), end, Some(resolved));
	let keep = keep.or_else(|| match asked.start {
		track::Start::Time(at) if !asked.is_empty() => Some(at),
		_ => None,
	});
	(asked, keep)
}

/// `asked` as a subscription's ranges, and where each live join among them was placed, by
/// its index: see [`Subscription::placed`].
pub(super) fn split(asked: impl IntoIterator<Item = AskedRange>) -> (Vec<track::Range>, BTreeMap<u64, u64>) {
	let mut ranges = Vec::new();
	let mut placed = BTreeMap::new();
	for (range, group) in asked {
		placed.extend(group.map(|group| (ranges.len() as u64, group)));
		ranges.push(range);
	}
	(ranges, placed)
}

#[cfg(test)]
impl Mirrored {
	/// `subscription`, its ranges keyed by position.
	pub(super) fn of(subscription: &Subscription) -> Self {
		let mut mirrored = Self {
			feed: subscription.feed,
			..Default::default()
		};
		for (key, range) in (0..).zip(&subscription.ranges) {
			mirrored.insert(key, *range, Joining::default());
		}
		mirrored
	}
}

/// Whether the window's groups `new` take in a key of `span` that `old` left out, or came or
/// went as the window settled or unsettled.
pub(super) fn widens(old: Option<&Cover>, new: Option<&Cover>, span: &std::ops::Range<u64>) -> bool {
	match (old, new) {
		(Some(old), Some(new)) => span
			.end
			.checked_sub(1)
			.is_some_and(|last| last >= span.start && !new.gained(old, span.start, last).is_empty()),
		(None, None) => false,
		_ => true,
	}
}

/// A window over the reader's ranges, each under its key, a live join already placed there.
pub(super) fn mirrored_window(reader: &Mirrored) -> Window {
	let ranges = reader.ranges.iter().map(|(key, range)| (*key, *range));
	let joining = |key| reader.joining.get(&key).copied().unwrap_or_default();
	Window::keyed_since(ranges, joining, None, &Unheld)
}

fn count<T: Ord>(counts: &mut BTreeMap<T, usize>, value: T) {
	*counts.entry(value).or_default() += 1;
}

fn uncount<T: Ord>(counts: &mut BTreeMap<T, usize>, value: T) {
	let std::collections::btree_map::Entry::Occupied(mut count) = counts.entry(value) else {
		unreachable!("a counted value");
	};
	*count.get_mut() -= 1;
	if *count.get() == 0 {
		count.remove();
	}
}
