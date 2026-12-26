use std::time::Duration;

use kixel_net::{
	Prefix, Prefixes,
	auth::Grant,
	clock::EPOCH,
	link::{self, CloseCode, Config, Credential, Error, Limits, Refusal, Service, Verdict},
	transport::memory,
};

use crate::support::*;

fn credential(text: &str) -> Credential {
	Credential::new(text.as_bytes().to_vec()).unwrap()
}

fn prefix(path: &str) -> Prefixes {
	Prefixes::from(path.parse::<Prefix>().unwrap())
}

/// Either end presents opaque bytes, and grants what it makes of the other's.
#[test]
fn both_ends_present_and_grant() {
	let mut world = World::new();
	let client = Config::new().with_credential(credential("client"));
	let pair = world.link(client, |request| {
		assert_eq!(request.peer().credential, Some(credential("client")));
		Config::new()
			.with_credential(credential("server"))
			.with_grant(Grant::default().with_dial(prefix("a")))
	});
	let peer = ready(pair.client.poll_peer(&noop())).unwrap();
	assert_eq!(peer.credential, Some(credential("server")));
	assert_eq!(pair.client.granted(), Grant::default().with_dial(prefix("a")));
	// The client has yet to decide, so the server has heard nothing.
	assert!(pair.server.poll_granted_changed(&noop(), None).is_pending());
	pair.client.grant(Grant::default().with_accept(prefix("b")));
	world.settle();
	let granted = ready(pair.server.poll_granted_changed(&noop(), None)).unwrap();
	assert_eq!(granted, Grant::default().with_accept(prefix("b")));
	assert_eq!(pair.client.issued(), granted);
}

/// Whoever runs a service learns that this end decided, even to grant nothing.
#[test]
fn deciding_to_grant_nothing_is_a_decision() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new().with_grant(Grant::default()));
	assert!(
		ready(pair.server.poll_decided(&noop())).is_ok(),
		"decided as it accepted"
	);
	let (flag, waiter) = Flag::waiter();
	assert!(pair.client.poll_decided(&waiter).is_pending());
	pair.client.grant(Grant::default());
	assert!(flag.take(), "nothing woke it");
	assert!(ready(pair.client.poll_decided(&waiter)).is_ok());
}

/// Each verb crosses the wire as itself, whichever others come with it.
#[test]
fn a_grant_keeps_each_verb_over_the_wire() {
	let push = Grant::default().with_push(prefix("p"));
	let listen = Grant::default().with_listen(prefix("l"));
	let every = Grant::default()
		.with_publish(prefix("a"))
		.with_subscribe(prefix("b"))
		.with_dial(prefix("c"))
		.with_accept(prefix("d"))
		.with_push(prefix("e"))
		.with_listen(prefix("f"));
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new().with_grant(Grant::default()));
	for grant in [push, listen, every, Grant::all()] {
		pair.server.grant(grant.clone());
		world.settle();
		assert_eq!(pair.client.granted(), grant);
	}
}

/// The path the client dials reaches the server before it answers, and shows no token in a log.
#[test]
fn a_server_hears_the_path() {
	let mut world = World::new();
	world.link(Config::new().with_path("/room?jwt=x"), |request| {
		assert_eq!(request.path(), Some("/room?jwt=x"));
		assert!(format!("{request:?}").contains("/room") && !format!("{request:?}").contains("jwt"));
		Config::new()
	});
	// An empty one names none.
	for config in [Config::new(), Config::new().with_path("")] {
		world.link(config, |request| {
			assert_eq!(request.path(), None);
			Config::new()
		});
	}
}

/// Further credentials add to what the connection's earns, each until either end lets it go.
#[test]
fn credentials_add_up_and_come_and_go() {
	let mut world = World::new();
	let grant = |path: &str| Grant::default().with_subscribe(prefix(path));
	let pair = world.link(Config::new(), |_| Config::new().with_grant(grant("base")));
	let presented = [credential("x"), credential("y"), credential("z")].map(|bytes| pair.client.present(bytes));
	world.settle();
	let [x, y, z] = [(); 3].map(|()| ready(pair.server.poll_auth(&noop())).unwrap());
	assert_eq!(x.credential(), &credential("x"));
	let x = x.grant(grant("x"));
	let _y = y.grant(grant("y"));
	z.refuse(Refusal::new(CloseCode::UNAUTHORIZED, "no z"));
	world.settle();
	let all = |paths: &[&str]| Grant::union(&paths.iter().map(|path| grant(path)).collect::<Vec<_>>());
	assert_eq!(pair.client.granted(), all(&["base", "x", "y"]));
	assert_eq!(pair.server.issued(), all(&["base", "x", "y"]));
	let refused = ready(presented[2].poll_verdict(&noop(), None)).unwrap();
	assert_eq!(refused, Verdict::Refused(Refusal::new(CloseCode::UNAUTHORIZED, "no z")));

	// Re-granted in place.
	x.grant(grant("x2"));
	world.settle();
	assert_eq!(pair.client.granted(), all(&["base", "x2", "y"]));
	// Revoked by the end that granted it.
	drop(x);
	world.settle();
	assert_eq!(pair.client.granted(), all(&["base", "y"]));
	assert!(matches!(
		ready(presented[0].poll_verdict(&noop(), None)).unwrap(),
		Verdict::Refused(_)
	));
	// Withdrawn by the end that presented it.
	drop(presented);
	world.settle();
	assert_eq!(pair.server.issued(), all(&["base"]));
}

/// Whoever decides on a link can do so without its transport, and without keeping it open.
#[test]
fn a_link_is_decided_apart_from_its_transport() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new());
	let control = pair.server.control();
	control.grant(Grant::default().with_dial(prefix("a")));
	let presented = pair.client.present(credential("x"));
	world.settle();
	assert_eq!(pair.client.granted(), Grant::default().with_dial(prefix("a")));
	let issued = ready(control.poll_auth(&noop()))
		.unwrap()
		.grant(Grant::default().with_dial(prefix("x")));
	#[cfg(feature = "async")]
	let mut withdrawn = std::pin::pin!(issued.withdrawn());
	assert!(issued.poll_withdrawn(&noop()).is_pending());
	drop(presented);
	world.settle();
	assert!(issued.poll_withdrawn(&noop()).is_ready());
	#[cfg(feature = "async")]
	assert!(noop().poll_future(withdrawn.as_mut()).is_ready());

	let _presented = pair.client.present(credential("y"));
	world.settle();
	let asking = ready(control.poll_auth(&noop())).unwrap();
	assert!(asking.poll_withdrawn(&noop()).is_pending() && control.poll_closed(&noop()).is_pending());
	drop(pair.server);
	world.settle();
	assert!(asking.poll_withdrawn(&noop()).is_ready());
	assert!(matches!(
		ready(control.poll_closed(&noop())),
		Error::Closed {
			code: CloseCode::NO_ERROR,
			..
		}
	));
}

/// A grant that expires earns nothing past its time, on both ends, and a fresh one does again.
#[test]
fn a_grant_lapses() {
	let mut world = World::new();
	let expires = EPOCH + Duration::from_secs(60);
	let grant = Grant::default().with_dial(prefix("a"));
	let pair = world.link(Config::new(), |_| {
		Config::new().with_grant(grant.clone().with_expires(expires))
	});
	assert_eq!(pair.client.granted().dial, prefix("a"));
	assert!(pair.client.granted().expires.is_some());
	world.pass(Duration::from_secs(50));
	assert_eq!(pair.server.issued().dial, prefix("a"));
	world.pass(Duration::from_secs(20));
	assert_eq!(pair.server.issued(), Grant::default());
	assert_eq!(pair.client.granted(), Grant::default());
	assert!(world.ended(pair.client_driver).is_none() && world.ended(pair.server_driver).is_none());
}

/// More credentials than an end takes at once cost the peer its link.
#[test]
fn credentials_are_bounded() {
	let mut world = World::new();
	let pair = world.link(Config::new(), |_| Config::new());
	let _presented: Vec<_> = (0..20)
		.map(|at| pair.client.present(credential(&at.to_string())))
		.collect();
	world.settle();
	assert!(matches!(world.ended(pair.server_driver), Some(Error::TooMany(_))));
	assert!(matches!(
		world.ended(pair.client_driver),
		Some(Error::Closed {
			code: CloseCode::TOO_MANY_REQUESTS,
			..
		})
	));
}

/// The bound counts what the peer presents beyond the credential in its SETUP.
#[test]
fn the_connections_own_credential_is_free() {
	for bound in [0, 1] {
		let mut world = World::new();
		let mut limits = Limits::default();
		limits.credentials = bound;
		let pair = world.link(Config::new(), |_| Config::new().with_limits(limits));
		let mut presented: Vec<_> = (0..bound).map(|_| pair.client.present(credential("x"))).collect();
		world.settle();
		assert!(world.ended(pair.server_driver).is_none());
		presented.push(pair.client.present(credential("y")));
		world.settle();
		assert!(matches!(world.ended(pair.server_driver), Some(Error::TooMany(_))));
	}
}

/// Swapping one credential for another at the bound is within it, though both arrive at once.
#[test]
fn a_credential_is_replaced_at_the_bound() {
	let mut world = World::new();
	let mut limits = Limits::default();
	limits.credentials = 1;
	let pair = world.link(Config::new(), |_| Config::new().with_limits(limits));
	let mut presented = pair.client.present(credential("0"));
	for at in 1..4 {
		world.settle();
		drop(presented);
		presented = pair.client.present(credential(&at.to_string()));
	}
	world.settle();
	assert!(world.ended(pair.server_driver).is_none());
}

/// A server turns a client away before the link starts.
#[test]
fn a_request_is_refused() {
	let mut world = World::new();
	let (near, far) = memory::pair(memory::Config::default());
	let config = edge(&mut world, &[Service::Stream]);
	let (client, driver) = link::connect(near, config, world.now()).unwrap();
	let driver = world.drive(driver);
	world.settle();
	let request = ready(link::Accept::new(far).poll_request(&noop())).unwrap();
	request.refuse(Refusal::new(CloseCode::MALFORMED_CREDENTIAL, "who?"));
	world.settle();
	let refused = |err: &Error| matches!(err, Error::Closed { code: CloseCode::MALFORMED_CREDENTIAL, reason, .. } if reason == "who?");
	assert!(refused(world.ended(driver).unwrap()));
	assert!(refused(&ready(client.poll_closed(&noop()))));
	assert!(refused(
		&ready(client.service(Service::Stream).unwrap().poll_accept_bi(&noop()))
			.err()
			.unwrap()
	));
}

/// A grant longer than any message is refused, rather than sent for the peer to
/// close the link over.
#[test]
fn a_grant_too_long_to_send_is_refused() {
	let mut world = World::new();
	// Each prefix fits a path, but no message holds them all.
	let long: Prefixes = (0..20)
		.map(|i| format!("{i}/{}", "a".repeat(4000)).parse::<Prefix>().unwrap())
		.collect();
	let pair = world.link(Config::new(), |_| {
		Config::new().with_grant(Grant::default().with_dial(long))
	});
	assert_eq!(pair.server.issued(), Grant::default());
	assert_eq!(pair.client.granted(), Grant::default());
	assert!(world.ended(pair.client_driver).is_none() && world.ended(pair.server_driver).is_none());
}
