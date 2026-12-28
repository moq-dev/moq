//! The endpoint: one socket, many kuic connections.
//!
//! kuic's own [`kuic::endpoint::Endpoint`] is the routing table: it parses
//! each datagram, hands it to the connection its destination id names, mints
//! and retires ids as peers consume them, and answers an unsupported version
//! itself. What is left for us is the socket, the accept backlog, and a driver
//! task per connection. Everything policy-shaped (the backlog, the shard
//! steering, the id length) lives in [`super::super::endpoint`], which is
//! shared with the rest of the endpoint implementation.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::rc::Rc;
use std::task::Poll;

use bytes::BytesMut;
use kuic::{
	Transmit,
	endpoint::{Arrival, ConnectionHandle, DatagramEvent, Dial, Incoming, Received},
};
use rustc_hash::FxHashMap;

use super::super::{Error, endpoint::Config};
use super::connection;
use crate::quic::{Connecting, Connection, demux::Serving};
use crate::shared::Shared;
use crate::udp;
use crate::worker::Owner;

/// Established connections that nobody has claimed yet.
#[derive(Default)]
struct Accepting {
	queue: VecDeque<Connection>,
}

/// The Retries the endpoint sends per worker turn. Each holds a send buffer
/// until it completes, and live connections share that pool, so a flood must
/// not drain it. A real peer past the cap retransmits.
const RETRIES_PER_TURN: usize = 32;

/// Incoming handshakes in flight, split so that spoofed addresses, which never
/// prove themselves, cannot crowd out the peers that do.
#[derive(Default)]
struct Pending {
	unvalidated: Cell<usize>,
	validated: Cell<usize>,
}

impl Pending {
	/// The count for peers whose address was (or was not) validated on arrival.
	fn count(&self, validated: bool) -> &Cell<usize> {
		match validated {
			true => &self.validated,
			false => &self.unvalidated,
		}
	}
}

/// State shared by the handles, the demux task, and the per-connection
/// teardown tasks.
pub(crate) struct Inner {
	admission: kuic_sock::admission::Admission,
	/// The socket's worker, where every task of this endpoint runs.
	owner: Owner,
	socket: Rc<udp::Socket>,
	local: SocketAddr,
	/// The routing table, and the server configuration it accepts with.
	endpoint: RefCell<kuic::endpoint::Endpoint>,
	accepting: RefCell<Option<Accepting>>,
	/// Early offers still count against pending until TLS finishes, even
	/// when taken by the application.
	early: RefCell<BTreeMap<ConnectionHandle, (connection::Shared, Option<kio::clock::Instant>)>>,
	/// Every live connection, looked up per received datagram.
	///
	/// FxHash rather than SipHash: kuic hands out the handle, and it
	/// owns connection-id routing (and its hasher choices) itself, so nothing
	/// a peer picks reaches this map.
	conns: RefCell<FxHashMap<ConnectionHandle, connection::Shared>>,
	/// Every live connection by the peer it was launched toward, so a send
	/// that finds no route only visits the connections dialing that peer.
	///
	/// Ordered rather than hashed: a server's peers pick their addresses.
	peers: RefCell<BTreeMap<SocketAddr, BTreeSet<ConnectionHandle>>>,
	/// Incoming handshakes in flight. Together with the accept queue each
	/// count is bounded by [`Config::backlog`].
	pending: Pending,
	/// The latest turn that sent a Retry, and how many it has sent.
	retries: Cell<(u64, usize)>,
	backlog: usize,
	handshake: crate::quic::handshake::Config,
	/// Live [`Endpoint`] handles; at zero the endpoint winds down (no new
	/// accepts or dials, existing connections served until they end).
	handles: Cell<usize>,
	/// The socket's terminal error, if it died under us.
	closed: RefCell<Option<Error>>,
	/// Wakes the demux task to re-check its exit condition.
	task_waiters: RefCell<kio::WaiterList>,
	accept_waiters: RefCell<kio::WaiterList>,
	/// Maps the kernel's receive timestamps, which count on the wall clock, onto `Instant`s.
	wall: Cell<kio::clock::WallMap>,
}

/// A QUIC endpoint on one worker socket: accept, dial, or both.
///
/// Created by [`new`](Endpoint::new); clones share the endpoint. Dropping the
/// last handle stops new accepts and dials, but connections already
/// established (or still handshaking) are served until they end; the socket
/// closes when the last one does.
pub struct Endpoint {
	inner: Rc<Inner>,
}

impl Endpoint {
	/// Serve `socket` on the worker that adopted it.
	///
	/// The socket names the worker: the demux task and every connection
	/// driver run there, and a socket adopted as a reuseport member steers
	/// the ids this endpoint issues to itself. Refused once that worker has
	/// been dropped, since nothing would ever drive the endpoint.
	pub fn new(config: Config, socket: udp::Socket) -> Result<Self, Error> {
		let owner = socket.owner();
		let Some(handle) = owner.handle() else {
			return Err(Error::Io(Shared::gone_error().to_string()));
		};
		let local = socket.local_addr().map_err(|err| Error::Io(err.to_string()))?;
		if let Some(port) = &config.demux {
			port.check(&socket).map_err(|err| Error::Io(err.to_string()))?;
		}
		socket.route_unreachable();
		let server = match &config.server {
			Some(server) => {
				let mut server = super::server_config(server)?;
				// kuic buffers half-open handshakes itself, before it knows
				// which peers are validated, so its bound covers both budgets.
				server.max_incoming = config.backlog.saturating_mul(2);
				Some(server)
			}
			None => None,
		};
		let accepting = server.is_some().then(Accepting::default);
		// Every `udp::Socket` refuses to fragment, so a probe too large for the
		// path is lost rather than delivered in pieces, and discovery can trust
		// what arrives. Each connection's transport still decides whether to probe.
		let mut endpoint = super::endpoint_config(socket.shard(), config.reset_secret, server, config.provider);
		// The demux recognizes QUIC by its fixed bit.
		endpoint.grease_quic_bit &= config.demux.is_none();
		let endpoint = kuic::endpoint::Endpoint::new(endpoint, true)?;

		let inner = Rc::new(Inner {
			admission: config.admission,
			owner,
			socket: Rc::new(socket),
			local,
			endpoint: RefCell::new(endpoint),
			accepting: RefCell::new(accepting),
			early: RefCell::default(),
			conns: RefCell::new(FxHashMap::default()),
			peers: RefCell::new(BTreeMap::new()),
			pending: Pending::default(),
			retries: Cell::default(),
			backlog: config.backlog,
			handshake: config.handshake,
			handles: Cell::new(1),
			closed: RefCell::new(None),
			task_waiters: RefCell::new(kio::WaiterList::new()),
			accept_waiters: RefCell::new(kio::WaiterList::new()),
			wall: Cell::default(),
		});

		let task = inner.clone();
		let port = match config.demux {
			Some(port) => Some(
				port.serve(&task.owner, task.socket.clone())
					.ok_or_else(|| Error::Io(format!("the demux port on {local} already served an endpoint")))?,
			),
			None => None,
		};
		handle.spawn(async move { kio::wait(|waiter| task.poll_run(waiter, port.as_ref())).await });

		Ok(Self { inner })
	}

	/// The socket's bound local address.
	pub fn local_addr(&self) -> SocketAddr {
		self.inner.local
	}

	/// The rustls provider every dial's TLS config must be built on.
	///
	/// The server config's, else the process default.
	/// [`connect`](Self::connect) refuses a config built on another `Arc`,
	/// even one with the same algorithms, so a connection never splits across
	/// two backends.
	pub fn provider(&self) -> std::sync::Arc<rustls::crypto::CryptoProvider> {
		self.inner.endpoint.borrow().provider().clone()
	}

	/// The next handshaken incoming connection.
	///
	/// Fails immediately on an endpoint built without a
	/// [`server`](Config::server) configuration, and with the socket's error
	/// once the endpoint has died, its worker included.
	#[kio::wrapper]
	pub fn poll_accept(&self, waiter: &kio::Waiter) -> Poll<Result<Connection, Error>> {
		if let Some(err) = self.inner.closed() {
			return Poll::Ready(Err(err));
		}
		let mut accepting = self.inner.accepting.borrow_mut();
		let Some(accepting) = accepting.as_mut() else {
			return Poll::Ready(Err(Error::NotServer));
		};
		if let Some(conn) = accepting.queue.pop_front() {
			return Poll::Ready(Ok(conn));
		}
		self.inner.owner.on_stop(waiter);
		waiter.register(&mut self.inner.accept_waiters.borrow_mut());
		Poll::Pending
	}

	/// Take the next incoming connection once its TLS parameters are known.
	/// Unlike [`Self::accept`], this can return before client authentication.
	#[kio::wrapper]
	pub fn poll_accept_connecting(&self, waiter: &kio::Waiter) -> Poll<Result<Connecting, Error>> {
		if let Poll::Ready(result) = self.poll_accept(waiter) {
			return Poll::Ready(result.map(Connecting));
		}
		match self.inner.early.borrow_mut().pop_first() {
			Some((_, (shared, deadline))) => Poll::Ready(Ok(Connecting(connection::handle(shared, deadline)))),
			None => Poll::Pending,
		}
	}

	/// Dial `remote` through this endpoint's socket, verifying it as
	/// `server_name`, and drive the handshake to completion.
	pub async fn connect(
		&self,
		config: &crate::quic::client::Config,
		remote: SocketAddr,
		server_name: &str,
	) -> Result<Connection, Error> {
		if let Some(err) = self.inner.closed() {
			return Err(err);
		}
		let client = super::client_config(config)?;
		let (key, conn) = self
			.inner
			.endpoint
			.borrow_mut()
			.connect(
				self.inner.owner.now(),
				Dial {
					config: &client,
					remote,
					server_name,
				},
			)
			.map_err(|err| Error::Quic(err.to_string()))?;
		let shared = self.inner.launch(key, conn);
		// Flush the Initial flight; the demux task takes it from here.
		shared.kick();
		connection::establish(shared, None).await
	}
}

impl Clone for Endpoint {
	fn clone(&self) -> Self {
		self.inner.handles.set(self.inner.handles.get() + 1);
		Self {
			inner: self.inner.clone(),
		}
	}
}

impl Drop for Endpoint {
	fn drop(&mut self) {
		let handles = self.inner.handles.get() - 1;
		self.inner.handles.set(handles);
		if handles > 0 {
			return;
		}
		// Nobody will ever claim the queued connections; close them rather
		// than leaving their drivers to idle out.
		if let Some(accepting) = self.inner.accepting.borrow_mut().as_mut() {
			self.inner.early.borrow_mut().clear();
			for conn in accepting.queue.drain(..) {
				conn.close_code(0, "endpoint closed");
			}
		}
		self.inner.task_waiters.borrow_mut().wake();
	}
}

impl std::fmt::Debug for Endpoint {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Endpoint")
			.field("local", &self.inner.local)
			.field("conns", &self.inner.conns.borrow().len())
			.finish()
	}
}

impl Inner {
	/// Why nothing new can start here: the socket's terminal error, or the
	/// worker being gone, which no task would ever report since none runs.
	fn closed(&self) -> Option<Error> {
		if let Some(err) = &*self.closed.borrow() {
			return Some(err.clone());
		}
		self.owner
			.handle()
			.is_none()
			.then(|| Error::Io(Shared::gone_error().to_string()))
	}

	/// The demux task: receive, route, and stop once nothing needs us.
	fn poll_run(self: &Rc<Self>, waiter: &kio::Waiter, port: Option<&Serving>) -> Poll<()> {
		// Handle drops and connection teardowns re-check the exit condition.
		waiter.register(&mut self.task_waiters.borrow_mut());

		while let Some((addr, err)) = self.socket.take_unreachable() {
			self.unreachable(addr, &err);
		}

		loop {
			if self.handles.get() == 0 && self.conns.borrow().is_empty() {
				return Poll::Ready(());
			}
			match self.socket.poll_recv(waiter) {
				Poll::Ready(Ok(packet)) => self.demux(&packet, port),
				Poll::Ready(Err(err)) => {
					self.fail(Error::Io(err.to_string()));
					return Poll::Ready(());
				}
				Poll::Pending => return Poll::Pending,
			}
		}
	}

	/// Route every datagram in one receive, then kick the connections fed.
	fn demux(self: &Rc<Self>, packet: &udp::Packet, port: Option<&Serving>) {
		// kuic takes each datagram as an owned `BytesMut`: copy the whole
		// completion out of the receive pool once and split it per datagram.
		// The last one is taken whole, since a split makes the allocation
		// shared, which a lone datagram has no use for.
		let mut payload = match port {
			Some(port) => quic_only(packet, port),
			None => BytesMut::from(packet.payload()),
		};
		if payload.is_empty() {
			return;
		}
		let from = packet.from();
		let dst_ip = packet.dst_ip();
		let ecn = packet.ecn().map(super::ecn_to_quic);
		// Where the endpoint writes its own answers (version negotiation,
		// retry, a refusal), reused across the whole receive.
		let mut buf = Vec::new();

		let mut fed = Fed::default();
		// Every datagram in this receive opens under one DIT toggle rather than one per rind call.
		let _dit = moq_crypto::cpu::Dit::hold();

		let now = self.owner.now();
		// The clocks read together, since the turn's instant may be well behind the wall clock
		let read = self.owner.read_clock();
		let mut wall = self.wall.get();
		wall.sample(read, kio::clock::Wall::now());
		self.wall.set(wall);
		// The kernel's stamp, or the receive's own instant without one. One stamp covers a GRO
		// coalesce, so only its first datagram reports it.
		let mut arrival = Arrival {
			at: packet.timestamp().and_then(|at| wall.map(at)).unwrap_or(read),
			report: true,
		};

		let stride = packet.stride();
		while !payload.is_empty() {
			let segment = match payload.len() > stride {
				true => payload.split_to(stride),
				false => std::mem::take(&mut payload),
			};
			buf.clear();
			// The local address lets kuic answer from the one the peer
			// reached, which a wildcard bind on a multihomed host needs.
			let received = Received {
				remote: from,
				local_ip: dst_ip,
				ecn,
				data: segment,
				arrival: Some(arrival),
			};
			arrival.report = false;
			let event = self.endpoint.borrow_mut().handle(now, received, &mut buf);
			match event {
				Some(DatagramEvent::ConnectionEvent(key, event)) => {
					let conn = self.conns.borrow().get(&key).cloned();
					// A connection whose driver has already exited is not one
					// we can feed.
					if let Some(conn) = conn {
						let _span = conn.span.enter();
						conn.conn.borrow_mut().handle_event(event);
						fed.push(key);
					}
				}
				Some(DatagramEvent::NewConnection(incoming)) => {
					if let Some(key) = self.greet(incoming, &mut buf) {
						fed.push(key);
					}
				}
				// A dial-only endpoint owns no inbound policy, so it spends
				// nothing on strangers: no version negotiation, and no
				// stateless reset either.
				Some(DatagramEvent::Response(transmit)) if self.accepting.borrow().is_some() => {
					self.respond(&transmit, &buf)
				}
				Some(DatagramEvent::Response(_)) => {}
				None => {}
			}
		}

		for key in fed {
			let conn = self.conns.borrow().get(&key).cloned();
			if let Some(conn) = conn {
				// Once per receive rather than per datagram: `stats` copies the
				// whole struct and queries the congestion controller.
				// The peer's MAX_DATA or ACK ends a wait and may declare losses, and its data
				// may spend the receive window.
				super::connection::record(&conn.wire, &conn.conn.borrow().stats());
				conn.kick();
			}
		}
	}

	/// A datagram starting a handshake: accept it, or over the backlog ask the
	/// peer to prove its address, or drop it if it already has.
	fn greet(self: &Rc<Self>, incoming: Incoming, buf: &mut Vec<u8>) -> Option<ConnectionHandle> {
		// Nobody left to claim the connection. This also suppresses the
		// stateless responses of a socket nobody is serving from.
		if self.handles.get() == 0 {
			self.endpoint.borrow_mut().ignore(incoming);
			return None;
		}
		// Bound every connection the application has not claimed, whether its
		// handshake is still pending or it is already queued for accept.
		let queued = self
			.accepting
			.borrow()
			.as_ref()
			.map(|accepting| accepting.queue.len())
			.unwrap_or(0);
		let validated = incoming.remote_address_validated();
		let pending = self.pending.count(validated);
		if pending.get() + queued >= self.backlog {
			if !validated && self.may_retry() {
				tracing::debug!(from = %incoming.remote_address(), "sending a Retry over the backlog");
				let retry = self.endpoint.borrow_mut().retry(incoming, buf);
				let transmit = retry.expect("an unvalidated address carries no Retry token, so it may be retried");
				self.respond(&transmit, buf);
				return None;
			}
			tracing::debug!(from = %incoming.remote_address(), "dropping a handshake over the backlog");
			// Dropped rather than refused: a real peer retransmits and lands
			// once the application drains the backlog.
			self.endpoint.borrow_mut().ignore(incoming);
			return None;
		}

		// Closed for drain: refuse so the peer redials elsewhere instead of
		// retransmitting into a server that is leaving.
		let Some(active) = self.admission.enter() else {
			buf.clear();
			let transmit = self.endpoint.borrow_mut().refuse(incoming, buf);
			self.respond(&transmit, buf);
			return None;
		};
		buf.clear();
		let deadline = self
			.handshake
			.timeout
			.and_then(|timeout| self.owner.now().checked_add(timeout));
		let accepted = self.endpoint.borrow_mut().accept(incoming, self.owner.now(), buf);
		let (key, conn) = match accepted {
			Ok(accepted) => accepted,
			Err(err) => {
				tracing::debug!(err = %err.cause, "failed to accept a connection");
				if let Some(transmit) = err.response {
					self.respond(&transmit, buf);
				}
				return None;
			}
		};

		let shared = self.launch(key, conn);
		shared.state.borrow_mut().active = Some(active);

		// Keep enforcing the deadline and backlog even after early handoff.
		pending.set(pending.get() + 1);
		let inner = self.clone();
		self.owner.spawn(async move {
			let mut handshake = std::pin::pin!(connection::establish(shared.clone(), deadline));
			let mut offered = false;
			let outcome = kio::wait(|waiter| {
				let result = handshake.as_mut().poll(&mut waiter.context());
				if result.is_pending()
					&& !offered && inner.handles.get() > 0
					&& matches!(
						shared.conn.borrow_mut().poll_handshake_data(waiter),
						Poll::Ready(Ok(()))
					) {
					inner.early.borrow_mut().insert(key, (shared.clone(), deadline));
					offered = true;
					inner.accept_waiters.borrow_mut().wake();
				}
				result
			})
			.await;
			let pending = inner.pending.count(validated);
			pending.set(pending.get() - 1);
			// Only an unclaimed offer graduates to the established queue.
			if offered && inner.early.borrow_mut().remove(&key).is_none() {
				return;
			}
			let conn = match outcome {
				Ok(conn) => conn,
				Err(err) => {
					tracing::debug!(%err, "incoming handshake failed");
					return;
				}
			};
			// The last handle may have left while we handshook; see Drop.
			if inner.handles.get() == 0 {
				conn.close_code(0, "endpoint closed");
				return;
			}
			{
				let mut accepting = inner.accepting.borrow_mut();
				let accepting = accepting.as_mut().expect("accepted without a server config");
				accepting.queue.push_back(conn);
			}
			let mut waiters = inner.accept_waiters.borrow_mut().take();
			waiters.wake();
		});

		Some(key)
	}

	/// Spend one of this turn's [`RETRIES_PER_TURN`], if any are left.
	fn may_retry(&self) -> bool {
		let turn = self.owner.turn();
		let sent = match self.retries.get() {
			(last, sent) if last == turn => sent,
			_ => 0,
		};
		if sent >= RETRIES_PER_TURN {
			return false;
		}
		self.retries.set((turn, sent + 1));
		true
	}

	/// Send one packet the endpoint itself produced, from `buf`.
	///
	/// Best effort: under send backpressure the packet is dropped and the
	/// peer's retransmit tries again.
	fn respond(&self, transmit: &Transmit, buf: &[u8]) {
		let Poll::Ready(Ok(mut tx)) = self.socket.poll_acquire(&kio::Waiter::noop()) else {
			return;
		};
		if transmit.size > tx.capacity() {
			tracing::debug!(size = transmit.size, "dropping an oversized endpoint response");
			return;
		}
		tx.extend_from_slice(&buf[..transmit.size]);
		let transmit = udp::Transmit {
			to: transmit.remote,
			segment: transmit.segment_size.unwrap_or(transmit.size),
			ecn: transmit.ecn.map(super::ecn_from_quic),
			src_ip: transmit.local_ip,
			payload: udp::Payload::Data,
		};
		if let Err(err) = tx.send(transmit) {
			tracing::debug!(%err, "failed to send an endpoint response");
		}
	}

	/// Register `conn`, spawn its driver, and arrange its teardown.
	fn launch(self: &Rc<Self>, key: ConnectionHandle, conn: kuic::connection::Connection) -> connection::Shared {
		let peer = conn.remote_address();
		let (shared, driver) = connection::launch(&self.owner, self.socket.clone(), Rc::downgrade(self), key, conn);
		self.conns.borrow_mut().insert(key, shared.clone());
		self.peers.borrow_mut().entry(peer).or_default().insert(key);

		let inner = self.clone();
		self.owner.spawn(async move {
			driver.await;
			inner.release(key, peer);
		});
		shared
	}

	/// The events a connection and the endpoint trade: fresh connection ids,
	/// retirements, and the drain that frees the connection's slot.
	pub(crate) fn on_connection_event(
		&self,
		key: ConnectionHandle,
		event: kuic::EndpointEvent,
	) -> Option<kuic::ConnectionEvent> {
		self.endpoint.borrow_mut().handle_event(key, event)
	}

	/// A connection's driver ended; forget it.
	fn release(&self, key: ConnectionHandle, peer: SocketAddr) {
		self.conns.borrow_mut().remove(&key);
		let mut peers = self.peers.borrow_mut();
		if let Some(keys) = peers.get_mut(&peer) {
			keys.remove(&key);
			if keys.is_empty() {
				peers.remove(&peer);
			}
		}
		drop(peers);
		// The demux task may be waiting on us to exit.
		self.task_waiters.borrow_mut().wake();
	}

	/// A send to `addr` found no route: tell every connection to that peer,
	/// and kuic decides which of them give up.
	fn unreachable(&self, addr: SocketAddr, err: &std::io::Error) {
		tracing::debug!(%addr, %err, "no route to the peer");
		let conns: Vec<connection::Shared> = {
			let all = self.conns.borrow();
			self.peers
				.borrow()
				.get(&addr)
				.into_iter()
				.flatten()
				.filter_map(|key| all.get(key))
				.cloned()
				.collect()
		};
		for conn in conns {
			let _span = conn.span.enter();
			conn.conn.borrow_mut().handle_unreachable();
			// The driver reports a failed handshake and drains it out of the table.
			conn.kick();
		}
	}

	/// The socket died: everything on it fails with `err`.
	fn fail(&self, err: Error) {
		*self.closed.borrow_mut() = Some(err.clone());
		let conns: Vec<connection::Shared> = self.conns.borrow().values().cloned().collect();
		for conn in conns {
			conn.fail(err.clone());
		}
		let mut waiters = self.accept_waiters.borrow_mut().take();
		waiters.wake();
	}
}

/// Copy out the QUIC datagrams of one receive, leaving the rest to `port`.
///
/// Only a receive's last datagram may be short, and the kept ones stay in order, so they keep
/// its stride.
fn quic_only(packet: &udp::Packet, port: &Serving) -> BytesMut {
	let payload = packet.payload();
	let mut quic = BytesMut::new();
	// Everything before here is settled; the datagrams since are QUIC's, copied as one run.
	let mut settled = 0;
	let mut start = 0;
	while start < payload.len() {
		let end = payload.len().min(start + packet.stride().max(1));
		if port.divert(packet.from(), packet.dst_ip(), &payload[start..end]) {
			quic.extend_from_slice(&payload[settled..start]);
			settled = end;
		}
		start = end;
	}
	quic.extend_from_slice(&payload[settled..]);
	quic
}

/// The connections one receive fed, each once, in the order first fed.
///
/// Almost always exactly one: a GRO coalesce is a single source, and ids
/// rarely change mid-burst. So the first is held inline, and only a receive
/// that mixes connections allocates.
struct Fed<K> {
	first: Option<K>,
	rest: Vec<K>,
}

impl<K> Default for Fed<K> {
	fn default() -> Self {
		Self {
			first: None,
			rest: Vec::new(),
		}
	}
}

impl<K: Copy + Eq> Fed<K> {
	fn push(&mut self, key: K) {
		match self.first {
			None => self.first = Some(key),
			Some(first) if first == key => {}
			Some(_) if self.rest.contains(&key) => {}
			Some(_) => self.rest.push(key),
		}
	}
}

impl<K> IntoIterator for Fed<K> {
	type Item = K;
	type IntoIter = std::iter::Chain<std::option::IntoIter<K>, std::vec::IntoIter<K>>;

	fn into_iter(self) -> Self::IntoIter {
		self.first.into_iter().chain(self.rest)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn fed(keys: &[usize]) -> Vec<usize> {
		let mut fed = Fed::default();
		for &key in keys {
			fed.push(key);
		}
		fed.into_iter().collect()
	}

	#[test]
	fn fed_lists_each_connection_once_in_order() {
		assert_eq!(fed(&[]), Vec::<usize>::new());
		assert_eq!(fed(&[3, 3, 3]), [3]);
		assert_eq!(fed(&[3, 1, 3, 2, 1, 2]), [3, 1, 2]);
	}

	#[test]
	fn fed_one_connection_allocates_nothing() {
		let mut fed = Fed::default();
		for _ in 0..4 {
			fed.push(7usize);
		}
		assert_eq!(fed.rest.capacity(), 0);
	}
}
