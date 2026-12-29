use std::task::Poll;

use kixel_net::{
	auth::Grant,
	link::{self, Accept, Error, ResetCode, Service},
	transport::{
		Error as _,
		memory::{self, Session},
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
};

use crate::link::support::*;

type Bi = (
	<Session as kixel_net::transport::poll::Session>::SendStream,
	<Session as kixel_net::transport::poll::Session>::RecvStream,
);

fn write(stream: &mut Bi, text: &str) {
	let mut buf = bytes::Bytes::copy_from_slice(text.as_bytes());
	ready(stream.0.poll_write_buf(&noop(), &mut buf)).unwrap();
	assert!(buf.is_empty());
}

fn read(stream: &mut Bi) -> String {
	let chunk = ready(stream.1.poll_read_chunk(&noop(), usize::MAX)).unwrap();
	String::from_utf8(chunk.unwrap().to_vec()).unwrap()
}

/// The client's first flight carries its SETUP, its AUTH, its claim requests and an application
/// stream with data, before the server said a word, and the server's first answers carry data
/// back.
#[test]
fn a_stream_opens_in_the_first_flight() {
	let mut world = World::new();
	let (near, far) = memory::pair(memory::Config::default());
	let config = edge(&mut world, &[Service::Stream]);
	let (client, driver) = link::connect(near, config, world.now()).unwrap();
	// Not even the client's own driver has to run first.
	let dial = client.service(Service::Stream).unwrap();
	let mut near = ready(dial.open_bi(Service::Stream.id()).unwrap().poll_open(&noop())).unwrap();
	write(&mut near, "hello");
	world.drive(driver);
	world.settle();

	let config = edge(&mut world, &[Service::Stream]);
	let (server, driver) = world.accept(far, |_| config);
	world.drive(driver);
	world.settle();
	let listen = server.service(Service::Stream).unwrap();
	let (typ, mut far) = ready(listen.poll_accept_bi(&noop())).unwrap();
	assert_eq!(typ, Service::Stream.id());
	assert_eq!(read(&mut far), "hello");
	write(&mut far, "hi");
	assert_eq!(read(&mut near), "hi");
}

/// The server's streams wait for nothing either: it opens before it hears what the client
/// grants it, and the client holds the stream until its own grant is decided.
#[test]
fn streams_wait_for_the_grant_that_covers_them() {
	let mut world = World::new();
	let mut client = edge(&mut world, &[Service::Stream]);
	client.grant = None;
	let server = edge(&mut world, &[Service::Stream]);
	let pair = world.link(client, |_| server);
	let mut far = ready(
		(pair.server.service(Service::Stream).unwrap())
			.open_bi(Service::Stream.id())
			.unwrap()
			.poll_open(&noop()),
	)
	.unwrap();
	write(&mut far, "early");
	world.settle();
	let near = pair.client.service(Service::Stream).unwrap();
	assert!(
		near.poll_accept_bi(&noop()).is_pending(),
		"nothing says what the server may do"
	);
	pair.client.grant(Grant::all());
	world.settle();
	assert_eq!(read(&mut ready(near.poll_accept_bi(&noop())).unwrap().1), "early");
}

/// Streams past what an end holds early wait in the transport, and none is lost.
#[test]
fn early_streams_are_bounded_and_kept() {
	const STREAMS: usize = 200;
	let mut world = World::new();
	let mut client = edge(&mut world, &[Service::Moq]);
	client.grant = None;
	let server = edge(&mut world, &[Service::Moq]);
	let mut transport = memory::Config::default();
	transport.max_concurrent_uni_streams = Some(STREAMS + 8);
	let pair = world.link_over(transport, client, |_| server);
	let far = pair.server.service(Service::Moq).unwrap();
	let _open: Vec<_> = (0..STREAMS)
		.map(|_| ready(far.open_uni(0x2f).unwrap().poll_open(&noop())).unwrap())
		.collect();
	world.settle();
	let near = pair.client.service(Service::Moq).unwrap();
	assert!(near.poll_accept_uni(&noop()).is_pending());
	pair.client.grant(Grant::all());
	world.settle();
	for _ in 0..STREAMS {
		assert_eq!(ready(near.poll_accept_uni(&noop())).unwrap().0, 0x2f);
	}
	assert!(near.poll_accept_uni(&noop()).is_pending());
}

/// Each service hears its own streams and datagrams alone, and may open no other's.
#[test]
fn services_keep_to_their_own_types() {
	let mut world = World::new();
	let services = [Service::Stream, Service::Datagram, Service::Moq];
	let client = edge(&mut world, &services);
	let server = edge(&mut world, &services);
	let pair = world.link(client, |_| server);
	let [near, far] = [&pair.client, &pair.server].map(|link| services.map(|service| link.service(service).unwrap()));
	assert!(matches!(near[0].open_bi(Service::Moq.id()), Err(Error::Invalid(_))));
	assert!(matches!(
		near[0].send_datagram(Service::Datagram.id(), b"x"),
		Err(Error::Invalid(_))
	));
	near[1].send_datagram(Service::Datagram.id(), b"gram").unwrap();
	let mut stream = ready(near[2].open_bi(0x21).unwrap().poll_open(&noop())).unwrap();
	write(&mut stream, "moq");
	world.settle();
	let (context, payload) = ready(far[1].poll_recv_datagram(&noop())).unwrap();
	assert_eq!((context, &payload[..]), (Service::Datagram.id(), &b"gram"[..]));
	assert_eq!(read(&mut ready(far[2].poll_accept_bi(&noop())).unwrap().1), "moq");
	for service in &far {
		assert!(service.poll_accept_bi(&noop()).is_pending());
		assert!(service.poll_recv_datagram(&noop()).is_pending());
	}
}

/// A stream of a type nobody defined, or for a service this end does not run, is refused by
/// itself: the link and its other streams carry on.
#[test]
fn an_unknown_stream_type_resets_only_its_stream() {
	let mut world = World::new();
	let client = edge(&mut world, &[Service::Stream]);
	let server = edge(&mut world, &[Service::Stream]);
	let pair = world.link(client, |_| server);
	for typ in [0x3f, 0x7e, Service::Moq.id() as u8] {
		let mut stream = ready(pair.client.session().poll_open_bi(&noop(), Default::default())).unwrap();
		ready(stream.0.poll_write(&noop(), &[typ])).unwrap();
		world.settle();
		let err = ready(stream.1.poll_read_chunk(&noop(), usize::MAX)).unwrap_err();
		assert_eq!(err.stream_error(), Some(ResetCode::NOT_SUPPORTED.0));
	}
	let near = pair.client.service(Service::Stream).unwrap();
	let mut stream = ready(near.open_bi(Service::Stream.id()).unwrap().poll_open(&noop())).unwrap();
	write(&mut stream, "still up");
	world.settle();
	let far = pair.server.service(Service::Stream).unwrap();
	assert_eq!(read(&mut ready(far.poll_accept_bi(&noop())).unwrap().1), "still up");
}

/// A service only one end runs is off, whichever way it is used, and the rest carry on.
#[test]
fn a_service_the_peer_lacks_is_off() {
	let mut world = World::new();
	let client = edge(&mut world, &[Service::Stream, Service::Datagram]);
	let server = edge(&mut world, &[Service::Stream]);
	let pair = world.link(client, |_| server);
	let lacking = pair.client.service(Service::Datagram).unwrap();
	assert!(matches!(ready(lacking.poll_serve(&noop())), Err(Error::NotSupported)));
	assert!(matches!(
		ready(lacking.poll_recv_datagram(&noop())),
		Err(Error::NotSupported)
	));
	let mut opening = lacking.open_bi(Service::Datagram.id()).unwrap();
	assert!(matches!(ready(opening.poll_open(&noop())), Err(Error::NotSupported)));
	assert!(pair.server.service(Service::Datagram).is_none());
	assert!(world.ended(pair.client_driver).is_none() && world.ended(pair.server_driver).is_none());
}

/// A stream that came before the server said what it runs is refused alone if it does not run
/// the service.
#[test]
fn a_first_flight_stream_for_a_service_the_server_lacks_is_refused_alone() {
	let mut world = World::new();
	let client = edge(&mut world, &[Service::Stream, Service::Moq]);
	let server = edge(&mut world, &[Service::Moq]);
	let (near, far) = memory::pair(memory::Config::default());
	let (client, driver) = link::connect(near, client, world.now()).unwrap();
	let client_driver = world.drive(driver);
	let mut opening = client.service(Service::Stream).unwrap().open_bi(0x10).unwrap();
	let mut stream = ready(opening.poll_open(&noop())).unwrap();
	write(&mut stream, "early");
	world.settle();
	let (_server, driver) = world.accept(far, |_| server);
	let server_driver = world.drive(driver);
	world.settle();
	let Poll::Ready(Err(err)) = stream.1.poll_read_chunk(&noop(), 1) else {
		panic!("the stream is refused");
	};
	assert_eq!(err.stream_error(), Some(ResetCode::NOT_SUPPORTED.0));
	assert!(world.ended(client_driver).is_none() && world.ended(server_driver).is_none());
}

/// An accepting end that gives up closes the connection.
#[test]
fn a_dropped_accept_closes() {
	let (near, far) = memory::pair(memory::Config::default());
	drop(Accept::new(far));
	assert!(matches!(near.poll_closed(&noop()), Poll::Ready(_)));
}
