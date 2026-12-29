//! Which of several ends that claim a path alike takes a dial, and what becomes of it where one
//! has no room.

use std::{collections::BTreeMap, time::Duration};

use bytes::Bytes;
use kio::clock::sim;
use kixel_net::{
	link::ResetCode,
	stream::{Acceptor, Claim, Dialed, Error, Port, RecvStream, RefuseCode, SendStream, Switch},
	transport::poll::{RecvStream as _, SendStream as _},
};

use crate::stream::support::*;

/// Accept at `svc` as `name`.
fn serve(switch: &Switch, name: &str) -> Acceptor {
	switch
		.accept(Claim::new(path("svc")).with_identity(identity(name)))
		.unwrap()
}

/// Accept every tunnel for good, noting in `took` who did.
fn hold(switch: &Switch, name: &'static str, took: &kio::Shared<Vec<&'static str>>) -> sim::JoinHandle<()> {
	let (acceptor, took) = (serve(switch, name), took.clone());
	sim::spawn(async move {
		let mut held = Vec::new();
		loop {
			held.push(acceptor.accept().await.accept());
			took.lock().push(name);
		}
	})
}

/// Refuse every tunnel for want of room once its first `read` bytes came, noting in `took` who did.
fn full(
	switch: &Switch,
	name: &'static str,
	first: usize,
	took: &kio::Shared<Vec<&'static str>>,
) -> sim::JoinHandle<()> {
	let (acceptor, took) = (serve(switch, name), took.clone());
	sim::spawn(async move {
		loop {
			let mut incoming = acceptor.accept().await;
			read(incoming.recv(), first).await;
			took.lock().push(name);
			incoming.refuse(RefuseCode::NO_CAPACITY);
		}
	})
}

/// Both of a dialer's streams, once accepted.
async fn accepted(mut near: Dialed) -> Result<(SendStream, RecvStream), Error> {
	let recv = near.answer.accepted().await?;
	Ok((near.send, recv))
}

const NO_CAPACITY: Error = Error::Refused(RefuseCode::NO_CAPACITY);

/// A client of relay `a`, which reaches `b` and `c` as cheaply as each other.
async fn fork() -> (Port, [Switch; 3], impl Sized) {
	let (edge, a, b, c) = (end(), relay(1), relay(2), relay(3));
	let first = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
	let second = connect(Side::mesh(&a), Side::mesh(&b)).await;
	let third = connect(Side::mesh(&a), Side::mesh(&c)).await;
	(first.0.port.clone(), [a, b, c], (edge, first, second, third))
}

/// Tunnels spread over ends behind different relays, close to evenly while they last, and the
/// same way when the run is replayed.
#[test]
fn dials_spread_over_ends_that_rank_alike() {
	const NAMES: [&str; 4] = ["b1", "b2", "c1", "c2"];
	const DIALS: usize = 80;
	let run = |seed| {
		sim::run_seeded(seed, async {
			let (client, [_a, b, c], _links) = fork().await;
			let took = kio::Shared::new(Vec::new());
			let _ends: Vec<_> = [&b, &b, &c, &c]
				.into_iter()
				.zip(NAMES)
				.map(|(at, name)| hold(at, name, &took))
				.collect();
			settle().await;
			let mut held = Vec::new();
			for _ in 0..DIALS {
				held.push(accepted(client.dial(dial("svc")).unwrap()).await.unwrap());
			}
			took.lock().clone()
		})
	};
	let took = run(7);
	let mut counts = BTreeMap::new();
	for name in &took {
		*counts.entry(*name).or_insert(0) += 1;
	}
	for name in NAMES {
		let count = counts.get(name).copied().unwrap_or(0);
		assert!((15..=25).contains(&count), "{counts:?}");
	}
	assert_eq!(run(7), took);
	assert_ne!(run(8), took);
}

/// The end with fewer tunnels takes a dial until it has as many, and one that ended counts no more.
#[test]
fn a_dial_prefers_the_less_loaded_end() {
	sim::run(async {
		let (client, [a, b, c], _links) = fork().await;
		let took = kio::Shared::new(Vec::new());
		let (_b, _c) = (hold(&b, "b", &took), hold(&c, "c", &took));
		settle().await;
		// Those that name an end count too.
		let mut on_b = Vec::new();
		for _ in 0..3 {
			let named = dial("svc").with_identity(identity("b"));
			on_b.push(accepted(client.dial(named).unwrap()).await.unwrap());
		}
		let mut on_c = Vec::new();
		for _ in 0..3 {
			on_c.push(accepted(client.dial(dial("svc")).unwrap()).await.unwrap());
		}
		assert_eq!(*took.lock(), ["b", "b", "b", "c", "c", "c"]);

		on_b.clear();
		settle().await;
		took.lock().clear();
		// The relay's own dials choose, and are counted, as its client's are.
		for _ in 0..3 {
			on_b.push(accepted(a.dial(&dial("svc")).await.unwrap()).await.unwrap());
		}
		assert_eq!(*took.lock(), ["b"; 3]);
	});
}

/// A tunnel that ended counts no more, though its dialer still holds it.
#[test]
fn an_ended_tunnel_is_no_load() {
	sim::run(async {
		let a = relay(1);
		let took = kio::Shared::new(Vec::new());
		let at_a = serve(&a, "a");
		let mut ended = Vec::new();
		for _ in 0..3 {
			let near = a.dial(&dial("svc")).await.unwrap();
			drop(at_a.accept().await.accept());
			ended.push(accepted(near).await.unwrap());
		}
		let _b = hold(&a, "b", &took);
		let named = dial("svc").with_identity(identity("b"));
		let _held = accepted(a.dial(&named).await.unwrap()).await.unwrap();
		let near = a.dial(&dial("svc")).await.unwrap();
		let _far = at_a.accept().await.accept();
		accepted(near).await.unwrap();
	});
}

/// A dial that one end has no room for goes on to the next with the bytes that end read already,
/// and those sent since follow.
#[test]
fn a_full_end_hands_on_its_dial() {
	sim::run(async {
		let (client, [a, b, c], _links) = fork().await;
		let took = kio::Shared::new(Vec::new());
		let _full = full(&b, "b", 5, &took);
		let _ends = echo(serve(&c, "c"));
		settle().await;
		for own in [false, true].into_iter().cycle().take(40) {
			let mut near = match own {
				true => a.dial(&dial("svc")).await.unwrap(),
				false => client.dial(dial("svc")).unwrap(),
			};
			write(&mut near.send, "hello").await;
			kio::clock::sleep(HOP).await;
			write(&mut near.send, " world").await;
			near.send.finish().unwrap();
			let (_send, mut recv) = accepted(near).await.unwrap();
			assert_eq!(read_all(&mut recv).await.unwrap(), b"hello world");
		}
		assert!(!took.lock().is_empty(), "every dial happened on the end with room");
	});
}

/// Where the ends are right here, too.
#[test]
fn a_full_end_beside_another_hands_on_its_dial() {
	sim::run(async {
		let a = relay(1);
		let took = kio::Shared::new(Vec::new());
		let _full = full(&a, "a", 5, &took);
		let _end = echo(serve(&a, "b"));
		while took.lock().is_empty() {
			let mut near = a.dial(&dial("svc")).await.unwrap();
			write(&mut near.send, "hello").await;
			near.send.finish().unwrap();
			let (_send, mut recv) = accepted(near).await.unwrap();
			assert_eq!(read_all(&mut recv).await.unwrap(), b"hello");
		}
	});
}

/// The dialer hears that there is no room once every end said so, each of them asked once.
#[test]
fn a_dial_no_end_has_room_for_is_refused() {
	sim::run(async {
		let (client, [_a, b, c], _links) = fork().await;
		let took = kio::Shared::new(Vec::new());
		let _full = [
			full(&b, "b1", 1, &took),
			full(&b, "b2", 1, &took),
			full(&c, "c1", 1, &took),
		];
		settle().await;
		let mut near = client.dial(dial("svc")).unwrap();
		write(&mut near.send, "x").await;
		assert_eq!(accepted(near).await.unwrap_err(), NO_CAPACITY);
		took.lock().sort_unstable();
		assert_eq!(*took.lock(), ["b1", "b2", "c1"]);
	});
}

/// However many ends have no room, one dial asks no more than 16.
#[test]
fn a_dial_asks_a_bounded_number_of_ends() {
	sim::run(async {
		let a = relay(1);
		let acceptors: Vec<_> = (0..40).map(|at| serve(&a, &at.to_string())).collect();
		let mut near = a.dial(&dial("svc")).await.unwrap();
		let mut asked = 0;
		while let Some(incoming) =
			acceptors
				.iter()
				.find_map(|acceptor| match acceptor.poll_accept(&kio::Waiter::noop()) {
					std::task::Poll::Ready(incoming) => Some(incoming),
					std::task::Poll::Pending => None,
				}) {
			asked += 1;
			incoming.refuse(RefuseCode::NO_CAPACITY);
		}
		assert_eq!(asked, 16);
		assert_eq!(near.answer.accepted().await.unwrap_err(), NO_CAPACITY);
	});
}

/// Only want of room sends a dial elsewhere, and never one that names its end, nor to an end that
/// costs more.
#[test]
fn other_refusals_are_final() {
	sim::run(async {
		let (client, [a, b, c], _links) = fork().await;
		let far = relay(4);
		let _dear = connect(Side::mesh(&a).cost(9), Side::mesh(&far).cost(9)).await;
		let (at_b, at_c, at_far) = (serve(&b, "b"), serve(&c, "c"), serve(&far, "far"));
		settle().await;
		let ends = [&at_b, &at_c];
		let next = async || {
			kio::wait(|waiter| {
				let polls = ends.map(|end| end.poll_accept(waiter));
				(polls.into_iter())
					.find(|poll| poll.is_ready())
					.unwrap_or(std::task::Poll::Pending)
			})
			.await
		};

		let unwelcome = RefuseCode(0x40);
		let near = client.dial(dial("svc")).unwrap();
		next().await.refuse(unwelcome);
		assert_eq!(accepted(near).await.unwrap_err(), Error::Refused(unwelcome));

		let near = client.dial(dial("svc").with_identity(identity("b"))).unwrap();
		at_b.accept().await.refuse(RefuseCode::NO_CAPACITY);
		assert_eq!(accepted(near).await.unwrap_err(), NO_CAPACITY);

		let near = client.dial(dial("svc")).unwrap();
		next().await.refuse(RefuseCode::NO_CAPACITY);
		next().await.refuse(RefuseCode::NO_CAPACITY);
		assert_eq!(accepted(near).await.unwrap_err(), NO_CAPACITY);
		settle().await;
		for end in [&at_b, &at_c, &at_far] {
			assert!(end.poll_accept(&kio::Waiter::noop()).is_pending(), "asked again");
		}
	});
}

/// A dial whose bytes no longer fit the relay's buffer cannot start over, and one that was accepted
/// or whose dialer left does not.
#[test]
fn a_dial_past_starting_over_stays_where_it_went() {
	sim::run(async {
		let (edge, a) = (end(), relay(1));
		let small = limits(8, 1000);
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice")).limits(small)).await;
		let ends = [serve(&a, "a"), serve(&a, "b")];
		let next = async || {
			kio::wait(|waiter| {
				let polls = [0, 1].map(|at| ends[at].poll_accept(waiter));
				(polls.into_iter())
					.find(|poll| poll.is_ready())
					.unwrap_or(std::task::Poll::Pending)
			})
			.await
		};
		let mut near = client.port.dial(dial("svc")).unwrap();
		write_all(&mut near.send, Bytes::from(vec![7; 5000])).await.unwrap();
		let mut incoming = next().await;
		read(incoming.recv(), 3000).await;
		incoming.refuse(RefuseCode::NO_CAPACITY);
		assert_eq!(accepted(near).await.unwrap_err(), NO_CAPACITY);

		// The dialer hears at once of one that takes the tunnel and reads none of it.
		let near = client.port.dial(dial("svc")).unwrap();
		let mut incoming = next().await;
		incoming.recv().stop(9);
		let _far = incoming.accept();
		let (send, _recv) = accepted(near).await.unwrap();
		assert_eq!(send.closed().await, Err(Error::Stopped(ResetCode(9))));

		// Every byte is still here, but nobody awaits the answer.
		let mut near = client.port.dial(dial("svc")).unwrap();
		write(&mut near.send, "all").await;
		near.send.finish().unwrap();
		let mut incoming = next().await;
		assert_eq!(read_all(incoming.recv()).await.unwrap(), b"all");
		drop(near);
		settle().await;
		incoming.refuse(RefuseCode::NO_CAPACITY);
		settle().await;
		assert!(
			ends.iter()
				.all(|end| end.poll_accept(&kio::Waiter::noop()).is_pending())
		);
	});
}

/// A link with as many tunnels as it may carry has no room either, for any of the ends behind it,
/// however many those are.
#[test]
fn a_full_link_is_passed_over() {
	sim::run(async {
		let (a, b, c) = (relay(1), relay(2), relay(3));
		let _second = connect(Side::mesh(&a).limits(limits(0, 1000)), Side::mesh(&b)).await;
		let _third = connect(Side::mesh(&a), Side::mesh(&c)).await;
		let took = kio::Shared::new(Vec::new());
		let _behind: Vec<_> = (0..40).map(|at| serve(&b, &at.to_string())).collect();
		let _c = hold(&c, "c", &took);
		settle().await;
		let mut held = Vec::new();
		for _ in 0..10 {
			held.push(accepted(a.dial(&dial("svc")).await.unwrap()).await.unwrap());
		}
		assert_eq!(*took.lock(), ["c"; 10]);
	});
}

/// A relay that never sent an end that is full elsewhere a tunnel asks it once in a while, rather
/// than on every dial, and no longer once it takes one.
#[test]
fn a_full_end_costs_few_round_trips() {
	sim::run(async {
		let (client, [_a, b, c], _links) = fork().await;
		let took = kio::Shared::new(Vec::new());
		let full = full(&b, "b", 0, &took);
		let _c = hold(&c, "c", &took);
		settle().await;
		let mut held = Vec::new();
		let start = kio::clock::now();
		for _ in 0..100 {
			held.push(accepted(client.dial(dial("svc")).unwrap()).await.unwrap());
		}
		assert!(kio::clock::now().saturating_duration_since(start) < Duration::from_secs(10));
		let asked = took.lock().iter().filter(|name| **name == "b").count();
		assert_eq!(asked, 1);

		// Another end takes over its Identity there, which has room.
		full.abort();
		settle().await;
		took.lock().clear();
		let _b = hold(&b, "b", &took);
		settle().await;
		held.push(accepted(client.dial(dial("svc")).unwrap()).await.unwrap());
		assert_eq!(*took.lock(), ["b"], "the less loaded");
	});
}

/// A link that is full says nothing of the ends behind it, which take dials as soon as it has room.
#[test]
fn a_full_link_marks_no_end() {
	sim::run(async {
		let (a, b, c) = (relay(1), relay(2), relay(3));
		let _second = connect(Side::mesh(&a).limits(limits(1, 1000)), Side::mesh(&b)).await;
		let _third = connect(Side::mesh(&a), Side::mesh(&c)).await;
		let took = kio::Shared::new(Vec::new());
		let _ends = [hold(&b, "b1", &took), hold(&b, "b2", &took), hold(&c, "c", &took)];
		settle().await;
		let fills = a.dial(&dial("svc").with_identity(identity("b2"))).await.unwrap();
		let fills = accepted(fills).await.unwrap();
		let mut held = Vec::new();
		for _ in 0..20 {
			held.push(accepted(a.dial(&dial("svc")).await.unwrap()).await.unwrap());
		}
		assert_eq!(took.lock()[1..], ["c"; 20]);
		drop(fills);
		settle().await;
		took.lock().clear();
		// The link carries one at a time.
		for _ in 0..20 {
			drop(accepted(a.dial(&dial("svc")).await.unwrap()).await.unwrap());
			settle().await;
		}
		assert!(took.lock().contains(&"b1"), "{took:?}");
	});
}
