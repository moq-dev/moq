use std::time::Duration;

use kixel_net::{
	Rate,
	goaway::Goaway,
	link::{self, CloseCode, Config, Error, Service},
	transport::memory,
};

use crate::support::*;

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
