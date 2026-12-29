//! Datagram flows, dialed and granted as tunnels are.

use std::{collections::VecDeque, sync::Arc, task::Poll, time::Duration};

use bytes::{Buf, Bytes};
use kio::clock::{now, sim};
use kixel_net::{
	NodeId,
	auth::Grant,
	datagram::{Acceptor, Config, Flow, Limits, Port, Switch},
	link::{self, Accept, Attach, CloseCode, Link, ResetCode, Service},
	stream::{Claim, Error, Metadata, RefuseCode, Role},
	transport::{
		Address,
		memory::{self, RecvStream, SendStream, Session},
		poll::{self, RecvStream as _, SendStream as _, Session as _},
	},
};

use crate::stream::support::{HOP, dial, identity, path, prefixes, settle, who};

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

	fn run<S: poll::Session>(self, link: Link<S>, driver: link::Driver<S>) -> End<S> {
		sim::spawn(async move { drop(driver.run().await) });
		let config = Config::new(self.role).with_limits(self.limits);
		let service = link.service(Service::Datagram).unwrap();
		let (port, driver) = self.switch.attach(&service, config).unwrap();
		sim::spawn(driver.run());
		End { link, port }
	}
}

struct End<S: poll::Session = Session> {
	link: Link<S>,
	port: Port,
}

impl<S: poll::Session> End<S> {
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
	connect_over(near, far, dialer, listener).await
}

async fn connect_over<S: poll::Session>(near: S, far: Session, dialer: Side, listener: Side) -> (End<S>, End) {
	let (link, driver) = link::connect(near, dialer.config(), now()).unwrap();
	let dialer = dialer.run(link, driver);
	let request = Accept::new(far).request().await.unwrap();
	let (link, driver) = request.ok(listener.config(), now()).unwrap();
	(dialer, listener.run(link, driver))
}

fn accept(switch: &Switch, prefix: &str) -> Acceptor {
	switch.accept(Claim::new(path(prefix))).unwrap()
}

fn accept_named(switch: &Switch, prefix: &str, name: &str) -> Acceptor {
	switch
		.accept(Claim::new(path(prefix)).with_identity(identity(name)))
		.unwrap()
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

/// Keep C busy so the only reason A would prefer it is a recent refusal on the way to B.
#[test]
fn a_refused_end_is_remembered_across_relays() {
	#[derive(Clone, Copy)]
	enum Full {
		End,
		Outbound,
		Inbound,
	}

	for full in [Full::End, Full::Outbound, Full::Inbound] {
		sim::run(async move {
			let (edge, a, b, c) = (switch(None), switch(Some(1)), switch(Some(2)), switch(Some(3)));
			let (client, _entry) = connect(Side::client(&edge), Side::serving(&a, who("alice"))).await;
			let (mut outbound, mut inbound) = (Side::mesh(&a), Side::mesh(&b));
			match full {
				Full::Outbound => outbound = outbound.flows(1),
				Full::Inbound => inbound = inbound.flows(1),
				Full::End => {}
			}
			let _ab = connect(outbound, inbound).await;
			let _ac = connect(Side::mesh(&a), Side::mesh(&c)).await;
			let at_b = accept_named(&b, "svc", "b");
			let at_c = accept_named(&c, "svc", "c");
			let other = accept_named(&b, "other", "other");
			settle().await;

			let mut busy = client.port.dial(dial("svc").with_identity(identity("c"))).unwrap();
			let _held = (at_c.accept().await.accept(), busy.accepted().await.unwrap());
			// Fill the link without increasing the count for B's service.
			let blocker = match full {
				Full::End => None,
				_ => Some(open(&client.port, "other", &other).await),
			};
			let mut first = client.port.dial(dial("svc")).unwrap();
			if matches!(full, Full::End) {
				at_b.accept().await.refuse(RefuseCode::NO_CAPACITY);
			}
			assert_eq!(
				first.accepted().await.unwrap_err(),
				Error::Refused(RefuseCode::NO_CAPACITY)
			);
			assert!(at_c.poll_accept(&kio::Waiter::noop()).is_pending());
			drop(blocker);
			settle().await;

			let later = open(&client.port, "svc", &at_c).await;
			crosses(&later.0, &later.1).await;
			let mut named = client.port.dial(dial("svc").with_identity(identity("b"))).unwrap();
			let taken = (at_b.accept().await.accept(), named.accepted().await.unwrap());
			drop(taken);
			settle().await;
			let recovered = open(&client.port, "svc", &at_b).await;
			crosses(&recovered.0, &recovered.1).await;
		});
	}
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

/// How long a [`Narrow`] link takes to send one datagram, whatever its size.
const TICK: Duration = Duration::from_millis(1);
/// Datagrams a [`Narrow`] link queues and still has room for more.
const ROOM: usize = 4;

/// A session that sends one datagram a [`TICK`] from one queue, as QUIC does on a slow link.
struct Narrow {
	inner: Session,
	queue: kio::Shared<VecDeque<Bytes>>,
}

impl Narrow {
	fn new(inner: Session) -> Self {
		let queue = kio::Shared::new(VecDeque::<Bytes>::new());
		let (session, held) = (inner.clone(), queue.clone());
		sim::spawn(async move {
			loop {
				held.wait(|held| match held.is_empty() {
					true => Poll::Pending,
					false => Poll::Ready(()),
				})
				.await;
				kio::clock::sleep(TICK).await;
				let Some(mut datagram) = held.lock().pop_front() else {
					break;
				};
				if session.send_datagram_buf(&mut datagram, Default::default()).is_err() {
					break;
				}
			}
		});
		Self { inner, queue }
	}
}

impl poll::Session for Narrow {
	type SendStream = SendStream;
	type RecvStream = RecvStream;
	type Error = memory::Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<RecvStream, memory::Error>> {
		self.inner.poll_accept_uni(waiter)
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(SendStream, RecvStream), memory::Error>> {
		self.inner.poll_accept_bi(waiter)
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<SendStream, memory::Error>> {
		self.inner.poll_open_uni(waiter, options)
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(SendStream, RecvStream), memory::Error>> {
		self.inner.poll_open_bi(waiter, options)
	}

	fn send_group(&self, priority: i64) -> Option<poll::Ungrouped> {
		self.inner.send_group(priority)
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		_: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Result<(), memory::Error> {
		let mut queue = self.queue.lock();
		queue.push_back(payload.copy_to_bytes(payload.remaining()));
		assert!(queue.len() <= ROOM, "sent without waiting for room");
		Ok(())
	}

	fn poll_datagram_ready(
		&self,
		waiter: &kio::Waiter,
		_: poll::SendOptions<'_, poll::Ungrouped>,
	) -> Poll<Result<(), memory::Error>> {
		if let Poll::Ready(err) = self.inner.poll_closed(waiter) {
			return Poll::Ready(Err(err));
		}
		let room = self.queue.poll(waiter, |queue| match queue.len() < ROOM {
			true => Poll::Ready(()),
			false => Poll::Pending,
		});
		room.map(|_| Ok(()))
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, memory::Error>> {
		self.inner.poll_recv_datagram(waiter)
	}

	fn max_datagram_size(&self) -> usize {
		self.inner.max_datagram_size()
	}

	fn protocol(&self) -> Option<&str> {
		self.inner.protocol()
	}

	fn address(&self) -> Address {
		self.inner.address()
	}

	fn close(&self, code: u32, reason: &str) {
		self.inner.close(code, reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<memory::Error> {
		self.inner.poll_closed(waiter)
	}
}

/// Two ends with a [`Narrow`] link from the first, which holds up to `buffer` bytes for each flow.
async fn narrow(buffer: usize) -> (End<Narrow>, End, Acceptor) {
	let (a, b) = (switch(Some(1)), switch(Some(2)));
	let (near, far) = memory::pair(memory::Config::default());
	let mut dialer = Side::mesh(&a);
	dialer.limits.buffer = buffer;
	let (near, far) = connect_over(Narrow::new(near), far, dialer, Side::mesh(&b)).await;
	let acceptor = accept(&b, "svc");
	settle().await;
	(near, far, acceptor)
}

/// Datagrams that say which they are, as many as are still there to read.
fn numbers(flow: &Flow) -> Vec<u32> {
	std::iter::from_fn(|| match flow.poll_recv(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(mut payload))) => Some(payload.get_u32()),
		_ => None,
	})
	.collect()
}

/// On a link that floods want more of than it has, each flow gets as much, one that wants less
/// gets all it wants without waiting behind them, and each loses only its own oldest.
#[test]
fn flows_take_turns_on_a_slow_link() {
	const FLOODS: usize = 3;
	const TICKS: u32 = 1000;
	sim::run(async {
		let (near, _far, acceptor) = narrow(8 * 1024).await;
		let mut floods = Vec::new();
		for _ in 0..FLOODS {
			floods.push(open(&near.port, "svc", &acceptor).await);
		}
		let quiet = open(&near.port, "svc", &acceptor).await;

		let sends = async {
			for tick in 0..TICKS {
				for (n, (flood, _)) in floods.iter().enumerate() {
					// Each more than the last, and the first alone more than the link takes.
					for burst in 0..=n as u32 + 1 {
						let mut payload = vec![0; 200];
						payload[..4].copy_from_slice(&(tick * 10 + burst).to_be_bytes());
						flood.send(payload).unwrap();
					}
				}
				if tick % 20 == 0 {
					quiet.0.send(Bytes::copy_from_slice(&tick.to_be_bytes())).unwrap();
				}
				kio::clock::sleep(TICK).await;
			}
		};
		let start = now();
		let mut got = vec![Vec::new(); FLOODS];
		let reads = async {
			for expected in (0..TICKS).step_by(20) {
				let mut payload = quiet.1.recv().await.unwrap().unwrap();
				assert_eq!(payload.get_u32(), expected, "lost or reordered");
				let took = now() - start.saturating_add(TICK * expected);
				// What the link had queued, a turn of each flood, and its own.
				let most = TICK * (ROOM + FLOODS + 1) as u32;
				assert!(took <= most, "{expected} took {took:?} of {most:?}");
				for (got, (_, flood)) in got.iter_mut().zip(&floods) {
					got.extend(numbers(flood));
				}
			}
		};
		kio::wait({
			let (mut sends, mut reads) = (Box::pin(sends), Box::pin(reads));
			let (mut sent, mut read) = (false, false);
			move |waiter| {
				sent = sent || waiter.poll_future(sends.as_mut()).is_ready();
				read = read || waiter.poll_future(reads.as_mut()).is_ready();
				match sent && read {
					true => Poll::Ready(()),
					false => Poll::Pending,
				}
			}
		})
		.await;

		let counts: Vec<_> = got.iter().map(Vec::len).collect();
		let (least, most) = (counts.iter().min().unwrap(), counts.iter().max().unwrap());
		assert!(most - least <= 2 * FLOODS, "{counts:?}");
		assert!(counts.iter().sum::<usize>() >= TICKS as usize * 8 / 10, "{counts:?}");
		for got in &got {
			assert!(got.is_sorted());
			// It is behind by no more than its own buffer: the oldest go, not the newest.
			let behind = TICKS * 10 - got.last().unwrap();
			assert!(behind < 200 * 10, "{behind}");
		}
	});
}

/// Flows that wait their turn end with the link, and one of them alone gives up its place.
#[test]
fn a_flow_in_line_can_end() {
	sim::run(async {
		let (near, _far, acceptor) = narrow(64 * 1024).await;
		let (gone, stays) = (
			open(&near.port, "svc", &acceptor).await,
			open(&near.port, "svc", &acceptor).await,
		);
		for n in 0..100u32 {
			for flow in [&gone.0, &stays.0] {
				flow.send(Bytes::copy_from_slice(&n.to_be_bytes())).unwrap();
			}
		}
		kio::clock::sleep(TICK * 20).await;
		// The far end is done with it, so what is left of it takes no more turns.
		drop(gone.1);
		assert_eq!(gone.0.recv().await.unwrap(), None);
		kio::clock::sleep(TICK * 110).await;
		assert_eq!(numbers(&stays.1), (0..100).collect::<Vec<_>>());

		for _ in 0..100 {
			stays.0.send(&b"wait"[..]).unwrap();
		}
		kio::clock::sleep(TICK).await;
		near.link.close(CloseCode::NO_ERROR, "done");
		assert_eq!(stays.0.recv().await, Err(Error::Reset(ResetCode::SESSION_CLOSED)));
	});
}

/// What a flow sent before it ended is sent whole, ahead of its end, however slow the link.
#[test]
fn a_flow_in_line_is_sent_before_its_end() {
	sim::run(async {
		let (near, _far, acceptor) = narrow(64 * 1024).await;
		let (dialer, far) = open(&near.port, "svc", &acceptor).await;
		for n in 0..50u32 {
			dialer.send(Bytes::copy_from_slice(&n.to_be_bytes())).unwrap();
		}
		kio::clock::sleep(TICK * 5).await;
		drop(dialer);
		let mut got = Vec::new();
		while let Some(mut payload) = far.recv().await.unwrap() {
			got.push(payload.get_u32());
		}
		// The transport's own queue is not the flow's: its end may overtake what that holds.
		assert!(got.len() >= 50 - ROOM, "{got:?}");
		assert_eq!(got, (0..got.len() as u32).collect::<Vec<_>>());
	});
}

/// However many flows want more than a slow link has, none waits longer than what they may all
/// have waiting takes to send.
#[test]
fn more_floods_wait_no_longer() {
	const FLOODS: usize = 16;
	const PAYLOAD: usize = 200;
	const BUFFER: usize = 8 * 1024;
	sim::run(async {
		let (near, _far, acceptor) = narrow(BUFFER).await;
		let mut floods = Vec::new();
		for _ in 0..FLOODS {
			floods.push(open(&near.port, "svc", &acceptor).await);
		}
		let start = now();
		let mut got = [0; FLOODS];
		let mut longest = Duration::ZERO;
		for tick in 0..2000u32 {
			// Together twice what the link takes.
			for (n, (flood, _)) in floods.iter().enumerate() {
				if tick as usize % (FLOODS / 2) == n % (FLOODS / 2) {
					let mut payload = vec![0; PAYLOAD];
					payload[..4].copy_from_slice(&tick.to_be_bytes());
					flood.send(payload).unwrap();
				}
			}
			kio::clock::sleep(TICK).await;
			for (got, (_, flood)) in got.iter_mut().zip(&floods) {
				for sent in numbers(flood) {
					*got += 1;
					longest = longest.max(now() - start.saturating_add(TICK * sent));
				}
			}
		}
		// Four flows' buffers, a turn of each, and what the link had queued.
		let most = TICK * (4 * BUFFER / PAYLOAD + FLOODS + ROOM) as u32;
		assert!(longest <= most, "{longest:?} of {most:?}");
		assert!(got.iter().sum::<u32>() >= 1700, "{got:?}");
		assert!(got.iter().max().unwrap() - got.iter().min().unwrap() <= 2, "{got:?}");
	});
}

/// A burst loses nothing for how many other flows are in line, while they all hold little.
#[test]
fn a_burst_among_many_flows_arrives_whole() {
	const FLOWS: usize = 60;
	const BURST: u32 = 20;
	sim::run(async {
		let (near, _far, acceptor) = narrow(8 * 1024).await;
		let mut flows = Vec::new();
		for _ in 0..FLOWS {
			flows.push(open(&near.port, "svc", &acceptor).await);
		}
		let sent = |n| if n % 30 == 0 { BURST } else { 1 };
		for (n, (flow, _)) in flows.iter().enumerate() {
			for burst in 0..sent(n) {
				let mut payload = vec![0; 200];
				payload[..4].copy_from_slice(&burst.to_be_bytes());
				flow.send(payload).unwrap();
			}
		}
		kio::clock::sleep(TICK * 200).await;
		for (n, (_, flow)) in flows.iter().enumerate() {
			assert_eq!(numbers(flow), (0..sent(n)).collect::<Vec<_>>(), "flow {n}");
		}
	});
}
