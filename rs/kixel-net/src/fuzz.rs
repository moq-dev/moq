//! Test support, enabled by the `_fuzz` feature: fuzz target bodies for the [`link`]
//! protocol and the tunnels over it.
//!
//! Each takes raw fuzzer bytes and panics on a bug. The bodies live here rather than in the
//! root `fuzz/` package's shims because the codec is private, and so that the crate's own tests
//! replay what the fuzzer found on stable. It tracks the crate's internals, so it can change in
//! any release. See `fuzz/README.md` for the workflow.

use std::{
	collections::{BTreeMap, BTreeSet},
	fmt::Debug,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::{Poll, Wake},
	time::Duration,
};

use crate::{
	NodeId, Path, Prefix, Prefixes, Rate,
	auth::Grant,
	clock::{Deadlines, Instant},
	goaway::Goaway,
	link::{self, Accept, Attach, Attached, CloseCode, Config, Credential, Limits, Link, Refusal, Service},
	route::{
		Node, NodeName,
		node::{Attr, Broadcast, Change, Claim, Filing, Output},
		relay::{Edit, Hop, Offer},
	},
	stream::{self, Claim as Accepting, Dial, Metadata, RefuseCode, Role, Switch},
	transport::{
		memory,
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
	wire::{self, Decoder, Encoder, Message, Route},
};

mod tunnels;

pub use tunnels::kixel_tunnels;

type Session = memory::Session;
type SendStream = <Session as crate::transport::poll::Session>::SendStream;
type RecvStream = <Session as crate::transport::poll::Session>::RecvStream;

/// Values off the front of the fuzzer's input, all zero past its end.
struct Input<'a>(&'a [u8]);

impl Input<'_> {
	fn done(&self) -> bool {
		self.0.is_empty()
	}

	fn u8(&mut self) -> u8 {
		let Some((first, rest)) = self.0.split_first() else {
			return 0;
		};
		self.0 = rest;
		*first
	}

	fn below(&mut self, bound: u8) -> u8 {
		self.u8() % bound
	}

	fn flag(&mut self) -> bool {
		self.u8() & 1 == 1
	}

	fn bytes(&mut self, max: usize) -> &[u8] {
		let len = usize::from(self.u8()).min(max).min(self.0.len());
		let (head, rest) = self.0.split_at(len);
		self.0 = rest;
		head
	}

	/// One of a few paths that nest, so that prefixes meet the claims within them.
	fn path(&mut self) -> Path {
		const PATHS: [&str; 10] = ["", "a", "a/b", "a/b/c", "a/.h", "a/.h/d", "ab", "c", "c/d", ".top"];
		Path::new(PATHS[usize::from(self.below(PATHS.len() as u8))]).expect("a valid path")
	}

	fn prefixes(&mut self) -> Prefixes {
		let count = self.below(3);
		(0..count)
			.map(|_| Prefix::try_from(self.path().as_str()).expect("every path is a prefix"))
			.collect()
	}

	fn grant(&mut self) -> Grant {
		match self.below(3) {
			0 => Grant::all(),
			_ => Grant::default()
				.with_publish(self.prefixes())
				.with_subscribe(self.prefixes())
				.with_dial(self.prefixes())
				.with_accept(self.prefixes())
				.with_push(self.prefixes())
				.with_listen(self.prefixes()),
		}
	}
}

/// Decode `data` as one message, chosen by its first byte. Whatever decodes has to survive an
/// encode and a second decode.
pub fn kixel_wire(data: &[u8]) {
	let Some((kind, data)) = data.split_first() else {
		return;
	};
	match kind % 9 {
		0 => round_trip::<wire::Setup>(data),
		1 => round_trip::<wire::Auth>(data),
		2 => round_trip::<wire::AuthReply>(data),
		3 => round_trip::<wire::Goaway>(data),
		4 => round_trip::<wire::Probe>(data),
		5 => round_trip::<Route>(data),
		// Metadata against the rules decodes, to refuse one tunnel, and is never passed on.
		7 if decode::<wire::Dial>(data).is_some_and(|dial| dial.metadata.is_err()) => {}
		7 => round_trip::<wire::Dial>(data),
		8 => round_trip::<wire::Verdict>(data),
		_ => {
			if let Ok(Some(header)) = wire::Header::decode(&mut Decoder::new(data)) {
				let mut out = Encoder::default();
				header.encode(&mut out);
				let again = wire::Header::decode(&mut Decoder::new(&out.into_inner()));
				assert_eq!(again, Ok(Some(header)));
			}
		}
	}
}

fn decode<M: Message>(data: &[u8]) -> Option<M> {
	let mut buf = Decoder::new(data);
	let (typ, len) = wire::frame::<M>(&mut buf).ok()?;
	M::decode(typ, Decoder::new(buf.bytes(len).ok()?)).ok()
}

fn round_trip<M: Message + PartialEq + Debug>(data: &[u8]) {
	let Some(msg) = decode::<M>(data) else { return };
	// Every value has one shortest form, so what was read never outgrows its message.
	let bytes = msg.to_vec().expect("a decoded message encodes");
	assert_eq!(decode::<M>(&bytes).as_ref(), Some(&msg));
}

/// A fuzz target's name and body.
pub type Target = (&'static str, fn(&[u8]));

/// Every target.
pub const TARGETS: [Target; 4] = [
	("kixel_wire", kixel_wire),
	("kixel_link", kixel_link),
	("kixel_claims", kixel_claims),
	("kixel_tunnels", kixel_tunnels),
];

/// One input to start fuzzing a target from.
pub struct Seed {
	/// The target's name.
	pub target: &'static str,
	/// The input.
	pub data: Vec<u8>,
}

/// The starting corpus: a message of each kind, a peer that gets as far as exchanging claims and
/// one that exchanges routes, two ends that claim, grant and watch, and tunnels across relays.
pub fn seeds() -> Vec<Seed> {
	fn wire(kind: u8, msg: &impl Message) -> Seed {
		let mut data = vec![kind];
		data.extend(msg.to_vec().expect("a small message"));
		Seed {
			target: "kixel_wire",
			data,
		}
	}
	let mut seeds = vec![
		wire(
			0,
			&wire::Setup {
				node: Some(node_id(1)),
				path: Some("/a?b".to_owned()),
				cost: 2,
				priority: 3,
				credential: Some("x".into()),
				services: Service::ALL.into(),
				probe: wire::ProbeLevel::Increase,
				implementation: Some("a/1".to_owned()),
				reach: Service::ALL.into(),
			},
		),
		wire(
			1,
			&wire::Auth {
				credential: Some("x".into()),
			},
		),
		wire(
			2,
			&wire::AuthReply::Ok {
				publish: Grant::all().publish,
				subscribe: Prefixes::default(),
				dial: Prefixes::default(),
				accept: Prefixes::default(),
				push: Prefixes::default(),
				listen: Prefixes::default(),
				expires: Some(1000),
			},
		),
		wire(
			2,
			&wire::AuthReply::Error {
				code: 2,
				reason: "no".to_owned(),
			},
		),
		wire(
			3,
			&wire::Goaway {
				uri: "https://a/".to_owned(),
				timeout: Some(Duration::from_secs(1)),
			},
		),
		wire(
			4,
			&wire::Probe {
				bitrate: Some(Rate::from_bps(1)),
				rtt: Some(Duration::from_millis(1)),
				min_rtt: Some(Duration::ZERO),
			},
		),
		wire(
			7,
			&wire::Dial {
				path: Path::new("a/b").expect("a valid path"),
				identity: Some("i".parse().expect("a valid Identity")),
				node: Some(NodeName::new(node_id(1))),
				protocol: "p".to_owned(),
				metadata: Ok(Some(Metadata::new([("k", "v")]).expect("within the limits"))),
			},
		),
		wire(8, &wire::Verdict::Accept),
		wire(8, &wire::Verdict::Refuse(RefuseCode::NO_CAPACITY)),
	];
	for kind in 0..14 {
		// Its cost, its kind, and a few small numbers.
		seeds.push(wire(5, &message(&mut Input(&[1, kind, 1, 1, 1, 1, 1, 1]))));
	}
	// The peer takes the grant, opens its Route Stream, answers the request for its claims, and
	// sends one.
	let grants = [9, 3, 0];
	let ok = [9, 9, 0, 9, 1];
	let start = [9, 9, 0, 0, 1, 1];
	let floor = [9, 9, 0, 4, 0, 1, 1];
	let offer = [9, 9, 0, 10, 0, 0, 1];
	for client in [0, 1] {
		let edge = [&[0x38 | client][..], &grants, &[9, 1, 0, 0], &ok, &start].concat();
		let relay = [
			&[0x7c | client][..],
			&grants,
			&[9, 1, 0, 1],
			&ok,
			&offer,
			&start,
			&floor,
		]
		.concat();
		// It dials what the link accepts, takes what the link dials, and both sides write.
		let tunnels = [
			&[0xb8 | client][..],
			&grants,
			&[
				9, 14, 1, 0, 14, 0, 1, 15, 0, 9, 5, 3, 1, 2, 3, 0, 14, 1, 1, 0, 9, 15, 0, 0, 15, 0,
			],
		]
		.concat();
		seeds.extend([edge, relay, tunnels].map(|data| Seed {
			target: "kixel_link",
			data,
		}));
	}
	// Both ends grant everything and claim, one watches less, and the other grants less.
	let data = vec![
		0, 0, 6, 0, 7, 0, 0, 1, 1, 1, 7, 1, 14, 10, 1, 0, 1, 1, 14, 7, 1, 1, 2, 0, 0, 0,
	];
	seeds.push(Seed {
		target: "kixel_claims",
		data,
	});
	seeds.push(Seed {
		target: "kixel_tunnels",
		data: tunnels::seed(),
	});
	seeds
}

#[derive(Default)]
struct Flag(AtomicBool);

impl Wake for Flag {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

/// Polls something at an instant, for when to do so next. An error once it is over.
type Machine = Box<dyn FnMut(Instant, &kio::Waiter) -> Result<Option<Instant>, ()>>;

fn link_driver(mut driver: link::Driver<Session>) -> Machine {
	Box::new(move |now, waiter| driver.poll(now, waiter).map_err(drop))
}

fn stream_driver(mut driver: stream::Driver<Session>) -> Machine {
	Box::new(move |now, waiter| match driver.poll(now, waiter) {
		Poll::Ready(()) => Err(()),
		Poll::Pending => Ok(None),
	})
}

/// A driver, polled only once woken or due.
struct Running {
	machine: Machine,
	flag: Arc<Flag>,
	waiter: kio::Waiter,
	due: Option<Instant>,
	ended: bool,
}

impl Running {
	fn new(machine: Machine) -> Self {
		let flag = Arc::new(Flag(AtomicBool::new(true)));
		Self {
			machine,
			waiter: kio::Waiter::new(flag.clone().into()),
			flag,
			due: None,
			ended: false,
		}
	}

	/// Whether it had anything to do.
	fn poll(&mut self, now: Instant) -> bool {
		let due = self.due.is_some_and(|due| due <= now);
		if self.ended || !(self.flag.0.swap(false, Ordering::SeqCst) || due) {
			return false;
		}
		match (self.machine)(now, &self.waiter) {
			Ok(due) => self.due = due,
			Err(()) => self.ended = true,
		}
		true
	}
}

/// The clock a target moves, and the links on it.
struct World {
	clock: Deadlines,
	now: Instant,
	running: Vec<Running>,
	nodes: Vec<Node>,
}

impl World {
	fn new() -> Self {
		// Fixed, so an input replays the same.
		let now = Instant::now();
		Self {
			clock: Deadlines::with_wall(now, crate::clock::EPOCH),
			now,
			running: Vec::new(),
			nodes: Vec::new(),
		}
	}

	fn run(&mut self, machine: Machine) {
		self.running.push(Running::new(machine));
	}

	/// The switch of a relay, or of an end that forwards nothing.
	fn switch(&mut self, relay: Option<NodeId>) -> Switch {
		let (switch, mut timers) = Switch::new(relay, self.now);
		switch.reseed(self.running.len() as u64);
		self.run(Box::new(move |now, waiter| Ok(timers.poll(now, waiter))));
		switch
	}

	fn node(&mut self, id: u64, forwards: bool) -> Node {
		let node = Node::origin(node_id(id), forwards, self.clock.clone());
		self.nodes.push(node.clone());
		node
	}

	fn settle(&mut self) {
		let _entered = self.clock.enter();
		// Far more than any exchange takes, so passing it is work without end.
		for _ in 0..100_000 {
			let now = self.now;
			// Every one of them, so none waits on another's turn.
			if self
				.running
				.iter_mut()
				.fold(false, |busy, running| running.poll(now) | busy)
			{
				continue;
			}
			return;
		}
		panic!("the links never settle");
	}

	fn pass(&mut self, time: Duration) {
		let end = self.now.saturating_add(time);
		while self.now < end {
			let live = self.running.iter().filter(|running| !running.ended);
			let due = live.filter_map(|running| running.due).chain(self.clock.next()).min();
			self.now = due.map_or(end, |due| due.clamp(self.now, end));
			self.clock.advance(self.now);
			self.nodes.iter().for_each(Node::timeout);
			self.settle();
		}
	}
}

fn noop() -> kio::Waiter {
	kio::Waiter::noop()
}

fn node_id(id: u64) -> NodeId {
	NodeId::new(id).expect("not 0")
}

fn cast(path: Path) -> Broadcast {
	(path, "i".parse().expect("a valid Identity"))
}

fn attrs(cost: u64) -> Claim {
	Claim {
		min_rtt: None,
		hops: None,
		item: Attr::new(0),
		cost,
		priority: 0,
		draining: false,
		unavailable: false,
		chain: Vec::new(),
		marked: false,
	}
}

/// Run a link, as either end, against a peer that sends whatever `data` says: valid messages in
/// any order, bytes that are none, and resets. The link has to come to rest after each and hold
/// no more than its limits, or close.
pub fn kixel_link(data: &[u8]) {
	let mut input = Input(data);
	let mut world = World::new();
	let shape = input.u8();
	let client = shape & 1 == 1;
	let (peer, session) = memory::pair(memory::Config::default());
	let limits = Limits {
		claims: 8,
		claim_bytes: 64,
		..Limits::default()
	};
	let router = world.node(1, true);
	let attach = Attach::new(router.clone()).with_hidden(shape & 2 != 0);
	let switch = world.switch(Some(node_id(1)));
	let role = match (shape & 0x80 != 0, client) {
		(true, _) => Role::Mesh,
		(false, true) => Role::Client,
		(false, false) => Role::Relay(Arc::new(|path| (path.as_str() != "c").then(Metadata::default))),
	};
	let mut config = Config::new()
		.with_service(Service::Moq, attach)
		.with_service(Service::Stream, Attach::new(switch.node().clone()))
		.with_limits(limits);
	if shape & 4 != 0 {
		config = config.with_node(node_id(1));
	}
	if shape & 8 != 0 {
		config = config.with_grant(Grant::all());
	}
	let mut raw = Peer {
		session: peer,
		uni: Vec::new(),
		bi: Vec::new(),
		accepted: Vec::new(),
		heard: Vec::new(),
	};
	// A well-formed SETUP most of the time, or nothing past it is reached.
	if shape & 0x30 != 0 {
		let setup = wire::Setup {
			node: (shape & 0x40 != 0).then(|| node_id(2)),
			services: [Service::Moq, Service::Stream].into(),
			..Default::default()
		};
		raw.open(wire::stream::SETUP);
		raw.write(0, &setup.to_vec().expect("a small message"));
	}
	let started = match client {
		true => link::connect(session, config, world.now),
		false => {
			let mut accept = Accept::new(session);
			loop {
				if let Poll::Ready(request) = accept.poll_request(&noop()) {
					let Ok(request) = request else { return };
					break request.ok(config, world.now);
				}
				if input.done() {
					return;
				}
				raw.act(&mut input);
			}
		}
	};
	let Ok((link, driver)) = started else { return };
	let at = world.running.len();
	world.run(link_driver(driver));
	let service = link.service(Service::Moq).expect("attached above");
	let tunnels = stream::Config::new(role).with_limits(stream::Limits {
		tunnels: 3,
		buffer: 32,
		..Default::default()
	});
	let (port, driver) = (switch.attach(
		&link.service(Service::Stream).expect("attached above"),
		tunnels,
		world.now,
	))
	.expect("a link of this switch");
	world.run(stream_driver(driver));
	world.settle();
	let acceptor = switch
		.accept(Accepting::new(Path::new("a").expect("a valid path")).with_identity("t".parse().expect("valid")))
		.expect("its only claim");
	let (mut answers, mut sends, mut recvs) = (Vec::new(), Vec::new(), Vec::new());
	let mut presented = Vec::new();
	let mut issued = Vec::new();
	while !input.done() && !world.running[at].ended {
		match input.below(16) {
			0 => link.grant(input.grant()),
			1 => router.own(Filing::default(), cast(input.path()), Change::Live(attrs(1))),
			2 => router.own(Filing::default(), cast(input.path()), Change::Lost),
			3 => world.pass(Duration::from_millis(1 << input.below(15))),
			4 => _ = link.goaway(Goaway::new().with_timeout(Some(Duration::from_secs(input.u8().into())))),
			5 => link.probe(input.flag().then(|| Rate::from_bps(1000))),
			6 => presented.push(link.present(Credential::new("x").expect("not empty"))),
			7 => presented.clear(),
			8 => {
				let _ = service.watch(Edit {
					remove: vec![input.path()],
					add: vec![input.path()],
				});
			}
			14 => {
				let dial = Dial::new(input.path());
				if let Ok(dialed) = port.dial(dial) {
					sends.push(dialed.send);
					answers.push(dialed.answer);
				}
			}
			15 => {
				if let Poll::Ready(tunnel) = acceptor.poll_accept(&noop()) {
					assert!(tunnel.path().strip_prefix(tunnel.prefix()).is_some());
					match input.below(4) {
						0 => tunnel.refuse(RefuseCode(input.u8().into())),
						_ => {
							let (send, recv) = tunnel.accept();
							sends.push(send);
							recvs.push(recv);
						}
					}
				}
			}
			_ => raw.act(&mut input),
		}
		world.settle();
		// Its own ends keep up, so that only what the peer does stalls a tunnel.
		answers.retain_mut(|answer| match answer.poll_accepted(&noop()) {
			Poll::Ready(recv) => {
				recvs.extend(recv);
				false
			}
			Poll::Pending => true,
		});
		sends.retain_mut(|send| !matches!(send.poll_write(&noop(), b"tunnel"), Poll::Ready(Err(_))));
		recvs.retain_mut(|recv| {
			loop {
				match recv.poll_read_chunk(&noop(), usize::MAX) {
					Poll::Ready(Ok(Some(_))) => {}
					Poll::Ready(_) => break false,
					Poll::Pending => break true,
				}
			}
		});
		while let Poll::Ready(Ok(auth)) = link.poll_auth(&noop()) {
			match input.flag() {
				true => issued.push(auth.grant(input.grant())),
				false => auth.refuse(Refusal::new(CloseCode::UNAUTHORIZED, "no")),
			}
		}
		serve(&service, &mut BTreeMap::new());
		world.settle();
	}
	let live = (service.node().clone(), switch);
	drop((link, service, presented, issued));
	world.settle();
	assert!(
		world.running[at..].iter().all(|running| running.ended),
		"nothing holds the link"
	);
	for send in sends {
		assert!(send.poll_closed(&noop()).is_ready(), "its tunnels end with it");
	}
	drop(live);
}

/// The far end of [`kixel_link`]'s link.
struct Peer {
	session: Session,
	uni: Vec<SendStream>,
	bi: Vec<(SendStream, RecvStream)>,
	/// Auth Streams and others the link opened.
	accepted: Vec<(SendStream, RecvStream)>,
	/// Every other stream the link opened, kept so that dropping it stops nothing.
	heard: Vec<RecvStream>,
}

impl Peer {
	fn open(&mut self, typ: u64) {
		let mut out = Encoder::default();
		out.varint(typ);
		let bytes = out.into_inner();
		if matches!(typ, wire::stream::AUTH | wire::stream::PROBE | 0x10) {
			if let Poll::Ready(Ok(mut stream)) = self.session.poll_open_bi(&noop(), Default::default()) {
				let _ = stream.0.poll_write(&noop(), &bytes);
				self.bi.push(stream);
			}
		} else if let Poll::Ready(Ok(mut stream)) = self.session.poll_open_uni(&noop(), Default::default()) {
			let _ = stream.poll_write(&noop(), &bytes);
			self.uni.push(stream);
		}
	}

	fn write(&mut self, at: usize, bytes: &[u8]) {
		if let Some(stream) = self.uni.get_mut(at) {
			let _ = stream.poll_write(&noop(), bytes);
		}
	}

	/// Dial, or answer what the link dialed.
	fn tunnel(&mut self, input: &mut Input<'_>, dials: bool) {
		if !dials {
			let verdict = match input.below(3) {
				0 => wire::Verdict::Refuse(RefuseCode(input.u8().into())),
				_ => wire::Verdict::Accept,
			};
			let at = usize::from(input.u8()) % self.accepted.len().max(1);
			if let (Some((send, _)), Ok(bytes)) = (self.accepted.get_mut(at), verdict.to_vec()) {
				let _ = send.poll_write(&noop(), &bytes);
			}
			return;
		}
		let dial = wire::Dial {
			path: input.path(),
			identity: input.flag().then(|| "t".parse().expect("a valid Identity")),
			node: None,
			protocol: String::new(),
			metadata: Ok(input.flag().then(Metadata::default)),
		};
		self.open(Service::Stream.id());
		if let (Some((send, _)), Ok(bytes)) = (self.bi.last_mut(), dial.to_vec()) {
			let _ = send.poll_write(&noop(), &bytes);
		}
	}

	fn act(&mut self, input: &mut Input<'_>) {
		while let Poll::Ready(Ok(stream)) = self.session.poll_accept_bi(&noop()) {
			self.accepted.push(stream);
		}
		// Whatever the link says is read, so its writes never stall.
		while let Poll::Ready(Ok(mut stream)) = self.session.poll_accept_uni(&noop()) {
			while let Poll::Ready(Ok(Some(_))) = stream.poll_read_chunk(&noop(), usize::MAX) {}
			self.heard.push(stream);
		}
		let at = |input: &mut Input<'_>, len: usize| usize::from(input.u8()) % len.max(1);
		match input.below(16) {
			0 => self.open(u64::from(input.below(0x40))),
			1 => {
				self.open(wire::stream::ROUTE);
				let header = [[0x20, 0x30, 0x10, 0x12][usize::from(input.below(4))], input.below(2)];
				self.write(self.uni.len().wrapping_sub(1), &header);
			}
			2 => {
				let reply = wire::AuthReply::Ok {
					publish: input.prefixes(),
					subscribe: input.prefixes(),
					dial: input.prefixes(),
					accept: input.prefixes(),
					push: input.prefixes(),
					listen: input.prefixes(),
					expires: input.flag().then(|| input.u8().into()),
				};
				self.reply(input, &reply);
			}
			3 => {
				let all = Grant::all();
				let reply = wire::AuthReply::Ok {
					publish: all.publish,
					subscribe: all.subscribe,
					dial: all.dial,
					accept: all.accept,
					push: all.push,
					listen: all.listen,
					expires: None,
				};
				self.reply(input, &reply);
			}
			4 => {
				let bytes = input.bytes(64).to_vec();
				let at = at(input, self.uni.len());
				self.write(at, &bytes);
			}
			5 => {
				let bytes = input.bytes(64).to_vec();
				let at = at(input, self.bi.len());
				if let Some((send, _)) = self.bi.get_mut(at) {
					let _ = send.poll_write(&noop(), &bytes);
				}
			}
			6 => {
				let at = at(input, self.uni.len());
				if let Some(stream) = self.uni.get_mut(at) {
					match input.flag() {
						true => _ = stream.finish(),
						false => stream.reset(input.u8().into()),
					}
				}
			}
			7 => {
				let at = at(input, self.bi.len());
				if let Some((send, recv)) = self.bi.get_mut(at) {
					match input.flag() {
						true => _ = send.finish(),
						false => recv.stop(input.u8().into()),
					}
				}
			}
			8 => {
				let payload = input.bytes(64).to_vec();
				let _ = self
					.session
					.send_datagram_buf(&mut bytes::Bytes::from(payload), Default::default());
			}
			kind @ (14 | 15) => self.tunnel(input, kind == 14),
			_ => {
				let msg = message(input);
				let at = at(input, self.uni.len());
				if let Ok(bytes) = msg.to_vec() {
					self.write(at, &bytes);
				}
			}
		}
	}

	fn reply(&mut self, input: &mut Input<'_>, reply: &wire::AuthReply) {
		let at = usize::from(input.u8()) % self.accepted.len().max(1);
		if let (Some((send, _)), Ok(bytes)) = (self.accepted.get_mut(at), reply.to_vec()) {
			let _ = send.poll_write(&noop(), &bytes);
		}
	}
}

/// A valid message with small numbers, so that it may well mean something.
fn message(input: &mut Input<'_>) -> Route {
	let name = |input: &mut Input<'_>| NodeName::new(node_id(u64::from(input.below(4)) + 1));
	let id = |input: &mut Input<'_>| u64::from(input.below(6));
	let mut claim = attrs(input.u8().into());
	claim.hops = input.below(34).checked_sub(1);
	claim.min_rtt = input.flag().then(|| u64::from(input.u8()));
	match input.below(14) {
		0 | 1 => Route::Start {
			path: input.path(),
			identity: "i".parse().expect("a valid Identity"),
			claim,
		},
		2 => Route::End {
			id: id(input),
			lost: input.flag(),
		},
		3 => {
			claim.item.above = id(input);
			claim.chain = (0..input.below(3)).map(|_| name(input).relay).collect();
			Route::Update { id: id(input), claim }
		}
		4 | 5 => Route::Floor {
			route: id(input),
			revision: input.u8().into(),
		},
		6 => Route::Synced { prefix: id(input) },
		7 | 8 => Route::Request {
			remove: (0..input.below(3)).map(|_| id(input)).collect(),
			add: (0..input.below(3)).map(|_| (input.path(), input.flag())).collect(),
		},
		9 => Route::Ok,
		10 | 11 => {
			let hops = u64::from(input.below(3));
			let path = (0..=hops)
				.map(|session| Hop {
					node: match session == hops {
						true => NodeName::new(node_id(2)),
						false => name(input),
					},
					session,
				})
				.collect();
			Route::Offer(Offer {
				min_rtt: (hops > 0).then(|| u64::from(input.u8())),
				path,
				draining: input.flag(),
				priority: 0,
				cost: hops,
				marked: false,
			})
		}
		12 => Route::OfferEnd { id: id(input) },
		_ => Route::Dead {
			hop: Hop {
				node: name(input),
				session: id(input),
			},
			far: name(input),
		},
	}
}

/// Serve what `service` learned into `held`: each path, and whether anything reaches it.
fn serve(service: &Attached<Session>, held: &mut BTreeMap<Path, bool>) {
	while let Poll::Ready(Ok(output)) = service.poll_serve(&noop()) {
		match output {
			Output::Serve {
				origin,
				path,
				identity,
				served,
			} => {
				held.insert(path.clone(), served.available);
				service.serving(origin, &(path, identity), true);
			}
			Output::Unserve { path, .. } => _ = held.remove(&path),
		}
	}
}

/// One end of [`kixel_claims`]'s link, and what it should tell the other.
struct End {
	link: Link<Session>,
	service: Attached<Session>,
	/// What it claims.
	claims: Vec<Path>,
	/// What it grants the other end.
	grant: Grant,
	watch: Vec<Path>,
	hidden: bool,
	/// What it serves of the other end's.
	held: BTreeMap<Path, bool>,
}

impl End {
	/// What it should serve of `far`'s claims.
	fn expected(&self, far: &Self) -> Vec<Path> {
		let covered = self.grant.publish.intersect(&far.grant.subscribe);
		let mut shown = BTreeSet::new();
		for prefix in &self.watch {
			// The whole prefix, or each part of it both grants cover.
			let reads: Vec<Path> = match covered.matches(prefix.as_str()) {
				true => vec![prefix.clone()],
				false => (covered.iter())
					.map(|part| Path::new(part.as_str()).expect("every prefix here is a path"))
					.filter(|part| part.strip_prefix(prefix).is_some())
					.collect(),
			};
			for read in reads {
				for claim in &far.claims {
					let path = match claim.strip_prefix(&read) {
						Some(_) => claim,
						// One that covers all of it shows as a claim of just that.
						None if read.strip_prefix(claim).is_some() => &read,
						None => continue,
					};
					let below = path.strip_prefix(prefix).expect("within the prefix");
					if self.hidden || !below.is_hidden() {
						shown.insert(path.clone());
					}
				}
			}
		}
		shown.into_iter().collect()
	}
}

impl End {
	/// A claim of its own at `path`, under an Identity the other end never uses.
	fn broadcast(&self, path: Path) -> Broadcast {
		let identity = format!("i{}", self.service.node().me().relay.get());
		(path, identity.parse().expect("a valid Identity"))
	}
}

/// Run both ends of a link that exchanges claims through whatever claims, grants and watches
/// `data` says. Once it rests, each end serves exactly what the other claims within what it
/// watches and both grants cover.
pub fn kixel_claims(data: &[u8]) {
	let mut input = Input(data);
	let mut world = World::new();
	let (near, far) = memory::pair(memory::Config::default());
	let hidden = [input.flag(), input.flag()];
	let configs = [0, 1].map(|at: usize| {
		let node = world.node(at as u64 + 1, false);
		let attach = Attach::new(node).with_hidden(hidden[at]);
		Config::new().with_service(Service::Moq, attach)
	});
	let [client, server] = configs;
	let (client, driver) = link::connect(near, client, world.now).expect("a valid config");
	world.run(link_driver(driver));
	world.settle();
	let Poll::Ready(Ok(request)) = Accept::new(far).poll_request(&noop()) else {
		panic!("the client sent its SETUP");
	};
	let (server, driver) = request.ok(server, world.now).expect("a valid config");
	world.run(link_driver(driver));
	let mut hidden = hidden.into_iter();
	let mut ends = [client, server].map(|link| End {
		service: link.service(Service::Moq).expect("attached above"),
		link,
		claims: Vec::new(),
		grant: Grant::default(),
		watch: vec![Path::empty()],
		hidden: hidden.next().unwrap_or_default(),
		held: BTreeMap::new(),
	});
	while !input.done() {
		let op = input.u8();
		let end = &mut ends[usize::from(op & 1)];
		match (op >> 1) % 8 {
			0 | 1 => {
				let path = input.path();
				if !end.claims.contains(&path) {
					end.claims.push(path.clone());
				}
				let claim = Change::Live(attrs(input.u8().into()));
				end.service.node().own(Filing::default(), end.broadcast(path), claim);
			}
			2 => {
				let path = input.path();
				end.claims.retain(|claimed| *claimed != path);
				let change = if input.flag() { Change::Lost } else { Change::Ended };
				end.service.node().own(Filing::default(), end.broadcast(path), change);
			}
			3 | 4 => {
				end.grant = input.grant();
				end.link.grant(end.grant.clone());
			}
			5 => {
				let edit = Edit {
					remove: (0..input.below(3)).map(|_| input.path()).collect(),
					add: (0..input.below(3)).map(|_| input.path()).collect(),
				};
				let mut watch = end.watch.clone();
				watch.retain(|prefix| !edit.remove.contains(prefix));
				watch.extend(edit.add.clone());
				if end.service.watch(edit).is_ok() {
					end.watch = watch;
				}
			}
			// One end alone, so that the other's messages cross what it does next.
			6 => {
				let _entered = world.clock.enter();
				world.running[usize::from(op & 1)].poll(world.now);
			}
			_ => world.settle(),
		}
	}
	world.settle();
	// Past how long a node keeps showing a claim that was lost.
	world.pass(Duration::from_secs(120));
	for running in &world.running {
		assert!(!running.ended, "both ends keep to the protocol");
	}
	let [near, far] = &mut ends;
	serve(&near.service, &mut near.held);
	serve(&far.service, &mut far.held);
	for (near, far) in [(&*near, &*far), (&*far, &*near)] {
		let live: Vec<_> = near
			.held
			.iter()
			.filter(|(_, live)| **live)
			.map(|(path, _)| path.clone())
			.collect();
		assert_eq!(live, near.expected(far));
	}
}

#[cfg(test)]
mod tests;
