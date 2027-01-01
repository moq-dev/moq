//! Runs a [`World`] on the simulated clock, with sessions to whoever else is there.

#![allow(dead_code)]

mod inflate;

use std::{
	cell::RefCell,
	collections::{BTreeMap, VecDeque},
	rc::Rc,
	sync::LazyLock,
	task::Poll,
	time::Duration,
};

use bytes::Bytes;
use inflate::Inflater;
use kio::Waiter;
use lite07_cases::{Op, Out, Reply, World};
use moq_net::{
	Client, Session, Version, origin,
	setup::Token,
	transport::{
		memory,
		poll::{RecvStream as _, SendOptions, SendStream as _, Session as _},
	},
};

type Send = <memory::Session as moq_net::transport::poll::Session>::SendStream;
type Recv = <memory::Session as moq_net::transport::poll::Session>::RecvStream;

struct Sending {
	stream: Send,
	/// What is left to write of each write, and how long that was before it was inflated.
	queue: VecDeque<(Bytes, u64)>,
	is_over: bool,
	inflater: Option<Inflater>,
}

impl Sending {
	fn new(stream: Send) -> Self {
		Self { stream, queue: VecDeque::new(), is_over: false, inflater: None }
	}
}

struct Conn {
	id: u64,
	session: memory::Session,
	sending: BTreeMap<u64, Sending>,
	receiving: BTreeMap<u64, Recv>,
	uni: u64,
	bi: u64,
	is_closed: bool,
	/// Every byte that came from here, and went there.
	received: u64,
	sent: u64,
	/// How many outgoing streams were reset on this session.
	resets_sent: u64,
	random: Random,
}

/// Bends what comes, one read of so many.
pub struct Random {
	state: u64,
	one_of: u64,
}

impl Random {
	fn below(&mut self, end: u64) -> u64 {
		self.state ^= self.state << 13;
		self.state ^= self.state >> 7;
		self.state ^= self.state << 17;
		(self.state >> 8) % end
	}

	fn bent(&mut self, mut bytes: Vec<u8>) -> Vec<u8> {
		if self.one_of == 0 || bytes.is_empty() || self.below(self.one_of) != 0 {
			return bytes;
		}
		let at = self.below(bytes.len() as u64) as usize;
		match self.below(4) {
			0 => bytes[at] = self.below(256) as u8,
			1 => bytes[at] ^= 1 << self.below(8),
			2 => bytes.truncate(at),
			_ => bytes.insert(at, self.below(256) as u8),
		}
		bytes
	}
}

struct Inner {
	world: World,
	conns: Vec<Conn>,
	now: kio::clock::Instant,
	tokens: Vec<(u64, Vec<u8>)>,
	is_over: bool,
}

/// A relay in Rattle, which runs in the background.
#[derive(Clone)]
pub struct Relay {
	inner: Rc<RefCell<Inner>>,
	kick: kio::Shared<u64>,
}

/// With `TRACE=1`, prints what each session of a relay takes and says.
fn trace(way: &str, conn: u64, what: &impl std::fmt::Debug) {
	static IS_ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("TRACE").is_some());
	if *IS_ON {
		eprintln!("{conn} {way} {what:.300?}");
	}
}

/// How many streams with something to read, or to write, one session goes through at a time.
const MAX_READY: usize = 128;

impl Conn {
	fn poll(&mut self, world: &mut World, waiter: &Waiter) -> bool {
		if self.is_closed {
			return false;
		}
		let conn = self.id;
		let mut busy = false;
		while let Poll::Ready(Ok(stream)) = self.session.poll_accept_uni(waiter) {
			self.receiving.insert(self.uni * 4 + 3, stream);
			self.uni += 1;
			busy = true;
		}
		while let Poll::Ready(Ok((stream, recv))) = self.session.poll_accept_bi(waiter) {
			let id = self.bi * 4 + 1;
			self.bi += 1;
			self.receiving.insert(id, recv);
			self.sending.insert(id, Sending::new(stream));
			busy = true;
		}
		// A few at a time, so that what follows from them goes out in between.
		for _ in 0..16 {
			let Poll::Ready(Ok(bytes)) = self.session.poll_recv_datagram(waiter) else { break };
			self.received += bytes.len() as u64;
			world.take(Op::Datagram { conn, bytes: self.random.bent(bytes.to_vec()) });
			busy = true;
		}
		let streams: Vec<u64> = self.receiving.keys().copied().collect();
		let mut left = MAX_READY;
		for stream in streams {
			while left > 0 && world.take(Op::Wants { conn, stream }) == Reply::Is(true) {
				let Some(recv) = self.receiving.get_mut(&stream) else { break };
				let op = match recv.poll_read_chunk(waiter, 1 << 14) {
					Poll::Pending => break,
					Poll::Ready(Ok(Some(bytes))) => {
						self.received += bytes.len() as u64;
						Op::Recv { conn, stream, bytes: self.random.bent(bytes.to_vec()), is_end: false }
					}
					Poll::Ready(Ok(None)) => {
						self.receiving.remove(&stream);
						Op::Recv { conn, stream, bytes: Vec::new(), is_end: true }
					}
					Poll::Ready(Err(memory::Error::Session { .. })) => break,
					Poll::Ready(Err(_)) => {
						self.receiving.remove(&stream);
						Op::Reset { conn, stream }
					}
				};
				trace("in", conn, &op);
				world.take(op);
				left -= 1;
				busy = true;
			}
		}
		while let Reply::Out(Some(out)) = world.take(Op::Next { conn }) {
			trace("out", conn, &out);
			self.carry(world, out, waiter);
			busy = true;
		}
		let streams: Vec<u64> = self.sending.keys().copied().collect();
		let mut left = MAX_READY;
		for stream in streams {
			if left == 0 {
				break;
			}
			if self.write(world, stream, waiter) {
				left -= 1;
				busy = true;
			}
		}
		if let Poll::Ready(why) = self.session.poll_closed(waiter) {
			trace("closed", conn, &why);
			self.is_closed = true;
			world.take(Op::Leave { conn });
			busy = true;
		}
		busy
	}

	fn carry(&mut self, world: &mut World, out: Out, waiter: &Waiter) {
		match out {
			Out::Open { stream } => {
				let opened = if stream / 2 % 2 == 1 {
					match self.session.poll_open_uni(waiter, Default::default()) {
						Poll::Ready(Ok(send)) => send,
						_ => return,
					}
				} else {
					match self.session.poll_open_bi(waiter, Default::default()) {
						Poll::Ready(Ok((send, recv))) => {
							self.receiving.insert(stream, recv);
							send
						}
						_ => return,
					}
				};
				self.sending.insert(stream, Sending::new(opened));
			}
			Out::Write { stream, bytes } => {
				if let Some(sending) = self.sending.get_mut(&stream) {
					let len = bytes.len() as u64;
					sending.queue.push_back((bytes.into(), len));
				}
			}
			Out::Inflate { stream, bytes, size, is_last } => {
				let Some(sending) = self.sending.get_mut(&stream) else { return };
				let inflater = sending.inflater.get_or_insert_with(Inflater::new);
				match inflater.next(&bytes, size, is_last) {
					Some(inflated) => sending.queue.push_back((inflated.into(), bytes.len() as u64)),
					None => {
						sending.stream.reset(0x12);
						self.sending.remove(&stream);
						world.take(Op::Stopped { conn: self.id, stream });
					}
				}
			}
			Out::Prime { stream, bytes, size, is_last } => {
				let Some(sending) = self.sending.get_mut(&stream) else { return };
				let inflater = sending.inflater.get_or_insert_with(Inflater::new);
				inflater.next(&bytes, size, is_last).expect("a frame of this relay");
				sending.queue.push_back((Default::default(), bytes.len() as u64));
			}
			Out::Fin { stream } => {
				if let Some(sending) = self.sending.get_mut(&stream) {
					sending.is_over = true;
				}
			}
			Out::Reset { stream, code } => {
				self.resets_sent += 1;
				if let Some(mut sending) = self.sending.remove(&stream) {
					sending.stream.reset(code as u32);
				}
			}
			Out::Stop { stream, code } => {
				if let Some(mut recv) = self.receiving.remove(&stream) {
					recv.stop(code as u32);
				}
			}
			Out::Tune { stream, priority } => {
				if let Some(sending) = self.sending.get_mut(&stream) {
					sending.stream.set_priority(priority.into());
				}
			}
			Out::Datagram { bytes, priority } => {
				self.sent += bytes.len() as u64;
				let options = SendOptions { priority: priority.into(), ..Default::default() };
				let _ = self.session.send_datagram_buf(&mut Bytes::from(bytes), options);
			}
			Out::Close { code } => self.session.close(code as u32, "relay"),
		}
	}

	fn write(&mut self, world: &mut World, stream: u64, waiter: &Waiter) -> bool {
		let conn = self.id;
		let mut busy = false;
		let Some(sending) = self.sending.get_mut(&stream) else { return false };
		while let Some((bytes, len)) = sending.queue.front_mut() {
			if bytes.is_empty() {
				let len = *len;
				sending.queue.pop_front();
				world.take(Op::Wrote { conn, stream, len });
				busy = true;
				continue;
			}
			match sending.stream.poll_write(waiter, bytes) {
				Poll::Pending => break,
				Poll::Ready(Ok(len)) => {
					self.sent += len as u64;
					let _ = bytes.split_to(len);
				}
				Poll::Ready(Err(_)) => {
					self.sending.remove(&stream);
					world.take(Op::Stopped { conn, stream });
					return true;
				}
			}
		}
		if sending.queue.is_empty() && sending.is_over {
			let _ = sending.stream.finish();
			self.sending.remove(&stream);
			return true;
		}
		if let Poll::Ready(Err(memory::Error::Stopped(_))) = sending.stream.poll_closed(waiter) {
			self.sending.remove(&stream);
			world.take(Op::Stopped { conn, stream });
			return true;
		}
		busy
	}
}

impl Inner {
	fn poll(&mut self, waiter: &Waiter) {
		let now = kio::clock::now();
		let passed = now.saturating_duration_since(self.now).as_millis() as u64;
		if passed > 0 {
			self.now = self.now.saturating_add(Duration::from_millis(passed));
			self.world.take(Op::Advance(passed));
		}
		// Whoever is at the other end gets to go on in between.
		let mut budget = kio::coop::Budget::new(2);
		loop {
			if budget.poll_yield(waiter).is_pending() {
				return;
			}
			let mut busy = false;
			for conn in &mut self.conns {
				busy |= conn.poll(&mut self.world, waiter);
			}
			if !busy {
				return;
			}
		}
	}
}

impl Relay {
	pub fn new(node: u64) -> Self {
		let inner = Rc::new(RefCell::new(Inner {
			world: World::new(node, 1 << 24, node.wrapping_mul(0xa076_1d64_78bd_642f)),
			conns: Vec::new(),
			now: kio::clock::now(),
			tokens: Vec::new(),
			is_over: false,
		}));
		let relay = Self { inner, kick: Default::default() };
		let run = relay.clone();
		let mut seen = 0;
		drop(kio::clock::sim::spawn(kio::wait(move |waiter| {
			loop {
				let mut inner = run.inner.borrow_mut();
				if inner.is_over {
					return Poll::Ready(());
				}
				inner.poll(waiter);
				drop(inner);
				match run.kick.poll(waiter, |kick| if **kick != seen { Poll::Ready(()) } else { Poll::Pending }) {
					Poll::Ready(kick) => seen = *kick,
					Poll::Pending => return Poll::Pending,
				}
			}
		})));
		// It has no timers of its own.
		let tick = relay.clone();
		drop(kio::clock::sim::spawn(async move {
			while !tick.inner.borrow().is_over {
				kio::clock::sleep(Duration::from_millis(20)).await;
				*tick.kick.lock() += 1;
			}
		}));
		relay
	}

	pub fn take(&self, op: Op) -> Reply {
		let reply = self.inner.borrow_mut().world.take(op);
		*self.kick.lock() += 1;
		reply
	}

	/// Gives it one end of a session.
	pub fn join(&self, session: memory::Session, versions: &[u64], is_client: bool, is_relay: bool) -> u64 {
		let Reply::Conn(id) = self.take(Op::Connect { versions: versions.to_vec(), is_relay, is_client, cost: 1 }) else {
			panic!("no session of {versions:?}");
		};
		self.inner.borrow_mut().conns.push(Conn {
			id,
			session,
			sending: BTreeMap::new(),
			receiving: BTreeMap::new(),
			uni: 0,
			bi: 0,
			is_closed: false,
			received: 0,
			sent: 0,
			resets_sent: 0,
			random: Random { state: 1, one_of: 0 },
		});
		id
	}

	/// How many bytes a session brought here, and took from here.
	pub fn bytes(&self, conn: u64) -> (u64, u64) {
		let inner = self.inner.borrow();
		let conn = inner.conns.iter().find(|it| it.id == conn).unwrap();
		(conn.received, conn.sent)
	}

	/// How many outgoing streams were reset on a session.
	pub fn resets_sent(&self, conn: u64) -> u64 {
		self.inner.borrow().conns.iter().find(|it| it.id == conn).unwrap().resets_sent
	}

	/// From now on, one of so many reads of a session is bent.
	pub fn bend(&self, conn: u64, seed: u64, one_of: u64) {
		let mut inner = self.inner.borrow_mut();
		let state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
		inner.conns.iter_mut().find(|it| it.id == conn).unwrap().random = Random { state, one_of };
	}

	/// Cuts a session off.
	pub fn cut(&self, conn: u64) {
		let inner = self.inner.borrow();
		inner.conns.iter().find(|it| it.id == conn).unwrap().session.close(0, "cut");
	}

	/// Resets the most recently opened incoming unidirectional stream on `conn` cleanly between frames.
	pub fn reset_last_uni(&self, conn: u64) {
		let stream = {
			let mut inner = self.inner.borrow_mut();
			let c = inner.conns.iter_mut().find(|it| it.id == conn).unwrap();
			let stream = *c.receiving.keys().filter(|id| *id % 4 == 3).max().expect("no incoming uni stream");
			c.receiving.remove(&stream);
			stream
		};
		self.take(Op::Reset { conn, stream });
	}

	/// Whether a session is still open.
	pub fn is_open(&self, conn: u64) -> bool {
		!self.inner.borrow().conns.iter().find(|it| it.id == conn).unwrap().is_closed
	}

	/// Ends it. It must hold nothing then.
	pub fn close(&self) {
		let mut inner = self.inner.borrow_mut();
		inner.is_over = true;
		assert!(inner.world.close(), "the relay leaks");
	}
}

pub fn spawn<D: moq_net::clock::Driver + Unpin + 'static>(mut driver: D) {
	drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| driver.poll(now, waiter))));
}

pub fn origin() -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::default());
	spawn(driver);
	producer
}

fn pair(version: u64) -> (memory::Session, memory::Session) {
	pair_with(version, Duration::ZERO)
}

fn pair_with(version: u64, latency: Duration) -> (memory::Session, memory::Session) {
	let mut config = memory::Config::default();
	config.protocol = Some(name(version));
	config.latency = latency;
	memory::pair(config)
}

pub fn name(version: u64) -> String {
	match version {
		1 | 2 => "moql".to_string(),
		version => format!("moq-lite-{version:02}"),
	}
}

fn parse(version: u64) -> Version {
	format!("moq-lite-{version:02}").parse().unwrap()
}

/// The other end of a session with the relay, for a peer that isn't moq-net.
pub fn raw(relay: &Relay, version: u64) -> (memory::Session, u64) {
	let (near, far) = pair(version);
	let id = relay.join(far, &[version], false, false);
	(near, id)
}

/// Has an endpoint of moq-net dial the relay, to publish what is in one origin and to fill another.
pub async fn dial(
	relay: &Relay,
	version: u64,
	publish: Option<&origin::Producer>,
	subscribe: Option<&origin::Producer>,
) -> (Session, u64) {
	dial_as(relay, version, publish, subscribe, "").await
}

/// Dials it with a token.
pub async fn dial_as(
	relay: &Relay,
	version: u64,
	publish: Option<&origin::Producer>,
	subscribe: Option<&origin::Producer>,
	token: &str,
) -> (Session, u64) {
	join(relay, version, pair(version), publish, subscribe, token).await
}

/// Dials it from this far away.
pub async fn dial_from(relay: &Relay, version: u64, publish: &origin::Producer, latency: Duration) -> (Session, u64) {
	join(relay, version, pair_with(version, latency), Some(publish), None, "").await
}

async fn join(
	relay: &Relay,
	version: u64,
	(near, far): (memory::Session, memory::Session),
	publish: Option<&origin::Producer>,
	subscribe: Option<&origin::Producer>,
	token: &str,
) -> (Session, u64) {
	let id = relay.join(far, &[version], false, false);
	let mut client = Client::new().with_versions(parse(version).into());
	if !token.is_empty() {
		client = client.with_token(Token { kind: Token::OUT_OF_BAND, value: token.into() });
	}
	if let Some(publish) = publish {
		client = client.with_publisher(publish.consume());
	}
	if let Some(subscribe) = subscribe {
		client = client.with_subscriber(subscribe.clone());
	}
	let (session, driver) = client.connect(kio::clock::now(), near).await.expect("handshake");
	spawn(driver);
	(session, id)
}

/// Has an endpoint of moq-net and the relay agree on a version first, as they do if the transport can't say which.
pub async fn negotiate(relay: &Relay, theirs: &[u64], ours: &[u64], subscribe: &origin::Producer) -> (Session, u64) {
	let (near, far) = memory::pair(memory::Config::default());
	let id = relay.join(far, ours, false, false);
	let versions: Vec<Version> = theirs.iter().map(|version| parse(*version)).collect();
	let client = Client::new().with_versions(versions.into()).with_subscriber(subscribe.clone());
	let (session, driver) = client.connect(kio::clock::now(), near).await.expect("handshake");
	spawn(driver);
	(session, id)
}

/// Joins two relays, which exchange routes if the version has any. The first one dials.
pub fn link(one: &Relay, other: &Relay, version: u64) -> (u64, u64) {
	let (near, far) = pair(version);
	(one.join(near, &[version], true, version == 7), other.join(far, &[version], false, version == 7))
}

pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Waits for something, but not forever.
pub async fn soon<T>(what: &str, wait: impl Future<Output = T>) -> T {
	match kio::clock::timeout(TIMEOUT, wait).await {
		Ok(it) => it,
		Err(_) => panic!("timed out: {what}"),
	}
}
