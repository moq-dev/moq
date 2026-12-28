//! Graceful shutdown coordination: the first shutdown signal fires a broadcast
//! that drains sessions with a GOAWAY. An embedder can supply a separate
//! [final drain](crate::Builder::with_cluster_shutdown) for cluster links.
//!
//! Each drain has one deadline, fixed when it starts. A session accepted after
//! that (a cached DNS resolve, a pool alias) is sent a GOAWAY at once, carrying
//! only the time left, so no session outlives the window the relay promised.
//!
//! The drain ends as soon as every session has left. Accepted transports hold it
//! through handshake and authentication, then through the established session,
//! or until the shared deadline. The deadline cuts what is still pending and
//! closes every established session left, then waits for those to finish their
//! cleanup: the lease's `end`, reported to the decider.
//!
//! A public HTTP request holds the drain too, until its response body ends or the
//! deadline passes, so the relay's final stats count what it read. A connection
//! idle between requests holds nothing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use kio::clock::Instant;
use moq_net::stats::Tier;
use tokio::sync::watch;

use crate::auth::{Lease, LiveTier};
use crate::connection::Session;

/// Fires a shutdown broadcast. Held by `Relay::run` for the OS
/// signal path; an embedder clones one to stop the relay from its own task.
#[derive(Clone)]
pub struct Trigger {
	tx: watch::Sender<Option<Window>>,
	drain_timeout: Duration,
	admission: moq_tokio::server::Admission,
	/// Only the external trigger of a two-phase relay waits for a second drain.
	pub(crate) cluster: Option<Observer>,
}

impl Trigger {
	/// Start the drain: every [`Observer`] handle's [`started`](Observer::started)
	/// resolves and sessions begin sending GOAWAY. By default later arrivals
	/// get a GOAWAY too. With a [separate peer drain](crate::Builder::with_cluster_shutdown)
	/// the external trigger refuses new transports immediately.
	/// Calling it again keeps the first deadline.
	pub fn start(&self) {
		let now = Instant::now();
		let deadline = now.saturating_add(self.drain_timeout);
		// Refuse new transports before anyone observes the external cutoff.
		if self.cluster.is_some() {
			self.admission.stop();
		}
		let first = self.tx.send_if_modified(|started| {
			let first = started.is_none();
			if first {
				*started = Some(Window { started: now, deadline });
			}
			first
		});
		// Admission records its own completion, even if nobody polls `drained`.
		if first && self.cluster.is_none() {
			self.admission.drain();
		}
	}
}

/// On Unix, catch SIGINT and SIGTERM from construction on. On Windows, catch
/// Ctrl-C, Ctrl-Break, console close and system shutdown when a console handler
/// is available. Ctrl-C and Ctrl-Break allow the full configured drain. After
/// close or shutdown, [Windows] can end the process in about five seconds,
/// cutting short the default ten-second drain and any pending end reports.
///
/// [Windows]: https://learn.microsoft.com/windows/console/handlerroutine
///
/// Building one replaces the default action, which kills the process, for the
/// rest of its life: tokio never uninstalls a handler, even once this drops. So
/// build it once nothing that can fail is left before serving, or a caller that
/// recovers from that failure is left ignoring its signals.
pub struct Signals {
	#[cfg(unix)]
	interrupt: tokio::signal::unix::Signal,
	#[cfg(unix)]
	terminate: tokio::signal::unix::Signal,
	#[cfg(windows)]
	console: Option<Console>,
	/// A signal [`pending`](Self::pending) took, still owed to [`recv`](Self::recv).
	queued: bool,
}

// Tokio installs one process-wide SetConsoleCtrlHandler for all four events.
// Without a console it can fail, leaving shutdown to the embedder's trigger.
#[cfg(windows)]
struct Console {
	ctrl_c: tokio::signal::windows::CtrlC,
	ctrl_break: tokio::signal::windows::CtrlBreak,
	close: tokio::signal::windows::CtrlClose,
	shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl Console {
	fn new() -> std::io::Result<Self> {
		use tokio::signal::windows;
		Ok(Self {
			ctrl_c: windows::ctrl_c()?,
			ctrl_break: windows::ctrl_break()?,
			close: windows::ctrl_close()?,
			shutdown: windows::ctrl_shutdown()?,
		})
	}
}

impl Signals {
	/// Install the handlers.
	pub fn new() -> anyhow::Result<Self> {
		#[cfg(unix)]
		{
			use anyhow::Context;
			use tokio::signal::unix::{SignalKind, signal};
			Ok(Self {
				interrupt: signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?,
				terminate: signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?,
				queued: false,
			})
		}
		#[cfg(windows)]
		{
			let console = Console::new()
				.inspect_err(|err| tracing::warn!(%err, "Windows console shutdown signals unavailable"))
				.ok();
			Ok(Self { console, queued: false })
		}
	}

	/// Whether a signal has arrived that [`recv`](Self::recv) has not returned
	/// yet, without waiting. One the runtime has not processed yet reads as none.
	pub fn pending(&mut self) -> bool {
		use futures_util::FutureExt;
		if !self.queued {
			self.queued = self.next().now_or_never().is_some();
		}
		self.queued
	}

	/// Resolve on the next signal, including one caught before this was polled.
	pub async fn recv(&mut self) {
		if !std::mem::take(&mut self.queued) {
			self.next().await;
		}
	}

	/// Cancel safe: a signal is only taken when this resolves.
	async fn next(&mut self) {
		#[cfg(unix)]
		tokio::select! {
			_ = self.interrupt.recv() => {}
			_ = self.terminate.recv() => {}
		}
		#[cfg(windows)]
		{
			let Some(console) = &mut self.console else {
				return std::future::pending().await;
			};
			tokio::select! {
				_ = console.ctrl_c.recv() => {}
				_ = console.ctrl_break.recv() => {}
				_ = console.close.recv() => {}
				_ = console.shutdown.recv() => {}
			}
		}
	}
}

/// The sessions a drain is waiting on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tally {
	/// Served sessions, and dialed cluster links, whose closure has not yet been observed.
	pub open: usize,
	/// Closed sessions still reporting their end.
	pub ending: usize,
}

/// How the drain ended, including sessions cut by its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Drained {
	/// Sessions still open at the deadline that were force-closed, including both
	/// accepted and dialed cluster links.
	pub forced: usize,
	/// Dialed and accepted cluster links included in [`Self::forced`]. Subtract these to count forced clients.
	pub forced_links: usize,
	/// Sessions closed strictly before the deadline and still reporting their end at it.
	pub ending: usize,
	/// Time from the trigger until admission ended, every counted session left, and the
	/// HTTP responses in flight ended or reached the deadline.
	pub elapsed: Duration,
}

#[derive(Clone, Copy, Debug, Default)]
struct State {
	tally: Tally,
	/// Sessions sent a GOAWAY that have not left yet.
	draining: usize,
	/// Sessions still open when their drain deadline passed, and so closed by it.
	forced: usize,
	forced_links: usize,
	/// Sessions already closed before the deadline but still reporting at it.
	ending: usize,
	/// Dialed cluster links in `tally.open`, so the rest are accepted sessions.
	links: usize,
	/// Public HTTP requests whose response has not ended.
	http: usize,
	/// The most recent counted session finished reporting, or HTTP response ended.
	last_left: Option<Instant>,
	/// Set by the first observer to see the drain end. HTTP requests keep coming after
	/// that, and must not change what a later observer reads.
	drained: Option<Drained>,
}

#[derive(Clone, Copy)]
struct Window {
	started: Instant,
	deadline: Instant,
}

/// A per-connection handle observing the relay-wide shutdown broadcast.
///
/// Cheap to clone; each accepted session waits on [`started`](Self::started)
/// and drains itself via [`drain_session`](Self::drain_session) when it fires.
#[derive(Clone)]
pub struct Observer {
	pub(crate) admission: moq_tokio::server::Admission,
	rx: watch::Receiver<Option<Window>>,
	state: watch::Sender<State>,
	changes: watch::Receiver<State>,
	seen: Tally,
	/// Only on the relay's peer observer. Links carry external publishers too.
	external: Option<Arc<Observer>>,
	/// Accepted sessions in [`State::forced`], by grant tier. Beside `State`, which stays `Copy`.
	forced_by_tier: Arc<Mutex<HashMap<Tier, usize>>>,
	/// How long a drained session may keep running before it is force-closed.
	pub drain_timeout: Duration,
}

impl std::fmt::Debug for Observer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Observer")
			.field("drain_timeout", &self.drain_timeout)
			.field("deadline", &self.deadline())
			.finish_non_exhaustive()
	}
}

impl Observer {
	/// Create the trigger and its observer half.
	pub fn new(drain_timeout: Duration) -> (Trigger, Self) {
		let (tx, rx) = watch::channel(None);
		let observer = Self::from(rx, drain_timeout);
		let trigger = Trigger {
			tx,
			drain_timeout,
			admission: observer.admission.clone(),
			cluster: None,
		};
		(trigger, observer)
	}

	/// A handle that never fires, for callers without shutdown coordination
	/// (tests, embedders that manage their own lifecycle).
	pub fn disabled() -> Self {
		let (tx, rx) = watch::channel(None);
		// Leak-free: dropping the sender doesn't resolve `started` (it waits for
		// a deadline, not for channel closure).
		drop(tx);
		Self::from(rx, crate::DEFAULT_DRAIN_TIMEOUT)
	}

	fn from(rx: watch::Receiver<Option<Window>>, drain_timeout: Duration) -> Self {
		let (state, changes) = watch::channel(State::default());
		Self {
			rx,
			state,
			changes,
			seen: Tally::default(),
			external: None,
			forced_by_tier: Default::default(),
			admission: Default::default(),
			drain_timeout,
		}
	}

	/// Resolve once the shutdown broadcast fires, at once if it already has.
	/// Never resolves for [`disabled`](Self::disabled) handles.
	pub async fn started(&mut self) {
		// wait_for returns Err once the sender is dropped without firing; park
		// forever in that case (a dropped trigger means no shutdown, not shutdown).
		if self.rx.wait_for(Option::is_some).await.is_err() {
			std::future::pending::<()>().await;
		}
	}

	/// Run `work` until the drain deadline, or `None` if the deadline passes first.
	/// The deadline wins a tie: work that finishes late, polled late, is still late.
	pub async fn until_deadline<T>(&self, work: impl Future<Output = T>) -> Option<T> {
		tokio::select! {
			biased;
			() = self.expired() => None,
			res = work => Some(res),
		}
	}

	/// Await an admission decision, refusing it as unavailable at the drain
	/// deadline so no pending decision outlives the relay.
	pub(crate) async fn admit<T, E: From<crate::auth::Error>>(
		&self,
		decision: impl Future<Output = Result<T, E>>,
	) -> Result<T, E> {
		self.until_deadline(decision).await.unwrap_or_else(|| {
			Err(crate::auth::Error::Unavailable("the admission was still pending at the drain deadline".into()).into())
		})
	}

	/// Resolve at the drain deadline, once the drain has started. Never resolves
	/// for [`disabled`](Self::disabled) handles.
	pub(crate) async fn expired(&self) {
		let mut rx = self.rx.clone();
		let deadline = match rx.wait_for(Option::is_some).await {
			Ok(window) => window.map(|window| window.deadline),
			Err(_) => None,
		};
		match deadline {
			Some(deadline) => kio::clock::sleep_until(deadline).await,
			None => std::future::pending().await,
		}
	}

	/// The admission tracker the drain waits on; give it to your own listener's `Config::admission`.
	pub fn admission(&self) -> &moq_tokio::server::Admission {
		&self.admission
	}

	/// When the drain window ends, if [`Trigger::start`] has fired.
	pub(crate) fn deadline(&self) -> Option<Instant> {
		self.rx.borrow().map(|window| window.deadline)
	}

	/// Whether the drain window has ended.
	fn is_expired(&self) -> bool {
		self.deadline().is_some_and(|deadline| Instant::now() >= deadline)
	}

	/// Whether this drain has started, or on a relay with a
	/// [separate peer drain](crate::Builder::with_cluster_shutdown), the external one.
	#[cfg(feature = "web")]
	pub(crate) fn is_draining(&self) -> bool {
		self.deadline().is_some() || self.clients().deadline().is_some()
	}

	/// Count a session until the returned guard drops, so the drain waits for it to
	/// leave and report its end. Hand the guard to [`supervise`](crate::supervise).
	///
	/// Take it before the session's SETUP reply, while the connection's admission
	/// still holds the drain open: the transport driver may release that admission
	/// once the reply is out, and a drain that empties in between would not wait for
	/// the session. Bound the reply with [`until_deadline`](Self::until_deadline)
	/// too, or a peer stalling it holds the drain past its deadline.
	///
	/// One served after the deadline is closed at once and not counted: arrivals
	/// a listener still lets through must not hold a drain that is past it.
	///
	/// A cluster link the relay dials is counted the same way, from before its first dial,
	/// but as a link, which the drain closes once the accepted sessions have left. Count
	/// a link the embedder dials with [`Cluster::peer_link`](crate::cluster::Cluster::peer_link)
	/// instead: counted here, the drain would wait for it to leave, which a neighbour never does.
	pub fn serve(&self) -> Serving {
		self.serve_as(Role::Client)
	}

	/// Count a cluster link this relay dials, as [`serve`](Self::serve) does a session.
	pub(crate) fn serve_link(&self) -> Serving {
		self.serve_as(Role::DialedLink)
	}

	fn serve_as(&self, role: Role) -> Serving {
		let counted = !self.is_expired();
		if counted {
			self.state.send_modify(|state| {
				state.tally.open += 1;
				state.links += usize::from(role == Role::DialedLink);
			});
		}
		Serving {
			_active: self.admission.enter(),
			count: match counted {
				true => Count::Open,
				false => Count::Uncounted,
			},
			role,
			tier: None,
			shutdown: self.clone(),
		}
	}

	/// Count a public HTTP request until the returned guard drops, so the drain waits for
	/// its response, though never past the deadline: nothing closes one still running then.
	#[cfg(feature = "web")]
	pub(crate) fn serve_http(&self) -> ServingHttp {
		// Waiters only ask whether any is in flight.
		self.state.send_if_modified(|state| {
			state.http += 1;
			state.http == 1
		});
		ServingHttp(self.clone())
	}

	pub(crate) fn with_external(mut self, external: &Self) -> Self {
		self.external = Some(Arc::new(external.clone()));
		self
	}

	pub(crate) fn clients(&self) -> &Self {
		self.external.as_deref().unwrap_or(self)
	}

	/// Whether an accepted session is open, or an HTTP response is in flight before the
	/// deadline.
	fn is_serving(&self) -> bool {
		let state = *self.state.borrow();
		state.tally.open > state.links || (state.http > 0 && !self.is_expired())
	}

	/// Wait until accepted sessions and HTTP responses are (`open`) or are not in flight.
	///
	/// During overlapping drains, a dialed link still carries the publishers
	/// accepted under either observer. Watch both until the last one leaves.
	async fn wait_accepted(&self, open: bool) {
		let clients = self.clients();
		let mut peer_changes = self.state.subscribe();
		let mut client_changes = clients.state.subscribe();
		loop {
			peer_changes.borrow_and_update();
			client_changes.borrow_and_update();
			if (self.is_serving() || clients.is_serving()) == open {
				return;
			}
			tokio::select! {
				_ = peer_changes.changed() => {}
				_ = client_changes.changed() => {}
				// A deadline stops the HTTP responses under it from counting.
				() = self.expired(), if !self.is_expired() => {}
				() = clients.expired(), if !clients.is_expired() => {}
			}
		}
	}

	/// Resolve the first time this drain has started with no accepted session or HTTP
	/// response left, on the external drain either. Never resolves for
	/// [`disabled`](Self::disabled) handles.
	pub(crate) async fn accepted_left(mut self) {
		self.started().await;
		self.wait_accepted(false).await;
	}

	/// The sessions counted so far.
	pub fn tally(&self) -> Tally {
		self.state.borrow().tally
	}

	/// Resolve with the next changed tally since this observer last observed a change.
	/// Changes may coalesce; cloning an observer gives it an independent observation point.
	pub async fn changed(&mut self) -> Tally {
		self.seen = self
			.changes
			.wait_for(|state| state.tally != self.seen)
			.await
			.expect("sender held")
			.tally;
		self.seen
	}

	#[cfg(all(feature = "web", feature = "metrics"))]
	pub(crate) fn draining_count(&self) -> usize {
		let draining = self.state.borrow().draining;
		draining
			+ self
				.external
				.as_ref()
				.map_or(0, |external| external.state.borrow().draining)
	}

	/// The accepted sessions the external drain of a two-phase relay force-closed, by grant
	/// tier; `None` without a [separate peer drain](crate::Builder::with_cluster_shutdown).
	#[cfg(all(feature = "web", feature = "metrics"))]
	pub(crate) fn external_forced(&self) -> Option<HashMap<Tier, usize>> {
		self.external.as_ref().map(|external| external.forced_by_tier())
	}

	/// Resolve once the drain is over and return the final [`Drained`] tally:
	/// every admitted connection has left, refusing any that arrives after that,
	/// or the deadline passed and every established session it closed has
	/// reported its end. A public HTTP response in flight holds it too, until the deadline.
	///
	/// Pure observation with no logging side effects; [`Relay::run`](crate::Relay::run)
	/// logs the drain outcome once. Multiple observers may await this and receive
	/// identical tallies.
	///
	/// Pending handshakes and admissions are cut at the deadline rather than waited
	/// for, so they never hold this past it. Waits for [`Trigger::start`] first, and
	/// never resolves for a [`disabled`](Self::disabled) handle.
	pub async fn drained(&self) -> Drained {
		self.clone().started().await;
		let window = self.rx.borrow().expect("started");
		let wait_ended = tokio::select! {
			biased;
			closed = self.admission.close() => closed.min(window.deadline),
			() = self.expired() => window.deadline,
		};
		// Either way, wait for the counted sessions: past the deadline they are still
		// reporting their end, and before it one served without an admission still
		// holds the drain. Sessions served after the deadline are not counted, so
		// this only falls. HTTP responses hold it only until then.
		let mut changes = self.state.subscribe();
		let left = |state: &State| state.drained.is_some() || state.tally == Tally::default();
		// The sender lives in `self`, so neither wait can close.
		tokio::select! {
			biased;
			_ = changes.wait_for(|state| state.drained.is_some() || (left(state) && state.http == 0)) => {}
			() = self.expired() => {}
		}
		let state = *changes.wait_for(left).await.expect("sender held");

		let mut ended = wait_ended.max(state.last_left.unwrap_or(window.started));
		if state.http > 0 {
			ended = ended.max(window.deadline);
		}
		let mut drained = Drained {
			forced: state.forced,
			forced_links: state.forced_links,
			ending: state.ending,
			elapsed: ended.saturating_duration_since(window.started),
		};
		self.state.send_if_modified(|state| {
			let first = state.drained.is_none();
			drained = *state.drained.get_or_insert(drained);
			first
		});
		drained
	}

	/// How many accepted sessions the drain deadline force-closed, by the grant tier each held
	/// when it was cut, so a re-check that moved a session's tier counts under the new one.
	///
	/// Final once [`drained`](Self::drained) resolves, when it adds up to [`Drained::forced`]
	/// less the cluster links this relay dialed, which hold no grant. Accepted links are
	/// included. A session with no known grant, as one drained by
	/// [`drain_session`](Self::drain_session), counts under the default tier. A tier with no
	/// forced session is absent.
	pub fn forced_by_tier(&self) -> HashMap<Tier, usize> {
		self.forced_by_tier
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone()
	}

	/// Count a session of `tier` as draining until the returned guard drops, and as
	/// forced if it is still open at `deadline`.
	#[cfg(test)]
	pub(crate) fn test_draining(&self, deadline: Instant, tier: Tier) -> impl Drop + use<> {
		self.draining(deadline, Role::Client, Some(&LiveTier::new(tier)))
	}

	/// Count a session as draining until the returned guard drops, and as forced
	/// if it is still open at `deadline`, under the `tier` it holds by then.
	fn draining(&self, deadline: Instant, role: Role, tier: Option<&LiveTier>) -> Draining {
		self.state.send_modify(|state| state.draining += 1);
		Draining {
			state: self.state.clone(),
			forced_by_tier: self.forced_by_tier.clone(),
			role,
			tier: tier.cloned(),
			deadline,
		}
	}

	/// Drain `session` with an empty-URI GOAWAY ("reconnect to me"), waiting for
	/// the peer to leave.
	///
	/// This force-closes with [`moq_net::SessionError::GoawayTimeout`] at the drain's
	/// deadline: [`drain_timeout`](Self::drain_timeout) after the trigger fired, or
	/// after this call if it has not. It does not rely on the driver's own GOAWAY
	/// timer, which starts only once the message is on the wire, so a peer that
	/// stalls that write is still closed on time. A peer too old for GOAWAY
	/// (moq-lite-03 and earlier) keeps being served until then and is closed the same
	/// way; it simply never learns why, which beats cutting it off with no warning
	/// and no grace.
	///
	/// With no time left (a zero [`drain_timeout`](Self::drain_timeout), or a
	/// session accepted after the deadline) the GOAWAY's zero timeout closes the
	/// session at once with `GoawayTimeout`, likely before the GOAWAY is written.
	pub async fn drain_session(&self, session: &moq_net::Session) {
		self.drain(&session.clone().into(), Counted::Now, Role::Client, None)
			.await;
	}

	async fn drain(&self, session: &Session, counted: Counted, role: Role, tier: Option<&LiveTier>) {
		let now = Instant::now();
		let shutdown = self.deadline();
		let mut deadline = shutdown.unwrap_or(now.saturating_add(self.clients().drain_timeout));
		let remaining = deadline.saturating_duration_since(now);
		// Dropped when this returns or is cancelled (a WebSocket driver ending
		// first), so the count holds whichever way the session goes.
		let mut draining = match counted {
			Counted::Now => Some(self.draining(deadline, role, tier)),
			Counted::OnceStarted if shutdown.is_some() => Some(self.draining(deadline, role, tier)),
			Counted::OnceStarted | Counted::Never => None,
		};
		let mut started = self.clone();

		// "Reconnect to me": the relay is restarting, not moving. An empty URI is
		// legal from either side and this runs once per session, so neither error
		// is reachable; the deadline closes the session regardless.
		if let Err(err) = session.goaway(moq_net::goaway::Goaway::new().with_timeout(Some(remaining))) {
			tracing::warn!(%err, "failed to drain session");
		}

		let mut aborted = false;
		loop {
			tokio::select! {
				biased;
				_ = session.closed() => return,
				() = kio::clock::sleep_until(deadline), if !aborted => {
					kio::sim_sometimes!("a drain closes a peer that never left");
					tracing::debug!("peer did not leave before the drain deadline; closing");
					session.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
					aborted = true;
				}
				// A final drain may give peers less time than a lease reconnect.
				() = started.started(), if draining.is_none() && matches!(counted, Counted::OnceStarted) => {
					deadline = deadline.min(started.deadline().expect("started"));
					draining = Some(self.draining(deadline, role, tier));
				}
			}
		}
	}

	/// Drain a cluster link this relay dialed as [`drain`](Self::drain) does an
	/// accepted session: it stops redialing and sends a GOAWAY. A neighbour never
	/// leaves such a link, so it closes once every accepted session has left and
	/// nothing reads through it, or at the deadline. Until then it keeps announcing
	/// the broadcasts of publishers still moving off this relay, so a neighbour whose
	/// only route is this link never sees them withdrawn mid-handover. The GOAWAY
	/// meanwhile moves the neighbour's readers to other routes.
	///
	/// `link` may still be on its first dial: the drain's stop decides atomically, so a
	/// session published before it is drained, and a dial still running just stops.
	async fn drain_link(&self, link: moq_tokio::Connecting, counted: bool) {
		let now = Instant::now();
		let deadline = self.deadline().unwrap_or(now.saturating_add(self.drain_timeout));
		let _draining = counted.then(|| self.draining(deadline, Role::DialedLink, None));
		let holder = link.clone();
		let mut hold = Some(link.hold());
		let drain = link.drain(deadline.saturating_duration_since(now));
		tokio::pin!(drain);
		// An accepted session counted after the last one left holds the link again, until it
		// leaves too. One counted once the drain has closed the link is left to its own GOAWAY.
		// Polled before the drain, as `drain_dialed` does, so a session counted in the same
		// wakeup the link goes idle holds it rather than racing its close.
		let res = loop {
			tokio::select! {
				biased;
				() = self.wait_accepted(true), if hold.is_none() => hold = Some(holder.hold()),
				res = &mut drain => break res,
				() = self.wait_accepted(false), if hold.is_some() => hold = None,
			}
		};
		if let Err(err) = res {
			tracing::debug!(%err, "dialed link did not leave before the drain deadline");
		}
	}

	/// Drain the live session of a cluster link an embedder dialed, as
	/// [`drain_link`](Self::drain_link) does one the relay dialed: a GOAWAY, then a
	/// close once every accepted session has left and the session carries nothing,
	/// or an abort at the deadline.
	async fn drain_dialed(&self, session: &Session, deadline: Instant) {
		let now = Instant::now();

		// A client never names a redirect and this runs once per session, so neither error
		// is reachable; the deadline closes the session regardless.
		let goaway = moq_net::goaway::Goaway::new().with_timeout(Some(deadline.saturating_duration_since(now)));
		if let Err(err) = session.goaway(goaway) {
			tracing::warn!(%err, "failed to drain dialed link");
		}
		self.close_idle(session, deadline).await;
	}

	/// Close a link's `session` once every accepted session has left and it carries
	/// nothing, or abort it at `deadline`.
	async fn close_idle(&self, session: &Session, deadline: Instant) {
		// An accepted session counted while the link is still read holds it again, so the
		// close starts only with none open. One counted once the close has started is left
		// to its own GOAWAY.
		let idle = async {
			loop {
				self.wait_accepted(false).await;
				tokio::select! {
					biased;
					() = self.wait_accepted(true) => {}
					() = kio::wait(|waiter| session.poll_idle(waiter)) => return,
				}
			}
		};
		let expired = kio::clock::sleep_until(deadline);
		tokio::pin!(expired);
		tokio::select! {
			biased;
			_ = session.closed() => return,
			() = &mut expired => {}
			() = idle => {
				tracing::debug!("drained dialed link carries nothing; closing");
				// A clean close withdraws the link's announcements first, bounded by the
				// same deadline.
				tokio::select! {
					biased;
					res = session.close() => {
						if let Err(err) = res {
							tracing::debug!(%err, "drained dialed link closed with an error");
						}
						return;
					}
					() = &mut expired => {}
				}
			}
		}
		tracing::debug!("dialed link did not leave before the drain deadline; closing");
		session.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
		session.closed().await;
	}
}

/// A session the drain waits on, from [`Observer::serve`].
#[must_use = "the drain stops waiting for the session once this drops"]
pub struct Serving {
	// `None` only once the drain closed admission, which the connection's own
	// admission prevents while it is held before the SETUP reply.
	_active: Option<moq_tokio::server::Admitted>,
	count: Count,
	role: Role,
	/// The tier of the session's grant, once [`admitted`](Self::admitted) names its lease.
	tier: Option<LiveTier>,
	pub(crate) shutdown: Observer,
}

/// A public HTTP request the drain waits on, from [`Observer::serve_http`].
#[must_use = "the drain stops waiting for the response once this drops"]
#[cfg(feature = "web")]
pub(crate) struct ServingHttp(Observer);

#[cfg(feature = "web")]
impl Drop for ServingHttp {
	fn drop(&mut self) {
		// The drain stopped waiting at its deadline.
		let left = self.0.deadline().map(|deadline| Instant::now().min(deadline));
		self.0.state.send_if_modified(|state| {
			state.http -= 1;
			state.last_left = state.last_left.max(left);
			state.http == 0
		});
	}
}

/// Only dialed links count in [`State::links`]. Accepted links keep them open
/// just like clients, but both directions count toward [`Drained::forced_links`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
	Client,
	AcceptedLink,
	DialedLink,
}

/// Where a [`Serving`] session is counted in the [`Tally`].
#[derive(Clone, Copy)]
enum Count {
	/// Served after the deadline, so not counted at all.
	Uncounted,
	/// Counted as open.
	Open,
	/// Closed at this instant, and counted as ending until it drops.
	Ending(Instant),
}

impl Serving {
	/// Count the session as what `lease` grants: a cluster link or a client, under its live tier.
	pub(crate) fn admitted(&mut self, lease: &Lease) {
		if lease.granted().link.is_some() {
			self.role = Role::AcceptedLink;
		}
		self.tier = Some(lease.tier.clone());
	}

	pub(crate) async fn drain(&self, session: &Session) {
		let counted = match self.count {
			Count::Uncounted => Counted::Never,
			Count::Open | Count::Ending(_) => Counted::Now,
		};
		self.shutdown
			.drain(session, counted, self.role, self.tier.as_ref())
			.await;
	}

	/// Move `session` to a fresh one as a shutdown drains it, with a GOAWAY back to
	/// this relay and the same deadline, while the relay keeps running: the shutdown's
	/// deadline once one started, else [`drain_timeout`](Observer::drain_timeout) from
	/// now. Counted as draining only while a shutdown is under way, so a reconnect
	/// timing out on its own is never a shutdown's forced close.
	pub(crate) async fn reconnect(&self, session: &Session) {
		let counted = match self.count {
			Count::Uncounted => Counted::Never,
			Count::Open | Count::Ending(_) => Counted::OnceStarted,
		};
		self.shutdown
			.drain(session, counted, self.role, self.tier.as_ref())
			.await;
	}

	/// Drain a cluster link this relay dialed; see [`Observer::drain_link`].
	pub(crate) async fn drain_link(&self, link: moq_tokio::Connecting) {
		let counted = !matches!(self.count, Count::Uncounted);
		self.shutdown.drain_link(link, counted).await;
	}

	/// When this drain ends, and its count as draining until the guard drops.
	fn start_drain(&self) -> (Instant, Option<Draining>) {
		let deadline = self
			.shutdown
			.deadline()
			.unwrap_or_else(|| Instant::now().saturating_add(self.shutdown.drain_timeout));
		let counted = matches!(self.count, Count::Open | Count::Ending(_));
		(
			deadline,
			counted.then(|| self.shutdown.draining(deadline, self.role, self.tier.as_ref())),
		)
	}

	/// Count the link once, even while a replacement is still handshaking
	/// and the predecessor carries all the readers.
	pub(crate) async fn drain_dialed(&self, live: Option<&Session>, predecessor: Option<(&Session, Instant)>) {
		use futures_util::future::OptionFuture;

		if live.is_none() && predecessor.is_none() {
			return;
		}
		let (deadline, _draining) = self.start_drain();
		tokio::join!(
			OptionFuture::from(live.map(|session| self.shutdown.drain_dialed(session, deadline))),
			OptionFuture::from(predecessor.map(|(old, until)| async move {
				// Only the last serving session needs to stay for accepted clients. Its handover
				// waits for a replacement that will not come, so only this drain bounds it.
				if live.is_none() {
					return self.shutdown.drain_dialed(old, deadline).await;
				}
				let until = deadline.min(until);
				tokio::select! {
					biased;
					_ = old.closed() => {}
					() = kio::clock::sleep_until(until) => {
						old.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
						old.closed().await;
					}
					_ = async {
						kio::wait(|waiter| old.poll_idle(waiter)).await;
						old.close().await
					} => {}
				}
			})),
		);
	}

	/// Drain the link to the relay serving beside this one across a handoff, as
	/// [`drain_dialed`](Self::drain_dialed) does a neighbour's, but with no GOAWAY: that
	/// would rank the other relay's routes as draining here too, level with those of the
	/// peers leaving, when this relay's readers are to move onto them.
	#[cfg(target_os = "linux")]
	pub(crate) async fn drain_beside(&self, session: &Session) {
		let (deadline, _draining) = self.start_drain();
		self.shutdown.close_idle(session, deadline).await;
	}

	/// The session closed: count it as ending until this drops. Only the first call counts.
	pub(crate) fn closed(&mut self) {
		if !matches!(self.count, Count::Open) {
			return;
		}
		self.count = Count::Ending(Instant::now());
		let role = self.role;
		self.shutdown.state.send_modify(|state| {
			state.tally.open -= 1;
			state.tally.ending += 1;
			state.links -= usize::from(role == Role::DialedLink);
		});
	}
}

impl Drop for Serving {
	fn drop(&mut self) {
		let closed = match self.count {
			Count::Uncounted => return,
			Count::Open => None,
			Count::Ending(closed) => Some(closed),
		};
		let now = Instant::now();
		let ending = closed
			.zip(self.shutdown.deadline())
			.is_some_and(|(closed, deadline)| closed < deadline && now >= deadline);
		self.shutdown.state.send_modify(|state| {
			match closed {
				Some(_) => state.tally.ending -= 1,
				None => {
					state.tally.open -= 1;
					state.links -= usize::from(self.role == Role::DialedLink);
				}
			}
			state.ending += usize::from(ending);
			state.last_left = Some(state.last_left.map_or(now, |last| last.max(now)));
		});
	}
}

/// When a drained session counts toward the shutdown's [`Drained`].
#[derive(Clone, Copy)]
enum Counted {
	/// From the GOAWAY: a shutdown's own drain.
	Now,
	/// Once a shutdown is under way: a reconnect drain.
	OnceStarted,
	/// Never: served after the shutdown's deadline.
	Never,
}

/// A session sent a GOAWAY; see [`Observer::draining`].
struct Draining {
	role: Role,
	/// The session's live grant tier, or `None` with no known grant.
	tier: Option<LiveTier>,
	state: watch::Sender<State>,
	forced_by_tier: Arc<Mutex<HashMap<Tier, usize>>>,
	/// When the session counts as forced.
	deadline: Instant,
}

impl Drop for Draining {
	fn drop(&mut self) {
		// The force-close fires at `deadline`, so every session it closes is
		// counted. A peer leaving in that sliver was still there at the deadline too.
		let forced = Instant::now() >= self.deadline;
		// Before the session leaves the tally, so the counts are final once the drain is over.
		if forced && self.role != Role::DialedLink {
			let tier = self.tier.as_ref().map(LiveTier::get).unwrap_or_default();
			let mut tiers = self.forced_by_tier.lock().unwrap_or_else(PoisonError::into_inner);
			*tiers.entry(tier).or_default() += 1;
		}
		self.state.send_modify(|state| {
			state.draining -= 1;
			if forced {
				state.forced += 1;
				state.forced_links += usize::from(self.role != Role::Client);
			}
		});
	}
}

/// Held by every test that raises a signal: it reaches each listener in the
/// process, and `cargo test` runs tests as threads of one.
#[cfg(all(test, unix))]
pub(crate) static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Raise `signal` at this process and wait until the runtime has processed it,
/// so every [`Signals`] built before this sees it.
#[cfg(all(test, unix))]
pub(crate) async fn raise(signal: libc::c_int) {
	let mut probe = Signals::new().unwrap();
	// SAFETY: raise has no memory-safety preconditions.
	assert_eq!(unsafe { libc::raise(signal) }, 0);
	probe.recv().await;
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod tier_tests;

#[cfg(test)]
mod tests {
	use super::*;

	/// Checking for a signal keeps it for `recv`, so a caller that only looks
	/// before READY still drains on it.
	#[cfg(unix)]
	#[tokio::test]
	async fn a_pending_signal_is_still_received() {
		use futures_util::FutureExt;
		let _signals = SIGNALS.lock().await;
		let mut signals = Signals::new().unwrap();
		assert!(!signals.pending());
		raise(libc::SIGTERM).await;
		assert!(signals.pending());
		assert!(signals.pending(), "checking twice took the signal");
		assert!(signals.recv().now_or_never().is_some(), "the checked signal was lost");
		assert!(!signals.pending(), "one signal was received twice");
	}

	#[tokio::test]
	async fn pending_admission_holds_drain() {
		use futures_util::FutureExt;
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let shutdown = relay.shutdown().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		let connecting = tokio::spawn(crate::task::boxed(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		}));
		let admission = admissions.next().await.unwrap();
		trigger.start();
		let waited = shutdown.drained().now_or_never().is_none();
		admission.refuse(crate::auth::Error::Refused(Default::default()));
		drop(connecting.await.unwrap());
		running.await.unwrap().unwrap();
		assert!(waited, "drain completed while auth admission is pending");
	}

	/// A WebSocket peer that upgrades and never sends SETUP ends at the drain
	/// deadline even with the SETUP timeout disabled, so its task does not
	/// outlive the relay.
	#[tokio::test]
	async fn withheld_websocket_setup_ends_at_the_deadline() {
		let window = Duration::from_secs(1);
		let mut config = crate::Config::default();
		config.listen.config.timeout = Some(moq_tokio::cli::Bound::NONE);
		config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.config.tls.generate = vec!["localhost".into()];
		config.web.ws = Some(true);
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.auth.public = vec![moq_auth::Prefix::all()];
		config.drain_timeout = Some((window).into());
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let addr = relay.web_addrs().http.unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let admission = relay.shutdown().admission.clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));

		// Upgraded, then silent: no MoQ SETUP ever follows.
		let (_session, driver) = qmux::ws::Client::new()
			.with_protocols(moq_net::ALPNS.iter().map(|&a| (a, &[] as &[qmux::Version])))
			.connect(&format!("ws://{addr}/room"))
			.await
			.unwrap();
		tokio::spawn(crate::task::boxed(driver));

		// Only timers decide what follows.
		tokio::time::pause();
		trigger.start();
		kio::clock::timeout(window + Duration::from_secs(1), admission.close())
			.await
			.expect("a withheld SETUP outlived the drain deadline");
		running.await.unwrap().unwrap();
	}

	/// An embedder's own listener shares the relay's admission tracking through
	/// [`Observer::admission`], so a connection it holds keeps the drain open.
	#[tokio::test(start_paused = true)]
	async fn embedder_admission_holds_drain() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		let active = relay.shutdown().admission().enter().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		trigger.start();
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert!(!running.is_finished(), "drain ended under an embedder's admission");
		drop(active);
		running.await.unwrap().unwrap();
	}

	/// A decision ready only once the deadline has passed is refused, however
	/// the executor orders the two.
	#[tokio::test(start_paused = true)]
	async fn a_decision_after_the_deadline_is_refused() {
		let window = Duration::from_secs(1);
		let (trigger, shutdown) = Observer::new(window);
		trigger.start();
		tokio::time::advance(window).await;
		for _ in 0..32 {
			let decided = shutdown.admit(async { Ok::<_, crate::auth::Error>(()) }).await;
			assert!(
				matches!(decided, Err(crate::auth::Error::Unavailable(_))),
				"admitted after the deadline"
			);
		}
	}

	/// An auth decision still pending at the drain deadline is abandoned then, so
	/// the connection task does not outlive the relay.
	#[tokio::test]
	async fn pending_admission_is_abandoned_at_the_deadline() {
		let window = Duration::from_secs(1);
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.drain_timeout = Some((window).into());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		let connecting = tokio::spawn(crate::task::boxed(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		}));
		let mut admission = admissions.next().await.unwrap();

		// Only timers decide what follows; the embedded admission's own timeout
		// is well past the drain window.
		tokio::time::pause();
		trigger.start();
		kio::clock::timeout(window + Duration::from_secs(1), admission.abandoned())
			.await
			.expect("the admission outlived the drain deadline");
		running.await.unwrap().unwrap();
		// The paused clock may carry the session past the healthy bar before the admission
		// ends, which establishes it; either way the refusal ends it.
		if let Ok(connection) = connecting.await.unwrap() {
			assert!(connection.closed().await.is_err(), "an abandoned admission is refused");
		}
	}

	#[tokio::test]
	async fn pending_admission_receives_goaway_after_drain_starts() {
		let mut config = crate::Config::default();
		config.listen.config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(crate::task::boxed(relay.run()));
		let connecting = tokio::spawn(crate::task::boxed(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		}));
		let admission = admissions.next().await.unwrap();
		trigger.start();
		let all = moq_auth::Prefix::all;
		let (_lease, consumer) = moq_auth::lease::Producer::new(moq_auth::Grant::new(all(), all()));
		admission.grant(consumer);
		// The relay accepts the session and drains it at once, so the one-shot loop may already
		// be over: only a GOAWAY ends it cleanly, where a refusal or a close is an error.
		let connection = connecting.await.unwrap().unwrap();
		connection.closed().await.unwrap();
		running.await.unwrap().unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn drained_waits_for_every_session() {
		use futures_util::FutureExt;
		let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
		let mut changes = shutdown.clone();
		let first = shutdown.serve();
		let second = shutdown.serve();
		assert_eq!(changes.changed().await, Tally { open: 2, ending: 0 });
		trigger.start();

		let drained = tokio::spawn(crate::task::boxed({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		}));
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(first);
		tokio::task::yield_now().await;
		assert!(!drained.is_finished(), "drained with a session still open");
		assert_eq!(changes.changed().await, Tally { open: 1, ending: 0 });

		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(second);
		let summary = drained.await.expect("drained task");
		assert_eq!(
			summary,
			Drained {
				forced: 0,
				forced_links: 0,
				ending: 0,
				elapsed: Duration::from_secs(2)
			}
		);
		assert_eq!(shutdown.tally(), Tally::default());
		assert_eq!(changes.changed().await, Tally::default());
		assert!(changes.changed().now_or_never().is_none());

		// The first caller too can arrive late: admission and session completion
		// must be recorded independently of any `drained` future.
		let (trigger, mut shutdown) = Observer::new(Duration::from_secs(10));
		let serving = shutdown.serve();
		trigger.start();
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(serving);
		tokio::task::yield_now().await;
		kio::clock::sleep(Duration::from_secs(100)).await;
		// An observer's timeout is only a fallback for standalone session drains.
		shutdown.drain_timeout = Duration::ZERO;
		let summary = shutdown.drained().await;
		assert_eq!(
			summary,
			Drained {
				forced: 0,
				forced_links: 0,
				ending: 0,
				elapsed: Duration::from_secs(1)
			}
		);
		assert_eq!(shutdown.drained().await, summary);

		std::thread::spawn(|| {
			let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
			let serving = shutdown.serve();
			trigger.start();
			drop(serving);
			let summary = pollster::block_on(shutdown.drained());
			assert_eq!(summary.forced, 0);
			assert_eq!(summary.ending, 0);
		})
		.join()
		.unwrap();
	}

	/// A session reported closed twice is counted as ending once, and leaves the tally
	/// empty when it drops.
	#[tokio::test(start_paused = true)]
	async fn a_session_closed_twice_ends_once() {
		let (_trigger, shutdown) = Observer::new(Duration::from_secs(10));
		let mut serving = shutdown.serve();
		serving.closed();
		serving.closed();
		assert_eq!(shutdown.tally(), Tally { open: 0, ending: 1 });
		drop(serving);
		assert_eq!(shutdown.tally(), Tally::default());
	}

	/// A drain whose admissions emptied before the deadline still waits for a session
	/// counted without one, rather than racing its cleanup.
	#[tokio::test(start_paused = true)]
	async fn an_emptied_drain_still_waits_for_counted_sessions() {
		let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
		trigger.start();
		shutdown.admission.close().await;
		let serving = shutdown.serve();
		let drained = tokio::spawn(crate::task::boxed({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		}));
		tokio::task::yield_now().await;
		assert!(!drained.is_finished(), "drained under a counted session");

		drop(serving);
		drained.await.expect("drained task");
	}

	/// Past the deadline the drain waits for each established session to finish its
	/// cleanup, but not for one served after it, so arrivals cannot keep it open.
	#[tokio::test(start_paused = true)]
	async fn the_deadline_waits_only_for_sessions_served_before_it() {
		let window = Duration::from_secs(10);
		let (trigger, shutdown) = Observer::new(window);
		let mut established = shutdown.serve();
		let draining = shutdown.test_draining(kio::clock::now().saturating_add(window), Tier::default());
		trigger.start();
		kio::clock::sleep(window / 2).await;
		established.closed();
		drop(draining);
		let drained = tokio::spawn(crate::task::boxed({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		}));

		kio::clock::sleep(window / 2).await;
		let mut late = shutdown.serve();
		assert_eq!(shutdown.tally(), Tally { open: 0, ending: 1 });
		late.closed();
		assert_eq!(shutdown.tally(), Tally { open: 0, ending: 1 });
		tokio::task::yield_now().await;
		assert!(!drained.is_finished(), "drained under a session still cleaning up");

		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(established);
		let summary = kio::clock::timeout(Duration::from_secs(1), drained)
			.await
			.expect("a session served after the deadline held the drain")
			.unwrap();
		assert_eq!(
			summary,
			Drained {
				forced: 0,
				forced_links: 0,
				ending: 1,
				elapsed: window + Duration::from_secs(1)
			}
		);
		kio::clock::sleep(Duration::from_secs(10)).await;
		drop(late);
		assert_eq!(shutdown.tally(), Tally::default());
		assert_eq!(shutdown.drained().await, summary);
	}

	/// A dialed link holds on for an accepted session counted while a peer still reads
	/// through it, and closes once that session leaves too, well before the deadline.
	#[tokio::test(start_paused = true)]
	async fn a_dialed_link_waits_for_a_session_counted_while_it_is_read() {
		const DRAIN: Duration = Duration::from_secs(600);
		let (trigger, shutdown) = Observer::new(DRAIN);
		let (stop, external) = Observer::new(DRAIN);
		let shutdown = shutdown.with_external(&external);

		// The dialed side publishes `b`; its peer reads `b/t` through the link.
		let published = moq_tokio::origin::spawn();
		let route = published.route("b", moq_net::origin::RouteOptions::default()).unwrap();
		let _track = route
			.broadcast()
			.create_track("t", moq_net::track::Info::default())
			.unwrap();
		let peer = moq_tokio::origin::spawn();
		let version: moq_net::Version = moq_net::ALPNS[0].parse().unwrap();
		let mut config = moq_net::transport::memory::Config::default();
		config.protocol = Some(version.alpn().to_string());
		let (client_link, server_link) = moq_net::transport::memory::pair(config);
		let peer_side = tokio::spawn({
			let peer = peer.clone();
			async move {
				let handshake = moq_net::Server::new()
					.with_versions(version.into())
					.handshake(moq_net::clock::Instant::now(), server_link)
					.await
					.unwrap();
				let (_session, driver) = handshake.with_subscriber(peer).ok().await.unwrap();
				let _ = moq_net::clock::run(driver).await;
			}
		});
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_publisher(published.consume())
			.connect(moq_net::clock::Instant::now(), client_link)
			.await
			.unwrap();
		let dialed_side = tokio::spawn(moq_net::clock::run(driver));
		let broadcast = peer
			.consume()
			.follow("b", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.expect("announced");
		let reader = broadcast.track("t").unwrap().subscribe(None).await.unwrap();

		let link = shutdown.serve_link();
		trigger.start();
		let draining = tokio::spawn(async move { link.drain_dialed(Some(&session.into()), None).await });
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!draining.is_finished(), "closed the link under a reader");

		// Counted while the link is read, after every earlier accepted session left.
		let accepted = shutdown.serve();
		let publisher = external.serve();
		stop.start();
		drop(reader);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!draining.is_finished(), "closed the link under an accepted session");

		drop(accepted);
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!draining.is_finished(), "closed the link under an external publisher");
		drop(publisher);
		kio::clock::timeout(Duration::from_secs(1), draining)
			.await
			.expect("the link outlived every accepted session")
			.unwrap();
		peer_side.abort();
		dialed_side.abort();
	}

	/// A link this relay dialed holds for an accepted session counted in the same wakeup
	/// the link goes idle, rather than starting its close under that session.
	#[tokio::test(start_paused = true)]
	async fn a_relay_dialed_link_holds_for_a_session_counted_as_it_goes_idle() {
		use futures_util::FutureExt;
		const DRAIN: Duration = Duration::from_secs(600);
		let (trigger, shutdown) = Observer::new(DRAIN);

		// The relay's side publishes `b`; its peer reads `b/t` through the link.
		let published = moq_tokio::origin::spawn();
		let route = published.route("b", moq_net::origin::RouteOptions::default()).unwrap();
		let _track = route
			.broadcast()
			.create_track("t", moq_net::track::Info::default())
			.unwrap();
		let (network, mut dials) = moq_tokio::sim::Network::new();
		let mut config = moq_tokio::client::Config::default();
		config.sim = Some(moq_tokio::client::Sim::Network(network));
		let client = config.init().unwrap().with_publisher(published.consume());
		let link = client.connect("https://peer/".parse::<url::Url>().unwrap());
		let connecting = tokio::spawn(std::future::IntoFuture::into_future(link.clone()));

		let dial = dials.next().await.expect("a dial");
		let version = *dial.versions().iter().next().expect("a dial offers a version");
		let mut link_config = moq_net::transport::memory::Config::default();
		link_config.protocol = Some(version.alpn().to_string());
		let server_link = dial.accept(link_config);
		let peer = moq_tokio::origin::spawn();
		let peer_side = tokio::spawn({
			let peer = peer.clone();
			async move {
				let handshake = moq_net::Server::new()
					.with_versions(version.into())
					.handshake(moq_net::clock::Instant::now(), server_link)
					.await
					.unwrap();
				let (_session, driver) = handshake.with_subscriber(peer).ok().await.unwrap();
				let _ = moq_net::clock::run(driver).await;
			}
		});
		let _established = connecting.await.unwrap().expect("dialed");
		let broadcast = peer
			.consume()
			.follow("b", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.expect("announced");
		let reader = broadcast.track("t").unwrap().subscribe(None).await.unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;

		let serving = shutdown.serve_link();
		trigger.start();
		let drain = serving.drain_link(link);
		tokio::pin!(drain);
		// The GOAWAY goes out, and with no accepted session the link holds only for the reader.
		assert!((&mut drain).now_or_never().is_none(), "closed the link under a reader");

		// The reader leaves while the drain is not polled, so its next poll sees the link
		// idle and a newly counted session together.
		drop(reader);
		kio::clock::sleep(Duration::from_secs(1)).await;
		let accepted = shutdown.serve();
		assert!(
			kio::clock::timeout(Duration::from_secs(1), &mut drain).await.is_err(),
			"closed the link under a session counted as it went idle"
		);

		drop(accepted);
		kio::clock::timeout(Duration::from_secs(1), drain)
			.await
			.expect("the link outlived every accepted session");
		peer_side.abort();
	}

	/// A cluster link whose first dial is under way, from a sim network the test answers.
	fn first_dial(published: &moq_net::origin::Producer) -> (moq_tokio::Connecting, moq_tokio::sim::Dials) {
		let (network, dials) = moq_tokio::sim::Network::new();
		let mut config = moq_tokio::client::Config::default();
		config.sim = Some(moq_tokio::client::Sim::Network(network));
		let client = config.init().unwrap().with_publisher(published.consume());
		let link = client.connect("https://peer/".parse::<url::Url>().unwrap());
		(link, dials)
	}

	/// A link handed over still as its first dial's `Connecting`, whose session was
	/// published after the drain began, hears a GOAWAY, so the neighbour ranks its routes
	/// draining rather than seeing the link drop.
	#[tokio::test(start_paused = true)]
	async fn a_first_dial_published_as_the_drain_starts_hears_goaway() {
		const DRAIN: Duration = Duration::from_secs(600);
		let (trigger, shutdown) = Observer::new(DRAIN);
		let published = moq_tokio::origin::spawn();
		let _route = published.route("b", moq_net::origin::RouteOptions::default()).unwrap();
		let (link, mut dials) = first_dial(&published);
		let serving = shutdown.serve_link();
		// A client still on this relay holds the link open while its neighbour moves off.
		let accepted = shutdown.serve();
		trigger.start();

		// The neighbour answers only once the drain has begun.
		let dial = dials.next().await.expect("a dial");
		let version = *dial.versions().iter().next().expect("a dial offers a version");
		let mut link_config = moq_net::transport::memory::Config::default();
		link_config.protocol = Some(version.alpn().to_string());
		let handshake = moq_net::Server::new()
			.with_versions(version.into())
			.handshake(moq_net::clock::Instant::now(), dial.accept(link_config))
			.await
			.unwrap();
		let peer = moq_tokio::origin::spawn();
		let mut routes = peer.consume().routes();
		let (session, driver) = handshake.with_subscriber(peer.clone()).ok().await.unwrap();
		let peer_side = tokio::spawn(async move { moq_net::clock::run(driver).await });
		let _established = std::future::IntoFuture::into_future(link.clone())
			.await
			.expect("published before the drain decides");
		let route = routes.next().await.expect("announced").announce.route;
		assert!(!route.draining(), "the route drains before the GOAWAY");

		let drain = tokio::spawn(async move { serving.drain_link(link).await });
		kio::clock::timeout(
			Duration::from_secs(1),
			kio::wait(|waiter| session.draining().poll(waiter)),
		)
		.await
		.expect("the neighbour heard no GOAWAY")
		.expect("the link closed without a GOAWAY");
		let route = kio::clock::timeout(Duration::from_secs(1), routes.next())
			.await
			.expect("the neighbour kept its route ranked live")
			.expect("routes closed");
		assert!(route.announce.route.draining(), "the neighbour did not move its route");

		// Once the client leaves, nothing reads through the link, so it closes.
		drop(accepted);
		kio::clock::timeout(Duration::from_secs(1), drain)
			.await
			.expect("the idle link outlived its drain")
			.unwrap();
		peer_side.abort();
	}

	/// A first dial still running when the drain decides just stops, rather than holding
	/// the drain for a session it may never establish.
	#[tokio::test(start_paused = true)]
	async fn a_first_dial_still_running_stops_at_the_drain() {
		const DRAIN: Duration = Duration::from_secs(600);
		let (trigger, shutdown) = Observer::new(DRAIN);
		let published = moq_tokio::origin::spawn();
		let (link, mut dials) = first_dial(&published);
		let serving = shutdown.serve_link();
		trigger.start();

		let dial = dials.next().await.expect("a dial");
		let established = tokio::spawn(std::future::IntoFuture::into_future(link.clone()));
		kio::clock::timeout(Duration::from_secs(1), serving.drain_link(link))
			.await
			.expect("the drain waited on a dial that carries nothing");
		drop(dial);
		assert!(established.await.unwrap().is_err(), "the first dial outlived the drain");
	}

	/// The drain, and the last word of the stats, wait for an HTTP response in flight.
	#[kio::test]
	async fn an_http_response_holds_the_drain() {
		use futures_util::FutureExt;
		let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
		let first = shutdown.serve_http();
		trigger.start();
		kio::clock::sleep(Duration::from_secs(1)).await;
		// One that starts during the drain holds it as well.
		let second = shutdown.serve_http();
		drop(first);
		assert!(shutdown.drained().now_or_never().is_none());
		assert!(shutdown.clone().accepted_left().now_or_never().is_none());
		assert_eq!(shutdown.tally(), Tally::default(), "a response is no session");

		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(second);
		shutdown.clone().accepted_left().await;
		let drained = shutdown.drained().await;
		assert_eq!((drained.forced, drained.elapsed), (0, Duration::from_secs(2)));

		// The listener outlives the drain, whose outcome is settled.
		kio::clock::sleep(Duration::from_secs(1)).await;
		let _late = shutdown.serve_http();
		let again = shutdown.drained().now_or_never();
		assert_eq!(again, Some(drained), "a late request changed the outcome");
	}

	/// A stalled response holds the drain to its deadline and no further.
	#[kio::test]
	async fn a_stalled_http_response_ends_with_the_deadline() {
		let window = Duration::from_secs(10);
		let (trigger, shutdown) = Observer::new(window);
		let _stalled = shutdown.serve_http();
		trigger.start();
		let started = Instant::now();
		let ((), drained) = tokio::join!(shutdown.clone().accepted_left(), shutdown.drained());
		assert_eq!(started.elapsed(), window);
		assert_eq!((drained.forced, drained.elapsed), (0, window));
	}

	/// Peer links wait for the responses of both drains, each until its own deadline.
	#[kio::test]
	async fn a_peer_drain_waits_for_external_responses() {
		use futures_util::FutureExt;
		let (stop, external) = Observer::new(Duration::from_secs(1));
		let (trigger, peers) = Observer::new(Duration::from_secs(10));
		let peers = peers.with_external(&external);
		let _stalled = external.serve_http();
		trigger.start();
		assert!(peers.clone().accepted_left().now_or_never().is_none());
		stop.start();
		let started = Instant::now();
		peers.accepted_left().await;
		assert_eq!(started.elapsed(), Duration::from_secs(1));
	}

	#[tokio::test(start_paused = true)]
	async fn a_session_open_at_the_deadline_is_forced() {
		let window = Duration::from_secs(10);
		let (trigger, shutdown) = Observer::new(window);
		let mut left_serving = shutdown.serve();
		let mut edge_serving = shutdown.serve();
		trigger.start();
		let deadline = shutdown.deadline().expect("started");

		let left = shutdown.draining(deadline, Role::Client, None);
		let straggler = shutdown.draining(deadline, Role::Client, None);
		assert_eq!(shutdown.draining_count(), 2);

		kio::clock::sleep(window / 2).await;
		left_serving.closed();
		drop(left);
		kio::clock::sleep(window / 2).await;
		drop(straggler);
		edge_serving.closed();

		let state = *shutdown.state.borrow();
		assert_eq!(state.draining, 0);
		assert_eq!(state.forced, 1, "only the session open at the deadline is forced");
		drop(left_serving);
		drop(edge_serving);
		assert_eq!(
			shutdown.drained().await,
			Drained {
				forced: 1,
				forced_links: 0,
				ending: 1,
				elapsed: window
			}
		);
	}
}
