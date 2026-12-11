//! What a lite-07 peer's announce messages cost the node it talks to, swept over the state
//! its session already holds, which should not move them up to the announce cap.
//!
//! `claims`: one ANNOUNCE_END and ANNOUNCE_START, over the claims the session holds and the
//! bytes of each claim's path.
//! Each iteration ends the peer's oldest claim and starts a fresh one, served into an
//! origin with one announce cursor, as a relay always has. A peer may stack its claims at
//! one path with fresh identities (`shared`) or spread them (`distinct`); either way the
//! cost of a message should not grow with the claims held, up to `Limits::announces`.
//! `rooted` reads the stacked claims through a second cursor rooted at their path, as a
//! lite-06 session's is, which presents them all at its root; `rooted_below` adds one claim
//! above that path, which the rooted cursor ranks them against too.
//!
//! `request`: one ANNOUNCE_REQUEST removing the oldest prefix and adding a fresh one, over
//! the prefixes the peer holds, up to the most that fit the one message the set must.
//!
//! Run with `cargo bench -p moq-net --features fuzz --bench claims`.

use std::fmt;

use moq_net::fuzz::{ClaimBench, ClaimShape, RequestBench};
use swole::bench;

/// Claims the session holds.
const CLAIMS: [usize; 3] = [100, 1_000, 10_000];

/// Bytes of each claim's path: short, and the most a path may hold.
const BYTES: [usize; 2] = [16, 4_096];

/// Claims held while sweeping the path bytes.
const HELD: usize = 1_000;

/// A claim layout, the claims held, and the bytes of each claim's path, named
/// `<shape>/<claims>` over the claims held or `<shape>_bytes/<bytes>` over the path bytes.
#[derive(Clone, Copy)]
struct Held {
	name: &'static str,
	shape: ClaimShape,
	claims: usize,
	bytes: usize,
	sweep: Sweep,
}

/// What a case's name sweeps over.
#[derive(Clone, Copy)]
enum Sweep {
	Claims,
	Bytes,
}

impl fmt::Display for Held {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self.sweep {
			Sweep::Claims => write!(f, "{}/{}", self.name, self.claims),
			Sweep::Bytes => write!(f, "{}_bytes/{}", self.name, self.bytes),
		}
	}
}

fn held() -> Vec<Held> {
	[("shared", ClaimShape::Shared), ("distinct", ClaimShape::Distinct)]
		.into_iter()
		.flat_map(|(name, shape)| {
			let claims = CLAIMS.map(|claims| Held {
				name,
				shape,
				claims,
				bytes: BYTES[0],
				sweep: Sweep::Claims,
			});
			let bytes = BYTES.map(|bytes| Held {
				name,
				shape,
				claims: HELD,
				bytes,
				sweep: Sweep::Bytes,
			});
			claims.into_iter().chain(bytes)
		})
		.chain(
			[
				("rooted", ClaimShape::Rooted),
				("rooted_below", ClaimShape::RootedBelow),
			]
			.into_iter()
			.flat_map(|(name, shape)| {
				CLAIMS.map(|claims| Held {
					name,
					shape,
					claims,
					bytes: BYTES[0],
					sweep: Sweep::Claims,
				})
			}),
		)
		.collect()
}

fn claim_bench(held: Held) -> ClaimBench {
	ClaimBench::new(held.claims, held.shape, held.bytes)
}

/// One END and one START.
#[bench(args = held(), setup = claim_bench, items = |_: Held| 2)]
fn claims(bench: &mut ClaimBench) {
	bench.churn();
}

/// Prefixes the peer holds: up to about the most that fit one message.
const PREFIXES: [usize; 3] = [100, 1_000, 10_000];

#[bench(args = PREFIXES, setup = RequestBench::new)]
fn request(bench: &mut RequestBench) {
	bench.churn();
}

fn main() {
	swole::main();
}
