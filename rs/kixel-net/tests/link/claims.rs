use std::sync::{
	Arc,
	atomic::{AtomicU64, Ordering},
};

use kixel_net::{
	Prefixes,
	auth::Grant,
	link::{Attach, Config, Mount, Request, Service},
	route::{Node, node::Gone, relay::Edit},
	transport::memory::Session,
};

use crate::link::support::*;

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
	let services = Service::ALL;
	let [near, far] = [[1, 2, 3, 4], [5, 6, 7, 8]].map(|ids| ids.map(|id| world.node(id, false)));
	let config = |nodes: &[Node; 4]| {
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
	claim(&near[3], "inbox");
	world.settle();
	let seen = services.map(|service| serve(&pair.server.service(service).unwrap()));
	assert_eq!(
		seen,
		[
			vec![live("tunnel", 1)],
			vec![],
			vec![live("show", 1)],
			vec![live("inbox", 1)]
		]
	);
}

/// Each service reads its own part of a grant: a tunnel needs `accept` to be claimed and `dial`
/// to be heard of, MoQ `publish` and `subscribe`, and pushed MoQ `listen` and `push`.
#[test]
fn a_grant_covers_one_service_alone() {
	let all = || prefix("");
	// What the client is granted, which services take its claims, and which tell it of others'.
	let none = Grant::default;
	let cases: [(Grant, &[Service], &[Service]); 6] = [
		(none().with_publish(all()), &[Service::Moq], &[]),
		(none().with_subscribe(all()), &[], &[Service::Moq]),
		(none().with_accept(all()), &[Service::Stream, Service::Datagram], &[]),
		(none().with_dial(all()), &[], &[Service::Stream, Service::Datagram]),
		(none().with_listen(all()), &[Service::MoqPush], &[]),
		(none().with_push(all()), &[], &[Service::MoqPush]),
	];
	for (grant, claims, hears) in cases {
		let mut world = World::new();
		let mut run = |id: u64, at: &str| {
			(Service::ALL.into_iter().zip(id..)).fold(
				Config::new().with_grant(Grant::all()),
				|config, (service, id)| {
					let node = world.node(id, false);
					claim(&node, at);
					config.with_service(service, Attach::new(node))
				},
			)
		};
		let (client, server) = (run(1, "mine"), run(11, "theirs"));
		let pair = world.link(client, |_| server.with_grant(grant.clone()));
		for service in Service::ALL {
			let seen = [&pair.server, &pair.client].map(|link| serve(&link.service(service).unwrap()));
			let shown = |services: &[Service], at: &str| match services.contains(&service) {
				true => vec![live(at, 1)],
				false => vec![],
			};
			assert_eq!(
				seen,
				[shown(claims, "mine"), shown(hears, "theirs")],
				"{service:?} under {grant:?}"
			);
		}
	}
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

/// A peer hears nothing of what is kept from it, and hears of what is mounted where it is mounted,
/// as it asks for all of it or part, and as its grant moves.
#[test]
fn a_peer_hears_of_a_view() {
	let mut world = World::new();
	let relay = world.node(9, true);
	for path in [
		"room/show",
		"room/private/show",
		"room/lib/own",
		"room/.stats/own",
		"shared/lib/a",
		"shared/lib/a/b",
		"shared/lib/private",
		"stats/room/x",
		"stats/other",
	] {
		claim(&relay, path);
	}
	let attach = Attach::new(relay.clone())
		.with_root(path("room"))
		.with_excluded(["room/private", "room/lib/private"].map(path))
		.with_mount(Mount::new(path("room/lib"), path("shared/lib")))
		.with_mount(Mount::new(path("room/.stats"), path("stats/room")));
	let serve_view = |_: &Request<Session>| {
		(Config::new().with_node(node_id(9)))
			.with_grant(Grant::all())
			.with_service(Service::Moq, attach.clone())
	};

	let all = ["lib/a", "lib/a/b", "show"].map(|path| live(path, 1));
	let node = world.node(1, false);
	let viewer = world.link(on(Service::Moq, &node), serve_view);
	assert_eq!(last(serve(&viewer.client.service(Service::Moq).unwrap())), all);

	// Hidden claims are told to one that asks, and a mount's go by the name it is told.
	let node = world.node(2, false);
	let asks = Attach::new(node).with_hidden(true);
	let client = Config::new().with_grant(Grant::all()).with_service(Service::Moq, asks);
	let pair = world.link(client, serve_view);
	let near = pair.client.service(Service::Moq).unwrap();
	assert_eq!(last(serve(&near))[0], live(".stats/x", 1));

	// What the relay learns later comes and goes under the same names.
	claim(&relay, "shared/lib/late");
	claim(&relay, "room/lib/late-own");
	claim(&relay, "room/private/late");
	world.settle();
	assert_eq!(serve(&near), [live("lib/late", 1)]);
	unclaim(&relay, "shared/lib/late");
	world.settle();
	assert_eq!(serve(&near), [gone("lib/late", Gone::Ended)]);

	// A narrower grant reads part of a mount, and a wider one the rest.
	let subscribe = |to: &str| Grant::all().with_subscribe(prefix(to));
	pair.server.grant(subscribe("lib/a/b"));
	world.settle();
	assert_eq!(
		last(serve(&near)),
		[stuck(".stats/x"), stuck("lib/a"), stuck("show")],
		"only what the grant leaves is told"
	);
	pair.server.grant(Grant::all());
	world.settle();
	assert_eq!(
		last(serve(&near)),
		[live(".stats/x", 1), live("lib/a", 1), live("show", 1)]
	);

	// So does asking for part of one, and for nothing the peer is kept from.
	for (asked, told) in [
		("lib", vec![live("lib/a", 1), live("lib/a/b", 1)]),
		("lib/a/b", vec![live("lib/a/b", 1)]),
		(".stats/x", vec![live(".stats/x", 1)]),
		("lib/private", vec![]),
		("private", vec![]),
	] {
		let node = world.node(rand_id(), false);
		let asks = Attach::new(node).with_hidden(true).with_watch([path(asked)]);
		let client = Config::new().with_grant(Grant::all()).with_service(Service::Moq, asks);
		let pair = world.link(client, serve_view);
		let near = pair.client.service(Service::Moq).unwrap();
		assert_eq!(last(serve(&near)), told, "{asked}");
		assert_eq!(
			ready(near.poll_unsynced(&noop(), None)).unwrap(),
			Default::default(),
			"{asked}: the peer sent all there is"
		);
	}
}

/// A mount above where the peer's paths start covers all it sees, and one of a single claim shows
/// nothing beneath it.
#[test]
fn a_mount_covers_its_root_or_one_claim() {
	let mut world = World::new();
	let relay = world.node(9, true);
	for path in ["a/b/own", "target/b/show", "one", "one/below"] {
		claim(&relay, path);
	}
	let told = |world: &mut World, attach: Attach| {
		let node = world.node(rand_id(), false);
		let server = |_: &Request<Session>| {
			(Config::new().with_node(node_id(9)))
				.with_grant(Grant::all())
				.with_service(Service::Moq, attach)
		};
		let pair = world.link(on(Service::Moq, &node), server);
		last(serve(&pair.client.service(Service::Moq).unwrap()))
	};
	let attach = Attach::new(relay.clone()).with_root(path("a/b"));
	let above = attach.clone().with_mount(Mount::new(path("a"), path("target")));
	assert_eq!(told(&mut world, above), [live("show", 1)]);
	let one = attach
		.clone()
		.with_mount(Mount::new(path("a/b/c"), path("one")).with_exact(true));
	assert_eq!(told(&mut world, one), [live("c", 1), live("own", 1)]);
	assert_eq!(told(&mut world, attach.with_excluded([path("a")])), []);
}

/// Two relays exchange claims alone where one is a client of the other or is shown less than all.
#[test]
fn a_view_exchanges_no_routes() {
	for (edit, routes) in [
		((|attach| attach) as fn(Attach) -> Attach, true),
		(|attach| attach.with_excluded([path("x")]), false),
		(|attach| attach.with_mount(Mount::new(path("x"), path("y"))), false),
		(|attach| attach.with_root(path("a")), false),
		(|attach| attach.with_view_local(true), false),
		(|attach| attach.with_local(true), false),
		(|attach| attach.with_routes(false), false),
	] {
		let mut world = World::new();
		let [a, b] = [1, 2].map(|id| world.node(id, true));
		claim(&a, "a/show");
		let relay = |id, attach| {
			(Config::new().with_node(node_id(id)))
				.with_grant(Grant::all())
				.with_service(Service::Moq, attach)
		};
		let pair = world.link(relay(1, edit(Attach::new(a))), |_| relay(2, Attach::new(b)));
		let seen = serve(&pair.server.service(Service::Moq).unwrap());
		assert!(
			matches!(&seen[..], [Seen::Live(_, named, _)] if named.is_some() == routes),
			"{seen:?}"
		);
	}
}

/// A claim the service would not take reaches nobody, whatever grant covers it.
#[test]
fn a_claim_not_taken_reaches_nobody() {
	#[derive(Default)]
	struct Refused(AtomicU64);
	impl kixel_net::route::Stats for Refused {
		fn refuse_looped(&self, _: u64) {}
		fn refuse_scoped(&self, count: u64) {
			self.0.fetch_add(count, Ordering::Relaxed);
		}
		fn route_changed(&self, _: u64) {}
	}

	let mut world = World::new();
	let relay = world.node(9, true);
	let refused = Arc::new(Refused::default());
	let attach = Attach::new(relay.clone())
		.with_root(path("room"))
		.with_takes(|at| !at.has_prefix(&path("room/stats")))
		.with_stats(refused.clone());
	let server = |attach: Attach| {
		(Config::new().with_node(node_id(9)))
			.with_grant(Grant::all())
			.with_service(Service::Moq, attach)
	};
	let [publisher, viewer] = [1, 2].map(|id| world.node(id, false));
	for path in ["show", "stats", "stats/x"] {
		claim(&publisher, path);
	}
	let publisher = world.link(on(Service::Moq, &publisher), |_| server(attach));
	let viewer = world.link(on(Service::Moq, &viewer), |_| server(Attach::new(relay)));
	let [near, far] = [&viewer.client, &publisher.server].map(|link| link.service(Service::Moq).unwrap());
	assert_eq!(serve(&far), [live("room/show", 1)]);
	assert_eq!(serve(&near), [live("room/show", 2)]);
	assert_eq!(refused.0.load(Ordering::Relaxed), 2);

	// Nor does a grant that comes to cover it file it.
	let publish = |to: &str| Grant::all().with_publish(prefix(to));
	for grant in [publish("stats"), Grant::all()] {
		publisher.server.grant(grant);
		world.settle();
	}
	assert_eq!(last(serve(&near)), [live("room/show", 2)]);
}
