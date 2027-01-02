//! The session: shared state and the handles.
//!
//! [`mux::Connection`] owns the streams, flow control, and timers, and the
//! [`Driver`](crate::Driver) moves its records over the transport. The handles call straight
//! into the connection under its lock and park on the connection's own waiter lists, which it
//! wakes as the driver feeds it. Whatever a handle queues wakes the driver through
//! [`mux::Connection::poll_transmit`] itself.

use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::{Buf, Bytes};
use kixel_net::transport::{self as net, Address, poll};
use kuic::stream::{Dir, Id as StreamId};
use kuic::{
	Side, VarInt,
	connection::{Error as ConnectionError, mux},
	datagram, recv, send,
};

use crate::transport::Transport;
use crate::{Config, Driver, Error, SharedSocketStats};

/// Everything the handles and the driver share.
pub(crate) struct Inner {
	state: Mutex<State>,
	/// Updated by the driver, so stats never take the lock.
	pub(crate) wire: net::Wire,
	address: Address,
	pacer: Option<crate::Pacer>,
}

/// The connection underneath a session, for its metrics
pub(crate) enum Socket {
	/// Read through while the driver runs
	Live(SharedSocketStats),
	/// Released once the driver ended, so a session handle kept alive holds no descriptor;
	/// what it last reported, if anything
	Released { rtt: Option<Duration>, rate: Option<u64> },
}

pub(crate) struct State {
	pub(crate) conn: mux::Connection,
	pub(crate) socket: Socket,
	socket_rtt: kuic::connection::RttWindow,
	/// The driver may be blocked on the transport when a new PING interval moves a deadline.
	pub(crate) deadline_changed: kio::WaiterList,
	/// Runtime PING overrides for WebSocket sessions on draft-00.
	websocket_ping: Option<kio::Producer<Option<Duration>>>,

	/// The terminal error, set exactly once. Handles report it in place of the connection's
	/// own reason once it is set, since it can say more (the transport's I/O error, say).
	///
	/// The connection's `poll_closed` resolves the moment it is closed, but a close this side
	/// asked for is published here only once the driver delivered it and shut the transport, or
	/// gave up after [`CLOSE_TIMEOUT`](crate::driver::CLOSE_TIMEOUT) (see [`Self::closing`]),
	/// so [`Session`]'s `poll_closed` keeps this latch and its own list.
	/// Only the driver knows when the close frame reached the transport, which the sans-I/O
	/// connection cannot see, and a caller may exit the moment `poll_closed` resolves, so
	/// publishing earlier would leave the frame unwritten.
	closed: Option<Error>,
	closed_waiters: kio::WaiterList,
}

impl State {
	/// Keep socket and QX_PING samples separate: only compare like round trips.
	fn round_trip(&mut self) -> (Option<Duration>, Option<Duration>) {
		let rtt = match &self.socket {
			Socket::Live(stats) => {
				let rtt = stats.rtt();
				if let Some(sample) = rtt {
					self.socket_rtt.observe(kio::clock::now(), sample);
				}
				rtt
			}
			Socket::Released { rtt, .. } => *rtt,
		};
		match rtt {
			Some(_) => (rtt, self.socket_rtt.min_rtt()),
			None => (self.conn.rtt(), self.conn.min_rtt()),
		}
	}

	/// Record a socket RTT sample observed by the driver.
	pub(crate) fn observe_socket_rtt(&mut self, now: kio::clock::Instant, sample: Duration) {
		self.socket_rtt.observe(now, sample);
	}

	/// Freeze the final sample. A later read of a closed session isn't another measurement.
	pub(crate) fn release_socket(&mut self, rtt: Option<Duration>, rate: Option<u64>) {
		if let Some(sample) = rtt {
			self.socket_rtt.observe(kio::clock::now(), sample);
		}
		self.socket = Socket::Released { rtt, rate };
	}

	/// Terminate with `err` (the first one wins), waking whoever waits on the session's
	/// `poll_closed`.
	///
	/// Every caller loses the connection under the same lock, which wakes everyone parked on
	/// it, the driver included.
	pub(crate) fn fail(&mut self, err: Error) {
		if self.closed.is_some() {
			return;
		}
		self.closed = Some(err);
		self.closed_waiters.wake();
	}

	/// Publish a loss the connection recorded since the last check: a remote close or a
	/// violation fails the session now, while a close this side asked for waits for the driver
	/// to deliver its frame and [`publish`](Self::publish) it.
	///
	/// Called after every call that can lose the connection: a record, a timeout, a close.
	pub(crate) fn check_lost(&mut self) {
		if self.closed.is_none() && !self.closing() {
			self.publish();
		}
	}

	/// Whether this side closed the connection, which the session reports only once the driver
	/// is done delivering the close. The connection keeps the first reason it ended with.
	// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
	pub(crate) fn closing(&self) -> bool {
		matches!(self.conn.error(), Some(ConnectionError::LocallyClosed { .. }))
	}

	/// Publish why the connection ended, if it has, a close this side asked for included.
	pub(crate) fn publish(&mut self) {
		if self.closed.is_some() {
			return;
		}
		if let Some(reason) = self.conn.error() {
			let err = Error::lost(reason.clone());
			self.fail(err);
		}
	}

	/// What a handle reports once the connection is lost: the session's terminal error, or
	/// why the connection ended while a local close is still being delivered.
	fn lost(&self) -> Error {
		if let Some(err) = &self.closed {
			return err.clone();
		}
		self.conn.error().cloned().map_or(Error::Closed, Error::lost)
	}
}

impl Inner {
	pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap()
	}

	/// Close with an APPLICATION_CLOSE, reporting it once it is out.
	fn close(&self, code: u64, reason: &str) {
		let mut state = self.lock();
		if state.closed.is_some() || state.conn.is_closed() {
			return;
		}
		// Closing wakes everyone parked on the connection. The driver hears it too, through
		// `poll_transmit` to deliver the close, or `poll_closed` to start a stalled one's close
		// bound.
		state
			.conn
			.close(VarInt::from_u64(code).unwrap_or(VarInt::MAX), reason.to_string());
		state.check_lost();
	}
}

/// Closes the session once the last [`Session`] handle drops.
struct Guard(Arc<Inner>);

impl Drop for Guard {
	fn drop(&mut self) {
		self.0.close(0, "");
	}
}

/// A multiplexed session over a reliable transport.
///
/// Clones share the session, and every operation parks the caller's own waiter. Dropping the
/// last clone closes the session with an APPLICATION_CLOSE of code 0; streams outliving it
/// fail.
#[derive(Clone)]
pub struct Session {
	inner: Arc<Inner>,
	// Held for its drop, which closes the session once the last clone goes.
	_guard: Arc<Guard>,
	/// The application protocol, cached at establishment so `protocol()` can borrow it.
	protocol: Option<String>,
	/// What the TLS handshake learned about the peer, on a session over TLS.
	#[cfg(feature = "native")]
	pub(crate) tls: Option<Arc<crate::tls::Handshake>>,
}

impl Session {
	/// Minimum observed socket RTT over the last 60 seconds, or the QX_PING minimum
	/// when the socket has no measurements.
	pub fn min_rtt(&self) -> Option<Duration> {
		self.inner.lock().round_trip().1
	}

	/// Open a client-side session over the given transport, waiting until it is established
	/// before returning it with the [`Driver`] that runs it.
	///
	/// "Established" means the peer's transport parameters have been received and applied,
	/// so [`protocol`](Self::protocol) returns its final value. The handshake polls the driver
	/// itself; spawn the driver once this returns. Bounded by [`Config::handshake_timeout`]:
	/// if the peer completes the transport handshake but never sends its parameters, this
	/// returns [`Error::HandshakeTimeout`] rather than hanging.
	pub async fn connect<T: Transport>(transport: T, config: Config) -> Result<(Session, Driver<T>), Error> {
		Self::start(transport, Side::Client, config).await
	}

	/// Open a server-side session over the given transport, waiting until it is
	/// established. See [`Session::connect`] for the semantics.
	pub async fn accept<T: Transport>(transport: T, config: Config) -> Result<(Session, Driver<T>), Error> {
		Self::start(transport, Side::Server, config).await
	}

	/// Start a session over the transport and wait until it is established.
	pub(crate) async fn start<T: Transport>(
		transport: T,
		side: Side,
		config: Config,
	) -> Result<(Session, Driver<T>), Error> {
		Self::start_with_ping(transport, side, config, None).await
	}

	pub(crate) async fn start_with_ping<T: Transport>(
		transport: T,
		side: Side,
		config: Config,
		websocket_ping: Option<kio::Producer<Option<Duration>>>,
	) -> Result<(Session, Driver<T>), Error> {
		let (session, mut driver) = Self::new(transport, side, config)?;
		if let Some(websocket_ping) = websocket_ping {
			session.inner.lock().websocket_ping = Some(websocket_ping);
		}
		let session = session.established(&mut driver).await?;
		Ok((session, driver))
	}

	/// Start a session over the transport without waiting for the handshake.
	pub(crate) fn new<T: Transport>(mut transport: T, side: Side, config: Config) -> Result<(Self, Driver<T>), Error> {
		let conn = mux::Connection::new(config.to_mux()?, side, kio::clock::now());
		transport.bind(&config);
		let stats = transport.socket_stats();
		// Credit is always tracked. Probe once because even a socket with RTT may lack byte totals.
		let wire = match stats.as_ref().and_then(|stats| stats.bytes()) {
			Some(_) => net::Wire::new(),
			None => net::Wire::without_bytes(),
		};
		let mut socket_rtt = kuic::connection::RttWindow::default();
		if let Some(seed) = stats.as_ref().and_then(|stats| stats.min_rtt()) {
			socket_rtt.observe(kio::clock::now(), seed);
		}
		let socket = match stats {
			Some(stats) => Socket::Live(stats),
			None => Socket::Released { rtt: None, rate: None },
		};
		let inner = Arc::new(Inner {
			state: Mutex::new(State {
				conn,
				socket,
				socket_rtt,
				deadline_changed: kio::WaiterList::new(),
				websocket_ping: None,
				closed: None,
				closed_waiters: kio::WaiterList::new(),
			}),
			wire,
			address: transport.address(),
			pacer: transport.pacer(),
		});
		let session = Self {
			_guard: Arc::new(Guard(inner.clone())),
			inner: inner.clone(),
			protocol: config.negotiated_protocol(),
			#[cfg(feature = "native")]
			tls: None,
		};
		Ok((session, Driver::new(inner, transport)))
	}

	/// Wait for the peer's transport parameters, then report the negotiated protocol.
	///
	/// Polls `driver` meanwhile, since nobody has spawned it yet.
	async fn established<T: Transport>(mut self, driver: &mut Driver<T>) -> Result<Self, Error> {
		let inner = self.inner.clone();
		kio::wait(|waiter| {
			// A finished driver already published why, so only the state needs checking.
			let _ = waiter.poll_future(std::pin::Pin::new(&mut *driver));
			let mut state = inner.lock();
			state.conn.poll_connected(waiter).map_err(|_| state.lost())
		})
		.await?;
		if self.protocol.is_none() {
			self.protocol = inner.lock().conn.protocol().map(str::to_owned);
		}
		Ok(self)
	}

	/// The application protocol: negotiated in-band, or out of band before the session
	/// started.
	pub fn protocol(&self) -> Option<&str> {
		self.protocol.as_deref()
	}

	/// Live receive and send limits, if the transport exposes byte-level pacing.
	pub fn pacer(&self) -> Option<crate::Pacer> {
		self.inner.pacer.clone()
	}

	/// The wire format this session speaks.
	pub fn version(&self) -> crate::Version {
		self.inner.lock().conn.version()
	}

	/// Apply the windows, stream counts, and PING interval in `limits`, for example once
	/// the session's peer is known. Unspecified limits keep their previous values.
	///
	/// Use [Self::pacer] for rate caps. This refuses a rate cap (only
	/// [`Rate::Unlimited`](kuic::Rate::Unlimited) is accepted), a receive window below
	/// [`MIN_RECEIVE_WINDOW`](net::MIN_RECEIVE_WINDOW), and limits a peer would refuse.
	/// A window only grows at once: credit already granted cannot be taken back.
	pub fn set_limits(&self, limits: kuic::Limits) -> Result<(), Error> {
		crate::config::check_limits(&limits)?;
		// kuic wakes the driver for any MAX_DATA or MAX_STREAMS this owes the peer.
		let mut state = self.inner.lock();
		state.conn.set_limits(limits)?;
		if let Some(interval) = limits.ping_interval {
			if let Some(ping) = &state.websocket_ping {
				*ping.write().ok().expect("the session never closes its PING settings") = Some(interval);
			}
			state.deadline_changed.wake();
		}
		Ok(())
	}

	/// Open a send group at `priority`, for streams to join with
	/// [`SendStream::set_group`](poll::SendStream::set_group) and datagrams with
	/// [`SendOptions`](poll::SendOptions).
	fn send_group(&self, priority: i64) -> SendGroup {
		let id = self.inner.lock().conn.send_groups().open(priority);
		SendGroup(Arc::new(GroupInner {
			inner: self.inner.clone(),
			id: Some(id),
		}))
	}

	fn poll_accept_dir(&self, waiter: &kio::Waiter, dir: Dir) -> Poll<Result<StreamId, Error>> {
		let mut state = self.inner.lock();
		state.conn.streams().poll_accept(waiter, dir).map_err(|_| state.lost())
	}

	fn poll_open_dir(
		&self,
		waiter: &kio::Waiter,
		dir: Dir,
		options: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<StreamId, Error>> {
		let mut state = self.inner.lock();
		// The peer's MAX_STREAMS credit and our own `max_streams` or `max_local_streams` gate us: this parks while either is spent.
		let id = ready!(state.conn.streams().poll_open(waiter, dir, to_quic(options))).map_err(|_| state.lost())?;
		Poll::Ready(Ok(id))
	}
}

impl std::fmt::Debug for Session {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Session")
			.field("protocol", &self.protocol)
			.finish_non_exhaustive()
	}
}

/// The options as the connection knows them.
fn to_quic<'a>(options: poll::SendOptions<'a, SendGroup>) -> send::Options<'a> {
	send::Options {
		group: options.group.map(SendGroup::id),
		priority: options.priority,
	}
}

impl poll::Session for Session {
	type SendStream = SendStream;
	type RecvStream = RecvStream;
	type Error = Error;

	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<RecvStream, Error>> {
		self.poll_accept_dir(waiter, Dir::Uni)
			.map_ok(|id| RecvStream::new(self.inner.clone(), id))
	}

	fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(SendStream, RecvStream), Error>> {
		self.poll_accept_dir(waiter, Dir::Bi).map_ok(|id| {
			(
				SendStream::new(self.inner.clone(), id),
				RecvStream::new(self.inner.clone(), id),
			)
		})
	}

	fn poll_open_uni(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<SendStream, Error>> {
		self.poll_open_dir(waiter, Dir::Uni, options)
			.map_ok(|id| SendStream::new(self.inner.clone(), id))
	}

	fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<(SendStream, RecvStream), Error>> {
		self.poll_open_dir(waiter, Dir::Bi, options).map_ok(|id| {
			(
				SendStream::new(self.inner.clone(), id),
				RecvStream::new(self.inner.clone(), id),
			)
		})
	}

	fn send_group(&self, priority: i64) -> Option<SendGroup> {
		Some(Session::send_group(self, priority))
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		options: poll::SendOptions<'_, SendGroup>,
	) -> Result<(), Error> {
		let mut state = self.inner.lock();
		if let Some(err) = &state.closed {
			return Err(err.clone());
		}
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		match state.conn.datagrams().send(payload, to_quic(options)) {
			Ok(()) => {}
			Err(datagram::Error::TooLarge) => return Err(Error::DatagramTooLarge),
			// Closing: the close goes out, but nothing more may follow it.
			Err(datagram::Error::ConnectionLost) => return Err(state.lost()),
			Err(datagram::Error::Unsupported) => return Err(Error::DatagramsUnsupported),
			// kuic may add reasons; each must be mapped here explicitly, never folded into another.
			Err(err) => panic!("unmapped kuic datagram error: {err:?}"),
		}
		Ok(())
	}

	fn poll_datagram_ready(
		&self,
		waiter: &kio::Waiter,
		options: poll::SendOptions<'_, SendGroup>,
	) -> Poll<Result<(), Error>> {
		let mut state = self.inner.lock();
		let ready = state.conn.datagrams().poll_ready(waiter, to_quic(options));
		ready.map_err(|_| state.lost())
	}

	fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		let mut state = self.inner.lock();
		state.conn.datagrams().poll_recv(waiter).map_err(|_| state.lost())
	}

	fn max_datagram_size(&self) -> usize {
		self.inner.lock().conn.datagrams().max_size().unwrap_or(0)
	}

	fn protocol(&self) -> Option<&str> {
		Session::protocol(self)
	}

	fn address(&self) -> Address {
		self.inner.address
	}

	fn close(&self, code: u32, reason: &str) {
		self.inner.close(code.into(), reason);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		let mut state = self.inner.lock();
		if let Some(err) = &state.closed {
			return Poll::Ready(err.clone());
		}
		waiter.register(&mut state.closed_waiters);
		Poll::Pending
	}

	fn metrics(&self) -> impl net::Metrics {
		let mut state = self.inner.lock();
		let (rtt, min_rtt) = state.round_trip();
		let rate = match &state.socket {
			Socket::Live(stats) => stats.estimated_send_rate(),
			Socket::Released { rate, .. } => *rate,
		};
		Metrics {
			rtt,
			min_rtt,
			rate,
			evicted: state.conn.credit_stats().evicted,
		}
	}

	fn wire(&self) -> Option<net::Wire> {
		Some(self.inner.wire.clone())
	}

	fn receive_window(&self) -> Option<net::ReceiveWindow> {
		let state = self.inner.lock();
		Some(net::ReceiveWindow::new(
			Some(state.conn.receive_window()),
			state.conn.stream_receive_window().get(),
		))
	}

	/// Only a qmux-02 peer that advertised RESET_STREAM_AT keeps a reset's prefix for its reader.
	fn reliable_reset(&self) -> bool {
		self.inner.lock().conn.reset_stream_at()
	}

	fn set_limits(&self, limits: net::Limits) -> Result<(), net::LimitsError> {
		let mut quic = kuic::Limits::default();
		quic.receive_window = limits.receive_window;
		Session::set_limits(self, quic).map_err(|err| net::LimitsError::Refused(err.to_string()))
	}

	/// QX_PING probes the peer, so draft-00, which has none, doesn't.
	fn probes(&self) -> bool {
		self.inner.lock().conn.probes()
	}

	fn poll_liveness(
		&self,
		waiter: &kio::Waiter,
		last: kixel_net::transport::Liveness,
	) -> Poll<kixel_net::transport::Liveness> {
		let stale = last == kixel_net::transport::Liveness::Stale;
		self.inner
			.lock()
			.conn
			.poll_stale(waiter, stale)
			.map(|stale| match stale {
				true => kixel_net::transport::Liveness::Stale,
				false => kixel_net::transport::Liveness::Live,
			})
	}
}

/// A snapshot of the session's metrics; its [`net::Wire`] holds the byte counts.
struct Metrics {
	min_rtt: Option<Duration>,
	rtt: Option<Duration>,
	rate: Option<u64>,
	evicted: u64,
}

impl net::Metrics for Metrics {
	fn rtt(&self) -> Option<Duration> {
		self.rtt
	}

	fn min_rtt(&self) -> Option<Duration> {
		self.min_rtt
	}

	fn estimated_send_rate(&self) -> Option<kixel_net::Rate> {
		self.rate.map(kixel_net::Rate::from_bps)
	}

	fn streams_evicted(&self) -> Option<u64> {
		Some(self.evicted)
	}
}

/// A send group on a [`Session`].
///
/// Streams that join a group share bytes with the session's other groups: a higher
/// priority group preempts every lower one, and groups of equal priority get an equal share
/// of bytes however many streams each has queued. Clones share one group, released once the
/// last clone drops and its streams finish.
#[derive(Clone)]
pub struct SendGroup(Arc<GroupInner>);

struct GroupInner {
	inner: Arc<Inner>,
	/// Taken only on drop.
	id: Option<send::Group>,
}

impl SendGroup {
	fn id(&self) -> &send::Group {
		self.0.id.as_ref().expect("only taken on drop")
	}
}

impl poll::SendGroup for SendGroup {
	fn set_priority(&mut self, priority: i64) {
		let mut state = self.0.inner.lock();
		state.conn.send_groups().set_priority(self.id(), priority);
	}
}

impl Drop for GroupInner {
	fn drop(&mut self) {
		if let Some(id) = self.id.take() {
			self.inner.lock().conn.send_groups().close(id);
		}
	}
}

impl std::fmt::Debug for SendGroup {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SendGroup").finish_non_exhaustive()
	}
}

/// An outgoing stream. Dropping it unfinished resets it with code 0, and dropping one the peer
/// stopped echoes the stop's code.
pub struct SendStream {
	inner: Arc<Inner>,
	id: StreamId,
	end: SendEnd,
}

/// How this side ended a [`SendStream`]. A peer's STOP_SENDING is not one: the connection keeps
/// it, and reports it to every call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SendEnd {
	/// Still writable.
	Open,
	/// The FIN was queued; further writes are refused and `poll_closed` waits for it to go out.
	Finished,
	/// We reset the stream; it is as closed as it will ever be.
	Reset,
}

impl SendStream {
	fn new(inner: Arc<Inner>, id: StreamId) -> Self {
		Self {
			inner,
			id,
			end: SendEnd::Open,
		}
	}

	/// Reset with `code`, still delivering the bytes before `offset` when given.
	fn reset_with(&mut self, offset: Option<send::Offset>, code: u32) {
		if self.end == SendEnd::Reset {
			return;
		}
		let code = VarInt::from_u32(code);
		let mut state = self.inner.lock();
		let mut stream = state.conn.send_stream(self.id);
		// Err means the stream is already gone, which is what we wanted.
		let _ = match offset {
			Some(offset) => stream.reset_at(offset, code),
			None => stream.reset(code),
		};
		self.end = SendEnd::Reset;
	}
}

impl poll::SendStream for SendStream {
	type Error = Error;
	type Group = SendGroup;
	type Offset = send::Offset;

	fn offset(&self) -> send::Offset {
		self.inner.lock().conn.send_stream(self.id).offset()
	}

	/// Ready once the transport took the bytes, which TCP then delivers unless the link fails.
	/// A reset or stop keeps the prefix that went out before it.
	fn poll_acked(&self, waiter: &kio::Waiter, offset: &send::Offset) -> Poll<Result<(), Error>> {
		let mut state = self.inner.lock();
		let mut stream = state.conn.send_stream(self.id);
		if u64::from(*offset) <= stream.acked_len() {
			return Poll::Ready(Ok(()));
		}
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		match ready!(stream.poll_acked(waiter, *offset)) {
			Ok(()) => Poll::Ready(Ok(())),
			Err(send::Error::Stopped(code)) => Poll::Ready(Err(Error::StreamStop(code.into_inner()))),
			Err(send::Error::ConnectionLost) => Poll::Ready(Err(state.lost())),
			Err(_) => Poll::Ready(Err(Error::StreamClosed)),
		}
	}

	/// Reports what the transport took, by byte, and then the records assembled before a reset as
	/// they go out, since a reset no longer takes those back.
	fn observe_acks(&self, offset: &send::Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
		let mut state = self.inner.lock();
		state.conn.send_stream(self.id).observe_acks(*offset, report);
	}

	/// What has yet to go into a record. An assembled record reaches the link unless the
	/// connection fails, so a reset no longer takes it back, even while its flush is pending.
	fn unsent(&self, offset: &send::Offset) -> u64 {
		let sent = self.inner.lock().conn.send_stream(self.id).sent_len();
		u64::from(*offset).saturating_sub(sent)
	}

	fn poll_write(&mut self, waiter: &kio::Waiter, mut buf: &[u8]) -> Poll<Result<usize, Error>> {
		self.poll_write_buf(waiter, &mut buf)
	}

	fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Error>> {
		if self.end != SendEnd::Open {
			return Poll::Ready(Err(Error::StreamClosed));
		}
		let mut state = self.inner.lock();
		// Takes only what the connection accepts, which for a `Bytes` source copies only small chunks.
		let mut stream = state.conn.send_stream(self.id);
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		Poll::Ready(match ready!(stream.poll_write(waiter, buf)) {
			Ok(n) => Ok(n),
			Err(send::Error::Stopped(code)) => Err(Error::StreamStop(code.into_inner())),
			Err(send::Error::ConnectionLost) => Err(state.lost()),
			Err(_) => Err(Error::StreamClosed),
		})
	}

	fn set_priority(&mut self, priority: i64) {
		let mut state = self.inner.lock();
		let _ = state.conn.send_stream(self.id).set_priority(priority);
	}

	fn set_group(&mut self, group: &SendGroup) {
		let mut state = self.inner.lock();
		let _ = state.conn.send_stream(self.id).set_group(Some(group.id()));
	}

	fn finish(&mut self) -> Result<(), Error> {
		if self.end != SendEnd::Open {
			return Ok(());
		}
		let mut state = self.inner.lock();
		// A STOP_SENDING beat us here; carry its code like `poll_write` does. No FIN was queued,
		// so the stream stays open for the drop to answer the stop with a reset. Any other
		// failure means it was already finished or reset, so the FIN it wanted is out.
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		if let Err(send::Error::Stopped(code)) = state.conn.send_stream(self.id).finish() {
			return Err(Error::StreamStop(code.into_inner()));
		}
		self.end = SendEnd::Finished;
		Ok(())
	}

	fn reset(&mut self, code: u32) {
		self.reset_with(None, code);
	}

	/// Send RESET_STREAM_AT after its prefix when negotiated, otherwise reset immediately.
	fn reset_at(&mut self, offset: &send::Offset, code: u32) {
		self.reset_with(Some(*offset), code);
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		if self.end == SendEnd::Reset {
			return Poll::Ready(Ok(()));
		}
		let mut state = self.inner.lock();
		// A finish is acknowledged once its FIN goes to the transport, which on a reliable
		// transport is delivery.
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		match ready!(state.conn.send_stream(self.id).poll_stopped(waiter)) {
			Ok(Some(code)) => Poll::Ready(Err(Error::StreamStop(code.into_inner()))),
			Ok(None) => Poll::Ready(Ok(())),
			// The end never came. If the session died first, the caller cannot read success
			// as "every byte arrived".
			Err(send::Error::ConnectionLost) => Poll::Ready(Err(state.lost())),
			// The ID is only released on drop, so this does not happen.
			Err(_) => Poll::Ready(Err(Error::StreamClosed)),
		}
	}
}

impl Drop for SendStream {
	fn drop(&mut self) {
		let mut state = self.inner.lock();
		let mut stream = state.conn.send_stream(self.id);
		let stopped = stream.stopped().ok().flatten();
		// Reset before giving up the ID, which refuses every later call on it. Err means the
		// stream is already gone, which is what we wanted.
		let _ = match (self.end, stopped) {
			(SendEnd::Reset, _) => Ok(()),
			// Echo the code, as RFC 9000 section 3.5 asks, even after `finish`: the peer reads
			// nothing more, so whatever is still queued is wasted. A stream stopped before its
			// FIN needs it most, or the peer never learns its final size and never returns its
			// credit.
			(_, Some(code)) => stream.reset(code),
			(SendEnd::Finished, None) => Ok(()),
			(SendEnd::Open, None) => stream.reset(VarInt::from_u32(0)),
		};
		stream.release();
	}
}

impl std::fmt::Debug for SendStream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SendStream").field("id", &self.id).finish()
	}
}

/// An incoming stream. Dropping it sends STOP_SENDING with code 0, which also frees its state.
///
/// Leased bytes keep their connection credit until released, so `receive_window` bounds what
/// every stream's incomplete messages hold together. When they fill it and no reader can make
/// progress, the stream ranked lowest by [`set_priority`](poll::RecvStream::set_priority) is
/// evicted: its next lease fails with [`Error::Evicted`].
pub struct RecvStream {
	inner: Arc<Inner>,
	id: StreamId,
	end: RecvEnd,
}

/// How a [`RecvStream`] ended, once the connection no longer keeps its state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecvEnd {
	Finished,
	/// The connection keeps the stream, and answers for it.
	Open,
	/// The peer reset the stream with this code. A read reaching it frees the connection's
	/// stream state, so later calls report it from here.
	Reset(u64),
	/// We stopped the stream; it is gone.
	Stopped,
}

impl RecvEnd {
	/// What every call reports once the stream ended.
	fn error(self) -> Option<Error> {
		match self {
			Self::Open | Self::Finished => None,
			Self::Reset(code) => Some(Error::StreamReset(code)),
			Self::Stopped => Some(Error::StreamClosed),
		}
	}
}

impl RecvStream {
	fn new(inner: Arc<Inner>, id: StreamId) -> Self {
		Self {
			inner,
			id,
			end: RecvEnd::Open,
		}
	}

	/// Take the connection's lease, which [`RecvLease`] wraps once this returns: the borrow of
	/// `self` it holds cannot start inside a poll that may return `Pending`.
	fn poll_take(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Option<kuic::recv::Lease>, Error>> {
		if self.end == RecvEnd::Finished {
			return Poll::Ready(Ok(None));
		}
		if let Some(err) = self.end.error() {
			return Poll::Ready(Err(err));
		}
		let mut state = self.inner.lock();
		// kuic wakes the driver for any credit the lease frees, and the reader of any stream
		// it evicts.
		let result = state.conn.recv_stream(self.id).poll_lease(waiter, want);
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		Poll::Ready(match ready!(result) {
			Ok(lease) => Ok(Some(lease)),
			Err(recv::Error::Evicted) => Err(Error::Evicted),
			Err(recv::Error::TooLarge) => Err(Error::LeaseTooLarge),
			// The read reached the reset, which freed the stream.
			Err(recv::Error::Reset(code)) => {
				self.end = RecvEnd::Reset(code.into_inner());
				Err(Error::StreamReset(code.into_inner()))
			}
			// A smaller read still takes the bytes left before the reset.
			Err(recv::Error::Truncated(code)) => Err(Error::StreamReset(code.into_inner())),
			// The connection was lost, once everything that arrived before it was taken. The
			// stream being gone means the same, since only a lost connection does that to one
			// we hold.
			Err(_) => Err(state.lost()),
		})
	}
}

impl poll::RecvStream for RecvStream {
	type Error = Error;
	type Lease<'a> = RecvLease<'a>;

	fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<RecvLease<'_>, Error>> {
		let lease = ready!(self.poll_take(waiter, want))?;
		Poll::Ready(Ok(RecvLease { stream: self, lease }))
	}

	fn set_priority(&mut self, priority: i64) {
		if self.end != RecvEnd::Open {
			return;
		}
		self.inner.lock().conn.recv_stream(self.id).set_priority(priority);
	}

	fn set_window(&mut self, window: u64) -> Option<u64> {
		if self.end != RecvEnd::Open {
			return Some(0);
		}
		Some(self.inner.lock().conn.recv_stream(self.id).set_window(window))
	}

	fn stop(&mut self, code: u32) {
		if self.end != RecvEnd::Open {
			return;
		}
		let mut state = self.inner.lock();
		// Err means the stream is already gone, which is what we wanted.
		let _ = state.conn.recv_stream(self.id).stop(VarInt::from_u32(code));
		self.end = RecvEnd::Stopped;
	}

	fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		if self.end == RecvEnd::Finished {
			return Poll::Pending;
		}
		if let Some(err) = self.end.error() {
			return Poll::Ready(err);
		}
		let mut state = self.inner.lock();
		// Observing the reset discards nothing: the bytes before it stay readable until a read
		// reaches it or the stream is stopped or dropped.
		// scan:allow(error-branch, edge): maps kuic's and the driver's stream errors to ours, whose reset or stop code is a stream's normal end
		match ready!(state.conn.recv_stream(self.id).poll_received_reset(waiter)) {
			Ok(code) => Poll::Ready(Error::StreamReset(code.into_inner())),
			Err(recv::Error::Evicted) => Poll::Ready(Error::Evicted),
			Err(recv::Error::ConnectionLost) => Poll::Ready(state.lost()),
			Err(_) => Poll::Pending,
		}
	}
}

impl Drop for RecvStream {
	fn drop(&mut self) {
		if self.end != RecvEnd::Open {
			return;
		}
		let mut state = self.inner.lock();
		// Discard unread bytes when the handle is dropped early.
		let _ = state.conn.recv_stream(self.id).stop(VarInt::from_u32(0));
	}
}

impl std::fmt::Debug for RecvStream {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RecvStream").field("id", &self.id).finish()
	}
}

/// Unreleased bytes of a [`RecvStream`], read as a [`Buf`].
///
/// It owns the bytes, so the session carries on while it is held. [`release`](poll::Lease::release)
/// returns the credit of the bytes read; dropping it keeps their credit, as for a message read
/// only in part. Either way the bytes not read are leased again next time.
pub struct RecvLease<'a> {
	stream: &'a mut RecvStream,
	/// Taken only to hand it back.
	lease: Option<kuic::recv::Lease>,
}

impl Buf for RecvLease<'_> {
	fn remaining(&self) -> usize {
		self.lease.as_ref().map_or(0, Buf::remaining)
	}

	fn chunk(&self) -> &[u8] {
		self.lease.as_ref().map_or(&[], Buf::chunk)
	}

	fn advance(&mut self, n: usize) {
		if let Some(lease) = &mut self.lease {
			lease.advance(n)
		} else {
			assert_eq!(n, 0);
		}
	}

	fn copy_to_bytes(&mut self, n: usize) -> Bytes {
		if let Some(lease) = &mut self.lease {
			lease.copy_to_bytes(n)
		} else {
			assert_eq!(n, 0);
			Bytes::new()
		}
	}
}

impl poll::Lease for RecvLease<'_> {
	fn chunks(&self) -> impl Iterator<Item = &[u8]> {
		self.lease.iter().flat_map(kuic::recv::Lease::chunks)
	}

	fn is_fin(&self) -> bool {
		self.lease.as_ref().is_none_or(kuic::recv::Lease::is_fin)
	}

	fn set_window(&mut self, window: u64) {
		if let Some(lease) = &mut self.lease {
			lease.set_window(window)
		}
	}

	fn release(mut self) {
		let Some(lease) = self.lease.take() else { return };
		let finished = lease.is_fin() && !lease.has_remaining();
		let mut state = self.stream.inner.lock();
		// kuic wakes the driver for the credit this returns.
		state.conn.recv_stream(self.stream.id).release(lease);
		if finished {
			self.stream.end = RecvEnd::Finished;
		}
	}
}

impl Drop for RecvLease<'_> {
	fn drop(&mut self) {
		let Some(lease) = self.lease.take() else {
			return;
		};
		let mut state = self.stream.inner.lock();
		// kuic wakes the driver if the window was stuck on this lease.
		state.conn.recv_stream(self.stream.id).restore(lease);
	}
}

impl std::fmt::Debug for RecvLease<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RecvLease")
			.field("id", &self.stream.id)
			.field("remaining", &self.remaining())
			.finish()
	}
}

#[cfg(all(test, feature = "native"))]
mod tests;
