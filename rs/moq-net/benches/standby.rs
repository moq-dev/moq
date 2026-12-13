//! A reader arriving on a track and leaving it, on a front with standbys on.
//!
//! `churn` opens one track on a front already reading `tracks` tracks, each watching one of
//! `alternates` alternate routes, then lets it go. A standby sync that looks at every track on
//! a track's own event shows a slope over the tracks; the alternates set how many routes each
//! sync ranks.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench standby`.

use std::fmt;

use moq_net::fuzz::Standbys;
use swole::bench;

/// Tracks the front already reads.
const TRACKS: [usize; 3] = [10, 100, 1000];

/// Alternate routes of the front's identity.
const ALTERNATES: [usize; 3] = [1, 4, 16];

/// One front, named `<alternates>alternates/<tracks>`.
#[derive(Clone, Copy)]
struct Case {
	tracks: usize,
	alternates: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}alternates/{}", self.alternates, self.tracks)
	}
}

fn cases() -> Vec<Case> {
	TRACKS
		.into_iter()
		.flat_map(|tracks| ALTERNATES.map(|alternates| Case { tracks, alternates }))
		.collect()
}

fn front(case: Case) -> Standbys {
	Standbys::new(case.tracks, case.alternates)
}

#[bench(args = cases(), setup = front, items = |_: Case| 1)]
fn churn(front: &mut Standbys) {
	front.churn()
}

fn main() {
	swole::main();
}
