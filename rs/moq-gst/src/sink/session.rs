//! The MoQ session: connect, transport lifecycle, and the observable status the element exposes.
//!
//! The producers are created here (so the broadcast/catalog exist before connect, buffering early
//! frames) but handed back to the element, which writes into them synchronously from each pad's
//! streaming thread. This task only owns connect, the transport's lifetime, and stats; it touches no
//! media.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Result;
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use moq_tokio::connection::{Monitor, Observation, Phase};

use super::MoqSink as Element;

pub(crate) static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.expect("spawn tokio runtime")
});

pub(crate) static CAT: LazyLock<gst::DebugCategory> =
	LazyLock::new(|| gst::DebugCategory::new("moq-sink", gst::DebugColorFlags::empty(), Some("MoQ Sink Element")));

/// The publish connection's lifecycle, surfaced as the `status` property.
///
/// Bundles what a bare `connected` bool can't: `Failed` (a terminal give-up) is distinct from
/// `Disconnected` (a drop the reconnect loop is still retrying), so a consumer watching
/// `notify::status` learns when a connection is newly established or permanently rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, glib::Enum)]
#[enum_type(name = "GstMoqConnectionStatus")]
#[non_exhaustive]
pub enum ConnectionStatus {
	/// No live session: either the first connect is still pending or an established one dropped and a
	/// reconnect is in flight.
	#[default]
	#[enum_value(name = "Disconnected: no live session, (re)connecting", nick = "disconnected")]
	Disconnected,
	/// A session is connected and publishing.
	#[enum_value(name = "Connected: session established", nick = "connected")]
	Connected,
	/// The reconnect loop gave up permanently (a first session that failed or was refused before it
	/// was healthy, or a bounded backoff that ran out). Terminal.
	#[enum_value(name = "Failed: connection rejected, gave up", nick = "failed")]
	Failed,
}

/// The connect/version surface behind the `status`, `connected`, and `moq-version` properties. One per
/// session: the element swaps in a fresh `Arc` on every start, so a previous session's task (which may
/// still be unwinding) writes only its own detached copy and can never clobber the live status. The
/// bitrate properties read a [`moq_net::bandwidth::Consumer`] directly, so they aren't mirrored here.
#[derive(Default)]
struct StatusInner {
	status: ConnectionStatus,
	version: Option<String>,
}

/// Shared session status, read by the element's property getters and written by the session task.
#[derive(Default)]
pub struct Status {
	inner: Mutex<StatusInner>,
}

impl Status {
	/// Set the connection status and negotiated version together, so a `notify::status` handler that
	/// re-reads `moq-version` sees the two consistent.
	fn set(&self, status: ConnectionStatus, version: Option<String>) {
		let mut inner = self.inner.lock().unwrap();
		inner.status = status;
		inner.version = version;
	}

	/// The current connection lifecycle status.
	pub fn status(&self) -> ConnectionStatus {
		self.inner.lock().unwrap().status
	}

	/// Whether a session is currently connected.
	pub fn connected(&self) -> bool {
		self.inner.lock().unwrap().status == ConnectionStatus::Connected
	}

	/// The negotiated MoQ version, or None when not connected.
	pub fn version(&self) -> Option<String> {
		self.inner.lock().unwrap().version.clone()
	}

	/// Mark the session as given up, as its task does on a terminal error.
	#[cfg(test)]
	pub(super) fn fail(&self) {
		self.set(ConnectionStatus::Failed, None);
	}
}

/// Convert only transport metrics actually supplied by the active backend into the public property.
fn connection_stats_structure(
	stats: moq_net::session::Stats,
	recv_rate: Option<moq_net::bandwidth::Rate>,
) -> gst::Structure {
	let mut structure = gst::Structure::new_empty("moq-connection-stats");
	if let Some(rtt) = stats.rtt {
		structure.set("rtt-us", u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX));
	}
	for (name, value) in [
		(
			"estimated-send-rate-bps",
			stats.estimated_send_rate.map(moq_net::bandwidth::Rate::as_bps),
		),
		(
			"estimated-recv-rate-bps",
			recv_rate.map(moq_net::bandwidth::Rate::as_bps),
		),
		("bytes-sent", stats.bytes_sent),
		("bytes-received", stats.bytes_received),
		("bytes-lost", stats.bytes_lost),
		("packets-sent", stats.packets_sent),
		("packets-received", stats.packets_received),
		("packets-lost", stats.packets_lost),
	] {
		if let Some(value) = value {
			structure.set(name, value);
		}
	}
	structure
}

/// One coherent readout of both presence counters, so `started - ended` never mixes two samples.
pub(super) fn sessions_structure(presence: moq_net::stats::Presence) -> gst::Structure {
	gst::Structure::builder("moq-sessions")
		.field("started", presence.sessions_started)
		.field("ended", presence.sessions_ended)
		.build()
}

/// The connection settings, validated out of the GObject properties.
#[derive(Clone)]
pub struct ResolvedSettings {
	/// Relay URL to connect to.
	pub url: url::Url,
	/// Name to publish the broadcast under.
	pub broadcast: String,
	/// The shared connection properties resolved before startup.
	pub connect: moq_tokio::connect::Config,
	/// The shared QUIC properties resolved before startup.
	pub quic: moq_tokio::quic::Config,
	/// How long a published group stays cached with nobody reading it.
	pub cache_expiry: std::time::Duration,
}

/// The origin the sink publishes on: a cache pool with the sink's idle window.
pub(super) fn origin_config(settings: &ResolvedSettings) -> moq_net::origin::Config {
	let mut config = moq_net::origin::Config::default();
	config.pool = moq_net::cache::Pool::new(moq_net::cache::Config::default().with_expiry(settings.cache_expiry));
	config
}

/// Builds the connect configuration with the sink's TLS and backoff overrides.
pub(super) fn connect_config(settings: &ResolvedSettings) -> moq_tokio::connect::Config {
	settings.connect.clone()
}

/// The QUIC transport overrides the sink exposes as properties.
pub(super) fn quic_config(settings: &ResolvedSettings) -> moq_tokio::quic::Config {
	settings.quic.clone()
}

/// Whether one generation of the publication is still open, and if not, how it ended.
///
/// Monotonic: `Open` moves once, and the first terminal transition wins. A flushing restart after EOS
/// does not reopen it: it opens a new generation with a new completion. `Eos` beating a later error
/// is deliberate, not a tie-break: by then the producers and the catalog were consumed cleanly, so the
/// failure happened after the publication was already complete and must not rewrite it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Completion {
	/// Request pads, negotiation, publication and flow resets are allowed.
	Open,
	/// Every pad ended cleanly and the producers were consumed.
	Eos,
	/// A session or finalize error ended the publication.
	Failed,
}

/// The atomic behind a [`CompletionHandle`], reached only through the typed methods so no caller can
/// write a state the transition rules forbid.
pub(crate) struct CompletionState(AtomicU8);

/// One publication generation's completion, shared by the element and the pads that joined it.
///
/// Every clone belongs to one exact generation, so this doubles as its identity: a linger task that
/// outlived its generation still holds only that generation's handle, and `Arc::ptr_eq` answers whether
/// a deferred message still belongs to the live publication.
pub(crate) type CompletionHandle = Arc<CompletionState>;

impl CompletionState {
	const OPEN: u8 = 0;
	const EOS: u8 = 1;
	const FAILED: u8 = 2;

	pub(crate) fn new() -> CompletionHandle {
		Arc::new(Self(AtomicU8::new(Self::OPEN)))
	}

	pub(crate) fn get(&self) -> Completion {
		match self.0.load(Ordering::Relaxed) {
			Self::EOS => Completion::Eos,
			Self::FAILED => Completion::Failed,
			_ => Completion::Open,
		}
	}

	pub(crate) fn is_open(&self) -> bool {
		self.0.load(Ordering::Relaxed) == Self::OPEN
	}

	/// Take the clean terminal state, returning whether this call is the one that took it.
	pub(crate) fn finish(&self) -> bool {
		self.take(Self::EOS)
	}

	/// Take the failed terminal state, returning whether this call is the one that took it.
	pub(crate) fn fail(&self) -> bool {
		self.take(Self::FAILED)
	}

	/// Compare-exchange rather than a store: a loser that overwrote the winner would turn an EOS the
	/// element already earned into a bus error.
	fn take(&self, terminal: u8) -> bool {
		self.0
			.compare_exchange(Self::OPEN, terminal, Ordering::Relaxed, Ordering::Relaxed)
			.is_ok()
	}
}

/// Permission for one session's task to report a terminal failure on the bus.
///
/// Held between creating the session and completing `READY -> PAUSED`. Marking it releases the task;
/// dropping it unmarked leaves the task parked, which is what a rolled-back transition wants, since
/// the session it belonged to is torn down with it.
pub(crate) struct SessionRegistration {
	gate: Arc<tokio::sync::Notify>,
}

impl SessionRegistration {
	/// Release the task: the element installed this session, so its errors now have somewhere to land.
	pub(crate) fn mark_registered(self) {
		self.gate.notify_one();
	}
}

/// A running session: the connect/lifecycle task plus the state the property getters read. Dropping the
/// `Session` (or the producers held by the element) tears it down.
pub(crate) struct Session {
	join: tokio::task::JoinHandle<()>,
	/// The origin the connection serves, which mints each generation's route.
	origin: moq_net::origin::Producer,
	/// The path every generation publishes at.
	broadcast: String,
	/// The reconnect loop, held so [`stop`](Self::stop) can end it.
	connection: moq_tokio::Connecting,
	/// The client behind `connection`, closed by [`stop`](Self::stop) so the close reaches the
	/// relay before the process exits rather than leaving it to time the connection out.
	client: moq_tokio::Client,
	status: Arc<Status>,
	/// The live send-bitrate estimate, tracked across reconnects by the reconnect loop. Read directly
	/// by the `estimated-send-rate` getter.
	send_bandwidth: moq_net::bandwidth::Consumer,
	/// The live recv-bitrate estimate, tracked across reconnects by the reconnect loop. Read directly
	/// by the `estimated-recv-rate` getter.
	recv_bandwidth: moq_net::bandwidth::Consumer,
	/// Divides this publication's send estimate among tracks that opt into a ceiling. The reconnect
	/// handle owns the registry, so reservations and their probe target survive reconnects.
	bandwidth: moq_net::bandwidth::Allocator,
	connection_stats: moq_tokio::connection::Monitor,
}

impl Session {
	/// Spawn the connect task. The element publishes each generation through [`publish`](Self::publish);
	/// the session task owns only the connection and the status.
	pub fn start(settings: ResolvedSettings, element: glib::WeakRef<Element>) -> Result<(Self, SessionRegistration)> {
		let _rt = RUNTIME.enter();

		let origin = moq_tokio::origin::spawn_config(origin_config(&settings));
		let status = Arc::new(Status::default());

		// Publish through a background reconnect loop: connect, wait for close, reconnect with backoff.
		// `timeout = 0` drops the give-up deadline so an unattended publisher outlives relay/QUIC
		// outages of any length, which is the trade this element wants: a pipeline nobody is watching
		// should still be publishing when the relay comes back. The loop still ends when the relay
		// never accepted a session, such as when it refuses the token, posting the bus error
		// below. During an outage the pad threads keep writing (bounded
		// by moq-net's per-group eviction) and the relay catches up from a group boundary on
		// reconnect. A bounded policy is available via `ClientConfig::backoff`.
		let client = connect_config(&settings)
			.init(quic_config(&settings))?
			.with_publisher(origin.consume());
		let reconnect = client.connect(settings.url.clone());
		// Persistent handles that survive reconnects; the getters read them without touching the loop.
		let send_bandwidth = reconnect.send_bandwidth();
		let recv_bandwidth = reconnect.recv_bandwidth();
		let bandwidth = reconnect.allocator();
		let connection_stats = reconnect.monitor();

		// The task is spawned parked. An immediate auth rejection would otherwise race the element
		// installing this session, and its bus error would be discarded for belonging to no live one.
		let gate = Arc::new(tokio::sync::Notify::new());
		let join = RUNTIME.spawn(forward(
			Watched::new(&reconnect),
			origin.clone(),
			status.clone(),
			element,
			gate.clone(),
		));

		Ok((
			Self {
				join,
				origin,
				broadcast: settings.broadcast,
				connection: reconnect,
				client,
				status,
				send_bandwidth,
				recv_bandwidth,
				bandwidth,
				connection_stats,
			},
			SessionRegistration { gate },
		))
	}

	/// Create one generation's broadcast and catalog producer, for the element to hold and write into.
	///
	/// Each generation is a new stream under a fresh identity, which the route mints: a restarted
	/// pipeline or a flushing restart after EOS never resumes viewers into the old group sequence.
	/// Reconnects keep it.
	pub fn publish(&self) -> Result<(moq_net::origin::Route, moq_mux::catalog::Producer)> {
		// Producer setup may touch tokio time (group eviction), so run it inside the runtime context.
		let _rt = RUNTIME.enter();
		let route = self
			.origin
			.route(&self.broadcast, moq_net::origin::RouteOptions::default())?;
		gst::info!(CAT, "publishing {} under identity {}", self.broadcast, route.identity());
		let catalog =
			moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default())?;
		Ok((route, catalog))
	}

	/// The live status, read by the element's property getters. Fresh per session, so it also
	/// identifies the session a deferred failure came from.
	pub fn status(&self) -> &Arc<Status> {
		&self.status
	}

	/// Whether the reconnect loop gave up, which no later generation can publish past.
	pub fn failed(&self) -> bool {
		self.status.status() == ConnectionStatus::Failed
	}

	/// The congestion controller's send estimate in bits per second, 0 when disconnected or unavailable.
	pub fn estimated_send_rate(&self) -> u64 {
		self.send_bandwidth.peek().map_or(0, moq_net::bandwidth::Rate::as_bps)
	}

	/// The estimated receive bitrate in bits per second, 0 when disconnected or unavailable.
	pub fn estimated_recv_rate(&self) -> u64 {
		self.recv_bandwidth.peek().map_or(0, moq_net::bandwidth::Rate::as_bps)
	}

	/// The allocator shared by tracks published in this session.
	pub fn bandwidth(&self) -> moq_net::bandwidth::Allocator {
		self.bandwidth.clone()
	}

	#[cfg(test)]
	pub(super) fn replace_bandwidth(&mut self, bandwidth: moq_net::bandwidth::Allocator) {
		self.bandwidth = bandwidth;
	}

	/// Snapshot the current connection statistics, or None while disconnected.
	pub fn connection_stats(&self) -> Option<gst::Structure> {
		self.connection_stats
			.stats()
			.map(|stats| connection_stats_structure(stats, self.recv_bandwidth.peek()))
	}

	/// Cumulative connects and disconnects recorded by the reconnect loop.
	pub fn presence(&self) -> moq_net::stats::Presence {
		self.connection_stats.presence()
	}

	/// Stop the session: a clean local close, never an error. Returns once the reconnect loop has ended.
	///
	/// Aborting only cancels the loop at its next await point, and a worker may be mid-dial. Without the
	/// wait, that dial outlives the state change an application waits on before it exits (`gst-launch`
	/// right after NULL).
	pub fn stop(self) {
		self.join.abort();
		self.connection
			.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		crate::block_on(async {
			crate::connection::closed(&self.connection_stats).await;
			// A clone, since `Drop` keeps the fields in place; it closes the shared endpoint.
			self.client.clone().close().await;
		});
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		// Abort on any teardown path (explicit `stop`, or the element dropped early) so the reconnect
		// loop can't outlive the element.
		self.join.abort();
	}
}

/// Track the reconnect loop's observable state into the element's [`Status`] and fire GObject
/// notifications until the loop stops.
///
/// The reconnect loop owns the session; this task follows [`moq_tokio::Connection`] to mirror
/// status/version into the `Status` the getters read, and watches the persistent bandwidth consumers
/// only to `notify` the bitrate properties (the getters read the estimates directly). Each source is
/// notified on its own change: a status edge notifies `status`/`connected`/`moq-version` together, a
/// presence change notifies `sessions` and `connection-stats`, and a bitrate change notifies just that
/// bitrate. The loop stops only on a terminal error (a first session that never became healthy, or a
/// bounded backoff's give-up), which the `Err` arm posts as a bus error.
/// [`Session`] aborts this task on stop or drop, and dropping its own `Connecting` handle with it quietly
/// tears the loop down.
async fn forward(
	reconnect: Watched,
	origin: moq_net::origin::Producer,
	status: Arc<Status>,
	element: glib::WeakRef<Element>,
	registered: Arc<tokio::sync::Notify>,
) {
	wait_for_registration(registered).await;
	forward_registered(reconnect, origin, status, element).await;
}

async fn wait_for_registration(registered: Arc<tokio::sync::Notify>) {
	// `Notify` keeps the permit, so marking before the task parks here is not a lost wakeup. A session
	// rolled back instead of marked is aborted by `Session`'s `Drop`, which unparks nothing.
	registered.notified().await;
}

async fn forward_registered(
	reconnect: Watched,
	origin: moq_net::origin::Producer,
	status: Arc<Status>,
	element: glib::WeakRef<Element>,
) {
	// Hold the origin producer for the task's lifetime so the broadcasts created on it stay routable:
	// the reconnecting client owns the consumer (taken once, via `origin.consume()` at start) and
	// serves it on each connect.
	let _origin = origin;

	// Persistent across reconnects; watched only to fire property notifications.
	let Watched {
		mut send_bandwidth,
		mut recv_bandwidth,
		monitor,
	} = reconnect;
	let mut connection_stats = monitor.clone();
	// None until the first observation, which reports too: a session may connect before
	// registration ends.
	let mut revision = None;

	loop {
		tokio::select! {
			// Poll the state first: once the loop stops it is ready immediately, so we exit rather
			// than spinning on the bandwidth channels the loop closes as it stops.
			biased;

			result = next_state(&monitor, revision) => match result {
				Ok(observed) if !matches!(observed.phase, Phase::Closed { .. }) => {
					revision = Some(observed.revision);
					// A GOAWAY's migration still serves on the old session.
					let (connection, version) = match &observed.phase {
						Phase::Connected { version, .. } | Phase::Migrating { version, .. } => {
							(ConnectionStatus::Connected, Some(version.to_string()))
						}
						_ => (ConnectionStatus::Disconnected, None),
					};
					status.set(connection, version);
					match observed.phase {
						Phase::Connected { .. } => gst::info!(CAT, "session connected"),
						Phase::Migrating { .. } => gst::info!(CAT, "session migrating after a GOAWAY"),
						Phase::Disconnected { .. } => gst::warning!(CAT, "session disconnected, reconnecting"),
						_ => {}
					}
					notify(&element, &["status", "connected", "moq-version", "connection-stats"]);
				}
				_ => {
					// The closed phase tells a stop from a give-up. A stop is what `Session::stop` asked
					// for: its abort cannot cancel a poll already in flight, so the loop's end can reach
					// the task before the task ends. The loop closes its phase before its channel.
					let Phase::Closed { failure: Some(err), .. } = monitor.state().phase else {
						return;
					};
					// The reconnect loop stopped on a terminal error (a first session that never became
					// healthy, or a bounded backoff's give-up). Recorded first, so a generation opened from
					// here on is born failed; the element then ends the current one under its lock,
					// stopping the pad threads feeding a dead session. That comes before any notification:
					// a watcher that ends the last stream on the status change would otherwise complete it
					// as a clean EOS and swallow the error. The pad updates and the bus error go out only
					// after watchers read `Failed`: a bus handler that stops the pipeline would otherwise
					// clear the session first.
					status.set(ConnectionStatus::Failed, None);
					let obj = element.upgrade();
					let failed = obj
						.as_ref()
						.and_then(|obj| obj.imp().fail_session(&status, format!("{err:?}")));
					notify(&element, &["status", "connected", "moq-version", "connection-stats", "sessions"]);
					if let (Some(obj), Some(failed)) = (obj, failed) {
						obj.imp().publish_finished(failed);
					}
					return;
				}
			},

				// A closed estimate means the reconnect loop is gone for good, so stop rather than spin on
				// a channel that is now always ready. The biased status arm above wins when it has the
				// reason, which is the usual way this loop ends.
				result = send_bandwidth.changed() => match result {
					Ok(_) => notify(&element, &["estimated-send-rate"]),
					Err(_) => return,
				},
				result = recv_bandwidth.changed() => match result {
					Ok(_) => notify(&element, &["estimated-recv-rate"]),
					Err(_) => return,
				},
			result = connection_stats.presence_changed() => match result {
				Ok(_) => notify(&element, &["sessions", "connection-stats"]),
				Err(_) => return,
			},
		}
	}
}

/// The persistent handles the status task watches, none of which keeps the reconnect loop alive.
struct Watched {
	send_bandwidth: moq_net::bandwidth::Consumer,
	recv_bandwidth: moq_net::bandwidth::Consumer,
	monitor: Monitor,
}

impl Watched {
	fn new(connecting: &moq_tokio::Connecting) -> Self {
		Self {
			send_bandwidth: connecting.send_bandwidth(),
			recv_bandwidth: connecting.recv_bandwidth(),
			monitor: connecting.monitor(),
		}
	}
}

/// The connection's state at once the first time, then once it changes from revision `after`.
async fn next_state(monitor: &Monitor, after: Option<u64>) -> moq_tokio::Result<Observation> {
	match after {
		None => Ok(monitor.state()),
		Some(after) => monitor.state_changed(after).await,
	}
}

/// Emit a GObject `notify` for each named property, on the connect/disconnect/bitrate edges, never per
/// sample.
pub(super) fn notify(element: &glib::WeakRef<Element>, props: &[&str]) {
	if let Some(obj) = element.upgrade() {
		for prop in props {
			obj.notify(prop);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn connection_stats_preserve_unavailable_separately_from_zero() {
		gst::init().unwrap();
		let mut stats = moq_net::session::Stats::default();
		stats.rtt = Some(std::time::Duration::ZERO);
		stats.bytes_sent = Some(0);
		stats.packets_lost = Some(7);
		let structure = connection_stats_structure(stats, None);
		assert_eq!(structure.get::<u64>("rtt-us"), Ok(0));
		assert_eq!(structure.get::<u64>("bytes-sent"), Ok(0));
		assert_eq!(structure.get::<u64>("packets-lost"), Ok(7));
		assert!(!structure.has_field("bytes-received"));
	}

	#[test]
	fn sessions_structure_reads_both_counters_together() {
		gst::init().unwrap();
		let mut presence = moq_net::stats::Presence::default();
		presence.sessions_started = 3;
		presence.sessions_ended = 2;
		let structure = sessions_structure(presence);
		assert_eq!(structure.name(), "moq-sessions");
		assert_eq!(structure.get::<u64>("started"), Ok(3));
		assert_eq!(structure.get::<u64>("ended"), Ok(2));
	}

	fn started_with_broadcast() -> (Session, moq_net::origin::Route) {
		let session = started_session();
		let (route, _) = session.publish().unwrap();
		(session, route)
	}

	fn started_session() -> Session {
		gst::init().unwrap();
		let settings = ResolvedSettings {
			url: "https://127.0.0.1:1".parse().unwrap(),
			broadcast: "test".into(),
			connect: crate::connection::Settings::default().resolve().unwrap().0,
			quic: Default::default(),
			cache_expiry: moq_net::cache::DEFAULT_EXPIRY,
		};
		let (session, registration) = Session::start(settings, glib::WeakRef::new()).unwrap();
		registration.mark_registered();
		session
	}

	fn started() -> (Session, Monitor) {
		let (session, _) = started_with_broadcast();
		let monitor = session.connection_stats.clone();
		(session, monitor)
	}

	fn announced_identity(route: &moq_net::origin::Route) -> moq_net::Identity {
		assert!(route.is_announced());
		route.identity()
	}

	// Under one identity, a restart whose old route lingers would resume viewers into the old run's groups.
	#[test]
	fn each_run_announces_a_new_identity() {
		let (first, first_broadcast) = started_with_broadcast();
		let first_identity = announced_identity(&first_broadcast);
		first.stop();

		let (second, second_broadcast) = started_with_broadcast();
		assert_ne!(announced_identity(&second_broadcast), first_identity);
		second.stop();
	}

	// A flushing restart after EOS publishes the next generation while the session stays connected. It
	// opens before the finished one closes, so the path is never left unannounced, and the finished
	// one's teardown must not take the new one with it.
	#[test]
	fn each_generation_replaces_the_last_under_a_new_identity() {
		let session = started_session();
		let consumer = session.origin.consume();
		let (first, _first_catalog) = session.publish().unwrap();
		let first_identity = announced_identity(&first);

		let (second, _second_catalog) = session.publish().unwrap();
		assert_ne!(announced_identity(&second), first_identity.clone());
		first.broadcast().close();
		drop(first);
		assert!(
			second.is_announced(),
			"closing the finished generation keeps the new one"
		);
		crate::block_on(consumer.request("test", second.identity())).expect("the path serves the new generation");
		assert!(
			crate::block_on(consumer.request("test", first_identity)).is_err(),
			"and no longer the finished one"
		);
		session.stop();
	}

	fn is_closed(monitor: &Monitor) -> bool {
		matches!(monitor.state().phase, Phase::Closed { .. })
	}

	// A dial still running once the element reached NULL would outlive the state change an application
	// waits on before it exits.
	#[test]
	fn stop_returns_after_the_reconnect_loop_ends() {
		let (session, connection) = started();
		session.stop();
		assert!(is_closed(&connection));
	}

	// A notify or bus sync handler can stop the element from a runtime worker. With the loop parked, its
	// cancellation lands in that worker's own LIFO slot, which no other worker can steal, so blocking the
	// worker outright would never let it run.
	#[test]
	fn stop_from_a_runtime_worker_does_not_deadlock() {
		let (session, connection) = started();
		let metrics = RUNTIME.metrics();
		// An odd count means that worker is parked.
		while metrics.global_queue_depth() > 0
			|| (0..metrics.num_workers()).any(|worker| metrics.worker_park_unpark_count(worker).is_multiple_of(2))
		{
			std::thread::yield_now();
		}
		RUNTIME.block_on(RUNTIME.spawn(async move { session.stop() })).unwrap();
		assert!(is_closed(&connection));
	}

	// An application driving its own executor can reach NULL from inside it, and executors refuse to nest.
	#[test]
	fn stop_inside_another_executor() {
		let (session, connection) = started();
		futures::executor::block_on(async move { session.stop() });
		assert!(is_closed(&connection));
	}

	// The losing order of a stop: the status task polls only after the loop it follows has ended.
	#[test]
	fn a_local_stop_is_not_a_session_failure() {
		let (session, monitor) = started();
		let status = session.status().clone();
		let watched = Watched::new(&session.connection);
		session
			.connection
			.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		crate::block_on(crate::connection::closed(&monitor));
		crate::block_on(forward_registered(
			watched,
			moq_tokio::origin::spawn(),
			status.clone(),
			glib::WeakRef::new(),
		));
		assert!(!session.failed(), "the stopped session is not failed");
		assert_ne!(status.status(), ConnectionStatus::Failed);
		session.stop();
	}

	#[tokio::test]
	async fn a_terminal_result_waits_until_the_session_is_registered() {
		let gate = Arc::new(tokio::sync::Notify::new());
		let registration = SessionRegistration { gate: gate.clone() };
		let completion = CompletionState::new();
		let task_completion = completion.clone();
		let (entered, reached) = tokio::sync::oneshot::channel();

		let task = tokio::spawn(async move {
			entered.send(()).unwrap();
			wait_for_registration(gate).await;
			task_completion.fail();
		});
		reached.await.unwrap();
		assert_eq!(completion.get(), Completion::Open, "the terminal result stayed parked");

		registration.mark_registered();
		task.await.unwrap();
		assert_eq!(completion.get(), Completion::Failed, "registration released it");
	}
}
