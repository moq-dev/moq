//! Runs a node on the simulated clock as a relay between endpoints of the `moq-net` that ships.

use std::{
	cell::RefCell,
	collections::{BTreeMap, VecDeque},
	rc::Rc,
	task::Poll,
	time::Duration,
};

use bytes::Bytes;
use kio::{Waiter, clock::Instant};
use moq_host::Out;
use moq_net::{
	Client, Session, Version, origin,
	transport::{
		memory,
		poll::{RecvStream as _, SendOptions, SendStream as _, Session as _},
	},
};

use crate::net::{Net, moqt};

type Send = <memory::Session as moq_net::transport::poll::Session>::SendStream;
type Recv = <memory::Session as moq_net::transport::poll::Session>::RecvStream;

struct Sending {
	stream: Send,
	queue: VecDeque<Bytes>,
	is_over: bool,
	/// Nothing goes out before.
	from: Instant,
}

struct Conn {
	id: u64,
	session: memory::Session,
	sending: BTreeMap<u64, Sending>,
	receiving: BTreeMap<u64, Recv>,
	uni: u64,
	bi: u64,
	is_closed: bool,
}

impl Conn {
	/// Takes what came and sends what is there. Whether that was anything.
	fn poll(&mut self, net: &mut Net, waiter: &Waiter) -> bool {
		if self.is_closed {
			return false;
		}
		let conn = self.id;
		let node = &mut net.nodes[0];
		let now = kio::clock::now();
		let mut busy = false;
		while let Poll::Ready(Ok(stream)) = self.session.poll_accept_uni(waiter) {
			self.receiving.insert(self.uni * 4 + 3, stream);
			node.take(conn, Out::Open { stream: self.uni * 4 + 2 });
			self.uni += 1;
			busy = true;
		}
		while let Poll::Ready(Ok((stream, recv))) = self.session.poll_accept_bi(waiter) {
			let id = self.bi * 4 + 1;
			self.bi += 1;
			self.receiving.insert(id, recv);
			self.sending.insert(id, Sending { stream, queue: VecDeque::new(), is_over: false, from: now });
			node.take(conn, Out::Open { stream: id ^ 1 });
			busy = true;
		}
		while let Poll::Ready(Ok(bytes)) = self.session.poll_recv_datagram(waiter) {
			node.take(conn, Out::Datagram { bytes: bytes.to_vec(), priority: 0 });
			busy = true;
		}
		let streams: Vec<u64> = self.receiving.keys().copied().collect();
		for stream in streams {
			// The numbers of a node's own streams are even, and the node here takes them for its peer's.
			for _ in 0..16 {
				if !node.wants(conn, stream) {
					break;
				}
				let Some(recv) = self.receiving.get_mut(&stream) else { break };
				let out = match recv.poll_read_chunk(waiter, 1 << 14) {
					Poll::Pending => break,
					Poll::Ready(Ok(Some(bytes))) => Out::Write { stream: stream ^ 1, bytes: bytes.to_vec() },
					Poll::Ready(Ok(None)) => {
						self.receiving.remove(&stream);
						Out::Fin { stream: stream ^ 1 }
					}
					Poll::Ready(Err(memory::Error::Session { .. })) => break,
					Poll::Ready(Err(why)) => {
						self.receiving.remove(&stream);
						let code = if let memory::Error::Reset(code) = why { code as u64 } else { 0 };
						Out::Reset { stream: stream ^ 1, code }
					}
				};
				if std::env::var_os("TRACE").is_some() {
					eprintln!("{conn} in {out:.400?}");
				}
				node.take(conn, out);
				busy = true;
			}
		}
		busy |= node.turn();
		for out in net.nodes[0].outs(conn) {
			if std::env::var_os("TRACE").is_some() {
				eprintln!("{conn} out {out:.400?}");
			}
			self.carry(out, waiter);
			busy = true;
		}
		let streams: Vec<u64> = self.sending.keys().copied().collect();
		for stream in streams {
			busy |= self.write(net, stream, waiter);
		}
		if let Poll::Ready(why) = self.session.poll_closed(waiter) {
			if std::env::var_os("TRACE").is_some() {
				eprintln!("{conn} closed {why:?}");
			}
			self.is_closed = true;
			net.nodes[0].leave(conn);
			busy = true;
		}
		busy
	}

	fn carry(&mut self, out: Out, waiter: &Waiter) {
		let now = kio::clock::now();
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
				self.sending.insert(stream, Sending { stream: opened, queue: VecDeque::new(), is_over: false, from: now });
			}
			Out::Write { stream, bytes } => {
				if let Some(sending) = self.sending.get_mut(&stream) {
					sending.queue.push_back(bytes.into());
				}
			}
			Out::Fin { stream } => {
				if let Some(sending) = self.sending.get_mut(&stream) {
					sending.is_over = true;
					if stream & 2 == 0 {
						// moq-net forgets the groups that nobody read yet when the end of their subscription comes right with them.
						sending.from = now.checked_add(Duration::from_millis(1)).unwrap();
					}
				}
			}
			Out::Reset { stream, code } => {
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
				let options = SendOptions { priority: priority.into(), ..Default::default() };
				let _ = self.session.send_datagram_buf(&mut Bytes::from(bytes), options);
			}
			Out::Close { code } => self.session.close(code as u32, "relay"),
			Out::Inflate { .. } | Out::Prime { .. } => unreachable!("the node did that"),
		}
	}

	fn write(&mut self, net: &mut Net, stream: u64, waiter: &Waiter) -> bool {
		let Some(sending) = self.sending.get_mut(&stream) else { return false };
		if kio::clock::now() < sending.from {
			return false;
		}
		let mut busy = false;
		while let Some(bytes) = sending.queue.front_mut() {
			if bytes.is_empty() {
				sending.queue.pop_front();
				busy = true;
				continue;
			}
			match sending.stream.poll_write(waiter, bytes) {
				Poll::Pending => break,
				Poll::Ready(Ok(len)) => {
					let _ = bytes.split_to(len);
				}
				Poll::Ready(Err(_)) => {
					self.sending.remove(&stream);
					net.nodes[0].take(self.id, Out::Stop { stream: stream ^ 1, code: 0 });
					return true;
				}
			}
		}
		if sending.queue.is_empty() && sending.is_over {
			let _ = sending.stream.finish();
			self.sending.remove(&stream);
			net.nodes[0].acked(self.id, stream);
			return true;
		}
		if let Poll::Ready(Err(memory::Error::Stopped(code))) = sending.stream.poll_closed(waiter) {
			self.sending.remove(&stream);
			net.nodes[0].take(self.id, Out::Stop { stream: stream ^ 1, code: code as u64 });
			return true;
		}
		busy
	}
}

struct Inner {
	net: Net,
	conns: Vec<Conn>,
	now: Instant,
	is_over: bool,
}

impl Inner {
	fn poll(&mut self, waiter: &Waiter) {
		let now = kio::clock::now();
		let passed = now.saturating_duration_since(self.now);
		if passed > Duration::ZERO {
			self.now = now;
			self.net.nodes[0].tick(passed.as_nanos() as u64);
		}
		// Whoever is at the other end gets to go on in between.
		let mut budget = kio::coop::Budget::new(2);
		loop {
			if budget.poll_yield(waiter).is_pending() {
				return;
			}
			let mut busy = false;
			for conn in &mut self.conns {
				busy |= conn.poll(&mut self.net, waiter);
			}
			if !busy {
				return;
			}
		}
	}
}

/// A node that runs in the background.
#[derive(Clone)]
pub struct Relay {
	inner: Rc<RefCell<Inner>>,
	kick: kio::Shared<u64>,
}

impl Relay {
	pub fn new() -> Self {
		let inner = Inner { net: Net::new(1), conns: Vec::new(), now: kio::clock::now(), is_over: false };
		let relay = Self { inner: Rc::new(RefCell::new(inner)), kick: Default::default() };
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
		// The host here looks at the clock now and then, instead of at each deadline.
		let tick = relay.clone();
		drop(kio::clock::sim::spawn(async move {
			while !tick.inner.borrow().is_over {
				kio::clock::sleep(Duration::from_millis(20)).await;
				*tick.kick.lock() += 1;
			}
		}));
		relay
	}

	/// Has an endpoint of moq-net dial it, to publish what is in one origin and to fill another.
	pub async fn dial(&self, version: u64, publish: Option<&origin::Producer>, subscribe: Option<&origin::Producer>) -> Session {
		let parsed: Version = name(version).parse().expect("a version");
		let mut config = memory::Config::default();
		config.protocol = Some(parsed.alpn().to_string());
		let (near, far) = memory::pair(config);
		{
			let mut inner = self.inner.borrow_mut();
			let id = inner.conns.len() as u64;
			inner.net.join(id, 0, usize::MAX, &[version], false, false, 1);
			let (sending, receiving) = (BTreeMap::new(), BTreeMap::new());
			inner.conns.push(Conn { id, session: far, sending, receiving, uni: 0, bi: 0, is_closed: false });
		}
		*self.kick.lock() += 1;
		let mut client = Client::new().with_versions(parsed.into());
		if let Some(publish) = publish {
			client = client.with_publisher(publish.consume());
		}
		if let Some(subscribe) = subscribe {
			client = client.with_subscriber(subscribe.clone());
		}
		let (session, driver) = client.connect(kio::clock::now(), near).await.expect("handshake");
		spawn(driver);
		session
	}

	/// Whether each session is still open.
	pub fn are_open(&self) -> bool {
		self.inner.borrow().conns.iter().all(|it| !it.is_closed)
	}

	/// Ends it. It must hold nothing then.
	pub fn close(&self) {
		let mut inner = self.inner.borrow_mut();
		inner.is_over = true;
		assert!(inner.net.nodes[0].close(), "the relay leaks");
	}
}

fn name(version: u64) -> String {
	if version > moqt(0) { format!("moq-transport-{}", version - moqt(0)) } else { format!("moq-lite-{version:02}") }
}

pub fn spawn<D: moq_net::clock::Driver + Unpin + 'static>(mut driver: D) {
	drop(kio::clock::sim::spawn(kio::clock::drive(move |now, waiter| driver.poll(now, waiter))));
}

pub fn origin() -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::default());
	spawn(driver);
	producer
}

/// Waits for something, but not forever.
pub async fn soon<T>(what: &str, wait: impl Future<Output = T>) -> T {
	match kio::clock::timeout(Duration::from_secs(10), wait).await {
		Ok(it) => it,
		Err(_) => panic!("timed out: {what}"),
	}
}
