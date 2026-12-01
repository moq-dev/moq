//! The public [`Connection`], which forwards each method to the copy compiled for its route.

use std::{net::SocketAddr, task::Poll, time::Duration};

use super::*;

/// Runs `$body` with `$c` bound to the connection compiled for its route
macro_rules! route {
	($inner:expr, $c:ident => $body:expr) => {
		match $inner {
			Inner::One($c) => $body,
			Inner::Many($c) => many(move || $body),
		}
	};
}

/// Run a forward's many-path arm, out of line and cold, so a one-path connection's forwards stay
/// small and the many-path route's code stays off their pages
#[cold]
#[inline(never)]
fn many<T>(f: impl FnOnce() -> T) -> T {
	f()
}

/// Replace `inner` with what `f` makes of it, which moves it out and back in place
///
/// A panic in `f` aborts the process, as `inner` would be left moved out.
fn replace_inner(inner: &mut Inner, f: impl FnOnce(Inner) -> Inner) {
	struct Abort;
	impl Drop for Abort {
		fn drop(&mut self) {
			std::process::abort();
		}
	}
	let abort = Abort;
	// SAFETY: `inner` is read once and written back before anything else can see it, and a panic
	// in between aborts rather than unwinding past the moved-out value.
	unsafe {
		let old = std::ptr::read(inner);
		std::ptr::write(inner, f(old));
	}
	std::mem::forget(abort);
}

impl Connection {
	pub(crate) fn new(crypto: Box<dyn crypto::Session>, args: ConnectionArgs) -> Self {
		#[cfg(test)]
		if args.transport_config.many_route {
			return Self {
				inner: Inner::Many(Box::new(Conn::new(crypto, args))),
			};
		}
		Self {
			inner: Inner::One(Conn::new(crypto, args)),
		}
	}

	/// Whether the connection runs the many-path route
	#[cfg(test)]
	pub(crate) fn is_many(&self) -> bool {
		matches!(self.inner, Inner::Many(_))
	}

	/// How many connection IDs of this end's the peer holds at once
	#[cfg(test)]
	pub(crate) fn peer_params_cids_limit(&self) -> u64 {
		route!(&self.inner, c => c.peer_params.issue_cids_limit())
	}

	/// Returns the next time at which `handle_timeout` should be called
	///
	/// The value returned may change after:
	/// - the application performed some I/O on the connection
	/// - a call was made to `handle_event`
	/// - a call to `poll_transmit` returned `Some`
	/// - a call was made to `handle_timeout`
	#[must_use]
	pub fn poll_timeout(&self) -> Option<Instant> {
		route!(&self.inner, c => c.poll_timeout())
	}

	/// Wait for the handshake's negotiated parameters, which
	/// [`handshake_data`](Self::handshake_data) then returns
	///
	/// Ready once they arrived, even if the connection was lost since, or with the reason the
	/// connection was lost first.
	pub fn poll_handshake_data(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		route!(&mut self.inner, c => c.poll_handshake_data(waiter))
	}

	/// Wait for the handshake to complete
	///
	/// Ready once it did, even if the connection was lost since, or with the reason the
	/// connection was lost first.
	pub fn poll_connected(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		route!(&mut self.inner, c => c.poll_connected(waiter))
	}

	/// Wait for the handshake to be confirmed, as [`poll_connected`](Self::poll_connected) does
	#[cfg(test)]
	pub(crate) fn poll_handshake_confirmed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		route!(&mut self.inner, c => c.poll_handshake_confirmed(waiter))
	}

	/// Wait for the connection to be lost, returning why
	///
	/// A local [`close()`](Self::close) reports [`Error::LocallyClosed`].
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		route!(&mut self.inner, c => c.poll_closed(waiter))
	}

	/// Why the connection was lost, if it was, as [`poll_closed`](Self::poll_closed) reports it
	pub fn error(&self) -> Option<&Error> {
		route!(&self.inner, c => c.error())
	}

	/// Return endpoint-facing events
	#[must_use]
	pub fn poll_endpoint_events(&mut self) -> Option<EndpointEvent> {
		route!(&mut self.inner, c => c.poll_endpoint_events())
	}

	/// Provide control over streams
	#[must_use]
	pub fn streams(&mut self) -> Streams<'_> {
		route!(&mut self.inner, c => c.streams())
	}

	/// Provide control over the send groups that schedule outgoing streams
	#[must_use]
	pub fn send_groups(&mut self) -> send::Groups<'_> {
		route!(&mut self.inner, c => c.send_groups())
	}

	/// End every stream either side may still send on, except `keep`, and wait until both ends are
	/// through
	///
	/// Each stream the application opened or accepted first stops taking writes, and once the peer
	/// acknowledged everything written to them, each is reset with `code` and gets one
	/// STOP_SENDING with it, so the peer reads what was written ahead of any end. A stream is done
	/// once the peer acknowledged the reset, or every byte of a finish, and its final size arrived
	/// with a reset or FIN. A stream waiting to be accepted is left alone but keeps this waiting:
	/// accept it, and keep it by passing it in `keep` or let the next poll end it. The readers and
	/// writers keep their streams, and learn of the ends by using them: a writer sees its stream
	/// stopped with `code`, as if the peer had stopped it, and its own reset is held with the
	/// others. Ready once none is left open, or with the reason the connection was lost first. A
	/// peer that keeps opening streams keeps this waiting, so bound the wait, and call
	/// [`Self::abandon_quiesce`] when it runs out.
	///
	/// Behind the private `_quiesce` feature, outside semver: a WebTransport close's workaround
	/// for a Chromium crash, which any release may remove once a shipping Chrome carries the fix.
	#[cfg(feature = "_quiesce")]
	pub fn poll_quiesce(&mut self, waiter: &kio::Waiter, code: VarInt, keep: &[StreamId]) -> Poll<Result<(), Error>> {
		route!(&mut self.inner, c => c.poll_quiesce(waiter, code, keep))
	}

	/// Give up a [`Self::poll_quiesce`] that is not ready, with the same `code` and `keep`: reset
	/// now the streams it stopped, send the writers' resets it held, and ask the peer to end the
	/// streams it sends on, without waiting for the peer to acknowledge what was written. Until
	/// this or a ready poll, those resets and stops stay held.
	///
	/// Behind the private `_quiesce` feature, like [`Self::poll_quiesce`].
	#[cfg(feature = "_quiesce")]
	pub fn abandon_quiesce(&mut self, code: VarInt, keep: &[StreamId]) {
		route!(&mut self.inner, c => c.abandon_quiesce(code, keep))
	}

	/// Provide control over streams
	#[must_use]
	pub fn recv_stream(&mut self, id: StreamId) -> recv::Stream<'_> {
		route!(&mut self.inner, c => c.recv_stream(id))
	}

	/// Provide control over streams
	#[must_use]
	pub fn send_stream(&mut self, id: StreamId) -> send::Stream<'_> {
		route!(&mut self.inner, c => c.send_stream(id))
	}

	/// Returns packets to transmit, or waits for something to send
	///
	/// Pending registers `waiter` until the application queues something: a write, a finish, a
	/// reset or stop, a refused open, returned credit, a datagram, new limits, a local address
	/// change, or a close. Only the application's calls wake it. Poll again after a call to
	/// `handle_event` or `handle_timeout`, and at [`Self::poll_timeout`], which covers pacing and
	/// loss recovery. A new probe target waits for the next poll, since probing only resends data
	/// in flight.
	///
	/// `max_datagrams` specifies how many datagrams can be returned inside a
	/// single Transmit using GSO. This must be at least 1.
	pub fn poll_transmit(
		&mut self,
		waiter: &kio::Waiter,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Poll<Transmit> {
		route!(&mut self.inner, c => c.poll_transmit(waiter, now, max_datagrams, buf))
	}

	#[cfg(any(test, feature = "fuzz"))]
	#[must_use]
	pub(crate) fn transmit(&mut self, now: Instant, max_datagrams: usize, buf: &mut Vec<u8>) -> Option<Transmit> {
		route!(&mut self.inner, c => c.transmit(now, max_datagrams, buf))
	}

	/// Process `ConnectionEvent`s generated by the associated `Endpoint`
	///
	/// Will execute protocol logic upon receipt of a connection event, in turn preparing signals
	/// (including `EndpointEvent`s and outgoing datagrams) that should be extracted through the
	/// relevant methods.
	pub fn handle_event(&mut self, event: ConnectionEvent) {
		match &mut self.inner {
			Inner::One(c) => {
				if let Some(promote) = c.handle_event(event) {
					self.promote(promote);
				}
			}
			Inner::Many(c) => many(move || {
				let promoted = c.handle_event(event);
				debug_assert!(promoted.is_none(), "a connection moves routes once");
			}),
		}
	}

	/// Move the connection to the many-path route, whose packet just completed the handshake, and
	/// hand it the rest of that packet's datagram
	#[cold]
	#[inline(never)]
	fn promote(&mut self, promote: Promote) {
		let now = promote.now;
		replace_inner(&mut self.inner, |inner| match inner {
			Inner::One(one) => Inner::Many(Box::new(one.into_many(now))),
			many => many,
		});
		if let Inner::Many(many) = &mut self.inner {
			many.resume(promote);
		}
	}

	/// Process timer expirations
	///
	/// Executes protocol logic, potentially preparing signals (including `EndpointEvent`s and
	/// outgoing datagrams) that should be extracted through the relevant methods.
	///
	/// It is most efficient to call this immediately after the system clock reaches the latest
	/// `Instant` that was output by `poll_timeout`; however spurious extra calls will simply
	/// no-op and therefore are safe.
	pub fn handle_timeout(&mut self, now: Instant) {
		route!(&mut self.inner, c => c.handle_timeout(now))
	}

	/// Close a connection immediately
	///
	/// This does not ensure delivery of outstanding data. It is the application's responsibility to
	/// call this only when all important communications have been completed, e.g. by calling
	/// [`send::Stream::finish`] on outstanding streams and waiting for
	/// [`send::Stream::poll_stopped`].
	///
	/// If [`Streams::send_streams`] returns 0, all outstanding stream data has been
	/// delivered. There may still be data from the peer that has not been received.
	///
	/// A connection not already closed reports [`Error::LocallyClosed`] with `error_code` and
	/// `reason` from [`poll_closed`](Self::poll_closed), and fails every other wait.
	pub fn close(&mut self, now: Instant, error_code: VarInt, reason: String) {
		route!(&mut self.inner, c => c.close(now, error_code, reason))
	}

	/// Report that a send to the peer found no route, such as `ENETUNREACH`
	///
	/// A handshake can never finish, so it fails at once with `NO_VIABLE_PATH`, sending no
	/// CONNECTION_CLOSE the peer could not receive anyway. An established connection is left
	/// alone, since a route that drops for a moment (a client switching networks) comes back, so
	/// the datagram is just lost.
	pub fn handle_unreachable(&mut self) {
		route!(&mut self.inner, c => c.handle_unreachable())
	}

	/// Control datagrams
	pub fn datagrams(&mut self) -> Datagrams<'_> {
		route!(&mut self.inner, c => c.datagrams())
	}

	/// Returns connection statistics
	pub fn stats(&self) -> Stats {
		route!(&self.inner, c => c.stats())
	}

	/// The statistics of path `id`, or `None` once it is freed
	pub fn path_stats(&self, id: PathId) -> Option<PathStats> {
		route!(&self.inner, c => c.path_stats(id))
	}

	/// Open a path from `open.local` to `open.remote`, which carries data once it validates
	///
	/// Only a client opens paths, once the handshake completed having negotiated multipath, as
	/// [`Self::poll_connected`] reports. The path takes the lowest path ID both ends allow and
	/// neither used; it waits, sending nothing, until the peer issues a connection ID for it and
	/// the handshake is confirmed. [`Self::poll_path_event`] reports it live once its address
	/// validates, or abandoned if that fails.
	pub fn open_path(&mut self, now: Instant, open: crate::path::Open) -> Result<PathId, crate::path::OpenError> {
		match &mut self.inner {
			Inner::Many(c) => c.open_path(now, open),
			Inner::One(c) if c.state.is_closed() => Err(crate::path::OpenError::Closed),
			Inner::One(c) if c.side.is_server() => Err(crate::path::OpenError::NotClient),
			_ => Err(crate::path::OpenError::NotNegotiated),
		}
	}

	/// Change how this end wants path `id` used, telling the peer
	pub fn set_path_status(&mut self, id: PathId, status: crate::path::Status) -> Result<(), crate::path::StatusError> {
		match &mut self.inner {
			Inner::Many(c) => c.set_path_status(id, status),
			Inner::One(c) if c.state.is_closed() => Err(crate::path::StatusError::Closed),
			_ => Err(crate::path::StatusError::NotNegotiated),
		}
	}

	/// Abandon path `id`, telling the peer, and resend what it had in flight on the others
	///
	/// Errors on a path already abandoned or freed, when no other path is live to carry the
	/// connection, which [`Self::close`] ends instead, or once the connection is closed.
	pub fn abandon_path(&mut self, now: Instant, id: PathId) -> Result<(), crate::path::AbandonError> {
		match &mut self.inner {
			Inner::Many(c) => c.abandon_path(now, id),
			Inner::One(c) if c.state.is_closed() => Err(crate::path::AbandonError::Closed),
			// The only path is the connection's, which `close` ends
			Inner::One(_) if id == PathId::ZERO => Err(crate::path::AbandonError::Last),
			_ => Err(crate::path::AbandonError::Unknown),
		}
	}

	/// Where path `id` stands, or `None` once it is freed
	pub fn path_state(&self, id: PathId) -> Option<crate::path::State> {
		match &self.inner {
			Inner::Many(c) => c.path_state(id),
			Inner::One(c) => (id == PathId::ZERO).then(|| c.first_path_state()),
		}
	}

	/// Every path this end still holds, in ID order
	pub fn paths(&self) -> impl Iterator<Item = PathId> + '_ {
		let many = match &self.inner {
			Inner::Many(c) => Some(c.paths()),
			_ => None,
		};
		let one = many.is_none().then_some(PathId::ZERO);
		one.into_iter().chain(many.into_iter().flatten())
	}

	/// The most paths this end keeps at once, once both ends negotiated multipath
	pub fn max_paths(&self) -> Option<u32> {
		match &self.inner {
			Inner::Many(c) => c.max_paths(),
			_ => None,
		}
	}

	/// Wait for a path to change state, returning its latest state
	///
	/// A path the peer opens is reported validating, then live; every path is reported once
	/// abandoned. Changes that come between two polls coalesce into the latest, so a path may skip
	/// a state. Fails with why the connection was lost once every change before it is reported.
	pub fn poll_path_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<crate::path::Event, Error>> {
		match &mut self.inner {
			Inner::Many(c) => c.poll_path_event(waiter),
			// A one-path connection's path changes with the connection alone
			inner => route!(inner, c => c.poll_path_error(waiter)),
		}
	}

	/// The stateless reset token this end expects from path `id`'s peer
	#[cfg(test)]
	pub(crate) fn reset_token(&self, id: PathId) -> Option<crate::token::ResetToken> {
		route!(&self.inner, c => c.reset_token(id))
	}

	/// The streams with a waiter entry, to prove the map stays bounded
	#[cfg(test)]
	pub(crate) fn waiting_streams(&self) -> usize {
		route!(&self.inner, c => c.waiting_streams())
	}

	/// Assert that the receive lease books balance, for the fuzz target.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn check_leases(&self) {
		route!(&self.inner, c => c.check_leases())
	}

	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn ping(&mut self) {
		route!(&mut self.inner, c => c.ping())
	}

	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn force_key_update(&mut self) {
		route!(&mut self.inner, c => c.force_key_update())
	}

	/// What the handshake negotiated, once [`poll_handshake_data`](Self::poll_handshake_data) is ready
	pub fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		route!(&self.inner, c => c.handshake_data())
	}

	/// The certificate chain the peer presented, end entity first, if it presented one
	///
	/// Complete only once the handshake finishes, when [`poll_connected`](Self::poll_connected) is
	/// ready.
	pub fn peer_identity(&self) -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
		route!(&self.inner, c => c.peer_identity())
	}

	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn is_handshaking(&self) -> bool {
		route!(&self.inner, c => c.is_handshaking())
	}

	/// Whether the connection is closed
	///
	/// Closed connections cannot transport any further data. A connection becomes closed when
	/// either peer application intentionally closes it, or when either transport layer detects an
	/// error such as a time-out or certificate validation failure.
	///
	/// [`poll_closed`](Self::poll_closed) reports why however the connection closes, with
	/// [`Error::LocallyClosed`] when the local application closed it via [`close()`](Self::close).
	pub fn is_closed(&self) -> bool {
		route!(&self.inner, c => c.is_closed())
	}

	/// Whether a CONNECTION_CLOSE is due that [`poll_transmit`](Self::poll_transmit) has yet to hand
	/// over
	///
	/// Closing owes the peer one, as does each packet the peer sends on the current path during
	/// the closing period; a loss with nothing to answer, such as an idle timeout or a stateless
	/// reset, owes none. Once a closed connection owes none, everything it had to send is out.
	pub fn owes_close(&self) -> bool {
		route!(&self.inner, c => c.owes_close())
	}

	/// Whether there is no longer any need to keep the connection around
	///
	/// Closed connections become drained after a brief timeout to absorb any remaining in-flight
	/// packets from the peer. All drained connections have been closed.
	pub fn is_drained(&self) -> bool {
		route!(&self.inner, c => c.is_drained())
	}

	/// The latest socket address for this connection's peer
	pub fn remote_address(&self) -> SocketAddr {
		route!(&self.inner, c => c.remote_address())
	}

	/// Current best estimate of this connection's latency (round-trip-time)
	pub fn rtt(&self) -> Duration {
		route!(&self.inner, c => c.rtt())
	}

	/// Current state of this connection's congestion controller, for debugging purposes
	pub fn congestion_state(&self) -> &dyn Controller {
		route!(&self.inner, c => c.congestion_state())
	}

	/// Probe the path's bandwidth up to `bytes_per_second` while the application sends less
	///
	/// A congestion controller stops raising its estimate once the application sends less than
	/// the path carries. While the controller probes for bandwidth below this target, the sender
	/// fills the inflight it allows
	/// ([`probe_inflight`](crate::congestion::Metrics::probe_inflight)) with duplicates
	/// of STREAM data still in flight, sending no more than the target in all, so the probe
	/// measures the path. A controller that paces its own probe cluster, which only the `lab`
	/// feature's GoogCC does, gets it filled at its pace instead, and may aim its probes at the
	/// target. Duplicates count against congestion control,
	/// as [`PathStats::sent_bandwidth_probe_bytes`]. A reset stream's data is never sent again. An
	/// attempt that misses the target sits out a few seconds before retrying it, and a changed
	/// target is retried at once. A controller that never probes ([`Controller::probes`])
	/// ignores the target, and zero, the default, never probes.
	pub fn set_probe_target(&mut self, bytes_per_second: u64) {
		route!(&mut self.inner, c => c.set_probe_target(bytes_per_second))
	}

	/// Resets path-specific settings.
	///
	/// This will force-reset several subsystems related to a specific network path.
	/// Currently this is the congestion controller, round-trip estimator, pacer, and MTU
	/// discovery.
	///
	/// This is useful when it is known the underlying network path has changed and the old
	/// state of these subsystems is no longer valid or optimal. In this case it might be
	/// faster or reduce loss to settle on optimal values by restarting from the initial
	/// configuration in the [`transport::Config`].
	#[cfg(test)]
	pub(crate) fn path_changed(&mut self, now: Instant) {
		route!(&mut self.inner, c => c.path_changed(now))
	}

	#[cfg(test)]
	pub(crate) fn set_max_concurrent_streams(&mut self, dir: Dir, count: VarInt) {
		route!(&mut self.inner, c => c.set_max_concurrent_streams(dir, count))
	}

	/// Current number of remotely initiated streams that may be concurrently open
	///
	/// If the target for this limit is reduced using [`set_max_concurrent_streams`](Self::set_max_concurrent_streams),
	/// it will not change immediately, even if fewer streams are open. Instead, it will
	/// decrement by one for each time a remotely initiated stream of matching directionality is closed.
	#[cfg(test)]
	pub(crate) fn max_concurrent_streams(&self, dir: Dir) -> u64 {
		route!(&self.inner, c => c.max_concurrent_streams(dir))
	}

	#[cfg(test)]
	pub(crate) fn set_send_window(&mut self, send_window: u64) {
		route!(&mut self.inner, c => c.set_send_window(send_window))
	}

	#[cfg(test)]
	pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) {
		route!(&mut self.inner, c => c.set_receive_window(receive_window))
	}

	/// Whether [`send::Stream::reset_at`] still delivers its prefix to the peer's reader: the peer
	/// accepts RESET_STREAM_AT. Otherwise it sends a RESET_STREAM once the prefix is acknowledged,
	/// which lets the peer discard any of it not yet read. False until the peer's parameters arrive.
	pub fn reset_stream_at(&self) -> bool {
		route!(&self.inner, c => c.reset_stream_at())
	}

	/// The connection-wide receive window now in force; see [`Limits::receive_window`]
	pub fn receive_window(&self) -> std::num::NonZeroU64 {
		route!(&self.inner, c => c.receive_window())
	}

	/// The most receive credit one stream may hold: the largest per-stream window ever in force,
	/// since credit already granted outlives a shrink; see [`Limits::stream_receive_window`]
	pub fn stream_receive_window(&self) -> u64 {
		route!(&self.inner, c => c.stream_receive_window())
	}

	/// Start `keep_alive` at `now`, replacing any running, measured from when the peer was last
	/// heard
	///
	/// It replaces the PING [`transport::Config::ping_interval`] derives: a PING goes out each
	/// half of `soft` the peer stays unheard and nothing else ack-eliciting went out, the peer turns stale
	/// once all of `soft` passes (see [`Self::poll_stale`]), at once if it already has, and the
	/// connection closes as [`Error::TimedOut`] once `hard` does. Errors, changing nothing, on a
	/// `hard` longer than the negotiated idle timeout, which stays in force as a backstop.
	pub fn set_keep_alive(&mut self, now: Instant, keep_alive: KeepAlive) -> Result<(), KeepAliveError> {
		route!(&mut self.inner, c => c.set_keep_alive(now, keep_alive))
	}

	/// Whether a [`KeepAlive`] found the peer unheard for its `soft` limit
	pub fn is_stale(&self) -> bool {
		route!(&self.inner, c => c.is_stale())
	}

	/// Wait until [`Self::is_stale`] differs from `stale`, returning the new value
	pub fn poll_stale(&mut self, waiter: &kio::Waiter, stale: bool) -> Poll<bool> {
		route!(&mut self.inner, c => c.poll_stale(waiter, stale))
	}

	/// Change every limit `limits` sets, leaving the others as they are
	///
	/// Errors, changing nothing, on limits [`Limits::validate`] refuses.
	pub fn set_limits(&mut self, limits: Limits) -> Result<(), LimitsError> {
		route!(&mut self.inner, c => c.set_limits(limits))
	}

	/// Handle the already-decrypted first packet from the client
	///
	/// Decrypting the first packet in the `Endpoint` allows stateless packet handling to be more
	/// efficient.
	pub(crate) fn handle_first_packet(
		&mut self,
		now: Instant,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		packet_number: u64,
		packet: InitialPacket,
		remaining: Option<BytesMut>,
	) -> Result<(), Error> {
		route!(&mut self.inner, c => c.handle_first_packet(now, remote, ecn, packet_number, packet, remaining))
	}

	/// Handle a change in the local address, i.e. an active migration
	pub fn local_address_changed(&mut self) {
		route!(&mut self.inner, c => c.local_address_changed())
	}

	#[cfg(test)]
	pub(crate) fn disable_peer_ack_frequency(&mut self) {
		route!(&mut self.inner, c => c.disable_peer_ack_frequency())
	}

	/// Pretends the peer advertised `delay` as its min_ack_delay, as a stack with a coarser timer
	/// does
	#[cfg(test)]
	pub(crate) fn set_peer_min_ack_delay(&mut self, delay: Duration) {
		route!(&mut self.inner, c => c.set_peer_min_ack_delay(delay))
	}

	#[cfg(test)]
	pub(crate) fn immediate_ack(&mut self, path: PathId) {
		route!(&mut self.inner, c => c.immediate_ack(path))
	}

	/// Decodes a packet, returning its decrypted payload, so it can be inspected in tests
	#[cfg(test)]
	pub(crate) fn decode_packet(&self, event: &ConnectionEvent) -> Option<Vec<u8>> {
		route!(&self.inner, c => c.decode_packet(event))
	}

	/// The largest packet number received in `space`
	#[cfg(test)]
	pub(crate) fn largest_received(&self, space: SpaceId) -> u64 {
		route!(&self.inner, c => c.largest_received(space))
	}

	/// Encrypts `payload` as this connection's next packet in `space`, untracked, so tests can
	/// send frames a correct peer never would
	#[cfg(test)]
	pub(crate) fn forge_packet(&mut self, now: Instant, space: SpaceId, payload: &[u8]) -> Vec<u8> {
		route!(&mut self.inner, c => c.forge_packet(now, space, payload))
	}

	/// The packet number this connection sends next in `space`, and the largest the peer
	/// acknowledged
	#[cfg(test)]
	pub(crate) fn packet_numbers(&self, space: SpaceId) -> (u64, Option<u64>) {
		route!(&self.inner, c => c.packet_numbers(space))
	}

	/// The ECN codepoints counted on packets received in `space`, as this connection's ACKs report
	#[cfg(test)]
	pub(crate) fn ecn_counters(&self, space: SpaceId) -> frame::EcnCounts {
		route!(&self.inner, c => c.ecn_counters(space))
	}

	/// Whether the path the peer moved away from is still kept to fall back to
	#[cfg(test)]
	pub(crate) fn has_prev_path(&self) -> bool {
		route!(&self.inner, c => c.has_prev_path())
	}

	/// Bytes in flight on the current path, and its congestion window
	#[cfg(test)]
	pub(crate) fn in_flight_and_window(&self) -> (u64, u64) {
		route!(&self.inner, c => c.in_flight_and_window())
	}

	/// When the pacer's bucket is full again, or `None` if it is now
	#[cfg(test)]
	pub(crate) fn pacing_release(&mut self, now: Instant) -> Option<Instant> {
		route!(&mut self.inner, c => c.pacing_release(now))
	}

	/// The number of bytes of packets containing retransmittable frames that have not been
	/// acknowledged or declared lost.
	#[cfg(test)]
	pub(crate) fn bytes_in_flight(&self) -> u64 {
		route!(&self.inner, c => c.bytes_in_flight())
	}

	/// Forget the newest packet sent in the Data space, as making room for an ACK-only packet does.
	#[cfg(test)]
	pub(crate) fn forget_newest_sent_packet(&mut self) {
		route!(&mut self.inner, c => c.forget_newest_sent_packet())
	}

	/// What a test's observer reads to check that bytes in flight stay within the congestion
	/// window
	#[cfg(test)]
	pub(crate) fn window_state(&self) -> WindowState {
		route!(&self.inner, c => c.window_state())
	}

	/// Number of bytes worth of non-ack-only packets that may be sent
	#[cfg(test)]
	pub(crate) fn congestion_window(&self) -> u64 {
		route!(&self.inner, c => c.congestion_window())
	}

	/// When the receive rate cap next grants credit
	#[cfg(test)]
	pub(crate) fn receive_rate_deadline(&self) -> Option<Instant> {
		route!(&self.inner, c => c.receive_rate_deadline())
	}

	/// Whether no timers but keepalive, idle, rtt, pushnewcid, key discard, stale, and silent are running
	#[cfg(test)]
	pub(crate) fn is_idle(&self) -> bool {
		route!(&self.inner, c => c.is_idle())
	}

	/// Whether explicit congestion notification is in use on outgoing packets.
	#[cfg(test)]
	pub(crate) fn using_ecn(&self) -> bool {
		route!(&self.inner, c => c.using_ecn())
	}

	/// Leaves the current path's anti-amplification limit `budget` more bytes to send
	#[cfg(test)]
	pub(crate) fn set_anti_amplification_budget(&mut self, budget: u64) {
		route!(&mut self.inner, c => c.set_anti_amplification_budget(budget))
	}

	/// The number of received bytes in the current path
	#[cfg(test)]
	pub(crate) fn total_recvd(&self) -> u64 {
		route!(&self.inner, c => c.total_recvd())
	}

	#[cfg(test)]
	pub(crate) fn active_local_cid_seq(&self) -> (u64, u64) {
		route!(&self.inner, c => c.active_local_cid_seq())
	}

	/// Instruct the peer to replace previously issued CIDs by sending a NEW_CONNECTION_ID frame
	/// with updated `retire_prior_to` field set to `v`
	#[cfg(test)]
	pub(crate) fn rotate_local_cid(&mut self, v: u64, now: Instant) {
		route!(&mut self.inner, c => c.rotate_local_cid(v, now))
	}

	/// Check the current active remote CID sequence
	#[cfg(test)]
	pub(crate) fn active_rem_cid_seq(&self) -> u64 {
		route!(&self.inner, c => c.active_rem_cid_seq())
	}

	/// Returns the detected maximum udp payload size for the current path
	#[cfg(test)]
	pub(crate) fn path_mtu(&self) -> u16 {
		route!(&self.inner, c => c.path_mtu())
	}

	/// Storage size required for the largest packet known to be supported by the current path
	///
	/// Buffers passed to [`Connection::poll_transmit`] should be at least this large.
	pub fn current_mtu(&self) -> u16 {
		route!(&self.inner, c => c.current_mtu())
	}
}

#[cfg(test)]
impl Connection {
	/// Whether the last transmit reported the sender application-limited
	pub(crate) fn app_limited(&self) -> bool {
		route!(&self.inner, c => c.app_limited())
	}

	/// When each probe packet still in flight was sent, and the streams it resends data of
	pub(crate) fn bandwidth_probes_in_flight(&self) -> Vec<(Instant, crate::StreamId)> {
		route!(&self.inner, c => c.bandwidth_probes_in_flight().collect())
	}

	/// The one-path connection inside, for a test that reaches into its state
	pub(super) fn one(&mut self) -> &mut Conn<One> {
		match &mut self.inner {
			Inner::One(c) => c,
			_ => panic!("the connection runs the many-path route"),
		}
	}
}

/// What the multipath tests read and nudge; see [`Conn`]'s methods of the same names
#[cfg(test)]
impl Connection {
	pub(crate) fn local_cids(&self, id: PathId) -> Option<u64> {
		route!(&self.inner, c => c.local_cids(id))
	}

	pub(crate) fn has_remote_cid(&self, id: PathId) -> bool {
		route!(&self.inner, c => c.has_remote_cid(id))
	}

	pub(crate) fn peer_initial_max_path_id(&self) -> Option<PathId> {
		route!(&self.inner, c => c.peer_initial_max_path_id())
	}

	pub(crate) fn path_frames_in_flight(&self, id: PathId) -> usize {
		route!(&self.inner, c => c.path_frames_in_flight(id))
	}

	pub(crate) fn path_frames_pending(&self) -> bool {
		route!(&self.inner, c => c.path_frames_pending())
	}

	pub(crate) fn reordering(&self, id: PathId) -> Option<u32> {
		route!(&self.inner, c => c.reordering(id))
	}

	pub(crate) fn remote_max_path_id(&self) -> Option<PathId> {
		route!(&self.inner, c => c.remote_max_path_id())
	}

	pub(crate) fn local_max_path_id(&self) -> Option<PathId> {
		route!(&self.inner, c => c.local_max_path_id())
	}

	pub(crate) fn remote_status(&self, id: PathId) -> Option<crate::path::Status> {
		route!(&self.inner, c => c.remote_status(id))
	}

	pub(crate) fn remote_cid(&self, id: PathId) -> Option<crate::ConnectionId> {
		route!(&self.inner, c => c.remote_cid(id))
	}

	pub(crate) fn requeue_lost_new_cid(&mut self, id: PathId) {
		route!(&mut self.inner, c => c.requeue_lost_new_cid(id))
	}

	pub(crate) fn requeue_lost_new_token(&mut self, remote: std::net::SocketAddr) {
		route!(&mut self.inner, c => c.requeue_lost_new_token(remote))
	}

	pub(crate) fn path_remote(&self, id: PathId) -> Option<std::net::SocketAddr> {
		route!(&self.inner, c => c.path_remote(id))
	}

	pub(crate) fn holds_handshake_spaces(&self) -> bool {
		route!(&self.inner, c => c.holds_handshake_spaces())
	}

	pub(crate) fn requeue_lost_status(&mut self, id: PathId) {
		route!(&mut self.inner, c => c.requeue_lost_status(id))
	}

	pub(crate) fn force_key_update_early(&mut self) {
		route!(&mut self.inner, c => c.force_key_update_early())
	}

	pub(crate) fn key_phase(&self) -> bool {
		route!(&self.inner, c => c.key_phase())
	}
}

impl fmt::Debug for Connection {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		route!(&self.inner, c => c.fmt(f))
	}
}
