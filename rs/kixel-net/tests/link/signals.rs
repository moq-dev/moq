//! What a link says of itself: whether closing it would cut anything, and whether it has heard
//! all the peer had to say.

use kixel_net::{
	auth::Grant,
	link::{Attach, CloseCode, Config, Service},
	route::relay::Edit,
};

use crate::support::*;

/// The work of a link is under way from the first thing started until the last one ends, whichever
/// handle counted it, and whoever waits hears of both.
#[test]
fn work_is_under_way_until_all_of_it_ends() {
	let mut world = World::new();
	let (client, server) = (edge(&mut world, &[Service::Moq]), edge(&mut world, &[Service::Moq]));
	let pair = world.link(client, |_| server);
	let work = pair.client.work();
	ready(work.poll_idle(&noop()));
	assert!(work.poll_idle_changed(&noop(), true).is_pending());

	let (woken, waiter) = Flag::waiter();
	assert!(work.poll_idle_changed(&waiter, true).is_pending());
	let first = work.start();
	assert!(woken.take());
	assert!(!ready(work.poll_idle_changed(&noop(), true)));

	let second = pair.client.clone().work().clone().start();
	assert!(work.poll_idle(&waiter).is_pending());
	drop(first);
	assert!(work.poll_idle(&waiter).is_pending());
	woken.take();
	drop(second);
	assert!(woken.take());
	ready(work.poll_idle(&noop()));
	assert!(ready(work.poll_idle_changed(&noop(), false)));
	// The other end counts its own.
	let _busy = work.start();
	ready(pair.server.work().poll_idle(&noop()));
}

/// A service is synced once the peer sent every claim it held when first asked: not while nothing
/// is asked for, nor while the peer has yet to decide what this end may hear, and for good from
/// then on, whatever else is asked for.
#[test]
fn a_service_syncs_once_the_peer_told_what_it_held() {
	let show = || Edit {
		remove: Vec::new(),
		add: vec![path("show")],
	};
	for asks_late in [false, true] {
		let mut world = World::new();
		let [a, b] = [1, 2].map(|id| world.node(id, false));
		let held: Vec<String> = (0..300).map(|at| format!("show/{at}")).collect();
		held.iter().for_each(|path| claim(&b, path));
		let watch = show().add.into_iter().filter(|_| !asks_late);
		let client =
			(Config::new().with_grant(Grant::all())).with_service(Service::Moq, Attach::new(a).with_watch(watch));
		let pair = world.link(client, |_| Config::new().with_service(Service::Moq, Attach::new(b)));
		let near = pair.client.service(Service::Moq).unwrap();
		let (woken, waiter) = Flag::waiter();
		assert!(near.poll_synced(&waiter).is_pending(), "asks_late={asks_late}");
		assert!(serve(&near).is_empty());

		pair.server.grant(Grant::all());
		if asks_late {
			world.settle();
			assert!(near.poll_synced(&noop()).is_pending(), "synced with nothing asked");
			near.watch(show()).unwrap();
		}
		let (mut told, mut partly) = (0, false);
		while near.poll_synced(&noop()).is_pending() {
			told += serve(&near).len();
			partly |= told > 0;
			assert!(world.step(), "settled with claims left to hear");
		}
		assert!(woken.take());
		told += serve(&near).len();
		assert_eq!(told, held.len(), "asks_late={asks_late}");
		assert!(partly, "the claims came at once, which proves no order");

		near.watch(Edit {
			remove: Vec::new(),
			add: vec![path("more")],
		})
		.unwrap();
		ready(near.poll_synced(&noop()));
	}
}

/// A peer that says no more has nothing left to tell: one without the service, and one whose link
/// closed before it answered.
#[test]
fn a_service_the_peer_leaves_is_synced() {
	let mut world = World::new();
	let (client, server) = (edge(&mut world, &Service::ALL), edge(&mut world, &[Service::Stream]));
	let pair = world.link(client, |_| server);
	ready(pair.client.service(Service::Moq).unwrap().poll_synced(&noop()));

	let (client, node) = (edge(&mut world, &[Service::Moq]), world.node(rand_id(), false));
	let pair = world.link(client, |_| Config::new().with_service(Service::Moq, Attach::new(node)));
	let near = pair.client.service(Service::Moq).unwrap();
	let (woken, waiter) = Flag::waiter();
	assert!(near.poll_synced(&waiter).is_pending());
	pair.server.close(CloseCode::NO_ERROR, "");
	world.settle();
	assert!(woken.take());
	ready(near.poll_synced(&noop()));
}
