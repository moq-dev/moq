use kixel_net::{
	Prefixes,
	auth::Grant,
	link::{Attach, Config, Service},
	route::{Node, node::Gone, relay::Edit},
};

use crate::support::*;

fn prefix(path: &str) -> Prefixes {
	Prefixes::from(path.parse::<kixel_net::Prefix>().unwrap())
}

/// Run `service` on `node`, granting the peer everything.
fn on(service: Service, node: &Node) -> Config {
	Config::new()
		.with_grant(Grant::all())
		.with_service(service, Attach::new(node.clone()))
}

/// Two ends that never forward tell each other what they claim, and nothing they heard.
#[test]
fn edges_exchange_claims() {
	let mut world = World::new();
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	claim(&a, "from/a");
	let pair = world.link(on(Service::Stream, &a), |_| on(Service::Stream, &b));
	claim(&b, "from/b");
	world.settle();
	let [near, far] = [&pair.client, &pair.server].map(|link| link.service(Service::Stream).unwrap());
	assert_eq!(serve(&far), [live("from/a", 1)]);
	assert_eq!(serve(&near), [live("from/b", 1)]);
	unclaim(&a, "from/a");
	world.settle();
	assert_eq!(serve(&far), [gone("from/a", Gone::Ended)]);
	pair.client.close(kixel_net::link::CloseCode::NO_ERROR, "");
	world.settle();
	assert!(serve(&near).is_empty());
	// The claim left with the link.
	assert!(!b.blocks(&cast("from/a")));
}

/// A claim for one service is no claim for another, on the same link and under the same grants.
#[test]
fn claims_stay_within_their_service() {
	let mut world = World::new();
	let services = [Service::Stream, Service::Datagram, Service::Moq];
	let [near, far] = [[1, 2, 3], [4, 5, 6]].map(|ids| ids.map(|id| world.node(id, false)));
	let config = |nodes: &[Node; 3]| {
		services
			.iter()
			.zip(nodes)
			.fold(Config::new().with_grant(Grant::all()), |config, (service, node)| {
				config.with_service(*service, Attach::new(node.clone()))
			})
	};
	let pair = world.link(config(&near), |_| config(&far));
	claim(&near[0], "tunnel");
	claim(&near[2], "show");
	world.settle();
	let seen = services.map(|service| serve(&pair.server.service(service).unwrap()));
	assert_eq!(seen, [vec![live("tunnel", 1)], vec![], vec![live("show", 1)]]);
}

/// Each service reads its own part of a grant: a tunnel needs `accept` to be claimed and `dial`
/// to be heard of, MoQ `publish` and `subscribe`.
#[test]
fn a_grant_covers_one_service_alone() {
	let mut world = World::new();
	let [stream, moq] = [1, 2].map(|id| world.node(id, false));
	let [far_stream, far_moq] = [3, 4].map(|id| world.node(id, false));
	let client = on(Service::Stream, &stream).with_service(Service::Moq, Attach::new(moq.clone()));
	for node in [&stream, &moq] {
		claim(node, "mine");
	}
	for node in [&far_stream, &far_moq] {
		claim(node, "theirs");
	}
	let pair = world.link(client, |_| {
		on(Service::Stream, &far_stream)
			.with_service(Service::Moq, Attach::new(far_moq.clone()))
			.with_grant(Grant::default().with_accept(prefix("")).with_subscribe(prefix("")))
	});
	let seen = |link: &kixel_net::link::Link<_>| {
		[Service::Stream, Service::Moq].map(|service| serve(&link.service(service).unwrap()))
	};
	assert_eq!(seen(&pair.server), [vec![live("mine", 1)], vec![]]);
	assert_eq!(seen(&pair.client), [vec![], vec![live("theirs", 1)]]);
}

/// Granting more brings claims it covers, and granting less takes back the rest at once, for
/// claims and for what the holder hears.
#[test]
fn a_grant_change_moves_claims() {
	let mut world = World::new();
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	for path in ["x/1", "x/2", "y/1"] {
		claim(&a, &format!("{path}/a"));
		claim(&b, &format!("{path}/b"));
	}
	let grant = |path: &str| Grant::default().with_dial(prefix(path)).with_accept(prefix(path));
	let pair = world.link(on(Service::Stream, &a), |_| {
		on(Service::Stream, &b).with_grant(grant("x/1"))
	});
	let [near, far] = [&pair.client, &pair.server].map(|link| link.service(Service::Stream).unwrap());
	assert_eq!(serve(&far), [live("x/1/a", 1)]);
	assert_eq!(serve(&near), [live("x/1/b", 1)]);
	pair.server.grant(grant("x"));
	world.settle();
	assert_eq!(serve(&far), [live("x/2/a", 1)]);
	assert_eq!(serve(&near), [live("x/2/b", 1)]);
	pair.server.grant(grant("y"));
	world.settle();
	let sides = [(&far, "a"), (&near, "b")];
	for (service, by) in sides {
		let [x1, x2, y1] = ["x/1", "x/2", "y/1"].map(|path| format!("{path}/{by}"));
		assert_eq!(last(serve(service)), [stuck(&x1), stuck(&x2), live(&y1, 1)]);
	}
	world.pass(LINGER);
	for (service, by) in sides {
		let lost = ["x/1", "x/2"].map(|path| gone(&format!("{path}/{by}"), Gone::Lost));
		assert_eq!(last(serve(service)), lost);
	}
}

/// An end hears only what it asks for, and may edit that.
#[test]
fn an_end_watches_what_it_wants() {
	let mut world = World::new();
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	for path in ["x/1", "y/1", "z/.secret"] {
		claim(&b, path);
	}
	let client = Config::new()
		.with_grant(Grant::all())
		.with_service(Service::Stream, Attach::new(a).with_watch([path("x")]));
	let pair = world.link(client, |_| on(Service::Stream, &b));
	let near = pair.client.service(Service::Stream).unwrap();
	assert_eq!(serve(&near), [live("x/1", 1)]);
	let edit = Edit {
		remove: vec![path("x")],
		add: vec![path("y"), path("z")],
	};
	near.watch(edit).unwrap();
	world.settle();
	assert_eq!(
		last(serve(&near)),
		[stuck("x/1"), live("y/1", 1)],
		"hidden claims stay hidden"
	);
	world.pass(LINGER);
	assert_eq!(serve(&near), [gone("x/1", Gone::Lost)]);
}

/// A relay tells one edge what another claims, at the sum of the link costs, and forgets it with
/// the edge.
#[test]
fn a_relay_forwards_between_edges() {
	let mut world = World::new();
	let relay = world.node(9, true);
	let server = |node: &Node| on(Service::Moq, node).with_node(node_id(9)).with_cost(3);
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	claim(&a, "show");
	let publisher = world.link(on(Service::Moq, &a).with_cost(4), |_| server(&relay));
	let viewer = world.link(on(Service::Moq, &b), |_| server(&relay));
	serve(&publisher.server.service(Service::Moq).unwrap());
	world.settle();
	let near = viewer.client.service(Service::Moq).unwrap();
	assert_eq!(serve(&near), [live("show", 7)]);
	publisher.client.close(kixel_net::link::CloseCode::NO_ERROR, "bye");
	world.settle();
	assert_eq!(serve(&near), [stuck("show")]);
	world.pass(LINGER);
	assert_eq!(serve(&near), [gone("show", Gone::Lost)]);
}
