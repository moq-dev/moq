//! What the other identities stacked at a path cost a judge of the identity winning it, on an
//! origin with standbys on.
//!
//! `churn`: one more identity announcing at the path and leaving it, the judge looking again after
//! each, as on every change there. The judge keeps its rival in turn while that one's route stands,
//! so the cost should not grow with the identities stacked there.
//!
//! `pass`: a pass beginning, one walk of the path's ranking for every identity that takes a turn
//! in it. Taken only once a pass ends, at most once a budget per identity, so it grows with them.
//!
//! `verdicts`: a route announcing and leaving at a path no verdict holds at, while many other paths
//! hold one. A verdict binds the routes at its own path, so the cost should not grow with them.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench rivals`.

use moq_net::fuzz::{Rivals, Verdicts};
use swole::bench;

/// Other identities announced at the path.
const IDENTITIES: [usize; 3] = [100, 1_000, 10_000];

fn path(identities: usize) -> Rivals {
	Rivals::new(identities)
}

#[bench(args = IDENTITIES, setup = path, items = |_: usize| 1)]
fn churn(path: &mut Rivals) {
	path.churn()
}

#[bench(args = IDENTITIES, setup = path, items = |_: usize| 1)]
fn pass(path: &mut Rivals) -> usize {
	path.pass()
}

/// Paths holding a verdict.
const VERDICTS: [usize; 3] = [100, 1_000, 10_000];

fn held(verdicts: usize) -> Verdicts {
	Verdicts::new(verdicts)
}

#[bench(args = VERDICTS, setup = held, items = |_: usize| 1)]
fn verdicts(held: &mut Verdicts) {
	held.churn()
}

fn main() {
	swole::main();
}
