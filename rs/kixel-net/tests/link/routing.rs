use kixel_net::{
	auth::Grant,
	link::{Attach, Attached, CloseCode, Config, Error, Service},
	route::{
		Node, NodeName,
		node::{Gone, Output},
	},
	transport::memory::Session,
};
use std::task::Poll;

use crate::link::support::*;

fn relay(id: u64, node: &Node) -> Config {
	Config::new()
		.with_node(node_id(id))
		.with_grant(Grant::all())
		.with_service(Service::Moq, Attach::new(node.clone()))
}

fn from(path: &str, id: u64, cost: u64) -> Seen {
	Seen::Live(path.to_owned(), Some(NodeName::new(node_id(id))), cost)
}

/// Relays exchange routes: a claim crosses a chain under its claimant's name, at the sum of the
/// links, and a link that closes along the way takes it back (DEAD).
#[test]
fn routes_cross_a_chain() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=4).map(|id| world.node(id, true)).collect();
	claim(&nodes[0], "show");
	let links: Vec<Pair> = (1..4)
		.map(|at| {
			world.link(relay(at as u64, &nodes[at - 1]).with_cost(at as u64), |_| {
				relay(at as u64 + 1, &nodes[at]).with_cost(10)
			})
		})
		.collect();
	for link in &links {
		serve(&link.server.service(Service::Moq).unwrap());
		world.settle();
	}
	let end = links[2].server.service(Service::Moq).unwrap();
	let first = links[0].server.service(Service::Moq).unwrap();
	assert!(serve(&end).is_empty(), "served above");
	assert!(serve(&first).is_empty());
	claim(&nodes[0], "encore");
	world.settle();
	assert_eq!(serve(&end), [from("encore", 1, 1 + 2 + 3)]);
	links[0].client.close(CloseCode::NO_ERROR, "");
	world.settle();
	// The claim stays shown until a route is found again or it is given up on.
	world.pass(LINGER);
	let mut seen = serve(&end);
	seen.retain(|seen| matches!(seen, Seen::Gone(..)));
	assert_eq!(last(seen), [gone("encore", Gone::Lost), gone("show", Gone::Lost)]);
}

/// A claim moves to the link that still works, without its viewer losing it.
#[test]
fn a_dead_link_reroutes() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=3).map(|id| world.node(id, true)).collect();
	claim(&nodes[0], "show");
	// 1 reaches 3 directly, or through 2 at a higher cost.
	let direct = world.link(relay(1, &nodes[0]), |_| relay(3, &nodes[2]));
	let _near = world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1]));
	let detour = world.link(relay(2, &nodes[1]).with_cost(5), |_| relay(3, &nodes[2]));
	let [direct_in, detour_in] = [&direct, &detour].map(|link| link.server.service(Service::Moq).unwrap());
	assert_eq!(serve(&direct_in), [from("show", 1, 1)]);
	let mut seen = serve(&detour_in);
	direct.client.close(CloseCode::NO_ERROR, "");
	world.settle();
	seen.extend(serve(&detour_in));
	assert_eq!(last(seen), [from("show", 1, 6)]);
}

/// A relay that sends GOAWAY on every link, parallel ones included, has its routes ranked
/// last everywhere, so claims leave before it does.
#[test]
fn a_draining_relay_is_routed_around() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=4).map(|id| world.node(id, true)).collect();
	claim(&nodes[0], "show");
	// 1 - 2 - 4 is the cheap way, 1 - 3 - 4 the other.
	let leaving = [(); 2].map(|()| world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1])));
	let _other = world.link(relay(1, &nodes[0]).with_cost(5), |_| relay(3, &nodes[2]));
	let cheap = world.link(relay(2, &nodes[1]), |_| relay(4, &nodes[3]));
	let dear = world.link(relay(3, &nodes[2]), |_| relay(4, &nodes[3]));
	let [cheap_in, dear_in] = [&cheap, &dear].map(|link| link.server.service(Service::Moq).unwrap());
	assert_eq!(serve(&cheap_in), [from("show", 1, 2)]);
	serve(&dear_in);
	// 2 leaves one of its links to 1, and the other carries on.
	leaving[0].server.goaway(kixel_net::goaway::Goaway::new()).unwrap();
	world.settle();
	assert_eq!(last(serve(&dear_in)), []);
	// Then it goes away from everything it is linked to.
	leaving[1].server.goaway(kixel_net::goaway::Goaway::new()).unwrap();
	cheap.client.goaway(kixel_net::goaway::Goaway::new()).unwrap();
	world.settle();
	assert_eq!(last(serve(&dear_in)), [from("show", 1, 6)]);
	assert!(
		world.ended(cheap.server_driver).is_none(),
		"the link stays up meanwhile"
	);
}

/// A link left for another to the same relay empties, whichever end leaves it, and neither relay
/// passes for one that is going.
#[test]
fn a_left_link_hands_over_to_its_successor() {
	for dialer in [true, false] {
		let mut world = World::new();
		let nodes: Vec<Node> = (1..=3).map(|id| world.node(id, true)).collect();
		claim(&nodes[0], "show");
		claim(&nodes[1], "back");
		let old = world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1]));
		let new = world.link(relay(1, &nodes[0]).with_cost(5), |_| relay(2, &nodes[1]).with_cost(5));
		// 3 hears of 1 through 2, and at a price from 1 itself.
		let near = world.link(relay(2, &nodes[1]), |_| relay(3, &nodes[2]));
		let far = world.link(relay(1, &nodes[0]).with_cost(20), |_| relay(3, &nodes[2]));
		let [out, inward, near, far] =
			[&old.client, &old.server, &near.server, &far.server].map(|link| link.service(Service::Moq).unwrap());
		assert_eq!(serve(&out), [from("back", 2, 1)]);
		assert_eq!(serve(&inward), [from("show", 1, 1)]);
		serve(&near);
		serve(&far);

		match dialer {
			true => old.client.leave(),
			false => old.server.leave(),
		}
		world.settle();
		let [out, inward] = [&new.client, &new.server].map(|link| link.service(Service::Moq).unwrap());
		assert_eq!(last(serve(&out)), [from("back", 2, 5)], "{dialer}");
		assert_eq!(last(serve(&inward)), [from("show", 1, 5)], "{dialer}");
		assert_eq!(last(serve(&near)), [from("show", 1, 6)], "{dialer}");
		let far = serve(&far);
		assert!(
			!far.iter().any(|seen| matches!(seen, Seen::Live(..))),
			"{dialer}: {far:?}"
		);
	}
}

/// A GOAWAY drains its link at both ends, so each moves to a dearer successor beside it.
#[test]
fn a_goaway_moves_both_ends_to_a_successor() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=2).map(|id| world.node(id, true)).collect();
	claim(&nodes[0], "one");
	claim(&nodes[1], "two");
	let old = world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1]));
	let new = world.link(relay(1, &nodes[0]).with_cost(5), |_| relay(2, &nodes[1]).with_cost(5));
	let ends = |pair: &Pair| [&pair.client, &pair.server].map(|end| end.service(Service::Moq).unwrap());
	let (old_ends, new_ends) = (ends(&old), ends(&new));
	assert_eq!(old_ends.each_ref().map(read), [Some(true); 2]);
	assert_eq!(new_ends.each_ref().map(read), [Some(false); 2]);
	old.server.goaway(kixel_net::goaway::Goaway::new()).unwrap();
	world.settle();
	assert_eq!(old_ends.each_ref().map(read), [Some(false); 2]);
	assert_eq!(new_ends.each_ref().map(read), [Some(true); 2]);
}

/// Whether a reader follows the one claim `service` serves, as it last said.
fn read(service: &Attached<Session>) -> Option<bool> {
	let mut read = None;
	while let Poll::Ready(Ok(output)) = service.poll_serve(&noop()) {
		if let Output::Serve { served, .. } = output {
			read = Some(served.primary);
		}
	}
	read
}

/// A relay exchanges no routes with an end whose grant covers only part of the tree: that one's
/// claims are its own.
#[test]
fn a_partial_grant_exchanges_claims_alone() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=3).map(|id| world.node(id, true)).collect();
	claim(&nodes[0], "in/show");
	claim(&nodes[0], "out/show");
	let feed = world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1]));
	serve(&feed.server.service(Service::Moq).unwrap());
	let part = kixel_net::Prefixes::from("in".parse::<kixel_net::Prefix>().unwrap());
	let grant = Grant::default().with_publish(part.clone()).with_subscribe(part);
	let pair = world.link(relay(2, &nodes[1]), |_| relay(3, &nodes[2]).with_grant(grant));
	assert_eq!(serve(&pair.server.service(Service::Moq).unwrap()), [live("in/show", 2)]);
}

/// Routes are the whole tree's, so a link that exchanges them ends with the grant for it.
#[test]
fn narrowing_a_routing_grant_closes() {
	let mut world = World::new();
	let nodes: Vec<Node> = (1..=2).map(|id| world.node(id, true)).collect();
	let pair = world.link(relay(1, &nodes[0]), |_| relay(2, &nodes[1]));
	pair.server.grant(Grant::default());
	world.settle();
	assert!(matches!(world.ended(pair.server_driver), Some(Error::Unauthorized)));
	assert!(matches!(
		world.ended(pair.client_driver),
		Some(Error::Closed {
			code: CloseCode::UNAUTHORIZED,
			..
		})
	));
}

/// A node never routes to itself.
#[test]
fn a_node_refuses_itself() {
	let mut world = World::new();
	let node = world.node(1, true);
	let (near, far) = kixel_net::transport::memory::pair(Default::default());
	// Whoever else holds the session keeps no refused connection open.
	let _held = far.clone();
	let (_client, driver) = kixel_net::link::connect(near, relay(1, &node), world.now()).unwrap();
	let client = world.drive(driver);
	world.settle();
	let request = ready(kixel_net::link::Accept::new(far).poll_request(&noop())).unwrap();
	assert!(matches!(
		request.ok(relay(1, &node), world.now()),
		Err(Error::Protocol(_))
	));
	world.settle();
	assert!(matches!(
		world.ended(client),
		Some(Error::Closed {
			code: CloseCode::PROTOCOL_VIOLATION,
			..
		})
	));
}
