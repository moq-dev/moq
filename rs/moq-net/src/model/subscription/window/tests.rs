use super::*;

use std::collections::{BTreeMap, BTreeSet};

/// The group starts a hop holds, the key runs its producer skipped, and whether a
/// handler serves its history.
#[derive(Default)]
struct Keys {
	held: BTreeSet<u64>,
	/// Where the whole groups among them ended.
	ended: BTreeMap<u64, u64>,
	skipped: Vec<ops::Range<u64>>,
	complete: bool,
	looks_up: bool,
	/// Every key below this was dropped, so a time below it is placed before every
	/// group even while none is held.
	dropped: u64,
	/// How far back a live join reaches, `None` for every group held.
	reach: Option<Reach>,
	/// Whether an upstream has yet to say which group is the latest.
	awaits_latest: bool,
	/// Where a finite live join's cutoff falls, if a handler can look it up.
	cutoff: Option<u64>,
}

impl Keys {
	fn new(held: impl IntoIterator<Item = u64>) -> Self {
		Self {
			held: held.into_iter().collect(),
			..Self::default()
		}
	}
}

impl Holdings for Keys {
	fn looks_up(&self) -> bool {
		self.looks_up
	}

	fn containing(&self, time: u64, _: Duration) -> Containing {
		match self.held.range(..=time).next_back() {
			Some(key) => match self.ended.get(key) {
				Some(&end) if time > *key && end <= time => Containing::At(end),
				_ => Containing::At(*key),
			},
			None if self.held.is_empty() && time >= self.dropped => Containing::Unknown,
			None => Containing::Before,
		}
	}

	fn unplaced(&self) -> Option<Unplaced> {
		let unknown = match self.held.is_empty() {
			true => self.dropped..=u64::MAX,
			false => Unplaced::NONE,
		};
		Some(Unplaced {
			runs: [unknown, Unplaced::NONE, Unplaced::NONE, Unplaced::NONE],
			mark: 0,
		})
	}

	fn next_start(&self, from: u64) -> Option<u64> {
		self.held.range(from..).next().copied()
	}

	fn reach(&self, _end: Option<u64>) -> Reach {
		self.reach.unwrap_or(Reach::Held(None))
	}

	fn cutoff(&self, _: u64, _: Duration) -> Option<u64> {
		self.cutoff
	}

	fn awaits_latest(&self, _end: Option<u64>) -> bool {
		self.awaits_latest
	}

	fn complete(&self) -> bool {
		self.complete
	}

	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		keys.is_empty()
			|| self
				.skipped
				.iter()
				.any(|run| run.start <= keys.start && keys.end <= run.end)
	}
}

/// [`Keys`] keeping its [`Holdings::unplaced`] to itself, so a window tries every start
/// still waiting on each change.
struct Blind<'a>(&'a Keys);

impl Holdings for Blind<'_> {
	fn looks_up(&self) -> bool {
		self.0.looks_up()
	}

	fn containing(&self, time: u64, budget: Duration) -> Containing {
		self.0.containing(time, budget)
	}

	fn next_start(&self, from: u64) -> Option<u64> {
		self.0.next_start(from)
	}

	fn reach(&self, end: Option<u64>) -> Reach {
		self.0.reach(end)
	}

	fn cutoff(&self, latest: u64, budget: Duration) -> Option<u64> {
		self.0.cutoff(latest, budget)
	}

	fn awaits_latest(&self, end: Option<u64>) -> bool {
		self.0.awaits_latest(end)
	}

	fn complete(&self) -> bool {
		self.0.complete()
	}

	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		self.0.never_produced(keys)
	}
}

/// Everything a reader of `window` sees.
fn seen(window: &Window) -> impl PartialEq + std::fmt::Debug {
	let lookups: BTreeSet<_> = window.lookups().collect();
	(
		window.runs(0).collect::<Vec<_>>(),
		window.missable(0).collect::<Vec<_>>(),
		(window.floor(), window.start(), window.named(), window.end()),
		(
			window.resolved(),
			lookups,
			window.is_settled(),
			!window.waiting.is_empty(),
		),
	)
}

proptest::proptest! {
	/// A window that skips the starts its holdings can't place sees what one trying every
	/// start sees, through groups arriving and leaving, drops, edits, lookups answering,
	/// and the track completing.
	#[test]
	fn settling_by_steps_matches_trying_every_start(
		ranges in proptest::collection::vec((0u8..10, 0u64..40, proptest::option::of(0u64..48)), 1..12),
		ops in proptest::collection::vec((0u8..6, 0u64..48), 0..24),
		looks_up: bool,
		reach in proptest::option::of(0u64..48),
		cutoff in proptest::option::of(1u64..48),
	) {
		// Mostly time starts, with some reaching back and some live joins, a few at the latest group.
		let to_range = |(kind, start, end): (u8, u64, Option<u64>)| match kind {
			0 => range(None, end),
			1 => live(Duration::from_millis(start % 4), end),
			_ => range(time(start), end),
		};
		let ranges: Vec<Range> = ranges.into_iter().map(to_range).collect();
		let mut next_key = ranges.len() as u64;
		let mut keys = Keys {
			looks_up,
			cutoff: cutoff.filter(|_| looks_up),
			reach: reach.map(|oldest| match oldest {
				40.. => Reach::Unknown,
				oldest => Reach::Upstream(oldest),
			}),
			..Keys::default()
		};
		let mut fast = Window::new(&ranges, None, &keys);
		let mut full = Window::new(&ranges, None, &Blind(&keys));
		let mut placed = fast.resolved_by_key();
		assert!(fast.take_changes().is_none());
		for (op, value) in ops {
			let latest = keys.held.last().copied();
			match op {
				0 => {
					keys.held.insert(value);
					// Some end whole, before the next group.
					if value % 2 == 0 && keys.next_start(value + 1).is_none_or(|next| next >= value + 2) {
						keys.ended.insert(value, value + 2);
					}
				}
				1 => keys.dropped = keys.dropped.max(value),
				2 => {
					let Some((time, floor)) = fast.lookups().next() else {
						continue;
					};
					if value % 7 == 0 {
						let moved = fast.hold_back(time, value.min(time));
						proptest::prop_assert_eq!(moved, full.hold_back(time, value.min(time)));
					}
					let answer = match value % 5 {
						0 => Found::Group(value),
						1 => Found::Dropped { floor },
						2 => Found::Ended(value.min(time)),
						3 => Found::GaveUp,
						_ => Found::Unanswered,
					};
					fast.found(time, answer, &keys);
					full.found(time, answer, &Blind(&keys));
				}
				3 => {
					keys.complete = true;
					// Nothing more says how far back a join still waiting reaches.
					keys.reach = keys.reach.filter(|reach| *reach != Reach::Unknown);
				}
				// Retire one range and add a time start, placed against what is held now.
				4 => {
					let added = [(next_key, range(time(value), None))];
					next_key += 1;
					let retired = [value % next_key];
					placed.remove(&retired[0]);
					fast.edit(retired, &added, latest, &keys);
					full.edit(retired, &added, latest, &Blind(&keys));
				}
				// The oldest group held is evicted.
				_ => drop(keys.held.pop_first()),
			}
			let latest = keys.held.last().copied();
			fast.settle(latest, &keys);
			full.settle(latest, &Blind(&keys));
			// A publisher revisiting only changed IDs must see every placement.
			match fast.take_changes() {
				None => placed = fast.resolved_by_key(),
				Some(ids) => for id in ids {
					placed.remove(&id);
					if let Some(start) = fast.resolved_key(id) {
						placed.insert(id, start);
					}
				},
			}
			proptest::prop_assert_eq!(&placed, &full.resolved_by_key());
			proptest::prop_assert_eq!(seen(&fast), seen(&full));
			proptest::prop_assert_eq!(unplaced_times(&fast), unplaced_by_scan(&fast));
			proptest::prop_assert_eq!(unplaced_times(&full), unplaced_by_scan(&full));
		}
	}
}

/// [`Window::unplaced_times`], sorted.
fn unplaced_times(window: &Window) -> Vec<(u64, Option<u64>)> {
	let mut times: Vec<_> = window.unplaced_times().collect();
	times.sort_unstable();
	times
}

/// What [`Window::unplaced_times`] lists, found by resolving every range.
fn unplaced_by_scan(window: &Window) -> Vec<(u64, Option<u64>)> {
	let mut times: Vec<_> = (window.ranges.iter())
		.filter(|(key, _)| !window.resolved_key(**key).is_some_and(|resolved| resolved.floored))
		.filter_map(|(_, range)| Some((range.time()?, range.end)))
		.collect();
	times.sort_unstable();
	times
}

/// A range from time `start`, or reaching back to the oldest group with none.
fn range(start: Option<u64>, end: impl Into<Option<u64>>) -> Range {
	let start = match start {
		Some(time) => Start::Time(time),
		None => Start::Oldest,
	};
	Range {
		start,
		end: end.into(),
		..Default::default()
	}
}

/// A live join under `max`, or no limit for `None`.
fn live(max: impl Into<Option<Duration>>, end: impl Into<Option<u64>>) -> Range {
	Range {
		start: Start::live(max.into()),
		end: end.into(),
		..Default::default()
	}
}

fn time(start: u64) -> Option<u64> {
	Some(start)
}

fn covered(window: &Window, keys: impl IntoIterator<Item = u64>) -> Vec<u64> {
	keys.into_iter().filter(|key| window.contains(*key)).collect()
}

/// A placed range remains the wire-history boundary while another live range waits for its
/// first placement. A wholly unplaced window has no boundary yet.
#[test]
fn placed_cover_keeps_partial_placement_bound() {
	let mut keys = Keys::new([10, 20]);
	keys.awaits_latest = true;
	let partial = Window::keyed_placed(
		[(0, Range::ALL), (1, live(Duration::ZERO, None))],
		|key| (key == 0).then_some(10),
		false,
		Some(20),
		&keys,
	);
	assert!(!partial.is_settled());
	assert!(partial.placed_cover().is_some_and(|cover| cover.contains(10)));

	let unplaced = Window::new(&[live(Duration::ZERO, None)], None, &keys);
	assert!(unplaced.held().is_empty());
	assert!(unplaced.placed_cover().is_none());
}

/// Disjoint ranges filter to exactly their groups; the gap between them is out.
#[test]
fn ranges_cover_only_their_groups() {
	let keys = Keys::new(0..10);
	let ranges = [range(time(2), time(3)), range(time(7), None)];
	let window = Window::new(&ranges, Some(9), &keys);
	assert_eq!(covered(&window, 0..10), vec![2, 3, 7, 8, 9]);
	assert_eq!(window.floor(), Some(2));
	assert_eq!(window.end(), None);
	assert_eq!(window.runs(3).collect::<Vec<_>>(), vec![3..=3, 7..=u64::MAX]);
	assert_eq!(window.clip(0..10), Some(2..4));
	assert_eq!(window.clip(4..10), Some(7..10));
	assert_eq!(window.clip(4..7), None);
	assert_eq!(
		window.resolved(),
		vec![
			Some(Resolved {
				start: 2,
				end: Some(4),
				floored: true
			}),
			Some(Resolved {
				start: 7,
				end: None,
				floored: true
			}),
		]
	);

	// Nothing asked for is nothing in range, floored nowhere.
	let window = Window::new(&[], None, &keys);
	assert_eq!(covered(&window, 0..4), Vec::<u64>::new());
	assert_eq!((window.floor(), window.end()), (Some(0), Some(0)));
}

/// A time start names the group containing it, the newest starting at or before it, and
/// a time end includes every group starting at or before it: sparse starts need no walk.
#[test]
fn time_anchors_name_groups_by_their_starts() {
	let keys = Keys::new([0, 33, 66, 99]);
	let window = Window::new(&[range(time(50), time(70))], Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), vec![33, 66]);
	assert!(window.is_settled());
	assert_eq!(
		window.resolved(),
		vec![Some(Resolved {
			start: 33,
			end: Some(71),
			floored: true
		})]
	);

	// A start exactly on a group names that group, and an end on one includes it.
	let window = Window::new(&[range(time(33), time(66))], Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), vec![33, 66]);

	// An end before its start is empty, and so is one ending before every group.
	let window = Window::new(&[range(time(66), time(33))], Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), Vec::<u64>::new());

	// Before every start held: reach back to the group containing it, naming no floor.
	let keys = Keys::new([10, 20]);
	let window = Window::new(&[range(time(5), None)], Some(20), &keys);
	assert_eq!(covered(&window, [10, 20]), vec![10, 20]);
	assert_eq!((window.floor(), window.start(), window.named()), (Some(0), None, None));
	assert_eq!(window.missable(0).next(), Some(5..=u64::MAX), "nothing below its time");
}

/// A range with no start reaches back to the oldest group, and a live join with no max age
/// starts at the latest group, waiting for a first group when there is none.
#[test]
fn a_live_join_with_no_max_age_starts_at_the_latest_group() {
	let keys = Keys::new([0, 33, 66, 99]);
	let oldest = Window::new(&[Range::ALL], Some(99), &keys);
	assert_eq!(covered(&oldest, [0, 33, 66, 99]), vec![0, 33, 66, 99]);
	assert_eq!((oldest.floor(), oldest.start()), (Some(0), None));

	let joined = Window::new(&[live(Duration::ZERO, None)], Some(99), &keys);
	assert_eq!(covered(&joined, [0, 33, 66, 99]), vec![99]);
	assert_eq!(joined.start(), Some(99));
	// An end before where it joins holds nothing.
	let short = Window::new(&[live(Duration::ZERO, time(50))], Some(99), &keys);
	assert_eq!(covered(&short, [0, 33, 66, 99]), Vec::<u64>::new());

	let mut window = Window::new(&[live(Duration::ZERO, None)], None, &Keys::default());
	assert!(window.is_pending() && window.contains(3) && window.floor().is_none());
	assert!(!window.settle(None, &Keys::default()));
	let keys = Keys::new([5]);
	assert!(window.settle(Some(5), &keys));
	assert_eq!(covered(&window, 0..8), vec![5, 6, 7]);
	assert!(window.is_settled());
}

/// Any other live join reaches back over every group held, whatever its max age, which alone
/// gives them up; the deprecated `min` says nothing.
#[test]
fn a_live_join_reaches_back_whatever_its_max_age() {
	let keys = Keys::new([33, 66, 99]);
	for min in [None, Some(Duration::ZERO), Some(Duration::from_millis(40))] {
		for max in [None, Some(Duration::from_millis(40))] {
			let window = Window::new(&[Start::Live { min, max }.into()], Some(99), &keys);
			assert_eq!(covered(&window, [0, 33, 66, 99]), vec![0, 33, 66, 99]);
			assert_eq!(
				(window.start(), window.budget().at(33)),
				(None, super::super::budget(max))
			);
		}
		let max = Some(Duration::ZERO);
		let latest = Window::new(&[Start::Live { min, max }.into()], Some(99), &keys);
		assert_eq!(covered(&latest, [0, 33, 66, 99]), vec![99]);
	}
}

/// Groups 0 and 90000, with a handler that may hold one between them, and a live join's cutoff
/// at 70000.
fn cold() -> Keys {
	let mut keys = Keys::new([0, 90_000]);
	keys.looks_up = true;
	keys.cutoff = Some(70_000);
	keys
}

/// A live join looks its cutoff up in the history, reading what its budget keeps fresh meanwhile
/// and asking a miss only from the cutoff on, since every answer starts it there or below.
#[test]
fn a_live_join_misses_from_its_cutoff_while_looking_it_up() {
	let keys = cold();
	let join = live(Duration::from_secs(30), None);
	let mut window = Window::new(&[join], Some(90_000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), vec![(70_000, 1)]);
	assert_eq!(covered(&window, [0, 90_000]), vec![0, 90_000]);
	assert!(window.missable(0).eq(std::iter::once(70_000..=u64::MAX)));
	assert_eq!((window.start(), window.named(), window.floor()), (None, None, None));
	assert_eq!(window.resolved(), [None]);
	assert_eq!(window.joining(70_000), Some(Duration::from_secs(30)));

	assert!(window.found(70_000, Found::Group(68_000), &keys));
	assert_eq!((window.start(), window.named()), (Some(68_000), Some(68_000)));
	assert!(window.is_settled() && window.joining(70_000).is_none());
}

/// A live join placed already keeps its start whatever its cutoff, and a session's reaches back
/// to the oldest group, as its peer reads its start.
#[test]
fn a_placed_or_session_live_join_has_no_cutoff() {
	let keys = cold();
	let join = live(Duration::from_secs(30), None);
	for at in [10_000, 95_000] {
		let window = Window::keyed_placed([(0, join)], |_| Some(at), false, Some(90_000), &keys);
		assert_eq!((window.start(), window.lookups().count()), (Some(at), 0));
	}
	let mut window = Window::keyed_placed([(0, join)], |_| None, true, Some(90_000), &keys);
	assert_eq!((window.lookups().count(), window.contains(0)), (0, true));
	window.edit(
		[0],
		&[(0, live(Duration::from_secs(60), None)), (1, join)],
		Some(90_000),
		&keys,
	);
	assert_eq!((window.lookups().count(), window.contains(0)), (0, true));
}

/// Widening a live join that looked up its cutoff keeps its start, and its new budget.
#[test]
fn a_widened_live_join_keeps_the_start_looked_up() {
	let mut keys = cold();
	let wide = Duration::from_secs(60);
	for answered_first in [true, false] {
		let mut window = Window::new(&[live(Duration::from_secs(30), None)], Some(90_000), &keys);
		if answered_first {
			window.found(70_000, Found::Group(68_000), &keys);
		}
		keys.cutoff = Some(40_000);
		window.edit([0], &[(0, live(wide, None))], Some(90_000), &keys);
		if !answered_first {
			assert_eq!(window.joining(70_000), Some(wide));
			window.found(70_000, Found::Group(68_000), &keys);
		}
		assert_eq!(window.start(), Some(68_000));
		assert_eq!(window.lookups().count(), 0);
		assert_eq!(window.budget().at(68_000), wide);
		keys.cutoff = Some(70_000);
	}
}

/// A live join starts at its cutoff when the group before it ended whole by then, as the history
/// or the groups held say, where a time start starts at that group's End.
#[test]
fn a_live_join_passes_the_pause_its_cutoff_lies_in() {
	let join = live(Duration::from_secs(30), None);
	let ranges = [join, range(time(70_000), None)];
	let starts = |window: &Window| {
		(window.resolved().iter())
			.map(|resolved| resolved.map(|resolved| (resolved.start, resolved.floored)))
			.collect::<Vec<_>>()
	};
	for end in [2000, 69_999, 70_000] {
		// Answered, whatever the cache holds of that group.
		let mut window = Window::new(&ranges, Some(90_000), &cold());
		assert!(window.found(70_000, Found::Ended(end), &cold()));
		assert_eq!(starts(&window), [Some((70_000, true)), Some((end, true))]);

		// Held, with the pause skipped.
		let mut keys = cold();
		keys.ended.insert(0, end);
		keys.skipped.push(end..90_000);
		let window = Window::new(&ranges, Some(90_000), &keys);
		assert_eq!(window.lookups().count(), 0);
		assert_eq!(starts(&window), [Some((70_000, true)), Some((end, true))]);
	}

	// Ending past the cutoff, the group contains it.
	let mut keys = cold();
	keys.ended.insert(0, 70_001);
	keys.skipped.push(1..90_000);
	let window = Window::new(&ranges, Some(90_000), &keys);
	assert_eq!(starts(&window), [Some((0, true)); 2]);

	// Until its End says which, only it is held back.
	let mut window = Window::new(&ranges, Some(90_000), &cold());
	assert!(window.hold_back(70_000, 1000));
	assert_eq!(covered(&window, [0, 1000, 1001, 90_000]), [1001, 90_000]);
	assert_eq!(window.missable(0).next(), Some(70_000..=u64::MAX));
	assert!(window.found(70_000, Found::Group(1000), &cold()));
	assert_eq!(starts(&window), [Some((1000, true)); 2]);

	// One the feed brought since the history was asked may contain it too.
	let mut keys = cold();
	let mut window = Window::new(&[join], Some(90_000), &keys);
	keys.held.insert(69_000);
	assert!(window.found(70_000, Found::Ended(2000), &keys));
	assert_eq!(starts(&window), [Some((69_000, true))]);
}

/// A lookup given up places the live joins by the groups held, for good, and leaves a time start
/// waiting on it.
#[test]
fn a_lookup_given_up_places_only_the_live_joins() {
	let keys = cold();
	let ranges = [live(Duration::from_secs(30), None), range(time(70_000), None)];
	let mut window = Window::new(&ranges, Some(90_000), &keys);
	assert!(window.found(70_000, Found::GaveUp, &keys));
	assert_eq!(window.resolved_key(0).map(|join| join.start), Some(0));
	assert_eq!(window.resolved_key(1), None);
	assert!(window.looking_up(70_000) && window.joining(70_000).is_none());
	assert!(!window.found(70_000, Found::GaveUp, &keys));

	// Every group held starts after the cutoff: read them, asking for none below it.
	let mut keys = Keys::new([90_000]);
	(keys.looks_up, keys.cutoff) = (true, Some(70_000));
	let mut window = Window::new(&ranges[..1], Some(90_000), &keys);
	assert!(window.found(70_000, Found::GaveUp, &keys));
	assert!(window.is_settled() && window.contains(90_000));
	assert_eq!(window.missable(0).next(), Some(70_000..=u64::MAX));

	// One held that ended before the cutoff is stale, so it starts nothing, and what lands past it
	// is read without asking for the pause.
	let mut keys = cold();
	keys.ended.insert(0, 2000);
	let mut window = Window::new(&ranges[..1], Some(90_000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(70_000, 2000)]);
	assert!(window.found(70_000, Found::GaveUp, &keys));
	assert_eq!(covered(&window, [0, 1000, 69_000, 90_000]), [69_000, 90_000]);
	assert_eq!(window.missable(0).next(), Some(70_000..=u64::MAX));

	// An empty cache waits for a group after giving up, but never asks the history again.
	let mut keys = Keys::default();
	(keys.looks_up, keys.cutoff) = (true, Some(70_000));
	let mut window = Window::new(&ranges[..1], Some(90_000), &keys);
	assert!(window.found(70_000, Found::GaveUp, &keys));
	assert!(!window.looking_up(70_000) && window.joining(70_000).is_none());
	keys.held.insert(90_000);
	assert!(window.settle(Some(90_000), &keys));
	assert!(!window.looking_up(70_000));
}

/// On a copy whose upstream says how far back it reaches, a live join starts at the oldest
/// group it named, reading nothing until it does.
#[test]
fn a_copy_reaches_back_as_far_as_its_upstream() {
	let mut keys = Keys::new([66, 99]);
	keys.reach = Some(Reach::Unknown);
	let mut window = Window::new(&[live(Duration::from_millis(40), None)], Some(99), &keys);
	assert!(window.is_reaching() && !window.contains(99) && window.resolved() == [None]);
	assert!(!window.settle(Some(99), &keys), "still nothing says");
	// The latest group alone needs no answer once the copy knows which it is.
	let latest = Window::new(&[live(Duration::ZERO, None)], Some(99), &keys);
	assert_eq!(latest.start(), Some(99));

	keys.reach = Some(Reach::Upstream(33));
	assert!(window.settle(Some(99), &keys));
	assert!(!window.is_reaching());
	assert_eq!(window.start(), Some(33));

	// Which group that is may be unknown too: a group held is no reason to join at it.
	keys.awaits_latest = true;
	let mut latest = Window::new(&[live(Duration::ZERO, None)], Some(99), &keys);
	assert!(latest.is_reaching() && !latest.contains(99));
	keys.awaits_latest = false;
	assert!(latest.settle(Some(99), &keys));
	assert_eq!(latest.start(), Some(99));
}

/// An ended copy no feed brought a group asks which one was the last, whatever the join's max: a
/// join left pending would wait on a first group that never comes.
#[test]
fn a_join_on_an_ended_empty_copy_asks_for_the_final_group() {
	for (max, start) in [
		(Duration::ZERO, Some(99)),
		(Duration::from_millis(40), None),
		(Duration::MAX, None),
	] {
		let mut keys = Keys::new([]);
		assert!(Window::new(&[live(max, None)], None, &keys).is_pending(), "{max:?}");
		keys.awaits_latest = true;
		let mut window = Window::new(&[live(max, None)], None, &keys);
		assert!(window.is_reaching() && !window.is_pending(), "{max:?}");
		keys.awaits_latest = false;
		assert!(window.settle(Some(99), &keys), "{max:?}");
		assert_eq!(window.start(), start, "{max:?}");
	}
}

/// A live join keeps where it started under another max age, except that one at the latest
/// group alone starts over once it widens, reaching the groups below.
#[test]
fn a_join_at_the_latest_group_reaches_back_once_it_widens() {
	let second = Duration::from_secs(1);
	let keys = Keys::new([0, 33, 66]);
	let mut window = Window::new(&[live(Duration::ZERO, None)], Some(66), &keys);
	let keys = Keys::new([0, 33, 66, 99]);
	window.edit([0], &[(0, live(second, None))], Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), vec![0, 33, 66, 99]);

	// Narrowed again it stays, its max age alone giving up the rest, as does a policy change.
	window.edit([0], &[(0, live(Duration::ZERO, None))], Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), vec![0, 33, 66, 99]);
	assert_eq!(window.budget().widest(), Duration::ZERO);

	let mut latest = Window::new(&[live(Duration::ZERO, None)], Some(66), &keys);
	latest.edit(
		[0],
		&[(0, live(Duration::ZERO, None).with_priority(3))],
		Some(99),
		&keys,
	);
	assert_eq!(latest.start(), Some(66));
}

/// A live join already placed starts at that group on any hop, asking nothing and waiting
/// on nothing, and its groups still go stale past its `max`.
#[test]
fn a_placed_join_starts_where_it_was_placed() {
	let mut keys = Keys::new([0, 33, 66, 99]);
	keys.reach = Some(Reach::Unknown);
	keys.awaits_latest = true;
	let max = Duration::from_secs(2);
	let join = live(max, None);
	let placed = |_| Some(33);
	for window in [
		Window::keyed_placed([(0, join)], placed, false, Some(99), &keys),
		Window::keyed_placed([(0, join)], placed, false, Some(99), &Blind(&keys)),
		Window::keyed_placed([(0, join)], placed, false, None, &Unheld),
	] {
		assert!(window.is_settled(), "{window:?}");
		assert_eq!(window.start(), Some(33));
		let budget = window.budget();
		assert_eq!((budget.at(66), budget.widest()), (max, max));
	}
	let window = Window::keyed_placed([(0, join)], placed, false, Some(99), &keys);
	assert_eq!(covered(&window, [0, 33, 66, 99]), vec![33, 66, 99]);

	// Placed elsewhere by an edit, it moves there; retuned in place, it stays, even from the
	// latest group alone.
	let mut window = Window::keyed_placed([(0, join)], placed, false, Some(99), &keys);
	window.edit_placed([0], &[(0, live(Duration::ZERO, None))], |_| Some(66), Some(99), &keys);
	assert_eq!(window.start(), Some(66));
	window.edit_placed([0], &[(0, live(None, None))], |_| Some(66), Some(99), &keys);
	assert_eq!((window.start(), window.budget().at(66)), (Some(66), Duration::MAX));
}

/// A group takes the widest budget among the ranges covering it, not among every range: a
/// finite live join alone keeps its `max` beside an unlimited one placed later, and a join
/// still reaching may cover any group up to its end.
#[test]
fn a_group_takes_the_widest_budget_covering_it() {
	let keys = Keys {
		reach: Some(Reach::Unknown),
		..Keys::new(0..100)
	};
	let (narrow, reach) = (Duration::from_millis(100), Duration::from_millis(500));
	let ranges: BTreeMap<u64, Range> = [
		(0, live(narrow, None)),
		(1, live(None, 59)),
		(2, range(time(80), time(89))),
		(3, live(reach, 20)),
	]
	.into();
	let placed = |key| match key {
		0 => Some(10),
		1 => Some(50),
		_ => None,
	};
	let window = Window::keyed_placed(ranges.clone(), placed, false, Some(99), &keys);
	assert!(window.is_reaching());
	for budget in [window.budget(), window.budget_of(&ranges)] {
		assert_eq!(
			budget.runs(0..100),
			vec![
				(0..21, reach),
				(21..50, narrow),
				(50..60, Duration::MAX),
				(60..80, narrow),
				(80..90, Duration::MAX),
				(90..100, narrow),
			],
			"{budget:?}"
		);
		assert_eq!(budget.stretch(30), (narrow, Some(50)));
		assert_eq!((budget.widest(), budget.is_uniform()), (Duration::MAX, false));
		let clamped = budget.clamped(Some(Duration::from_millis(200)));
		assert_eq!(clamped.at(55), Duration::from_millis(200));
		assert_eq!(clamped.at(30), narrow);
	}
}

/// A group no range covers, such as one handed out before the ranges moved off it, takes the
/// widest budget any range asks: none beside a history range, and the widest `max` beside
/// live joins alone.
#[test]
fn a_group_none_covers_takes_the_widest_budget() {
	let keys = Keys::new(0..10);
	let max = Duration::from_millis(30);
	let join = live(max, None);
	let history = range(time(3), time(3));
	for (ranges, rest) in [
		(vec![history], Duration::MAX),
		(vec![history, join], Duration::MAX),
		(vec![join], max),
	] {
		let keyed: BTreeMap<u64, Range> = (0..).zip(ranges.iter().copied()).collect();
		let placed = |key: u64| (keyed[&key] == join).then_some(9);
		let window = Window::keyed_placed(keyed.clone(), placed, false, Some(9), &keys);
		for budget in [window.budget(), window.budget_of(&keyed)] {
			assert!(window.is_settled() && !window.contains(1), "{window:?}");
			assert_eq!((budget.at(1), budget.widest()), (rest, rest), "{ranges:?}");
		}
	}
}

/// A history range a hop holding nothing leaves to its copies keeps every group it may
/// cover from going stale before they place it, beside a live join judged by its `max`:
/// a group handed out meanwhile is history's until then.
#[test]
fn a_pending_history_range_keeps_what_it_may_cover() {
	let history = Range {
		start: Start::Time(5001),
		end: Some(8999),
		..Default::default()
	};
	let max = Duration::from_secs(1);
	let join = live(max, None);
	let window = Window::new(&[history, join], None, &Unheld);
	assert!(window.is_pending());
	let ranges: BTreeMap<u64, Range> = [(0, history), (1, join)].into();
	for budget in [window.budget(), window.budget_of(&ranges)] {
		assert_eq!(budget.at(8000), Duration::MAX, "{budget:?}");
		assert_eq!(budget.at(0), Duration::MAX, "the copies may place it at any group");
		assert_eq!(budget.at(9000), max, "past its end");
	}
}

/// A history range still looking its time start up keeps every group the answer may place
/// it at through its end from going stale beside an overlapping live join judged by its
/// `max`: any from the floor it asked, or the one held just below it, which a lookup
/// finding none from the floor starts at. The reader must not pass them first.
#[test]
fn a_pending_history_lookup_keeps_what_it_may_answer() {
	let keys = Keys {
		looks_up: true,
		..Keys::new([4000, 9000])
	};
	let max = Duration::from_millis(100);
	let join = live(max, None);
	let history = range(time(8500), time(8800));
	let ranges: BTreeMap<u64, Range> = [(0, join), (1, history)].into();
	let mut window = Window::keyed(ranges.clone(), Some(9000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(8500, 4001)]);
	for budget in [window.budget(), window.budget_of(&ranges)] {
		assert_eq!(
			budget.runs(4000..9001),
			vec![(4000..8801, Duration::MAX), (8801..9001, max)],
			"{budget:?}"
		);
	}
	// Its pending lookup ranks no group: it reads none until the answer places it.
	let mut coverage = Vec::new();
	window.coverage(
		[0, 1].into_iter(),
		|id| ranges.get(&id),
		|id, groups, unresolved| coverage.push((id, groups.is_some_and(|groups| groups.contains(&6000)), unresolved)),
	);
	assert_eq!(coverage, [(0, true, false), (1, false, true)]);
	// Answered, it keeps only the groups it reads.
	assert!(window.found(8500, Found::Group(8000), &keys));
	assert_eq!(
		window.budget().runs(4000..9001),
		vec![(4000..8000, max), (8000..8801, Duration::MAX), (8801..9001, max)]
	);
}

/// A hop whose copies place its ranges leaves a live join to them, reading everything
/// meanwhile, and a range with no start reaches back as it would anywhere.
#[test]
fn a_hop_holding_nothing_defers_a_join_to_its_copies() {
	let window = Window::new(&[live(Duration::ZERO, None)], Some(9), &Unheld);
	assert!(window.is_pending() && window.contains(3));
	let window = Window::new(&[Range::ALL], Some(9), &Unheld);
	assert!(!window.is_pending() && window.contains(3));
	assert_eq!(window.start(), None);
}

/// The named floor is the lowest start, unless a range reaches back to the oldest
/// group or still waits on a first one; an explicit group 0 names one.
#[test]
fn the_named_start_is_the_lowest_unless_one_reaches_back() {
	let keys = Keys::new(0..10);
	let joins = live(Duration::ZERO, None);
	let start = |ranges: &[Range], latest| Window::new(ranges, latest, &keys).start();
	assert_eq!(start(&[range(time(4), None), joins], Some(9)), Some(4));
	assert_eq!(start(&[range(time(4), None), joins], Some(2)), Some(2));
	assert_eq!(start(&[range(time(0), None)], None), Some(0));
	assert_eq!(start(&[range(time(4), None), joins], None), None);
	assert_eq!(start(&[range(time(4), None), Range::ALL], Some(9)), None);
}

/// A time start with no group held yet reads only the groups from its time, rather than
/// guess the latest group, and resolves once a group arrives. A track that can receive
/// nothing more reaches back to the oldest group.
#[test]
fn a_time_start_waits_for_a_group() {
	let mut keys = Keys::default();
	// The other joins at the latest group, 9, and ends there.
	let ranges = [range(time(2500), None), live(Duration::ZERO, time(9))];
	let mut window = Window::new(&ranges, Some(9), &keys);
	assert!(!window.is_pending() && !window.is_settled());
	assert_eq!(covered(&window, 0..22), vec![9], "only the other range reads below it");
	assert_eq!(
		covered(&window, 2498..2502),
		vec![2500, 2501],
		"the groups from the time are in range whatever contains it"
	);
	assert_eq!((window.floor(), window.start(), window.end()), (None, None, None));
	assert_eq!(
		window.resolved(),
		vec![
			None,
			Some(Resolved {
				start: 9,
				end: Some(10),
				floored: true,
			})
		]
	);
	assert!(!window.settle(Some(9), &keys), "nothing arrived");

	keys.held.insert(3000);
	assert!(window.settle(Some(3000), &keys));
	assert_eq!(
		window.resolved()[0],
		Some(Resolved {
			start: 0,
			end: None,
			floored: false
		}),
		"3000 starts past it"
	);
	keys.held.insert(2000);
	let window = Window::new(&ranges, Some(3000), &keys);
	assert_eq!(
		window.resolved()[0],
		Some(Resolved {
			start: 2000,
			end: None,
			floored: true
		})
	);
	assert!(window.is_settled());

	let keys = Keys {
		complete: true,
		..Keys::default()
	};
	let window = Window::new(&ranges, Some(9), &keys);
	assert_eq!(
		window.resolved()[0],
		Some(Resolved {
			start: 0,
			end: None,
			floored: false
		})
	);
}

/// No group has the reserved key, so a range from it holds none, even answered as before every
/// group left.
#[test]
fn a_time_start_at_the_reserved_key_holds_no_group() {
	for keys in [
		Keys {
			dropped: u64::MAX,
			held: BTreeSet::from([u64::MAX]),
			..Keys::default()
		},
		Keys {
			complete: true,
			..Keys::default()
		},
	] {
		let window = Window::new(&[range(time(u64::MAX), None)], Some(9), &keys);
		assert!(!window.holds(9));
	}
}

/// A coverage check resumes where the last stopped, but not below its floor or past its
/// cap: a lower floor or a wider cap reaches groups no check has seen.
#[test]
fn coverage_resumes_within_what_was_checked() {
	let keys = Keys::new(0..6);
	let ranges = [range(time(0), time(1)), range(time(4), time(5))];
	let mut window = Window::new(&ranges, None, &keys);
	let accounted = rangemap::RangeSet::from_iter([0..1, 4..6]);
	assert!(window.covered_by(4, None, &accounted));
	assert!(
		!window.covered_by(0, None, &accounted),
		"group 1 is owed below the old floor"
	);

	let accounted = rangemap::RangeSet::from_iter([0..2, 4..5]);
	assert!(window.covered_by(0, Some(5), &accounted));
	assert!(
		!window.covered_by(0, None, &accounted),
		"group 5 is owed past the old cap"
	);
	assert!(window.covered_by(1, Some(5), &accounted), "a raised floor resumes");
}

/// A check that stops partway into a range resumes there, and still sees a gap filled
/// behind where it stopped.
#[test]
fn coverage_resumes_within_a_range() {
	let mut window = Window::new(&[range(time(0), time(7))], None, &Keys::new(0..8));
	let mut accounted = rangemap::RangeSet::from_iter(std::iter::once(0..3));
	assert!(!window.covered_by(0, None, &accounted));
	assert_eq!(window.covered, Some((0, 3)), "stops at the first missing group");
	accounted.insert(3..5);
	accounted.insert(6..8);
	assert!(!window.covered_by(0, None, &accounted));
	assert_eq!(window.covered, Some((0, 5)));
	accounted.insert(5..6);
	assert!(window.covered_by(0, None, &accounted));
}

/// A map keyed by the groups accounted for counts as a set of them, whatever its values.
#[test]
fn coverage_reads_a_map_of_the_groups_accounted_for() {
	let ranges = [range(time(0), time(1)), range(time(4), time(5))];
	let mut window = Window::new(&ranges, None, &Keys::new(0..6));
	let mut accounted = rangemap::RangeMap::new();
	accounted.insert(0..2, 'a');
	accounted.insert(4..5, 'b');
	assert!(!window.covered_by(0, None, &accounted), "group 5 is owed");
	accounted.insert(5..6, 'a');
	assert!(window.covered_by(0, None, &accounted));
}

/// With a handler serving the history, a time start the groups held can't place asks a
/// fill for its group from past the newest held below it, and reads nothing meanwhile:
/// before every start, or with a group the cache evicted possibly starting between the
/// newest held at or before it and the time. The answer places it: a drop from 0 says no
/// group starts at or before it, so it reads from the time on.
#[test]
fn a_time_start_the_groups_cant_place_is_looked_up() {
	let mut keys = Keys::new([4000, 9000]);
	keys.looks_up = true;
	let mut window = Window::new(&[range(time(8500), None)], Some(9000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(8500, 4001)]);
	assert!(!window.is_settled() && !window.contains(9000) && window.resolved() == [None]);
	keys.held.insert(8000);
	assert!(window.found(8500, Found::Group(8000), &keys));
	assert_eq!(
		window.resolved(),
		[Some(Resolved {
			start: 8000,
			end: None,
			floored: true
		})]
	);
	assert!(window.is_settled());

	let window = Window::new(&[range(time(8500), None)], Some(9000), &keys);
	assert_eq!(window.lookups().count(), 1, "something may start between 8000 and 8500");
	let window = Window::new(&[range(time(8000), None)], Some(9000), &keys);
	assert_eq!(window.lookups().count(), 0, "8000 starts exactly there");

	let mut window = Window::new(&[range(time(500), None)], Some(9000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(500, 0)]);
	assert!(window.found(500, Found::Dropped { floor: 0 }, &keys));
	assert_eq!(
		window.resolved(),
		[Some(Resolved {
			start: 500,
			end: None,
			floored: true
		})]
	);
	assert!(window.contains(4000) && !window.missable(0).any(|run| *run.start() < 500));
	// A group below the time held since is none of the answer's.
	keys.held.insert(200);
	assert!(!window.contains(200));
}

/// A dropped lookup starts at the group its floor was past, which then holds the time,
/// whatever the cache holds by the answer: that group evicted, or another arrived between.
#[test]
fn a_dropped_lookup_starts_below_its_floor() {
	let history = |held: &[u64]| Keys {
		looks_up: true,
		..Keys::new(held.iter().copied())
	};
	// 4000 evicted while the lookup was out, or 8000 arrived between, as another reader's
	// fill brings it.
	for held in [&[9000][..], &[4000, 8000, 9000]] {
		let mut window = Window::new(&[range(time(8500), None)], Some(9000), &history(&[4000, 9000]));
		assert_eq!(window.lookups().collect::<Vec<_>>(), [(8500, 4001)]);
		assert!(window.found(8500, Found::Dropped { floor: 4001 }, &history(held)));
		assert_eq!(window.lookups().count(), 0, "answered, not looked up again");
		assert_eq!(
			window.resolved(),
			[Some(Resolved {
				start: 4000,
				end: None,
				floored: true
			})]
		);
	}
}

/// The group a lookup's floor was past evicted while it was out, a lookup left unanswered
/// looks the time up again from below once a handler is back, where the history may hold
/// the group containing it, rather than starting where the groups still held say.
#[test]
fn an_eviction_during_a_lookup_looks_it_up_again() {
	let mut keys = Keys::new([4000, 9000]);
	keys.looks_up = true;
	let mut window = Window::new(&[range(time(8500), None)], Some(9000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(8500, 4001)]);
	keys.held.remove(&4000);
	assert!(window.found(8500, Found::Unanswered, &keys));
	assert_eq!(
		window.lookups().collect::<Vec<_>>(),
		[(8500, 0)],
		"looked up from below"
	);
	assert!(!window.contains(9000), "reads nothing meanwhile");
	keys.held.insert(4000);
	assert!(window.found(8500, Found::Group(4000), &keys));
	assert_eq!(window.resolved()[0].map(|resolved| resolved.start), Some(4000));

	// Even with the cache emptied.
	let mut window = Window::new(&[range(time(8500), None)], Some(9000), &keys);
	let all = std::mem::take(&mut keys.held);
	assert!(window.found(8500, Found::Unanswered, &keys));
	assert_eq!(
		window.lookups().collect::<Vec<_>>(),
		[(8500, 0)],
		"looked up from below"
	);
	keys.held = all;

	// With nothing evicted, it starts where the groups held say.
	let mut window = Window::new(&[range(time(8500), None)], Some(9000), &keys);
	assert!(window.found(8500, Found::Unanswered, &keys));
	assert_eq!(window.lookups().count(), 0);
	assert_eq!(window.resolved()[0].map(|resolved| resolved.start), Some(4000));
}

/// Keys the producer skipped hold no group, even in the history, so a start in a skipped
/// span between two held groups is placed without a lookup.
#[test]
fn a_skipped_gap_needs_no_lookup() {
	let mut keys = Keys::new([0, 33, 66]);
	keys.looks_up = true;
	keys.skipped = vec![1..33, 34..66];
	let window = Window::new(&[range(time(50), None)], Some(66), &keys);
	assert_eq!(window.lookups().count(), 0);
	assert_eq!(window.resolved()[0].map(|resolved| resolved.start), Some(33));
}

/// A time end on a start the history couldn't place ends where it says, since time ends
/// name their groups by start.
#[test]
fn an_unanswered_lookup_settles_with_its_time_end() {
	let mut keys = Keys::new([4000, 9000]);
	keys.looks_up = true;
	let mut window = Window::new(&[range(time(500), time(3000))], Some(9000), &keys);
	assert_eq!(window.lookups().collect::<Vec<_>>(), [(500, 0)]);
	assert!(window.found(500, Found::Unanswered, &keys));
	assert!(window.is_settled());
	assert_eq!(
		window.resolved(),
		[Some(Resolved {
			start: 0,
			end: Some(3001),
			floored: false
		})]
	);
}

/// Without a handler serving the history, the groups held decide alone.
#[test]
fn a_time_start_is_not_looked_up_without_a_history() {
	let keys = Keys::new([4000, 9000]);
	let window = Window::new(&[range(time(8500), None), range(time(500), None)], Some(9000), &keys);
	assert_eq!(window.lookups().count(), 0);
	assert_eq!(
		window.resolved(),
		[
			Some(Resolved {
				start: 4000,
				end: None,
				floored: true
			}),
			Some(Resolved {
				start: 0,
				end: None,
				floored: false
			}),
		]
	);
}

/// A time start with no group held yet looks its group up from 0 while it waits on one:
/// the first group arriving places it instead, and a lookup left unanswered waits on a
/// group again, as with no handler.
#[test]
fn a_time_start_before_any_group_looks_up_while_it_waits() {
	for abandoned in [false, true] {
		let mut keys = Keys {
			looks_up: true,
			..Keys::default()
		};
		let mut window = Window::new(&[range(time(500), None)], None, &keys);
		assert_eq!(window.lookups().collect::<Vec<_>>(), [(500, 0)]);
		if abandoned {
			assert!(window.found(500, Found::Unanswered, &keys));
			assert_eq!(window.lookups().count(), 0);
		}
		keys.held.insert(400);
		if abandoned {
			assert!(window.settle(Some(400), &keys));
		} else {
			assert!(!window.settle(Some(400), &keys));
			assert!(window.found_live(500, 400, 400, &keys));
		}
		assert_eq!(window.lookups().count(), 0, "abandoned: {abandoned}");
		keys.held.insert(300);
		window.settle(Some(400), &keys);
		assert_eq!(
			window.resolved(),
			[Some(Resolved {
				start: 400,
				end: None,
				floored: true
			})],
			"abandoned: {abandoned}"
		);
	}
}

#[test]
fn a_placement_leaves_unrelated_waiters_asleep() {
	let mut keys = Keys::default();
	let mut window = Window::keyed((1..=512).map(|id| (id, range(time(id), None))), None, &keys);
	assert!(window.take_changes().is_none());
	keys.dropped = 2;
	window.settle(None, &keys);
	assert_eq!(window.take_changes(), Some(BTreeSet::from([1])));
	window.settle(None, &keys);
	assert_eq!(window.take_changes(), Some(BTreeSet::new()));
}

/// Compare the widest covering budget against a scan, including duplicate
/// intervals and aligned blocks at both ends of the key space.
#[test]
fn ranked_budgets_follow_overlaps_and_removals() {
	let mut layer = Ranked::default();
	let max = u64::MAX;
	let runs = [
		(0..=max, Duration::ZERO),
		(3..=max - 2, Duration::from_secs(1)),
		(4..=15, Duration::from_secs(2)),
		(7..=23, Duration::from_secs(3)),
		(7..=23, Duration::from_secs(3)),
		(9..=12, Duration::MAX),
	];
	for (run, budget) in &runs {
		layer.change(run.clone(), *budget, 1);
	}
	for (n, (run, budget)) in runs.iter().enumerate() {
		for key in (0..32).chain(max - 4..=max) {
			let expected = runs[n..]
				.iter()
				.filter_map(|(run, budget)| run.contains(&key).then_some(*budget))
				.max();
			assert_eq!(layer.at(key), expected);
		}
		layer.change(run.clone(), *budget, -1);
	}
	assert!(layer.history.is_empty() && layer.blocks.is_empty());
}
