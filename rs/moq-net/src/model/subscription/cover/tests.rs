use super::*;
use rangemap::RangeInclusiveSet;

/// A small deterministic generator, so a failure replays.
fn generator() -> impl FnMut(u64) -> u64 {
	let mut x = 0x9e37_79b9_7f4a_7c15_u64;
	move |bound| {
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		x % bound
	}
}

fn random_run(next: &mut impl FnMut(u64) -> u64, span: u64) -> RangeInclusive<u64> {
	let start = match next(16) {
		0 => 0,
		_ => next(span),
	};
	// Now and then a run reaching the last key.
	let end = match next(8) {
		0 => u64::MAX,
		_ => start + next(4),
	};
	start..=end
}

/// The points a cover is probed at: each bound of every run, either side of it.
fn points(runs: &[RangeInclusive<u64>]) -> Vec<u64> {
	let mut points: Vec<u64> = runs
		.iter()
		.flat_map(|run| [*run.start(), *run.end()])
		.flat_map(|point| [point.saturating_sub(1), point, point.saturating_add(1)])
		.chain([0, u64::MAX])
		.collect();
	points.sort_unstable();
	points.dedup();
	points
}

/// A cover answers every query as the set of the runs it holds would, through any
/// sequence of adds and removes, and a copy taken before an edit is left as it was.
#[test]
fn a_cover_matches_the_union_of_its_runs() {
	let mut next = generator();
	for round in 0..400 {
		let mut cover = Cover::default();
		let mut held: Vec<RangeInclusive<u64>> = Vec::new();
		for step in 0..24 {
			let before = (cover.clone(), held.clone());
			if held.is_empty() || next(3) != 0 {
				let run = random_run(&mut next, 40);
				cover.add(run.clone(), 1);
				held.push(run);
			} else {
				let run = held.swap_remove(next(held.len() as u64) as usize);
				cover.add(run, -1);
			}
			let union: RangeInclusiveSet<u64> = held.iter().cloned().collect();
			let context = || format!("round {round} step {step}: {held:?}");
			assert!(cover.runs(0).eq(union.iter().cloned()), "{}", context());
			assert_eq!(cover.is_empty(), held.is_empty(), "{}", context());
			let all = points(&union.iter().cloned().collect::<Vec<_>>());
			assert_eq!(
				cover.lowest(),
				union.iter().next().map(|run| *run.start()),
				"{}",
				context()
			);
			assert_eq!(
				cover.highest(),
				union.iter().next_back().map(|run| *run.end()),
				"{}",
				context()
			);
			assert_eq!(
				cover.open_from(),
				union
					.iter()
					.next_back()
					.filter(|run| *run.end() == u64::MAX)
					.map(|run| *run.start()),
				"{}",
				context()
			);
			for &lo in &all {
				assert_eq!(cover.contains(lo), union.contains(&lo), "{} at {lo}", context());
				let from = union
					.overlapping(lo..=u64::MAX)
					.map(|run| (*run.start()).max(lo)..=*run.end());
				assert!(cover.runs(lo).eq(from), "{} runs from {lo}", context());
				for &hi in all.iter().filter(|hi| **hi >= lo) {
					let first = union
						.overlapping(lo..=hi)
						.next()
						.map(|run| (*run.start()).max(lo)..=*run.end());
					assert_eq!(cover.first(lo, hi), first, "{} first in {lo}..={hi}", context());
				}
			}
			// The copy before the edit still answers as it did.
			let (old, old_held) = before;
			let old_union: RangeInclusiveSet<u64> = old_held.iter().cloned().collect();
			assert!(old.runs(0).eq(old_union.iter().cloned()), "{}", context());
			// What moved covers every key whose coverage changed, and what was gained is
			// exactly the keys newly covered.
			let moved: RangeInclusiveSet<u64> = cover.moved(&old).into_iter().collect();
			let gained: RangeInclusiveSet<u64> = cover.gained(&old, 0, u64::MAX).into_iter().collect();
			for &key in &all {
				let (now, then) = (union.contains(&key), old_union.contains(&key));
				assert!(now == then || moved.contains(&key), "{} moved at {key}", context());
				assert_eq!(gained.contains(&key), now && !then, "{} gained at {key}", context());
			}
		}
	}
}

/// An edit to a large cover moves exactly the span it touched, and undoing it moves nothing.
#[test]
fn an_edit_moves_only_what_it_touched() {
	let mut cover = Cover::new((0..10_000u64).map(|key| 4 * key..=4 * key + 1));
	let old = cover.clone();
	cover.add(20_001..=20_002, 1);
	assert_eq!(cover.moved(&old), vec![20_001..=20_002]);
	assert_eq!(cover.gained(&old, 0, u64::MAX), vec![20_002..=20_002]);
	cover.add(20_001..=20_002, -1);
	assert!(cover.moved(&old).is_empty());
}

/// A run minus a cover is the parts of it the cover doesn't hold.
#[test]
fn a_run_minus_a_cover_is_its_gaps() {
	let mut next = generator();
	for _ in 0..2000 {
		let runs: Vec<_> = (0..next(7)).map(|_| random_run(&mut next, 40)).collect();
		let cover = Cover::new(runs.clone());
		let start = next(40);
		let run = start..=start + next(10);
		let expected: Vec<u64> = run.clone().filter(|key| !cover.contains(*key)).collect();
		let found: Vec<u64> = minus(run.clone(), &cover).into_iter().flatten().collect();
		assert_eq!(found, expected, "{run:?} minus {runs:?}");
	}
	let whole = Cover::new(std::iter::once(0..=u64::MAX));
	assert!(minus(0..=u64::MAX, &whole).is_empty());
	let low = Cover::new(std::iter::once(0..=9));
	assert_eq!(minus(5..=u64::MAX, &low), vec![10..=u64::MAX]);
}
