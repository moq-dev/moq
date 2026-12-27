use super::*;
use rand::{RngExt, SeedableRng};

fn budget(bytes: usize) -> Budget {
	Budget {
		bytes,
		form: lite::Version::Lite07.into(),
		id: 2,
	}
}

fn total(budget: Budget, ranges: &[Range], groups: &RangeSet<u64>) -> usize {
	let fills = groups
		.iter()
		.map(|run| span(Position::group(run.start), Some(Position::group(run.end))));
	ranges
		.iter()
		.copied()
		.chain(fills)
		.map(|range| budget.cost(&range).unwrap())
		.sum()
}

/// Whether `outer` asks for everything `inner` does, at least as urgently, judged without
/// the latest group.
fn covers(outer: &Range, inner: &Range) -> bool {
	let start = match (outer.start, inner.start) {
		(None, _) => true,
		(Some(Anchor::Absolute(outer)), Some(Anchor::Absolute(inner))) => outer <= inner,
		(Some(Anchor::Time(outer)), Some(Anchor::Time(inner))) => outer <= inner,
		_ => false,
	};
	let end = match (outer.end, inner.end) {
		(None, _) => true,
		(Some(Anchor::Absolute(outer)), Some(Anchor::Absolute(inner))) => outer >= inner,
		(Some(Anchor::Time(outer)), Some(Anchor::Time(inner))) => outer >= inner,
		_ => false,
	};
	start && end && outer.policy().covers(&inner.policy())
}

fn random(rng: &mut rand::rngs::StdRng) -> (Vec<Range>, RangeSet<u64>, RangeSet<u64>) {
	let group = |rng: &mut rand::rngs::StdRng| rng.random_range(0..2_000u64) << rng.random_range(0..30);
	let mut demand = Vec::new();
	for _ in 0..rng.random_range(0..300) {
		let start = group(rng);
		let end = (rng.random_bool(0.9)).then(|| Position::group(start + rng.random_range(1..50)));
		demand.push(match rng.random_range(0..10) {
			0 => Range {
				start: Some(Anchor::Time(rng.random_range(0..20))),
				end: end.map(Anchor::Absolute),
				..Range::OPEN
			},
			1 => Range {
				start: None,
				end: end.map(Anchor::Absolute),
				..Range::OPEN
			},
			_ => span(Position::group(start), end),
		});
	}
	for range in &mut demand {
		*range = range.with_policy(Policy {
			priority: rng.random_range(-1..=1),
			order: match rng.random_bool(0.5) {
				true => crate::track::Order::Ascending,
				false => crate::track::Order::Descending,
			},
		});
	}
	let mut fills = RangeSet::new();
	let mut avoid = RangeSet::new();
	for _ in 0..rng.random_range(0..300) {
		let start = group(rng);
		let groups = start..start + rng.random_range(1..20);
		match rng.random_bool(0.8) {
			true => fills.insert(groups),
			false => avoid.insert(groups),
		}
	}
	for groups in avoid.iter() {
		fills.remove(groups.clone());
	}
	(demand, fills, avoid)
}

/// What fits stays as asked; what doesn't is widened to a covering superset that fits,
/// never asking for a group the fills avoid while a narrower choice remains.
#[test]
fn widens_only_what_does_not_fit() {
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x666974);
	for step in 0..2_000 {
		let (demand, fills, avoid) = random(&mut rng);
		let budget = budget(rng.random_range(200..4_000));
		let before = total(budget, &demand, &fills);
		let (ranges, groups) = fit(demand.clone(), &fills, None, &avoid, budget).unwrap();
		if before <= budget.bytes {
			assert_eq!((&ranges, &groups), (&demand, &fills), "step {step}");
			continue;
		}
		assert!(total(budget, &ranges, &groups) <= budget.bytes, "step {step}");
		for range in &demand {
			assert!(
				ranges.iter().any(|outer| covers(outer, range)),
				"step {step}: {range:?}"
			);
		}
		for run in fills.iter() {
			assert!(groups.gaps(run).next().is_none(), "step {step}: {run:?}");
		}
	}
}

/// Two fitted sets fit one SUBSCRIBE_UPDATE between them however little they share, at its
/// widest fields, and either fits a SUBSCRIBE.
#[test]
fn any_edit_between_fitted_ranges_fits_one_message() {
	use crate::coding::Encode as _;
	let version = lite::Version::Lite07;
	let widest = |ranges| lite::SubscribeUpdate {
		wanted_group: Some(u64::MAX - 1),
		priority: i8::MIN,
		max_delay: Some(std::time::Duration::from_millis(u64::MAX - 1)),
		ranges,
		order: crate::track::Order::Descending,
	};
	let empty = lite::RangeEdit::Edit {
		remove: Vec::new(),
		add: Vec::new(),
		retune: Vec::new(),
	};
	assert!(widest(empty).encode_bytes(version).unwrap().len() <= UPDATE_FIELDS);

	// Sets of many short ranges and of fewer long ones, alternately, so the IDs one retires
	// outweigh what the other's ranges leave.
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x65646974);
	let wide = |rng: &mut rand::rngs::StdRng, next: u64, bits: u32| {
		let ranges: Vec<Range> = (0..10_000)
			.map(|_| {
				let start = rng.random_range(0..1u64 << bits);
				span(Position::group(start), Some(Position::group(start + 1)))
			})
			.collect();
		let budget = Budget::new(version, 0, next, ranges.len());
		fit(ranges, &RangeSet::new(), None, &RangeSet::new(), budget).unwrap().0
	};
	let mut live = lite::LiveRanges::new(version, &wide(&mut rng, 0, 14));
	for round in 0..4 {
		let next = wide(&mut rng, live.next(), [50, 14][round % 2]);
		let edit = live.edit(&next).unwrap();
		widest(edit).encode_bytes(version).unwrap();
	}
}

/// An update retuning every live range it keeps, each to another priority and order and
/// each live join to the widest max age, fits one message beside the ranges it adds: a
/// retune takes no more than the range it names as it now reads, which the half message
/// for the new ranges already counts, so retunes need no budget of their own.
#[test]
fn an_edit_retuning_every_live_range_fits_one_message() {
	use crate::coding::Encode as _;
	let version = lite::Version::Lite07;
	let widest = |ranges| lite::SubscribeUpdate {
		wanted_group: Some(u64::MAX - 1),
		priority: i8::MIN,
		max_delay: Some(std::time::Duration::from_millis(u64::MAX - 1)),
		ranges,
		order: crate::track::Order::Descending,
	};
	let join = |group: u64| Range {
		start: Some(Anchor::Joined {
			at: Position::group(group),
			max: Some(std::time::Duration::ZERO),
		}),
		..Range::OPEN
	};
	let urgent = Policy {
		priority: i8::MIN,
		order: crate::track::Order::Ascending,
	};
	// The policy alone, so every live range is kept, then the max age too, so each kept one
	// grows and fewer fit.
	for widen in [false, true] {
		let old: Vec<Range> = (0..20_000).map(join).collect();
		let old = Budget::new(version, 0, 0, old.len()).fit_after([], old);
		let mut live = lite::LiveRanges::new(version, &old);
		let retuned = old.iter().map(|range| {
			let mut range = range.with_policy(urgent);
			if let (true, Some(Anchor::Joined { max, .. })) = (widen, &mut range.start) {
				*max = Some(std::time::Duration::from_millis(u64::MAX - 1));
			}
			range
		});
		let next: Vec<Range> = retuned.chain((20_000..40_000).map(join)).collect();
		let next = Budget::new(version, 0, live.next(), next.len()).fit_after([], next);
		let edit = live.edit(&next).unwrap();
		let lite::RangeEdit::Edit { retune, .. } = &edit else {
			panic!("lite-07 edits ranges");
		};
		assert!(retune.len() * 2 >= old.len(), "widen {widen}: most live ranges retuned");
		let size = widest(edit).encode_bytes(version).unwrap().len();
		assert!(size <= MAX_MESSAGE_SIZE, "widen {widen}: {size}");
	}
}

/// The range [`Budget::fit_after`] takes past a full budget still fits the message beside
/// the fields a SUBSCRIBE carries, however much of it those take.
#[test]
fn a_range_past_a_full_budget_fits_the_message() {
	let version = lite::Version::Lite07;
	let small = span(Position::group(0), Some(Position::group(1)));
	let probe = span(Position::group(u64::MAX - 2), Some(Position::group(u64::MAX - 1)));
	for fields in [0, MAX_MESSAGE_SIZE / 2, MAX_MESSAGE_SIZE - 100] {
		let budget = Budget::new(version, fields, 0, 1_000);
		let cost = |ranges: &[Range]| ranges.iter().map(|range| budget.cost(range).unwrap()).sum::<usize>();
		// As many as the budget holds.
		let spent = vec![small; budget.bytes / cost(&[small])];
		let taken = budget.fit_after(&spent, vec![probe]);
		assert_eq!(taken, [probe], "fields {fields}");
		assert!(
			fields + cost(&spent) + cost(&taken) <= MAX_MESSAGE_SIZE,
			"fields {fields}: overflows by {}",
			fields + cost(&spent) + cost(&taken) - MAX_MESSAGE_SIZE
		);
	}
}

#[test]
fn a_bounded_fill_costs_its_joined_anchor() {
	let mut groups = RangeSet::new();
	groups.insert(0..1);
	let bytes = total(budget(0), &[], &groups);
	let max = Some(Duration::from_secs(1));
	assert!(fit(Vec::new(), &groups, max, &RangeSet::new(), budget(bytes)).is_err());
}

/// Each kind of start collapses to the one range covering it once nothing else fits.
#[test]
fn collapses_ranges_with_no_gap_to_close() {
	let times: Vec<Range> = (0..200)
		.map(|back| Range {
			start: Some(Anchor::Time(1_000 - back)),
			end: Some(Anchor::Absolute(Position::group(1_000 + back))),
			..Range::OPEN
		})
		.collect();
	let (ranges, _) = fit(times.clone(), &RangeSet::new(), None, &RangeSet::new(), budget(100)).unwrap();
	assert_eq!(
		ranges,
		[Range {
			start: Some(Anchor::Time(801)),
			end: Some(Anchor::Absolute(Position::group(1_199))),
			..Range::OPEN
		}]
	);
	assert!(matches!(
		fit(times, &RangeSet::new(), None, &RangeSet::new(), budget(4)),
		Err(EncodeError::TooLarge)
	));
}

/// The narrowest gaps close first, so the fewest unwanted groups are asked for.
#[test]
fn closes_the_narrowest_gaps_first() {
	let groups = |runs: &[std::ops::Range<u64>]| runs.iter().cloned().collect::<RangeSet<u64>>();
	let fills = groups(&[0..1, 2..3, 100..101, 103..104, 1_000..1_001]);
	let fits = total(budget(0), &[], &groups(&[0..3, 100..104, 1_000..1_001]));
	let (_, got) = fit(Vec::new(), &fills, None, &RangeSet::new(), budget(fits)).unwrap();
	assert_eq!(got, groups(&[0..3, 100..104, 1_000..1_001]));
	// A gap the fills avoid closes last, however narrow.
	let mut avoid = RangeSet::new();
	avoid.insert(1..2);
	let (_, got) = fit(Vec::new(), &fills, None, &avoid, budget(fits)).unwrap();
	assert_eq!(got, groups(&[0..1, 2..104, 1_000..1_001]));
}
