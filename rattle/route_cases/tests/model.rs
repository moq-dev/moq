//! Every short history of what matters most, which `klaw` runs through the translation of `route_node` and `health_monitor`.
//!
//! Each history ends with all sessions caught up and every timer run out, and then every relay reaches what any relay serves,
//! nobody holds what it may not see, and nothing is left. So whatever a history does, the relays recover from it.

// `translated.rs` has cases that are short enough for Miri.
#![cfg(not(miri))]

use klaw::{Disabled, History, ReplayCx};

/// One step of a script: what it does, and to whom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Step(&'static str, &'static [u8]);

/// All that can follow a script that sets the world up.
struct Model {
	setup: &'static [&'static [u8]],
	steps: &'static [Step],
	faults: fn(&[u8]) -> u64,
}

impl History for Model {
	type Event = Step;
	type Observation = u64;

	fn events(&self, _: &[Step], _: &u64, out: &mut Vec<Step>) {
		out.extend(self.steps);
	}

	fn replay(&self, history: &[Step], _: &mut ReplayCx) -> Result<u64, Disabled> {
		let mut script = self.setup.concat();
		for step in history {
			script.extend(step.1);
		}
		Ok((self.faults)(&script))
	}

	fn invariant(&self, faults: &u64) -> Result<(), &'static str> {
		if *faults == 0 { Ok(()) } else { Err("a fault") }
	}
}

/// Every history of up to four steps, or three in a debug build, which is much slower.
fn check(model: Model) {
	let depth = if cfg!(debug_assertions) { 3 } else { 4 };
	let count = model.steps.len();
	let faults = model.faults;
	let setup = model.setup.concat();
	let report = klaw::history(model).up_to(depth).parallel().check();
	match report {
		Ok(report) => assert!(report.stats.distinct > count, "only {:?}", report.stats),
		Err(error) => {
			let trace = error.violation().map(|it| it.trace().clone()).unwrap_or_default();
			let script = [setup, trace.iter().flat_map(|it| it.1.to_vec()).collect()].concat();
			panic!("{error}\n{trace:?}\nfaults {} of {script:02x?}", faults(&script));
		}
	}
}

// A step is an operation of `World::step` and its argument. Relay N is `N * 4` in that, beside what else it says.

/// Three relays in a ring, all links at the same cost.
const RING: &[&[u8]] = &[&[4, 0], &[4, 4], &[4, 8], &[17, 7]];

/// Routes that appear, move, and end while links drain and drop: no request goes back to who sent it or around the ring.
#[test]
fn a_ring_recovers() {
	let steps = &[
		Step("publish at the first relay", &[0, 0]),
		Step("publish at the third relay", &[0, 8]),
		Step("end the first relay's route", &[3, 0]),
		Step("lose the first link", &[5, 0]),
		Step("drain the second link", &[18, 4]),
		Step("leave the third link", &[18, 10]),
		Step("carry a message each", &[17, 0]),
		Step("ask the second relay", &[12, 4]),
		Step("a second passes", &[16, 39]),
	];
	check(Model {
		setup: RING,
		steps,
		faults: route_cases::route_faults,
	});
}

/// Two relays, a route of the first one, and a client of the other whose scopes change.
const GRANTED: &[&[u8]] = &[&[4, 0], &[0, 0], &[8, 5], &[17, 7]];

/// A scope that narrows takes back what it allowed at once, and a revoked one never gives anything again.
#[test]
fn grants_hold() {
	let steps = &[
		Step("permit the outer scope", &[14, 16]),
		Step("permit the inner scope", &[14, 4]),
		Step("narrow the outer scope", &[30, 52]),
		Step("empty the inner scope", &[10, 88]),
		Step("widen the outer scope", &[30, 4]),
		Step("widen the inner scope", &[10, 4]),
		Step("revoke the inner scope", &[11, 4]),
		Step("revoke the outer scope", &[11, 5]),
		Step("the client publishes", &[6, 1]),
		Step("carry a message each", &[17, 0]),
	];
	check(Model {
		setup: GRANTED,
		steps,
		faults: route_cases::route_faults,
	});
}

/// Two ways to one route.
const FORKED: &[&[u8]] = &[&[4, 0], &[4, 4], &[4, 8], &[0, 0], &[17, 7], &[17, 7]];

/// Whoever waits for news of a route is told of all that changes what was decided: penalties, refusals, and their ends too.
#[test]
fn tickets_are_woken() {
	let steps = &[
		Step("ask the third relay", &[12, 8]),
		Step("ask it for a peer", &[32, 8]),
		Step("avoid its way", &[15, 8]),
		Step("its way refuses", &[35, 8]),
		Step("forgive its way", &[55, 8]),
		Step("retry", &[19, 8]),
		Step("half a second passes", &[16, 19]),
		Step("lose a link", &[5, 2]),
		Step("end the route", &[3, 0]),
		Step("carry a message each", &[17, 0]),
	];
	check(Model {
		setup: FORKED,
		steps,
		faults: route_cases::route_faults,
	});
}

/// A publisher whose scope covers its claim `a/b` and not always what is below, and a viewer that asks for `a/b/.c` only.
const PARTIAL: &[&[u8]] = &[&[8, 10], &[8, 8], &[7, 22], &[17, 7], &[6, 1], &[17, 7]];

/// A viewer is told of the part of a claim that it asks for only while someone may serve that part, and requests go to
/// nobody else.
#[test]
fn a_claim_covers_what_its_publisher_may_serve() {
	let steps = &[
		Step("the publisher may not serve below", &[10, 68]),
		Step("it may serve all", &[10, 8]),
		Step("it ends its claim, or makes it again", &[6, 1]),
		Step("it loses its claim, or makes it again", &[6, 5]),
		Step("the relay serves the claim too", &[0, 9]),
		Step("the relay ends its own route", &[3, 8]),
		Step("the relay hides a route below", &[20, 10]),
		Step("the viewer asks", &[52, 10]),
		Step("the publisher leaves", &[9, 0]),
		Step("carry a message each", &[17, 0]),
	];
	check(Model {
		setup: PARTIAL,
		steps,
		faults: route_cases::route_faults,
	});
}

/// Two clients that both serve `a/b`. The first is closer, and may not serve what is hidden below. A third asks for that.
const SHARED: &[&[u8]] = &[&[0, 23, 3], &[0, 8, 3], &[0, 13, 1], &[17, 18, 1], &[17, 16, 1]];

/// Whether someone may serve the part of a claim that a client asks for doesn't hang on who serves the claim itself.
#[test]
fn a_claim_covers_what_either_publisher_may_serve() {
	let steps = &[
		Step("the first ends its claim", &[17, 0, 1]),
		Step("the first claims it", &[17, 18, 1]),
		Step("the second ends its claim", &[17, 1, 1]),
		Step("the second claims it", &[17, 16, 1]),
		Step("the first serves nothing but `a/b`", &[20, 1, 3]),
		Step("the second refuses what is below", &[23, 1, 6]),
		Step("the second refuses the claim", &[23, 1, 5]),
		Step("the first refuses the claim", &[23, 0, 5]),
		Step("the second leaves", &[2, 1, 0]),
		Step("a fifth of a second passes", &[21, 0, 19]),
	];
	check(Model {
		setup: SHARED,
		steps,
		faults: route_cases::near_faults,
	});
}

/// A publisher that joins while its scope doesn't cover what it claims.
const EARLY: &[&[u8]] = &[&[10, 68], &[8, 10], &[8, 8], &[17, 7]];

/// What a publisher claimed while it might not counts once it may, and ends as any claim does.
#[test]
fn a_claim_waits_for_its_grant() {
	let steps = &[
		Step("it claims, or ends that", &[6, 0]),
		Step("it claims, or loses that", &[6, 4]),
		Step("it may serve that", &[10, 8]),
		Step("it may not", &[10, 68]),
		Step("the relay asks", &[12, 8]),
		Step("the viewer asks", &[52, 8]),
		Step("a second passes", &[16, 39]),
		Step("the publisher leaves", &[9, 0]),
		Step("carry a message each", &[17, 0]),
	];
	check(Model {
		setup: EARLY,
		steps,
		faults: route_cases::route_faults,
	});
}

/// A publisher that serves `a`, which is all that its scope covers.
const LIVE: &[&[u8]] = &[&[10, 32], &[8, 10], &[8, 8], &[17, 7], &[6, 0], &[17, 7]];

/// What a publisher serves stays while its scope widens, though the publisher takes a while to hear of that.
#[test]
fn a_wider_grant_takes_nothing() {
	let steps = &[
		Step("it may serve all", &[10, 8]),
		Step("it may serve `a` only", &[10, 32]),
		Step("it may serve `a/b` only", &[10, 56]),
		Step("it claims `a/b` too, or ends that", &[6, 1]),
		Step("it claims `d` too, or ends that", &[6, 3]),
		Step("the relay asks", &[12, 8]),
		Step("half a second passes", &[16, 19]),
		Step("a second passes", &[16, 39]),
		Step("carry a message each", &[17, 0]),
	];
	check(Model {
		setup: LIVE,
		steps,
		faults: route_cases::route_faults,
	});
}

/// A relay that serves `a`, beside one that serves `a/b`.
const NESTED: &[&[u8]] = &[&[4, 0], &[0, 0], &[0, 5], &[17, 7], &[17, 7]];

/// A broadcast that was lost isn't said to have ended because a broader route did so before.
#[test]
fn a_loss_is_no_end() {
	let steps = &[
		Step("end the broad route", &[3, 0]),
		Step("publish a broad one", &[0, 0]),
		Step("withdraw it", &[2, 24]),
		Step("end the narrow route", &[3, 4]),
		Step("ask for the narrow one", &[12, 1]),
		Step("lose the link", &[5, 0]),
		Step("connect again", &[4, 0]),
		Step("a second passes", &[16, 39]),
		Step("carry all", &[17, 7, 17, 7]),
	];
	check(Model {
		setup: NESTED,
		steps,
		faults: route_cases::route_faults,
	});
}

/// One relay's own routes under a scope that shows no hidden path and ones that cover a single path, which its holder may
/// let go of the names of. A request waits only for a route that would serve it once announced, and a route keeps the number
/// of its broadcast.
#[test]
fn own_routes_keep_to_their_scopes() {
	// A route is published by its scope, 4 times its path, and 128 if it starts hidden.
	let steps = &[
		Step("announce `a`, but nothing hidden", &[0, 1]),
		Step("publish that, unannounced", &[0, 129]),
		Step("announce `a` alone", &[0, 2]),
		Step("announce `a/b` alone", &[0, 7]),
		Step("publish `a/.c`, unannounced", &[0, 144]),
		Step("withdraw the first route", &[3, 1]),
		Step("announce the first route", &[3, 0]),
		Step("end the first route", &[4, 0]),
		Step("name `a`", &[6, 0]),
		Step("name `d`", &[6, 3]),
		Step("let go of a name", &[7, 0]),
	];
	check(Model {
		setup: &[],
		steps,
		faults: route_cases::own_faults,
	});
}

// A step below is an operation of `Mesh::step` in `mesh.rt` and its argument. A link is one of 6 pairs of relays, and 18 more
// if both ends can be told that a claim has no way.

/// What can happen to four relays of which the first serves a broadcast, beside what is special about how they are linked.
const LOSSES: &[Step] = &[
	Step("the second relay's way refuses", &[6, 1]),
	Step("the third relay's way refuses", &[6, 2]),
	Step("the fourth relay's way refuses", &[6, 3]),
	Step("the second relay avoids its way", &[8, 1]),
	Step("the third relay avoids its way", &[8, 2]),
	Step("the fourth relay avoids its way", &[8, 3]),
	Step("the second relay avoids its way to what is below", &[8, 5]),
	Step("the third relay's way refuses what is below", &[6, 6]),
	Step("the fourth relay avoids its way to what is below", &[8, 7]),
	Step("the first relay ends its route", &[1, 0]),
	Step("the fourth has a later run, without a way", &[0, 15]),
	Step("that run gets a way", &[0, 7]),
	Step("the first two lose their link", &[5, 0]),
	Step("the first drains its link to the second", &[9, 0]),
	Step("carry a message each", &[10, 0]),
	Step("carry all, and follow every request", &[14, 0]),
	Step("the refusals run out", &[13, 99]),
];

fn loses(setup: &'static [&'static [u8]]) {
	check(Model {
		setup,
		steps: LOSSES,
		faults: route_cases::mesh_faults,
	});
}

/// Three relays in a ring, and one behind the third.
#[test]
fn a_ring_fails_over() {
	loses(&[&[2, 18], &[2, 19], &[2, 22], &[2, 20], &[0, 0], &[14, 0]]);
}

/// Two ways to one relay.
#[test]
fn a_diamond_fails_over() {
	loses(&[&[2, 18], &[2, 22], &[2, 20], &[2, 23], &[0, 0], &[14, 0]]);
}

/// Four relays that each have a link to every other. Three that lose their way never count on each other's in a circle.
#[test]
fn a_full_mesh_fails_over() {
	loses(&[&[2, 18], &[2, 19], &[2, 20], &[2, 21], &[2, 22], &[2, 23], &[0, 0], &[14, 0]]);
}

/// A diamond with one side of the release before, or a version that never says that a claim has no way.
#[test]
fn a_mixed_diamond_fails_over() {
	loses(&[&[2, 0], &[2, 22], &[2, 20], &[2, 5], &[0, 0], &[14, 0]]);
}

/// Four relays that all have links, none of which says that a claim has no way.
#[test]
fn an_older_mesh_fails_over() {
	loses(&[&[2, 0], &[2, 1], &[2, 2], &[2, 3], &[2, 4], &[2, 5], &[0, 0], &[14, 0]]);
}

/// Encoders that hang and start late, of 30 and 60 frames a second, and a standby time of a second.
#[test]
fn a_stalled_track_moves() {
	// The encoder is a step's lowest bit, what happens to it the next two, and the rest is how many tenths of a second pass.
	let steps = &[
		Step("the first hangs", &[8 * 8]),
		Step("the second hangs", &[8 * 8 + 1]),
		Step("the first is back", &[8 * 8 + 2]),
		Step("the second is back", &[8 * 8 + 3]),
		Step("the first sends nothing for six seconds", &[8 * 30 + 4]),
		Step("the second sends nothing for two seconds", &[8 * 10 + 5]),
		Step("three seconds pass", &[8 * 30 + 6]),
	];
	check(Model {
		setup: &[&[9]],
		steps,
		faults: route_cases::health_faults,
	});
}

/// Nested exclusions, relay-link `exclude_nested_exact`, prefix-scoped `exclude_hidden`, and dynamic scope
/// narrowing/revocation hold across every short history.
#[test]
fn exclusions_and_relay_links_hold() {
	let steps = &[
		Step("B publishes `room/.stats/node/a`", &[0, 1]),
		Step("B publishes covering `room`", &[0, 0]),
		Step("B publishes `room/.stats/node/b`", &[0, 2]),
		Step("B ends `room/.stats/node/a`", &[1, 1]),
		Step("A publishes `room/.stats/node/a` under whole", &[2, 7]),
		Step("A publishes covering `robot/d` under root", &[2, 16]),
		Step("mint permit for `robot/d/cam` under leaf", &[4, 20]),
		Step("mint permit for `other/.socket` under leaf", &[4, 23]),
		Step("narrow mid to `robot/d`", &[5, 9]),
		Step("widen mid to all", &[5, 1]),
		Step("narrow relay parent to `room`", &[5, 7]),
		Step("revoke mid", &[6, 1]),
	];
	check(Model {
		setup: &[],
		steps,
		faults: route_cases::exclusion_faults,
	});
}
