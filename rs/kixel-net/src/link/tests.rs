//! A link against a peer that writes whatever bytes it likes.

use std::task::Poll;

mod stats;

use super::*;
use crate::{
	Path,
	route::{
		Node, NodeName,
		node::{Attr, Change, Claim, Msg},
		relay::{Hop, Offer, Reach},
	},
	transport::{
		memory,
		poll::{RecvStream as _, SendStream as _},
	},
	wire::{Encoder, Message, Route},
};

type Send = <memory::Session as Session>::SendStream;
type Recv = <memory::Session as Session>::RecvStream;

fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

/// A server's link that ends the tests' peer, granting it everything unless said otherwise.
struct Victim {
	driver: Driver<memory::Session>,
	link: Link<memory::Session>,
	peer: memory::Session,
	now: Instant,
}

/// A stream the peer opened, that starts with `typ`.
fn open(peer: &memory::Session, typ: u64) -> Send {
	let Poll::Ready(Ok(mut stream)) = peer.poll_open_uni(&noop(), Default::default()) else {
		panic!("streams are free");
	};
	let mut out = Encoder::default();
	out.varint(typ);
	write(&mut stream, &out.into_inner());
	stream
}

fn write(stream: &mut Send, bytes: &[u8]) {
	assert!(matches!(stream.poll_write(&noop(), bytes), Poll::Ready(Ok(n)) if n == bytes.len()));
}

fn send(stream: &mut Send, msg: &impl Message) {
	write(stream, &msg.to_vec().unwrap());
}

/// Open a stream of type `typ` for `msg` alone.
fn once(peer: &memory::Session, typ: u64, msg: &impl Message) {
	let mut stream = open(peer, typ);
	send(&mut stream, msg);
	stream.finish().unwrap();
}

/// Open an Auth Stream for `credential`.
fn ask(peer: &memory::Session, credential: Option<bytes::Bytes>) -> (Send, Recv) {
	let Poll::Ready(Ok((mut stream, recv))) = peer.poll_open_bi(&noop(), Default::default()) else {
		panic!("streams are free");
	};
	let mut out = Encoder::default();
	out.varint(wire::stream::AUTH);
	write(&mut stream, &out.into_inner());
	send(&mut stream, &wire::Auth { credential });
	(stream, recv)
}

fn granting(grant: Grant) -> wire::AuthReply {
	wire::AuthReply::Ok {
		publish: grant.publish,
		subscribe: grant.subscribe,
		dial: grant.dial,
		accept: grant.accept,
		push: grant.push,
		listen: grant.listen,
		expires: None,
	}
}

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

fn node(id: u64) -> NodeId {
	NodeId::new(id).unwrap()
}

fn claim(at: &str) -> Route {
	Route::Start {
		path: path(at),
		identity: "i".parse().unwrap(),
		claim: attrs(),
	}
}

fn attrs() -> Claim {
	Claim {
		min_rtt: None,
		hops: None,
		item: Attr::new(0),
		cost: 0,
		priority: 0,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

fn offer(hops: &[u64]) -> Route {
	let hop = |(at, id): (usize, &u64)| Hop {
		node: NodeName::new(node(*id)),
		session: at as u64,
	};
	Route::Offer(Offer {
		min_rtt: None,
		path: hops.iter().enumerate().map(hop).collect(),
		draining: false,
		priority: 0,
		cost: hops.len() as u64 - 1,
		marked: false,
	})
}

impl Victim {
	fn new(setup: wire::Setup, edit: impl FnOnce(Config) -> Config) -> Self {
		Self::new_with_transport(setup, edit, Default::default())
	}

	fn new_with_transport(setup: wire::Setup, edit: impl FnOnce(Config) -> Config, transport: memory::Config) -> Self {
		let (peer, session) = memory::pair(transport);
		once(&peer, wire::stream::SETUP, &setup);
		Self::over(peer, session, edit)
	}

	/// The link over `session`, whose peer sent its SETUP.
	fn over(peer: memory::Session, session: memory::Session, edit: impl FnOnce(Config) -> Config) -> Self {
		let now = Instant::now();
		let router = Node::origin(node(1), true, kio::clock::Deadlines::new(now));
		let config = Config::new()
			.with_node(node(1))
			.with_grant(Grant::all())
			.with_service(Service::Moq, Attach::new(router));
		let Poll::Ready(Ok(request)) = Accept::new(session).poll_request(&noop()) else {
			panic!("the SETUP arrived");
		};
		let (link, driver) = request.ok(edit(config), now).unwrap();
		Self {
			driver,
			link,
			peer,
			now,
		}
	}

	/// A peer that never forwards, and a Route Stream of its.
	fn edge(edit: impl FnOnce(Config) -> Config) -> (Self, Send) {
		let mut victim = Self::new(
			wire::Setup {
				services: [Service::Moq].into(),
				..Default::default()
			},
			edit,
		);
		let mut route = victim.auth_all().route(false);
		victim.poll().unwrap();
		send(&mut route, &Route::Ok);
		victim.poll().unwrap();
		(victim, route)
	}

	/// A relay that exchanges routes, and its Route Stream.
	fn relay() -> (Self, Send) {
		Self::relay_with([].into(), |config| config)
	}

	/// The same, which takes CLAIM_REACH for the services in `reach`.
	fn relay_with(reach: BTreeSet<Service>, edit: impl FnOnce(Config) -> Config) -> (Self, Send) {
		let mut victim = Self::new(
			wire::Setup {
				node: Some(node(2)),
				services: [Service::Moq].into(),
				reach,
				..Default::default()
			},
			edit,
		);
		victim.auth_all();
		let mut route = victim.route(true);
		victim.poll().unwrap();
		send(&mut route, &Route::Ok);
		victim.poll().unwrap();
		(victim, route)
	}

	/// Grant the link everything, on the Auth Stream it opened.
	fn auth_all(&mut self) -> &mut Self {
		self.poll().unwrap();
		let Poll::Ready(Ok((mut auth, _))) = self.peer.poll_accept_bi(&noop()) else {
			panic!("the link asks what its credential earns");
		};
		send(&mut auth, &granting(Grant::all()));
		// The stream stays open as long as the grant stands.
		std::mem::forget(auth);
		self
	}

	fn route(&self, routing: bool) -> Send {
		let mut route = open(&self.peer, wire::stream::ROUTE);
		let mut out = Encoder::default();
		let service = Service::Moq;
		wire::Header { service, routing }.encode(&mut out);
		write(&mut route, &out.into_inner());
		route
	}

	fn poll(&mut self) -> Result<(), Error> {
		for _ in 0..8 {
			self.driver.poll(self.now, &noop())?;
		}
		Ok(())
	}

	/// The link ends for the peer breaking the protocol, and tells both sides.
	#[track_caller]
	fn violated(mut self) -> String {
		let err = self.poll().expect_err("the link carries on");
		assert_eq!(err.code(), CloseCode::PROTOCOL_VIOLATION, "{err}");
		assert!(matches!(
			self.link.poll_closed(&noop()),
			Poll::Ready(Error::Protocol(_))
		));
		assert!(matches!(self.peer.poll_closed(&noop()), Poll::Ready(_)));
		err.to_string()
	}
}

/// Each script breaks the rules of a Route Stream between ends that exchange claims alone.
#[test]
fn claims_out_of_line_close_the_link() {
	let end = |id| Route::End { id, lost: false };
	let request = |remove: Vec<u64>, add: &[&str]| Route::Request {
		remove,
		add: add.iter().map(|at| (path(at), false)).collect(),
	};
	let scripts: Vec<Vec<Route>> = vec![
		vec![Route::Ok],
		vec![end(0)],
		vec![claim("a"), end(0), end(0)],
		vec![Route::Update { id: 0, claim: attrs() }],
		vec![claim("a"), claim("a")],
		vec![Route::Synced { prefix: 1 }],
		vec![Route::Synced { prefix: 0 }, Route::Synced { prefix: 0 }],
		vec![request(vec![0], &[])],
		vec![request(vec![], &["a", "a/b"])],
		vec![request(vec![], &["a", "a"])],
		vec![request(vec![], &["a"]), request(vec![0, 0], &[])],
		// None of these belong between them.
		vec![Route::Floor { route: 0, revision: 1 }],
		vec![offer(&[2])],
		vec![Route::OfferEnd { id: 0 }],
	];
	for script in scripts {
		let (mut victim, mut route) = Victim::edge(|config| config);
		assert!(victim.poll().is_ok());
		script.iter().for_each(|msg| send(&mut route, msg));
		victim.violated();
	}
}

#[test]
fn a_claim_outside_what_was_asked_closes_the_link() {
	let (victim, mut route) = Victim::edge(|mut config| {
		let attach = config.services.remove(&Service::Moq).unwrap();
		config.with_service(Service::Moq, attach.with_watch([path("in")]))
	});
	send(&mut route, &claim("in/a"));
	send(&mut route, &claim("out/a"));
	assert!(victim.violated().contains("outside"));
}

/// A reader woken as a prefix syncs, even one that polls right there on another thread, is
/// handed every claim the peer sent ahead of it.
#[test]
fn a_reader_woken_by_a_sync_is_served_first() {
	/// Reads the service inside the wake, noting whether a claim was served once it is synced.
	struct Reader {
		near: Attached<memory::Session>,
		served: std::sync::Mutex<Vec<bool>>,
	}

	impl std::task::Wake for Reader {
		fn wake(self: Arc<Self>) {
			let Poll::Ready(Ok(unsynced)) = self.near.poll_unsynced(&noop(), None) else {
				panic!("the service runs");
			};
			if unsynced.is_empty() {
				let served = self.near.poll_serve(&noop()).is_ready();
				self.served.lock().unwrap().push(served);
			}
		}
	}

	let (mut victim, mut route) = Victim::edge(|config| config);
	let reader = Arc::new(Reader {
		near: victim.link.service(Service::Moq).unwrap(),
		served: Default::default(),
	});
	let waiter = kio::Waiter::new(reader.clone().into());
	let missing = [Path::empty()].into();
	assert!(reader.near.poll_unsynced(&waiter, Some(&missing)).is_pending());
	send(&mut route, &claim("a"));
	send(&mut route, &Route::Synced { prefix: 0 });
	victim.poll().unwrap();
	assert_eq!(*reader.served.lock().unwrap(), [true]);
}

/// Each script breaks the rules between ends that exchange routes.
#[test]
fn routes_out_of_line_close_the_link() {
	let floor = |route, revision| Route::Floor { route, revision };
	let scripts: Vec<Vec<Route>> = vec![
		// A route that names someone else as its last hop, or this very node.
		vec![offer(&[3])],
		vec![offer(&[2]), floor(1, 1)],
		vec![offer(&[2]), claim("a"), offer(&[2])],
		vec![offer(&[2]), claim("a"), claim("a"), floor(0, 1)],
		vec![
			offer(&[2]),
			claim("a"),
			floor(0, 1),
			offer(&[4, 2]),
			Route::End { id: 0, lost: false },
			floor(1, 1),
		],
		vec![Route::OfferEnd { id: 0 }],
	];
	for script in scripts {
		let (mut victim, mut route) = Victim::relay();
		assert!(victim.poll().is_ok());
		script.iter().for_each(|msg| send(&mut route, msg));
		victim.violated();
	}
	// In line, all of it stands.
	let (mut victim, mut route) = Victim::relay();
	for msg in [
		offer(&[2]),
		claim("a"),
		floor(0, 1),
		Route::End { id: 0, lost: true },
		floor(0, 2),
	] {
		send(&mut route, &msg);
	}
	victim.poll().unwrap();
}

/// A relay says of a claim that it has no way to it only once both ends offered to say so, and
/// only of one that the other end holds.
#[test]
fn a_way_is_told_only_as_offered() {
	let floor = |route, revision| Route::Floor { route, revision };
	let told = |id, reach| Route::Reach { id, reach };
	let held = [offer(&[2]), claim("a"), floor(0, 1)];
	let run = |reach: BTreeSet<Service>, script: &[Route]| {
		let (victim, mut route) = Victim::relay_with(reach, |config| config);
		script.iter().for_each(|msg| send(&mut route, msg));
		// Dropping its stream would reset it.
		(victim, route)
	};
	let moq = || [Service::Moq].into();
	let (mut victim, _route) = run(
		moq(),
		&[
			&held[..],
			&[told(0, Reach::Shut), told(0, Reach::Detour), told(0, Reach::Open)],
		]
		.concat(),
	);
	victim.poll().unwrap();

	// The previous release offers nothing, and another service's offer says nothing of this one.
	for reach in [BTreeSet::new(), [Service::Stream].into()] {
		let (victim, _route) = run(reach, &[&held[..], &[told(0, Reach::Shut)]].concat());
		victim.violated();
	}
	// No such claim: never there, in a batch still open, or gone.
	let end = Route::End { id: 0, lost: true };
	for script in [
		&[&held[..], &[told(1, Reach::Shut)]].concat()[..],
		&[offer(&[2]), claim("a"), told(0, Reach::Shut)],
		&[&held[..], &[end, floor(0, 2), told(0, Reach::Shut)]].concat(),
		&[&held[..], &[Route::OfferEnd { id: 0 }, told(0, Reach::Shut)]].concat(),
	] {
		let (victim, _route) = run(moq(), script);
		victim.violated();
	}
	// One that exchanges no routes is told of each claim apart.
	let (victim, mut route) = Victim::edge(|config| config);
	send(&mut route, &claim("a"));
	send(&mut route, &told(0, Reach::Shut));
	victim.violated();
}

/// Everything this end wrote on its Route Stream.
fn read_route(peer: &memory::Session) -> Vec<Route> {
	while let Poll::Ready(Ok(mut stream)) = peer.poll_accept_uni(&noop()) {
		let mut bytes = Vec::new();
		while let Poll::Ready(Ok(Some(chunk))) = stream.poll_read_chunk(&noop(), usize::MAX) {
			bytes.extend_from_slice(&chunk);
		}
		let mut buf = wire::Decoder::new(&bytes);
		if buf.varint() != Ok(wire::stream::ROUTE) {
			continue;
		}
		wire::Header::decode(&mut buf).unwrap().unwrap();
		let mut read = Vec::new();
		while buf.remaining() > 0 {
			let typ = buf.varint().unwrap();
			let len = buf.varint().unwrap() as usize;
			read.push(Route::decode(typ, wire::Decoder::new(buf.bytes(len).unwrap())).unwrap());
		}
		return read;
	}
	panic!("no Route Stream");
}

/// A relay whose only way to a claim refuses a request tells the relays behind it so, unless
/// they are of a release that takes no such message: those hear nothing new, and are refused
/// at once when they ask.
#[test]
fn a_refused_way_is_told_to_relays_that_take_it() {
	for (reach, told) in [([Service::Moq].into(), true), (BTreeSet::new(), false)] {
		let mut router = None;
		let (mut victim, mut route) = Victim::relay_with(reach, |config| {
			router = Some(config.services[&Service::Moq].node.clone());
			config
		});
		let all = Route::Request {
			remove: Vec::new(),
			add: vec![(Path::empty(), true)],
		};
		send(&mut route, &all);
		victim.poll().unwrap();

		// Node 4's claim, through node 3 alone.
		let router = router.unwrap();
		let port = crate::route::relay::Port {
			min_rtt: None,
			cost: 1,
			priority: 0,
			upstream: false,
			local: false,
			view_local: false,
			reach: true,
			role: crate::route::relay::Role::Routing(NodeName::new(node(3))),
		};
		let from = router.connect(crate::route::session_tag(), port).unwrap();
		let room = (path("a"), "i".parse().unwrap());
		let (far, near) = (NodeName::new(node(4)), NodeName::new(node(3)));
		let hops = [Hop { node: far, session: 0 }, Hop { node: near, session: 1 }];
		let offer = Offer {
			min_rtt: None,
			path: hops.into_iter().collect(),
			draining: false,
			priority: 0,
			cost: 1,
			marked: false,
		};
		for msg in [
			Msg::Edited,
			Msg::Route {
				origin: far,
				offer: Some(offer),
			},
			Msg::Claims {
				origin: far,
				changes: vec![(room.clone(), Change::Live(attrs()))],
				floor: 1,
			},
		] {
			from.recv(msg).unwrap();
		}
		from.flush();
		victim.poll().unwrap();

		from.refuse(&room, victim.now.saturating_add(Duration::from_secs(1)));
		victim.poll().unwrap();
		let read = read_route(&victim.peer);
		assert!(read.iter().any(|msg| matches!(msg, Route::Start { .. })), "{read:?}");
		let reaches: Vec<_> = (read.iter())
			.filter_map(|msg| match msg {
				Route::Reach { id, reach } => Some((*id, *reach)),
				_ => None,
			})
			.collect();
		let expected: &[(u64, Reach)] = if told { &[(0, Reach::Shut)] } else { &[] };
		assert_eq!(reaches, expected);
		let tag = victim.link.service(Service::Moq).unwrap().tag();
		let answer = router.poll_forward(tag, None, &room, &noop());
		assert_eq!(answer, Poll::Ready(None), "refused at once");
	}
}

/// A link opens each control stream once, the right way round, and never loses one.
#[test]
fn control_streams_out_of_line_close_the_link() {
	type Break = (&'static str, fn(&mut Victim));
	let breaks: [Break; 7] = [
		("a second SETUP", |Victim { peer, .. }| {
			once(peer, wire::stream::SETUP, &wire::Setup::default())
		}),
		("AUTH one way", |Victim { peer, .. }| {
			std::mem::forget(open(peer, wire::stream::AUTH))
		}),
		("two GOAWAYs", |Victim { peer, .. }| {
			for _ in 0..2 {
				std::mem::forget(open(peer, wire::stream::GOAWAY));
			}
		}),
		("a client's redirect", |Victim { peer, .. }| {
			let goaway = wire::Goaway {
				uri: "https://x/".to_owned(),
				timeout: None,
			};
			once(peer, wire::stream::GOAWAY, &goaway);
		}),
		("two Route Streams", |Victim { peer, .. }| {
			for _ in 0..2 {
				let mut route = open(peer, wire::stream::ROUTE);
				write(&mut route, &[0x20, 0]);
				std::mem::forget(route);
			}
		}),
		("a Route Stream reset", |victim| {
			let mut route = victim.route(false);
			victim.poll().unwrap();
			route.reset(7);
		}),
		("a header of nonsense", |Victim { peer, .. }| {
			let mut route = open(peer, wire::stream::ROUTE);
			write(&mut route, &[0x20, 7]);
			std::mem::forget(route);
		}),
	];
	for (what, act) in breaks {
		let mut victim = Victim::new(
			wire::Setup {
				services: [Service::Moq].into(),
				..Default::default()
			},
			|config| config,
		);
		victim.auth_all();
		victim.poll().unwrap();
		eprintln!("{what}");
		act(&mut victim);
		victim.violated();
	}
}

#[test]
fn trailing_bytes_after_goaway_close_the_link() {
	let mut victim = Victim::new(wire::Setup::default(), |config| config);
	victim.auth_all();
	victim.poll().unwrap();
	let mut stream = open(&victim.peer, wire::stream::GOAWAY);
	send(
		&mut stream,
		&wire::Goaway {
			uri: String::new(),
			timeout: None,
		},
	);
	write(&mut stream, &[0]);
	stream.finish().unwrap();
	assert!(victim.violated().contains("trailing bytes after GOAWAY"));
}

#[test]
fn only_fin_can_end_a_decoded_goaway() {
	for reset in [false, true] {
		let mut victim = Victim::new(wire::Setup::default(), |config| config);
		victim.auth_all();
		let mut stream = open(&victim.peer, wire::stream::GOAWAY);
		send(
			&mut stream,
			&wire::Goaway {
				uri: String::new(),
				timeout: None,
			},
		);
		victim.poll().unwrap();
		assert!(matches!(victim.link.draining().poll(&noop()), Poll::Ready(Ok(_))));
		if reset {
			stream.reset(0);
		} else {
			// The first byte of a longer varint is already a violation, even without FIN.
			write(&mut stream, &[0x80]);
		}
		victim.violated();
	}
}

#[test]
fn a_finished_goaway_releases_its_stream_credit() {
	let mut victim = Victim::new_with_transport(
		wire::Setup::default(),
		|config| config,
		memory::Config {
			max_concurrent_uni_streams: Some(1),
			..Default::default()
		},
	);
	victim.auth_all();
	victim.poll().unwrap();
	once(
		&victim.peer,
		wire::stream::GOAWAY,
		&wire::Goaway {
			uri: String::new(),
			timeout: None,
		},
	);
	victim.poll().unwrap();
	assert!(victim.peer.poll_open_uni(&noop(), Default::default()).is_ready());
}

/// A Route Stream for a service nobody here knows, or runs, is refused alone.
#[test]
fn an_unknown_service_resets_only_its_route_stream() {
	let mut victim = Victim::new(wire::Setup::default(), |config| config);
	victim.auth_all();
	for service in [0x12, 0x10] {
		let mut route = open(&victim.peer, wire::stream::ROUTE);
		write(&mut route, &[service, 0]);
		victim.poll().unwrap();
		let Poll::Ready(Err(err)) = route.poll_closed(&noop()) else {
			panic!("the stream is refused");
		};
		assert_eq!(
			crate::transport::Error::stream_error(&err),
			Some(ResetCode::NOT_SUPPORTED.0)
		);
	}
}

/// Only a client names a path, and only where no request URI does.
#[test]
fn a_path_out_of_place_is_a_violation() {
	let setup = wire::Setup {
		path: Some("/room".to_owned()),
		..Default::default()
	};
	assert!(driver::check_setup(&setup, true, Address::Setup).is_ok());
	assert!(driver::check_setup(&setup, true, Address::Uri).is_err());
	assert!(driver::check_setup(&setup, false, Address::Setup).is_err());
}

/// A Route Stream reset before its header arrived names no service, so it breaks no rule: the
/// peer's SETUP crossed one saying this end lacks the service.
#[test]
fn a_route_stream_reset_before_its_header_is_nothing() {
	let mut victim = Victim::new(wire::Setup::default(), |config| config);
	victim.auth_all();
	let mut route = open(&victim.peer, wire::stream::ROUTE);
	victim.poll().unwrap();
	route.reset(ResetCode::NOT_SUPPORTED.0);
	victim.poll().unwrap();
}

/// A peer slow to say it exchanges routes gets none of them once its grant narrowed.
#[test]
fn a_grant_narrowed_before_the_peer_offers_routes_closes() {
	let setup = wire::Setup {
		node: Some(node(2)),
		services: [Service::Moq].into(),
		..Default::default()
	};
	let mut victim = Victim::new(setup, |config| config);
	victim.auth_all();
	victim.poll().unwrap();
	victim.link.grant(Grant::default());
	victim.poll().unwrap();
	let _route = victim.route(true);
	assert!(matches!(victim.poll(), Err(Error::Unauthorized)));
}

#[test]
fn a_peer_past_its_limits_loses_the_link() {
	let limits = |claims, claim_bytes| {
		move |config: Config| {
			config.with_limits(Limits {
				claims,
				claim_bytes,
				..Limits::default()
			})
		}
	};
	for limits in [limits(3, 1 << 20), limits(1000, 8)] {
		let (mut victim, mut route) = Victim::edge(limits);
		// Ended claims give their room back.
		for id in 0..10 {
			send(&mut route, &claim("aa"));
			send(&mut route, &Route::End { id, lost: false });
		}
		victim.poll().unwrap();
		for at in 0..4 {
			send(&mut route, &claim(&format!("a{at}")));
		}
		assert!(matches!(victim.poll(), Err(Error::TooMany(_))));
	}
}

/// A claim this end tells above several of the peer's prefixes counts once for each against the
/// peer's limit, until the prefix or the claim goes.
#[test]
fn claims_told_above_prefixes_count_against_the_peer() {
	let router = Node::origin(node(1), true, kio::clock::Deadlines::new(Instant::now()));
	let own = |change| router.own(Default::default(), (path("a"), "i".parse().unwrap()), change);
	own(crate::route::node::Change::Live(attrs()));
	let (mut victim, mut route) = Victim::edge(|config| {
		(config.with_service(Service::Moq, Attach::new(router.clone()))).with_limits(Limits {
			claims: 4,
			..Limits::default()
		})
	});
	let mut request = |victim: &mut Victim, remove: Vec<u64>, add: std::ops::Range<usize>| {
		let add = add.map(|i| (path(&format!("a/{i}")), false)).collect();
		send(&mut route, &Route::Request { remove, add });
		victim.poll()
	};
	request(&mut victim, vec![], 0..4).unwrap();
	request(&mut victim, vec![0, 1], 4..6).unwrap();
	own(crate::route::node::Change::Ended);
	request(&mut victim, vec![], 6..10).unwrap();
	own(crate::route::node::Change::Live(attrs()));
	assert!(matches!(victim.poll(), Err(Error::TooMany(_))));
}

/// A claim outside the grant is no violation, since it may have crossed the grant's change: it
/// waits for one that covers it.
#[test]
fn an_uncovered_claim_waits() {
	let grant = |at: &str| Grant::default().with_publish(crate::Prefixes::from(at.parse::<crate::Prefix>().unwrap()));
	let (mut victim, mut route) = Victim::edge(|config| config.with_grant(grant("in")));
	send(&mut route, &claim("out/a"));
	victim.poll().unwrap();
	let service = victim.link.service(Service::Moq).unwrap();
	assert!(service.poll_serve(&noop()).is_pending());
	victim.link.grant(grant("out"));
	victim.poll().unwrap();
	assert!(service.poll_serve(&noop()).is_ready());
}

/// A grant that lands just after the driver looked for one to send is sent by the same poll, since
/// nothing else would wake it to.
#[test]
fn a_grant_racing_the_auth_streams_is_told() {
	/// Decides the connection's grant from inside the driver's poll, as another thread might.
	struct Racer(Link<memory::Session>);

	impl std::task::Wake for Racer {
		fn wake(self: std::sync::Arc<Self>) {
			self.0.grant(Grant::all());
		}
	}

	let mut victim = Victim::new(wire::Setup::default(), |mut config| {
		config.grant = None;
		config
	});
	// Asked about first, so the driver is past it when the second one's arrival wakes the racer.
	let (_send, mut asked) = ask(&victim.peer, None);
	victim.driver.poll(victim.now, &noop()).unwrap();
	assert!(asked.poll_read_chunk(&noop(), usize::MAX).is_pending());

	let racer = kio::Waiter::new(std::sync::Arc::new(Racer(victim.link.clone())).into());
	assert!(victim.link.poll_auth(&racer).is_pending());
	let _other = ask(&victim.peer, Some(b"other".to_vec().into()));
	victim.driver.poll(victim.now, &noop()).unwrap();
	assert_eq!(victim.link.issued(), Grant::all());
	assert!(asked.poll_read_chunk(&noop(), usize::MAX).is_ready());
}

/// However many grants the peer sends at once, the rest of the link gets its turn between them.
#[test]
fn a_long_auth_stream_yields() {
	let mut victim = Victim::new(wire::Setup::default(), |config| config);
	victim.poll().unwrap();
	let Poll::Ready(Ok((mut auth, _))) = victim.peer.poll_accept_bi(&noop()) else {
		panic!("the link asks what its credential earns");
	};
	let grant =
		|at: usize| Grant::default().with_dial(crate::Prefixes::from(at.to_string().parse::<crate::Prefix>().unwrap()));
	const GRANTS: usize = 10_000;
	for at in 0..GRANTS {
		send(&mut auth, &granting(grant(at)));
	}
	victim.driver.poll(victim.now, &noop()).unwrap();
	assert_ne!(victim.link.granted(), grant(GRANTS - 1));
	for _ in 0..GRANTS {
		victim.driver.poll(victim.now, &noop()).unwrap();
	}
	assert_eq!(victim.link.granted(), grant(GRANTS - 1));
}

/// The peer ending its side of an Auth Stream ends what it granted there, and only that. One it
/// never answered on earned nothing.
#[test]
fn an_auth_stream_the_peer_ends_grants_nothing_more() {
	let grant = |at: &str| Grant::default().with_dial(crate::Prefixes::from(at.parse::<crate::Prefix>().unwrap()));
	for answered in [true, false] {
		for reset in [true, false] {
			let mut victim = Victim::new(wire::Setup::default(), |config| config);
			let accept = |victim: &mut Victim| {
				victim.poll().unwrap();
				let Poll::Ready(Ok((auth, _))) = victim.peer.poll_accept_bi(&noop()) else {
					panic!("the link presents a credential");
				};
				auth
			};
			let mut own = accept(&mut victim);
			send(&mut own, &granting(grant("own")));
			let presented = victim.link.present(Credential::new(b"x".to_vec()).unwrap());
			let mut auth = accept(&mut victim);
			let verdict =
				|last: Option<&Verdict>| presented.poll_verdict(&noop(), last).map(|verdict| verdict.unwrap());
			if answered {
				send(&mut auth, &granting(grant("x")));
				victim.poll().unwrap();
				assert_eq!(verdict(None), Poll::Ready(Verdict::Granted(grant("x"))));
				assert_eq!(victim.link.granted(), Grant::union(&[grant("own"), grant("x")]));
			}
			match reset {
				true => auth.reset(0),
				false => auth.finish().unwrap(),
			}
			victim.poll().unwrap();
			let refusal = match answered {
				true => Refusal::new(CloseCode::UNAUTHORIZED, "ended"),
				false => Refusal::new(CloseCode::NOT_SUPPORTED, "no answer"),
			};
			assert_eq!(verdict(None), Poll::Ready(Verdict::Refused(refusal)));
			assert_eq!(victim.link.granted(), grant("own"));
			assert!(victim.link.poll_closed(&noop()).is_pending());
		}
	}
}

/// The peer ending its side of the connection's own Auth Stream still hears how its grant
/// changes, until it stops the other side too.
#[test]
fn the_connections_grant_outlives_the_peers_side() {
	for reset in [true, false] {
		let mut victim = Victim::new(wire::Setup::default(), |config| config);
		let (mut asking, answers) = ask(&victim.peer, None);
		let mut answers = Reader::<memory::Session>::new(answers);
		victim.poll().unwrap();
		match reset {
			true => asking.reset(0),
			false => asking.finish().unwrap(),
		}
		victim.poll().unwrap();
		let mut next = || match answers.poll_message::<wire::AuthReply>(&noop()) {
			Poll::Ready(recv) => Poll::Ready(recv.optional().unwrap()),
			Poll::Pending => Poll::Pending,
		};
		assert_eq!(next(), Poll::Ready(Some(granting(Grant::all()))));
		assert_eq!(next(), Poll::Pending);
		assert_eq!(victim.link.issued(), Grant::all());

		victim.link.grant(Grant::default());
		victim.poll().unwrap();
		assert_eq!(next(), Poll::Ready(Some(granting(Grant::default()))));
		assert_eq!(next(), Poll::Pending);

		victim.link.refuse(Refusal::new(CloseCode::UNAUTHORIZED, "no more"));
		victim.poll().unwrap();
		assert!(matches!(next(), Poll::Ready(Some(wire::AuthReply::Error { .. }))));
		assert_eq!(next(), Poll::Ready(None));
	}
}

/// Auth Streams for the connection's own grant take no room once the peer let go of both sides.
#[test]
fn auth_streams_over_both_ways_are_forgotten() {
	let mut victim = Victim::new(wire::Setup::default(), |mut config| {
		config.limits.credentials = 1;
		config
	});
	for _ in 0..8 {
		let (mut asking, mut answers) = ask(&victim.peer, None);
		victim.poll().unwrap();
		asking.finish().unwrap();
		answers.stop(0);
		victim.poll().unwrap();
	}
	assert_eq!(victim.link.issued(), Grant::all());
}

/// A claim made once the peer's grant lapsed is never told, even when the driver finds both at
/// once.
#[test]
fn a_lapsed_grant_tells_nothing_more() {
	use crate::clock::{Deadlines, EPOCH};

	let clock = Deadlines::with_wall(Instant::now(), EPOCH);
	let _entered = clock.enter();
	let minute = Duration::from_secs(60);
	let grant = Grant::all().with_expires(EPOCH + minute);
	let (mut victim, mut route) = Victim::edge(|config| config.with_grant(grant));
	let (remove, add) = (Vec::new(), vec![(path(""), false)]);
	send(&mut route, &Route::Request { remove, add });
	let node = victim.link.service(Service::Moq).unwrap().node().clone();
	let own = |at: &str| {
		let broadcast = (path(at), "i".parse().unwrap());
		node.own(Default::default(), broadcast, crate::route::node::Change::Live(attrs()));
	};
	own("early");
	victim.poll().unwrap();

	victim.now = victim.now.saturating_add(2 * minute);
	clock.advance(victim.now);
	own("late");
	victim.poll().unwrap();

	let mut told = Vec::new();
	while let Poll::Ready(Ok(mut stream)) = victim.peer.poll_accept_uni(&noop()) {
		while let Poll::Ready(Ok(Some(chunk))) = stream.poll_read_chunk(&noop(), usize::MAX) {
			told.extend_from_slice(&chunk);
		}
	}
	let told = |at: &str| told.windows(at.len()).any(|bytes| bytes == at.as_bytes());
	assert!(told("early") && !told("late"));
}

/// The peer finishing its Route Stream takes its claims with it and leaves the link up.
#[test]
fn a_finished_route_stream_ends_the_service() {
	let (mut victim, mut route) = Victim::edge(|config| config);
	send(&mut route, &claim("a"));
	victim.poll().unwrap();
	let service = victim.link.service(Service::Moq).unwrap();
	assert!(service.poll_serve(&noop()).is_ready());
	route.finish().unwrap();
	victim.poll().unwrap();
	assert!(matches!(
		service.poll_serve(&noop()),
		Poll::Ready(Err(Error::NotSupported))
	));
}

/// What the peer opened for a service goes with it, accepted or not.
#[test]
fn an_ended_service_refuses_what_nobody_accepted() {
	let (mut victim, mut route) = Victim::edge(|config| config);
	let typ = Service::Moq.id();
	let uni = open(&victim.peer, typ);
	let Poll::Ready(Ok((mut bi, mut answer))) = victim.peer.poll_open_bi(&noop(), Default::default()) else {
		panic!("streams are free");
	};
	let mut out = Encoder::default();
	out.varint(typ);
	let typ = out.into_inner();
	write(&mut bi, &typ);
	victim
		.peer
		.send_datagram_buf(&mut bytes::Bytes::from(typ), Default::default())
		.unwrap();
	victim.poll().unwrap();
	route.finish().unwrap();
	victim.poll().unwrap();

	let code = |err| crate::transport::Error::stream_error(&err);
	for stream in [&uni, &bi] {
		let Poll::Ready(Err(err)) = stream.poll_closed(&noop()) else {
			panic!("the stream is refused");
		};
		assert_eq!(code(err), Some(ResetCode::NOT_SUPPORTED.0));
	}
	let Poll::Ready(Err(err)) = answer.poll_read_chunk(&noop(), usize::MAX) else {
		panic!("the answer is refused");
	};
	assert_eq!(code(err), Some(ResetCode::NOT_SUPPORTED.0));
	let service = victim.link.service(Service::Moq).unwrap();
	assert!(matches!(
		service.poll_accept_uni(&noop()),
		Poll::Ready(Err(Error::NotSupported))
	));
	assert!(matches!(
		service.poll_accept_bi(&noop()),
		Poll::Ready(Err(Error::NotSupported))
	));
	assert!(matches!(
		service.poll_recv_datagram(&noop()),
		Poll::Ready(Err(Error::NotSupported))
	));
}

/// However much the peer sent, a plane reads only so much of it before the rest of the link
/// gets a turn.
#[test]
fn a_long_route_stream_yields() {
	let (mut victim, mut route) = Victim::edge(|config| config);
	let service = victim.link.service(Service::Moq).unwrap();
	send(&mut route, &claim("first"));
	for cost in 0..10_000 {
		let claim = Claim { cost, ..attrs() };
		send(&mut route, &Route::Update { id: 0, claim });
	}
	send(&mut route, &claim("last"));
	let mut heard = || {
		victim.driver.poll(victim.now, &noop()).unwrap();
		let outputs = std::iter::from_fn(|| match service.poll_serve(&noop()) {
			Poll::Ready(output) => Some(format!("{:?}", output.unwrap())),
			Poll::Pending => None,
		});
		outputs.collect::<String>()
	};
	let once = heard();
	assert!(once.contains("first") && !once.contains("last"));
	assert!((0..100).any(|_| heard().contains("last")));
}

/// Two threads editing one watch never ask for more between them than the peer allows.
#[test]
fn racing_watches_stay_within_the_cap() {
	for _ in 0..50 {
		let (mut victim, _route) = Victim::edge(|mut config| {
			let attach = config.services.remove(&Service::Moq).unwrap();
			config.with_service(Service::Moq, attach.with_watch([path("x")]))
		});
		let service = victim.link.service(Service::Moq).unwrap();
		let barrier = std::sync::Barrier::new(2);
		let watch = |name: &str| {
			let add = (0..600).map(|at| path(&format!("{name}{at}"))).collect();
			let edit = crate::route::relay::Edit {
				remove: Vec::new(),
				add,
			};
			barrier.wait();
			service.watch(edit).is_ok()
		};
		let watched = std::thread::scope(|scope| {
			let other = scope.spawn(|| watch("a"));
			[watch("b"), other.join().unwrap()]
		});
		assert_eq!(watched.iter().filter(|ok| **ok).count(), 1);
		victim.poll().unwrap();
	}
}

/// PROBE reports what the transport measures as it moves, and asks for what the peer wants.
#[test]
fn a_probe_waits_less_for_a_larger_change() {
	let second = Duration::from_secs(1);
	assert_eq!(probe::wait(None, None), probe::wait(Some(5), Some(5)));
	assert_eq!(probe::wait(None, Some(5)), Duration::ZERO);
	assert_eq!(probe::wait(Some(100), Some(50)), Duration::ZERO);
	assert_eq!(probe::wait(Some(0), Some(50)), Duration::ZERO);
	assert_eq!(probe::wait(Some(1000), Some(900)), 6 * second);
	assert_eq!(probe::wait(Some(1000), Some(1100)), 6 * second);

	let report = |ms| wire::Probe {
		min_rtt: Some(Duration::from_millis(ms)),
		..Default::default()
	};
	assert_eq!(probe::report_wait(&report(30), &report(90)), Duration::ZERO);
	assert_eq!(probe::report_wait(&report(30), &report(33)), 6 * second);
}

/// A credential never shows in a log.
#[test]
fn debug_hides_credentials() {
	let config = Config::new()
		.with_credential(Credential::new("secret").unwrap())
		.with_path("/room?jwt=secret");
	let text = format!("{config:?} {:?}", config.setup(&memory::pair(Default::default()).0));
	assert!(!text.contains("secret") && text.contains('6'));
	assert!(Credential::new("").is_err());
	assert!(Credential::new(vec![0; Credential::MAX_LEN + 1]).is_err());
	// The largest of everything still makes one SETUP.
	let config = Config::new()
		.with_credential(Credential::new(vec![0; Credential::MAX_LEN]).unwrap())
		.with_path(format!("/{}", "a".repeat(MAX_PATH - 1)))
		.with_implementation("a".repeat(1024));
	config.setup(&memory::pair(Default::default()).0).to_vec().unwrap();
}

#[test]
fn path_baseline_requires_both_thresholds_and_five_seconds() {
	let at = |ms| Instant::ZERO.saturating_add(Duration::from_millis(ms));
	let mut baseline = plane::Baseline::new(Some(20), at(0));
	for ms in 21..=24 {
		assert!(!baseline.changed(Some(ms), at(5000)));
	}
	assert!(baseline.changed(Some(25), at(5000)));
	assert!(!baseline.changed(Some(100), at(9999)));
	assert!(baseline.changed(Some(100), at(10000)));
	assert!(!baseline.changed(Some(81), at(15000)));
	assert!(baseline.changed(Some(80), at(15000)));
	assert!(baseline.changed(None, at(20000)));
	assert!(baseline.changed(Some(0), at(25000)));
}

/// A scoped viewer sees the trunk change on the original Claim ID, with no update for noise.
#[test]
fn the_route_stream_restates_only_a_changed_baseline() {
	use crate::route::relay::{Port, Role};
	let mut router = None;
	let (mut viewer, mut read) = Victim::edge(|config| {
		router = Some(config.services[&Service::Moq].node.clone());
		config
	});
	send(
		&mut read,
		&Route::Request {
			remove: Vec::new(),
			add: vec![(Path::empty(), true)],
		},
	);
	viewer.poll().unwrap();
	let origin = NodeName::new(node(3));
	let router = router.unwrap();
	let port = Port {
		min_rtt: Some(30),
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: true,
		role: Role::Routing(origin),
	};
	let mut baseline = plane::Baseline::new(port.min_rtt, viewer.now);
	let trunk = router.connect(crate::route::session_tag(), port).unwrap();
	let claim = Claim {
		hops: Some(1),
		min_rtt: Some(7),
		..attrs()
	};
	for msg in [
		Msg::Edited,
		Msg::Route {
			origin,
			offer: Offer::own(origin, origin, false),
		},
		Msg::Claims {
			origin,
			changes: vec![((path("cam"), "i".parse().unwrap()), Change::Live(claim))],
			floor: 1,
		},
	] {
		trunk.recv(msg).unwrap();
	}
	trunk.flush();
	viewer.poll().unwrap();
	for ms in [31, 32, 33, 34, 35, 90] {
		viewer.now = viewer.now.saturating_add(Duration::from_secs(5));
		if baseline.changed(Some(ms), viewer.now) {
			trunk.set_min_rtt(Some(ms));
		}
		viewer.poll().unwrap();
	}
	let heard: Vec<_> = read_route(&viewer.peer)
		.into_iter()
		.filter_map(|msg| match msg {
			Route::Start { claim, .. } => Some((None, claim.hops, claim.min_rtt)),
			Route::Update { id, claim } => Some((Some(id), claim.hops, claim.min_rtt)),
			Route::End { .. } => panic!("lost claim"),
			_ => None,
		})
		.collect();
	assert_eq!(heard, [(None, Some(2), Some(37)), (Some(0), Some(2), Some(97))]);
}

#[test]
fn an_idle_link_wakes_for_transport_samples_and_keeps_the_last_deferred_change() {
	use crate::route::relay::{Edit, Port, Role};
	use std::sync::atomic::{AtomicBool, Ordering};
	struct Flag(AtomicBool);
	impl std::task::Wake for Flag {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let mut router = None;
	let (mut publisher, mut route) = Victim::edge(|config| {
		router = Some(config.services[&Service::Moq].node.clone());
		config
	});
	let port = Port {
		min_rtt: None,
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		reach: true,
		role: Role::Scoped(Vec::new()),
	};
	let viewer = router.unwrap().connect(crate::route::session_tag(), port).unwrap();
	viewer
		.recv(Msg::Ask(Edit {
			remove: Vec::new(),
			add: vec![Path::empty()],
		}))
		.unwrap();
	viewer.flush();
	let mut live = claim("cam");
	let Route::Start { claim, .. } = &mut live else {
		unreachable!()
	};
	claim.min_rtt = Some(7);
	claim.hops = Some(1);
	send(&mut route, &live);
	publisher.poll().unwrap();
	let seen = || {
		std::iter::from_fn(|| viewer.try_wire())
			.filter_map(|msg| match msg {
				Msg::Announce { changes } => Some(changes),
				_ => None,
			})
			.flatten()
			.map(|(_, change)| {
				let Change::Live(claim) = change else {
					panic!("lost claim")
				};
				(claim.hops, claim.min_rtt)
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(seen(), [(Some(2), None)]);
	let wire = publisher.link.session().wire().unwrap();
	let awake = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(awake.clone().into());
	let start = publisher.now;
	let at = |ms| start.saturating_add(Duration::from_millis(ms));
	publisher.driver.poll(start, &waiter).unwrap();
	let mut sample = |time, ms| {
		awake.0.store(false, Ordering::SeqCst);
		wire.set_min_rtt(Some(Duration::from_millis(ms)));
		assert!(awake.0.load(Ordering::SeqCst), "no wake for {ms} ms");
		publisher.driver.poll(at(time), &waiter).unwrap()
	};
	sample(50, 30);
	assert_eq!(seen(), [(Some(2), Some(37))]);
	sample(1000, 60);
	assert_eq!(sample(2000, 90), Some(at(5050)));
	assert!(seen().is_empty());
	publisher.driver.poll(at(5050), &waiter).unwrap();
	assert_eq!(seen(), [(Some(2), Some(97))]);
}
