use std::time::Duration;

use kixel_net::{
	Rate,
	goaway::Goaway,
	link::{self, CloseCode, Config, Error, Service},
	transport::memory,
};

use crate::link::support::*;

/// GOAWAY tells the peer where to go and how long it has, and the deadline closes the link.
#[test]
fn goaway_redirects_and_closes() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new());
	let goaway = Goaway::redirect("https://elsewhere.example/").with_timeout(Some(Duration::from_secs(30)));
	pair.server.goaway(goaway.clone()).unwrap();
	assert!(
		matches!(pair.server.goaway(goaway.clone()), Err(Error::Goaway(_))),
		"at most once"
	);
	assert!(
		matches!(pair.client.goaway(goaway.clone()), Err(Error::Goaway(_))),
		"a client names nowhere"
	);
	world.settle();
	assert_eq!(ready(pair.client.draining().poll(&noop())).unwrap(), goaway);
	world.pass(Duration::from_secs(29));
	assert!(world.ended(pair.client_driver).is_none());
	world.pass(Duration::from_secs(2));
	for driver in [pair.client_driver, pair.server_driver] {
		assert!(matches!(
			world.ended(driver),
			Some(Error::Closed {
				code: CloseCode::GOAWAY_TIMEOUT,
				..
			})
		));
	}
}

/// Each end reads what the other runs, and one that names nothing says so.
#[test]
fn each_end_names_its_implementation() {
	let mut world = World::new();
	let longest = "x".repeat(1024);
	for (client, server) in [("app/1 lib/2", ""), ("", &longest), ("", "")] {
		let pair = world.link(Config::new().with_implementation(client), |request| {
			assert_eq!(request.peer().implementation.as_deref().unwrap_or_default(), client);
			Config::new().with_implementation(server)
		});
		for (link, named) in [(&pair.server, client), (&pair.client, server)] {
			let peer = ready(link.poll_peer(&noop())).unwrap();
			assert_eq!(peer.implementation.as_deref(), (!named.is_empty()).then_some(named));
		}
	}
}

/// An implementation no SETUP carries fails the link of the end that names it.
#[test]
fn an_implementation_out_of_bounds_starts_no_link() {
	let world = World::new();
	for implementation in [String::new(), "x".repeat(1025)] {
		let mut config = Config::new();
		config.implementation = Some(implementation);
		let (near, _far) = memory::pair(Default::default());
		let dialed = link::connect(near, config.clone(), world.now());
		assert!(matches!(dialed.err(), Some(Error::Invalid(_))));

		let (near, far) = memory::pair(Default::default());
		let (_link, mut driver) = link::connect(near, Config::new(), world.now()).unwrap();
		driver.poll(world.now(), &noop()).unwrap();
		let request = ready(link::Accept::new(far).poll_request(&noop())).unwrap();
		assert!(matches!(request.ok(config, world.now()).err(), Some(Error::Invalid(_))));
	}
}

/// A client may go away too, and both may at once.
#[test]
fn both_ends_go_away() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new());
	pair.client.goaway(Goaway::new()).unwrap();
	pair.server.goaway(Goaway::new()).unwrap();
	world.settle();
	for link in [&pair.client, &pair.server] {
		assert_eq!(ready(link.draining().poll(&noop())).unwrap(), Goaway::new());
	}
	assert!(world.ended(pair.client_driver).is_none() && world.ended(pair.server_driver).is_none());
}

/// A server that never sends its SETUP loses the link rather than holding it forever.
#[test]
fn a_silent_server_times_out() {
	let mut world = World::new();
	let (near, _far) = memory::pair(memory::Config::default());
	let (client, driver) = link::connect(near, Config::new(), world.now()).unwrap();
	let driver = world.drive(driver);
	world.pass(Duration::from_secs(9));
	assert!(world.ended(driver).is_none());
	world.pass(Duration::from_secs(2));
	assert!(matches!(world.ended(driver), Some(Error::Timeout(_))));
	assert!(matches!(ready(client.poll_closed(&noop())), Error::Timeout(_)));
}

/// A link lives as long as any of its handles, and a driver dropped early ends it for both.
#[test]
fn handles_and_drivers_own_the_link() {
	let mut world = World::new();
	let client = edge(&mut world, &[Service::Stream]);
	let server = edge(&mut world, &[Service::Stream]);
	let pair = world.link(client, |_| server);
	let service = pair.client.service(Service::Stream).unwrap();
	drop(pair.client);
	world.settle();
	assert!(world.ended(pair.client_driver).is_none(), "a service holds the link");
	drop(service);
	world.settle();
	for driver in [pair.client_driver, pair.server_driver] {
		assert!(matches!(
			world.ended(driver),
			Some(Error::Closed {
				code: CloseCode::NO_ERROR,
				..
			})
		));
	}

	// Nor does a downgraded handle hold it, nor a service from one.
	let [client, server] = [(); 2].map(|()| edge(&mut world, &[Service::Stream]));
	let pair = world.link(client, |_| server);
	let weak = pair.client.downgrade();
	let service = weak.service(Service::Stream).unwrap();
	assert!(weak.poll_closed(&noop()).is_pending());
	drop(pair.client);
	world.settle();
	assert!(matches!(world.ended(pair.client_driver), Some(Error::Closed { .. })));
	assert!(matches!(ready(weak.poll_closed(&noop())), Error::Closed { .. }));
	assert!(matches!(
		ready(service.poll_accept_uni(&noop())),
		Err(Error::Closed { .. })
	));

	let pair = world.link(Config::new(), |_| Config::new());
	world.cancel(pair.client_driver);
	assert!(matches!(ready(pair.client.poll_closed(&noop())), Error::Cancelled));
	world.settle();
	assert!(matches!(ready(pair.server.poll_closed(&noop())), Error::Closed { .. }));
}

/// Asking for PROBE of a transport that measures nothing reports nothing, and costs no link.
#[test]
fn a_probe_of_nothing_says_nothing() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new());
	pair.client.probe(Some(Rate::from_bps(1_000_000)));
	world.pass(Duration::from_secs(1));
	assert!(pair.client.poll_report(&noop(), None).is_pending());
	pair.client.probe(None);
	world.settle();
	assert!(world.ended(pair.client_driver).is_none() && world.ended(pair.server_driver).is_none());
}
