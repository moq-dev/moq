//! What one peer's prefixes cost a node: what it is newly told, not its prefixes times the
//! claims above them.

use super::*;

type R = Router<usize, u64, Run>;

/// What a sweep does to each node.
type Input<'a> = &'a dyn Fn(&mut R);

/// Gives this node claims.
const GIVER: usize = 2;
/// Gives it another copy of them.
const OTHER: usize = 3;
/// Asks it for many prefixes.
const ASKER: usize = 4;
/// Forwards for another relay, [`FAR`].
const VIA: usize = 5;
const FAR: u64 = 9;

fn edit(remove: &[Path], add: &[Path]) -> Edit {
	Edit {
		remove: remove.to_vec(),
		add: add.to_vec(),
	}
}

/// `count` prefixes, each below every path [`above`] names.
fn prefixes(count: usize) -> Vec<Path> {
	(0..count).map(|i| p(&format!("a/b/{i}"))).collect()
}

/// `count` claims above all of them, each of its own Identity.
fn above(count: usize) -> Vec<(Path, u64)> {
	(0..count).map(|i| (p("a"), i as u64)).collect()
}

fn give(router: &mut R, from: usize, claims: &[(Path, u64)], change: Change<Run>) {
	let changes = claims.iter().map(|claim| (claim.clone(), change.clone())).collect();
	router.recv(from, Msg::Announce { changes }).unwrap();
}

/// A node where [`GIVER`] filed `claims` claims above each of the `asked` prefixes [`ASKER`]
/// is told.
fn asked(asked: usize, claims: usize) -> R {
	let mut router = R::new(node(1), debounce(HOP));
	for peer in [GIVER, OTHER, ASKER] {
		open(&mut router, peer, Role::Endpoint);
	}
	open(&mut router, VIA, Role::Routing(node(VIA as u64)));
	router.recv(VIA, route(FAR, VIA as u64, 9)).unwrap();
	give(&mut router, GIVER, &above(claims), claim(run(1), 1));
	router.recv(ASKER, Msg::Ask(edit(&[], &prefixes(asked)))).unwrap();
	router.drain();
	router
}

/// The visits `input` costs, and how many claim changes it tells [`ASKER`].
fn cost(router: &mut R, input: impl FnOnce(&mut R)) -> (usize, usize) {
	let work = router.work_done();
	input(router);
	let told = (router.drain().iter())
		.map(|(to, msg)| match msg {
			Msg::Announce { changes } if *to == ASKER => changes.len(),
			_ => 0,
		})
		.sum();
	(router.work_done() - work, told)
}

/// What `input` costs over both axes: prefixes asked for, and claims above them.
fn sweep(input: impl Fn(&mut R)) -> [(usize, usize); 4] {
	[(16, 1), (256, 1), (16, 64), (256, 64)].map(|(prefixes, claims)| cost(&mut asked(prefixes, claims), &input))
}

/// A change to one claim above every prefix resolves what stands there once, and visits a
/// prefix only to tell it.
#[test]
fn a_claim_above_many_prefixes_is_resolved_once() {
	let first = above(1);
	let changed = sweep(|router| give(router, GIVER, &first, claim(run(1), 2)));
	assert_eq!(changed.map(|(_, told)| told), [16, 256, 16, 256]);
	let fixed = changed.map(|(work, told)| work - told);
	assert_eq!(fixed, [fixed[0]; 4], "beyond a visit for each it tells");
}

/// What tells the asker nothing visits none of its prefixes: the same claim again, a copy or
/// another relay's claim that loses to the one told, and one of its own.
#[test]
fn what_changes_nothing_told_visits_no_prefix() {
	let first = above(1);
	let own = [(p("a/b"), 1_000)];
	let farther = |cost| Msg::Claims {
		origin: node(FAR),
		changes: vec![(first[0].clone(), claim(run(1), cost))],
		floor: cost,
	};
	let quiet: [(&str, Input); 6] = [
		("again", &|router| give(router, GIVER, &first, claim(run(1), 1))),
		("losing", &|router| give(router, OTHER, &first, claim(run(1), 9))),
		("superseded", &|router| give(router, OTHER, &first, claim(run(0), 1))),
		("farther", &|router| {
			router.recv(VIA, farther(20)).unwrap();
			router.recv(VIA, farther(21)).unwrap();
		}),
		("own", &|router| give(router, ASKER, &own, claim(run(1), 1))),
		("own ended", &|router| {
			give(router, ASKER, &own, claim(run(1), 1));
			give(router, ASKER, &own, Change::Ended);
		}),
	];
	for (name, input) in quiet {
		let costs = [(16, 1), (256, 1), (16, 64), (256, 64)].map(|(prefixes, claims)| {
			let mut router = asked(prefixes, claims);
			cost(&mut router, input)
		});
		assert_eq!(costs, [(costs[0].0, 0); 4], "{name}");
	}
}

/// A burst of changes to one claim is resolved once, when its readers are next shown it.
#[test]
fn a_burst_is_resolved_once() {
	let burst = |changes: u64| {
		let mut router = asked(64, 1);
		cost(&mut router, |router| {
			for at in 0..changes {
				let changes = above(1)
					.into_iter()
					.map(|at_path| (at_path, claim(run(1), 2 + at)))
					.collect();
				router.take(GIVER, Msg::Announce { changes }).unwrap();
			}
			assert!(router.catch_up());
			assert!(!router.catch_up());
		})
	};
	let (one, told) = burst(1);
	let (many, again) = burst(100);
	assert_eq!((told, again), (64, 64));
	assert!(many - one < 100 * 16, "{one} for one, {many} for a hundred");
}

/// Asking costs the edit. What it asks for is told in steps as the asker reads, none of which
/// visits more than its share, in prefix order and with a SYNCED after each prefix.
#[test]
fn an_ask_is_told_in_bounded_steps() {
	for (count, claims) in [(16, 1), (256, 1), (16, 512), (64, 512)] {
		let mut router = asked(0, claims);
		let ask = Msg::Ask(edit(&[], &prefixes(count)));
		let (work, told) = cost(&mut router, |router| router.take(ASKER, ask).unwrap());
		assert_eq!(told, 0, "nothing before it reads");
		assert!(work <= 8 * count, "{work} to ask for {count} prefixes");

		let mut heard = 0;
		while router.filling(ASKER) {
			let before = router.work_done();
			let queued = router.fill(ASKER, 32);
			let work = router.work_done() - before;
			assert!(work <= 32 * 16, "{work} in one step");
			heard += (queued.iter())
				.filter(|queued| matches!(queued.msg, Msg::Announce { .. }))
				.count();
		}
		assert_eq!(heard, count * claims);
		router.check();
	}
}

/// What a later edit drops before the asker reads it is never told, only its markers.
#[test]
fn what_is_dropped_unread_is_never_told() {
	let mut router = asked(0, 64);
	router.take(ASKER, Msg::Ask(edit(&[], &prefixes(4)))).unwrap();
	router.take(ASKER, Msg::Ask(edit(&prefixes(3), &[]))).unwrap();
	let mut heard = Vec::new();
	while router.filling(ASKER) {
		heard.extend(router.fill(ASKER, 32).into_iter().map(|queued| queued.msg));
	}
	let synced = |i: usize| Msg::Synced(p(&format!("a/b/{i}")));
	assert_eq!(heard[..4], [Msg::Edited, synced(0), synced(1), synced(2)]);
	assert_eq!(
		heard.len(),
		4 + 64 + 2,
		"the last prefix's claims, its SYNCED, and the marker"
	);
	assert_eq!(heard[68..], [synced(3), Msg::Edited]);
	router.check();
}

/// The asker's own claim, nearer its prefixes than another's of the same Identity, is never told
/// back to it, so while it stands it hides the broader one.
#[test]
fn a_nearer_claim_of_its_own_hides_a_broader_one() {
	let mut router = asked(4, 1);
	let nearer = [(p("a/b"), 0)];
	let (_, told) = cost(&mut router, |router| give(router, ASKER, &nearer, claim(run(1), 1)));
	assert_eq!((told, router.kept().told), (4, 0));
	let (_, told) = cost(&mut router, |router| give(router, ASKER, &nearer, Change::Ended));
	assert_eq!((told, router.kept().told), (4, 4));
}

/// Each claim above the prefixes is resolved once, however many ask below it, and closing the
/// session visits each prefix, never each claim above it.
#[test]
fn leaving_costs_the_prefixes_alone() {
	let left = sweep(|router| router.disconnect(ASKER));
	let work = left.map(|(work, _)| work);
	assert_eq!((work[0], work[1]), (work[2], work[3]), "whatever the claims");
	assert!(work[1] <= 16 * work[0], "{work:?}");
	let dropped = sweep(|router| router.recv(ASKER, Msg::Ask(edit(&prefixes(16), &[]))).unwrap());
	assert_eq!([dropped[0]; 4], dropped, "whatever it still asks for");
}

/// An end taken in just before the claim is made again still reaches everyone told it.
#[test]
fn an_end_before_the_same_claim_again_is_told() {
	let mut router = asked(1, 1);
	let take = |router: &mut R, change: Change<Run>| {
		let changes = above(1).into_iter().map(|at| (at, change.clone())).collect();
		router.take(GIVER, Msg::Announce { changes }).unwrap();
	};
	take(&mut router, Change::Ended);
	take(&mut router, claim(run(1), 1));
	let told: Vec<bool> = (router.drain().into_iter())
		.filter_map(|(to, msg)| match msg {
			Msg::Announce { changes } if to == ASKER => Some(matches!(changes[0].1, Change::Live(_))),
			_ => None,
		})
		.collect();
	assert_eq!(told, [false, true]);
}

/// A claim that replaced the one shown and was lost before anyone was shown it waits out the
/// debounce as itself.
#[test]
fn a_claim_lost_before_it_was_shown_is_shown_unavailable() {
	let mut router = asked(1, 1);
	let take = |router: &mut R, change: Change<Run>| {
		let changes = above(1).into_iter().map(|at| (at, change.clone())).collect();
		router.take(GIVER, Msg::Announce { changes }).unwrap();
	};
	take(&mut router, claim(run(2), 1));
	take(&mut router, Change::Lost);
	let out: Vec<_> = (router.drain().into_iter()).filter(|(to, _)| *to == ASKER).collect();
	let [(ASKER, Msg::Announce { changes })] = out.as_slice() else {
		panic!("{out:?}");
	};
	let Change::Live(told) = &changes[0].1 else {
		panic!("the reader still shows it: {changes:?}");
	};
	assert!(told.unavailable);
	assert_eq!(told.item.epoch, 2);
}

/// Each claim broader than a prefix it is told at counts against the asker, once for each such
/// prefix, until the prefix or the claim goes.
#[test]
fn claims_above_a_prefix_count_once_for_each() {
	let mut router = asked(8, 4);
	// One filed at a prefix and one within count for nothing.
	let inside = [(p("a/b/0"), 100), (p("a/b/0/x"), 101)];
	give(&mut router, GIVER, &inside, claim(run(1), 1));
	assert_eq!(router.presented(), [(ASKER, 32)]);
	assert_eq!(router.presented(), [], "once told");
	give(&mut router, GIVER, &above(1), Change::Ended);
	assert_eq!(router.presented(), [(ASKER, 24)]);
	router.recv(ASKER, Msg::Ask(edit(&prefixes(3), &[]))).unwrap();
	assert_eq!(router.presented(), [(ASKER, 15)]);
	router.disconnect(ASKER);
	assert_eq!(router.presented(), []);
}
