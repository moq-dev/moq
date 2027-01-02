//! A MoQ session handle and a snapshot of its connection statistics.

use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::{Poll, ready},
	time::Duration,
};

use crate::transport::poll::Session as _;
use crate::transport::{Error as _, Liveness, Metrics as _};

use crate::{Error, SessionError, Version, auth, bandwidth, coding::StreamCodes, goaway};

/// How long [`Session::close`] waits for queued data before closing anyway.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// The least time a transport this side closed gets to confirm it, before the session
/// ends without its confirmation.
const CLOSE_GRACE: Duration = Duration::from_millis(100);

/// A close requested by a session handle, executed by the driver.
#[derive(Clone)]
enum Close {
	/// Close now with this error's code.
	Abort(Error),
	/// Close once the protocol owes the peer nothing, or at [`CLOSE_TIMEOUT`].
	Drain,
}

/// How the session ended, published by the driver.
#[derive(Clone)]
struct Ended {
	/// The transport's terminal error, or this side's reason when it closed first.
	err: Error,
	/// The drain's outcome, when a drain is what closed the transport.
	drain: Option<Result<(), Error>>,
}

/// Resolve with `read` of how the session ended, or [`kio::Closed`] once the driver dropped
/// without publishing it.
fn poll_ended<R>(
	closed: &kio::Consumer<Option<Ended>>,
	waiter: &kio::Waiter,
	read: impl FnOnce(&Ended) -> R,
) -> Poll<Result<R, kio::Closed>> {
	let ended = closed.poll(waiter, |state| match &**state {
		Some(ended) => Poll::Ready(read(ended)),
		None => Poll::Pending,
	});
	ended.map(|ended| ended.map_err(|_| kio::Closed))
}

/// How this side closed the transport, shared by every clone of it.
///
/// Every close goes through the boxed transport, so the first one is recorded whichever
/// task sent it, including one ending the session from inside a single request.
#[derive(Default)]
pub(crate) struct Closing {
	sent: std::sync::Mutex<Option<Sent>>,
}

/// The close this side sent.
struct Sent {
	/// The first close's code.
	code: u32,
	/// The error behind the first close, when the closer had one.
	cause: Option<Error>,
	/// The handles closed it by dropping or draining, even after another close: a clean
	/// close, whatever the protocol reports.
	local: bool,
}

impl Closing {
	fn lock(&self) -> std::sync::MutexGuard<'_, Option<Sent>> {
		self.sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Remember that this side closed the transport with `code`, over `cause` when known,
	/// unless it already closed it.
	pub(crate) fn sent(&self, code: u32, cause: Option<&Error>) {
		self.lock().get_or_insert_with(|| Sent {
			code,
			cause: cause.cloned(),
			local: false,
		});
	}

	/// [`sent`](Self::sent), by the handles dropping or draining.
	fn close_local(&self, code: u32, cause: &Error) {
		self.lock()
			.get_or_insert_with(|| Sent {
				code,
				cause: Some(cause.clone()),
				local: true,
			})
			.local = true;
	}

	/// Whether this side closed the transport.
	pub(crate) fn is_sent(&self) -> bool {
		self.lock().is_some()
	}

	/// Whether the handles closed the transport by dropping or draining.
	pub(crate) fn is_local(&self) -> bool {
		self.lock().as_ref().is_some_and(|sent| sent.local)
	}

	/// Why this side closed the transport, reading a bare code with `version`'s registry.
	pub(crate) fn cause(&self, version: Version) -> Option<Error> {
		let sent = self.lock();
		let sent = sent.as_ref()?;
		Some(
			sent.cause
				.clone()
				.unwrap_or_else(|| version.decode_session_code(sent.code).into()),
		)
	}
}

/// The stats cell shared between the driver's sampler and the handles.
struct StatsState {
	/// The latest sample the driver took (or the construction-time snapshot).
	sample: Stats,
	/// A handle read the stats since the last sample: keep sampling.
	demanded: bool,
}

/// A snapshot of connection statistics for a [`Session`].
///
/// Every field is optional: availability depends on the transport backend (native QUIC
/// reports all of them, the browser WebTransport reports few or none) and on the
/// connection state (e.g. `estimated_send_rate` is `None` until the congestion controller
/// has a window). `None` means "not reported", not "zero".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
	/// Smoothed round-trip time estimate.
	pub rtt: Option<Duration>,

	/// Minimum measured round trip over the last 60 seconds, once sampled.
	pub min_rtt: Option<Duration>,

	/// Estimated send bandwidth from the congestion controller.
	pub estimated_send_rate: Option<bandwidth::Rate>,

	/// Total bytes sent over the connection, including retransmissions and overhead.
	///
	/// Both byte totals are `None` when the transport cannot measure them, even if it
	/// reports credit stalls. A measured idle connection can report `Some(0)`.
	///
	/// A reconnect or GOAWAY replaces the session, and the counter starts over. A reader that
	/// diffs samples detects the reset only when the new count is lower, so one interval can
	/// mix two sessions' counters. That costs one misgraded interval and is accepted.
	pub bytes_sent: Option<u64>,

	/// Total bytes received over the connection, including duplicates and overhead.
	pub bytes_received: Option<u64>,

	/// Total bytes lost (detected via retransmission or acknowledgement).
	pub bytes_lost: Option<u64>,

	/// Total datagrams sent.
	pub packets_sent: Option<u64>,

	/// Total datagrams received.
	pub packets_received: Option<u64>,

	/// Total datagrams detected as lost.
	pub packets_lost: Option<u64>,

	/// Total receive streams evicted because incomplete messages exhausted the receive window.
	/// A count above zero means the receive window is too small for what the peer sends.
	pub streams_evicted: Option<u64>,

	/// Total times the sender blocked with all the peer's connection-level credit (`MAX_DATA`)
	/// spent: an episode starts when a write blocks with every credited byte sent, and ends when
	/// the peer grants more. A count rising while [`Self::credit_stalled`] grows means the peer
	/// is not granting credit, rather than loss or congestion slowing the session.
	pub credit_stalls: Option<u64>,

	/// Total time the sender spent blocked on the peer's connection-level credit, across
	/// [`Self::credit_stalls`]. A wait in progress counts up to the transport's latest step.
	pub credit_stalled: Option<Duration>,

	/// When the transport's counters above were sampled, on the clock of the runtime driving the
	/// session. A read asks the driver for a fresh sample, so a diff of two reads spans the time
	/// between their stamps rather than between the reads; a caller on that runtime measures a
	/// sample's age against its clock. The session's own counters, such as
	/// [`Self::datagrams_unrouted`], are read live. A transport that reads its byte counts lazily,
	/// such as qmux (at most every 250 ms, and only once they moved), can hold those counts
	/// older than this stamp says, so a rate over such counts can be off by about that much of
	/// the span.
	pub at: crate::clock::Instant,

	/// Total datagrams received for a subscription with no datagram track: one this session
	/// doesn't know, has ended, or whose answer it hasn't received. `None` on a version without
	/// datagrams: moq-transport and moq-lite before 05.
	pub datagrams_unrouted: Option<u64>,
}

/// Nothing reported, stamped at the clock's origin.
impl Default for Stats {
	fn default() -> Self {
		Self {
			rtt: None,
			min_rtt: None,
			estimated_send_rate: None,
			bytes_sent: None,
			bytes_received: None,
			bytes_lost: None,
			packets_sent: None,
			packets_received: None,
			packets_lost: None,
			streams_evicted: None,
			credit_stalls: None,
			credit_stalled: None,
			at: crate::clock::Instant::ZERO,
			datagrams_unrouted: None,
		}
	}
}

/// The congestion controller's view of the connection, as PROBE reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Estimate {
	/// The congestion controller's send rate.
	pub send_rate: Option<bandwidth::Rate>,
	/// The smoothed round-trip time.
	pub rtt: Option<Duration>,
}

impl Estimate {
	/// Read the transport's current estimate.
	pub(crate) fn read<S: crate::transport::poll::Session>(session: &S) -> Self {
		let metrics = session.metrics();
		Self {
			send_rate: metrics.estimated_send_rate(),
			rtt: metrics.rtt(),
		}
	}
}

impl From<&Stats> for Estimate {
	fn from(stats: &Stats) -> Self {
		Self {
			send_rate: stats.estimated_send_rate,
			rtt: stats.rtt,
		}
	}
}

/// A MoQ transport session, wrapping a WebTransport connection.
///
/// Returned with a [`Driver`](crate::Driver) by [`crate::Client::connect`] and
/// [`crate::Server::accept`]. The caller must poll or spawn that driver to run
/// the session.
///
/// Like every handle in this library, the lifecycle is reference counted: clones
/// share the connection, the transport closes when the last clone drops, and
/// [`abort`](Self::abort) closes it explicitly with an error. The handle and the
/// driver are severed in both directions: the driver holds no `Session` clone,
/// so running it never keeps the session alive, and the `Session`
/// holds no transport, so the handle is `Send + Sync` whatever transport the
/// driver uses. Everything transport-shaped (the close, the close reason,
/// the stats sample) is relayed through the driver.
#[must_use = "dropping the last Session handle closes the connection; hold it until closed() resolves"]
#[derive(Clone)]
pub struct Session {
	#[cfg(feature = "_relay")]
	observation: Option<Arc<crate::stats::Observation>>,
	/// Handle side to driver: `Some` once [`abort`](Self::abort) or
	/// [`close`](Self::close) ran; the channel closing (the last handle
	/// dropping) is the implicit Cancel, unless a drain was already requested.
	close: kio::Producer<Option<Close>>,
	/// Driver to handle side: how the transport ended.
	closed: kio::Consumer<Option<Ended>>,
	stats: kio::Shared<StatsState>,
	version: Version,
	/// The node id this end assigned the peer; see [`Self::peer_node`].
	peer_node: crate::NodeId,
	/// What the peer's SETUP advertised, once it arrives.
	peer_implementation: kio::Consumer<Option<Option<String>>>,
	// Weak, so the sampler runs only while a caller holds a consumer.
	send_bandwidth: Option<bandwidth::Weak>,
	recv_bandwidth: Option<bandwidth::Weak>,
	/// The registry whose reservations this session probes for. Its estimate is
	/// unused: [`bandwidth`](Self::bandwidth) mints one per call, so holding the
	/// session doesn't keep the sampler running.
	bandwidth: bandwidth::Allocator,
	/// The registry whose viewers this session sends its peer as the PROBE target.
	viewers: bandwidth::Viewers,
	goaway: Arc<goaway::Handle>,
	/// This session's side of its [`auth`](Self::auth) handle, kept so a close the driver
	/// records before the reconnect loop reads it still answers the connection credential.
	tokens: auth::Link,
	credential: Option<auth::Credential>,
	/// The Kixel link it runs on.
	#[cfg_attr(not(feature = "_kixel"), expect(dead_code, reason = "only `_kixel` exposes it"))]
	link: Option<kixel_net::link::Control>,
	/// The subscriptions and fetches the protocol tasks carry.
	work: Work,
	/// How many announce snapshots the subscriber has yet to land; see [`Self::poll_synced`].
	synced: kio::Consumer<usize>,
	/// What [`Stats::datagrams_unrouted`] reads.
	datagrams_unrouted: Option<Arc<AtomicU64>>,
	/// The peer's liveness, on a transport that probes it.
	liveness: Option<kio::Consumer<Liveness>>,
	/// Direct single-session broadcast consumption without discovery.
	/// Boxed, since its cache parameters would otherwise make every handle large.
	direct: Arc<Direct>,
}

/// A direct unannounced broadcast requested on a [`Session`] without discovery.
pub(crate) struct DirectRequest {
	pub path: crate::Path,
	pub source: crate::model::broadcast::SourceGuard,
	pub handlers: crate::model::broadcast::SourceHandlers,
}

/// Session-side handle for creating direct unannounced broadcast sources served by the
/// protocol driver without attaching an [`origin`](crate::origin).
#[derive(Clone)]
pub(crate) struct Direct {
	pub queue: kio::Queue<DirectRequest>,
	pub params: crate::origin::DirectParams,
	pub kinds: bool,
	pub meta: bool,
	/// The direct broadcasts still held, shared per path so repeat requests for one path
	/// share its tracks' subscriptions (and, before lite-07, its datagram routing).
	pub live: kio::Lock<crate::model::WeakCache<crate::Path, crate::model::broadcast::WeakConsumer>>,
	/// No origin driver collects `params.pool`, since the caller attached no subscribe
	/// origin, so the session driver does, or a read parked on a stalled group's
	/// wall-clock deadline never wakes.
	pub collect: bool,
}

/// Two handles are equal when they are clones of the same session.
impl PartialEq for Session {
	fn eq(&self, other: &Self) -> bool {
		self.close.is_clone(&other.close)
	}
}

impl Eq for Session {}

impl std::fmt::Debug for Session {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Session")
			.field("version", &self.version())
			.field("peer_node", &self.peer_node)
			.finish_non_exhaustive()
	}
}

impl Session {
	/// Returns the negotiated protocol version.
	pub fn version(&self) -> Version {
		self.version
	}

	/// Returns the node id this end assigned the peer, which every route the session lands
	/// on a [`Link::Peer`](crate::origin::Link::Peer) or
	/// [`Link::Upstream`](crate::origin::Link::Upstream) origin reports from
	/// [`RouteInfo::peer_node`](crate::origin::RouteInfo::peer_node).
	///
	/// It is the node passed to [`Client::with_peer_node`](crate::Client::with_peer_node) or
	/// [`server::Handshake::with_peer_node`](crate::server::Handshake::with_peer_node), else
	/// a fresh random one for this session. It is never the id the peer declares
	/// ([`server::Handshake::declared_node`](crate::server::Handshake::declared_node)), so it
	/// is the same on every protocol version.
	pub fn peer_node(&self) -> crate::NodeId {
		self.peer_node
	}

	/// The implementation the peer advertised in its SETUP, such as `moq-net-rs/0.3.10`.
	///
	/// Waits for the peer's SETUP, which a dialing client may not have read yet.
	/// `None` when the peer advertised none, its version carries no SETUP (moq-lite
	/// 01-04), or the session ended first. Peer-controlled: use it for logs and
	/// rollout counts, never to authorize.
	pub async fn peer_implementation(&self) -> Option<String> {
		kio::wait(|waiter| self.poll_peer_implementation(waiter)).await
	}

	/// See [`Self::peer_implementation`].
	fn poll_peer_implementation(&self, waiter: &kio::Waiter) -> Poll<Option<String>> {
		// The slot closes only when the driver drops, which a caller holding a finished
		// one never does, so the transport's end is watched too.
		let slot = self.peer_implementation.poll(waiter, |slot| match &**slot {
			Some(value) => Poll::Ready(value.clone()),
			None => Poll::Pending,
		});
		match slot {
			Poll::Ready(Ok(value)) => return Poll::Ready(value),
			Poll::Ready(Err(_)) => return Poll::Ready(None),
			Poll::Pending => {}
		}
		poll_ended(&self.closed, waiter, |_| ()).map(|_| None)
	}

	/// Returns a consumer for the estimated send bitrate (from the congestion controller).
	///
	/// Returns `None` if the QUIC backend doesn't support bandwidth estimation.
	/// Otherwise it holds an estimate from the start, the session's first sample. Holding one
	/// keeps the session sampling; once none is held the estimate clears, so a consumer taken
	/// later reads `None` until the next sample. So does the first on a session sharing an
	/// [`unlimited`](bandwidth::Allocator::unlimited) allocator, which samples for it only while
	/// it counts there.
	pub fn send_bandwidth(&self) -> Option<bandwidth::Consumer> {
		self.send_bandwidth.as_ref().map(bandwidth::Weak::consume)
	}

	/// Divides [`send_bandwidth`](Self::send_bandwidth) among this session's senders.
	///
	/// The session probes for the reservations plus headroom through its
	/// transport's [`Probe`](crate::transport::Probe) when it has one, so reserve
	/// here rather than on an allocator of your own. Clones share one registry: a
	/// [`Client::with_allocator`](crate::Client::with_allocator) allocator's when the
	/// session was dialed with one, so reservations outlive a reconnect. Reservations
	/// report `None` when the transport has no estimate.
	pub fn allocator(&self) -> bandwidth::Allocator {
		self.bandwidth.with_estimate(self.send_bandwidth())
	}

	/// Returns a consumer for the estimated receive bitrate (from PROBE).
	///
	/// Holding the consumer requests PROBE; dropping the last one stops it.
	/// Returns `None` if the MoQ version doesn't support PROBE (requires moq-lite-03+).
	pub fn recv_bandwidth(&self) -> Option<bandwidth::Consumer> {
		self.recv_bandwidth.as_ref().map(bandwidth::Weak::consume)
	}

	/// Divides [`recv_bandwidth`](Self::recv_bandwidth) among the broadcasts watched over this session.
	///
	/// The session sends what the viewers add up to as its PROBE target, so a peer that
	/// advertised `Increase` probes the connection up to it. Holding a viewer requests
	/// PROBE. Clones share one registry: a
	/// [`Client::with_viewers`](crate::Client::with_viewers) registry's when the session
	/// was dialed with one, so their claims outlive a reconnect, like
	/// [`allocator`](Self::allocator)'s. Viewers taken here read this session's
	/// estimate, and report `None` once it ends or when the version has no PROBE; take
	/// them from the reconnecting handle (`moq_tokio::Connection::viewers`) to read
	/// each new session's.
	pub fn viewers(&self) -> bandwidth::Viewers {
		self.viewers.with_estimate(self.recv_bandwidth.clone())
	}

	/// Notify the relay when the scope issued to this peer changes.
	#[cfg(feature = "_relay")]
	pub fn observe(&self, id: u64, changes: crate::stats::Changes) {
		if let Some(observation) = &self.observation {
			let _ = observation.id.set(id);
		}
		self.tokens.observe(changes);
	}

	/// Distinct paths and serving incarnations of accepted egress subscriptions.
	#[cfg(feature = "_relay")]
	pub fn streams(&self) -> Vec<(crate::Path, Option<crate::origin::Incarnation>)> {
		self.observation
			.as_ref()
			.map(|observation| observation.streams())
			.unwrap_or_default()
	}

	/// Absolute paths with accepted egress subscriptions on this connection.
	#[cfg(feature = "_relay")]
	#[deprecated(note = "use `streams`")]
	pub fn subscriptions(&self) -> Vec<crate::Path> {
		// One path can have several serving incarnations.
		let paths: std::collections::HashSet<_> = self.streams().into_iter().map(|(path, _)| path).collect();
		paths.into_iter().collect()
	}

	/// Current session-wide grant, or `None` when only the origins enforce the admission.
	#[cfg(feature = "_relay")]
	pub fn scope(&self) -> Option<auth::Grant> {
		self.tokens.scope()
	}

	/// Ask the driver for one new sample without retaining a session handle.
	#[cfg(feature = "_relay")]
	pub fn sample(&self) -> impl Future<Output = Option<Stats>> + Send + 'static + use<> {
		let stats = self.stats.clone();
		let closed = self.closed.clone();
		let unrouted = self.datagrams_unrouted.clone();
		let before = self.stats().at;
		kio::wait(move |waiter| {
			if poll_ended(&closed, waiter, |_| ()).is_ready() {
				return Poll::Ready(None);
			}
			let state = ready!(stats.poll(waiter, |state| {
				if state.sample.at != before || !state.demanded {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			}));
			Poll::Ready(Some(Stats {
				datagrams_unrouted: unrouted.as_ref().map(|count| count.load(Ordering::Relaxed)),
				..state.sample
			}))
		})
	}

	/// Returns a snapshot of the current connection statistics.
	///
	/// Cheap and non-blocking: this reads the latest sample the session's
	/// driver took, and schedules a refresh, so periodic polling observes
	/// fresh counters (100ms cadence), and reads the session's own counters
	/// live. See [`Stats`] for which metrics each backend reports.
	pub fn stats(&self) -> Stats {
		let mut state = self.stats.lock();
		// A read is demand: wake the sampler, but only mutate (and so wake)
		// when the flag actually flips.
		if !state.demanded {
			state.demanded = true;
		}
		Stats {
			datagrams_unrouted: self
				.datagrams_unrouted
				.as_ref()
				.map(|count| count.load(Ordering::Relaxed)),
			..state.sample
		}
	}

	/// Close the transport with an explicit error, instead of waiting for the last
	/// clone to drop. Idempotent: the first abort wins, and it cuts short a
	/// [`close`](Self::close) still draining.
	///
	/// The close is executed by the session's driver, so it reaches the wire
	/// once the runtime polls it (immediately on a live runtime).
	pub fn abort(&self, err: Error) {
		if let Ok(mut close) = self.close.write()
			&& !matches!(*close, Some(Close::Abort(_)))
		{
			*close = Some(Close::Abort(err));
		}
	}

	/// Close the session after draining its queued data.
	///
	/// Waits until every stream still serving the peer (a subscription whose track
	/// finished, a fetch, a track info reply) has written its data and FIN and the
	/// transport acknowledged them, then closes the transport. Lite-05 and newer also wait for the subscriber to receive a subscription's tail.
	/// Older Lite versions and IETF wait only for transport ACKs. Returns
	/// [`Error::Timeout`] if that takes longer than one second, closing anyway, or
	/// the session's terminal error if it ended some other way first. Before closing,
	/// finish each live track or drop all its producer handles.
	///
	/// Both protocols withdraw this session's announcements and wait for their
	/// delivery. Over a Kixel link, the peer lets go of them as the link closes instead.
	pub async fn close(self) -> Result<(), Error> {
		self.start_close();
		// The drain outlives this handle, so dropping it cannot cut the drain short.
		let closed = self.closed.clone();
		drop(self);

		kio::wait(|waiter| {
			Poll::Ready(match ready!(poll_ended(&closed, waiter, Ended::clone)) {
				Ok(ended) => ended.drain.unwrap_or(Err(ended.err)),
				Err(kio::Closed) => Err(Error::Session(SessionError::Cancel)),
			})
		})
		.await
	}

	/// Block until the transport session is closed, returning the reason.
	///
	/// A close this side sent counts as closed once the transport confirms it, or after
	/// three round trips (at least 100ms) without that, since a peer that is gone may never
	/// let it; the transport keeps delivering the close in the background.
	///
	/// The driver keeps draining group streams already delivered to the transport
	/// after this resolves, so keep driving it until it completes.
	///
	/// A clean close is `Error::Session(SessionError::Cancel)`, whichever side closed. A close code the peer
	/// sent is otherwise decoded through the session registry (so an auth rejection arrives
	/// as `Error::Session(SessionError::Unauthorized)`) and preserved as [`Error::Session`].
	/// When the transport reports that this side closed it, this is this side's reason:
	/// the [`abort`](Self::abort) error, or the protocol failure that ended the session.
	/// A close carrying no application code is otherwise [`Error::IdleTimeout`] for an
	/// idle timeout and [`Error::Transport`] for anything else. See
	/// [`Error::from_transport`]. If the runtime drops the driver instead of running it to
	/// completion, this resolves with `Error::Session(SessionError::Cancel)`. A panic while polling the driver is
	/// a transport failure instead.
	pub async fn closed(&self) -> Error {
		kio::wait(|waiter| self.poll_closed(waiter)).await
	}

	/// Poll form of [`closed`](Self::closed).
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		Poll::Ready(
			match ready!(poll_ended(&self.closed, waiter, |ended| ended.err.clone())) {
				Ok(err) => err,
				// The driver was dropped before it could observe the close.
				Err(kio::Closed) => Error::Session(SessionError::Cancel),
			},
		)
	}

	/// Start the drain [`close`](Self::close) runs, without waiting for it or giving up this handle.
	pub(crate) fn start_close(&self) {
		if let Ok(mut close) = self.close.write()
			&& close.is_none()
		{
			*close = Some(Close::Drain);
		}
	}

	/// Drain the peer gracefully: send this session's single GOAWAY.
	///
	/// The graceful counterpart to [`abort`](Self::abort). Await
	/// [`closed`](Self::closed) afterwards to observe the peer leaving. The session's
	/// routes then rank as draining here too, as after the peer's GOAWAY (see
	/// [`draining`](Self::draining)), so readers move to a replacement's routes as they land.
	///
	/// Only a [`Goaway`](goaway::Goaway) carrying a [`timeout`](goaway::Goaway::timeout)
	/// schedules a close of our own, so without one this waits for a peer that may
	/// never leave. Set a deadline when the drain has to finish. It starts at the driver
	/// poll this send wakes, so the session must stay driven for the message to reach
	/// the wire and for the deadline to close it.
	///
	/// Available on every version. A version with no GOAWAY message (moq-lite-03
	/// and earlier) simply carries no explanation to the peer; the deadline is the
	/// sender's own timer either way, so the session still closes on schedule and
	/// the caller does not branch on the negotiated version.
	///
	/// # Errors
	///
	/// Returns [`Error::ProtocolViolation`] when a client names a redirect URI, which
	/// the peer would be required to close the session over (draft-22 section 9.2), or
	/// when the URI exceeds the 8,192-byte wire cap.
	///
	/// Returns [`Error::Duplicate`] if this session already sent one. The wire carries
	/// at most one, so the second is dropped rather than replacing the first, but the
	/// caller is told rather than left guessing. A session that already closed has
	/// nothing left to drain, which is no error.
	pub fn goaway(&self, goaway: goaway::Goaway) -> Result<(), Error> {
		self.goaway.send(goaway)
	}

	/// Leave this session for a successor to the same peer: it drains at both ends as after
	/// [`goaway`](Self::goaway), but between two relays on moq-lite 07 no GOAWAY is sent, since an
	/// older peer would tell the mesh that this whole relay drains. The routes this side offers on the
	/// session are offered as draining instead.
	pub(crate) fn leave(&self) -> Result<(), Error> {
		self.goaway.leave()
	}

	/// Observe a GOAWAY from the peer, telling us to migrate elsewhere.
	///
	/// [`poll`](goaway::Consumer::poll) it with a no-op waiter for a synchronous check, or
	/// wait on it for one. Once a GOAWAY arrives, this session's routes rank as draining:
	/// below every eligible route of their claim that is not, whatever their preference or
	/// cost, though a more specific claim still shadows a broader one. Requests keep opening
	/// on it until a replacement session's route outranks it, and existing subscriptions keep
	/// flowing until the session closes. A relay still forwards the routes at their real
	/// cost, and tells a moq-lite-07 peer they drain so it ranks them alike; an older version
	/// carries no drain, so its peers rank them as before.
	pub fn draining(&self) -> goaway::Consumer {
		self.goaway.consumer()
	}

	/// Ready once the session carries no subscription or fetch, in either direction.
	///
	/// Ready at once while it carries none. A track request still being set up, waiting
	/// on authorization or the track's info, counts too. Announcements and the other
	/// control streams don't, so a session can be idle while it still serves discovery.
	/// A session that sent a GOAWAY can then close without cutting any reader off.
	#[kio::wrapper]
	pub fn poll_idle(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.work.poll_idle(waiter)
	}

	/// Ready once the session has delivered the initial announcements of every prefix it
	/// asked its peer about, and pending again while it asks about a new one, or a grant shows
	/// more of one.
	///
	/// On a version with AUTH, never before the peer first had every token presented answered.
	/// Ready then while it asks about nothing, as a session with no subscribe origin, and once the
	/// session and every snapshot it took are released, delivered or not. A version that marks no
	/// end to the initial set (moq-lite-03/04, and moq-transport without MoQ Active Count) never is
	/// once it asked, nor is a session that failed or whose peer finished announcing first, so a
	/// session it replaces lasts its whole handover. A session replacing another serves the same
	/// routes once this is ready, so the old one can close. One over a Kixel link is ready
	/// only once the peer sent every claim it held at first of the link's other services too.
	#[kio::wrapper]
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.synced.poll(waiter, |count| match **count {
			0 => Poll::Ready(()),
			_ => Poll::Pending,
		}) {
			// Closed once the session and every snapshot it took are gone.
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Whether the peer still hears us and is heard, as far as the transport can tell, or
	/// `None` on a transport that can't probe it, such as
	/// browser WebTransport or qmux draft-00; see [`Liveness`].
	pub fn liveness(&self) -> Option<Liveness> {
		self.liveness.as_ref().map(|liveness| *liveness.read())
	}

	/// Ready with the peer's liveness once it differs from `last`, or `None` once the session
	/// ends or on a transport that can't probe the peer.
	#[kio::wrapper]
	pub fn poll_liveness_changed(&self, waiter: &kio::Waiter, last: Liveness) -> Poll<Option<Liveness>> {
		let Some(liveness) = &self.liveness else {
			return Poll::Ready(None);
		};
		let changed = liveness.poll(waiter, |now| match **now != last {
			true => Poll::Ready(**now),
			false => Poll::Pending,
		});
		changed.map(Result::ok)
	}

	/// Consume a named broadcast directly over this session without waiting for prior
	/// announcements or discovery.
	///
	/// Track subscriptions (`SUBSCRIBE`), fetches (`FETCH`), datagrams, and track listings
	/// (`TRACKS`) opened on the returned [`broadcast::Consumer`](crate::broadcast::Consumer)
	/// are sent directly to the peer on this session, even when the peer sent no
	/// `PUBLISH_NAMESPACE` or `ANNOUNCE` and refuses `SUBSCRIBE_NAMESPACE`. This skips
	/// discovery only: the peer still authorizes each request, and track listings fail with
	/// [`StreamError::NotSupported`](crate::StreamError::NotSupported) on moq-lite-06 and
	/// older. On moq-lite-07, the peer needs publish rights for the path. The default
	/// grant covers the subscribe origin's scope, or all paths without a subscribe origin.
	///
	/// The read goes directly to the session under its auth grant. The exact paths of a
	/// subscribe origin narrowed with
	/// [`Producer::scope_exact`](crate::origin::Producer::scope_exact) do not limit it.
	///
	/// Use a path that stays bound to the same publisher identity for the duration of the
	/// read. Direct requests name only the path, including when filling a gap in the cache.
	/// Repeat calls for a path while a handle to it is still held share that broadcast, so
	/// its tracks share one subscription each. The broadcast ends with the session.
	///
	/// Fails with [`path::Error::Wildcard`](crate::path::Error::Wildcard),
	/// [`path::Error::Navigation`](crate::path::Error::Navigation),
	/// [`path::Error::ControlChar`](crate::path::Error::ControlChar), or
	/// [`Error::BoundsExceeded`] if `path` cannot be named on the wire, or with the
	/// session's close error if the session has already ended.
	pub fn consume_broadcast(
		&self,
		path: impl TryInto<crate::Path, Error: Into<Error>>,
	) -> Result<crate::broadcast::Consumer, Error> {
		let path = crate::path::convert(path)?;
		crate::origin::validate_direct_path(&path)?;
		// An ended session hands out nothing, not even a shared broadcast still closing.
		if let Poll::Ready(err) = self.poll_closed(&kio::Waiter::noop()) {
			return Err(err);
		}
		// Wakes from the push go out once `live` is unlocked, since a woken task may run inline
		// and consume another broadcast.
		let _hold = kio::hold();
		let mut live = self.direct.live.lock();
		if let Some(weak) = live.get(&path) {
			return Ok(weak.consume());
		}
		let source =
			crate::model::broadcast::SourceGuard::new(self.direct.params.create_source(&path), self.direct.kinds);
		if self.direct.meta {
			source.serve_meta();
		}
		let handlers = crate::model::broadcast::SourceHandlers::new(source.requests());
		let consumer = source.consume();
		let req = DirectRequest {
			path: path.clone(),
			source,
			handlers,
		};
		if self.direct.queue.try_push(req).is_err() {
			let ended = self.poll_closed(&kio::Waiter::noop());
			return Err(match ended {
				Poll::Ready(err) => err,
				Poll::Pending => Error::Session(SessionError::Cancel),
			});
		}
		live.insert(path, consumer.weak());
		Ok(consumer)
	}

	/// The tokens this side presented and the grant they earned, plus the tokens
	/// the peer presents. See [`auth`].
	///
	/// The handle passed to [`Client::with_auth`](crate::Client::with_auth), or else one
	/// this session created for itself, which ends with it.
	///
	/// On moq-lite-07 each side presents its connection's credential right after setup.
	/// Older versions and moq-transport leave the grant `None`.
	pub fn auth(&self) -> auth::Handle {
		self.tokens.handle().clone()
	}

	/// The Kixel link it is a [service](crate::link) of, or `None` for a session with a connection
	/// of its own.
	///
	/// The link's grants say what the peer may do, in place of [`auth`](Self::auth)'s. Closing
	/// either closes both.
	#[cfg(feature = "_kixel")]
	pub fn link(&self) -> Option<&kixel_net::link::Control> {
		self.link.as_ref()
	}

	/// The connection credential this side presents on AUTH, or `None` when this session offers no AUTH.
	pub(crate) fn credential(&self) -> Option<&auth::Credential> {
		self.credential.as_ref()
	}

	/// Ready once the peer accepted the connection credential: with its SETUP, or on
	/// moq-lite-07 the AUTH_OK to the connection's own credential. Ready at once when the
	/// handshake already carried that answer, and never on moq-lite 03/04, which have none.
	pub(crate) fn poll_accepted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.tokens.poll_accepted(waiter)
	}

	/// Whether the peer never answers the connection credential, as on moq-lite 03/04, so
	/// only uptime suggests it took the credential.
	pub(crate) fn is_silent(&self) -> bool {
		self.tokens.is_silent()
	}

	/// This session's side of its [`auth`](Self::auth) handle.
	pub(crate) fn tokens(&self) -> &auth::Link {
		&self.tokens
	}

	/// Say which link it runs on.
	pub(crate) fn on(&mut self, link: kixel_net::link::Control) {
		self.link = Some(link);
	}
}

/// The handles a protocol driver shares with its [`Session`].
pub(super) struct Handles {
	/// The node id the session assigned its peer.
	pub peer_node: crate::NodeId,
	pub stats: crate::stats::Session,
	pub goaway: goaway::Handle,
	pub auth: auth::Link,
	/// The connection credential the driver presented on `auth`, when its version has AUTH.
	pub credential: Option<auth::Credential>,
	/// Where the driver publishes [`Estimate`] changes, for a protocol that reports
	/// them to the peer (moq-lite PROBE). Sampled only while a consumer exists.
	pub estimate: Option<kio::Producer<Estimate>>,
	/// The reservations the session probes for.
	pub bandwidth: bandwidth::Allocator,
	/// The viewers whose sum the session sends as its PROBE target.
	pub viewers: bandwidth::Viewers,
	/// The peer's PROBE target, for a protocol that carries one (moq-lite PROBE).
	pub peer_target: Option<kio::Consumer<bandwidth::Rate>>,
	/// What the peer's SETUP advertised as its implementation.
	pub peer_implementation: crate::setup::PeerImplementation,
	/// The driver's count of datagrams it routed to no datagram track, for a version that
	/// carries datagrams.
	pub datagrams_unrouted: Option<Arc<AtomicU64>>,
	/// Direct unannounced broadcast handle served by the subscriber driver.
	pub direct: Direct,
	/// How many announce snapshots the subscriber has yet to land.
	pub synced: kio::Consumer<usize>,
}

impl Session {
	/// Start moq-lite as `config` says. `bandwidth` is the registry of reservations the
	/// session probes for.
	pub(super) fn lite(
		config: crate::lite::Config,
		bandwidth: bandwidth::Allocator,
	) -> Result<(Self, crate::Driver), Error> {
		let runtime = config.runtime.clone();
		let session = config.session.clone();
		let version = config.version;
		let stats = config.stats.clone();
		let viewers = config.viewers.clone();
		let peer_node = config.peer_node;
		let start = crate::lite::start(config)?;
		Ok(Self::new(
			runtime,
			session,
			version.into(),
			start.recv_bandwidth,
			crate::driver::Protocol::Lite(Box::new(start.driver)),
			Handles {
				peer_node,
				stats,
				goaway: start.goaway,
				auth: start.auth,
				credential: start.credential,
				estimate: Some(start.estimate),
				peer_target: Some(start.peer_target),
				bandwidth,
				viewers,
				peer_implementation: start.peer_implementation,
				datagrams_unrouted: start.datagrams_unrouted,
				direct: start.direct,
				synced: start.synced,
			},
		))
	}

	/// Start moq-transport as `config` says. It carries no PROBE, so `bandwidth` and
	/// `viewers` only reach the session's own handles.
	pub(super) fn ietf(
		config: crate::ietf::Config,
		bandwidth: bandwidth::Allocator,
		viewers: bandwidth::Viewers,
	) -> Result<(Self, crate::Driver), Error> {
		let runtime = config.runtime.clone();
		let session = config.session.clone();
		let version = Version::from(config.version);
		let stats = config.stats.clone();
		let auth = config.auth.clone();
		let peer_node = config.peer_node;
		let peer_implementation = config.peer_implementation.clone();
		let (protocol, goaway, synced) = crate::ietf::start(config)?;
		tracing::debug!(?version, "connected");
		let direct = protocol.direct();
		Ok(Self::new(
			runtime,
			session,
			version,
			None,
			crate::driver::Protocol::Ietf(Box::new(protocol)),
			Handles {
				peer_node,
				stats,
				goaway,
				auth,
				credential: None,
				estimate: None,
				peer_target: None,
				bandwidth,
				viewers,
				peer_implementation,
				datagrams_unrouted: None,
				direct,
				synced,
			},
		))
	}

	fn new(
		runtime: crate::clock::Deadlines,
		session: crate::driver::Transport,
		version: Version,
		recv_bandwidth: Option<bandwidth::Weak>,
		protocol: crate::driver::Protocol,
		handles: Handles,
	) -> (Self, crate::Driver) {
		let Handles {
			peer_node,
			goaway,
			auth,
			credential,
			estimate,
			stats: context,
			bandwidth,
			viewers,
			peer_target,
			peer_implementation,
			datagrams_unrouted,
			direct,
			synced,
		} = handles;
		let goaway = Arc::new(goaway);
		auth.drain_with(goaway.clone());
		let wire = session.wire().map(|counters| context.wire(counters));
		let sample = snapshot(&session, runtime.now());
		if let Some(estimate) = &estimate
			&& let Ok(mut current) = estimate.write()
		{
			*current = Estimate::from(&sample);
		}

		// Send bandwidth is version-agnostic: it depends on QUIC backend support.
		// Seeded with the first sample, so a consumer taken before the sampler
		// first runs reads the estimate instead of `None`. One fed to a shared
		// allocator is sampled as it starts to count, and reads `None` until then.
		let sender = session.probe();
		let adoption = bandwidth.adoption().map(Box::new);
		let (send_bandwidth, send_producer) = if sample.estimated_send_rate.is_some() {
			let producer = bandwidth::Producer::for_session(sender.is_some());
			if adoption.is_none() {
				let _ = producer.set(sample.estimated_send_rate);
			}
			(Some(producer.weak()), Some(producer))
		} else {
			(None, None)
		};

		// Without a sender there is nothing to hand the target to, so don't follow it.
		let probe = sender.map(|sender| Probing {
			sender,
			local: bandwidth.target(),
			peer: peer_target,
			targets: (bandwidth::Rate::ZERO, bandwidth::Rate::ZERO),
		});

		let close = kio::Producer::new(None);
		let closed = kio::Producer::new(None);
		let closed_consumer = closed.consume();
		let stats = kio::Shared::new(StatsState {
			sample,
			demanded: false,
		});
		let work = session.work().clone();
		// Shared with the subscribers, whose routes drain while the peer is stale.
		let liveness = session.take_liveness();
		let session_liveness = liveness.as_ref().map(kio::Producer::consume);

		let supervisor = Supervisor {
			goaway: Some(goaway.deadline(&runtime)),
			version,
			context: context.clone(),
			runtime: runtime.clone(),
			closed_watch: session.clone(),
			session,
			close: Some(close.consume()),
			closed,
			stats: stats.clone(),
			wire,
			send_bandwidth: send_producer,
			adoption,
			estimate,
			probe,
			sampled: None,
			resample: None,
			mode: SamplerMode::Idle,
			drain: Drain::Idle,
			unconfirmed: None,
			auth: auth.clone(),
			liveness: liveness.clone(),
			#[cfg(test)]
			forgets: Default::default(),
		};

		let session = Self {
			#[cfg(feature = "_relay")]
			observation: context.observation.clone(),
			close,
			closed: closed_consumer,
			stats,
			version,
			peer_node,
			peer_implementation: peer_implementation.consume(),
			send_bandwidth,
			recv_bandwidth,
			bandwidth,
			viewers,
			goaway,
			tokens: auth,
			credential,
			link: None,
			work,
			synced,
			datagrams_unrouted,
			liveness: session_liveness,
			direct: Arc::new(direct),
		};
		let driver = crate::Driver::new(
			runtime.clone(),
			crate::driver::State {
				protocol,
				supervisor: Some(supervisor),
				supervising: None,
				result: None,
			},
			session.direct.collect.then(|| session.direct.params.pool.clone()),
		);

		(session, driver)
	}
}

/// The driver's transport-facing half of a [`Session`]: it executes the
/// handles' close requests, publishes the transport's terminal error, and
/// samples the connection stats (including the send-bandwidth estimate) while
/// anyone is consuming them, and enforces GOAWAY deadlines independently of writes.
///
/// Finishes once the transport reports closed, or once a close this side sent goes
/// unconfirmed past its grace; everything else is moot then.
pub(crate) struct Supervisor {
	goaway: Option<goaway::Deadline>,
	version: Version,
	/// Where the session's outcome is recorded.
	context: crate::stats::Session,
	runtime: crate::clock::Deadlines,
	session: crate::driver::Transport,
	// A dedicated clone for the close watch, since each pending poll operation
	// needs its own handle.
	closed_watch: crate::driver::Transport,
	/// Handle-side close requests; `None` once one was executed (only the
	/// first close matters, and the channel closing is the last handle
	/// dropping).
	close: Option<kio::Consumer<Option<Close>>>,
	/// Where the transport's end is published for [`Session::closed`].
	closed: kio::Producer<Option<Ended>>,
	stats: kio::Shared<StatsState>,
	/// The send-rate estimate channel, when the backend reports one. `None`
	/// also once every consumer is gone for good.
	send_bandwidth: Option<bandwidth::Producer>,
	/// Feeds that estimate to the allocator the session shares, when it follows its sessions'.
	adoption: Option<Box<bandwidth::Adoption>>,
	/// Published on change while a consumer exists; see [`Self::poll_sampler`].
	estimate: Option<kio::Producer<Estimate>>,
	/// The transport's sender and the targets it probes up to, when it has one.
	probe: Option<Probing>,
	/// When the last sample was taken.
	sampled: Option<crate::clock::Instant>,
	/// When a poll next owes a sample, while anyone wants one: see [`Self::due`].
	resample: Option<crate::clock::Instant>,
	mode: SamplerMode,
	drain: Drain,
	/// Set once this side closed the transport: past it, the session ends without the
	/// transport confirming the close.
	unconfirmed: Option<crate::clock::Deadline>,
	/// The transport's wire counters, registered under the session's root; dropping records the last reading.
	wire: Option<crate::stats::Wire>,
	/// This session's side of its auth handle, closed before the end is published so a
	/// replacement session built on the same handle never finds this one still active.
	auth: auth::Link,
	/// Where the transport's report of the peer's liveness is published, on a transport that probes it.
	/// Dropped with the supervisor, which ends every wait on it.
	liveness: Option<kio::Producer<Liveness>>,
	/// Which halves of [`Self::due`], in order, a mutant leaves out.
	#[cfg(test)]
	forgets: (bool, bool),
}

/// A transport's sender and the two targets it probes up to, whichever is larger.
///
/// The directions never mix: these are both rates this side sends at, its own
/// reservations' and what the peer asks to receive. What this side wants to receive
/// goes to the peer instead, as its PROBE target.
struct Probing {
	sender: crate::transport::Probe,
	/// This side's reservations.
	local: bandwidth::Target,
	/// The peer's PROBE target, when the protocol carries one. `None` once it is gone.
	peer: Option<kio::Consumer<bandwidth::Rate>>,
	/// The last local and peer targets read.
	targets: (bandwidth::Rate, bandwidth::Rate),
}

impl Probing {
	fn poll(&mut self, waiter: &kio::Waiter) {
		while let Poll::Ready(local) = self.local.poll_changed(waiter) {
			self.targets.0 = local;
		}
		// Loop until pending, so the waiter stays armed for the next change.
		while let Some(peer) = &self.peer {
			let last = self.targets.1;
			let polled = peer.poll(waiter, |rate| match **rate != last {
				true => Poll::Ready(**rate),
				false => Poll::Pending,
			});
			match polled.map(|res| res.ok()) {
				Poll::Ready(Some(rate)) => self.targets.1 = rate,
				// The protocol stopped reading the peer; nothing it asked for still holds.
				Poll::Ready(None) => {
					self.targets.1 = bandwidth::Rate::ZERO;
					self.peer = None;
				}
				Poll::Pending => break,
			}
		}
		// The peer's target is untrusted, but only sets how high to probe: each probe
		// scales the current estimate and stays under congestion control.
		let target = self.targets.0.max(self.targets.1);
		if self.sender.target() != target {
			self.sender.set_target(target);
		}
	}
}

/// A [`Session::close`] waiting for the protocol to deliver what it queued.
enum Drain {
	/// Nobody asked for one.
	Idle,
	/// Requested: close once drained, or at the deadline.
	Waiting(crate::clock::Deadline),
	/// The drain closed the transport, with this outcome.
	Done(Result<(), Error>),
}

enum SamplerMode {
	/// Nobody wants stats; sampling is paused.
	Idle,
	/// Someone does; sample when the deadline elapses.
	// Keep the deadline under a task bit: advancing this driver's clock then
	// queues the sample without waking the already-running driver again.
	Polling {
		deadline: Box<kio::Tasks<crate::clock::Deadline>>,
	},
}

impl Supervisor {
	pub(crate) fn panicked(&mut self, error: Error) {
		let code = self.version.session_code(&SessionError::Internal);
		self.session.closing().close_local(code, &error);
		if let Ok(mut closed) = self.closed.write() {
			*closed = Some(Ended {
				err: error.clone(),
				drain: Some(Err(error.clone())),
			});
		}
		self.session.abort(&error, code, "session driver panicked");
	}
	const POLL_INTERVAL: Duration = Duration::from_millis(100);

	/// Whether something gave this work without waking the waiter it parked on, so the driver
	/// must poll it anyway. Everything else [`Self::poll`] reads wakes that waiter.
	pub(crate) fn due(&self) -> bool {
		// A close sent from inside the protocol, such as a violation on one stream, starts
		// the grace the transport has to confirm it.
		let closing = self.unconfirmed.is_none() && self.session.closing().is_sent();
		// An estimate consumer samples when the driver runs, never on a timer of its own, and
		// the stats readers' timer wakes the task directly.
		let sample = self.resample.is_some_and(|at| self.runtime.now() >= at);
		#[cfg(test)]
		let (closing, sample) = (closing && !self.forgets.0, sample && !self.forgets.1);
		closing || sample
	}

	/// Run for `task`, which skips this until `waiter` is woken or it is [`due`](Self::due).
	pub(crate) fn poll(&mut self, task: &kio::Waiter, waiter: &kio::Waiter) -> Poll<()> {
		if let Poll::Ready(err) = self.poll_ended(waiter) {
			self.end(err);
			return Poll::Ready(());
		}
		self.poll_running(task, waiter);
		// A close executed this turn starts its grace, which has to register its wakeup.
		if let Poll::Ready(err) = self.poll_ended(waiter) {
			self.end(err);
			return Poll::Ready(());
		}
		Poll::Pending
	}

	/// Resolve with why the session ended: the transport's terminal error, or this side's
	/// reason once the transport reports or has had its grace to confirm this side's close.
	fn poll_ended(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		let err = match self.closed_watch.poll_closed(waiter) {
			Poll::Ready(err) => match err.close_kind() {
				// The transport only knows this side closed it, so the reason is ours.
				crate::transport::CloseKind::Closed if err.session_error().is_none() => None,
				_ => {
					return Poll::Ready(self.version.transport_error_with(err, |err| {
						if self.version.is_lite() && !self.session.closing().is_local() {
							tracing::warn!(%err, "session transport error");
						}
					}));
				}
			},
			// A peer that is gone may never let a transport confirm a close, so a close this
			// side sent, by a handle or the protocol, ends the session after three round trips
			// and at least [`CLOSE_GRACE`], the time a live peer takes, however long the
			// transport takes; the transport goes on delivering it on its own.
			Poll::Pending => {
				if self.unconfirmed.is_none() && self.session.closing().is_sent() {
					let rtt = self.session.metrics().rtt().unwrap_or_default();
					let grace = (rtt * 3).max(CLOSE_GRACE);
					self.unconfirmed = Some(crate::clock::Deadline::after(&self.runtime, grace));
				}
				match &mut self.unconfirmed {
					Some(grace) => {
						ready!(grace.poll(waiter));
						None
					}
					None => return Poll::Pending,
				}
			}
		};
		Poll::Ready(err.unwrap_or_else(|| {
			self.session
				.closing()
				.cause(self.version)
				.unwrap_or(Error::Stream(crate::StreamError::Cancel))
		}))
	}

	/// Publish the session's end with `err`.
	fn end(&mut self, err: Error) {
		// Nothing samples once this returns, but `stats()` keeps serving
		// this cell, so leave it holding the session's final counters
		// rather than whichever sample the last demand happened to catch.
		//
		// Read the transport before taking the lock: its `metrics()` is arbitrary code, and
		// one that reads `Session::stats()` would deadlock on this cell.
		let sample = snapshot(&self.session, self.runtime.now());
		self.stats.lock().sample = sample;
		self.adoption = None;
		self.wire.take();
		let drain = match std::mem::replace(&mut self.drain, Drain::Idle) {
			Drain::Done(res) => Some(res),
			_ => None,
		};
		// Anything the peer is told is "no error" ended the session cleanly, by either side: one
		// spelling for each reader. The session handle reads it as the session's own cancel,
		// which bindings report as a shutdown; the tracks and auth it fed read it as a cancel,
		// which keeps them on their route.
		// scan:allow(error-branch, wire): picks the close code and reason a session ends with
		let (fed, err) = match SessionError::from(&err) {
			SessionError::Cancel => (
				Error::Stream(crate::StreamError::Cancel),
				Error::Session(SessionError::Cancel),
			),
			_ => (err.clone(), err),
		};
		self.auth.close(fed.clone());
		self.context.end(&fed);
		if let Ok(mut closed) = self.closed.write() {
			*closed = Some(Ended { err, drain });
		}
	}

	/// Run everything a live session does: its GOAWAY deadline, the handles' close
	/// requests, and the samplers.
	fn poll_running(&mut self, task: &kio::Waiter, waiter: &kio::Waiter) {
		if let Some(goaway) = &mut self.goaway
			&& let Poll::Ready(timeout) = goaway.poll(waiter)
		{
			self.goaway = None;
			if let Some(timeout) = timeout {
				tracing::warn!(?timeout, "peer did not leave before the GOAWAY deadline; closing");
				self.close(
					Error::Session(SessionError::GoawayTimeout),
					&Error::Session(SessionError::GoawayTimeout).to_string(),
				);
			}
		}

		// Execute the handle-side close requests. The channel closing is the
		// last handle dropping, with a request written just before winning over
		// the implicit cancel. A drain loops back to watch for an abort, which
		// cuts it short.
		while let Some(close) = &self.close {
			let draining = matches!(self.drain, Drain::Waiting(_));
			let (request, last) = match close.poll(waiter, |state| match &**state {
				Some(Close::Drain) if draining => Poll::Pending,
				Some(request) => Poll::Ready(request.clone()),
				None => Poll::Pending,
			}) {
				Poll::Ready(Ok(request)) => (Some(request), false),
				Poll::Ready(Err(last)) => (last.clone(), true),
				Poll::Pending => break,
			};
			match request {
				// The last handle dropped without asking for anything: the implicit cancel.
				None => {
					self.close_local("dropped");
					self.drain = Drain::Idle;
					self.close = None;
				}
				Some(Close::Abort(err)) => {
					self.close(err.clone(), &err.to_string());
					self.drain = Drain::Idle;
					self.close = None;
				}
				Some(Close::Drain) => {
					if !draining {
						self.drain = Drain::Waiting(crate::clock::Deadline::after(&self.runtime, CLOSE_TIMEOUT));
					}
					// No handle is left to abort.
					if last {
						self.close = None;
					}
				}
			}
		}

		// Before sampling, so a session starting to count is sampled this turn.
		if let Some(adoption) = &mut self.adoption {
			adoption.poll(self.send_bandwidth.as_ref(), waiter);
		}
		self.poll_sampler(task, waiter);
		if let Some(adoption) = &mut self.adoption {
			adoption.publish();
		}

		if let Some(probe) = &mut self.probe {
			probe.poll(waiter);
		}

		self.poll_liveness(waiter);
	}

	/// Publish each change in the peer's liveness the transport reports.
	fn poll_liveness(&mut self, waiter: &kio::Waiter) {
		let Some(liveness) = &self.liveness else {
			return;
		};
		loop {
			let last = *liveness.read();
			let Poll::Ready(now) = self.session.poll_liveness(waiter, last) else {
				return;
			};
			match liveness.write() {
				Ok(mut current) => *current = now,
				// Every consumer is gone for good.
				Err(_) => return,
			}
		}
	}

	pub(crate) fn draining(&self) -> bool {
		matches!(self.drain, Drain::Waiting(_))
	}

	/// Close the transport over `cause`, this side's reason for ending the session.
	fn close(&mut self, cause: Error, reason: &str) {
		let code = self.version.session_code(&SessionError::from(&cause));
		self.session.abort(&cause, code, reason);
	}

	/// Close the transport cleanly, for handles that dropped or drained.
	fn close_local(&mut self, reason: &str) {
		let cause = Error::Stream(crate::StreamError::Cancel);
		let code = self.version.session_code(&SessionError::from(&cause));
		self.session.closing().close_local(code, &cause);
		self.close(cause, reason);
	}

	/// Finish a requested drain once the protocol owes the peer nothing, or at
	/// the deadline. Returns whether this closed the transport.
	///
	/// Called after the protocol ran this turn, since only then is `drained`
	/// current.
	pub(crate) fn poll_drain(&mut self, drained: bool, waiter: &kio::Waiter) -> bool {
		let Drain::Waiting(deadline) = &mut self.drain else {
			return false;
		};
		let res = match drained {
			true => Ok(()),
			false if deadline.poll(waiter).is_ready() => Err(Error::Timeout),
			false => return false,
		};
		self.close_local("");
		self.drain = Drain::Done(res);
		// The transport is closed, so no later request can change anything.
		self.close = None;
		true
	}

	/// Take one sample, publishing it to the estimate channel.
	fn sample(&mut self) -> Stats {
		let now = self.runtime.now();
		let sample = snapshot(&self.session, now);
		self.sampled = Some(now);
		if let Some(estimate) = &self.estimate
			&& let Ok(mut current) = estimate.write()
		{
			let next = Estimate::from(&sample);
			// Only a change wakes the consumers.
			if *current != next {
				*current = next;
			}
		}
		sample
	}

	/// Take one sample for the readers that asked, and arm the next deadline.
	///
	/// Only this publishes the send estimate, so while the sampler idles it stays cleared
	/// (the setup seed included) through PROBE-driven samples, which nothing refreshes
	/// once PROBE closes.
	fn sample_demanded(&mut self) {
		let sample = self.sample();
		if let Some(producer) = &self.send_bandwidth {
			// An error means every consumer is gone for good; the stats cell
			// still wants the sample.
			if producer.set(sample.estimated_send_rate).is_err() {
				self.send_bandwidth = None;
			}
		}
		let mut stats = self.stats.lock();
		stats.sample = sample;
		stats.demanded = false;
		drop(stats);
		let next = crate::clock::Deadline::after(&self.runtime, Self::POLL_INTERVAL);
		match &mut self.mode {
			SamplerMode::Polling { deadline } => deadline.push(next),
			SamplerMode::Idle => {
				let mut deadline = kio::Tasks::new();
				deadline.push(next);
				self.mode = SamplerMode::Polling {
					deadline: Box::new(deadline),
				};
			}
		}
	}

	fn poll_sampler(&mut self, task: &kio::Waiter, waiter: &kio::Waiter) {
		self.poll_demanded(task, waiter);
		let estimated = self.poll_estimated(waiter);
		self.resample = match &self.mode {
			SamplerMode::Idle if !estimated => None,
			_ => self.sampled.and_then(|at| at.checked_add(Self::POLL_INTERVAL)),
		};
	}

	/// Sample for an estimate consumer if one is due, returning whether there is one.
	fn poll_estimated(&mut self, waiter: &kio::Waiter) -> bool {
		// An estimate consumer (a PROBE stream) samples only when the driver runs
		// anyway, never on a timer of its own: a session nothing wakes is sending
		// nothing, so its estimate has nothing new to say. The driver polls this
		// before the protocol, so the estimate a consumer reads is at most one
		// interval old.
		let Some(estimate) = &self.estimate else { return false };
		if !matches!(estimate.poll_wanted_changed(waiter, false), Poll::Ready(Ok(_))) {
			return false;
		}
		let now = self.runtime.now();
		if self
			.sampled
			.is_none_or(|at| now.duration_since(at) >= Self::POLL_INTERVAL)
		{
			// Not into the stats cell: writing it would wake this sampler's own
			// registration there, and stats readers demand their own samples.
			self.sample();
			// Nothing demands the send estimate, so the setup seed is as stale as any
			// idle sample: clear it so a later reader waits for its own sample.
			if matches!(self.mode, SamplerMode::Idle)
				&& let Some(producer) = &self.send_bandwidth
				&& producer.set(None).is_err()
			{
				self.send_bandwidth = None;
			}
		}
		true
	}

	/// Sample on an interval while a bandwidth consumer or a stats reader wants it.
	fn poll_demanded(&mut self, task: &kio::Waiter, waiter: &kio::Waiter) {
		loop {
			match &mut self.mode {
				SamplerMode::Idle => {
					// Demand is a bandwidth consumer appearing or a stats read.
					let mut demanded = match &self.send_bandwidth {
						Some(producer) => match producer.poll_wanted_changed(waiter, false) {
							Poll::Ready(Ok(_)) => true,
							Poll::Ready(Err(_)) => {
								self.send_bandwidth = None;
								false
							}
							Poll::Pending => false,
						},
						None => false,
					};
					demanded |= self
						.stats
						.poll(waiter, |state| match state.demanded {
							true => Poll::Ready(()),
							false => Poll::Pending,
						})
						.is_ready();
					if !demanded {
						return;
					}
					self.sample_demanded();
				}
				SamplerMode::Polling { deadline } => {
					// On the task: a wake of `waiter` from the clock this same poll advanced
					// would have the task poll again for nothing.
					if deadline.poll(task).is_pending() {
						return;
					}
					// The interval elapsed: pause unless someone still cares.
					let wanted = self
						.send_bandwidth
						.as_ref()
						.is_some_and(|producer| producer.demand().wanted());
					if !wanted && !self.stats.read().demanded {
						// Unsampled from here on, so a reader that returns waits for a fresh
						// sample instead of acting on this one, however old it gets.
						if let Some(producer) = &self.send_bandwidth
							&& producer.set(None).is_err()
						{
							self.send_bandwidth = None;
						}
						self.mode = SamplerMode::Idle;
						continue;
					}
					self.sample_demanded();
					// Loop so the fresh deadline registers the waiter.
				}
			}
		}
	}
}

/// A [`Stats`] snapshot of the transport's metrics and wire counters, stamped `at`.
fn snapshot<S: crate::transport::poll::Session>(session: &S, at: crate::clock::Instant) -> Stats {
	// Metrics first: a transport that polls its byte counts refreshes its wire while reading them.
	let metrics = session.metrics();
	let wire = session.wire();
	let bytes = wire.as_ref().filter(|wire| wire.counts_bytes());
	Stats {
		rtt: metrics.rtt(),
		min_rtt: metrics.min_rtt(),
		estimated_send_rate: metrics.estimated_send_rate(),
		bytes_sent: bytes.map(crate::transport::Wire::sent_bytes),
		bytes_received: bytes.map(crate::transport::Wire::received_bytes),
		bytes_lost: metrics.bytes_lost(),
		packets_sent: metrics.packets_sent(),
		packets_received: metrics.packets_received(),
		packets_lost: metrics.packets_lost(),
		streams_evicted: metrics.streams_evicted(),
		credit_stalls: wire.as_ref().map(crate::transport::Wire::credit_stalls),
		credit_stalled: wire.as_ref().map(crate::transport::Wire::credit_stalled),
		at,
		// Counted by the protocol, not the transport: filled in by `Session::stats`.
		datagrams_unrouted: None,
	}
}

// The point of the sever: the handle's auto-traits no longer depend on which
// transport the runtime drives, so every consumer (moq-ffi needs Send + Sync)
// works over every transport, pinned `!Send` ones included.
const _: () = {
	const fn assert_send_sync<T: Send + Sync>() {}
	assert_send_sync::<Session>();
};

/// Session-local advertisement withdrawal; the source origin remains shared.
#[derive(Clone, Default)]
pub(crate) struct Withdrawal(kio::Shared<WithdrawalState>);

#[derive(Default)]
struct WithdrawalState {
	closing: bool,
	active: usize,
}

impl Withdrawal {
	pub(crate) fn begin(&self) {
		let mut state = self.0.lock();
		if !state.closing {
			state.closing = true;
		}
	}

	pub(crate) fn poll(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0
			.poll(
				waiter,
				|state| if state.closing { Poll::Ready(()) } else { Poll::Pending },
			)
			.map(|_| ())
	}

	pub(crate) fn drained(&self) -> bool {
		self.0.read().active == 0
	}

	pub(crate) fn register(&self) -> Withdrawing {
		self.0.lock().active += 1;
		Withdrawing(self.clone())
	}
}

pub(crate) struct Withdrawing(Withdrawal);

impl Drop for Withdrawing {
	fn drop(&mut self) {
		self.0.0.lock().active -= 1;
	}
}

/// The subscriptions and fetches a session carries in either direction, which [`Session::idle`]
/// waits to reach zero, beside what a link's other services carry.
pub(crate) use kixel_net::link::{Work, Working};

/// Bounds on what one peer can make a session hold, where its transport does not already.
///
/// Each request holds a stream of its own, so the transport's stream credit bounds those.
/// A peer that announces past `announces` or `announce_bytes` loses the session, closed with
/// `TOO_MANY_REQUESTS`; a listing past `tracks` or a subscription past `ranges` fails alone.
/// The stats sessions rows report announcement and subscription peaks.
///
/// ```
/// let mut limits = moq_net::session::Limits::default();
/// limits.announces = 1_000;
/// limits.tracks = 10_000;
/// limits.ranges = Some(1_000);
/// limits.announce_bytes = 256 << 10;
/// limits.live_edges = Some(64 << 20);
/// let client = moq_net::Client::new().with_limits(limits);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Broadcasts (moq-lite) or namespaces (moq-transport) the peer may have announced to us.
	///
	/// One broader than what the peer may publish counts once for each of the prefixes beneath
	/// it that it is held at. So does one we announce that is broader than prefixes the peer asks
	/// for, held once for each.
	pub announces: usize,

	/// Tracks the peer's listings of its broadcasts may have us hold at once, across every
	/// broadcast listed.
	pub tracks: usize,

	/// Ranges the peer's subscriptions may list at once, beyond the first of each.
	///
	/// A moq-lite-07 SUBSCRIBE or SUBSCRIBE_UPDATE that takes the session past it ends that
	/// subscription with [`StreamError::NotSupported`](crate::StreamError::NotSupported); the
	/// session and its other subscriptions continue. Defaults to `None`, unbounded, as a relay
	/// subscribes with the ranges of every viewer behind it; set it for ordinary clients.
	pub ranges: Option<usize>,

	/// Bytes of path the claims a moq-lite-07 peer has announced to us may name in all.
	///
	/// A lite-07 claim may copy most of its path from another the peer holds, so a few bytes
	/// on the wire can name a path thousands of bytes long; this bounds what those paths hold,
	/// whatever the count. A claim held at several prefixes counts the path of each.
	pub announce_bytes: usize,

	/// Bytes the newest group of every track we receive from the peer may hold in all.
	///
	/// The cache never evicts a live track's newest group, so a peer holding many quiet
	/// tracks would otherwise hold one group each past any cache capacity. Past this, the
	/// session sheds its own live edges in delivery's priority order, the lowest-priority
	/// track and then the edge that moved longest ago first: the frames readers took (a
	/// compressed track's inflated copies aside), then whole edges, of which the one being
	/// written keeps its newest frame. A track nothing refills, as one published in process,
	/// gives up its taken frames only after every such edge nobody reads. Defaults to 256 MiB; `None` leaves them unbounded, as
	/// a relay does for its trusted peers.
	///
	/// A pool with a floor (`cache::Config::with_floor`) bills each local track's floor here
	/// too, and a session past this first gives up its floors' protection, evicting nothing,
	/// before it sheds any live edge.
	pub live_edges: Option<u64>,
}

impl Default for Limits {
	/// Generous enough for a relay mesh carrying a large origin, apart from `live_edges`, which
	/// a relay lifts for its trusted peers; lower them for untrusted peers.
	fn default() -> Self {
		Self {
			announces: 100_000,
			tracks: 100_000,
			ranges: None,
			// An average path of about 160 bytes at the full count.
			announce_bytes: 16 << 20,
			live_edges: Some(256 << 20),
		}
	}
}

/// The most AUTH streams one session may hold open, each a token this side verifies and
/// keeps verified. Mirrored in `js/net/src/util/limits.ts`.
pub(crate) const MAX_AUTH_STREAMS: usize = 32;

/// The most discovery streams one session may hold open: moq-lite's ANNOUNCE_REQUEST, one per
/// watched prefix before moq-lite-07, and moq-transport's SUBSCRIBE_NAMESPACE. Well above
/// real use, since a released moq-lite-06 client whose stream is refused loses the session.
/// Mirrored in `js/net/src/util/limits.ts`.
pub(crate) const MAX_DISCOVERY_STREAMS: usize = 1024;

/// A count of live entries shared across a session, refused past its cap.
#[derive(Clone)]
pub(crate) struct Slots {
	live: Arc<std::sync::atomic::AtomicUsize>,
	max: usize,
	/// Where the most this session has held is reported.
	stats: Option<(crate::stats::Session, crate::stats::Cap)>,
}

impl Slots {
	pub(crate) fn new(max: usize) -> Self {
		Self {
			live: Default::default(),
			max,
			stats: None,
		}
	}

	/// Report how many are held to `stats`, as `cap`'s peak.
	pub(crate) fn with_stats(mut self, stats: &crate::stats::Session, cap: crate::stats::Cap) -> Self {
		stats.track_held(cap, &self.live);
		self.stats = Some((stats.clone(), cap));
		self
	}

	/// How many more slots may be taken right now.
	pub(crate) fn available(&self) -> usize {
		self.max
			.saturating_sub(self.live.load(std::sync::atomic::Ordering::Acquire))
	}

	/// Take one slot until the returned guard drops, or [`Error::TooManyRequests`] at the cap.
	///
	/// A peer whose own request runs past its limits loses the session.
	pub(crate) fn acquire(&self) -> Result<Slot, Error> {
		self.take(1)
	}

	/// Take `count` slots until the returned guard drops, or [`Error::TooManyRequests`] when
	/// they would run past the cap.
	pub(crate) fn take(&self, count: usize) -> Result<Slot, Error> {
		use std::sync::atomic::Ordering;
		let live = self
			.live
			.try_update(Ordering::AcqRel, Ordering::Acquire, |live| {
				live.checked_add(count).filter(|held| *held <= self.max)
			})
			.map_err(|_| Error::TooManyRequests)?;
		Ok(self.held(live + count, count))
	}

	/// Count one entry the transport already bounds until the returned guard drops, past the
	/// cap too, so entries taken with [`Self::acquire`] see it.
	pub(crate) fn hold(&self) -> Slot {
		let held = self.live.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
		self.held(held, 1)
	}

	/// A guard holding no slots yet, for [`Slot::resize`] to grow.
	pub(crate) fn empty(&self) -> Slot {
		Slot {
			live: self.live.clone(),
			count: 0,
		}
	}

	fn held(&self, held: usize, count: usize) -> Slot {
		if let Some((stats, cap)) = &self.stats {
			stats.hold(*cap, held as u64);
		}
		Slot {
			live: self.live.clone(),
			count,
		}
	}
}

impl Default for Slots {
	/// Unlimited, for sessions and tests that configure nothing.
	fn default() -> Self {
		Self::new(usize::MAX)
	}
}

/// Slots taken from [`Slots`], released on drop.
pub(crate) struct Slot {
	live: Arc<std::sync::atomic::AtomicUsize>,
	count: usize,
}

impl Slot {
	/// How many slots this holds.
	pub(crate) fn count(&self) -> usize {
		self.count
	}

	/// Hold `count` slots of `slots`, which this came from, instead of as many as now.
	/// [`Error::TooManyRequests`] when growing would run past the cap, holding what it did.
	pub(crate) fn resize(&mut self, slots: &Slots, count: usize) -> Result<(), Error> {
		match count.checked_sub(self.count) {
			// Emptied before it drops, as this one releases what it took.
			Some(more) => slots.take(more)?.count = 0,
			None => {
				self.live
					.fetch_sub(self.count - count, std::sync::atomic::Ordering::AcqRel);
			}
		}
		self.count = count;
		Ok(())
	}
}

impl Drop for Slot {
	fn drop(&mut self) {
		self.live.fetch_sub(self.count, std::sync::atomic::Ordering::AcqRel);
	}
}

#[cfg(test)]
mod tests;
