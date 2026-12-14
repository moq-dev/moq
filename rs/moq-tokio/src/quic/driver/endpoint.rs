//! The endpoint: one UDP socket, many connections.

use std::{
	collections::VecDeque,
	fmt,
	future::Future,
	io::{self, IoSliceMut},
	net::{SocketAddr, SocketAddrV6},
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

use bytes::BytesMut;
use kuic::{
	ConfigError, EndpointEvent, client,
	connection::Error as ConnectionError,
	endpoint::{ConnectionHandle, DatagramEvent, Received},
};
use kuic_sock::udp::{BATCH_SIZE, RecvMeta, is_msg_size_err};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::mpsc;
use tracing::{Instrument, Span};

pub use super::incoming::Incoming;
pub use crate::quic::driver::runtime::AsyncUdpSocket;
use crate::quic::driver::{
	ConnectionEvent, Duration, IO_LOOP_BOUND, Instant, RECV_TIME_BOUND, VarInt,
	connection::{Connecting, Watch},
	events,
	forward::Forward,
	mutex::Mutex,
	runtime::{Payload, Slot, wrap_udp_socket},
	udp_transmit,
	work_limiter::WorkLimiter,
};
pub use kuic::endpoint::{CidGenerator, Config, ConnectError};

/// How long [`Endpoint::close`] waits on its connections before it logs which ones.
///
/// A closing period is three PTOs, so a close this slow is not a peer that is merely slow to answer.
pub(super) const CLOSE_STALL: Duration = Duration::from_secs(5);

/// The UDP socket an [`Endpoint`] runs on: a std [`UdpSocket`](std::net::UdpSocket), or an
/// [`AsyncUdpSocket`] of your own
#[derive(Debug)]
pub struct Socket(SocketKind);

#[derive(Debug)]
enum SocketKind {
	Std(std::net::UdpSocket),
	Custom(Box<dyn AsyncUdpSocket>),
}

impl Socket {
	/// Register the socket with the current tokio runtime
	fn into_async(self) -> io::Result<Box<dyn AsyncUdpSocket>> {
		match self.0 {
			SocketKind::Std(socket) => wrap_udp_socket(socket),
			SocketKind::Custom(socket) => Ok(socket),
		}
	}
}

impl From<std::net::UdpSocket> for Socket {
	fn from(socket: std::net::UdpSocket) -> Self {
		Self(SocketKind::Std(socket))
	}
}

impl From<Box<dyn AsyncUdpSocket>> for Socket {
	fn from(socket: Box<dyn AsyncUdpSocket>) -> Self {
		Self(SocketKind::Custom(socket))
	}
}

/// Why an [`Endpoint`] could not start or switch sockets
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The configuration is invalid.
	#[error("invalid config: {0}")]
	Config(#[from] ConfigError),
	/// The socket could not be registered or read.
	#[error("socket error: {0}")]
	Io(#[from] io::Error),
}

/// A QUIC endpoint.
///
/// An endpoint owns a single UDP socket, may host many connections, and may act as both client
/// and server for different connections. It releases the socket once the last handle drops
/// and its connections finish, or when [`close`](Self::close) completes.
///
/// May be cloned to obtain another handle to the same endpoint.
#[derive(Debug, Clone)]
pub struct Endpoint {
	pub(crate) inner: EndpointRef,
}

/// Observe an endpoint without keeping its socket or driver alive.
pub(crate) struct WeakEndpoint(std::sync::Weak<EndpointInner>);

impl WeakEndpoint {
	pub(crate) fn upgrade(&self) -> Option<Endpoint> {
		let inner = self.0.upgrade()?;
		inner.ref_count.fetch_add(1, Ordering::Relaxed);
		Some(Endpoint {
			inner: EndpointRef(inner),
		})
	}
}

impl Endpoint {
	pub(crate) fn downgrade(&self) -> WeakEndpoint {
		WeakEndpoint(Arc::downgrade(&self.inner.0))
	}

	/// Run an endpoint on `socket`, serving incoming connections if [`Config::server`] is set
	///
	/// The endpoint's tasks run on the caller's tokio runtime, else moq-tokio's fallback. With
	/// the `test-support` feature, an endpoint made inside `kio::clock::sim::run` runs them on the simulator.
	pub fn new(config: Config, socket: impl Into<Socket>) -> Result<Self, Error> {
		Self::start(config, socket.into(), None)
	}

	/// [`new`](Self::new), forwarding each packet whose QUIC-LB server ID names another server
	/// and accepting the packets those servers forward here.
	pub(crate) fn forwarding(config: Config, socket: impl Into<Socket>, forward: Forward) -> Result<Self, Error> {
		Self::start(config, socket.into(), Some(forward))
	}

	fn start(config: Config, socket: Socket, forward: Option<Forward>) -> Result<Self, Error> {
		let runtime = crate::runtime::Spawner::current();
		let socket = socket.into_async()?;
		let addr = socket.local_addr()?;
		let allow_mtud = !socket.may_fragment();
		let max_receive_segments = socket.max_receive_segments();
		let max_udp_payload_size = config.max_udp_payload_size;
		let rc = EndpointRef::new(
			Slot::new(socket),
			kuic::endpoint::Endpoint::new(config, allow_mtud)?,
			addr,
			max_udp_payload_size,
			max_receive_segments,
			runtime.clone(),
			forward,
		);
		let driver = EndpointDriver(rc.clone(), None);
		runtime.spawn(
			async {
				if let Err(e) = driver.await {
					tracing::error!("I/O error: {}", e);
				}
			}
			.instrument(Span::current()),
		);
		Ok(Self { inner: rc })
	}

	/// Get the next incoming connection attempt from a client
	///
	/// Yields [`Incoming`]s, or `None` if the endpoint is [`close`](Self::close)d.
	/// Call [`Incoming::accept`] and await its [`Connecting`] to finish the handshake.
	pub fn accept(&self) -> impl Future<Output = Option<Incoming>> + '_ {
		kio::wait(|waiter| self.poll_accept(waiter))
	}

	/// Get the next incoming connection attempt, or `None` once the endpoint closes.
	pub fn poll_accept(&self, waiter: &kio::Waiter) -> Poll<Option<Incoming>> {
		let mut endpoint = self.inner.state.lock();
		// Leaving `Running` refuses or ignores every queued attempt, and queues no new one.
		if !endpoint.recv_state.connections.lifecycle.is_running() {
			return Poll::Ready(None);
		}
		if let Some(incoming) = endpoint.recv_state.incoming.pop_front() {
			// A handed-out attempt no longer holds off `wait_all_draining`, and refusing,
			// ignoring, or dropping it sends no event that would wake the waiter later.
			if endpoint.all_draining() {
				endpoint.all_draining_waiters.wake();
			}
			// Release the mutex lock on endpoint so cloning it doesn't deadlock
			drop(endpoint);
			let incoming = Incoming::new(incoming, self.inner.clone());
			return Poll::Ready(Some(incoming));
		}
		waiter.register(&mut endpoint.incoming_waiters);
		Poll::Pending
	}

	/// Connect to `addr`, verifying it as `server_name`
	///
	/// `server_name` must be covered by the certificate presented by the server. This prevents a
	/// connection from being intercepted by an attacker with a valid certificate for some other
	/// server.
	///
	/// May fail immediately due to configuration errors, or in the future if the connection could
	/// not be established.
	pub fn connect(
		&self,
		config: &client::Config,
		addr: SocketAddr,
		server_name: &str,
	) -> Result<Connecting, ConnectError> {
		let mut endpoint = self.inner.state.lock();
		if !endpoint.recv_state.connections.lifecycle.is_running() {
			return Err(ConnectError::EndpointStopping);
		}
		if addr.is_ipv6() && !endpoint.ipv6 {
			return Err(ConnectError::InvalidRemoteAddress(addr));
		}
		let addr = if endpoint.ipv6 {
			SocketAddr::V6(ensure_ipv6(addr))
		} else {
			addr
		};

		let dial = kuic::endpoint::Dial {
			config,
			remote: addr,
			server_name,
		};
		let (ch, conn) = endpoint.inner.connect(Instant::now(), dial)?;
		let slot = self.inner.slot.clone();
		Ok(endpoint
			.recv_state
			.connections
			.insert(ch, conn, slot, &self.inner.runtime))
	}

	/// Switch to a new UDP socket
	///
	/// Allows the endpoint's address to be updated live, affecting all active connections. Incoming
	/// connections and connections to servers unreachable from the new address will be lost.
	///
	/// On error, the old UDP socket is retained. Only tests switch sockets: on a closed endpoint
	/// this would bind a port that nothing reads.
	#[cfg(test)]
	pub(crate) fn rebind(&self, socket: impl Into<Socket>) -> Result<(), Error> {
		let socket = socket.into().into_async()?;
		let addr = socket.local_addr()?;
		let mut inner = self.inner.state.lock();
		inner.prev_socket = self.inner.slot.replace(socket);
		inner.local_addr = addr;
		inner.ipv6 = addr.is_ipv6();

		// Update connection socket references
		for sender in inner.recv_state.connections.senders.values() {
			// Ignoring errors from dropped connections
			let _ = sender.send(ConnectionEvent::Rebind);
		}
		if let Some(driver) = inner.driver.take() {
			// Ensure the driver can register for wake-ups from the new socket
			driver.wake();
		}

		Ok(())
	}

	/// Get the local `SocketAddr` the underlying socket is bound to
	pub fn local_addr(&self) -> SocketAddr {
		self.inner.state.lock().local_addr
	}

	/// Whether the endpoint still accepts new dials.
	pub(crate) fn is_running(&self) -> bool {
		let endpoint = self.inner.state.lock();
		endpoint.recv_state.connections.lifecycle.is_running()
	}

	/// The rustls provider every dial's TLS config must be built on
	///
	/// The server config's, else the process default. [`connect`](Self::connect)
	/// refuses a config built on another `Arc`, even one with the same algorithms, so a
	/// connection never splits across two backends.
	pub fn provider(&self) -> Arc<rustls::crypto::CryptoProvider> {
		self.inner.state.lock().inner.provider().clone()
	}

	/// Get the number of connections that are currently open
	#[cfg(test)]
	pub(super) fn open_connections(&self) -> usize {
		self.inner.state.lock().inner.open_connections()
	}

	/// Close every connection and refuse new ones at once; await the returned future to wait
	/// until each has sent its close to the peer, then release the socket
	///
	/// Every connection closes with `error_code` and `reason`; see [`Connection::close()`].
	/// The wait does not sit out each connection's closing period, which only repeats the
	/// close to a peer that already has it, and a connection whose driver stopped has no close
	/// left to send. Dropping the future without awaiting it still closes the connections, and
	/// the socket is released once they finish.
	///
	/// [`Connection::close()`]: crate::quic::driver::connection::Connection::close
	pub fn close(&self, error_code: VarInt, reason: &str) -> impl Future<Output = ()> + Send + use<> {
		self.close_now(error_code, reason);
		let endpoint = self.clone();
		async move {
			endpoint.wait_all_draining().await;
			endpoint.inner.slot.release();
			let state = &mut *endpoint.inner.state.lock();
			// A rebind keeps the old socket until traffic arrives on the new one.
			state.prev_socket = None;
			// Nothing reaches the endpoint to forward once its socket is gone.
			state.forward = None;
		}
	}

	/// Close every connection and refuse new ones, without waiting for the closes to go out
	///
	/// The first close's code and reason stand, and a lost driver leaves nothing to close.
	fn close_now(&self, error_code: VarInt, reason: &str) {
		// Also run by `Listener::drop`, which may unwind from a panic that poisoned the state.
		// A caller that awaits the close still reaches the poisoned lock.
		let Some(mut endpoint) = self.inner.state.lock_for_drop() else {
			return;
		};
		let endpoint = &mut *endpoint;
		let connections = &mut endpoint.recv_state.connections;
		if !connections.lifecycle.is_running() {
			return;
		}
		connections.lifecycle = Lifecycle::Closed {
			error_code,
			reason: reason.to_string(),
		};
		// The driver times the stall from here, on its own runtime since this caller may have none.
		// Woken before the connections, which a runtime favors the later wakes of, so their closes
		// still go out first.
		endpoint.close_begun = true;
		if let Some(driver) = &endpoint.driver {
			driver.wake_by_ref();
		}
		for sender in endpoint.recv_state.connections.senders.values() {
			// Ignoring errors from dropped connections
			let _ = sender.send(ConnectionEvent::Close {
				error_code,
				reason: reason.to_string(),
			});
		}
		// Refuse queued attempts now, the same as ones arriving after the close, so the peer
		// hears back before the socket is released.
		let mut response_buffer = Vec::new();
		for incoming in endpoint.recv_state.incoming.drain(..) {
			response_buffer.clear();
			let transmit = endpoint.inner.refuse(incoming, &mut response_buffer);
			respond(transmit, &response_buffer, &self.inner.slot);
		}
		endpoint.incoming_waiters.wake();
		if endpoint.all_draining() {
			endpoint.all_draining_waiters.wake();
		}
	}

	/// Wait for all connections on the endpoint to be cleanly shut down
	#[cfg(test)]
	pub(crate) async fn wait_idle(&self) {
		kio::wait(|waiter| {
			let mut endpoint = self.inner.state.lock();
			if endpoint.is_idle() {
				return Poll::Ready(());
			}
			waiter.register(&mut endpoint.idle_waiters);
			Poll::Pending
		})
		.await
	}

	/// Wait until no connection on the endpoint is still active
	///
	/// A connection stops being active once its peer's close arrives, at its own close if the
	/// peer never answered the handshake, or once its closing period ends otherwise. An attempt
	/// queued for [`accept()`](Self::accept) or partway through [`Incoming::accept`] still counts
	/// as active.
	pub(crate) async fn wait_all_draining(&self) {
		kio::wait(|waiter| {
			let mut endpoint = self.inner.state.lock();
			if endpoint.all_draining() {
				return Poll::Ready(());
			}
			waiter.register(&mut endpoint.all_draining_waiters);
			Poll::Pending
		})
		.await
	}

	/// Set the client configuration [`dial`](Self::dial) uses, so tests need not carry it
	#[cfg(test)]
	pub(crate) fn set_default_client_config(&self, config: client::Config) {
		*self.inner.default_client.lock() = Some(config);
	}

	/// [`connect`](Self::connect) with the [default client config](Self::set_default_client_config)
	#[cfg(test)]
	pub(crate) fn dial(&self, addr: SocketAddr, server_name: &str) -> Result<Connecting, ConnectError> {
		let config = self.inner.default_client.lock().clone();
		self.connect(&config.expect("a default client config"), addr, server_name)
	}

	/// Wait until a connection attempt is queued for [`accept()`](Endpoint::accept)
	#[cfg(test)]
	pub(crate) async fn wait_queued(&self) {
		kio::wait(|waiter| {
			let mut endpoint = self.inner.state.lock();
			if !endpoint.recv_state.incoming.is_empty() {
				return Poll::Ready(());
			}
			waiter.register(&mut endpoint.incoming_waiters);
			Poll::Pending
		})
		.await
	}
}

/// A future that drives IO on an endpoint
///
/// This task functions as the switch point between the UDP socket object and the
/// `Endpoint` responsible for routing datagrams to their owning `Connection`.
/// In order to do so, it also facilitates the exchange of different types of events
/// flowing between the `Endpoint` and the tasks managing `Connection`s. As such,
/// running this task is necessary to keep the endpoint's connections running.
///
/// `EndpointDriver` futures terminate when all clones of the `Endpoint` have been dropped, or when
/// an I/O error occurs.
#[must_use = "endpoint drivers must be spawned for I/O to occur"]
#[derive(Debug)]
pub(crate) struct EndpointDriver(
	pub(crate) EndpointRef,
	/// Times a close that has not finished, for its stall log
	Option<Pin<Box<kio::clock::Sleep>>>,
);

impl Future for EndpointDriver {
	type Output = Result<(), io::Error>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		let mut endpoint = this.0.state.lock();
		match endpoint.driver.as_mut() {
			Some(old_waker) => old_waker.clone_from(cx.waker()),
			None => endpoint.driver = Some(cx.waker().clone()),
		}

		let mut keep_going = false;
		keep_going |= endpoint.drive_recv(cx, &this.0.slot)?;
		keep_going |= endpoint.handle_events(cx);

		if std::mem::take(&mut endpoint.close_begun) {
			this.1 = Some(Box::pin(kio::clock::sleep(CLOSE_STALL)));
		}
		if let Some(stall) = &mut this.1
			&& stall.as_mut().poll(cx).is_ready()
		{
			this.1 = None;
			if !endpoint.all_draining() {
				endpoint.report_stall();
			}
		}

		if !endpoint.recv_state.incoming.is_empty() {
			endpoint.incoming_waiters.wake();
		}

		if this.0.ref_count.load(Ordering::Relaxed) == 0 && endpoint.is_idle() {
			Poll::Ready(Ok(()))
		} else {
			drop(endpoint);
			// If there is more work to do schedule the endpoint task again.
			// `wake_by_ref()` is called outside the lock to minimize
			// lock contention on a multithreaded runtime.
			if keep_going {
				cx.waker().wake_by_ref();
			}
			Poll::Pending
		}
	}
}

impl Drop for EndpointDriver {
	fn drop(&mut self) {
		// Nothing receives on the socket again, so free the port even while connection handles
		// outlive the endpoint.
		self.0.slot.release();
		let Some(mut endpoint) = self.0.state.lock_for_drop() else {
			// A panic poisoned the state, maybe this driver's own: wake every waiter, so it
			// reaches the poisoned lock and panics instead of hanging.
			if let Some(mut endpoint) = self.0.state.poisoned() {
				// Each connection's driver hears its endpoint is gone.
				endpoint.recv_state.connections.senders.clear();
				endpoint.incoming_waiters.wake();
				endpoint.all_draining_waiters.wake();
				endpoint.idle_waiters.wake();
			}
			return;
		};
		let endpoint = &mut *endpoint;
		endpoint.prev_socket = None;
		endpoint.forward = None;
		endpoint.recv_state.connections.lifecycle = Lifecycle::DriverLost;
		endpoint.incoming_waiters.wake();
		// Drop all outgoing channels, signaling the termination of the endpoint to the associated
		// connections.
		endpoint.recv_state.connections.senders.clear();
		endpoint.recv_state.connections.watches.clear();
		endpoint.recv_state.connections.draining.clear();
		// `accept` yields nothing once the driver is lost, so queued attempts would hold off
		// `wait_all_draining` forever.
		for incoming in endpoint.recv_state.incoming.drain(..) {
			endpoint.inner.ignore(incoming);
		}
		endpoint.all_draining_waiters.wake();
		// Clearing the senders is what makes the endpoint idle, but a waiter already parked on
		// `idle` only re-reads that after being notified, and with the driver gone nothing else
		// can wake it. Same reason as the equivalent check in `EndpointInner::accept`.
		if endpoint.is_idle() {
			endpoint.idle_waiters.wake();
		}
	}
}

#[derive(Debug)]
pub(crate) struct EndpointInner {
	pub(crate) state: Mutex<State>,
	/// Number of live handles that can initiate or handle I/O, excluding the driver.
	ref_count: AtomicUsize,
	/// The socket, which connections send through without keeping it open
	pub(crate) slot: Arc<Slot>,
	/// Where the endpoint's and its connections' tasks run
	pub(crate) runtime: crate::runtime::Spawner,
	/// What [`Endpoint::dial`] connects with
	#[cfg(test)]
	default_client: Mutex<Option<client::Config>>,
}

impl EndpointInner {
	pub(crate) fn accept(&self, incoming: kuic::endpoint::Incoming) -> Result<Connecting, ConnectionError> {
		let mut response_buffer = Vec::new();

		// Phase 1: reserve endpoint state for the connection under the lock.
		let accepting = {
			let mut state = self.state.lock();
			let now = Instant::now();
			match state.inner.start_accept(incoming, now, &mut response_buffer) {
				Ok(accepting) => {
					state.pending_accepts += 1;
					accepting
				}
				Err(error) => {
					if let Some(transmit) = error.response {
						respond(transmit, &response_buffer, &self.slot);
					}
					return Err(error.cause);
				}
			}
		};

		// Phase 2: TLS session setup, connection construction, and first-packet handling,
		// without holding the lock.
		let accepted = accepting.accept();

		// Phase 3: register the connection, or release the reservation, under the lock.
		let mut state = self.state.lock();
		state.pending_accepts -= 1;
		let result = match state.inner.finish_accept(accepted, &mut response_buffer) {
			Ok((handle, conn)) => {
				Ok(state
					.recv_state
					.connections
					.insert(handle, conn, self.slot.clone(), &self.runtime))
			}
			Err(error) => {
				if let Some(transmit) = error.response {
					respond(transmit, &response_buffer, &self.slot);
				}
				Err(error.cause)
			}
		};
		// Failed accepts and accepts completed after driver loss cannot rely on a Drained event
		// being processed to wake idle waiters.
		if state.is_idle() {
			state.idle_waiters.wake();
		}
		// The pending accept held off `wait_all_draining`, and a failed one sends no event.
		if state.all_draining() {
			state.all_draining_waiters.wake();
		}
		result
	}

	pub(crate) fn refuse(&self, incoming: kuic::endpoint::Incoming) {
		self.refuse_locked(&mut self.state.lock(), incoming);
	}

	/// [`refuse`](Self::refuse) for a drop, which may unwind from a panic that poisoned the state
	pub(crate) fn refuse_for_drop(&self, incoming: kuic::endpoint::Incoming) {
		if let Some(mut state) = self.state.lock_for_drop() {
			self.refuse_locked(&mut state, incoming);
		}
	}

	fn refuse_locked(&self, state: &mut State, incoming: kuic::endpoint::Incoming) {
		let mut response_buffer = Vec::new();
		let transmit = state.inner.refuse(incoming, &mut response_buffer);
		respond(transmit, &response_buffer, &self.slot);
	}

	/// Answer an unvalidated incoming with a Retry
	pub(crate) fn retry(&self, incoming: kuic::endpoint::Incoming) {
		let mut state = self.state.lock();
		let mut response_buffer = Vec::new();
		let transmit = state
			.inner
			.retry(incoming, &mut response_buffer)
			.expect("an unvalidated address carries no Retry token, so it may be retried");
		respond(transmit, &response_buffer, &self.slot);
	}
}

#[derive(Debug)]
pub(crate) struct State {
	incoming_waiters: kio::WaiterList,
	idle_waiters: kio::WaiterList,
	all_draining_waiters: kio::WaiterList,
	/// During an active migration, abandoned_socket receives traffic
	/// until the first packet arrives on the new socket.
	prev_socket: Option<Box<dyn AsyncUdpSocket>>,
	/// The address the current socket is bound to, kept once the socket is released
	local_addr: SocketAddr,
	inner: kuic::endpoint::Endpoint,
	recv_state: RecvState,
	driver: Option<Waker>,
	ipv6: bool,
	events: mpsc::UnboundedReceiver<(ConnectionHandle, EndpointEvent)>,
	/// Connections in the process of being accepted
	pending_accepts: usize,
	/// A close began that the driver has not yet seen, to arm its stall timer on its own clock
	close_begun: bool,
	/// QUIC-LB forwarding to and from the other servers behind this one's address
	forward: Option<Forward>,
}

impl State {
	fn drive_recv(&mut self, cx: &mut Context<'_>, slot: &Slot) -> Result<bool, io::Error> {
		let get_time = Instant::now;
		self.recv_state.recv_limiter.start_cycle(get_time);
		if let Some(socket) = &self.prev_socket {
			// We don't care about the `PollProgress` from old sockets.
			let poll_res = self.recv_state.poll_socket(
				cx,
				&mut self.inner,
				self.forward.as_mut(),
				&mut |cx, bufs, meta| socket.poll_recv(cx, bufs, meta),
				slot,
			);
			if poll_res.is_err() {
				self.prev_socket = None;
			}
		};
		let poll_res = self.recv_state.poll_socket(
			cx,
			&mut self.inner,
			self.forward.as_mut(),
			&mut |cx, bufs, meta| slot.poll_recv(cx, bufs, meta),
			slot,
		);
		// Polled even when the socket used up the budget, which still admits one forward, so a
		// busy socket cannot starve them.
		let forwards = match self.forward.as_mut() {
			Some(forward) => self
				.recv_state
				.poll_forwards(cx, &mut self.inner, forward, self.ipv6, slot),
			None => Ok(false),
		};
		self.recv_state.recv_limiter.finish_cycle(get_time);
		let poll_res = poll_res?;
		if poll_res.received_connection_packet {
			// Traffic has arrived on self.socket, therefore there is no need for the abandoned
			// one anymore. TODO: Account for multiple outgoing connections.
			self.prev_socket = None;
		}
		Ok(poll_res.keep_going || forwards?)
	}

	fn handle_events(&mut self, cx: &mut Context<'_>) -> bool {
		for _ in 0..IO_LOOP_BOUND {
			let (ch, event) = match self.events.poll_recv(cx) {
				Poll::Ready(Some(x)) => x,
				Poll::Ready(None) => unreachable!("EndpointInner owns one sender"),
				Poll::Pending => {
					return false;
				}
			};

			let connections = &mut self.recv_state.connections;
			if event.is_draining() && connections.senders.contains_key(&ch) {
				connections.draining.insert(ch);
			}
			if event.is_drained() {
				connections.senders.remove(&ch);
				connections.watches.remove(&ch);
				connections.draining.remove(&ch);
				if self.is_idle() {
					self.idle_waiters.wake();
				}
			}
			if (event.is_draining() || event.is_drained()) && self.all_draining() {
				self.all_draining_waiters.wake();
			}
			let Some(event) = self.inner.handle_event(ch, event) else {
				continue;
			};
			// Ignoring errors from dropped connections that haven't yet been cleaned up
			let _ = self
				.recv_state
				.connections
				.senders
				.get_mut(&ch)
				.unwrap()
				.send(ConnectionEvent::Proto(event));
		}

		true
	}

	fn is_idle(&self) -> bool {
		self.recv_state.connections.is_empty() && self.pending_accepts == 0
	}

	/// Log every connection a close that outlasted [`CLOSE_STALL`] still waits on and where each
	/// stands. Only a log: the close itself is never cut short.
	fn report_stall(&self) {
		let connections = &self.recv_state.connections;
		tracing::warn!(
			senders = connections.senders.len(),
			draining = connections.draining.len(),
			pending_accepts = self.pending_accepts,
			incoming = self.recv_state.incoming.len(),
			"endpoint close is still waiting for connections to stop being active",
		);
		for (handle, watch) in &connections.watches {
			if !connections.draining.contains(handle) {
				tracing::warn!(handle = %handle, "active: {}", watch.describe());
			}
		}
	}

	/// Whether no connection is still active, nor any attempt left that could become one
	fn all_draining(&self) -> bool {
		self.recv_state.connections.all_draining() && self.pending_accepts == 0 && self.recv_state.incoming.is_empty()
	}
}

impl Drop for State {
	fn drop(&mut self) {
		for incoming in self.recv_state.incoming.drain(..) {
			self.inner.ignore(incoming);
		}
	}
}

fn respond(transmit: kuic::Transmit, response_buffer: &[u8], slot: &Slot) {
	// Send if there's kernel buffer space; otherwise, drop it
	//
	// As an endpoint-generated packet, we know this is an
	// immediate, stateless response to an unconnected peer,
	// one of:
	//
	// - A version negotiation response due to an unknown version
	// - A `CLOSE` due to a malformed or unwanted connection attempt
	// - A stateless reset due to an unrecognized connection
	// - A `Retry` packet due to a connection attempt when
	//   `use_retry` is set
	//
	// In each case, a well-behaved peer can be trusted to retry a
	// few times, which is guaranteed to produce the same response
	// from us. Repeated failures might at worst cause a peer's new
	// connection attempt to time out, which is acceptable if we're
	// under such heavy load that there's never room for this code
	// to transmit. This is morally equivalent to the packet getting
	// lost due to congestion further along the link, which
	// similarly relies on peer retries for recovery.

	// Copied from rust 1.85's std::task::Waker::noop() implementation for backwards compatibility
	const NOOP: RawWaker = {
		const VTABLE: RawWakerVTable = RawWakerVTable::new(
			// Cloning just returns a new no-op raw waker
			|_| NOOP,
			// `wake` does nothing
			|_| {},
			// `wake_by_ref` does nothing
			|_| {},
			// Dropping does nothing as we don't allocate anything
			|_| {},
		);
		RawWaker::new(std::ptr::null(), &VTABLE)
	};
	// SAFETY: Copied from rust stdlib, the NOOP waker is thread-safe and doesn't violate the RawWakerVTable contract,
	// it doesn't access the data pointer at all.
	let waker = unsafe { Waker::from_raw(NOOP) };
	let mut cx = Context::from_waker(&waker);
	_ = slot.poll_send(
		&udp_transmit(&transmit, &response_buffer[..transmit.size]),
		Payload::Data,
		&mut cx,
	);
}

#[inline]
pub(super) fn proto_ecn(ecn: kuic_sock::udp::EcnCodepoint) -> kuic::EcnCodepoint {
	match ecn {
		kuic_sock::udp::EcnCodepoint::Ect0 => kuic::EcnCodepoint::Ect0,
		kuic_sock::udp::EcnCodepoint::Ect1 => kuic::EcnCodepoint::Ect1,
		kuic_sock::udp::EcnCodepoint::Ce => kuic::EcnCodepoint::Ce,
	}
}

#[derive(Debug)]
struct ConnectionSet {
	/// Senders for communicating with the endpoint's connections
	senders: FxHashMap<ConnectionHandle, events::Sender>,
	/// The same connections, for a stall report
	watches: FxHashMap<ConnectionHandle, Watch>,
	/// The connections in `senders` that are no longer active: closed by the peer, or past
	/// their closing period
	draining: FxHashSet<ConnectionHandle>,
	/// Stored to give out clones to new ConnectionInners
	sender: mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>,
	/// Whether the endpoint still takes connections, which every entry point checks
	lifecycle: Lifecycle,
}

/// Where an endpoint is in its life. Nothing returns it to [`Running`](Self::Running).
#[derive(Debug)]
enum Lifecycle {
	/// Accepting and dialing.
	Running,
	/// [`Endpoint::close`] ran: every connection closes with this code and reason, including one
	/// accepted afterwards, and no attempt is dialed or queued again.
	Closed { error_code: VarInt, reason: String },
	/// The driver is gone, so nothing can drive a connection again.
	DriverLost,
}

impl Lifecycle {
	fn is_running(&self) -> bool {
		matches!(self, Self::Running)
	}
}

impl ConnectionSet {
	fn insert(
		&mut self,
		handle: ConnectionHandle,
		conn: kuic::connection::Connection,
		slot: Arc<Slot>,
		runtime: &crate::runtime::Spawner,
	) -> Connecting {
		let (send, recv) = events::channel();
		match &self.lifecycle {
			Lifecycle::Running => {
				self.senders.insert(handle, send);
			}
			Lifecycle::Closed { error_code, reason } => {
				send.send(ConnectionEvent::Close {
					error_code: *error_code,
					reason: reason.clone(),
				})
				.unwrap();
				self.senders.insert(handle, send);
			}
			// Close the event channel before spawning the connection driver, so it cannot
			// transmit a handshake after the endpoint driver has stopped.
			Lifecycle::DriverLost => drop(send),
		}
		let connecting = Connecting::new(handle, conn, self.sender.clone(), recv, slot, runtime);
		if self.senders.contains_key(&handle) {
			self.watches.insert(handle, connecting.watch());
		}
		connecting
	}

	fn is_empty(&self) -> bool {
		self.senders.is_empty()
	}

	/// Whether no connection is still active
	fn all_draining(&self) -> bool {
		self.senders.len() == self.draining.len()
	}
}

fn ensure_ipv6(x: SocketAddr) -> SocketAddrV6 {
	match x {
		SocketAddr::V6(x) => x,
		SocketAddr::V4(x) => SocketAddrV6::new(x.ip().to_ipv6_mapped(), x.port(), 0, 0),
	}
}

#[derive(Debug)]
pub(crate) struct EndpointRef(Arc<EndpointInner>);

impl EndpointRef {
	pub(crate) fn new(
		slot: Slot,
		inner: kuic::endpoint::Endpoint,
		local_addr: SocketAddr,
		max_udp_payload_size: u16,
		max_receive_segments: usize,
		runtime: crate::runtime::Spawner,
		forward: Option<Forward>,
	) -> Self {
		let (sender, events) = mpsc::unbounded_channel();
		let recv_state = RecvState::new(sender, max_receive_segments, max_udp_payload_size);
		Self(Arc::new(EndpointInner {
			slot: Arc::new(slot),
			runtime,
			#[cfg(test)]
			default_client: Mutex::new(None),
			ref_count: AtomicUsize::new(0),
			state: Mutex::new(State {
				incoming_waiters: kio::WaiterList::new(),
				idle_waiters: kio::WaiterList::new(),
				all_draining_waiters: kio::WaiterList::new(),
				prev_socket: None,
				local_addr,
				inner,
				ipv6: local_addr.is_ipv6(),
				events,
				driver: None,
				recv_state,
				pending_accepts: 0,
				close_begun: false,
				forward,
			}),
		}))
	}
}

impl Clone for EndpointRef {
	fn clone(&self) -> Self {
		self.0.ref_count.fetch_add(1, Ordering::Relaxed);
		Self(self.0.clone())
	}
}

impl Drop for EndpointRef {
	fn drop(&mut self) {
		if self.ref_count.fetch_sub(1, Ordering::Relaxed) > 1 {
			return;
		}

		// A panic that poisoned the state may have left the driver parked: waking it still
		// releases the socket, as its next poll panics and its drop frees the slot.
		let Some(mut endpoint) = self.0.state.lock_for_drop().or_else(|| self.0.state.poisoned()) else {
			return;
		};
		// If the driver is about to be on its own, ensure it can shut down if the last
		// connection is gone.
		if let Some(task) = endpoint.driver.take() {
			task.wake();
		}
	}
}

impl std::ops::Deref for EndpointRef {
	type Target = EndpointInner;
	fn deref(&self) -> &Self::Target {
		&self.0
	}
}

/// A receive from one of the endpoint's sockets, as [`AsyncUdpSocket::poll_recv`]
type PollRecv<'a> = dyn FnMut(&mut Context<'_>, &mut [IoSliceMut<'_>], &mut [RecvMeta]) -> Poll<io::Result<usize>> + 'a;

/// State directly involved in handling incoming packets
struct RecvState {
	incoming: VecDeque<kuic::endpoint::Incoming>,
	connections: ConnectionSet,
	recv_buf: Box<[u8]>,
	/// Reused buffer that received datagrams are copied into and split into owned slices.
	datagrams: BytesMut,
	recv_limiter: WorkLimiter,
	/// Maps the kernel's receive timestamps, which count on the wall clock, onto `Instant`s
	wall: kio::clock::WallMap,
}

impl RecvState {
	fn new(
		sender: mpsc::UnboundedSender<(ConnectionHandle, EndpointEvent)>,
		max_receive_segments: usize,
		max_udp_payload_size: u16,
	) -> Self {
		let datagram_capacity = usize::from(max_udp_payload_size) * max_receive_segments;
		let recv_buf = vec![0; datagram_capacity * BATCH_SIZE];
		Self {
			connections: ConnectionSet {
				senders: FxHashMap::default(),
				watches: FxHashMap::default(),
				draining: FxHashSet::default(),
				sender,
				lifecycle: Lifecycle::Running,
			},
			incoming: VecDeque::new(),
			recv_buf: recv_buf.into(),
			datagrams: BytesMut::with_capacity(datagram_capacity),
			recv_limiter: WorkLimiter::new(RECV_TIME_BOUND),
			wall: kio::clock::WallMap::default(),
		}
	}

	fn poll_socket(
		&mut self,
		cx: &mut Context<'_>,
		endpoint: &mut kuic::endpoint::Endpoint,
		mut forward: Option<&mut Forward>,
		recv: &mut PollRecv<'_>,
		slot: &Slot,
	) -> Result<PollProgress, io::Error> {
		let mut received_connection_packet = false;
		let mut metas = [RecvMeta::default(); BATCH_SIZE];
		let mut iovs: [IoSliceMut<'_>; BATCH_SIZE] = {
			let mut bufs = self
				.recv_buf
				.chunks_mut(self.recv_buf.len() / BATCH_SIZE)
				.map(IoSliceMut::new);

			// expect() safe as self.recv_buf is chunked into BATCH_SIZE items
			// and iovs will be of size BATCH_SIZE, thus from_fn is called
			// exactly BATCH_SIZE times.
			std::array::from_fn(|_| bufs.next().expect("BATCH_SIZE elements"))
		};
		loop {
			match recv(cx, &mut iovs, &mut metas) {
				Poll::Ready(Ok(msgs)) => {
					// A demuxing socket can hand back an empty batch after diverting every
					// datagram it read; that read is still work, or a flood of it never yields.
					self.recv_limiter.record_work(msgs.max(1));
					// Each batch's own time, both its arrival and the connection's `now`: one read
					// before the batches could predate the send of a packet a later batch acknowledges.
					let received = Instant::now();
					self.wall.sample(received, kio::clock::Wall::now());
					// Copy the received batch into `datagrams` and split each datagram off as
					// an owned slice. We can't read directly into `datagrams` and drop
					// `recv_buf`: once a slice has been handed to a connection the allocation
					// is shared, so the next `reserve` must allocate fresh backing memory.
					// Reading in place would therefore mean reserving the worst-case iovec
					// envelope before every poll and reallocating it whenever a prior datagram
					// is still in flight. `recv_buf` stays an allocate-once scratch buffer, and
					// we reserve only the bytes actually received.
					let batch_len = metas.iter().take(msgs).map(|meta| meta.len).sum();
					self.datagrams.reserve(batch_len);
					for (meta, buf) in metas.iter().zip(iovs.iter()).take(msgs) {
						self.datagrams.extend_from_slice(&buf[..meta.len]);
					}
					for meta in metas.iter().take(msgs) {
						let mut data = self.datagrams.split_to(meta.len);
						// The kernel's stamp, or the receive's own instant without one. One stamp
						// covers a GRO batch, so only its first datagram reports an arrival.
						let mut arrival = Some(
							meta.timestamp
								.and_then(|ts| self.wall.map(kio::clock::Wall::UNIX_EPOCH.checked_add(ts)?))
								.unwrap_or(received),
						);
						while !data.is_empty() {
							let buf = data.split_to(meta.stride.min(data.len()));
							if let Some(forward) = forward.as_deref_mut()
								&& forward.route(&buf, meta.addr, meta.dst_ip, meta.ecn, || {
									endpoint.is_stateless_reset(meta.addr, &buf)
								}) {
								continue;
							}
							let datagram = Received {
								remote: meta.addr,
								local_ip: meta.dst_ip,
								ecn: meta.ecn.map(proto_ecn),
								data: buf,
								arrival: arrival.take(),
							};
							received_connection_packet |= Self::handle(
								&mut self.incoming,
								&mut self.connections,
								endpoint,
								received,
								datagram,
								slot,
							);
						}
					}
				}
				Poll::Pending => {
					return Ok(PollProgress {
						received_connection_packet,
						keep_going: false,
					});
				}
				// Ignore ECONNRESET as it's undefined in QUIC and may be injected by an
				// attacker
				Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset => {
					self.recv_limiter.record_work(1);
				}
				// Ignore EMSGSIZE as we're currently not handling ICMPv4 Fragmentation Needed
				// and ICMPv6 Packet Too Big (PTB) messages since they cannot be authenticated,
				// and Datagram Packetization Layer Path MTU Discovery (DPLPMTUD) works without
				// it anyways.
				Poll::Ready(Err(e)) if is_msg_size_err(&e) => {
					self.recv_limiter.record_work(1);
				}
				Poll::Ready(Err(e)) => {
					return Err(e);
				}
			}
			if !self.recv_limiter.allow_work(Instant::now) {
				return Ok(PollProgress {
					received_connection_packet,
					keep_going: true,
				});
			}
		}
	}
}

impl RecvState {
	/// Hand one received datagram to the endpoint, returning whether it reached a connection.
	fn handle(
		incoming_queue: &mut VecDeque<kuic::endpoint::Incoming>,
		connections: &mut ConnectionSet,
		endpoint: &mut kuic::endpoint::Endpoint,
		now: Instant,
		received: Received,
		slot: &Slot,
	) -> bool {
		let mut response_buffer = Vec::new();
		match endpoint.handle(now, received, &mut response_buffer) {
			Some(DatagramEvent::NewConnection(incoming)) => {
				if connections.lifecycle.is_running() {
					incoming_queue.push_back(incoming);
				} else {
					let transmit = endpoint.refuse(incoming, &mut response_buffer);
					respond(transmit, &response_buffer, slot);
				}
			}
			Some(DatagramEvent::ConnectionEvent(handle, event)) => {
				// Ignoring errors from dropped connections that haven't yet been cleaned up
				let _ = connections
					.senders
					.get_mut(&handle)
					.unwrap()
					.send(ConnectionEvent::Proto(event));
				return true;
			}
			Some(DatagramEvent::Response(transmit)) => {
				respond(transmit, &response_buffer, slot);
			}
			None => {}
		}
		false
	}

	/// Process the packets other servers forwarded here, returning whether the work limiter
	/// stopped before they ran out.
	fn poll_forwards(
		&mut self,
		cx: &mut Context<'_>,
		endpoint: &mut kuic::endpoint::Endpoint,
		forward: &mut Forward,
		ipv6: bool,
		slot: &Slot,
	) -> Result<bool, io::Error> {
		loop {
			match forward.poll_recv(cx) {
				Poll::Ready(Ok(Some(unwrapped))) => {
					// The client's address as this socket would have reported it, so the
					// connection sees the path its handshake took. An IPv6 client cannot have
					// shaken hands on an IPv4 socket.
					let remote = match (ipv6, unwrapped.remote) {
						(true, remote) => Some(SocketAddr::V6(ensure_ipv6(remote))),
						(false, remote @ SocketAddr::V4(_)) => Some(remote),
						(false, SocketAddr::V6(_)) => None,
					};
					if let Some(remote) = remote {
						let now = Instant::now();
						self.datagrams.extend_from_slice(unwrapped.packet);
						let received = Received {
							remote,
							local_ip: unwrapped.local_ip,
							ecn: unwrapped.ecn.map(proto_ecn),
							data: self.datagrams.split(),
							// When the forward reached this server: the hop between servers is
							// part of the client's path now, and their clocks are not shared.
							arrival: Some(now),
						};
						Self::handle(&mut self.incoming, &mut self.connections, endpoint, now, received, slot);
					}
				}
				Poll::Ready(Ok(None)) => {}
				Poll::Pending => return Ok(false),
				Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset || is_msg_size_err(&e) => {}
				Poll::Ready(Err(e)) => return Err(e),
			}
			self.recv_limiter.record_work(1);
			if !self.recv_limiter.allow_work(Instant::now) {
				return Ok(true);
			}
		}
	}
}

impl fmt::Debug for RecvState {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("RecvState")
			.field("incoming", &self.incoming)
			.field("connections", &self.connections)
			// recv_buf too large
			.field("recv_limiter", &self.recv_limiter)
			.finish_non_exhaustive()
	}
}

#[derive(Default)]
struct PollProgress {
	/// Whether a datagram was routed to an existing connection
	received_connection_packet: bool,
	/// Whether datagram handling was interrupted early by the work limiter for fairness
	keep_going: bool,
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
	use std::net::UdpSocket;

	use kuic_sock::udp::Transmit;

	use super::*;

	#[test]
	fn ignored_receive_errors_respect_work_budget() {
		let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
		let size_error = socket
			.send_to(&vec![0; 65_536], socket.local_addr().unwrap())
			.unwrap_err();
		assert!(is_msg_size_err(&size_error));

		for error in [io::ErrorKind::ConnectionReset.into(), size_error] {
			let mut endpoint = kuic::endpoint::Endpoint::new(Config::default(), true).unwrap();
			let (tx, _rx) = mpsc::unbounded_channel();
			let mut state = RecvState::new(tx, 1, Config::default().max_udp_payload_size);
			let now = Instant::now();

			// Calibrate the next receive cycles to allow two work items each.
			state.recv_limiter.start_cycle(|| now);
			state.recv_limiter.record_work(2);
			state.recv_limiter.finish_cycle(|| now.saturating_add(RECV_TIME_BOUND));

			let socket = ErrorSocket {
				error,
				remaining: AtomicUsize::new(5),
			};
			let slot = Slot::new(Box::new(UnusedSocket));
			let mut cx = Context::from_waker(Waker::noop());
			for (remaining, keep_going) in [(3, true), (1, true), (0, false)] {
				state.recv_limiter.start_cycle(|| now);
				let progress = state
					.poll_socket(
						&mut cx,
						&mut endpoint,
						None,
						&mut |cx, bufs, meta| socket.poll_recv(cx, bufs, meta),
						&slot,
					)
					.unwrap();
				state.recv_limiter.finish_cycle(|| now);
				assert_eq!(socket.remaining.load(Ordering::Relaxed), remaining);
				assert_eq!(progress.keep_going, keep_going);
				assert!(!progress.received_connection_packet);
			}
		}
	}

	#[derive(Default)]
	struct Woken(std::sync::atomic::AtomicBool);

	impl std::task::Wake for Woken {
		fn wake(self: Arc<Self>) {
			self.0.store(true, Ordering::Relaxed);
		}
	}

	/// Closes the endpoint on drop without awaiting it, as `Listener::drop` does
	struct CloseOnDrop(Endpoint);

	impl Drop for CloseOnDrop {
		fn drop(&mut self) {
			drop(self.0.close(VarInt::from_u32(0), "server shutdown"));
		}
	}

	/// A driver that panics still wakes its waiters as it unwinds. A waiter's accept then panics
	/// on the poisoned state, and the listener that unwinding drops closes the endpoint without a
	/// second panic, which would abort the process past any `catch_unwind`.
	#[test]
	fn endpoint_driver_panic_does_not_abort() {
		let endpoint = Endpoint {
			inner: EndpointRef::new(
				Slot::new(Box::new(PanickingSocket)),
				kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
				"127.0.0.1:0".parse().unwrap(),
				Config::default().max_udp_payload_size,
				1,
				crate::runtime::Spawner::current(),
				None,
			),
		};
		let woken = Arc::new(Woken::default());
		let waiter = kio::Waiter::new(Waker::from(woken.clone()));
		assert!(endpoint.poll_accept(&waiter).is_pending());

		let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			// Owned inside the catch, so it drops while unwinding.
			let mut driver = std::pin::pin!(EndpointDriver(endpoint.inner.clone(), None));
			let _ = driver.as_mut().poll(&mut Context::from_waker(Waker::noop()));
		}))
		.unwrap_err();
		assert_eq!(panic.downcast_ref::<&str>(), Some(&"receive panic"));

		assert!(woken.0.load(Ordering::Relaxed));
		let listener = CloseOnDrop(endpoint.clone());
		std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
			let _ = listener.0.poll_accept(&waiter);
		}))
		.expect_err("accepting on a poisoned endpoint panics");
		drop(endpoint);
	}

	/// The last handle dropping wakes a driver parked on an endpoint another holder's panic
	/// poisoned, so it ends and releases the socket instead of keeping it bound.
	#[test]
	fn last_handle_wakes_driver_on_poisoned_endpoint() {
		let endpoint = Endpoint {
			inner: EndpointRef::new(
				Slot::new(Box::new(UnusedSocket)),
				kuic::endpoint::Endpoint::new(Config::default(), true).unwrap(),
				"127.0.0.1:0".parse().unwrap(),
				Config::default().max_udp_payload_size,
				1,
				crate::runtime::Spawner::current(),
				None,
			),
		};
		let woken = Arc::new(Woken::default());
		let mut driver = std::pin::pin!(EndpointDriver(endpoint.inner.clone(), None));
		assert!(
			driver
				.as_mut()
				.poll(&mut Context::from_waker(&Waker::from(woken.clone())))
				.is_pending()
		);

		std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let _state = endpoint.inner.state.lock();
			panic!("holder panic");
		}))
		.unwrap_err();
		assert!(!woken.0.load(Ordering::Relaxed));

		drop(endpoint);
		assert!(woken.0.load(Ordering::Relaxed));
	}

	/// A socket whose receive panics, as a bug in the driver might
	#[derive(Debug)]
	struct PanickingSocket;

	impl AsyncUdpSocket for PanickingSocket {
		fn poll_recv(
			&self,
			_cx: &mut Context<'_>,
			_bufs: &mut [IoSliceMut<'_>],
			_meta: &mut [RecvMeta],
		) -> Poll<io::Result<usize>> {
			panic!("receive panic");
		}

		fn try_send(&self, _transmit: &Transmit<'_>) -> io::Result<()> {
			unreachable!("the driver panics before sending")
		}

		fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
			unreachable!("the driver panics before sending")
		}

		fn local_addr(&self) -> io::Result<SocketAddr> {
			Ok("127.0.0.1:0".parse().unwrap())
		}
	}

	#[derive(Debug)]
	struct ErrorSocket {
		error: io::Error,
		remaining: AtomicUsize,
	}

	impl ErrorSocket {
		fn poll_recv(
			&self,
			_cx: &mut Context<'_>,
			_bufs: &mut [IoSliceMut<'_>],
			_meta: &mut [RecvMeta],
		) -> Poll<io::Result<usize>> {
			if self.remaining.load(Ordering::Relaxed) == 0 {
				return Poll::Pending;
			}
			self.remaining.fetch_sub(1, Ordering::Relaxed);
			Poll::Ready(Err(match self.error.raw_os_error() {
				Some(code) => io::Error::from_raw_os_error(code),
				None => self.error.kind().into(),
			}))
		}
	}

	/// A socket the test never sends a response through
	#[derive(Debug)]
	struct UnusedSocket;

	impl AsyncUdpSocket for UnusedSocket {
		fn poll_recv(
			&self,
			_cx: &mut Context<'_>,
			_bufs: &mut [IoSliceMut<'_>],
			_meta: &mut [RecvMeta],
		) -> Poll<io::Result<usize>> {
			Poll::Pending
		}

		fn try_send(&self, _transmit: &Transmit<'_>) -> io::Result<()> {
			unreachable!("ignored receive errors must not produce responses")
		}

		fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
			unreachable!("ignored receive errors must not produce responses")
		}

		fn local_addr(&self) -> io::Result<SocketAddr> {
			Ok("127.0.0.1:0".parse().unwrap())
		}
	}
}
