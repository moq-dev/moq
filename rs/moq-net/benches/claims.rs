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
//! lite-06 session's is, which presents them all at its root; `rooted_covered` adds one claim
//! at a prefix covering that path, which the rooted cursor ranks them against too.
//!
//! `request`: one ANNOUNCE_REQUEST removing the oldest prefix and adding a fresh one, over
//! the prefixes the peer holds, up to the most that fit the one message the set must.
//!
//! `reader` resolves the stacked path once, through a viewer's split horizon. `serves` asks
//! whether one of the stacked claims serves a path a lite-07 peer may ask for, as an answer does
//! for each claim it tells: it should not grow with how many share the path. `limit` narrows
//! and restores our scope while keeping all stacked claims. `nested` changes the cost of one claim
//! on an origin limited to exact paths, filed at each of the paths beneath it, which keeps it
//! filed at each: the cost should grow with the paths no faster than telling each of the change. `grant` adds and removes a peer
//! grant region beside the one holding every interest, each asked of the peer. Both pairs start
//! with the computed permit, after the session combines tokens.
//!
//! `revoke` revokes and restores the grant of a region holding claims, as the publisher answers a
//! peer reading the root: each claim ends and starts once per change, so the cost should grow with
//! them. `narrow` moves the grant from that region to the one beneath it holding every claim, and
//! back: the peer is sent nothing, and the publisher reshapes its read in place, so the cost should
//! not grow with them.
//!
//! `regions` adds and drops one region of a root reader's grant beside the one region each of
//! its tokens grants, all beneath one mount that a single key reads: only that region moves, so
//! the cost should not grow with the others. `pending` drops and restores the grant of a region
//! while the peer's edit adding the prefixes it holds is still in flight, then removes them: the
//! cost should grow with them no faster than the edits do.
//!
//! `token` re-grants one of the session's tokens, each granted its own region, with a region
//! another token already covers added or dropped, so the union stays put; `token_moving` adds
//! and drops one no token covers, so the union moves each time.
//!
//! `listing` connects viewers that each list every broadcast of one origin, swept over both. It
//! returns them, so swole's `retained_bytes` per item is the steady-state heap one viewer holds
//! for one broadcast, which should not grow along either axis.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench claims`.

use std::fmt;

use moq_net::fuzz::{ClaimBench, ClaimShape, GrantBench, RequestBench, TokenBench};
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
	[
		("shared", ClaimShape::Shared),
		("distinct", ClaimShape::Distinct),
		("rooted", ClaimShape::Rooted),
		("rooted_covered", ClaimShape::RootedCovered),
	]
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

fn stacked(count: usize) -> ClaimBench {
	ClaimBench::new(count, ClaimShape::Shared, BYTES[0])
}

#[bench(args = CLAIMS, setup = stacked)]
fn reader(bench: &mut ClaimBench) {
	std::hint::black_box(bench.reader());
}

#[bench(args = CLAIMS, setup = stacked)]
fn serves(bench: &mut ClaimBench) {
	std::hint::black_box(bench.serves());
}

#[bench(args = CLAIMS, setup = stacked, items = |_: usize| 2)]
fn limit(bench: &mut ClaimBench) {
	bench.limit();
}

/// Exact paths beneath one claim, each a filing of it.
#[bench(args = CLAIMS, setup = ClaimBench::nested, items = |paths: usize| paths)]
fn nested(bench: &mut ClaimBench) {
	bench.reprice();
}

/// Interests the session asks the peer for, each a prefix of its own: up to about the most that
/// fit one message.
const INTERESTS: [usize; 3] = [100, 1_000, 8_000];

#[bench(args = INTERESTS, setup = ClaimBench::interests, items = |_: usize| 2)]
fn grant(bench: &mut ClaimBench) {
	bench.grant();
}

/// Tokens the session presents, each granted its own region.
const TOKENS: [usize; 3] = [100, 1_000, 10_000];

#[bench(args = TOKENS, setup = TokenBench::covered)]
fn token(bench: &mut TokenBench) {
	bench.regrant();
}

#[bench(args = TOKENS, setup = TokenBench::moving)]
fn token_moving(bench: &mut TokenBench) {
	bench.regrant();
}

fn spread(tokens: usize) -> Box<dyn FnMut()> {
	Box::new(GrantBench::regions(tokens))
}

#[bench(args = TOKENS, setup = spread)]
fn regions(bench: &mut Box<dyn FnMut()>) {
	bench();
}

fn in_flight(prefixes: usize) -> Box<dyn FnMut()> {
	Box::new(GrantBench::pending(prefixes))
}

#[bench(args = PREFIXES, setup = in_flight, items = |prefixes: usize| 2 * prefixes)]
fn pending(bench: &mut Box<dyn FnMut()>) {
	bench();
}

fn attached(tokens: usize) -> Box<dyn FnMut()> {
	Box::new(ClaimBench::consumers(tokens, false))
}

/// One AUTH_OK moving a region the publisher and subscriber both read.
#[bench(args = TOKENS, setup = attached)]
fn consumers(bench: &mut Box<dyn FnMut()>) {
	bench();
}

fn discovering(tokens: usize) -> Box<dyn FnMut()> {
	Box::new(ClaimBench::consumers(tokens, true))
}

/// The same grant change while a root reader asks for every permitted region.
#[bench(args = INTERESTS, setup = discovering)]
fn discovery(bench: &mut Box<dyn FnMut()>) {
	bench();
}

/// One revocation and one restoration, each ending or starting every claim.
#[bench(args = CLAIMS, setup = GrantBench::new, items = |claims: usize| 2 * claims)]
fn revoke(bench: &mut GrantBench) {
	bench.revoke();
}

#[bench(args = CLAIMS, setup = GrantBench::new, items = |_: usize| 2)]
fn narrow(bench: &mut GrantBench) {
	bench.narrow();
}

/// Peers of one origin.
const SESSIONS: [usize; 3] = [1, 10, 100];

fn limited_by_sessions(sessions: usize) -> Box<dyn FnMut()> {
	Box::new(GrantBench::limited(sessions, 100))
}

/// One change to a route limited to exact paths, moving two claims of each peer.
#[bench(args = SESSIONS, setup = limited_by_sessions, items = |sessions: usize| 2 * sessions)]
fn limited_sessions(bench: &mut Box<dyn FnMut()>) {
	bench();
}

fn limited_by_claims(claims: usize) -> Box<dyn FnMut()> {
	Box::new(GrantBench::limited(1, claims))
}

/// The same change for one peer, over the unrelated claims it was told.
#[bench(args = CLAIMS, setup = limited_by_claims, items = |_: usize| 2)]
fn limited_claims(bench: &mut Box<dyn FnMut()>) {
	bench();
}

/// Viewers of one origin, and the broadcasts each lists, named `<viewers>v_<broadcasts>b`.
#[derive(Clone, Copy)]
struct Listing {
	viewers: usize,
	broadcasts: usize,
}

impl fmt::Display for Listing {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}v_{}b", self.viewers, self.broadcasts)
	}
}

/// Each axis swept alone, over the middle of the other: the full product costs its largest case many
/// times over, and says no more of either slope.
fn listings() -> Vec<Listing> {
	[(1, 100), (10, 100), (100, 100), (10, 10), (10, 1_000)]
		.into_iter()
		.map(|(viewers, broadcasts)| Listing { viewers, broadcasts })
		.collect()
}

fn unlisted(case: Listing) -> Box<dyn FnOnce() -> Vec<GrantBench>> {
	Box::new(GrantBench::listing(case.viewers, case.broadcasts))
}

/// Every viewer connects and is sent every broadcast. Returns the viewers, so tearing them down
/// stays unmeasured and `retained_bytes` is what they hold.
#[bench(args = listings(), setup = unlisted, items = |case: Listing| case.viewers * case.broadcasts)]
fn listing(connect: Box<dyn FnOnce() -> Vec<GrantBench>>) -> Vec<GrantBench> {
	connect()
}

fn main() {
	swole::main();
}
