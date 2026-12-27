use super::*;

/// Two steps in either order, the obligation met once both ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Both {
	Left,
	Right,
}

impl Scenario for Both {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		enabled.extend(
			[Self::Left, Self::Right]
				.into_iter()
				.filter(|step| !trace.contains(step)),
		);
		trace.len() == 2
	}
}

#[test]
fn every_schedule_completes() {
	Both::check(&[Both::Left, Both::Right], &[&[Both::Right, Both::Left]]);
	let stats = explore::<Both>().unwrap().stats;
	// The empty schedule, two of one step, and two of both, where alone it stops.
	assert_eq!((stats.distinct, stats.quiet), (5, 2));
}

#[test]
#[should_panic(expected = "cannot take Left after [Left]")]
fn a_witness_takes_only_enabled_steps() {
	Both::check(&[Both::Left, Both::Left], &[]);
}

/// Parks for good after one of its two first steps, its obligation unmet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stalls {
	Wake,
	Lose,
}

impl Scenario for Stalls {
	fn replay(trace: &[Self], enabled: &mut Vec<Self>) -> bool {
		if trace.is_empty() {
			enabled.extend([Self::Wake, Self::Lose]);
		}
		trace == [Self::Wake]
	}
}

#[test]
fn a_stalled_schedule_fails() {
	let err = explore::<Stalls>().unwrap_err();
	let violation = err.violation().expect("a broken rule");
	assert_eq!(
		(violation.rule, &violation.trace()[..]),
		("Completes", &[Stalls::Lose][..])
	);
}

#[test]
#[should_panic(expected = "Completes")]
fn a_stalled_schedule_fails_its_check() {
	Stalls::check(&[Stalls::Wake], &[]);
}

/// Always has another step, its obligation met or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spins;

impl Scenario for Spins {
	fn replay(_: &[Self], enabled: &mut Vec<Self>) -> bool {
		enabled.push(Self);
		true
	}
}

#[test]
fn an_unbounded_schedule_fails() {
	let klaw::Error::Exceeded(exceeded) = explore::<Spins>().unwrap_err() else {
		panic!("expected an exceeded depth");
	};
	assert_eq!(exceeded.trace.len(), Spins::MAX_DEPTH + 1);
}
