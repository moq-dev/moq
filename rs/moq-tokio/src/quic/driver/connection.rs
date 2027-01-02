//! A single connection: its streams, datagrams, and why it ends.

use std::{
	fmt,
	future::Future,
	io,
	net::SocketAddr,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes};
use tokio::sync::mpsc;
use tracing::{Instrument, Span, info_span};

use crate::quic::driver::{
	ConnectionEvent, Duration, IO_LOOP_BOUND, Instant, VarInt, datagram, events,
	mutex::Mutex,
	recv,
	runtime::{Payload, Slot},
	send, udp_transmit,
};
pub use kuic::connection::{Error, Stats};
use kuic::{
	EndpointEvent, TransportError, TransportErrorCode, crypto,
	endpoint::ConnectionHandle,
	stream::{Dir, Id as StreamId},
};
use rustls::pki_types::CertificateDer;

/// In-progress connection attempt future
///
/// Resolves into a [`Connection`] once the TLS handshake completes. In TLS 1.3, peer
/// certificates arrive with handshake completion, so they are only available via
/// [`Connection::peer_identity()`]. [`Connection`] is a lightweight handle, so completing the
/// handshake imposes no extra cost; use [`Connection::close()`] to reject peers that fail
/// custom validation.
#[derive(Debug)]
pub struct Connecting {
	conn: Option<ConnectionRef>,
	/// Holds the waiter of [`Future::poll`] across polls
	park: kio::Park,
}

impl Connecting {
	pub(crate) fn new(
		handle: ConnectionHandle,
		conn: kuic::connection::Connection,
		endpoint_events: mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>,
		conn_events: events::Receiver,
		slot: Arc<Slot>,
		runtime: &crate::runtime::Spawner,
	) -> Self {
		let conn = ConnectionRef(Arc::new(ConnectionInner {
			state: Mutex::new(State::new(conn, handle, endpoint_events, conn_events, slot)),
			shared: Shared {
				ref_count: AtomicUsize::new(1),
				..Default::default()
			},
		}));

		let driver = ConnectionDriver::new(conn.0.clone());
		runtime.spawn(
			async {
				if let Some(Err(e)) = crate::panic::isolate(driver).await {
					tracing::error!("I/O error: {e}");
				}
			}
			.instrument(Span::current()),
		);

		Self {
			conn: Some(conn),
			park: kio::Park::default(),
		}
	}

	/// A view of the connection for a stall report, which keeps it no more alive
	pub(crate) fn watch(&self) -> Watch {
		let conn = self.conn.as_ref().expect("used after yielding Ready");
		Watch(Arc::downgrade(&conn.0))
	}

	/// Parameters negotiated during the handshake
	///
	/// Peer certificates are not available at this stage; see [`Connection::peer_identity()`].
	///
	/// This operation is cancel-safe.
	pub async fn handshake_data(&mut self) -> Result<crypto::HandshakeData, Error> {
		let conn = self.conn.as_ref().unwrap();
		kio::wait(|waiter| {
			let mut state = conn.state.lock();
			if let Err(err) = ready!(state.inner.poll_handshake_data(waiter)) {
				return Poll::Ready(Err(state.lost_as(err)));
			}
			let data = state.inner.handshake_data();
			Poll::Ready(data.ok_or_else(|| state.lost()))
		})
		.await
	}

	/// The connection before its handshake completes, for a server to send 0.5-RTT data
	///
	/// What a server writes through it goes out under its 1-RTT keys, in its first flight when
	/// written before the driver sends that, so the client holds it once its handshake completes.
	/// Nothing the client sends arrives sooner: its streams ride 1-RTT packets sent with its
	/// Finished, as kuic accepts no 0-RTT. Peer certificates still arrive with handshake
	/// completion, which [`Connection::established`] awaits.
	pub fn into_half_rtt(mut self) -> Connection {
		Connection(self.conn.take().expect("used after yielding Ready"))
	}

	/// The peer's UDP address
	///
	/// Will panic if called after `poll` has returned `Ready`.
	pub fn remote_address(&self) -> SocketAddr {
		let conn_ref: &ConnectionRef = self.conn.as_ref().expect("used after yielding Ready");
		conn_ref.state.lock().inner.remote_address()
	}

	/// Panic while holding the state, as a driver bug would.
	///
	/// The driver reaches it on its next poll: its first, as it has not run yet, or its timer.
	#[cfg(test)]
	pub(super) fn poison(&self) {
		let conn = self.conn.as_ref().expect("used after yielding Ready");
		let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let _guard = conn.state.lock();
			panic!("injected");
		}));
	}
}

impl Future for Connecting {
	type Output = Result<Connection, Error>;
	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = &mut *self;
		let connected = ready!(this.park.poll(cx, |waiter| poll_established(
			waiter,
			this.conn.as_ref().expect("used after yielding Ready")
		)));
		let conn = this.conn.take().unwrap();
		Poll::Ready(connected.map(|()| Connection(conn)))
	}
}

fn poll_established(waiter: &kio::Waiter, conn: &ConnectionRef) -> Poll<Result<(), Error>> {
	let mut state = conn.state.lock();
	let connected = ready!(state.inner.poll_connected(waiter));
	Poll::Ready(connected.map_err(|err| state.lost_as(err)))
}

/// A future that drives protocol logic for a connection
///
/// This future handles the protocol logic for a single connection, routing events from the
/// `Connection` API object to the `Endpoint` task and the related stream-related interfaces.
/// It also keeps track of outstanding timeouts for the `Connection`.
///
/// If the connection encounters an error condition, this future will yield an error. It will
/// terminate (yielding `Ok(())`) if the connection was closed without error. Unlike other
/// connection-related futures, this waits for the draining period to complete to ensure that
/// packets still in flight from the peer are handled gracefully.
#[must_use = "connection drivers must be spawned for their connections to function"]
#[derive(Debug)]
struct ConnectionDriver {
	/// Not a [`ConnectionRef`], which counts the application's handles
	conn: Arc<ConnectionInner>,
	span: Span,
	/// Holds the waiter `poll_transmit` parks on, which the application's calls wake
	park: kio::Park,
}

impl ConnectionDriver {
	fn new(conn: Arc<ConnectionInner>) -> Self {
		let span = {
			let conn = &mut conn.state.lock();
			info_span!("drive", cid = %conn.inner.orig_dst_cid())
		};

		Self {
			conn,
			span,
			park: kio::Park::default(),
		}
	}
}

impl Future for ConnectionDriver {
	type Output = Result<(), io::Error>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		this.park.poll(cx, |waiter| {
			let cx = &mut waiter.context();
			let conn = &mut *this.conn.state.lock();
			let _guard = this.span.enter();
			// Every packet this poll opens or seals pays one DIT toggle rather than one per rind call.
			let _dit = moq_crypto::cpu::Dit::hold();

			let events = conn.process_conn_events(cx);
			conn.remote.update(|| conn.inner.remote_address());
			if let Err(e) = events {
				conn.terminate(e);
				return Poll::Ready(Ok(()));
			}
			// A new target waits for the next poll: probing only resends data in flight, so it has
			// nothing to send until a write or an ACK polls anyway. A controller that never probes
			// ignores it.
			conn.inner
				.set_probe_target(this.conn.shared.probe.target().as_bps() / 8);
			let mut keep_going = conn.drive_transmit(waiter, cx).inspect_err(|_| {
				// Transmit failed, so close the connection and clean state before returning the error.
				if !conn.inner.is_closed() {
					conn.implicit_close();
				}
			})?;
			// If a timer expires, there might be more to transmit. When we transmit something, we
			// might need to reset a timer. Hence, we must loop until neither happens.
			if conn.drive_timer(cx) {
				// Path validation can time out and revert to the previous address.
				conn.remote.update(|| conn.inner.remote_address());
				keep_going = true;
			}
			conn.forward_endpoint_events();

			// Every datagram sent or received passes through this poll.
			record(&this.conn.shared.wire, &conn.inner.stats());

			// A local close still reaches a driver whose socket holds output back, which skips
			// `poll_transmit` and so parks nothing there, to re-arm the timer for its closing
			// period. Waiting on the close consumes no transmit.
			conn.check_lost(waiter);
			if !conn.inner.is_drained() {
				// Otherwise `poll_transmit` parked the waiter for the application's next call, and the
				// ingress channel, the timer, and the socket hold the context.
				if keep_going {
					// If the connection hasn't processed all tasks, schedule it again
					cx.waker().wake_by_ref();
				}
				return Poll::Pending;
			}
			// A close kuic never managed to send (the server's anti-amplification limit can
			// withhold it) is published here too.
			let reason = conn.inner.error().cloned();
			conn.publish(reason.expect("drained connections always have an error"));
			Poll::Ready(Ok(()))
		})
	}
}

impl Drop for ConnectionDriver {
	fn drop(&mut self) {
		// Nothing drives the connection anymore, so no close goes out and no timer fires: publish
		// its end now rather than leave every waiter hanging. After a normal end it is already
		// published, and this keeps it. The endpoint hears the end too, since the application can
		// hold the connection long after, and an endpoint closing meanwhile would wait on it.
		if let Some(mut conn) = self.conn.state.lock_for_drop() {
			match conn.inner.error().cloned() {
				Some(reason) => conn.publish(reason),
				None => conn.terminate(internal("connection driver stopped")),
			}
			conn.report_drained();
		} else if let Some(mut conn) = self.conn.state.poisoned() {
			// A panic poisoned the state: fail every waiter, so it reaches the poisoned lock.
			conn.terminate(internal("connection driver panicked"));
			conn.report_drained();
		}
	}
}

fn internal(reason: &str) -> Error {
	Error::TransportError(TransportError::new(
		TransportErrorCode::INTERNAL_ERROR,
		reason.to_string(),
	))
}

/// A connection as its endpoint sees it: enough to say why it has not stopped being active,
/// without keeping it alive or waiting on it.
#[derive(Clone, Debug)]
pub(crate) struct Watch(std::sync::Weak<ConnectionInner>);

impl Watch {
	pub(crate) fn observed_address(&self) -> Option<SocketAddr> {
		let conn = self.0.upgrade()?;
		conn.state.lock().inner.observed_address()
	}

	pub(crate) fn poll_observed_address(
		&self,
		waiter: &kio::Waiter,
		previous: Option<SocketAddr>,
	) -> Poll<Option<SocketAddr>> {
		let Some(conn) = self.0.upgrade() else {
			return Poll::Ready(None);
		};
		conn.state
			.lock()
			.inner
			.poll_observed_address(waiter, previous)
			.map(Result::ok)
	}

	/// Whether the connection or its driver is still around.
	pub(crate) fn is_live(&self) -> bool {
		self.0.strong_count() > 0
	}

	/// Close the connection now, unless it is gone, and wait until its close is on the
	/// socket, or until it ended otherwise.
	///
	/// The close is issued by this call, not on the future's first poll.
	pub(crate) fn close(&self, error_code: VarInt, reason: &str) -> impl Future<Output = ()> + Send + use<> {
		let conn = self.0.upgrade();
		if let Some(conn) = &conn {
			conn.state.lock().close(error_code, reason.to_string());
		}
		kio::wait(move |waiter| {
			let Some(conn) = &conn else {
				return Poll::Ready(());
			};
			let mut state = conn.state.lock();
			if state.closed.is_some() {
				return Poll::Ready(());
			}
			waiter.register(&mut state.closed_waiters);
			Poll::Pending
		})
	}

	/// Where the connection stands, or why that cannot be said
	pub(crate) fn describe(&self) -> String {
		let Some(conn) = self.0.upgrade() else {
			return "dropped: neither a handle nor its driver is left".to_string();
		};
		let Some(state) = conn.state.try_lock() else {
			return "its state is held or poisoned".to_string();
		};
		let now = Instant::now();
		format!(
			"{:?} closed={} drained={} owes_close={} error={:?} next_timer_in={:?} last_polled_ago={:?} \
			 close_event_seen={} drained_reported={} buffered_transmit={}",
			state.inner,
			state.inner.is_closed(),
			state.inner.is_drained(),
			state.inner.owes_close(),
			state.inner.error(),
			state.inner.poll_timeout().map(|at| at.saturating_duration_since(now)),
			state.last_polled.map(|at| now.saturating_duration_since(at)),
			state.close_seen,
			state.endpoint_events.is_none(),
			state.buffered_transmit.is_some(),
		)
	}
}

/// A QUIC connection.
///
/// If all references to a connection (including every clone of the `Connection` handle, streams of
/// incoming streams, and the various stream types) have been dropped, then the connection will be
/// automatically closed with an `error_code` of 0 and an empty `reason`. You can also close the
/// connection explicitly by calling [`Connection::close()`].
///
/// Closing the connection immediately abandons efforts to deliver data to the peer.  Upon
/// receiving CONNECTION_CLOSE the peer *may* drop any stream data not yet delivered to the
/// application. [`Connection::close()`] describes in more detail how to gracefully close a
/// connection without losing application data.
///
/// May be cloned to obtain another handle to the same connection.
///
/// [`Connection::close()`]: Connection::close
#[derive(Debug, Clone)]
pub struct Connection(ConnectionRef);

impl Connection {
	/// Open a new outgoing unidirectional stream, scheduled by `options`.
	///
	/// Streams are cheap and instantaneous to open unless blocked by flow control. As a
	/// consequence, the peer won't be notified that a stream has been opened until the stream is
	/// actually used.
	///
	/// # Panics
	/// - when `options.group` belongs to another connection
	#[kio::wrapper]
	pub fn poll_open_uni(&self, waiter: &kio::Waiter, options: send::Options<'_>) -> Poll<Result<send::Stream, Error>> {
		let (conn, id) = ready!(poll_open(waiter, &self.0, options, Dir::Uni))?;
		Poll::Ready(Ok(send::Stream::new(conn, id)))
	}

	/// Open a send group at `priority`, for streams and datagrams to join with [`send::Options`]
	/// or [`send::Stream::set_group`].
	pub fn send_group(&self, priority: i64) -> send::Group {
		send::Group::new(self.0.0.clone(), priority)
	}

	/// Open a new outgoing bidirectional stream, its sending half scheduled by `options`.
	///
	/// Streams are cheap and instantaneous to open unless blocked by flow control. As a
	/// consequence, the peer won't be notified that a stream has been opened until the stream is
	/// actually used. Calling [`open_bi()`] then waiting on the [`recv::Stream`] without writing
	/// anything to [`send::Stream`] will never succeed.
	///
	/// [`open_bi()`]: crate::quic::driver::connection::Connection::open_bi
	///
	/// # Panics
	/// - when `options.group` belongs to another connection
	#[kio::wrapper]
	pub fn poll_open_bi(
		&self,
		waiter: &kio::Waiter,
		options: send::Options<'_>,
	) -> Poll<Result<(send::Stream, recv::Stream), Error>> {
		let (conn, id) = ready!(poll_open(waiter, &self.0, options, Dir::Bi))?;
		Poll::Ready(Ok((send::Stream::new(conn.clone(), id), recv::Stream::new(conn, id))))
	}

	/// The next incoming unidirectional stream.
	///
	/// # Cancel safety
	///
	/// This method is cancellation safe. If this does not resolve, no streams were consumed.
	#[kio::wrapper]
	pub fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<recv::Stream, Error>> {
		let (conn, id) = ready!(poll_accept(waiter, &self.0, Dir::Uni))?;
		Poll::Ready(Ok(recv::Stream::new(conn, id)))
	}

	/// The next incoming bidirectional stream.
	///
	/// **Important Note**: The `Connection` that calls [`open_bi()`] must write to its [`send::Stream`]
	/// before the other `Connection` is able to `accept_bi()`. Calling [`open_bi()`] then
	/// waiting on the [`recv::Stream`] without writing anything to [`send::Stream`] will never succeed.
	///
	/// [`accept_bi()`]: crate::quic::driver::connection::Connection::accept_bi
	/// [`open_bi()`]: crate::quic::driver::connection::Connection::open_bi
	///
	/// # Cancel safety
	///
	/// This method is cancellation safe. If this does not resolve, no streams were consumed.
	#[kio::wrapper]
	pub fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(send::Stream, recv::Stream), Error>> {
		let (conn, id) = ready!(poll_accept(waiter, &self.0, Dir::Bi))?;
		Poll::Ready(Ok((send::Stream::new(conn.clone(), id), recv::Stream::new(conn, id))))
	}

	/// Ask the peer to end every stream it may still send on, except `keep`, and wait until it
	/// has, as [`kuic::connection::Connection::poll_quiesce`] does.
	pub(crate) fn poll_quiesce(
		&self,
		waiter: &kio::Waiter,
		code: VarInt,
		keep: &[StreamId],
	) -> Poll<Result<(), Error>> {
		let mut state = self.0.state.lock();
		match ready!(state.inner.poll_quiesce(waiter, code, keep)) {
			Ok(()) => Poll::Ready(Ok(())),
			Err(err) => Poll::Ready(Err(state.lost_as(err))),
		}
	}

	/// Give up a quiesce that is not ready, as
	/// [`kuic::connection::Connection::abandon_quiesce`] does.
	pub(crate) fn abandon_quiesce(&self, code: VarInt, keep: &[StreamId]) {
		self.0.state.lock().inner.abandon_quiesce(code, keep);
	}

	/// Receive an application datagram
	///
	/// # Cancel safety
	///
	/// This method is cancellation safe. If this does not resolve, no datagrams were consumed.
	pub fn recv_datagram(&self) -> impl Future<Output = Result<Bytes, Error>> + '_ {
		kio::wait(|waiter| self.poll_recv_datagram(waiter))
	}

	/// Receive the next datagram, draining what arrived before the connection closed.
	pub fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		let mut state = self.0.state.lock();
		let datagram = ready!(state.inner.datagrams().poll_recv(waiter));
		Poll::Ready(datagram.map_err(|err| state.lost_as(err)))
	}

	/// Ready once the handshake completes, at once for a connection a [`Connecting`] yielded, or
	/// with the error that ended it first.
	#[kio::wrapper]
	pub fn poll_established(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		poll_established(waiter, &self.0)
	}

	/// The error the connection closed with, for any reason.
	///
	/// A local close resolves this only once the driver has sent its CONNECTION_CLOSE, so a caller
	/// may stop the runtime the moment it resolves and the peer still hears the close.
	///
	/// Despite the return type's name, closed connections are often not an error condition at the
	/// application layer. Cases that might be routine include [`Error::LocallyClosed`]
	/// and [`Error::ApplicationClosed`].
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		let mut state = self.0.state.lock();
		if let Some(err) = &state.closed {
			return Poll::Ready(err.clone());
		}
		waiter.register(&mut state.closed_waiters);
		Poll::Pending
	}

	/// Whether the connection is closed, and why.
	///
	/// The close_reason is always set to `Some(Error)` when a socket is
	/// closed; whether it was closed manually by calling [`Connection::close()`] or due to
	/// an internal error (such as an idle timeout or the peer closing the
	/// connection). Unlike [`closed`](Self::closed), a local close counts from the moment it
	/// was asked for.
	///
	/// Note: when the connection is closed, `connection.close_reason().is_some()` will always be true.
	pub fn close_reason(&self) -> Option<Error> {
		self.0.state.lock().error()
	}

	/// Close the connection immediately.
	///
	/// Pending operations will fail immediately with [`Error::LocallyClosed`]. No
	/// more data is sent to the peer and the peer may drop buffered data upon receiving
	/// the CONNECTION_CLOSE frame.
	///
	/// `error_code` and `reason` are not interpreted, and are provided directly to the peer.
	/// The first close stands: once the endpoint began closing, the peer gets its close instead.
	///
	/// `reason` will be truncated to fit in a single packet with overhead; to improve odds that it
	/// is preserved in full, it should be kept under 1KiB.
	///
	/// # Gracefully closing a connection
	///
	/// Only the peer last receiving application data can be certain that all data is
	/// delivered. The only reliable action it can then take is to close the connection,
	/// potentially with a custom error code. The delivery of the final CONNECTION_CLOSE
	/// frame is very likely if both endpoints stay online long enough, and
	/// [`Endpoint::close()`](crate::quic::driver::endpoint::Endpoint::close) waits for it. Otherwise, the
	/// remote peer will time out the connection, provided that the idle timeout is not
	/// disabled.
	///
	/// The sending side can not guarantee all stream data is delivered to the remote
	/// application. It only knows the data is delivered to the QUIC stack of the remote
	/// endpoint. Once the local side sends a CONNECTION_CLOSE frame in response to calling
	/// [`close()`] the remote endpoint may drop any data it received but is as yet
	/// undelivered to the application, including data that was acknowledged as received to
	/// the local endpoint.
	///
	/// [`close()`]: Connection::close
	pub fn close(&self, error_code: VarInt, reason: &str) {
		let conn = &mut *self.0.state.lock();
		conn.close(error_code, reason.to_string());
	}

	/// Close from a handle destructor without panicking on a poisoned state lock.
	pub(crate) fn close_for_drop(&self, error_code: VarInt, reason: &str) {
		let Some(mut conn) = self.0.state.lock_for_drop() else {
			return;
		};
		conn.close(error_code, reason.to_owned());
	}

	/// Transmit `data` as an unreliable application datagram, scheduled by `options`
	///
	/// Application datagrams are a low-level primitive. They may be lost or delivered out of order,
	/// and `data` must both fit inside a single QUIC packet and be smaller than the maximum
	/// dictated by the peer.
	///
	/// The datagram is scheduled like one of its group's streams at its priority, or among the
	/// ungrouped streams without a group. Sending never blocks: a full buffer drops the oldest
	/// datagram of the lowest-priority group, see [`kuic::connection::Datagrams::send`]. A header chained
	/// in front of a [`Bytes`] payload costs no copy of the payload.
	///
	/// # Panics
	/// - when `options.group` belongs to another connection
	pub fn send_datagram(&self, data: impl Buf, options: send::Options<'_>) -> Result<(), datagram::Error> {
		let options = options.to_quic(&self.0.0);
		let conn = &mut *self.0.state.lock();
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
		match conn.inner.datagrams().send(data, options) {
			Ok(()) => Ok(()),
			Err(kuic::datagram::Error::TooLarge) => Err(datagram::Error::TooLarge),
			Err(kuic::datagram::Error::Unsupported) => Err(datagram::Error::Unsupported),
			Err(kuic::datagram::Error::ConnectionLost) => Err(datagram::Error::Connection(conn.lost())),
			// kuic may add reasons; each must be mapped here explicitly, never folded into another.
			Err(err) => panic!("unmapped kuic datagram error: {err:?}"),
		}
	}

	/// Wait until a datagram sent with `options` would find little queued ahead of it, as
	/// [`kuic::connection::Datagrams::poll_ready`] does.
	///
	/// # Panics
	/// - when `options.group` belongs to another connection
	pub(crate) fn poll_datagram_ready(
		&self,
		waiter: &kio::Waiter,
		options: send::Options<'_>,
	) -> Poll<Result<(), Error>> {
		let options = options.to_quic(&self.0.0);
		let mut state = self.0.state.lock();
		let ready = ready!(state.inner.datagrams().poll_ready(waiter, options));
		Poll::Ready(ready.map_err(|err| state.lost_as(err)))
	}

	/// Compute the maximum size of datagrams that may be passed to [`send_datagram()`].
	///
	/// Returns `None` if datagrams are unsupported by the peer or disabled locally.
	///
	/// This may change over the lifetime of a connection according to variation in the path MTU
	/// estimate. The peer can also enforce an arbitrarily small fixed limit, but if the peer's
	/// limit is large this is guaranteed to be a little over a kilobyte at minimum.
	///
	/// Not necessarily the maximum size of received datagrams.
	///
	/// [`send_datagram()`]: Connection::send_datagram
	pub fn max_datagram_size(&self) -> Option<usize> {
		self.0.state.lock().inner.datagrams().max_size()
	}

	/// The peer's UDP address
	///
	/// If [`kuic::server::Config::migration`] is `true`, clients may change addresses at will, e.g. when
	/// switching to a cellular internet connection.
	pub fn remote_address(&self) -> SocketAddr {
		self.0.state.lock().inner.remote_address()
	}

	#[cfg(test)]
	pub(super) fn orig_dst_cid(&self) -> kuic::ConnectionId {
		self.0.state.lock().inner.orig_dst_cid()
	}

	pub(crate) fn remote_addr_handle(&self) -> crate::server::RemoteAddr {
		let mut state = self.0.state.lock();
		let current = state.inner.remote_address();
		state.remote.observe(current)
	}

	pub(crate) fn watch(&self) -> Watch {
		Watch(Arc::downgrade(&self.0.0))
	}

	/// Our address as reported by the peer on the handshake path, if any.
	pub fn observed_address(&self) -> Option<SocketAddr> {
		self.0.state.lock().inner.observed_address()
	}

	/// Wait for the peer to report an address different from `previous`.
	pub async fn observed_address_changed(&self, previous: Option<SocketAddr>) -> Result<SocketAddr, Error> {
		kio::wait(|waiter| self.poll_observed_address(waiter, previous)).await
	}

	/// Poll for an address different from `previous`, draining the last change before close.
	pub fn poll_observed_address(
		&self,
		waiter: &kio::Waiter,
		previous: Option<SocketAddr>,
	) -> Poll<Result<SocketAddr, Error>> {
		let mut state = self.0.state.lock();
		let result = ready!(state.inner.poll_observed_address(waiter, previous));
		Poll::Ready(result.map_err(|err| state.lost_as(err)))
	}

	/// Current best estimate of this connection's latency (round-trip-time)
	pub fn rtt(&self) -> Duration {
		self.0.state.lock().inner.rtt()
	}

	/// Minimum measured round trip over the last 60 seconds on the data path.
	pub fn min_rtt(&self) -> Option<Duration> {
		self.0.state.lock().inner.min_rtt()
	}

	/// Returns connection statistics
	pub fn stats(&self) -> Stats {
		self.0.state.lock().inner.stats()
	}

	/// Whether a reset still delivers its prefix to the peer's reader: the peer accepts
	/// RESET_STREAM_AT.
	pub(crate) fn reset_stream_at(&self) -> bool {
		self.0.state.lock().inner.reset_stream_at()
	}

	/// The receive windows now in force: the connection's, and the most one stream holds.
	pub(crate) fn receive_window(&self) -> moq_net::transport::ReceiveWindow {
		let state = self.0.state.lock();
		moq_net::transport::ReceiveWindow::new(
			Some(state.inner.receive_window()),
			state.inner.stream_receive_window().get(),
		)
	}

	/// The state the driver keeps, which outlives the last handle
	#[cfg(test)]
	pub(crate) fn inner(&self) -> Arc<ConnectionInner> {
		self.0.0.clone()
	}

	/// Whether kuic still holds the send stream's state alongside any terminal result
	#[cfg(test)]
	pub(crate) fn has_send_stream(&self, id: StreamId) -> bool {
		self.0.state.lock().inner.send_stream(id).priority().is_ok()
	}

	/// What the endpoint hears after this connection reports that it drained, while kuic closes and
	/// drains it too
	#[cfg(test)]
	pub(crate) fn heard_from_drained(&self) -> Vec<EndpointEvent> {
		let mut state = self.0.state.lock();
		state.forward_endpoint_events();
		let (events, mut heard) = mpsc::unbounded_channel();
		let endpoint = state.endpoint_events.replace(events);
		state.report_drained();
		assert!(heard.try_recv().is_ok_and(|(_, event)| event.is_drained()));

		let now = Instant::now();
		state.inner.close(now, 0u32.into(), String::new());
		state
			.inner
			.handle_timeout(now.saturating_add(Duration::from_secs(3600)));
		assert!(state.inner.is_drained());
		state.forward_endpoint_events();

		// The endpoint itself still has to hear
		state.endpoint_events = endpoint;
		std::iter::from_fn(|| heard.try_recv().ok())
			.map(|(_, event)| event)
			.collect()
	}

	/// Whether send stream `id` was released, so kuic no longer keeps how it ended
	#[cfg(test)]
	pub(crate) fn send_released(&self, id: StreamId) -> bool {
		let mut state = self.0.state.lock();
		state.inner.send_stream(id).stopped().is_err()
	}

	/// The wire counters the driver updates as it sends and receives.
	pub(crate) fn wire(&self) -> moq_net::transport::Wire {
		self.0.shared.wire.clone()
	}

	/// The target the driver probes up to, or `None` while the congestion controller cannot probe.
	pub(crate) fn probe(&self) -> Option<moq_net::transport::Probe> {
		let probes = self.0.state.lock().inner.bandwidth_probes();
		probes.then(|| self.0.shared.probe.clone())
	}

	/// Parameters negotiated during the handshake
	///
	/// Guaranteed to return `Some` on fully established connections or after
	/// [`Connecting::handshake_data()`] succeeds.
	pub fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		self.0.state.lock().inner.handshake_data()
	}

	/// The certificate chain the peer presented, end entity first, if it presented one
	///
	/// For custom asynchronous validation (e.g. checking a certificate against an external
	/// database), call this after awaiting [`Connecting`] and use [`close()`][Self::close] to
	/// reject untrusted peers.
	pub fn peer_identity(&self) -> Option<Vec<CertificateDer<'static>>> {
		self.0.state.lock().inner.peer_identity()
	}

	/// A stable identifier for this connection
	///
	/// Peer addresses and connection IDs can change, but this value will remain
	/// fixed for the lifetime of the connection.
	pub fn stable_id(&self) -> usize {
		self.0.stable_id()
	}

	/// See [`kuic::connection::Connection::set_limits`]
	pub fn set_limits(&self, limits: kuic::Limits) -> Result<(), kuic::LimitsError> {
		self.0.state.lock().inner.set_limits(limits)
	}

	/// Run congestion control with controllers `factory` builds from now on; see
	/// [`kuic::connection::Connection::set_congestion`]
	///
	/// moq-net reads whether the connection probes once, when a session starts: a swap after
	/// that leaves the probe level the session advertised unchanged, though kuic ignores the
	/// peer's probe target under a controller that doesn't probe.
	pub fn set_congestion(&self, factory: Arc<dyn kongest::Factory + Send + Sync>) {
		self.0.state.lock().inner.set_congestion(Instant::now(), factory);
	}

	/// See [`kuic::connection::Connection::poll_stale`]
	pub fn poll_stale(&self, waiter: &kio::Waiter, stale: bool) -> Poll<bool> {
		self.0.state.lock().inner.poll_stale(waiter, stale)
	}
}

/// Open a stream in `dir`, or wait for the peer's stream limit and our own to allow another
fn poll_open(
	waiter: &kio::Waiter,
	conn: &ConnectionRef,
	options: send::Options<'_>,
	dir: Dir,
) -> Poll<Result<(ConnectionRef, StreamId), Error>> {
	let options = options.to_quic(&conn.0);
	let mut state = conn.state.lock();
	let id = match ready!(state.inner.streams().poll_open(waiter, dir, options)) {
		Ok(id) => id,
		Err(err) => return Poll::Ready(Err(state.lost_as(err))),
	};
	drop(state); // Release the lock so clone can take it
	Poll::Ready(Ok((conn.clone(), id)))
}

/// Accept the peer's next stream in `dir`, or wait for one
fn poll_accept(waiter: &kio::Waiter, conn: &ConnectionRef, dir: Dir) -> Poll<Result<(ConnectionRef, StreamId), Error>> {
	let mut state = conn.state.lock();
	// kuic yields the streams received before checking for the connection error, so they,
	// which are necessarily finite, drain from a closed connection.
	let id = match ready!(state.inner.streams().poll_accept(waiter, dir)) {
		Ok(id) => id,
		Err(err) => return Poll::Ready(Err(state.lost_as(err))),
	};
	drop(state); // Release the lock so clone can take it
	Poll::Ready(Ok((conn.clone(), id)))
}

#[derive(Debug)]
pub(crate) struct ConnectionRef(pub(crate) Arc<ConnectionInner>);

impl ConnectionRef {
	pub(crate) fn stable_id(&self) -> usize {
		&*self.0 as *const _ as usize
	}
}

impl Clone for ConnectionRef {
	fn clone(&self) -> Self {
		self.shared.ref_count.fetch_add(1, Ordering::Relaxed);
		Self(self.0.clone())
	}
}

impl Drop for ConnectionRef {
	fn drop(&mut self) {
		if self.shared.ref_count.fetch_sub(1, Ordering::Relaxed) > 1 {
			return;
		}

		let Some(mut conn) = self.state.lock_for_drop() else {
			return;
		};

		if !conn.inner.is_closed() {
			// If the driver is alive, it's just it and us, so we'd better shut it down. If it's
			// not, we can't do any harm. If there were any streams being opened, then either
			// the connection will be closed for an unrelated reason or a fresh reference will
			// be constructed for the newly opened stream.
			conn.implicit_close();
		}
		conn.inner.discard_unread();
	}
}

impl std::ops::Deref for ConnectionRef {
	type Target = ConnectionInner;
	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

#[derive(Debug)]
pub(crate) struct ConnectionInner {
	pub(crate) state: Mutex<State>,
	pub(crate) shared: Shared,
}

#[derive(Debug, Default)]
pub(crate) struct Shared {
	/// Number of live handles that can used to initiate or handle I/O; excludes the driver
	ref_count: AtomicUsize,
	/// Refreshed by every driver poll, so readers never wake the driver to sample.
	wire: moq_net::transport::Wire,
	/// The session's probe target, read by every driver poll and offered to moq-net while the
	/// congestion controller probes
	probe: moq_net::transport::Probe,
}

pub(crate) struct State {
	pub(crate) inner: kuic::connection::Connection,
	remote: kuic_sock::remote::Tracker,
	handle: ConnectionHandle,
	timer: Option<kio::clock::Sleep>,
	timer_deadline: Option<Instant>,
	conn_events: events::Receiver,
	/// The way to the endpoint, until it has been told this connection is drained, which it must
	/// hear exactly once and last.
	endpoint_events: Option<mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>>,
	/// The terminal error [`Connection::poll_closed`] reports, set once by the driver: kuic's
	/// reason, once any CONNECTION_CLOSE it owes is on the socket, or why the driver stopped,
	/// which kuic cannot take and so wins over its reason everywhere.
	///
	/// A latch of its own rather than kuic's `poll_closed`, which resolves a close before
	/// anything sent it.
	closed: Option<Error>,
	closed_waiters: kio::WaiterList,
	/// When the driver last ran, and whether the endpoint's close reached it, for a stall report
	last_polled: Option<Instant>,
	close_seen: bool,
	/// The endpoint's socket, sent through without keeping it open
	slot: Arc<Slot>,
	send_buffer: Vec<u8>,
	/// We buffer a transmit when the underlying I/O would block, with what it carries, classified
	/// against the MTU it was built for, and whether it carries the CONNECTION_CLOSE: a close
	/// that came after it leaves it an ordinary packet
	buffered_transmit: Option<(kuic::Transmit, Payload, bool)>,
}

impl State {
	fn new(
		inner: kuic::connection::Connection,
		handle: ConnectionHandle,
		endpoint_events: mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>,
		conn_events: events::Receiver,
		slot: Arc<Slot>,
	) -> Self {
		Self {
			inner,
			remote: Default::default(),
			handle,
			timer: None,
			timer_deadline: None,
			conn_events,
			endpoint_events: Some(endpoint_events),
			closed: None,
			closed_waiters: kio::WaiterList::new(),
			last_polled: None,
			close_seen: false,
			slot,
			send_buffer: Vec::new(),
			buffered_transmit: None,
		}
	}

	/// Send what kuic has, parking `waiter` until the application queues more once it has
	/// nothing, or `cx` on the socket once it is full
	fn drive_transmit(&mut self, waiter: &kio::Waiter, cx: &mut Context<'_>) -> io::Result<bool> {
		let now = Instant::now();
		self.last_polled = Some(now);
		let mut transmits = 0;

		let max_datagrams = self.slot.max_transmit_segments().min(MAX_TRANSMIT_SEGMENTS);

		loop {
			// Retry the last transmit, or get a new one.
			let (t, payload, closes) = match self.buffered_transmit.take() {
				Some(buffered) => buffered,
				None => {
					self.send_buffer.clear();
					self.send_buffer.reserve(self.inner.current_mtu() as usize);
					let owed = self.inner.owes_close();
					match self
						.inner
						.poll_transmit(waiter, now, max_datagrams, &mut self.send_buffer)
					{
						Poll::Ready(t) => {
							transmits += match t.segment_size {
								None => 1,
								Some(s) => t.size.div_ceil(s), // round up
							};
							// Classified now: black-hole detection may lower the MTU before a
							// blocked retry, which would mistake a data train for a probe.
							let payload = Payload::of(t.size, t.segment_size, self.inner.current_mtu());
							// This transmit carries the CONNECTION_CLOSE the loss owed.
							(t, payload, owed && !self.inner.owes_close())
						}
						Poll::Pending => break,
					}
				}
			};

			let len = t.size;
			match self
				.slot
				.poll_send(&udp_transmit(&t, &self.send_buffer[..len]), payload, cx)
			{
				Poll::Pending => {
					self.buffered_transmit = Some((t, payload, closes));
					return Ok(false);
				}
				// The datagram is lost, and kuic decides whether the connection survives it.
				Poll::Ready(Err(e)) if kuic_sock::udp::is_unreachable_err(&e) => {
					tracing::debug!(%e, "no route to the peer");
					self.inner.handle_unreachable();
				}
				Poll::Ready(Err(e)) => return Err(e),
				Poll::Ready(Ok(())) => {}
			}
			// The socket now has the CONNECTION_CLOSE.
			if closes && let Some(reason) = self.inner.error() {
				self.publish(reason.clone());
			}

			if transmits >= MAX_TRANSMIT_DATAGRAMS {
				// TODO: What isn't ideal here yet is that if we don't poll all
				// datagrams that could be sent we don't go into the `app_limited`
				// state and CWND continues to grow until we get here the next time.
				return Ok(true);
			}
		}

		Ok(false)
	}

	fn forward_endpoint_events(&mut self) {
		while let Some(event) = self.inner.poll_endpoint_events() {
			self.tell_endpoint(event);
		}
	}

	/// Send the endpoint `event`, which is the last one once it says the connection is drained
	fn tell_endpoint(&mut self, event: EndpointEvent) {
		let last = event.is_drained();
		if let Some(events) = &self.endpoint_events {
			// If the endpoint driver is gone, noop.
			let _ = events.send((self.handle, event));
		}
		if last {
			self.endpoint_events = None;
		}
	}

	/// Tell the endpoint this connection is done, unless it already heard so.
	///
	/// Nothing sends one later, so it frees the connection's slot and stops the endpoint's
	/// `close` waiting on it, even while the application still holds the handle.
	fn report_drained(&mut self) {
		self.tell_endpoint(EndpointEvent::drained());
	}

	/// If this returns `Err`, the endpoint is dead, so the driver should exit immediately.
	fn process_conn_events(&mut self, cx: &mut Context<'_>) -> Result<(), Error> {
		// A backlog the endpoint keeps refilling must not hold this worker (and the connection
		// lock) from the timer, the socket, and other tasks, as tokio's channel budget kept it.
		for _ in 0..IO_LOOP_BOUND {
			match self.conn_events.poll_recv(cx) {
				Poll::Ready(Some(ConnectionEvent::Rebind { allow_mtud })) => {
					self.inner.set_allow_mtud(allow_mtud);
					self.inner.local_address_changed();
				}
				Poll::Ready(Some(ConnectionEvent::Datagram(event) | ConnectionEvent::NewIdentifiers(event))) => {
					self.inner.handle_event(event);
				}
				Poll::Ready(Some(ConnectionEvent::Close { reason, error_code })) => {
					self.close_seen = true;
					self.close(error_code, reason);
				}
				Poll::Ready(None) => {
					return Err(Error::TransportError(TransportError::new(
						TransportErrorCode::INTERNAL_ERROR,
						"endpoint driver future was dropped".to_string(),
					)));
				}
				Poll::Pending => {
					return Ok(());
				}
			}
		}
		cx.waker().wake_by_ref();
		Ok(())
	}

	fn drive_timer(&mut self, cx: &mut Context<'_>) -> bool {
		let Some(deadline) = self.inner.poll_timeout() else {
			self.timer_deadline = None;
			return false;
		};

		// Use the clock rather than the async timer to detect expiry: Sleep::poll
		// respects Tokio's cooperative budget and can return Pending for elapsed
		// deadlines.
		let now = Instant::now();
		if now >= deadline {
			self.inner.handle_timeout(now);
			self.timer_deadline = None;
			return true;
		}

		match &mut self.timer {
			// Avoid resetting the timer when the deadline is unchanged.
			Some(delay) if self.timer_deadline != Some(deadline) => {
				delay.reset(deadline);
			}
			None => {
				self.timer = Some(kio::clock::sleep_until(deadline));
			}
			_ => {}
		}
		self.timer_deadline = Some(deadline);

		let delay = self.timer.as_mut().expect("timer must exist in this state");
		if Pin::new(delay).poll(cx).is_pending() {
			return false;
		}

		// The deadline elapsed in the window between the clock check and poll.
		self.inner.handle_timeout(Instant::now());
		self.timer_deadline = None;
		true
	}

	/// Why the connection was lost, if it was: the published reason, or kuic's
	pub(crate) fn error(&self) -> Option<Error> {
		self.closed.clone().or_else(|| self.inner.error().cloned())
	}

	/// Whether the connection was lost, without cloning why
	pub(crate) fn is_lost(&self) -> bool {
		self.closed.is_some() || self.inner.error().is_some()
	}

	/// The error handles report for a loss kuic reported as `err`
	fn lost_as(&self, err: Error) -> Error {
		self.closed.clone().unwrap_or(err)
	}

	/// Publish `reason` as the terminal error, unless one already is, waking every
	/// [`Connection::poll_closed`].
	fn publish(&mut self, reason: Error) {
		if self.closed.is_none() {
			self.closed = Some(reason);
			self.closed_waiters.wake();
		}
	}

	/// Publish a loss kuic recorded, parking `waiter` until it records one.
	///
	/// A loss that owes the peer a CONNECTION_CLOSE waits for `drive_transmit` to put it on the
	/// socket, including one held back for a full socket.
	fn check_lost(&mut self, waiter: &kio::Waiter) {
		if let Poll::Ready(reason) = self.inner.poll_closed(waiter)
			&& !self.inner.owes_close()
			&& !self.buffered_transmit.as_ref().is_some_and(|(_, _, closes)| *closes)
		{
			self.publish(reason);
		}
	}

	/// The error handles report for a loss kuic reported without a reason, as a stream's
	/// `ConnectionLost`
	pub(crate) fn lost(&self) -> Error {
		self.error().expect("kuic reported a loss without a reason")
	}

	/// Fail the connection for `reason`, which kuic did not see: the endpoint driver or this
	/// connection's driver went away
	///
	/// The reason is published to win over kuic's, unless a loss already was, and a local
	/// close makes kuic wake every waiter. The driver exits right after, so the close is never
	/// sent.
	fn terminate(&mut self, reason: Error) {
		let message = reason.to_string();
		self.publish(reason);
		self.inner.close(Instant::now(), 0u32.into(), message);
	}

	fn close(&mut self, error_code: VarInt, reason: String) {
		// The endpoint's close was sent before this one, so it is the first close and its code
		// and reason stand, though this driver may have yet to take it.
		let (error_code, reason) = match self.conn_events.close() {
			Some(endpoint) => {
				self.close_seen = true;
				endpoint
			}
			None => (error_code, reason),
		};
		// kuic fails pending operations now, with the close's own code and reason.
		self.inner.close(Instant::now(), error_code, reason);
	}

	/// Close for a reason other than the application's explicit request
	pub(crate) fn implicit_close(&mut self) {
		self.close(0u32.into(), String::new());
	}
}

impl Drop for State {
	fn drop(&mut self) {
		// Ensure the endpoint can tidy up
		self.report_drained();
	}
}

impl fmt::Debug for State {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("State").field("inner", &self.inner).finish()
	}
}

/// The maximum amount of datagrams which will be produced in a single `drive_transmit` call
///
/// This limits the amount of CPU resources consumed by datagram generation,
/// and allows other tasks (like receiving ACKs) to run in between.
const MAX_TRANSMIT_DATAGRAMS: usize = 20;

/// The maximum amount of datagrams that are sent in a single transmit
///
/// This can be lower than the maximum platform capabilities, to avoid excessive
/// memory allocations when calling `poll_transmit()`. Benchmarks have shown
/// that numbers around 10 are a good compromise.
const MAX_TRANSMIT_SEGMENTS: usize = 10;

/// Copy the connection's cumulative counters to its wire, which stats read without polling it.
fn record(wire: &moq_net::transport::Wire, stats: &kuic::connection::Stats) {
	wire.set_min_rtt(stats.min_rtt);
	wire.set_sent_bytes(stats.udp_tx.bytes);
	wire.set_received_bytes(stats.udp_rx.bytes);
	wire.set_lost_bytes(stats.path.lost_bytes);
	let credit = stats.send_credit;
	wire.set_credit_stalls(credit.stalls, credit.stalled);
	let held = stats.credit.held;
	wire.set_credit_held(held.readers, held.evicted);
	wire.set_congestion_blocked(stats.path.cwnd_blocked, stats.path.pacing_blocked);
}
