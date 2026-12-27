//! Datagram flows, dialed and granted as tunnels are.

use std::{sync::Arc, task::Poll};

use bytes::Bytes;
use kio::clock::{now, sim};
use kixel_net::{
	NodeId,
	auth::Grant,
	datagram::{Acceptor, Config, Flow, Limits, Port, Switch},
	link::{self, Accept, Attach, CloseCode, Link, ResetCode, Service},
	stream::{Claim, Error, Metadata, RefuseCode, Role},
	transport::{
		memory::{self, RecvStream, SendStream, Session},
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
};

use crate::support::{HOP, dial, path, prefixes, settle, who};

fn switch(id: Option<u64>) -> Switch {
	let (switch, timers) = Switch::new(id.map(|id| NodeId::new(id).unwrap()), now());
	sim::spawn(timers.run());
	switch
}

/// One end of a link to be.
struct Side {
	switch: Switch,
	role: Role,
	grant: Grant,
	limits: Limits,
}

impl Side {
	fn new(switch: &Switch, role: Role) -> Self {
		Self {
			switch: switch.clone(),
			role,
			grant: Grant::tunnel(),
			limits: Limits::default(),
		}
	}

	fn client(switch: &Switch) -> Self {
		Self::new(switch, Role::Client)
	}

	fn serving(switch: &Switch, metadata: Metadata) -> Self {
		Self::new(switch, Role::Relay(Arc::new(move |_| Some(metadata.clone()))))
	}

	fn mesh(switch: &Switch) -> Self {
		Self::new(switch, Role::Mesh)
	}

	fn grant(mut self, grant: Grant) -> Self {
		self.grant = grant;
		self
	}

	fn flows(mut self, flows: usize) -> Self {
		self.limits.flows = flows;
		self
	}

	fn config(&self) -> link::Config {
		let attach = Attach::new(self.switch.node().clone()).with_local(matches!(self.role, Role::Relay(_)));
		let config = link::Config::new()
			.with_grant(self.grant.clone())
			.with_service(Service::Datagram, attach);
		match self.role {
			Role::Client => config,
			_ => config.with_node(self.switch.node().me().relay),
		}
	}

	fn run(self, link: Link<Session>, driver: link::Driver<Session>) -> End {
		sim::spawn(async move { drop(driver.run().await) });
		let config = Config::new(self.role).with_limits(self.limits);
		let service = link.service(Service::Datagram).unwrap();
		let (port, driver) = self.switch.attach(&service, config).unwrap();
		sim::spawn(driver.run());
		End { link, port }
	}
}

struct End {
	link: Link<Session>,
	port: Port,
}

impl End {
	async fn refused(&self, at: &str) -> RefuseCode {
		match self.port.dial(dial(at)).unwrap().accepted().await {
			Err(Error::Refused(code)) => code,
			other => panic!("{at}: {other:?}"),
		}
	}
}

async fn connect(dialer: Side, listener: Side) -> (End, End) {
	let mut transport = memory::Config::default();
	transport.latency = HOP;
	let (near, far) = memory::pair(transport);
	let (link, driver) = link::connect(near, dialer.config(), now()).unwrap();
	let dialer = dialer.run(link, driver);
	let request = Accept::new(far).request().await.unwrap();
	let (link, driver) = request.ok(listener.config(), now()).unwrap();
	(dialer, listener.run(link, driver))
}

fn accept(switch: &Switch, prefix: &str) -> Acceptor {
	switch.accept(Claim::new(path(prefix))).unwrap()
}

/// A flow `port` dials to `acceptor`: the dialer's end, then the acceptor's.
async fn open(port: &Port, at: &str, acceptor: &Acceptor) -> (Flow, Flow) {
	let mut dialing = port.dial(dial(at)).unwrap();
	let far = acceptor.accept().await.accept();
	(dialing.accepted().await.unwrap(), far)
}

async fn crosses(near: &Flow, far: &Flow) {
	for (from, to) in [(near, far), (far, near)] {
		for payload in [&b"ping"[..], b"", b"pong"] {
			from.send(payload).unwrap();
			assert_eq!(to.recv().await.unwrap().unwrap(), payload);
		}
	}
}

/// Ends that claim a path alike share its flows, each going where fewer are open.
#[test]
fn flows_spread_over_ends_that_tie() {
	sim::run(async {
		let (edge, a) = (switch(None), switch(Some(1)));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let mut ends = Vec::new();
		for _ in 0..2 {
			let end = switch(None);
			let link = connect(Side::client(&end), Side::serving(&a, who("bob"))).await;
			ends.push((accept(&end, "svc"), link));
		}
		settle().await;

		let mut held = [Vec::new(), Vec::new()];
		for _ in 0..8 {
			let mut dialing = client.port.dial(dial("svc")).unwrap();
			let (at, incoming) = kio::wait(|waiter| {
				for (at, (acceptor, _)) in ends.iter().enumerate() {
					if let Poll::Ready(incoming) = acceptor.poll_accept(waiter) {
						return Poll::Ready((at, incoming));
					}
				}
				Poll::Pending
			})
			.await;
			let far = incoming.accept();
			held[at].push((dialing.accepted().await.unwrap(), far));
		}
		assert_eq!(held.each_ref().map(Vec::len), [4, 4]);

		// Those that ended count no more.
		held[0].clear();
		settle().await;
		for _ in 0..4 {
			held[0].push(open(&client.port, "svc", &ends[0].0).await);
		}
	});
}

/// An edge, two relays, and another edge: whole datagrams cross both ways, apart from those of
/// other flows, and each end hears once the other is done.
#[test]
fn flows_cross_relays() {
	sim::run(async {
		let (edge, a, b, far) = (switch(None), switch(Some(1)), switch(Some(2)), switch(None));
		let (client, _first) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let _second = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let _third = connect(Side::client(&far), Side::serving(&b, who("bob"))).await;
		let acceptor = accept(&far, "svc");
		settle().await;

		let mut dialing = client.port.dial(dial("svc/udp")).unwrap();
		let incoming = acceptor.accept().await;
		assert_eq!((incoming.path(), incoming.prefix()), (&path("svc/udp"), &path("svc")));
		assert_eq!((incoming.protocol(), incoming.metadata()), ("test", &who("alice")));
		let far = incoming.accept();
		let near = dialing.accepted().await.unwrap();
		let other = open(&client.port, "svc/other", &acceptor).await;
		crosses(&near, &far).await;
		crosses(&other.0, &other.1).await;

		// The memory transport carries 1,200 bytes, of which the context and Flow ID take two.
		assert_eq!((near.max_datagram_size(), far.max_datagram_size()), (1198, 1198));
		near.send(vec![1; 1199]).unwrap();
		near.send(vec![2; 1198]).unwrap();
		assert_eq!(
			far.recv().await.unwrap().unwrap(),
			vec![2; 1198],
			"the larger one is lost"
		);

		drop(near);
		assert_eq!(far.recv().await.unwrap(), None);
		drop(other.1);
		assert_eq!(other.0.recv().await.unwrap(), None);
	});
}

/// A refusal comes back as it was given, and a dialer that gives up is not waited for.
#[test]
fn answers_and_hangups_cross() {
	sim::run(async {
		let (edge, a, far) = (switch(None), switch(Some(1)), switch(None));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice")).flows(1)).await;
		let _exit = connect(Side::client(&far), Side::serving(&a, who("bob"))).await;
		let acceptor = accept(&far, "svc");
		settle().await;

		assert_eq!(client.refused("elsewhere").await, RefuseCode::UNROUTABLE);
		let mut dialing = client.port.dial(dial("svc")).unwrap();
		acceptor.accept().await.refuse(RefuseCode::UNSUPPORTED_PROTOCOL);
		assert_eq!(
			dialing.accepted().await.unwrap_err(),
			Error::Refused(RefuseCode::UNSUPPORTED_PROTOCOL)
		);

		let dialing = client.port.dial(dial("svc")).unwrap();
		let incoming = acceptor.accept().await;
		drop(dialing);
		assert_eq!(
			incoming.accept().recv().await,
			Err(Error::Reset(ResetCode::CANCELLED)),
			"nobody is there"
		);
		// Its place is free again, as is that of a flow that ends.
		settle().await;
		for _ in 0..2 {
			let (near, far) = open(&client.port, "svc", &acceptor).await;
			assert_eq!(client.refused("svc").await, RefuseCode::NO_CAPACITY);
			crosses(&near, &far).await;
			drop(far);
			settle().await;
		}
	});
}

/// `dial` and `accept` stand alone: what a grant says of MoQ opens no flow.
#[test]
fn a_media_grant_carries_no_flow() {
	sim::run(async {
		let (edge, a) = (switch(None), switch(Some(1)));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice")).grant(Grant::moq())).await;
		let (_acceptor, _claimed) = (accept(&a, "svc"), accept(&edge, "mine"));
		settle().await;
		assert_eq!(client.refused("svc").await, RefuseCode::UNAUTHORIZED);
		let unroutable = Error::Refused(RefuseCode::UNROUTABLE);
		assert_eq!(a.dial(&dial("mine")).await.unwrap_err(), unroutable);
	});
}

/// Only a relay says who dials.
#[test]
fn a_client_that_says_who_dials_is_refused() {
	sim::run(async {
		let (edge, a) = (switch(None), switch(Some(1)));
		let (client, _entry) = connect(Side::mesh(&edge), Side::serving(&a, who("alice"))).await;
		let _acceptor = accept(&a, "svc");
		assert_eq!(client.refused("svc").await, RefuseCode::UNAUTHORIZED);

		let honest = switch(None);
		let (client, _entry) = connect(Side::client(&honest), Side::serving(&a, who("alice"))).await;
		let said = client.port.dial(dial("svc").with_metadata(who("root")));
		assert!(matches!(said, Err(Error::Invalid(_))));
	});
}

/// A grant that no longer covers a flow cuts it for both ends, on whichever side the grant was, and
/// leaves the rest alone.
#[test]
fn narrowing_a_grant_cuts_what_it_no_longer_covers() {
	sim::run(async {
		let (edge, a, far) = (switch(None), switch(Some(1)), switch(None));
		let (client, entry) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let (_server, exit) = connect(Side::client(&far), Side::serving(&a, who("bob"))).await;
		let (red, blue) = (accept(&far, "red"), accept(&far, "blue"));
		settle().await;
		let (red, blue) = (
			open(&client.port, "red", &red).await,
			open(&client.port, "blue", &blue).await,
		);
		let cut = Err(Error::Reset(ResetCode::UNAUTHORIZED));

		entry.link.grant(Grant::tunnel().with_dial(prefixes(&["blue"])));
		assert_eq!((red.0.recv().await, red.1.recv().await), (cut.clone(), cut.clone()));
		assert_eq!(red.0.send(&b"late"[..]), Err(Error::Reset(ResetCode::UNAUTHORIZED)));
		assert_eq!(client.refused("red").await, RefuseCode::UNAUTHORIZED);
		crosses(&blue.0, &blue.1).await;

		exit.link.grant(Grant::tunnel().with_accept(prefixes(&["red"])));
		assert_eq!((blue.0.recv().await, blue.1.recv().await), (cut.clone(), cut));
		assert_eq!(client.refused("blue").await, RefuseCode::UNROUTABLE);
	});
}

/// Closing one link ends the flows across it, at both of their ends.
#[test]
fn a_lost_link_cuts_its_flows() {
	sim::run(async {
		let (edge, a, far) = (switch(None), switch(Some(1)), switch(None));
		let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
		let (server, _exit) = connect(Side::client(&far), Side::serving(&a, who("bob"))).await;
		let acceptor = accept(&far, "svc");
		settle().await;
		let (near, far) = open(&client.port, "svc", &acceptor).await;
		server.link.close(CloseCode::NO_ERROR, "done");
		let lost = Err(Error::Reset(ResetCode::SESSION_CLOSED));
		assert_eq!((near.recv().await, far.recv().await), (lost.clone(), lost));
	});
}

/// Send `bytes` on a stream of its own.
async fn raw(end: &End, bytes: &[u8]) -> (SendStream, RecvStream) {
	let (mut send, recv) = end.link.session().open_bi(Default::default()).await.unwrap();
	let mut bytes = Bytes::copy_from_slice(bytes);
	while !bytes.is_empty() {
		send.write_buf(&mut bytes).await.unwrap();
	}
	(send, recv)
}

/// The messages and datagrams of a flow, byte for byte, where one of no known flow is lost.
#[test]
fn a_flow_on_the_wire() {
	sim::run(async {
		let (a, b) = (switch(Some(1)), switch(Some(2)));
		let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
		let acceptor = accept(&b, "svc");
		settle().await;
		// Flow 6, of up to 100 bytes back.
		let (mut send, mut recv) = raw(&near, &[0x11, 11, 6, 100, 3, b's', b'v', b'c', 0, 0, 0, 0, 1]).await;
		let far = acceptor.accept().await.accept();
		assert_eq!(far.max_datagram_size(), 100);
		// ACCEPT, by an application that takes whatever reaches it: the link is the dialer's to know.
		assert_eq!(
			recv.read_chunk(9).await.unwrap().unwrap(),
			&[0, 3, 0xc0, 0xff, 0xff][..]
		);

		let session = near.link.session();
		for datagram in [&[0x11, 8, b'x'][..], &[0x11], &[0x11, 6, b'y']] {
			session
				.send_datagram_buf(&mut Bytes::copy_from_slice(datagram), Default::default())
				.unwrap();
		}
		assert_eq!(far.recv().await.unwrap().unwrap(), &b"y"[..]);
		send.finish().unwrap();
		assert_eq!(far.recv().await.unwrap(), None);
		assert_eq!(recv.read_chunk(1).await.unwrap(), None);
	});
}

/// Anything else on the stream of a flow fails the link.
#[test]
fn a_malformed_flow_fails_the_link() {
	const DIAL: [u8; 13] = [0x11, 11, 6, 100, 3, b's', b'v', b'c', 0, 0, 0, 0, 1];
	let flow = |id: u8| {
		let mut dial = DIAL;
		dial[2] = id;
		dial.to_vec()
	};
	let cases = [
		("no dial", vec![vec![0x11]]),
		("the server's Flow ID", vec![flow(7)]),
		("a Flow ID in use", vec![flow(6), flow(6)]),
		("more after the dial", vec![[&DIAL[..], &[0]].concat()]),
		(
			"a size past the most",
			vec![[&[0x11, 13, 6, 0xc1, 0, 0], &DIAL[4..]].concat()],
		),
	];
	for (case, streams) in cases {
		sim::run(async move {
			let (a, b) = (switch(Some(1)), switch(Some(2)));
			let (near, _far) = connect(Side::mesh(&a), Side::mesh(&b)).await;
			let acceptor = accept(&b, "svc");
			settle().await;
			let taking = sim::spawn(async move {
				let mut flows = Vec::new();
				loop {
					flows.push(acceptor.accept().await.accept());
				}
			});
			let mut open = Vec::new();
			for bytes in &streams {
				let mut stream = raw(&near, bytes).await;
				if bytes.len() == 1 {
					stream.0.finish().unwrap();
				}
				open.push(stream);
				settle().await;
			}
			let closed = near.link.closed().await;
			assert_eq!(closed.code(), CloseCode::PROTOCOL_VIOLATION, "{case}: {closed}");
			drop(taking);
		});
	}
}
