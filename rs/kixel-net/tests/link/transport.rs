//! A service as a session of its own, and what outlives its link.

use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use kixel_net::{
	auth::Grant,
	link::{Attach, Attached, Config, Error, Service, TransportError},
	route::{
		Node,
		node::{Gone, Orphan, Output},
		relay::Edit,
	},
	transport::{
		Error as _,
		memory::Session,
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
};

use crate::link::support::*;

fn on(node: &Node) -> Attach {
	Attach::new(node.clone())
}

fn moq(node: &Node) -> Config {
	(Config::new().with_grant(Grant::all())).with_service(Service::Moq, on(node))
}

/// Streams and datagrams cross with their types in place both ways, whichever side reads them
/// as a session, and those of another service never show.
#[test]
fn a_service_is_a_session_of_its_own() {
	let mut world = World::new();
	let services = [Service::Stream, Service::Moq];
	let client = edge(&mut world, &services);
	let server = edge(&mut world, &services);
	let pair = world.link(client, |_| server);
	let [near, far] = [&pair.client, &pair.server].map(|link| link.service(Service::Moq).unwrap());
	let session = near.transport();
	let mut other = ready(
		(pair.server.service(Service::Stream).unwrap())
			.open_bi(0x10)
			.unwrap()
			.poll_open(&noop()),
	)
	.unwrap();
	ready(other.0.poll_write(&noop(), b"tunnel")).unwrap();

	// Out: the caller writes the type, and the peer's service takes it off.
	let (mut send, _recv) = ready(session.poll_open_bi(&noop(), Default::default())).unwrap();
	ready(send.poll_write(&noop(), b"\x22ask")).unwrap();
	let mut uni = ready(session.poll_open_uni(&noop(), Default::default())).unwrap();
	ready(uni.poll_write(&noop(), b"\x20group")).unwrap();
	session
		.send_datagram_buf(&mut Bytes::from_static(b"\x20gram"), Default::default())
		.unwrap();
	world.settle();
	let (typ, (_send, mut recv)) = ready(far.poll_accept_bi(&noop())).unwrap();
	let chunk = ready(recv.poll_read_chunk(&noop(), usize::MAX)).unwrap().unwrap();
	assert_eq!((typ, &chunk[..]), (0x22, &b"ask"[..]));
	let (typ, mut recv) = ready(far.poll_accept_uni(&noop())).unwrap();
	let chunk = ready(recv.poll_read_chunk(&noop(), usize::MAX)).unwrap().unwrap();
	assert_eq!((typ, &chunk[..]), (0x20, &b"group"[..]));
	let (context, payload) = ready(far.poll_recv_datagram(&noop())).unwrap();
	assert_eq!((context, &payload[..]), (0x20, &b"gram"[..]));

	// In: the caller reads the type the peer's service put there.
	let mut bi = ready(far.open_bi(0x26).unwrap().poll_open(&noop())).unwrap();
	ready(bi.0.poll_write(&noop(), b"track")).unwrap();
	let mut uni = ready(far.open_uni(0x20).unwrap().poll_open(&noop())).unwrap();
	ready(uni.poll_write(&noop(), b"group")).unwrap();
	far.send_datagram(0x20, b"gram").unwrap();
	world.settle();
	let all = |recv: &mut <Session as kixel_net::transport::poll::Session>::RecvStream| {
		let mut all = Vec::new();
		while let std::task::Poll::Ready(chunk) = recv.poll_read_chunk(&noop(), usize::MAX) {
			all.extend_from_slice(&chunk.unwrap().unwrap());
		}
		all
	};
	assert_eq!(
		all(&mut ready(session.poll_accept_bi(&noop())).unwrap().1),
		b"\x26track"
	);
	assert_eq!(all(&mut ready(session.poll_accept_uni(&noop())).unwrap()), b"\x20group");
	assert_eq!(&ready(session.poll_recv_datagram(&noop())).unwrap()[..], b"\x20gram");
	assert!(session.poll_accept_bi(&noop()).is_pending());
}

/// Closing the session closes the link with its code, and either end says so.
#[test]
fn closing_the_session_closes_the_link() {
	let mut world = World::new();
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	let pair = world.link(moq(&a), |_| moq(&b));
	let [near, far] = [&pair.client, &pair.server].map(|link| link.service(Service::Moq).unwrap().transport());
	assert!(near.poll_closed(&noop()).is_pending());
	near.close(0x15, "done");
	world.settle();
	for session in [&near, &far] {
		let err = ready(session.poll_closed(&noop()));
		assert_eq!(err.session_error(), Some((0x15, "done".to_owned())), "{err:?}");
		assert!(ready(session.poll_open_uni(&noop(), Default::default())).is_err());
	}
	assert!(world.ended(pair.server_driver).is_some());
}

/// Where the peer runs no such service the session opens nothing, but lasts as long as the link,
/// which carries the others, and closes it.
#[test]
fn a_session_the_peer_lacks_lasts_as_long_as_the_link() {
	let mut world = World::new();
	let client = edge(&mut world, &[Service::Stream, Service::Moq]);
	let server = edge(&mut world, &[Service::Stream]);
	let pair = world.link(client, |_| server);
	let session = pair.client.service(Service::Moq).unwrap().transport();
	let ended = || {
		[
			session.poll_closed(&noop()).is_ready(),
			session.poll_accept_uni(&noop()).is_ready(),
			session.poll_accept_bi(&noop()).is_ready(),
			session.poll_recv_datagram(&noop()).is_ready(),
		]
	};
	assert_eq!(ended(), [false; 4]);
	assert!(matches!(
		ready(session.poll_open_uni(&noop(), Default::default())),
		Err(TransportError::Link(Error::NotSupported))
	));
	session.close(0x15, "done");
	world.settle();
	assert_eq!(ended(), [true; 4]);
	let err = ready(pair.server.poll_closed(&noop()));
	assert!(matches!(&err, Error::Closed { code, .. } if code.0 == 0x15), "{err:?}");
}

/// Counts the claims let go for each reason.
#[derive(Clone, Default)]
struct Left(Arc<AtomicUsize>);

impl Orphan for Left {
	fn release(self: Box<Self>, _: Gone) {
		self.0.fetch_add(1, Ordering::Relaxed);
	}
}

/// Serve everything `service` learned as something to leave behind.
fn served(service: &Attached<Session>) -> Vec<(kixel_net::route::NodeName, kixel_net::route::node::Broadcast)> {
	let mut served = Vec::new();
	while let std::task::Poll::Ready(Ok(Output::Serve {
		origin, path, identity, ..
	})) = service.poll_serve(&noop())
	{
		let broadcast = (path, identity);
		service.serving(origin, &broadcast, true);
		served.push((origin, broadcast));
	}
	served
}

/// A keeper gives its holder until it drops to leave behind what the closed link served, and
/// what it does not leave goes then.
#[test]
fn a_keeper_leaves_claims_behind_its_link() {
	for keep in [false, true] {
		let mut world = World::new();
		let [a, b] = [1, 2].map(|id| world.node(id, false));
		claim(&b, "left");
		claim(&b, "dropped");
		let pair = world.link(moq(&a), |_| moq(&b));
		let near = pair.client.service(Service::Moq).unwrap();
		let keeper = keep.then(|| near.keep().unwrap());
		assert_eq!(keep, near.keep().is_err(), "one at a time");
		let served = served(&near);
		assert_eq!(served.len(), 2);
		pair.server.close(kixel_net::link::CloseCode::NO_ERROR, "");
		world.settle();
		assert!(ready(near.poll_serve(&noop())).is_err());
		let left = Left::default();
		if let Some(keeper) = keeper {
			let (origin, broadcast) = (served.iter())
				.find(|(_, broadcast)| broadcast.0 == path("left"))
				.unwrap();
			keeper.orphan(*origin, broadcast, Box::new(left.clone()));
			assert_eq!(left.0.load(Ordering::Relaxed), 0);
			drop(keeper);
			// Shown until something else serves it, or for as long as nothing does.
			assert_eq!(left.0.load(Ordering::Relaxed), 0);
		}
		world.pass(LINGER);
		assert_eq!(left.0.load(Ordering::Relaxed), usize::from(keep));
	}
}

/// A prefix leaves the set this side waits on once the peer sent all it held within, and an
/// edit puts back what it adds.
#[test]
fn an_end_knows_what_it_has_yet_to_hear() {
	let mut world = World::new();
	let [a, b] = [1, 2].map(|id| world.node(id, false));
	claim(&b, "x/1");
	let mut client =
		(Config::new().with_grant(Grant::all())).with_service(Service::Moq, on(&a).with_watch([path("x")]));
	client.grant = Some(Grant::all());
	let mut server = moq(&b);
	// Decided later, and until then the peer is told nothing of its claims, nor that it has them.
	server.grant = None;
	let pair = world.link(client, |_| server);
	let near = pair.client.service(Service::Moq).unwrap();
	let first = ready(near.poll_unsynced(&noop(), None)).unwrap();
	assert_eq!(first, [path("x")].into());
	assert!(near.poll_unsynced(&noop(), Some(&first)).is_pending());
	pair.server.grant(Grant::all());
	world.settle();
	let synced = ready(near.poll_unsynced(&noop(), Some(&first))).unwrap();
	assert!(synced.is_empty());
	assert_eq!(serve(&near), [live("x/1", 1)]);
	near.watch(Edit {
		remove: Vec::new(),
		add: vec![path("y")],
	})
	.unwrap();
	let again = ready(near.poll_unsynced(&noop(), Some(&synced))).unwrap();
	assert_eq!(again, [path("y")].into());
	world.settle();
	assert!(ready(near.poll_unsynced(&noop(), Some(&again))).unwrap().is_empty());
	pair.server.close(kixel_net::link::CloseCode::NO_ERROR, "");
	world.settle();
	assert!(ready(near.poll_unsynced(&noop(), Some(&synced))).is_err());
}
