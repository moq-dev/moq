//! What a lost way changes for others, and what it costs to find out.

use super::*;

/// Two clients give `room`, and the closer one refused a request for `room/video`. Whether a
/// viewer of that alone may ask hangs on the other, though the claim's source never moves.
#[test]
fn a_viewer_below_a_claim_hears_of_its_other_giver() {
	let mut router = runs();
	for peer in [2, 3] {
		open(&mut router, peer, Role::Scoped(vec![p(ROOT)]));
	}
	router.connect(4, port(Role::Scoped(Vec::new()))).unwrap();
	router.edit(4, asks(&["room/video"])).unwrap();

	let give = |router: &mut Runs, peer, cost| {
		router
			.recv(peer, announce(vec![at("room", claim(run(0), cost))]))
			.unwrap();
		router.catch_up();
	};
	let shown = |router: &mut Runs| {
		let last = told(&router.drain(), 4).pop().map(|(_, change)| change);
		last.map(|change| matches!(change, Change::Live(claim) if !claim.unavailable))
	};
	give(&mut router, 2, 0);
	assert_eq!(shown(&mut router), Some(true));

	let until = router.now.saturating_add(Duration::from_secs(1));
	router.refuse(2, &(p("room/video"), 7), until);
	assert_eq!(shown(&mut router), Some(false), "its only giver refused");
	give(&mut router, 3, 5);
	assert_eq!(shown(&mut router), Some(true), "another giver joined");
	router.recv(3, announce(vec![at("room", Change::Lost)])).unwrap();
	assert_eq!(shown(&mut router), Some(false), "and left");
}

/// However many nodes behind a neighbour claim a broadcast, whoever is told of each has one
/// way for a request, which is looked for once.
#[test]
fn a_lost_way_costs_one_look_for_all_claimants() {
	let costs = [16, 32, 64].map(|nodes| {
		let mut router = runs();
		for peer in [2, 3] {
			open(&mut router, peer, Role::Routing(node(peer as u64)));
		}
		for origin in 10..10 + nodes {
			router.recv(2, route(origin, 2, 1)).unwrap();
			let changes = vec![at("room", claim(run(0), 0))];
			router.recv(2, claims(origin, changes, 1)).unwrap();
		}
		router.drain();
		let before = router.work_done();
		let reach = Msg::Reach {
			origin: node(10),
			broadcast: (p("room"), 7),
			reach: Reach::Shut,
		};
		router.recv(2, reach).unwrap();
		router.drain();
		router.work_done() - before
	});
	for pair in costs.windows(2) {
		assert!(pair[1] <= 5 * pair[0] / 2, "faster than linear: {costs:?}");
	}
}

/// A neighbour is told of the claim alone, so a refusal of what is below it makes the claim a
/// detour: a request there may leave this way, and nobody else is to leave theirs for it.
#[test]
fn a_refusal_below_a_claim_makes_the_claim_a_detour() {
	let mut router = claimants(&[2]);
	open(&mut router, 3, Role::Routing(node(3)));
	let changes = vec![at("room", claim(run(0), 0))];
	router.recv(2, claims(2, changes, 1)).unwrap();
	router.drain();

	let ways = |router: &mut Runs| -> Vec<Reach> {
		(router.drain().into_iter())
			.filter_map(|(to, msg)| match msg {
				Msg::Reach { reach, .. } if to == 3 => Some(reach),
				_ => None,
			})
			.collect()
	};
	let until = |router: &Runs, millis| router.now.saturating_add(Duration::from_millis(millis));
	let (first, second) = (until(&router, 100), until(&router, 200));
	router.refuse(2, &(p("room/video"), 7), first);
	assert_eq!(ways(&mut router), [Reach::Detour]);
	router.refuse(2, &(p("room/audio"), 7), second);
	assert_eq!(ways(&mut router), []);
	router.timeout(first);
	assert_eq!(ways(&mut router), [], "one of them still stands");
	router.timeout(second);
	assert_eq!(ways(&mut router), [Reach::Open]);
}

/// A neighbour that joins is offered every route at once, whatever was refused along them.
#[test]
fn refusals_along_many_routes_cost_a_joining_neighbour_one_look_each() {
	let costs = [16, 32, 64].map(|nodes| {
		let mut router = claimants(&[2]);
		let until = router.now.saturating_add(Duration::from_secs(1));
		for origin in 10..10 + nodes {
			let path = format!("room/{origin}");
			router.recv(2, route(origin, 2, 1)).unwrap();
			let changes = vec![at(&path, claim(run(0), 0))];
			router.recv(2, claims(origin, changes, 1)).unwrap();
			router.refuse(2, &(p(&path), 7), until);
		}
		router.drain();
		let before = router.work_done();
		open(&mut router, 3, Role::Routing(node(3)));
		router.drain();
		router.work_done() - before
	});
	for pair in costs.windows(2) {
		assert!(pair[1] <= 5 * pair[0] / 2, "faster than linear: {costs:?}");
	}
}

/// A neighbour's copy that only catches up changes nothing that this node knows, yet opens
/// another way for requests that follow it: also for one at a filing below, which the claim
/// outranks there.
#[test]
fn a_copy_that_catches_up_changes_the_way_of_a_filing_below() {
	let mut router = runs();
	for peer in [2, 3] {
		open(&mut router, peer, Role::Routing(node(peer as u64)));
	}
	open(&mut router, 4, Role::Scoped(vec![p(ROOT)]));
	router
		.recv(4, announce(vec![at("room/hd", filed(&[9], 2, 1))]))
		.unwrap();
	// The offered route leads back to 2, and the other one through 3, which has yet to hear of
	// the claim.
	let newer = || claims(10, vec![at("room", filed(&[10], 3, 0))], 1);
	router.recv(2, route(10, 2, 1)).unwrap();
	router.recv(2, newer()).unwrap();
	router.recv(3, route(10, 3, 5)).unwrap();
	router.drain();

	router.recv(3, newer()).unwrap();
	let ways: Vec<_> = (router.drain().into_iter())
		.filter_map(|(to, msg)| match msg {
			Msg::Reach {
				origin,
				broadcast,
				reach,
			} if to == 2 => Some((origin, broadcast, reach)),
			_ => None,
		})
		.collect();
	assert_eq!(ways, [(node(1), (p("room/hd"), 7), Reach::Detour)]);
}

/// A claim that ends takes along what was said of its way, so an older one below that stood
/// behind it has a way again, and a client there is told so.
#[test]
fn a_shut_claim_that_ends_opens_the_filing_below_for_a_client() {
	let mut router = runs();
	open(&mut router, 3, Role::Routing(node(3)));
	router.connect(4, port(Role::Endpoint)).unwrap();
	router.edit(4, asks(&[ROOT])).unwrap();
	router.recv(3, route(10, 3, 1)).unwrap();
	let filings = vec![at("room", filed(&[10], 2, 0)), at("room/hd", filed(&[10], 1, 1))];
	router.recv(3, claims(10, filings, 1)).unwrap();
	router.drain();

	let below = |router: &mut Runs| {
		let last = (told(&router.drain(), 4).into_iter()).rfind(|((path, _), _)| *path == p("room/hd"));
		last.map(|(_, change)| matches!(change, Change::Live(claim) if !claim.unavailable))
	};
	let shut = Msg::Reach {
		origin: node(10),
		broadcast: (p("room"), 7),
		reach: Reach::Shut,
	};
	router.recv(3, shut).unwrap();
	assert_eq!(below(&mut router), Some(false), "the newer claim has no way");
	router.recv(3, claims(10, vec![at("room", Change::Ended)], 2)).unwrap();
	assert_eq!(below(&mut router), Some(true), "it ended");
}
