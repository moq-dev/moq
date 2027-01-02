//! The poll transport interface owned by `kixel-net`.
//!
//! Implement these traits for a transport, or wrap a backend at the application
//! boundary. `moq-tokio` and `moq-uring` provide their own adapters, and
//! [`memory`] links two peers in one process.
//! The async helpers only drive the required poll methods. Sessions take a
//! [`poll::Boxable`] transport, which adds thread bounds; wrap a thread-local
//! transport in a type that checks the thread on use (`moq-uring` has one).

use std::time::Duration;

pub mod memory;

/// Where a session's request target travels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Address {
	/// The transport's own request URI carries it (WebTransport, qmux over WebSocket).
	Uri,
	/// The MoQ SETUP carries it, because the transport has no request URI.
	Setup,
}

/// One connection's cumulative wire counters, which its transport updates as it sends and receives:
/// its bytes, its sender's losses and waits on the congestion controller and on the peer's
/// connection-level credit, and its receiver's holds on a spent receive window.
///
/// Clones share the counters, so stats read them without polling the session or keeping the
/// connection alive, and the final totals stay readable after it closes. Each counter is
/// independent: a transport records the ones it tracks, and the rest stay zero.
/// Use [`Wire::without_bytes`] when the transport cannot measure byte totals so stats
/// exclude its payload from wire overhead calculations.
///
/// A transport whose counts live outside it, such as a TCP socket's in the kernel, builds its
/// counters with [`Wire::from_source`] instead of pushing them as it carries traffic.
#[derive(Clone, Debug)]
pub struct Wire(std::sync::Arc<WireCounters>);

/// Reads a connection's counters on demand, for a transport that cannot cheaply push them as
/// it sends and receives, such as a TCP socket whose kernel counts its bytes.
///
/// Stats call it on every report and once more when the connection's stats end, so the
/// counters are current whenever stats read them, and an idle connection needs no timer.
/// Anyone else reading a sourced [`Wire`] sees the counts as of the last stats read.
pub trait WireSource: Send + Sync + 'static {
	/// Copy the counts this source tracks into `wire`, leaving the rest as they are.
	///
	/// Never keep a clone of `wire`: it owns this source, so the pair would never drop.
	fn refresh(&self, wire: &Wire);
}

#[derive(Default)]
struct WireCounters {
	/// Allocated only when a link watches the baseline.
	baseline: std::sync::OnceLock<Box<Baseline>>,
	bytes: Option<ByteCounters>,
	/// Dropped with the last clone of the counters, so a source must not hold its connection
	/// open past the connection's own end. Locked across each refresh: a source's setters are
	/// plain stores, so two overlapping refreshes could leave an older reading over a newer one.
	source: Option<std::sync::Mutex<Box<dyn WireSource>>>,
	credit_stalls: std::sync::atomic::AtomicU64,
	credit_stalled_us: std::sync::atomic::AtomicU64,
	credit_held_readers_us: std::sync::atomic::AtomicU64,
	credit_held_evicted_us: std::sync::atomic::AtomicU64,
	lost_bytes: std::sync::atomic::AtomicU64,
	cwnd_blocked_us: std::sync::atomic::AtomicU64,
	pacing_blocked_us: std::sync::atomic::AtomicU64,
}

/// The transport driver is the only writer. Skip the channel lock on an unchanged
/// millisecond reading. Zero means unreported, one means an explicit loss of signal.
#[derive(Default)]
struct Baseline {
	last: std::sync::atomic::AtomicU64,
	samples: kio::Producer<Option<Option<u64>>>,
}

#[derive(Debug, Default)]
struct ByteCounters {
	sent: std::sync::atomic::AtomicU64,
	received: std::sync::atomic::AtomicU64,
}

/// A duration in whole microseconds, saturating.
pub fn micros(time: Duration) -> u64 {
	u64::try_from(time.as_micros()).unwrap_or(u64::MAX)
}

impl std::fmt::Debug for WireCounters {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("WireCounters")
			.field("sourced", &self.source.is_some())
			.field("bytes", &self.bytes)
			.finish_non_exhaustive()
	}
}

impl Default for Wire {
	fn default() -> Self {
		Self::new()
	}
}

impl Wire {
	/// Create counters that start at zero.
	pub fn new() -> Self {
		Self(std::sync::Arc::new(WireCounters {
			bytes: Some(ByteCounters::default()),
			..Default::default()
		}))
	}

	/// Create counters for a transport that tracks credit or congestion but has no byte totals.
	/// Its zero byte readings must be excluded from wire overhead calculations.
	pub fn without_bytes() -> Self {
		Self(Default::default())
	}

	/// Whether the sent and received byte totals are measured, even when both are zero.
	pub fn counts_bytes(&self) -> bool {
		self.0.bytes.is_some()
	}

	/// Create counters that start at zero and that `source` refreshes whenever stats read them.
	pub fn from_source(source: impl WireSource) -> Self {
		Self(std::sync::Arc::new(WireCounters {
			bytes: Some(ByteCounters::default()),
			source: Some(std::sync::Mutex::new(Box::new(source))),
			..Default::default()
		}))
	}

	/// Copy the source's counts in, if these counters have one. Refreshes through any clone
	/// run one at a time, so the counts never move backward.
	pub fn refresh(&self) {
		if let Some(source) = &self.0.source {
			source
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.refresh(self);
		}
	}

	/// Whether a link is waiting for the connection's baseline. A transport that needs
	/// a socket query to sample RTT can skip it when there is no listener.
	pub fn watches_min_rtt(&self) -> bool {
		self.0.baseline.get().is_some_and(|baseline| baseline.samples.wanted())
	}

	/// Publish the transport's windowed minimum to links waiting on this connection.
	/// Call from the driver alongside the wire counters, even when no PROBE runs.
	pub fn set_min_rtt(&self, sample: Option<Duration>) {
		use std::sync::atomic::Ordering::Relaxed;
		let Some(baseline) = self.0.baseline.get() else { return };
		let ms = sample.map(|rtt| rtt.as_millis().min(u128::from(crate::route::MAX_COST)) as u64);
		let value = ms.map_or(1, |ms| ms + 2);
		if baseline.last.load(Relaxed) != value {
			baseline.last.store(value, Relaxed);
			*baseline.samples.write_any() = Some(ms);
		}
	}

	pub(crate) fn watch_min_rtt(&self) -> kio::Watch<Option<Option<u64>>> {
		self.0.baseline.get_or_init(Default::default).samples.consume().into()
	}

	/// The bytes sent so far, including transport framing and retransmissions.
	pub fn sent_bytes(&self) -> u64 {
		self.0
			.bytes
			.as_ref()
			.map_or(0, |bytes| bytes.sent.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// The bytes received so far, including transport framing.
	pub fn received_bytes(&self) -> u64 {
		self.0
			.bytes
			.as_ref()
			.map_or(0, |bytes| bytes.received.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// Record the cumulative bytes sent so far. Ignored for [`Self::without_bytes`].
	pub fn set_sent_bytes(&self, total: u64) {
		if let Some(bytes) = &self.0.bytes {
			bytes.sent.store(total, std::sync::atomic::Ordering::Relaxed);
		}
	}

	/// Record the cumulative bytes received so far. Ignored for [`Self::without_bytes`].
	pub fn set_received_bytes(&self, total: u64) {
		if let Some(bytes) = &self.0.bytes {
			bytes.received.store(total, std::sync::atomic::Ordering::Relaxed);
		}
	}

	/// The sent bytes declared lost so far, part of [`Self::sent_bytes`].
	pub fn lost_bytes(&self) -> u64 {
		self.0.lost_bytes.load(std::sync::atomic::Ordering::Relaxed)
	}

	/// Record the cumulative sent bytes declared lost so far.
	pub fn set_lost_bytes(&self, total: u64) {
		self.0.lost_bytes.store(total, std::sync::atomic::Ordering::Relaxed);
	}

	/// How long data ready to send waited on a full congestion window.
	pub fn cwnd_blocked(&self) -> Duration {
		Duration::from_micros(self.0.cwnd_blocked_us.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// How long data ready to send waited on the pacer.
	pub fn pacing_blocked(&self) -> Duration {
		Duration::from_micros(self.0.pacing_blocked_us.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// Record the cumulative time data ready to send waited on the congestion controller: on a
	/// full `cwnd`, or on the `pacing` that spreads sends at its rate.
	pub fn set_congestion_blocked(&self, cwnd: Duration, pacing: Duration) {
		self.0
			.cwnd_blocked_us
			.store(micros(cwnd), std::sync::atomic::Ordering::Relaxed);
		self.0
			.pacing_blocked_us
			.store(micros(pacing), std::sync::atomic::Ordering::Relaxed);
	}

	/// How many times the sender blocked with all the peer's connection credit (`MAX_DATA`) spent.
	pub fn credit_stalls(&self) -> u64 {
		self.0.credit_stalls.load(std::sync::atomic::Ordering::Relaxed)
	}

	/// How long the sender spent blocked on the peer's connection credit.
	pub fn credit_stalled(&self) -> Duration {
		Duration::from_micros(self.0.credit_stalled_us.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// Record the cumulative episodes and time the sender spent blocked on the peer's connection
	/// credit. An episode starts when a write blocks with every credited byte sent, and ends when
	/// the peer grants more; a write held by the local send window is not one.
	pub fn set_credit_stalls(&self, stalls: u64, stalled: Duration) {
		self.0.credit_stalls.store(stalls, std::sync::atomic::Ordering::Relaxed);
		self.0
			.credit_stalled_us
			.store(micros(stalled), std::sync::atomic::Ordering::Relaxed);
	}

	/// How long the peer had this side's whole receive window spent while a reader had data it
	/// had not looked at yet: a reader behind holding the window.
	pub fn credit_held_readers(&self) -> Duration {
		Duration::from_micros(self.0.credit_held_readers_us.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// How long the peer had this side's whole receive window spent while an evicted reader had
	/// not stopped its stream.
	pub fn credit_held_evicted(&self) -> Duration {
		Duration::from_micros(self.0.credit_held_evicted_us.load(std::sync::atomic::Ordering::Relaxed))
	}

	/// Record the cumulative time the peer had the whole receive window spent while eviction
	/// waited on `readers` behind or on `evicted` readers yet to stop their streams.
	pub fn set_credit_held(&self, readers: Duration, evicted: Duration) {
		self.0
			.credit_held_readers_us
			.store(micros(readers), std::sync::atomic::Ordering::Relaxed);
		self.0
			.credit_held_evicted_us
			.store(micros(evicted), std::sync::atomic::Ordering::Relaxed);
	}
}

/// The rate a transport's sender probes up to, which the session sets and the transport reads.
///
/// A sender raises the congestion estimate while the connection is app-limited below
/// this target, so a rate the session wants to send can be funded once the path has room.
/// Probing to it is local, so it never reaches the wire.
///
/// Clones share one value, which starts at zero: nothing to probe for.
#[derive(Clone, Debug, Default)]
pub struct Probe(
	/// The link's own target and the one of the service that runs over it as a session, which
	/// each sets apart from the other: the sender probes up to the higher.
	std::sync::Arc<[std::sync::atomic::AtomicU64; 2]>,
	/// Whether this handle sets the service's.
	bool,
);

impl Probe {
	/// Create a target of zero.
	pub fn new() -> Self {
		Self::default()
	}

	/// The rate to probe up to; zero means don't probe.
	pub fn target(&self) -> crate::Rate {
		let [link, service] = &*self.0;
		let load = |target: &std::sync::atomic::AtomicU64| target.load(std::sync::atomic::Ordering::Relaxed);
		crate::Rate::from_bps(load(link).max(load(service)))
	}

	/// Set the rate to probe up to.
	pub fn set_target(&self, rate: crate::Rate) {
		let [link, service] = &*self.0;
		let target = if self.1 { service } else { link };
		target.store(rate.as_bps(), std::sync::atomic::Ordering::Relaxed);
	}

	/// The same sender, for the service that runs over the link as a session.
	pub(crate) fn service(mut self) -> Self {
		self.1 = true;
		self
	}
}

/// Connection-level metrics a transport reports, beyond the byte counts its [`Wire`] holds.
///
/// Methods return `Option`: `None` means the implementation doesn't track
/// this metric, while `Some(0)` means actually zero.
pub trait Metrics {
	/// Total bytes lost (detected via retransmission or acknowledgement).
	fn bytes_lost(&self) -> Option<u64> {
		None
	}

	/// Total number of datagrams sent.
	fn packets_sent(&self) -> Option<u64> {
		None
	}

	/// Total number of datagrams received.
	fn packets_received(&self) -> Option<u64> {
		None
	}

	/// Total number of datagrams detected as lost.
	fn packets_lost(&self) -> Option<u64> {
		None
	}

	/// Smoothed round-trip time estimate.
	fn rtt(&self) -> Option<Duration> {
		None
	}

	/// Minimum measured round trip over the last 60 seconds, once sampled.
	fn min_rtt(&self) -> Option<Duration> {
		None
	}

	/// Estimated available send bandwidth.
	fn estimated_send_rate(&self) -> Option<crate::Rate> {
		None
	}

	/// Total receive streams evicted because incomplete messages exhausted the receive window.
	fn streams_evicted(&self) -> Option<u64> {
		None
	}
}

/// The metrics of a transport that tracks none.
struct Untracked;
impl Metrics for Untracked {}

/// The receive credit a transport grants its peer, which bounds what a stream the session
/// stops reading still holds.
///
/// A session's ingest pauses a group's stream while the group's fastest reader is far behind,
/// so flow control pushes back to the publisher. On a transport that shapes a stream's credit
/// ([`poll::RecvStream::set_window`]), a paused stream is granted nothing more and drains what
/// it was granted: a small allowance, which shrinks with each stream the session shapes yet sums
/// to about half the shared `connection` window however many there are. On any other, a paused
/// stream is not read and holds its `stream` window, so the session pauses only as many as fit
/// in half the `connection` window; the rest keep reading. See [`poll::Session::receive_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiveWindow {
	/// The connection-wide receive window, in bytes, or `None` when streams share none.
	pub connection: Option<std::num::NonZeroU64>,
	/// The most receive credit one stream may hold, in bytes.
	pub stream: u64,
}

impl ReceiveWindow {
	/// A connection-wide window of `connection` bytes, if any, of which one stream holds at
	/// most `stream`.
	pub fn new(connection: Option<std::num::NonZeroU64>, stream: u64) -> Self {
		Self { connection, stream }
	}
}

/// The smallest connection receive window a transport that leases may offer: 1 MiB.
///
/// A session keeps each unit it is still assembling leased, and a unit larger than the
/// window can never complete, so no protocol may assemble a unit that, with its framing,
/// exceeds this.
pub const MIN_RECEIVE_WINDOW: u64 = 1024 * 1024;

/// Limits to change on a live session with [`poll::Session::set_limits`]. Each `None` leaves
/// its limit as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// The connection-wide receive window, in bytes.
	pub receive_window: Option<std::num::NonZeroU64>,
}

/// Why a transport did not apply [`Limits`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LimitsError {
	/// The transport cannot change these limits on a live session.
	#[error("the transport cannot change these limits")]
	Unsupported,
	/// The transport refused the values, with its reason.
	#[error("limits refused: {0}")]
	Refused(String),
}

/// Whether a session heard from its peer lately, on a transport that probes a quiet peer.
///
/// The transport probes once the peer has been unheard for its PING interval, the configured
/// one if it is shorter than the idle timeout, else 3/10 of that timeout (QUIC and QMux up to an eighth
/// early, so idle sessions don't probe in lockstep), and reports the peer
/// [`Stale`](Self::Stale) once unheard for twice the interval. QUIC also asks for an ACK at least
/// once per interval, however much it hears, and reports `Stale` after two intervals with sends
/// unacknowledged, so a cut either way shows within three intervals. Only the idle timeout closes a
/// quiet peer. A peer's shorter idle timeout speeds up probing, never `Stale`, which counts the
/// interval our own settings give.
///
/// Evidence about the whole session, never one track: a quiet track on a live session stays
/// live.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Liveness {
	/// Neither direction has timed out.
	#[default]
	Live,
	/// The peer went quiet or stopped acknowledging QUIC sends for twice the probe interval.
	Stale,
}

/// The typed transport condition when no application code was received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CloseKind {
	/// The transport failed without a more specific classification.
	#[default]
	Transport,
	/// The connection reached its idle deadline.
	IdleTimeout,
	/// This endpoint closed the connection locally.
	Closed,
	/// The transport evicted this stream: incomplete messages had spent the receive window,
	/// and this stream ranked lowest.
	Evicted,
}

/// A transport failure with optional session and stream application codes.
///
/// Session codes and stream codes belong to separate registries.
pub trait Error: std::error::Error + Send + Sync + 'static {
	/// The typed transport condition, independent of application close codes.
	fn close_kind(&self) -> CloseKind {
		CloseKind::Transport
	}
	/// Returns the error code and reason if this was an application error.
	///
	/// Close reasons are exposed as UTF-8 strings at the transport boundary.
	fn session_error(&self) -> Option<(u32, String)>;

	/// Returns the error code if this was a stream error.
	fn stream_error(&self) -> Option<u32> {
		None
	}
}

/// Poll operations and their async helpers.
pub mod poll {
	/// The outgoing and incoming halves of a bidirectional stream.
	pub type BiStreams<S> = (<S as Session>::SendStream, <S as Session>::RecvStream);
	use std::task::{Context, Poll, ready};

	use std::collections::VecDeque;

	use super::{Error, Metrics, Untracked};
	use bytes::{Buf, Bytes, BytesMut};

	/// A transport session, shared by reference between the tasks that use it.
	///
	/// Every session operation takes `&self` and keeps no per-caller progress between polls: the
	/// caller owns the [`kio::Waiter`] it parks, so an abandoned wait leaves nothing behind.
	/// Share a session with [`Arc`](std::sync::Arc) rather than cloning it. Poll operations
	/// never borrow caller buffers between calls, and shared resources must not be held
	/// across a wait. Implementations register the supplied waiter before Pending.
	pub trait Session: 'static {
		/// The outgoing stream type.
		type SendStream: SendStream;

		/// The incoming stream type.
		type RecvStream: RecvStream;

		/// The error type for every operation on this session.
		type Error: Error;

		/// Poll for a unidirectional stream created by the peer.
		fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>>;

		/// Poll for a bidirectional stream created by the peer.
		fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<BiStreams<Self>, Self::Error>>;

		/// Poll to open a unidirectional stream scheduled by `options`, which blocks while
		/// there are too many concurrent streams.
		fn poll_open_uni(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<Self::SendStream, Self::Error>>;

		/// Poll to open a bidirectional stream, its sending half scheduled by `options`, which
		/// blocks while there are too many concurrent streams.
		fn poll_open_bi(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<BiStreams<Self>, Self::Error>>;

		/// Open a send group at `priority`, or `None` when the transport orders streams by
		/// their own priority alone.
		///
		/// Streams that join a group, through [`SendOptions`] or [`SendStream::set_group`], and
		/// datagrams sent in it share bytes with the session's
		/// other groups: a higher priority group preempts every lower one, and groups of equal
		/// priority get an equal share of bytes however many streams each has queued. Streams
		/// outside every group go before all of them. The group is released once its last
		/// handle is dropped and its streams finish.
		fn send_group(&self, priority: i64) -> Option<<Self::SendStream as SendStream>::Group>;

		/// Send the remaining bytes as one datagram scheduled by `options`, best-effort.
		///
		/// Consumes the buffer on success. On error the cursor may have advanced.
		/// Chain a header onto a [`Bytes`] payload so transports can retain the payload
		/// without copying it.
		///
		/// The datagram is ranked among its group's streams by its priority, like a stream's
		/// own [priority](SendStream::set_priority), and goes ahead of a stream of equal
		/// priority. Without a group it is ranked among the ungrouped streams. A transport that
		/// cannot rank datagrams against streams ignores `options`.
		///
		/// Never blocks: a transport with no room drops a queued datagram, the lowest priority
		/// first where it can tell, exactly as the network is allowed to.
		///
		/// Accepting a datagram is not delivery. QUIC datagrams may still be dropped:
		/// - Network congestion.
		/// - Random packet loss.
		/// - Payload is larger than `max_datagram_size()`
		/// - Peer is not receiving datagrams.
		fn send_datagram_buf(
			&self,
			payload: &mut dyn Buf,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Result<(), Self::Error>;

		/// Poll until the transport has little queued ahead of a datagram sent with `options`.
		///
		/// [`send_datagram_buf`](Self::send_datagram_buf) takes one either way, dropping what it
		/// has no room for. This is for a sender with queues of its own, which waits here so
		/// that it decides there what goes next and what is lost. A transport that sends in
		/// groups counts only what is queued in the one `options` names, so a group that queues
		/// too much holds up no other. Its room is a few milliseconds of what it sends.
		///
		/// The default is always ready, for a transport that cannot tell.
		fn poll_datagram_ready(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<(), Self::Error>> {
			let _ = (waiter, options);
			Poll::Ready(Ok(()))
		}

		/// Poll for a datagram from the network.
		fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>>;

		/// The maximum size of a datagram that can be sent.
		fn max_datagram_size(&self) -> usize;

		/// Return the application protocol negotiated for this session, if any.
		///
		/// For WebTransport over HTTP/3 this is the selected WebTransport subprotocol;
		/// for raw QUIC it is the negotiated ALPN. Return `None` if the transport does
		/// not negotiate either or the ALPN is not valid UTF-8. This is required rather
		/// than defaulted: a transport that negotiates an application protocol and
		/// forgets to report it is a silent bug, and the default hid that.
		fn protocol(&self) -> Option<&str>;

		/// Return where this transport carries the request target.
		fn address(&self) -> super::Address;

		/// Close the connection immediately with a code and reason.
		///
		/// Idempotent, and deliberately infallible: closing an already-closed connection
		/// achieved what the caller asked for, and there is nothing they could do with an
		/// error.
		fn close(&self, code: u32, reason: &str);

		/// Poll until the connection is closed by either side.
		fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error>;

		/// Return connection-level metrics; by default, none are tracked.
		fn metrics(&self) -> impl Metrics {
			Untracked
		}

		/// Return the wire counters this transport updates, or `None` when it tracks none.
		fn wire(&self) -> Option<super::Wire> {
			None
		}

		/// Return the target this transport's sender probes up to, or `None` when it has no sender.
		///
		/// The session sets the target; see [`super::Probe`]. Without a sender nothing probes,
		/// so the congestion estimate stops rising while the connection is app-limited.
		fn probe(&self) -> Option<super::Probe> {
			None
		}

		/// Return the receive windows now in force, or `None` when the transport cannot say.
		///
		/// Read whenever the session considers pausing a stream, so a window changed on a live
		/// connection is followed. Without one, the session cannot bound the credit a paused
		/// stream holds, so it never pauses one: ingest reads every stream as it arrives and
		/// sheds what its readers fall behind on.
		fn receive_window(&self) -> Option<super::ReceiveWindow> {
			None
		}

		/// Whether [`SendStream::poll_acked`] observes the peer's acknowledgments.
		/// Leave false when it observes only handoff to a reliable link or local buffering.
		fn peer_acks(&self) -> bool {
			false
		}

		/// Whether [`SendStream::reset_at`] still delivers its prefix to the peer's reader, such as
		/// over raw QUIC with RESET_STREAM_AT negotiated, but never over WebTransport, whose browser
		/// API may discard it anyway. A plain RESET_STREAM lets the peer discard bytes it has not
		/// read, even acknowledged ones, so the default is `false`.
		fn reliable_reset(&self) -> bool {
			false
		}

		/// Apply `limits` to the live session, such as to open the receive window a server held
		/// back until it admitted the peer.
		///
		/// Errors with [`LimitsError::Unsupported`](super::LimitsError::Unsupported) when the
		/// transport cannot change them, which is the default: such a transport holds nothing
		/// back to open.
		fn set_limits(&self, limits: super::Limits) -> Result<(), super::LimitsError> {
			let _ = limits;
			Err(super::LimitsError::Unsupported)
		}

		/// Whether the transport probes a quiet peer and reports its [`Liveness`](super::Liveness)
		/// through [`poll_liveness`](Self::poll_liveness), such as native QUIC and qmux draft-01
		/// and newer. The default is `false`: browser WebTransport and qmux draft-00 have no ping.
		fn probes(&self) -> bool {
			false
		}

		/// Poll until the peer's liveness differs from `last`, returning it. Pending forever on a
		/// transport that doesn't [`probe`](Self::probes). A session polls it only when
		/// [`probes`](Self::probes) is true, so a wrapper forwards both.
		fn poll_liveness(&self, waiter: &kio::Waiter, last: super::Liveness) -> Poll<super::Liveness> {
			let _ = (waiter, last);
			Poll::Pending
		}

		/// Accept the next unidirectional stream opened by the peer.
		fn accept_uni(&self) -> AcceptUni<'_, Self> {
			AcceptUni::new(self)
		}

		/// Accept the next bidirectional stream opened by the peer.
		fn accept_bi(&self) -> AcceptBi<'_, Self> {
			AcceptBi::new(self)
		}

		/// Open a unidirectional stream scheduled by `options`, waiting for stream credit if
		/// necessary.
		fn open_uni<'a>(
			&'a self,
			options: SendOptions<'a, <Self::SendStream as SendStream>::Group>,
		) -> OpenUni<'a, Self> {
			OpenUni {
				session: self,
				options,
				park: kio::Park::default(),
			}
		}

		/// Open a bidirectional stream, its sending half scheduled by `options`, waiting for
		/// stream credit if necessary.
		fn open_bi<'a>(
			&'a self,
			options: SendOptions<'a, <Self::SendStream as SendStream>::Group>,
		) -> OpenBi<'a, Self> {
			OpenBi {
				session: self,
				options,
				park: kio::Park::default(),
			}
		}

		/// Receive the next datagram from the peer.
		fn recv_datagram(&self) -> RecvDatagram<'_, Self> {
			RecvDatagram::new(self)
		}

		/// Wait until the session is closed by either side, returning the reason.
		fn closed(&self) -> SessionClosed<'_, Self> {
			SessionClosed::new(self)
		}
	}

	/// One in-flight `poll_*` operation as a [`Future`]: the helpers below are
	/// named types (not `impl Future`) so their `Send`-ness stays inferred from
	/// the transport; an opaque return type in a trait would hide it. Each holds
	/// the [`kio::Park`] that keeps its waiter registered between polls.
	macro_rules! poll_future {
		($(#[$doc:meta])* $name:ident, $bound:path, $poll:ident, $out:ty) => {
			$(#[$doc])*
			pub struct $name<'a, S: ?Sized> {
				inner: &'a S,
				park: kio::Park,
			}

			impl<'a, S: ?Sized> $name<'a, S> {
				fn new(inner: &'a S) -> Self {
					Self {
						inner,
						park: kio::Park::default(),
					}
				}
			}

			impl<S: $bound + ?Sized> Future for $name<'_, S> {
				type Output = $out;

				fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
					let this = &mut *self;
					this.park.poll(cx, |waiter| this.inner.$poll(waiter))
				}
			}
		};
	}

	poll_future!(
		/// A pending [`Session::accept_uni`].
		AcceptUni, Session, poll_accept_uni, Result<S::RecvStream, S::Error>);
	poll_future!(
		/// A pending [`Session::accept_bi`].
		AcceptBi, Session, poll_accept_bi, Result<BiStreams<S>, S::Error>);
	/// One in-flight open, which polls with the same options until it resolves.
	macro_rules! open_future {
		($(#[$doc:meta])* $name:ident, $poll:ident, $out:ty) => {
			$(#[$doc])*
			pub struct $name<'a, S: Session + ?Sized> {
				session: &'a S,
				options: SendOptions<'a, <S::SendStream as SendStream>::Group>,
				park: kio::Park,
			}

			impl<S: Session + ?Sized> Future for $name<'_, S> {
				type Output = $out;

				fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
					let this = self.get_mut();
					this.park.poll(cx, |waiter| this.session.$poll(waiter, this.options))
				}
			}
		};
	}

	open_future!(
		/// A pending [`Session::open_uni`].
		OpenUni, poll_open_uni, Result<S::SendStream, S::Error>);
	open_future!(
		/// A pending [`Session::open_bi`].
		OpenBi, poll_open_bi, Result<BiStreams<S>, S::Error>);
	poll_future!(
		/// A pending [`Session::recv_datagram`].
		RecvDatagram, Session, poll_recv_datagram, Result<Bytes, S::Error>);
	poll_future!(
		/// A pending [`Session::closed`].
		SessionClosed, Session, poll_closed, S::Error);
	poll_future!(
		/// A pending [`SendStream::closed`].
		SendClosed, SendStream, poll_closed, Result<(), S::Error>);

	/// A session shared with the client or server that runs it, so the caller can still close
	/// or watch it.
	impl<S: Session + ?Sized> Session for std::sync::Arc<S> {
		type SendStream = S::SendStream;
		type RecvStream = S::RecvStream;
		type Error = S::Error;

		fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
			(**self).poll_accept_uni(waiter)
		}

		fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<BiStreams<Self>, Self::Error>> {
			(**self).poll_accept_bi(waiter)
		}

		fn poll_open_uni(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<Self::SendStream, Self::Error>> {
			(**self).poll_open_uni(waiter, options)
		}

		fn poll_open_bi(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<BiStreams<Self>, Self::Error>> {
			(**self).poll_open_bi(waiter, options)
		}

		fn send_group(&self, priority: i64) -> Option<<Self::SendStream as SendStream>::Group> {
			(**self).send_group(priority)
		}

		fn send_datagram_buf(
			&self,
			payload: &mut dyn bytes::Buf,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Result<(), Self::Error> {
			(**self).send_datagram_buf(payload, options)
		}

		fn poll_datagram_ready(
			&self,
			waiter: &kio::Waiter,
			options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
		) -> Poll<Result<(), Self::Error>> {
			(**self).poll_datagram_ready(waiter, options)
		}

		fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>> {
			(**self).poll_recv_datagram(waiter)
		}

		fn max_datagram_size(&self) -> usize {
			(**self).max_datagram_size()
		}

		fn protocol(&self) -> Option<&str> {
			(**self).protocol()
		}

		fn address(&self) -> super::Address {
			(**self).address()
		}

		fn close(&self, code: u32, reason: &str) {
			(**self).close(code, reason)
		}

		fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
			(**self).poll_closed(waiter)
		}

		fn metrics(&self) -> impl Metrics {
			(**self).metrics()
		}

		fn wire(&self) -> Option<super::Wire> {
			(**self).wire()
		}

		fn probe(&self) -> Option<super::Probe> {
			(**self).probe()
		}

		fn receive_window(&self) -> Option<super::ReceiveWindow> {
			(**self).receive_window()
		}

		fn peer_acks(&self) -> bool {
			(**self).peer_acks()
		}

		fn reliable_reset(&self) -> bool {
			(**self).reliable_reset()
		}

		fn set_limits(&self, limits: super::Limits) -> Result<(), super::LimitsError> {
			(**self).set_limits(limits)
		}

		fn probes(&self) -> bool {
			(**self).probes()
		}

		fn poll_liveness(&self, waiter: &kio::Waiter, last: super::Liveness) -> Poll<super::Liveness> {
			(**self).poll_liveness(waiter, last)
		}
	}

	/// A transport that the async client and server can box:
	/// the session, its streams, send groups, and errors are thread-safe.
	/// Implemented automatically.
	///
	/// Boxing is what compiles the session code once per binary rather than once per
	/// transport.
	pub trait Boxable:
		Session<SendStream: Send + Sync + SendStream<Group: Send + Sync, Offset: Send + Sync>, RecvStream: Send + Sync>
		+ Send
		+ Sync
	{
	}

	impl<S> Boxable for S where
		S: Session<
				SendStream: Send + Sync + SendStream<Group: Send + Sync, Offset: Send + Sync>,
				RecvStream: Send + Sync,
			> + Send
			+ Sync
	{
	}

	/// The send group of a session's streams.
	/// Shorthand for the stream group type of a session's send streams.
	pub type GroupOf<S> = <<S as Session>::SendStream as SendStream>::Group;

	/// How an outgoing stream or datagram is scheduled, like W3C WebTransport's send options.
	///
	/// The default is ungrouped at priority 0.
	#[derive(Debug)]
	pub struct SendOptions<'a, G> {
		/// The send group to join, from [`Session::send_group`], or `None` for the ungrouped
		/// streams that go before every group.
		pub group: Option<&'a G>,
		/// The priority within the group, like [`SendStream::set_priority`]: higher goes first.
		pub priority: i64,
	}

	impl<G> Default for SendOptions<'_, G> {
		fn default() -> Self {
			Self {
				group: None,
				priority: 0,
			}
		}
	}

	impl<G> Clone for SendOptions<'_, G> {
		fn clone(&self) -> Self {
			*self
		}
	}

	impl<G> Copy for SendOptions<'_, G> {}

	/// A transport's send group, from [`Session::send_group`].
	///
	/// Clones share the group.
	pub trait SendGroup: Clone + 'static {
		/// Change the group's priority: higher preempts lower.
		fn set_priority(&mut self, priority: i64);
	}

	/// The send group of a transport that has none, which cannot be constructed.
	#[derive(Clone, Debug)]
	pub enum Ungrouped {}

	impl SendGroup for Ungrouped {
		fn set_priority(&mut self, _: i64) {
			match *self {}
		}
	}

	/// An outgoing stream with partial writes, priorities, and reset codes.
	pub trait SendStream: 'static {
		/// The error type for every operation on this stream.
		type Error: Error;

		/// The transport's send group, [`Ungrouped`] for a transport without them.
		type Group: SendGroup;

		/// A position in the stream, minted only by [`offset`](Self::offset), for
		/// [`poll_acked`](Self::poll_acked). `()` for a transport that cannot see acknowledgments.
		type Offset: 'static;

		/// The position just past every byte written so far.
		fn offset(&self) -> Self::Offset;

		/// Poll until every byte below `offset` reaches the peer unless the session fails.
		///
		/// That is once the peer acknowledged them, or, over a reliable link such as qmux's TCP,
		/// once the link took them, so a reset can no longer discard them. Errors once those
		/// bytes can never get there: the stream was reset by either side or the session closed.
		/// Bytes already acknowledged stay so after a reset or stop. The default, for a transport
		/// that cannot see acknowledgments, is ready at once: the bytes it took are all it knows.
		/// An offset minted by another stream may panic.
		fn poll_acked(&self, waiter: &kio::Waiter, offset: &Self::Offset) -> Poll<Result<(), Self::Error>> {
			let _ = (waiter, offset);
			Poll::Ready(Ok(()))
		}

		/// Observe the transmitted prefix across a reset, even after the handle drops.
		///
		/// Before resetting, pass an offset minted by this stream. Reports the number
		/// of bytes below it still unsent and outside the acknowledged prefix, respectively.
		/// The first report fixes the sent boundary. Later reports only advance delivery
		/// up to it. Reports run inline and must not block or call back into the transport.
		/// Observation is best effort and defaults to no reports.
		fn observe_acks(&self, offset: &Self::Offset, report: Box<dyn FnMut(u64, u64) + Send + Sync>) {
			let _ = (offset, report);
		}

		/// How many of the bytes below `offset` have yet to go out on the wire once.
		///
		/// Bytes still queued in the transport have not; a byte that went out stays so after a
		/// reset or a stop, whether or not it ever arrives, and a retransmit sends nothing new.
		/// It never waits: [`poll_acked`](Self::poll_acked) waits on what follows. The default,
		/// for a transport that cannot see transmissions, is zero: the bytes it took are all it
		/// knows. An offset minted by another stream may panic.
		fn unsent(&self, offset: &Self::Offset) -> u64 {
			let _ = offset;
			0
		}

		/// Poll to write some of the buffer to the stream, returning how many bytes were
		/// written. See [`poll_write_buf`](Self::poll_write_buf) for the partial-write
		/// contract, which this shares.
		fn poll_write(&mut self, waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>>;

		/// Poll to write some of the given buffer to the stream, advancing it by the
		/// number of bytes written. This may be less than the whole buffer, so callers
		/// loop.
		///
		/// # Partial writes
		///
		/// Implementations must not advance `buf` past the bytes they accepted for
		/// sending. (Whether those bytes reach the peer is a separate matter: a reset
		/// or a dead connection can still discard accepted bytes.) A returned
		/// [`Poll::Pending`] must leave `buf` exactly where the accepted bytes end.
		/// Callers race writes against other work, so a byte taken from `buf` but never
		/// accepted becomes a silent hole in the stream, which the peer decodes as a
		/// truncated or garbage frame. Wait for send capacity *before* consuming from
		/// `buf`, never after.
		///
		/// Override this to avoid a copy when the underlying transport can take
		/// ownership of `buf`'s bytes: see [`Buf::copy_to_bytes`], which is free for a
		/// [`Bytes`] source.
		fn poll_write_buf<B: Buf>(&mut self, waiter: &kio::Waiter, buf: &mut B) -> Poll<Result<usize, Self::Error>> {
			let size = ready!(self.poll_write(waiter, buf.chunk()))?;
			buf.advance(size);
			Poll::Ready(Ok(size))
		}

		/// Write like [`Self::poll_write_buf`], finishing as soon as the buffer drains.
		/// An empty buffer sends FIN immediately. Retry partial writes with the remainder.
		fn poll_write_buf_fin<B: Buf>(
			&mut self,
			waiter: &kio::Waiter,
			buf: &mut B,
		) -> Poll<Result<usize, Self::Error>> {
			let n = if buf.has_remaining() {
				ready!(self.poll_write_buf(waiter, buf))?
			} else {
				0
			};
			if !buf.has_remaining() {
				self.finish()?;
			}
			Poll::Ready(Ok(n))
		}

		/// Set the priority within the stream's send group, or session-wide when ungrouped.
		///
		/// Streams with higher values will be sent first, but are not guaranteed to
		/// arrive first. This matches the W3C WebTransport `sendOrder` convention.
		///
		/// Backends with a narrower priority saturate or approximate it, so treat the
		/// ordering as best-effort.
		fn set_priority(&mut self, priority: i64);

		/// Move the stream into `group`, which belongs to this stream's session.
		fn set_group(&mut self, group: &Self::Group);

		/// Mark the stream as finished, erroring on any future writes.
		///
		/// [`reset`](Self::reset) can still be called to abandon any queued data.
		/// [`poll_closed`](Self::poll_closed) should resolve when the FIN is acknowledged
		/// by the peer.
		///
		/// Dropping an unfinished stream must [`reset`](Self::reset) it, so the peer cannot
		/// mistake truncated data for a complete stream.
		fn finish(&mut self) -> Result<(), Self::Error>;

		/// Immediately closes the stream and discards any remaining data.
		///
		/// This translates into a RESET_STREAM QUIC code.
		/// The peer may not receive the reset code if the stream is already closed.
		///
		/// Takes `&mut self` rather than `self` even though it is terminal, so a caller
		/// can still [`poll_closed`](Self::poll_closed) afterwards to await the peer,
		/// and so it matches [`finish`](Self::finish), which must not consume the stream
		/// for exactly that reason.
		fn reset(&mut self, code: u32);

		/// Reset the stream, preserving the bytes before `offset` when
		/// [`Session::reliable_reset`] is true and the peer has not stopped the stream.
		///
		/// Otherwise the transport may reset immediately and discard the entire prefix.
		/// Takes `&mut self` for the same reasons as [`reset`](Self::reset).
		fn reset_at(&mut self, offset: &Self::Offset, code: u32);

		/// Poll until the stream is closed by either side.
		///
		/// This includes:
		/// - We sent a RESET_STREAM via [`reset`](Self::reset)
		/// - We received a STOP_SENDING via [`RecvStream::stop`]
		/// - A FIN is acknowledged by the peer via [`finish`](Self::finish)
		///
		/// Some implementations do not support FIN acknowledgement, in which case this
		/// resolves once the FIN is sent.
		fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>>;

		/// Write some of the buffer, returning how many bytes were accepted.
		fn write<'a>(&'a mut self, buf: &'a [u8]) -> Write<'a, Self> {
			Write {
				stream: self,
				buf,
				park: kio::Park::default(),
			}
		}

		/// Write some of the buffer, advancing it by the bytes accepted.
		fn write_buf<'a, B: Buf>(&'a mut self, buf: &'a mut B) -> WriteBuf<'a, Self, B> {
			WriteBuf {
				stream: self,
				buf,
				park: kio::Park::default(),
			}
		}

		/// Write the entire chunk to the stream.
		fn write_chunk(&mut self, chunk: Bytes) -> WriteChunk<'_, Self> {
			WriteChunk {
				stream: self,
				chunk,
				park: kio::Park::default(),
			}
		}

		/// Wait until the stream is closed by either side.
		fn closed(&self) -> SendClosed<'_, Self> {
			SendClosed::new(self)
		}
	}

	/// A pending [`SendStream::write`].
	pub struct Write<'a, S: ?Sized> {
		stream: &'a mut S,
		buf: &'a [u8],
		park: kio::Park,
	}

	impl<S: SendStream> Future for Write<'_, S> {
		type Output = Result<usize, S::Error>;

		fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			let this = &mut *self;
			this.park.poll(cx, |waiter| this.stream.poll_write(waiter, this.buf))
		}
	}

	/// A pending [`SendStream::write_buf`].
	pub struct WriteBuf<'a, S: ?Sized, B> {
		stream: &'a mut S,
		buf: &'a mut B,
		park: kio::Park,
	}

	impl<S: SendStream, B: Buf> Future for WriteBuf<'_, S, B> {
		type Output = Result<usize, S::Error>;

		fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			let this = &mut *self;
			this.park
				.poll(cx, |waiter| this.stream.poll_write_buf(waiter, this.buf))
		}
	}

	/// A pending [`SendStream::write_chunk`].
	pub struct WriteChunk<'a, S: ?Sized> {
		stream: &'a mut S,
		chunk: Bytes,
		park: kio::Park,
	}

	impl<S: SendStream> Future for WriteChunk<'_, S> {
		type Output = Result<(), S::Error>;

		fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			let this = &mut *self;
			this.park.poll(cx, |waiter| {
				while !this.chunk.is_empty() {
					ready!(this.stream.poll_write_buf(waiter, &mut this.chunk))?;
				}
				Poll::Ready(Ok(()))
			})
		}
	}

	/// An incoming stream, read through leases of the bytes its transport buffers.
	///
	/// Leased bytes stay in the transport, counted against its flow control, until
	/// [`Lease::release`] returns the credit of those read, so an incomplete message holds
	/// receive credit rather than memory of its own. When incomplete messages leave no credit for
	/// any of them to finish, a transport that bounds them evicts the lowest
	/// [priority](Self::set_priority) holder, whose next lease fails. Bytes the reader has yet to
	/// take hold eviction off, since taking them may free the window, unless it paused the stream
	/// with [`set_window(0)`](Self::set_window). So a reader that leaves a stream unread for long
	/// must pause it, or a full window waits on that stream. A transport that returns
	/// credit as it reads, adapted with [`Buffered`], is not bounded this way.
	pub trait RecvStream: 'static {
		/// The error type for every operation on this stream.
		type Error: Error;

		/// The unreleased bytes borrowed from this stream.
		type Lease<'a>: Lease
		where
			Self: 'a;

		/// Poll until at least `want` bytes are leased, or the peer finished the stream with
		/// fewer.
		///
		/// Reading the lease as a [`Buf`] moves past bytes for good, but they keep their
		/// flow-control credit until [`Lease::release`]. Bytes not read stay for the next lease.
		/// A `want` the stream's receive window can never hold is an error rather than a wait, and
		/// a `want` of 0 never waits.
		///
		/// A lease may borrow the transport's connection state, so release it before
		/// touching any other stream of the session.
		fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<Self::Lease<'_>, Self::Error>>;

		/// Rank this stream for eviction when incomplete messages exhaust the receive window.
		///
		/// Higher keeps it longer, the convention of [`SendStream::set_priority`]. A stream
		/// starts at 0, and ties evict the newest stream first. A transport without eviction
		/// ignores it.
		fn set_priority(&mut self, priority: i64);

		/// Send a `STOP_SENDING` QUIC code, informing the peer that no more data will be
		/// read, and discard what is buffered.
		///
		/// An implementation MUST do this on Drop otherwise flow control will be leaked.
		/// Call this method manually if you want to specify a code yourself.
		fn stop(&mut self, code: u32);

		/// Poll until the stream fails without reading it: the peer resets it, the receiver
		/// evicts it to free a stuck window, or the connection closes. Pending for good once the
		/// peer finished it.
		///
		/// A session that stops reading a stream, to pace it (see [`Session::receive_window`])
		/// or until a control message says how to read it, pauses it with
		/// [`set_window(0)`](Self::set_window) and watches this instead, so a reset
		/// still ends the group it carries and an eviction stops the stream. A reliable reset
		/// is observable immediately and leaves its prefix readable. It takes no bytes and
		/// grants no credit. The default never completes,
		/// which suits a transport reporting no receive window, since none of its streams pause.
		fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
			let _ = waiter;
			Poll::Pending
		}

		/// Let the peer send at most `window` bytes past what the reader took, rather than the
		/// stream's full receive credit, returning the connection credit the stream may hold from
		/// now on: the bytes that arrived and were not released, and those the peer may still send.
		///
		/// A session pacing a stream (see [`Session::receive_window`]) shrinks its window as the
		/// group runs out of room, so the stream holds little once paused, and many fit in the
		/// connection window. Credit already granted stays granted. `None` when the transport
		/// cannot, the default, whose paused streams hold their full stream credit.
		///
		/// A zero window marks the stream paused, which is what lets a transport evict it over
		/// bytes its reader has yet to take. Those bytes stay readable meanwhile. Under any other
		/// window they hold eviction off, however long the reader is between polls.
		///
		/// A transport that can also implements [`Lease::set_window`].
		fn set_window(&mut self, window: u64) -> Option<u64> {
			let _ = window;
			None
		}

		/// Poll for the next chunk, up to `max` bytes, or `None` once the peer finished the
		/// stream. Its credit returns as it is read.
		///
		/// An empty `max` reads nothing and returns an empty chunk: asking for no bytes is
		/// not end of stream.
		fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
			if max == 0 {
				return Poll::Ready(Ok(Some(Bytes::new())));
			}
			let mut lease = ready!(self.poll_lease(waiter, 1))?;
			if !lease.has_remaining() {
				lease.release();
				return Poll::Ready(Ok(None));
			}
			let chunk = lease.copy_to_bytes(lease.chunk().len().min(max));
			lease.release();
			Poll::Ready(Ok(Some(chunk)))
		}

		/// Read the next chunk, up to `max` bytes, or `None` once finished.
		fn read_chunk(&mut self, max: usize) -> ReadChunk<'_, Self> {
			ReadChunk {
				stream: self,
				max,
				park: kio::Park::default(),
			}
		}
	}

	/// Unreleased bytes borrowed from a [`RecvStream`] by [`poll_lease`](RecvStream::poll_lease),
	/// read as a [`Buf`].
	///
	/// Bytes read keep their credit until [`release`](Self::release), which is how a frame
	/// reaches its consumer before the whole of it has arrived. Implementations override
	/// [`Buf::copy_to_bytes`] to hand out bytes within one chunk without copying.
	pub trait Lease: Buf {
		/// The bytes not yet read, in order, one contiguous chunk at a time, without reading them.
		fn chunks(&self) -> impl Iterator<Item = &[u8]>;

		/// Whether the peer finished the stream right after the leased bytes.
		fn is_fin(&self) -> bool;

		/// Return the credit of every byte read so far, by this lease or an earlier one.
		fn release(self);

		/// Set the stream's window, as [`RecvStream::set_window`] does, in the same step as the
		/// lease is handed back, by [`release`](Self::release) or a drop.
		///
		/// The reader shrinks the window for the bytes it just read, and the credit they return
		/// may be granted from the window as the transport builds the grant. A shrink made
		/// after the hand back can lose that race, and credit granted cannot be taken back. A
		/// zero window pauses the stream as it goes back.
		/// Ignored by default, for a transport whose streams cannot set a window.
		fn set_window(&mut self, window: u64) {
			let _ = window;
		}
	}

	/// A pending [`RecvStream::read_chunk`].
	pub struct ReadChunk<'a, S: ?Sized> {
		stream: &'a mut S,
		max: usize,
		park: kio::Park,
	}

	impl<S: RecvStream> Future for ReadChunk<'_, S> {
		type Output = Result<Option<Bytes>, S::Error>;

		fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			let this = &mut *self;
			this.park
				.poll(cx, |waiter| this.stream.poll_read_chunk(waiter, this.max))
		}
	}

	/// A receive stream read as plain chunks, whose flow-control credit returns as it reads.
	///
	/// [`Buffered`] turns one into a [`RecvStream`].
	pub trait Chunks: 'static {
		/// The error type for every operation on this stream.
		type Error: Error;

		/// Poll for the next chunk, up to `max` bytes, or `None` once the peer finished the
		/// stream.
		fn poll_read_chunk(&mut self, waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>>;

		/// Send a `STOP_SENDING` code. See [`RecvStream::stop`].
		///
		/// An implementation MUST also do this on Drop: [`Buffered`] forwards an explicit stop
		/// but leaves the drop to the wrapped stream.
		fn stop(&mut self, code: u32);

		/// Poll until the stream fails without reading it. See [`RecvStream::poll_reset`].
		fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<Self::Error> {
			let _ = waiter;
			Poll::Pending
		}
	}

	/// Leases over a transport that cannot keep bytes unconsumed, buffering what it reads.
	///
	/// The transport returns credit as it reads, so incomplete messages are bounded by the
	/// largest message each, not by its receive window, and nothing is evicted.
	pub struct Buffered<S> {
		inner: S,
		chunks: VecDeque<Bytes>,
		len: usize,
		fin: bool,
	}

	impl<S: std::fmt::Debug> std::fmt::Debug for Buffered<S> {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.debug_struct("Buffered")
				.field("inner", &self.inner)
				.field("len", &self.len)
				.finish_non_exhaustive()
		}
	}

	impl<S> Buffered<S> {
		/// Lease over `inner`.
		pub fn new(inner: S) -> Self {
			Self {
				inner,
				chunks: VecDeque::new(),
				len: 0,
				fin: false,
			}
		}

		/// The wrapped stream.
		pub fn get_ref(&self) -> &S {
			&self.inner
		}

		/// The wrapped stream.
		pub fn get_mut(&mut self) -> &mut S {
			&mut self.inner
		}
	}

	impl<S: Chunks> RecvStream for Buffered<S> {
		type Error = S::Error;
		type Lease<'a>
			= BufferedLease<'a>
		where
			S: 'a;

		fn poll_lease(&mut self, waiter: &kio::Waiter, want: usize) -> Poll<Result<BufferedLease<'_>, S::Error>> {
			while self.len < want && !self.fin {
				// Whatever the transport has in one piece: a transport handing over whole
				// messages, like the memory one, keeps a large frame in a single chunk, so it
				// reaches the consumer without a copy. Each read still ends at what has arrived.
				match ready!(self.inner.poll_read_chunk(waiter, usize::MAX))? {
					Some(chunk) if chunk.is_empty() => {}
					Some(chunk) => {
						self.len += chunk.len();
						self.chunks.push_back(chunk);
					}
					None => self.fin = true,
				}
			}
			Poll::Ready(Ok(BufferedLease {
				chunks: &mut self.chunks,
				len: &mut self.len,
				fin: self.fin,
			}))
		}

		fn set_priority(&mut self, _priority: i64) {}

		fn stop(&mut self, code: u32) {
			self.chunks.clear();
			self.len = 0;
			self.inner.stop(code);
		}

		fn poll_reset(&mut self, waiter: &kio::Waiter) -> Poll<S::Error> {
			// Every byte arrived, so nothing is left to reset.
			match self.fin {
				true => Poll::Pending,
				false => self.inner.poll_reset(waiter),
			}
		}
	}

	/// A [`Lease`] of a [`Buffered`] stream.
	pub struct BufferedLease<'a> {
		chunks: &'a mut VecDeque<Bytes>,
		len: &'a mut usize,
		fin: bool,
	}

	impl Buf for BufferedLease<'_> {
		fn remaining(&self) -> usize {
			*self.len
		}

		fn chunk(&self) -> &[u8] {
			self.chunks.front().map_or(&[], |chunk| &chunk[..])
		}

		fn advance(&mut self, mut n: usize) {
			assert!(n <= *self.len, "advanced {n} past {} leased bytes", *self.len);
			*self.len -= n;
			while n > 0 {
				let front = self.chunks.front_mut().expect("counted above");
				if front.len() > n {
					front.advance(n);
					return;
				}
				n -= front.len();
				self.chunks.pop_front();
			}
		}

		fn copy_to_bytes(&mut self, n: usize) -> Bytes {
			assert!(n <= *self.len, "copied {n} of {} leased bytes", *self.len);
			let Some(front) = self.chunks.front_mut().filter(|front| front.len() >= n) else {
				// Spans chunks, so it needs a contiguous copy.
				let mut bytes = BytesMut::with_capacity(n);
				while bytes.len() < n {
					let take = self.chunk().len().min(n - bytes.len());
					bytes.extend_from_slice(&self.chunk()[..take]);
					self.advance(take);
				}
				return bytes.freeze();
			};
			*self.len -= n;
			match front.len() > n {
				true => front.split_to(n),
				false => self.chunks.pop_front().expect("front exists"),
			}
		}
	}

	impl Lease for BufferedLease<'_> {
		fn chunks(&self) -> impl Iterator<Item = &[u8]> {
			self.chunks.iter().map(|chunk| &chunk[..])
		}

		fn is_fin(&self) -> bool {
			self.fin
		}

		// The transport returned the credit as it read.
		fn release(self) {}
	}
}

#[cfg(test)]
mod tests;
