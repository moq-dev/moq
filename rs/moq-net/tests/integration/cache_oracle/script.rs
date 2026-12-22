//! The random scripts: what a publisher does, who reads it, and what a relay loses.

use std::time::Duration;

use moq_net::track::Order;
use proptest::prelude::*;
use serde::{Deserialize, Serialize};

/// One case. Every selector in it is taken modulo what exists when its step runs, so proptest
/// can drop any step and leave a script that still runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Case {
	pub pace: Pace,
	/// Relays between the publisher and the furthest reader.
	pub relays: usize,
	/// One-way delay of every link.
	pub latency: Duration,
	/// The track's max age.
	pub max_age: Option<Duration>,
	/// What each warm relay's cache may hold, in bytes.
	pub capacity: Option<u64>,
	/// Whether the warm chain has two routes to the publisher, so one can drain.
	pub twin: bool,
	/// Whether the publisher looks for the old groups it is asked for, finding none.
	pub history: bool,
	pub steps: Vec<Step>,
}

/// How far apart steps run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pace {
	/// [`QUIET`] apart, longer than any exchange takes, so each step settles before the next.
	Quiet,
	/// This far apart, below or around a round trip, so steps race the network.
	Racing(Duration),
}

/// The gap between two quiet steps. Every quiet deadline is an odd number of seconds, so it
/// falls a second away from any step and no two answers can straddle one.
pub const QUIET: Duration = Duration::from_secs(2);

impl Pace {
	pub fn gap(self) -> Duration {
		match self {
			Self::Quiet => QUIET,
			Self::Racing(gap) => gap,
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Step {
	/// Append a group of `frames` frames of `size` bytes.
	Append {
		frames: usize,
		size: usize,
		end: End,
		hole: Hole,
	},
	/// Create a group in a hole an append left dropped.
	Insert { at: usize, end: End },
	/// Write another frame to an open group.
	Write { group: usize, size: usize },
	/// End an open group.
	End { group: usize, end: End },
	/// End the track.
	Finish,
	/// Lose the publisher without ending the track.
	Vanish,
	/// Start a read at relay `hop` of the chain.
	Read { hop: usize, read: Read },
	/// Change what a read asks for.
	Update { read: usize, tune: Tune },
	/// Drop a read.
	Cancel { read: usize },
	/// Empty a warm relay's cache.
	Evict { hop: usize },
	/// Drain the warm chain's preferred route to the publisher.
	Drain,
}

/// What an append declares about the starts between the group before it and its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hole {
	/// They will never exist.
	Skipped,
	/// They may still come.
	Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum End {
	/// Leave it open.
	Open,
	/// Whole, ending just past its last frame.
	Whole,
	/// Whole, reaching as far as the clock does.
	Reaching,
	/// Ended without saying where.
	Closed,
	/// Given up for now.
	Aborted,
	/// Retracted for good.
	Skipped,
}

/// A group's start, a time inside its span, or a time in the gap after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
	pub group: usize,
	pub past: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Read {
	Fetch {
		at: Point,
		priority: i8,
	},
	/// A bounded range, from the oldest group without a `start`.
	Range {
		start: Option<Point>,
		end: Point,
		tune: Tune,
	},
	/// A live tail, `behind` the live edge or from the oldest group, beside an unbounded
	/// history range when `history` says so.
	Live {
		behind: Option<Duration>,
		history: Option<Point>,
		tune: Tune,
	},
}

/// The preferences an update may change.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Tune {
	pub priority: i8,
	pub ascending: bool,
	/// A live join's max age.
	pub max_age: Option<Duration>,
	/// Whether an update also asks for everything from the oldest group.
	pub widen: bool,
}

impl Tune {
	pub fn order(self) -> Order {
		match self.ascending {
			true => Order::Ascending,
			false => Order::Descending,
		}
	}
}

fn point() -> impl Strategy<Value = Point> {
	(0usize..16, prop_oneof![4 => Just(0u64), 1 => Just(5), 1 => Just(700)])
		.prop_map(|(group, past)| Point { group, past })
}

/// A finite age of the pace: quiet ones expire between steps, racing ones within a few.
fn age(quiet: bool) -> BoxedStrategy<Duration> {
	match quiet {
		true => prop_oneof![Just(0u64), Just(1), Just(3), Just(5), Just(9)]
			.prop_map(Duration::from_secs)
			.boxed(),
		false => prop_oneof![Just(0u64), Just(40), Just(200), Just(1000)]
			.prop_map(Duration::from_millis)
			.boxed(),
	}
}

fn tune(quiet: bool) -> impl Strategy<Value = Tune> {
	(
		-2i8..3,
		any::<bool>(),
		proptest::option::of(age(quiet)),
		proptest::bool::weighted(0.2),
	)
		.prop_map(|(priority, ascending, max_age, widen)| Tune {
			priority,
			ascending,
			max_age,
			widen,
		})
}

fn read(quiet: bool) -> impl Strategy<Value = Read> {
	prop_oneof![
		4 => (point(), -2i8..3).prop_map(|(at, priority)| Read::Fetch { at, priority }),
		4 => (proptest::option::weighted(0.8, point()), point(), tune(quiet))
			.prop_map(|(start, end, tune)| Read::Range { start, end, tune }),
		4 => (
			prop_oneof![2 => Just(Some(Duration::ZERO)), 1 => age(quiet).prop_map(Some), 1 => Just(None)],
			proptest::option::weighted(0.2, point()),
			tune(quiet)
		)
			.prop_map(|(behind, history, tune)| Read::Live { behind, history, tune }),
	]
}

/// How a group ends when it does so cleanly.
fn ending() -> impl Strategy<Value = End> {
	prop_oneof![4 => Just(End::Whole), 3 => Just(End::Reaching), 2 => Just(End::Closed)]
}

fn step(quiet: bool) -> impl Strategy<Value = Step> {
	let size = move || match quiet {
		true => Just(16usize).boxed(),
		false => prop_oneof![Just(16usize), Just(4_000), Just(40_000)].boxed(),
	};
	let opening = prop_oneof![4 => ending(), 2 => Just(End::Open)];
	let hole = prop_oneof![2 => Just(Hole::Skipped), 1 => Just(Hole::Dropped)];
	prop_oneof![
		10 => (1usize..4, size(), opening, hole)
			.prop_map(|(frames, size, end, hole)| Step::Append { frames, size, end, hole }),
		1 => (0usize..16, ending()).prop_map(|(at, end)| Step::Insert { at, end }),
		3 => (0usize..4, size()).prop_map(|(group, size)| Step::Write { group, size }),
		2 => (0usize..4, prop_oneof![6 => ending(), 1 => Just(End::Aborted), 1 => Just(End::Skipped)])
			.prop_map(|(group, end)| Step::End { group, end }),
		1 => Just(Step::Finish),
		// A warm relay outlives its publisher with what it holds, which no cold one can match.
		1 => Just(if quiet { Step::Drain } else { Step::Vanish }),
		12 => (0usize..3, read(quiet)).prop_map(|(hop, read)| Step::Read { hop, read }),
		2 => (0usize..16, tune(quiet)).prop_map(|(read, tune)| Step::Update { read, tune }),
		1 => (0usize..16).prop_map(|read| Step::Cancel { read }),
		1 => (0usize..3).prop_map(|hop| Step::Evict { hop }),
		1 => Just(Step::Drain),
	]
}

/// Cases whose every step settles before the next, for the oracles that compare answers.
pub fn quiet(max_age: impl Strategy<Value = Option<Duration>>) -> impl Strategy<Value = Case> {
	(
		(1usize..4, 0u64..11, max_age, any::<bool>(), any::<bool>()),
		proptest::collection::vec(step(true), 4..20),
	)
		.prop_map(|((relays, latency, max_age, twin, history), steps)| Case {
			pace: Pace::Quiet,
			relays,
			latency: Duration::from_millis(latency),
			max_age,
			capacity: None,
			twin,
			history,
			steps,
		})
}

/// Cases whose steps race the network under deadlines and cache pressure.
pub fn racing() -> impl Strategy<Value = Case> {
	(
		(
			1usize..4,
			0u64..31,
			proptest::option::weighted(0.6, age(false)),
			any::<bool>(),
			any::<bool>(),
			// Two groups can't share a timestamp.
			1u64..60,
			proptest::option::of(prop_oneof![Just(0u64), Just(20_000), Just(200_000)]),
		),
		proptest::collection::vec(step(false), 6..32),
	)
		.prop_map(
			|((relays, latency, max_age, twin, history, gap, capacity), steps)| Case {
				pace: Pace::Racing(Duration::from_millis(gap)),
				relays,
				latency: Duration::from_millis(latency),
				max_age,
				capacity,
				twin,
				history,
				steps,
			},
		)
}

/// The max ages a quiet case may publish under.
pub fn finite() -> impl Strategy<Value = Option<Duration>> {
	age(true).prop_map(Some)
}
