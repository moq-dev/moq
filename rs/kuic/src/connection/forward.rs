//! The public [`Connection`], which forwards each method to the copy compiled for its route.

use std::{net::SocketAddr, task::Poll, time::Duration};

use super::*;
use crate::path;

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
	// SAFETY: `inner` is a valid, initialized `Inner` behind a unique reference. `ptr::read` takes
	// a bitwise copy, leaving `*inner` logically moved out; nothing reads `*inner` again until
	// `ptr::write` puts `f`'s result there, which overwrites without dropping the stale bits, so the
	// value is dropped once, through `f`. If `f` unwinds instead, `abort` ends the process before
	// any destructor could reach the moved-out `*inner` (the caller's `Connection`), which would
	// otherwise drop it a second time.
	unsafe {
		let old = std::ptr::read(inner);
		std::ptr::write(inner, f(old));
	}
	std::mem::forget(abort);
}

impl Connection {
	/// Our address as reported by the peer on the handshake path, if any. The peer may lie.
	pub fn observed_address(&self) -> Option<SocketAddr> {
		route!(&self.inner, c => c.observed.map(|report| report.address))
	}

	/// Return the latest handshake-path report whose address differs from `previous`.
	///
	/// Start each observer at `None`. Intermediate reports may coalesce. After the last
	/// report, closing the connection fails this wait even if the peer never supported it.
	pub fn poll_observed_address(
		&mut self,
		waiter: &kio::Waiter,
		previous: Option<SocketAddr>,
	) -> Poll<Result<SocketAddr, Error>> {
		route!(&mut self.inner, c => {
			if let Some(report) = c.observed && previous != Some(report.address) {
				Poll::Ready(Ok(report.address))
			} else if let Some(err) = c.streams.waits.lost() {
				Poll::Ready(Err(err.clone()))
			} else {
				waiter.register(&mut c.streams.waits.observed_address);
				Poll::Pending
			}
		})
	}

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

	/// This end's [path limit](crate::transport::Config::max_paths) after negotiating multipath,
	/// or `None` before handshake completion or when either end opted out.
	///
	/// The peer's limit can further restrict how many paths can be opened.
	pub fn max_paths(&self) -> Option<std::num::NonZeroU8> {
		match &self.inner {
			Inner::One(_) => None,
			Inner::Many(c) => c.path_limit(),
		}
	}

	/// Whether path `id` holds a connection ID of the peer's
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn has_remote_cid(&self, id: crate::path::Id) -> bool {
		route!(&self.inner, c => c.has_remote_cid(id))
	}

	/// The address path `id` sends to
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn path_remote(&self, id: crate::path::Id) -> Option<SocketAddr> {
		route!(&self.inner, c => c.path_remote(id))
	}

	/// A 1-RTT packet carrying `payload` on path `id`, to the peer's connection ID it sends to
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn forge_packet_on(&mut self, now: Instant, id: crate::path::Id, payload: &[u8]) -> Vec<u8> {
		route!(&mut self.inner, c => c.forge_packet_on(now, id, payload))
	}

	/// Open a path from `open.local` to `open.remote` after negotiating multipath as a client.
	///
	/// The path waits for handshake confirmation and a connection ID from the peer before
	/// sending. [`Self::poll_path_event`] reports when it validates or is abandoned.
	/// [`Transmit::local`] identifies the local end to send from, including during validation.
	pub fn open_path(&mut self, now: Instant, open: path::Open) -> Result<path::Id, path::Error> {
		match &mut self.inner {
			Inner::One(c) if c.is_closed() => Err(path::Error::ConnectionLost),
			Inner::One(_) => Err(path::Error::NotNegotiated),
			Inner::Many(c) => c.open_path(now, open),
		}
	}

	/// Stop sending on a path, tell the peer, and retransmit outstanding data on another path.
	///
	/// Returns [`path::Error::Last`] if no other live path can take over. Use [`Self::close`]
	/// to end the connection. An abandoned path still occupies a slot while it drains.
	pub fn abandon_path(&mut self, now: Instant, id: path::Id) -> Result<(), path::Error> {
		match &mut self.inner {
			Inner::One(c) if c.is_closed() => Err(path::Error::ConnectionLost),
			// Its one path carries the connection, which only a close ends
			Inner::One(_) if id == path::Id::ZERO => Err(path::Error::Last),
			Inner::One(_) => Err(path::Error::Unknown),
			Inner::Many(c) => c.abandon_path(now, id),
		}
	}

	/// Where path `id` stands, or `None` once it is freed or if it never was
	pub fn path_state(&self, id: path::Id) -> Option<path::State> {
		match &self.inner {
			Inner::One(c) => (id == path::Id::ZERO).then(|| c.first_path_state()),
			Inner::Many(c) => c.path_state(id),
		}
	}

	/// Every path this end still holds in ID order, including abandoned paths still draining
	pub fn paths(&self) -> Vec<path::Id> {
		match &self.inner {
			Inner::One(_) => vec![path::Id::ZERO],
			Inner::Many(c) => c.paths().collect(),
		}
	}

	/// Wait for a path to change state. Changes between polls coalesce into the latest state.
	///
	/// For freed paths, at most [`Self::max_paths`] unreported abandonments are kept, dropping
	/// the oldest first. Use [`Self::paths`] for the current set.
	/// After pending events, connection loss ends the wait with an error. Without multipath
	/// this waits only for connection loss.
	pub fn poll_path_event(&mut self, waiter: &kio::Waiter) -> Poll<Result<path::Event, Error>> {
		route!(&mut self.inner, c => c.poll_path_event(waiter))
	}

	/// Path `id`'s own counters, with its own RTT, window, and MTU, or `None` once it is freed
	pub fn path_stats(&self, id: path::Id) -> Option<PathStats> {
		route!(&self.inner, c => c.path_stats(id))
	}

	/// Tell the peer how this end wants path `id` used and reconsider which path carries data.
	/// A path either end calls a backup carries data only while no available path answers.
	pub fn set_path_status(&mut self, id: path::Id, status: path::Status) -> Result<(), path::Error> {
		match &mut self.inner {
			Inner::One(c) if c.is_closed() => Err(path::Error::ConnectionLost),
			Inner::One(_) => Err(path::Error::NotNegotiated),
			Inner::Many(c) => c.set_path_status(id, status),
		}
	}

	/// Returns the next time at which `handle_timeout` should be called
	///
	/// The value returned may change after:
	/// - the application performed some I/O on the connection
	/// - a call was made to `handle_event`
	/// - a call to `poll_transmit`, whatever it returned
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
	/// [`Self::abandon_quiesce`] when it runs out. A stream opened once a quiesce began, abandoned
	/// or not, still opens, but its writer sees it stopped with `code` at once and only its reset
	/// goes out.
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

	/// Drop every stream and datagram the application has not read, once the connection is closed
	/// and no reader is left; does nothing before the close
	///
	/// Behind the private `_quiesce` feature, like [`Self::poll_quiesce`]: only a driver knows
	/// its last handle went.
	#[cfg(feature = "_quiesce")]
	pub fn discard_unread(&mut self) {
		route!(&mut self.inner, c => c.discard_unread())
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

	/// [`Self::poll_transmit`] without the wait
	#[cfg(any(test, feature = "_fuzz"))]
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
		replace_inner(&mut self.inner, |inner| match inner {
			Inner::One(one) => Inner::Many(Box::new(one.into_many(promote.now))),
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
	/// [`send::Stream::poll_stopped`]. There may still be data from the peer to receive.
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

	/// The streams with a waiter entry, to prove the map stays bounded
	#[cfg(test)]
	pub(crate) fn waiting_streams(&self) -> usize {
		route!(&self.inner, c => c.waiting_streams())
	}

	/// Assert that the receive lease books balance, for the fuzz target.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn check_leases(&self) {
		route!(&self.inner, c => c.check_leases())
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn ping(&mut self) {
		route!(&mut self.inner, c => c.ping())
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn force_key_update(&mut self) -> bool {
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

	#[cfg(any(test, feature = "_fuzz"))]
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

	/// The Original Destination Connection ID: the one the client chose for its first Initial
	///
	/// Both ends report the same one, across a Retry too, and it never changes, so it names the
	/// connection in logs. It is the `group_id` of the connection's qlog events.
	pub fn orig_dst_cid(&self) -> ConnectionId {
		route!(&self.inner, c => c.orig_dst_cid())
	}

	/// The latest socket address for this connection's peer
	pub fn remote_address(&self) -> SocketAddr {
		route!(&self.inner, c => c.remote_address())
	}

	/// Current best estimate of this connection's latency (round-trip-time)
	pub fn rtt(&self) -> Duration {
		route!(&self.inner, c => c.rtt())
	}

	/// Minimum measured RTT over the last 60 seconds on the data path, once sampled.
	pub fn min_rtt(&self) -> Option<Duration> {
		route!(&self.inner, c => c.min_rtt())
	}

	/// The connection's congestion controller
	#[cfg(test)]
	pub(crate) fn congestion_state(&self) -> &dyn congestion::Controller {
		route!(&self.inner, c => c.congestion_state())
	}

	/// Whether the congestion controller probes for bandwidth, so
	/// [`set_probe_target`](Self::set_probe_target) has any effect
	///
	/// Unrelated to [`Self::probes`], which reports liveness probing of a quiet peer.
	pub fn bandwidth_probes(&self) -> bool {
		route!(&self.inner, c => c.bandwidth_probes())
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
	/// as [`PathStats::sent_bandwidth_probe_bytes`]. A reset stream's data is never sent again.
	/// After a stall or little progress the sender waits a few seconds before retrying. If the
	/// controller stops a probe mid-climb, the sender can resume when the controller probes
	/// again. A changed target is retried at once. A controller that never probes ([`Self::bandwidth_probes`])
	/// ignores the target, and zero, the default, never probes.
	pub fn set_probe_target(&mut self, bytes_per_second: u64) {
		route!(&mut self.inner, c => c.set_probe_target(bytes_per_second))
	}

	/// Run congestion control with controllers `factory` builds, from `now` on
	///
	/// Each path, and each address a path still keeps from before a migration, gets a controller
	/// built from what it measured (smoothed RTT and current MTU) with fresh delivery counters,
	/// told the probe target and the ACK-frequency parameters in force. Paths opened or migrated
	/// to later build from `factory` too. A new controller hears nothing of the packets sent
	/// before it: their acknowledgements, losses, CE marks, and spurious losses go unreported,
	/// and count toward no persistent congestion, though they still count in flight until
	/// resolved. Whether the connection probes for bandwidth ([`Self::bandwidth_probes`]) follows
	/// the new controller, and an attempt to reach the probe target starts over.
	pub fn set_congestion(&mut self, now: Instant, factory: Arc<dyn congestion::Factory + Send + Sync>) {
		route!(&mut self.inner, c => c.set_congestion(now, factory))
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
	/// accepts RESET_STREAM_AT. Otherwise it sends a plain RESET_STREAM immediately.
	/// False until the peer's parameters arrive.
	pub fn reset_stream_at(&self) -> bool {
		route!(&self.inner, c => c.reset_stream_at())
	}

	/// The connection-wide receive window now in force; see [`Limits::receive_window`]
	pub fn receive_window(&self) -> std::num::NonZeroU64 {
		route!(&self.inner, c => c.receive_window())
	}

	/// The most receive credit one stream may hold: the largest per-stream window ever in force,
	/// since credit already granted outlives a shrink; see [`Limits::stream_receive_window`]
	pub fn stream_receive_window(&self) -> std::num::NonZeroU64 {
		route!(&self.inner, c => c.stream_receive_window())
	}

	/// Whether the connection probes a quiet peer and reports it stale ([`Self::is_stale`]): QUIC
	/// always does, and QMux does on the drafts that carry `QX_PING` (01 and later)
	///
	/// A probe goes out once the peer has been unheard for the probe interval, the configured
	/// [`Limits::ping_interval`] if it is shorter than the effective idle timeout, else one
	/// derived from that timeout ([`transport::ping_interval`]). Both probe up to an eighth of
	/// it early, so idle connections don't probe in lockstep. The peer turns stale once unheard
	/// for twice the interval, taken from our own idle timeout alone so a peer advertising a
	/// shorter one can't hasten it, and live again on the next packet heard. QUIC also asks for an ACK
	/// at least once per interval, on one of its own when it only receives, and turns stale once
	/// two intervals pass with sends unacknowledged, until the peer acknowledges something sent
	/// since. Only the idle timeout closes a quiet connection.
	pub fn probes(&self) -> bool {
		route!(&self.inner, c => c.probes())
	}

	/// Whether either direction has gone stale. See [`Self::probes`]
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
		match &mut self.inner {
			Inner::One(c) => {
				if let Some(promote) = c.handle_first_packet(now, remote, ecn, packet_number, packet, remaining)? {
					self.promote(promote);
				}
			}
			Inner::Many(c) => many(move || {
				let promoted = c.handle_first_packet(now, remote, ecn, packet_number, packet, remaining)?;
				debug_assert!(promoted.is_none(), "a connection moves routes once");
				Ok::<_, Error>(())
			})?,
		}
		Ok(())
	}

	/// Allow path MTU probes on this connection only when the socket prevents IP fragmentation.
	///
	/// Pass the same value as [`Endpoint::set_allow_mtud`](crate::endpoint::Endpoint::set_allow_mtud).
	/// Passing `false` stops new probes on every path. The driver must also discard any
	/// buffered probes before sending on a socket that may fragment. Passing `true`
	/// resumes discovery only if the transport configuration enables it.
	pub fn set_allow_mtud(&mut self, allow_mtud: bool) {
		route!(&mut self.inner, c => c.allow_mtud = allow_mtud)
	}

	/// Handle a change in the local address, i.e. an active migration
	pub fn local_address_changed(&mut self) {
		route!(&mut self.inner, c => c.local_address_changed())
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn disable_peer_ack_frequency(&mut self) {
		route!(&mut self.inner, c => c.disable_peer_ack_frequency())
	}

	/// Raises the first path's packet threshold, as late ACKs showing that much reordering would
	#[cfg(test)]
	pub(crate) fn set_reordering(&mut self, packets: u32) {
		route!(&mut self.inner, c => c.set_reordering(packets))
	}

	/// The `max_ack_delay` transport parameter the peer advertised
	#[cfg(test)]
	pub(crate) fn peer_max_ack_delay(&self) -> VarInt {
		route!(&self.inner, c => c.peer_max_ack_delay())
	}

	/// Pretends the peer advertised `delay` as its min_ack_delay, as a stack with a coarser timer
	/// does
	#[cfg(test)]
	pub(crate) fn set_peer_min_ack_delay(&mut self, delay: Duration) {
		route!(&mut self.inner, c => c.set_peer_min_ack_delay(delay))
	}

	#[cfg(test)]
	pub(crate) fn immediate_ack(&mut self) {
		route!(&mut self.inner, c => c.immediate_ack())
	}

	/// Decodes a packet, returning its decrypted payload, so it can be inspected in tests
	#[cfg(test)]
	pub(crate) fn decode_packet(&self, event: &ConnectionEvent) -> Option<Vec<u8>> {
		route!(&self.inner, c => c.decode_packet(event))
	}

	/// The largest packet number received in `space`, or `None` once the path dropped the space,
	/// as the many-path route does once the handshake is confirmed
	#[cfg(test)]
	pub(crate) fn largest_received(&self, space: SpaceId) -> Option<u64> {
		route!(&self.inner, c => c.largest_received(space))
	}

	/// Encrypts `payload` as this connection's next packet in `space`, untracked, so tests can
	/// send frames a correct peer never would
	#[cfg(test)]
	pub(crate) fn forge_packet(&mut self, now: Instant, space: SpaceId, payload: &[u8]) -> Vec<u8> {
		route!(&mut self.inner, c => c.forge_packet(now, space, payload))
	}

	/// Packet numbers taken with the current keys of `space`
	#[cfg(test)]
	pub(crate) fn sent_with_keys(&mut self, space: SpaceId) -> &mut u64 {
		route!(&mut self.inner, c => c.sent_with_keys(space))
	}

	/// The packet number this connection sends next in `space`, and the largest the peer
	/// acknowledged
	#[cfg(test)]
	pub(crate) fn packet_numbers(&self, space: SpaceId) -> (u64, Option<u64>) {
		route!(&self.inner, c => c.packet_numbers(space))
	}

	/// How many 1-RTT packets the data path holds as sent, and how many as lost
	#[cfg(test)]
	pub(crate) fn tracked_packets(&self) -> (usize, usize) {
		route!(&self.inner, c => c.tracked_packets())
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
	/// The largest path ID the peer lets this end use, once multipath started
	pub(crate) fn remote_max_path_id(&self) -> Option<crate::path::Id> {
		match &self.inner {
			Inner::One(_) => None,
			Inner::Many(c) => c.remote_max_path_id(),
		}
	}

	/// The largest path ID the peer's transport parameters let this end use at first
	pub(crate) fn peer_initial_max_path_id(&self) -> Option<crate::path::Id> {
		route!(&self.inner, c => c.peer_params.initial_max_path_id)
	}

	/// How many connection IDs of path 0 this end issued
	pub(crate) fn issued_cids(&self) -> u64 {
		route!(&self.inner, c => c.cids[c.cids.lowest()].local.issued())
	}

	/// Whether path 0 has received an ECN codepoint, which its ACKs then report counts for
	pub(crate) fn receiving_ecn(&self) -> bool {
		route!(&self.inner, c => c.paths[c.paths.lowest()].receiving_ecn)
	}

	/// Arm path 0's loss detection timer for `at`, whatever it holds in flight, as a timer left
	/// from an earlier state would be
	pub(crate) fn arm_loss_detection(&mut self, at: Instant) {
		route!(&mut self.inner, c => {
			let path = c.paths.lowest();
			c.paths[path].timers.set(PathTimer::LossDetection, at)
		})
	}

	/// Whether the connection or its path 0 still keeps a handshake space, which each drops once
	/// both are discarded
	pub(crate) fn holds_handshake_spaces(&self) -> bool {
		route!(&self.inner, c => c.holds_handshake_spaces())
	}

	/// Whether this end keeps the arrival times it reports in receive timestamps
	pub(crate) fn logs_receive_timestamps(&self) -> bool {
		route!(&self.inner, c => c.receive_timestamps.is_some())
	}

	/// Whether the last transmit reported the sender application-limited
	pub(crate) fn app_limited(&self) -> bool {
		route!(&self.inner, c => c.app_limited())
	}

	/// Sit the bandwidth probe out until `until`, as a missed attempt does
	pub(crate) fn sit_out_bandwidth_probe(&mut self, until: Instant) {
		route!(&mut self.inner, c => c.sit_out_bandwidth_probe(until))
	}

	/// The bytes the bandwidth probe may send now, its credit earned up to `now` as it would be
	pub(crate) fn bandwidth_probe_credit(&mut self, now: Instant) -> u64 {
		route!(&mut self.inner, c => c.bandwidth_probe_credit(now))
	}

	/// When each probe packet still in flight was sent, and the streams it resends data of
	pub(crate) fn bandwidth_probes_in_flight(&self) -> Vec<(Instant, crate::StreamId)> {
		route!(&self.inner, c => c.bandwidth_probes_in_flight().collect())
	}

	/// The one-path connection inside, for a test that reaches into its state before the handshake
	/// could move it
	pub(super) fn one(&mut self) -> &mut Conn<One> {
		match &mut self.inner {
			Inner::One(c) => c,
			Inner::Many(_) => panic!("the connection moved to the many-path route"),
		}
	}

	/// How many of path `id`'s connection IDs of this end's the peer holds
	pub(crate) fn local_cids(&self, id: crate::path::Id) -> Option<u64> {
		route!(&self.inner, c => c.local_cids(id))
	}

	/// The peer's connection ID path `id` sends to
	pub(crate) fn remote_cid(&self, id: crate::path::Id) -> Option<ConnectionId> {
		route!(&self.inner, c => c.remote_cid(id))
	}

	/// The stateless reset token path `id` expects from the peer
	pub(crate) fn reset_token(&self, id: crate::path::Id) -> Option<crate::token::ResetToken> {
		route!(&self.inner, c => c.reset_token(id))
	}

	/// How many of path `id`'s packets in flight carry multipath frames
	pub(crate) fn path_frames_in_flight(&self, id: crate::path::Id) -> usize {
		route!(&self.inner, c => c.path_frames_in_flight(id))
	}

	/// Whether multipath frames wait to be sent
	pub(crate) fn path_frames_pending(&self) -> bool {
		route!(&self.inner, c => c.path_frames_pending())
	}

	/// The largest path ID this end lets the peer use, once multipath started
	pub(crate) fn local_max_path_id(&self) -> Option<crate::path::Id> {
		route!(&self.inner, c => c.local_max_path_id())
	}

	/// How many path IDs are retired, and how many this end keeps as not yet spent
	pub(crate) fn retired_path_ids(&self) -> (u64, usize) {
		route!(&self.inner, c => c.retired_path_ids())
	}

	/// How many path IDs await the peer's acknowledgement of this end's PATH_ABANDON
	pub(crate) fn unanswered_abandons(&self) -> u64 {
		route!(&self.inner, c => c.unanswered_abandons())
	}

	/// How many path IDs hold connection IDs, either end's
	pub(crate) fn path_ids_with_cids(&self) -> usize {
		route!(&self.inner, c => c.path_ids_with_cids())
	}

	/// How many retirements of the peer's connection IDs are queued
	pub(crate) fn queued_retirements(&self) -> usize {
		route!(&self.inner, c => c.queued_retirements())
	}

	/// How many NEW_CONNECTION_ID frames are queued
	pub(crate) fn queued_new_cids(&self) -> usize {
		route!(&self.inner, c => c.queued_new_cids())
	}

	/// Path `id`'s packet threshold
	pub(crate) fn reordering(&self, id: crate::path::Id) -> Option<u32> {
		route!(&self.inner, c => c.reordering(id))
	}

	/// The current key phase
	pub(crate) fn key_phase(&self) -> bool {
		route!(&self.inner, c => c.key_phase())
	}

	/// Whether the previous key phase's keys are still kept
	pub(crate) fn holds_prev_keys(&self) -> bool {
		route!(&self.inner, c => c.holds_prev_keys())
	}

	/// The path carrying data
	pub(crate) fn data_path_id(&self) -> crate::path::Id {
		route!(&self.inner, c => c.data_path_id())
	}

	/// How the peer last said it wants path `id` used, which it may say before the path opens, and
	/// how many path IDs this end keeps that for
	pub(crate) fn remote_status(&self, id: crate::path::Id) -> (Option<crate::path::Status>, usize) {
		match &self.inner {
			Inner::One(_) => (None, 0),
			Inner::Many(c) => {
				let statuses = &c.route.remote_status;
				let status = statuses.iter().find(|(at, ..)| *at == id).map(|&(.., status)| status);
				(status, statuses.len())
			}
		}
	}

	/// Take back a PATH_NEW_CONNECTION_ID for `id` as lost, as loss detection does
	pub(crate) fn requeue_lost_new_cid(&mut self, id: crate::path::Id, sequence: u64) {
		route!(&mut self.inner, c => c.requeue_lost_new_cid(id, sequence))
	}

	/// The newest sequence this end issued for path `id`, 0 before it issued any
	pub(crate) fn newest_local_cid(&self, id: crate::path::Id) -> u64 {
		route!(&self.inner, c => c.newest_local_cid(id))
	}

	/// The oldest of this end's connection IDs for path `id` that expired and the peer has yet to
	/// retire
	#[cfg(test)]
	pub(crate) fn expired_unretired_cid(&self, id: crate::path::Id) -> Option<u64> {
		route!(&self.inner, c => c.expired_unretired_cid(id))
	}

	/// Take back a NEW_TOKEN for `remote` as lost, as loss detection does
	pub(crate) fn requeue_lost_new_token(&mut self, remote: SocketAddr) {
		route!(&mut self.inner, c => c.requeue_lost_new_token(remote))
	}

	/// Start a key update without waiting out the previous one's old keys, as a peer may
	pub(crate) fn force_key_update_early(&mut self) {
		route!(&mut self.inner, c => c.force_key_update_early())
	}

	/// Leave path `id` with `count` acknowledgement ranges far apart, due now or only heard
	pub(crate) fn spread_acks(&mut self, id: crate::path::Id, count: u64, due: bool, now: Instant) {
		route!(&mut self.inner, c => c.spread_acks(id, count, due, now))
	}

	/// The newest packet path `id` sent, and the STREAM bytes it carried
	pub(crate) fn newest_sent(&self, id: crate::path::Id) -> Option<(u64, u64)> {
		route!(&self.inner, c => c.newest_sent(id))
	}

	/// Whether the newest packet path `id` sent is tracked as ack-eliciting
	pub(crate) fn newest_ack_eliciting(&self, id: crate::path::Id) -> Option<bool> {
		route!(&self.inner, c => c.newest_ack_eliciting(id))
	}

	/// The token of the challenge path `id` sends its current address, if it challenges it
	pub(crate) fn path_challenge_token(&self, id: crate::path::Id) -> Option<u64> {
		route!(&self.inner, c => c.path_challenge_token(id))
	}

	/// Leave path `id` with one due acknowledgement range whose every field encodes at its widest
	pub(crate) fn widest_acks(&mut self, id: crate::path::Id) {
		route!(&mut self.inner, c => c.widest_acks(id))
	}

	/// Leave path `id`'s anti-amplification limit `budget` more bytes to send
	pub(crate) fn set_path_anti_amplification_budget(&mut self, id: crate::path::Id, budget: u64) {
		route!(&mut self.inner, c => c.set_path_anti_amplification_budget(id, budget))
	}

	/// Drop path ID `id`'s connection IDs of the peer's, as if none had come yet
	pub(crate) fn forget_remote_cids(&mut self, id: crate::path::Id) {
		route!(&mut self.inner, c => c.forget_remote_cids(id))
	}

	/// Whether path `id`'s acknowledgements are due
	pub(crate) fn acks_due(&self, id: crate::path::Id) -> bool {
		route!(&self.inner, c => c.acks_due(id))
	}

	/// When path `id`'s pacer releases what it held back, if it holds anything
	pub(crate) fn pacing_at(&self, id: crate::path::Id) -> Option<Instant> {
		route!(&self.inner, c => c.pacing_at(id))
	}

	/// When path `id`'s loss detection timer fires, if it is set
	pub(crate) fn loss_detection_at(&self, id: crate::path::Id) -> Option<Instant> {
		route!(&self.inner, c => c.loss_detection_at(id))
	}

	/// How many of path `id`'s probe timeouts fired since the peer last acknowledged a packet on it
	pub(crate) fn pto_count(&self, id: crate::path::Id) -> Option<u32> {
		route!(&self.inner, c => c.pto_count(id))
	}

	/// Queue a keep-alive probe on path `id`, as its keep-alive timer does
	pub(crate) fn queue_keep_alive_probe(&mut self, id: crate::path::Id) {
		route!(&mut self.inner, c => c.queue_keep_alive_probe(id))
	}

	/// When path `id`'s keep-alive timer fires, if it is set
	pub(crate) fn keep_alive_at(&self, id: crate::path::Id) -> Option<Instant> {
		route!(&self.inner, c => c.keep_alive_at(id))
	}

	/// When open path `id`'s own idle timer runs out, if it runs
	pub(crate) fn path_idle_at(&self, id: crate::path::Id) -> Option<Instant> {
		route!(&self.inner, c => c.path_idle_at(id))
	}

	/// The ACK-eliciting and reordering thresholds path `id` acknowledges by
	pub(crate) fn ack_thresholds(&self, id: crate::path::Id) -> Option<(u64, u64)> {
		route!(&self.inner, c => c.ack_thresholds(id))
	}

	/// The peer's limit on the connection IDs this end issues it per path
	pub(crate) fn peer_params_cids_limit(&self) -> u64 {
		route!(&self.inner, c => c.peer_params.issue_cids_limit())
	}
}

impl fmt::Debug for Connection {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		route!(&self.inner, c => c.fmt(f))
	}
}
