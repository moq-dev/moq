//! A sans-IO client/server harness for the benchmarks, built from the public API so the suite
//! compiles on both sides of a rewrite.
//!
//! Both sides run the `fuzz` module's plaintext crypto, which skips TLS and leaves packets
//! unprotected, unless a benchmark asks for TLS ([`Setup::tls`]), and the congestion window is
//! unlimited, so a benchmark measures protocol CPU rather than AES or a controller's model. Time
//! is virtual: it only advances to the next timer once no datagram is in flight. A case that times one side of an exchange reads
//! that side's thread CPU time, so a busy host descheduling the benchmark does not inflate it.

use std::{
	collections::{HashMap, VecDeque},
	net::{Ipv6Addr, SocketAddr},
	num::{NonZeroU8, NonZeroU64},
	sync::{Arc, Mutex},
	task::{Poll, Waker},
	time::Duration,
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use cpu_time::ThreadTime;
use kio::clock::Instant;
use kongest::{Ack, Ce, Controller, Delivery, Factory, Init, Loss, Metrics, Packet, Sent};
use kuic::{
	ConnectionId, ConnectionIdGenerator, RandomConnectionIdGenerator, VarInt, client,
	connection::Connection,
	endpoint::{self, ConnectionHandle, DatagramEvent, Dial, Endpoint, Received as Inbound},
	fuzz::Plaintext,
	path, recv, send, server,
	stream::{Dir, Id as StreamId},
	transport,
};

/// The most datagrams one `poll_transmit` may batch, as a GSO-capable socket would take.
const MAX_DATAGRAMS: usize = 10;
/// The window the unlimited controller reports: far beyond anything a benchmark puts in flight.
const WINDOW: u64 = 1 << 30;
/// The send window unless a benchmark caps it: far beyond anything a benchmark writes.
const SEND_WINDOW: u64 = 1 << 30;
/// The stream receive window unless a benchmark shrinks it.
const STREAM_WINDOW: u64 = 16 << 20;
/// AEAD tag space the protocol reserves in every packet, which plaintext crypto leaves zeroed.
const TAG_LEN: usize = 16;
/// How far virtual time may jump to a timer while settling before the pair counts as idle.
const SETTLE: Duration = Duration::from_secs(1);
/// Virtual time between forged iterations: well past two PTOs on a zero-latency path, after which
/// a connection forgets the packets it declared lost.
const TICK: Duration = Duration::from_millis(100);
/// How far virtual time may jump to a timer before a stuck exchange fails loudly.
const STALL: Duration = Duration::from_secs(10);
/// The server's second address, which a client's backup path ([`Setup::backup_path`]) goes to, so
/// a transmit names the path it leaves on by where it goes.
const SERVER_BACKUP: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 4434);
/// The first port of the client addresses a backup path leaves from, one per client.
const BACKUP_PORT: u16 = 20_000;

/// How a peer's application handles each stream the other side opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sink {
	/// Read everything to the end or the reset.
	Read,
	/// Lease until at least this many bytes have arrived, then release everything leased. A
	/// stream evicted while it waits is stopped, as moq-net does.
	Lease(usize),
	/// Stop sending as soon as the stream opens.
	Stop,
	/// Leave every stream unaccepted, as an application that has yet to run.
	Ignore,
}

/// What a peer's application has received so far.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Received {
	pub(crate) bytes: u64,
	pub(crate) finished: u64,
	pub(crate) reset: u64,
	pub(crate) stopped: u64,
	pub(crate) evicted: u64,
	pub(crate) datagrams: u64,
}

/// Options for [`Pair::new`].
pub(crate) struct Setup {
	/// Client endpoints to connect, each with one connection and its own address.
	pub(crate) clients: usize,
	/// The client's connection ID length. Zero makes the client advertise an
	/// `active_connection_id_limit` of 2, otherwise 5, which bounds the CIDs the server issues.
	pub(crate) client_cid_len: usize,
	/// The server's connection receive window, unbounded by default.
	pub(crate) server_receive_window: VarInt,
	/// The credit the server gives each stream at a time.
	pub(crate) server_stream_receive_window: u64,
	/// The client's congestion window, unlimited by default.
	pub(crate) client_congestion_window: u64,
	/// The client's send window: how many written bytes it retains until they are acknowledged.
	pub(crate) client_send_window: u64,
	/// The rate the client probes up to, in bytes per second, under a controller that always
	/// lets it; zero never probes.
	pub(crate) client_probe_target: u64,
	/// Run TLS 1.3 on the process's rustls provider rather than plaintext crypto, to count the
	/// handshake's and the packet protection's real cost.
	pub(crate) tls: bool,
	/// The server's path limit, which a client that sets one too negotiates multipath with.
	pub(crate) server_paths: Option<NonZeroU8>,
	/// The client's path limit.
	pub(crate) client_paths: Option<NonZeroU8>,
	/// Whether each client opens a second path, a backup that stays idle while path 0 carries the
	/// data, once its handshake settles: a `*_negotiated4_backup` row's setup.
	pub(crate) backup_path: bool,
}

impl Setup {
	/// Both ends negotiating multipath at a limit of `paths` paths, which runs the many-path route
	/// on path 0: a `*_negotiated` row's setup at a limit of one path, a `*_negotiated4` row's at
	/// four.
	pub(crate) fn negotiated(paths: u8) -> Self {
		let paths = NonZeroU8::new(paths);
		Self {
			server_paths: paths,
			client_paths: paths,
			..Self::default()
		}
	}

	/// [`Self::negotiated`] at a limit of four paths, with each client holding a second path open as
	/// an idle backup: a `*_negotiated4_backup` row's setup.
	pub(crate) fn negotiated_backup() -> Self {
		Self {
			backup_path: true,
			..Self::negotiated(4)
		}
	}
}

impl Default for Setup {
	fn default() -> Self {
		let (server_paths, client_paths) = *PATHS;
		Self {
			clients: 1,
			client_cid_len: 8,
			server_receive_window: VarInt::MAX,
			server_stream_receive_window: STREAM_WINDOW,
			client_congestion_window: WINDOW,
			client_send_window: SEND_WINDOW,
			client_probe_target: 0,
			tls: false,
			server_paths,
			client_paths,
			backup_path: false,
		}
	}
}

/// The path limits every row's [`Setup`] starts from, server's then client's, to count a whole
/// suite with multipath advertised by one end, on the same route: `KUIC_BENCH_MAX_PATHS=server:1`
/// sets the server's alone, `client:1` the client's, and `1` both ends', which negotiates it.
/// Unset, both refuse it, as by default. Read once, so a row that builds connections times none
/// of it after its first.
static PATHS: std::sync::LazyLock<(Option<NonZeroU8>, Option<NonZeroU8>)> = std::sync::LazyLock::new(|| {
	let paths = std::env::var("KUIC_BENCH_MAX_PATHS").unwrap_or_default();
	let parse = |paths: &str| -> Option<NonZeroU8> {
		Some(
			paths
				.parse()
				.expect("KUIC_BENCH_MAX_PATHS is a path count, after `server:` or `client:` for one end"),
		)
	};
	match paths.split_once(':') {
		_ if paths.is_empty() => (None, None),
		Some(("server", paths)) => (parse(paths), None),
		Some(("client", paths)) => (None, parse(paths)),
		_ => (parse(&paths), parse(&paths)),
	}
});

/// What one of the application's waiters waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Task {
	/// Data, a FIN, or a reset to read on a stream the peer opened.
	Read(ConnectionHandle, StreamId),
	/// The end of a stream this side opened, to answer a STOP_SENDING.
	End(ConnectionHandle, StreamId),
}

impl Task {
	fn conn(self) -> ConnectionHandle {
		match self {
			Self::Read(ch, _) | Self::End(ch, _) => ch,
		}
	}
}

/// Queues its task when woken, as an executor's run queue would.
struct Wake {
	task: Task,
	ready: Arc<Mutex<Vec<Task>>>,
}

impl std::task::Wake for Wake {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &Arc<Self>) {
		self.ready.lock().unwrap().push(self.task);
	}
}

/// The application's parked waiters, so it only runs what the connection woke.
#[derive(Default)]
struct Tasks {
	waiters: HashMap<Task, kio::Waiter>,
	/// Tasks woken, or newly started, since the application last ran them.
	ready: Arc<Mutex<Vec<Task>>>,
}

impl Tasks {
	/// The waiter for `task`, made on first use.
	fn waiter(&mut self, task: Task) -> &kio::Waiter {
		let ready = &self.ready;
		self.waiters.entry(task).or_insert_with(|| {
			let wake = Wake {
				task,
				ready: ready.clone(),
			};
			kio::Waiter::new(Waker::from(Arc::new(wake)))
		})
	}

	/// Runs `task` on the application's next pass.
	fn start(&mut self, task: Task) {
		self.ready.lock().unwrap().push(task);
	}

	/// Forgets `task`, which will not wait again.
	fn done(&mut self, task: Task) {
		self.waiters.remove(&task);
	}

	/// Takes the woken tasks of connection `ch`, leaving the others queued.
	fn woken(&mut self, ch: ConnectionHandle) -> Vec<Task> {
		let mut ready = self.ready.lock().unwrap();
		let (ours, rest) = ready.drain(..).partition(|task| task.conn() == ch);
		*ready = rest;
		ours
	}
}

/// One endpoint and its connections, with an application that drains whatever arrives.
pub(crate) struct Peer {
	pub(crate) endpoint: Endpoint,
	pub(crate) addr: SocketAddr,
	pub(crate) conns: HashMap<ConnectionHandle, Connection>,
	pub(crate) sink: Sink,
	pub(crate) received: Received,
	/// Thread CPU time spent in [`Peer::process`], to time one side of an exchange.
	pub(crate) busy: Duration,
	tasks: Tasks,
	inbound: VecDeque<(SocketAddr, BytesMut)>,
	outbound: Vec<(SocketAddr, BytesMut)>,
	buf: Vec<u8>,
}

impl Peer {
	fn new(endpoint: Endpoint, addr: SocketAddr) -> Self {
		Self {
			endpoint,
			addr,
			conns: HashMap::new(),
			sink: Sink::Read,
			received: Received::default(),
			busy: Duration::ZERO,
			tasks: Tasks::default(),
			inbound: VecDeque::new(),
			outbound: Vec::new(),
			buf: Vec::new(),
		}
	}

	/// The only connection, for a peer that has exactly one.
	pub(crate) fn conn(&mut self) -> &mut Connection {
		assert_eq!(self.conns.len(), 1, "peer has more than one connection");
		self.conns.values_mut().next().unwrap()
	}

	/// Handles every queued datagram, fires due timers, runs the application, and transmits.
	fn process(&mut self, now: Instant) {
		let start = ThreadTime::now();
		let mut buf = std::mem::take(&mut self.buf);

		for (remote, data) in std::mem::take(&mut self.inbound) {
			buf.clear();
			match self.endpoint.handle(
				now,
				Inbound {
					remote,
					local_ip: None,
					ecn: None,
					data,
					arrival: None,
				},
				&mut buf,
			) {
				Some(DatagramEvent::NewConnection(incoming)) => {
					buf.clear();
					match self.endpoint.accept(incoming, now, &mut buf) {
						Ok((ch, conn)) => {
							self.conns.insert(ch, conn);
						}
						Err(err) => panic!("accept failed: {:?}", err.cause),
					}
				}
				Some(DatagramEvent::ConnectionEvent(ch, event)) => {
					self.conns
						.get_mut(&ch)
						.expect("routed to a connection")
						.handle_event(event);
				}
				Some(DatagramEvent::Response(transmit)) => {
					split(&mut self.outbound, &transmit, &buf);
				}
				None => {}
			}
		}

		// The bench loop is the driver: it polls every connection each round anyway, so its
		// transmit wait never needs to wake.
		let driver = kio::Waiter::noop();
		for (&ch, conn) in self.conns.iter_mut() {
			if conn.poll_timeout().is_some_and(|at| at <= now) {
				conn.handle_timeout(now);
			}
			while let Some(event) = conn.poll_endpoint_events() {
				if let Some(event) = self.endpoint.handle_event(ch, event) {
					conn.handle_event(event);
				}
			}
			if let Some(reason) = conn.error() {
				panic!("connection lost: {reason}");
			}
			if self.sink != Sink::Ignore {
				for dir in [Dir::Uni, Dir::Bi] {
					while let Some(id) = conn.streams().accept_now(dir) {
						self.tasks.start(Task::Read(ch, id));
					}
				}
			}
			while conn.datagrams().recv_now().is_some() {
				self.received.datagrams += 1;
			}
			// Runs what woke, then what those runs woke in turn.
			loop {
				let woken = self.tasks.woken(ch);
				if woken.is_empty() {
					break;
				}
				for task in woken {
					run(conn, task, self.sink, &mut self.received, &mut self.tasks);
				}
			}
			buf.clear();
			while let Poll::Ready(transmit) = conn.poll_transmit(&driver, now, MAX_DATAGRAMS, &mut buf) {
				split(&mut self.outbound, &transmit, &buf);
				buf.clear();
			}
		}

		self.buf = buf;
		self.busy += start.elapsed();
	}

	fn next_timeout(&self) -> Option<Instant> {
		self.conns.values().filter_map(|c| c.poll_timeout()).min()
	}
}

/// Writing on a stream without waiting
pub(crate) trait WriteNow {
	/// Queue what fits now, returning how many bytes.
	///
	/// # Panics
	/// - when nothing fits, or the write fails
	fn write_now(&mut self, data: &mut impl Buf) -> usize;
}

impl WriteNow for send::Stream<'_> {
	fn write_now(&mut self, data: &mut impl Buf) -> usize {
		match self.poll_write(&kio::Waiter::noop(), data) {
			Poll::Ready(Ok(written)) => written,
			Poll::Ready(Err(err)) => panic!("write failed: {err}"),
			Poll::Pending => panic!("write blocked"),
		}
	}
}

/// Opening and accepting streams without waiting
pub(crate) trait StreamsNow {
	/// Open a stream scheduled by `options`.
	///
	/// # Panics
	/// - when the peer's limit allows no other stream, or the connection was lost
	fn open_now(&mut self, dir: Dir, options: send::Options<'_>) -> StreamId;

	/// A stream the peer opened, or `None` while it opened none.
	///
	/// # Panics
	/// - when the connection was lost
	fn accept_now(&mut self, dir: Dir) -> Option<StreamId>;
}

impl StreamsNow for kuic::connection::Streams<'_> {
	fn open_now(&mut self, dir: Dir, options: send::Options<'_>) -> StreamId {
		match self.poll_open(&kio::Waiter::noop(), dir, options) {
			Poll::Ready(Ok(id)) => id,
			Poll::Ready(Err(err)) => panic!("open failed: {err}"),
			Poll::Pending => panic!("stream limit"),
		}
	}

	fn accept_now(&mut self, dir: Dir) -> Option<StreamId> {
		match self.poll_accept(&kio::Waiter::noop(), dir) {
			Poll::Ready(Ok(id)) => Some(id),
			Poll::Ready(Err(err)) => panic!("accept failed: {err}"),
			Poll::Pending => None,
		}
	}
}

/// Receiving datagrams without waiting
pub(crate) trait DatagramsNow {
	/// A datagram that arrived, or `None` while none did.
	///
	/// # Panics
	/// - when the connection was lost
	fn recv_now(&mut self) -> Option<Bytes>;
}

impl DatagramsNow for kuic::connection::Datagrams<'_> {
	fn recv_now(&mut self) -> Option<Bytes> {
		match self.poll_recv(&kio::Waiter::noop()) {
			Poll::Ready(Ok(datagram)) => Some(datagram),
			Poll::Ready(Err(err)) => panic!("receive failed: {err}"),
			Poll::Pending => None,
		}
	}
}

/// Runs one woken task, forgetting it once it will not wait again.
fn run(conn: &mut Connection, task: Task, sink: Sink, received: &mut Received, tasks: &mut Tasks) {
	let done = match task {
		Task::Read(_, id) => drain(conn, id, sink, received, tasks.waiter(task)),
		// The application answers STOP_SENDING the way a writer does: it gives up.
		Task::End(_, id) => match conn.send_stream(id).poll_stopped(tasks.waiter(task)) {
			Poll::Pending => false,
			Poll::Ready(Ok(Some(code))) => {
				let _ = conn.send_stream(id).reset(code);
				true
			}
			Poll::Ready(_) => true,
		},
	};
	if done {
		tasks.done(task);
	}
}

/// Reads or stops one stream, recording what the application saw, and returns whether it is done
/// with the stream rather than parked on it with `waiter`.
fn drain(conn: &mut Connection, id: StreamId, sink: Sink, received: &mut Received, waiter: &kio::Waiter) -> bool {
	if let Sink::Lease(want) = sink {
		return lease(conn, id, want, received, waiter);
	}
	if sink == Sink::Ignore {
		return false;
	}
	let mut stream = conn.recv_stream(id);
	if sink == Sink::Stop {
		if stream.stop(VarInt::from_u32(0)).is_ok() {
			received.stopped += 1;
		}
		return true;
	}
	loop {
		match stream.poll_lease(waiter, 1) {
			Poll::Ready(Ok(mut lease)) => {
				let len = lease.remaining();
				let finished = lease.is_fin();
				received.bytes += len as u64;
				lease.advance(len);
				stream.release(lease);
				if finished {
					received.finished += 1;
					return true;
				}
			}
			Poll::Pending => return false,
			Poll::Ready(Err(recv::Error::Closed)) => return true,
			// A read that reaches the reset frees the stream.
			Poll::Ready(Err(recv::Error::Reset(_))) => {
				received.reset += 1;
				return true;
			}
			Poll::Ready(Err(err)) => panic!("lease failed: {err}"),
		}
	}
}

/// Leases one stream until it waits, releasing whatever it leased, and returns whether it is done
/// with the stream rather than parked on it with `waiter`.
///
/// A stream that ends is stopped, as a driver does when its reader drops, which is what
/// discards its lease.
fn lease(conn: &mut Connection, id: StreamId, want: usize, received: &mut Received, waiter: &kio::Waiter) -> bool {
	loop {
		let mut stream = conn.recv_stream(id);
		let mut lease = match stream.poll_lease(waiter, want) {
			Poll::Ready(Ok(lease)) => lease,
			Poll::Pending => return false,
			Poll::Ready(Err(recv::Error::Closed)) => return true,
			Poll::Ready(Err(err)) => {
				match err {
					recv::Error::Reset(_) | recv::Error::Truncated(_) => received.reset += 1,
					recv::Error::Evicted => received.evicted += 1,
					err => panic!("lease failed: {err}"),
				}
				let _ = stream.stop(VarInt::from_u32(0));
				return true;
			}
		};
		let fin = lease.is_fin();
		// Taken a chunk at a time, as moq-net hands a frame's payload on.
		while lease.has_remaining() {
			let chunk = lease.copy_to_bytes(lease.chunk().len());
			received.bytes += chunk.len() as u64;
		}
		stream.release(lease);
		if fin {
			received.finished += 1;
			let _ = stream.stop(VarInt::from_u32(0));
			return true;
		}
	}
}

/// Splits a possibly segmented transmit into one datagram each.
fn split(out: &mut Vec<(SocketAddr, BytesMut)>, transmit: &kuic::Transmit, buf: &[u8]) {
	let data = &buf[..transmit.size];
	let segment = transmit.segment_size.unwrap_or(data.len());
	for datagram in data.chunks(segment) {
		out.push((transmit.remote, BytesMut::from(datagram)));
	}
}

/// A server and its connected clients, exchanging datagrams over a zero-latency path.
pub(crate) struct Pair {
	pub(crate) now: Instant,
	pub(crate) server: Peer,
	pub(crate) clients: Vec<Peer>,
	/// Every connection ID the server's endpoint generated, in order.
	pub(crate) server_cids: Arc<Mutex<Vec<ConnectionId>>>,
	/// Drops every Nth client datagram, so the server holds data past each hole until the
	/// retransmission fills it. Reordering instead would have to stay within the packet number
	/// window the sender encoded for, a few dozen packets.
	pub(crate) lose_every: Option<u64>,
	sent: u64,
	/// Each client address the server sends to: the client's index, and whether it is the one its
	/// backup path leaves from.
	by_addr: HashMap<SocketAddr, (usize, bool)>,
}

impl Pair {
	/// Connects `setup.clients` clients to one server and settles every handshake.
	pub(crate) fn new(setup: Setup) -> Self {
		let server_cids = Arc::new(Mutex::new(Vec::new()));
		let log = server_cids.clone();
		// Fixed seeds make packet number skips and key update timing the same on every run, and
		// on both sides of a comparison.
		let mut server_endpoint = endpoint::Config::default();
		server_endpoint.rng_seed = Some([0xff; 32]);
		server_endpoint.cid_generator = Some(Arc::new(move || {
			Box::new(Recording {
				inner: RandomConnectionIdGenerator::new(8),
				log: log.clone(),
			})
		}));
		let mut server_config = server_config(setup.server_receive_window, setup.tls);
		server_config.transport.limits.stream_receive_window = NonZeroU64::new(setup.server_stream_receive_window);
		server_config.transport.max_paths = setup.server_paths;
		server_endpoint.server = Some(server_config);
		let server = Endpoint::new(server_endpoint, false).unwrap();
		let server = Peer::new(server, SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433));

		let mut pair = Self {
			now: Instant::ZERO.saturating_add(Duration::from_secs(3600)),
			server,
			clients: Vec::new(),
			server_cids,
			lose_every: None,
			sent: 0,
			by_addr: HashMap::new(),
		};

		let mut client_config = client_config(setup.client_send_window, setup.client_probe_target > 0, setup.tls);
		client_config.transport.congestion = Arc::new(Fixed {
			window: setup.client_congestion_window,
			probe: setup.client_probe_target > 0,
		});
		// Multipath needs non-empty connection IDs (RFC 10069 section 2.1), so a client issuing
		// empty ones keeps one path whatever its setup asks
		let client_paths = setup.client_paths.filter(|_| setup.client_cid_len != 0);
		client_config.transport.max_paths = client_paths;
		for index in 0..setup.clients {
			let mut config = endpoint::Config::default();
			let cid_len = setup.client_cid_len;
			let mut seed = [0; 32];
			seed[..8].copy_from_slice(&(index as u64).to_le_bytes());
			config.rng_seed = Some(seed);
			config.cid_generator = Some(Arc::new(move || Box::new(RandomConnectionIdGenerator::new(cid_len))));
			let mut endpoint = Endpoint::new(config, false).unwrap();
			let port = 10_000 + u16::try_from(index).expect("too many clients");
			let addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port);
			let (ch, conn) = endpoint
				.connect(
					pair.now,
					Dial {
						config: &client_config,
						remote: pair.server.addr,
						server_name: "localhost",
					},
				)
				.expect("connect");
			let mut client = Peer::new(endpoint, addr);
			let mut conn = conn;
			conn.set_probe_target(setup.client_probe_target);
			client.conns.insert(ch, conn);
			pair.by_addr.insert(addr, (index, false));
			pair.clients.push(client);
		}

		pair.drive_until(|pair| {
			pair.server.conns.len() == setup.clients
				&& pair
					.server
					.conns
					.values()
					.chain(pair.clients.iter().flat_map(|c| c.conns.values()))
					.all(|c| !kuic::fuzz::is_handshaking(c))
		});
		pair.settle();
		// A row that asks for multipath counts connections that negotiated it
		if setup.server_paths.is_some() && client_paths.is_some() {
			assert!(
				pair.server
					.conns
					.values()
					.chain(pair.clients.iter().flat_map(|c| c.conns.values()))
					.all(|c| c.max_paths().is_some()),
				"a negotiated row's connection is not on the many-path route"
			);
		}
		if setup.backup_path {
			pair.open_backup_paths();
		}
		pair
	}

	/// Opens a backup path on every client, to the server's second address from one of its own, and
	/// settles once each is live at both ends.
	fn open_backup_paths(&mut self) {
		let now = self.now;
		for (index, client) in self.clients.iter_mut().enumerate() {
			let addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), BACKUP_PORT + index as u16);
			self.by_addr.insert(addr, (index, true));
			let mut open = path::Open::new(path::Local(1), SERVER_BACKUP);
			open.status = path::Status::Backup;
			client
				.conn()
				.open_path(now, open)
				.expect("the backup path did not open");
		}
		self.drive_until(|pair| {
			pair.server
				.conns
				.values()
				.chain(pair.clients.iter().flat_map(|c| c.conns.values()))
				.all(|c| {
					c.paths()
						.into_iter()
						.filter(|&id| c.path_state(id) == Some(path::State::Live))
						.count() == 2
				})
		});
		self.settle();
	}

	/// The only client's connection.
	pub(crate) fn client(&mut self) -> &mut Connection {
		assert_eq!(self.clients.len(), 1, "pair has more than one client");
		self.clients[0].conn()
	}

	/// Opens a stream on the only client and writes all of `data` to it, with the client's
	/// application watching how the stream ends, so it answers a STOP_SENDING.
	pub(crate) fn open_uni(&mut self, data: &Bytes) -> StreamId {
		assert_eq!(self.clients.len(), 1, "pair has more than one client");
		let client = &mut self.clients[0];
		let (&ch, conn) = client.conns.iter_mut().next().expect("client has a connection");
		let id = conn.streams().open_now(Dir::Uni, Default::default());
		assert_eq!(conn.send_stream(id).write_now(&mut data.clone()), data.len());
		client.tasks.start(Task::End(ch, id));
		id
	}

	/// Runs every peer once and delivers what they sent, returning whether anything moved.
	pub(crate) fn step(&mut self) -> bool {
		let mut moved = false;
		for (index, client) in self.clients.iter_mut().enumerate() {
			client.process(self.now);
			for (destination, datagram) in client.outbound.drain(..) {
				// A backup path leaves from the client's second address, to the server's
				let from = match destination {
					SERVER_BACKUP => SocketAddr::new(Ipv6Addr::LOCALHOST.into(), BACKUP_PORT + index as u16),
					_ => {
						assert_eq!(destination, self.server.addr);
						client.addr
					}
				};
				moved = true;
				self.sent += 1;
				if self.lose_every.is_some_and(|n| self.sent.is_multiple_of(n)) {
					continue;
				}
				self.server.inbound.push_back((from, datagram));
			}
		}

		self.server.process(self.now);
		for (destination, datagram) in self.server.outbound.drain(..) {
			let (index, backup) = self.by_addr[&destination];
			let from = if backup { SERVER_BACKUP } else { self.server.addr };
			self.clients[index].inbound.push_back((from, datagram));
			moved = true;
		}
		moved
	}

	/// Exchanges datagrams, jumping to the next timer whenever the path is idle, until `done`.
	pub(crate) fn drive_until(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
		loop {
			let moved = self.step();
			if done(self) {
				return;
			}
			if !moved {
				let next = self.next_timeout();
				let received = self.server.received;
				let next = next.unwrap_or_else(|| panic!("stalled with no timer: {received:?}"));
				assert!(
					next <= self.now.saturating_add(STALL),
					"stalled with no timer due within {STALL:?}: {received:?}"
				);
				self.now = self.now.max(next);
			}
		}
	}

	/// Exchanges datagrams until nothing is in flight and no timer is due soon.
	pub(crate) fn settle(&mut self) {
		loop {
			if self.step() {
				continue;
			}
			match self.next_timeout() {
				Some(next) if next <= self.now.saturating_add(SETTLE) => self.now = self.now.max(next),
				_ => return,
			}
		}
	}

	fn next_timeout(&self) -> Option<Instant> {
		self.clients
			.iter()
			.chain(std::iter::once(&self.server))
			.filter_map(Peer::next_timeout)
			.min()
	}
}

/// Builds client 1-RTT packets by hand, for a server connection whose real client has gone quiet.
///
/// With no packet or header protection, a short header packet is its plaintext: the first byte,
/// the server's connection ID, a 4-byte packet number, the frames, and zeroed tag space.
pub(crate) struct Forge {
	dcid: ConnectionId,
	next: u64,
}

impl Forge {
	/// Forges for the pair's only server connection, numbering well past the real client's.
	pub(crate) fn new(pair: &Pair) -> Self {
		Self {
			dcid: pair.server_cids.lock().unwrap()[0],
			next: 1 << 20,
		}
	}

	/// Wraps `frames` in the next packet.
	pub(crate) fn packet(&mut self, frames: &[u8]) -> BytesMut {
		let mut packet = BytesMut::with_capacity(1 + self.dcid.len() + 4 + frames.len() + TAG_LEN);
		packet.put_u8(0x40 | 0x03);
		packet.put_slice(&self.dcid);
		packet.put_u32(self.next as u32);
		packet.put_slice(frames);
		packet.put_bytes(0, TAG_LEN);
		self.next += 1;
		packet
	}
}

/// Appends a DATAGRAM frame carrying `data`.
pub(crate) fn datagram_frame(out: &mut BytesMut, data: &[u8]) {
	VarInt::from_u32(0x31).encode(out);
	VarInt::from_u64(data.len() as u64).unwrap().encode(out);
	out.put_slice(data);
}

/// Appends an ACK frame for `ranges`, inclusive and sorted from the highest packet down.
pub(crate) fn ack_frame(out: &mut BytesMut, ranges: &[(u64, u64)]) {
	let varint = |out: &mut BytesMut, x: u64| VarInt::from_u64(x).unwrap().encode(out);
	let (first_start, largest) = ranges[0];
	varint(out, 0x02);
	varint(out, largest);
	varint(out, 0); // ACK delay
	varint(out, ranges.len() as u64 - 1);
	varint(out, largest - first_start);
	let mut previous = first_start;
	for &(start, end) in &ranges[1..] {
		varint(out, previous - end - 2);
		varint(out, end - start);
		previous = start;
	}
}

/// Recovers the full packet numbers of server 1-RTT datagrams sent to a client, in order.
pub(crate) struct ServerPackets {
	client_cid_len: usize,
	largest: Option<u64>,
}

impl ServerPackets {
	pub(crate) fn new(client_cid_len: usize) -> Self {
		Self {
			client_cid_len,
			largest: None,
		}
	}

	/// The packet number of one short header datagram, per RFC 9000 appendix A.3.
	pub(crate) fn number(&mut self, datagram: &[u8]) -> u64 {
		assert_eq!(datagram[0] & 0x80, 0, "expected a short header packet");
		let len = usize::from(datagram[0] & 0x03) + 1;
		let start = 1 + self.client_cid_len;
		let truncated = datagram[start..start + len]
			.iter()
			.fold(0u64, |pn, &byte| (pn << 8) | u64::from(byte));

		let expected = self.largest.map_or(0, |pn| pn + 1);
		let window = 1u64 << (len * 8);
		let candidate = (expected & !(window - 1)) | truncated;
		let pn = if candidate + window / 2 <= expected {
			candidate + window
		} else if candidate > expected + window / 2 && candidate >= window {
			candidate - window
		} else {
			candidate
		};
		assert!(
			self.largest.is_none_or(|largest| pn > largest),
			"packet numbers went backwards"
		);
		self.largest = Some(pn);
		pn
	}
}

/// Delivers one forged datagram to the pair's only server connection.
pub(crate) fn deliver(pair: &mut Pair, datagram: BytesMut) {
	let remote = pair.clients[0].addr;
	let server = &mut pair.server;
	server.buf.clear();
	match server.endpoint.handle(
		pair.now,
		Inbound {
			remote,
			local_ip: None,
			ecn: None,
			data: datagram,
			arrival: None,
		},
		&mut server.buf,
	) {
		Some(DatagramEvent::ConnectionEvent(ch, event)) => server.conns.get_mut(&ch).unwrap().handle_event(event),
		_ => panic!("forged datagram was not routed to the connection"),
	}
}

/// Lets virtual time pass on the pair's only server connection and fires its due timers.
///
/// A forged exchange never waits on a timer, so without this, state that expires with time, such
/// as packets remembered as lost, would pile up across iterations.
pub(crate) fn tick(pair: &mut Pair) {
	pair.now = pair.now.saturating_add(TICK);
	let conn = pair.server.conn();
	if conn.poll_timeout().is_some_and(|at| at <= pair.now) {
		conn.handle_timeout(pair.now);
	}
}

/// Transmits from the pair's only server connection until its datagram send buffer is back to
/// `empty` free bytes, jumping virtual time over pacing delays, and returns the datagrams.
pub(crate) fn flush(pair: &mut Pair, empty: usize) -> Vec<BytesMut> {
	let mut out = Vec::new();
	let server = &mut pair.server;
	let conn = server.conns.values_mut().next().unwrap();
	let driver = kio::Waiter::noop();
	loop {
		server.buf.clear();
		while let Poll::Ready(transmit) = conn.poll_transmit(&driver, pair.now, MAX_DATAGRAMS, &mut server.buf) {
			split(&mut out, &transmit, &server.buf);
			server.buf.clear();
		}
		let free = conn.datagrams().send_buffer_space();
		if free == empty {
			return out.into_iter().map(|(_, datagram)| datagram).collect();
		}
		// Pacing is the only reason to stop short.
		let next = conn.poll_timeout().expect("paced with no timer");
		assert!(next > pair.now, "datagrams stuck with {free} of {empty} bytes free");
		pair.now = next;
		conn.handle_timeout(pair.now);
	}
}

/// Room for the largest burst of datagrams a benchmark queues or receives at once.
const DATAGRAM_BUFFER: usize = 64 << 20;

fn transport(receive_window: VarInt, send_window: u64, probe: bool) -> transport::Config {
	let mut transport = transport::Config::default();
	transport.congestion = Arc::new(Fixed { window: WINDOW, probe });
	// Pinned, so black hole detection cannot shrink packets after a benchmark's losses.
	kuic::fuzz::pin_mtu(&mut transport, 1452);
	transport.idle_timeout = None;
	transport.limits.max_streams = NonZeroU64::new(4096);
	transport.limits.stream_receive_window = NonZeroU64::new(STREAM_WINDOW);
	// `None` is the default window, so a zero would silently lift the limit instead.
	transport.limits.receive_window = Some(NonZeroU64::new(receive_window.into_inner()).expect("zero receive window"));
	transport.limits.send_window = Some(NonZeroU64::new(send_window).expect("zero send window"));
	transport.datagram.receive_buffer = Some(DATAGRAM_BUFFER);
	transport.datagram.send_buffer = DATAGRAM_BUFFER;
	transport
}

fn server_config(receive_window: VarInt, tls: bool) -> server::Config {
	let mut config = if tls { tls::server() } else { Plaintext::server() };
	config.transport = transport(receive_window, SEND_WINDOW, false);
	config
}

fn client_config(send_window: u64, probe: bool, tls: bool) -> client::Config {
	let mut config = if tls { tls::client() } else { Plaintext::client() };
	config.transport = transport(VarInt::MAX, send_window, probe);
	config
}

/// TLS 1.3 on the process's rustls provider, `moq_crypto::provider::provider()`, which kuic's
/// config builders read, with a certificate made once for the benches.
mod tls {
	use std::sync::{Arc, LazyLock};

	use kuic::{client, server};
	use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

	/// A self-signed certificate for `localhost`, the server name every client dials, and its key.
	static IDENTITY: LazyLock<(CertificateDer<'static>, Vec<u8>)> = LazyLock::new(|| {
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
		let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("params");
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&key).expect("certificate");
		(cert.der().clone(), key.serialize_der())
	});

	pub(super) fn server() -> server::Config {
		let (cert, key) = &*IDENTITY;
		let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.clone()));
		server::Config::with_single_cert(vec![cert.clone()], key).expect("server TLS")
	}

	pub(super) fn client() -> client::Config {
		let mut roots = rustls::RootCertStore::empty();
		roots.add(IDENTITY.0.clone()).expect("root");
		client::Config::with_root_certificates(Arc::new(roots)).expect("client TLS")
	}
}

/// A server connection ID generator that records every ID, so benchmarks can address them.
struct Recording {
	inner: RandomConnectionIdGenerator,
	log: Arc<Mutex<Vec<ConnectionId>>>,
}

impl ConnectionIdGenerator for Recording {
	fn generate_cid(&mut self) -> ConnectionId {
		let cid = self.inner.generate_cid();
		self.log.lock().unwrap().push(cid);
		cid
	}

	fn cid_len(&self) -> usize {
		self.inner.cid_len()
	}

	fn cid_lifetime(&self) -> Option<Duration> {
		self.inner.cid_lifetime()
	}
}

/// A congestion controller whose window never moves, and never limits unless a benchmark shrinks
/// it, so benchmarks measure the protocol, not a model.
///
/// One that probes lets its sender fill every gap with duplicates, up to its probe target.
#[derive(Clone, Copy)]
struct Fixed {
	window: u64,
	probe: bool,
}

impl Controller for Fixed {
	fn on_sent(&mut self, _sent: Sent, _packet: &mut Packet) {}

	fn on_ack(&mut self, _ack: Ack<'_>, _delivery: &mut Delivery) {}

	fn on_loss(&mut self, _loss: Loss<'_>, _delivery: &Delivery) {}

	fn on_ce(&mut self, _ce: Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		self.window
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn metrics(&self) -> Metrics {
		let mut metrics = Metrics::new(self.window);
		metrics.probe_inflight = self.probe.then_some(self.window);
		metrics
	}

	fn probes(&self) -> bool {
		self.probe
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(*self)
	}
}

impl Factory for Fixed {
	fn build(self: Arc<Self>, _init: Init) -> Box<dyn Controller> {
		Box::new(*self)
	}
}

/// A buffer of `len` bytes, for payloads whose content does not matter.
pub(crate) fn payload(len: usize) -> Bytes {
	Bytes::from(vec![0xab; len])
}
