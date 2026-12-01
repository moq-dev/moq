//! Graceful shutdown coordination: the first shutdown signal fires a broadcast
//! that every accepted session observes, draining it with a GOAWAY before the
//! process exits. The cluster links the relay dialed drain the same way.
//!
//! The drain has one deadline, fixed when it starts. A session accepted after
//! that (a cached DNS resolve, a pool alias) is sent a GOAWAY at once, carrying
//! only the time left, so no session outlives the window the relay promised.
//!
//! The drain ends as soon as every session has left. Accepted transports hold it
//! through handshake and authentication, then through the established session,
//! or until the shared deadline. The deadline cuts what is still pending and
//! closes every established session left, then waits for those to finish their
//! cleanup: the lease's `end`, reported to the decider.
//!
//! A pause ([`Trigger::pause`]) is the reversible counterpart: it refuses new public
//! sessions, sends every accepted session and dialed cluster link an untimed GOAWAY,
//! holds redials, and cuts what is left at its own deadline, all without ending
//! [`Relay::run`](crate::Relay::run). [`Trigger::resume`] reopens admission and dials
//! fresh cluster links; sessions already sent a GOAWAY keep draining at their own pace.
//! An [exempt](Observer::exempt_from_pause) observer's sessions ignore pauses.

use std::time::Duration;

use kio::clock::Instant;
use tokio::sync::watch;

pub use moq_tokio::server::Pause;

/// Fires the relay-wide shutdown broadcast. Held by `Relay::run` for the OS
/// signal path; an embedder clones one to stop the relay from its own task.
#[derive(Clone)]
pub struct Trigger {
	drain_timeout: Duration,
	admission: moq_tokio::server::Admission,
}

impl Trigger {
	/// Start the drain: every [`Observer`] handle's [`started`](Observer::started)
	/// resolves and sessions begin sending GOAWAY, including any accepted later.
	/// Calling it again keeps the first deadline. It supersedes a pause, keeping
	/// late arrivals refused.
	pub fn start(&self) {
		let now = Instant::now();
		let deadline = now.saturating_add(self.drain_timeout);
		// Admission records its own completion, even if nobody polls `drained`.
		self.admission.start(moq_tokio::server::Window::new(now, deadline));
	}

	/// Pause: refuse new sessions on every listener sharing this admission, send each
	/// accepted session and dialed cluster link an untimed GOAWAY, hold redials, and close
	/// what is still open `timeout` from now, without ending `Relay::run`.
	///
	/// True while paused, keeping the first pause's deadline if already paused. False once
	/// shut down or drained.
	pub fn pause(&self, timeout: Duration) -> bool {
		self.admission.pause(Some(timeout))
	}

	/// Reopen a paused relay: admit new sessions again and dial fresh cluster links in place
	/// of the ones the pause sent a GOAWAY, which keep draining without the pause's deadline.
	///
	/// True once open; false once shut down or drained.
	pub fn resume(&self) -> bool {
		self.admission.resume()
	}
}

/// SIGINT or, on unix, SIGTERM (what process supervisors send on stop), caught
/// from construction on.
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
	#[cfg(not(unix))]
	ctrl_c: tokio::signal::windows::CtrlC,
	/// A signal [`pending`](Self::pending) took, still owed to [`recv`](Self::recv).
	queued: bool,
}

impl Signals {
	/// Install the handlers.
	pub fn new() -> anyhow::Result<Self> {
		use anyhow::Context;
		#[cfg(unix)]
		{
			use tokio::signal::unix::{SignalKind, signal};
			Ok(Self {
				interrupt: signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?,
				terminate: signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?,
				queued: false,
			})
		}
		#[cfg(not(unix))]
		{
			let ctrl_c = tokio::signal::windows::ctrl_c().context("failed to listen for Ctrl-C")?;
			Ok(Self { ctrl_c, queued: false })
		}
	}

	/// Whether a signal has arrived that [`recv`](Self::recv) has not returned
	/// yet, without waiting. One the runtime has not processed yet reads as none.
	pub fn pending(&mut self) -> bool {
		use futures::FutureExt;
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
		#[cfg(not(unix))]
		self.ctrl_c.recv().await;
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
	/// Sessions still open at the deadline that were force-closed, including cluster
	/// links the relay dialed that a reader still read through.
	pub forced: usize,
	/// Sessions closed strictly before the deadline and still reporting their end at it.
	pub ending: usize,
	/// Time from the trigger until admission ended and every counted session left.
	pub elapsed: Duration,
}

#[derive(Clone, Copy, Debug, Default)]
struct State {
	tally: Tally,
	/// Sessions sent a GOAWAY that have not left yet.
	draining: usize,
	/// Sessions still open when their drain deadline passed, and so closed by it.
	forced: usize,
	/// Sessions already closed before the deadline but still reporting at it.
	ending: usize,
	/// Dialed cluster links in `tally.open`, so the rest are accepted sessions.
	links: usize,
	/// Sessions in `tally` served by an exempt observer, which a pause never waits on.
	exempt: usize,
	/// The most recent counted session finished reporting.
	last_left: Option<Instant>,
}

/// A per-connection handle observing the relay-wide shutdown broadcast.
///
/// Cheap to clone; each accepted session waits on [`started`](Self::started)
/// and drains itself via [`drain_session`](Self::drain_session) when it fires.
#[derive(Clone)]
pub struct Observer {
	pub(crate) admission: moq_tokio::server::Admission,
	/// Ignores pauses, from [`exempt_from_pause`](Self::exempt_from_pause).
	exempt: bool,
	state: watch::Sender<State>,
	changes: watch::Receiver<State>,
	seen: Tally,
	/// How long a drained session may keep running before it is force-closed.
	pub drain_timeout: Duration,
}

impl Observer {
	/// Create the trigger and its observer half.
	pub fn new(drain_timeout: Duration) -> (Trigger, Self) {
		let observer = Self::from(drain_timeout);
		let trigger = Trigger {
			drain_timeout,
			admission: observer.admission.clone(),
		};
		(trigger, observer)
	}

	/// A handle that never fires, for callers without shutdown coordination
	/// (tests, embedders that manage their own lifecycle).
	pub fn disabled() -> Self {
		// Nobody holds a trigger for its admission, so nothing ever starts or pauses it.
		Self::from(crate::DEFAULT_DRAIN_TIMEOUT)
	}

	fn from(drain_timeout: Duration) -> Self {
		let (state, changes) = watch::channel(State::default());
		Self {
			exempt: false,
			state,
			changes,
			seen: Tally::default(),
			admission: Default::default(),
			drain_timeout,
		}
	}

	/// Resolve once the shutdown broadcast fires, at once if it already has.
	/// Never resolves for [`disabled`](Self::disabled) handles.
	///
	/// Terminal only: a pause never wakes it.
	pub async fn started(&mut self) {
		self.admission.started().await;
	}

	/// A handle on the same drain whose sessions ignore pauses: admitted while paused, never
	/// sent a pause's GOAWAY or closed at its deadline, and never waited on by
	/// [`paused_drained`](Self::paused_drained). Terminal shutdown still drains them.
	///
	/// Give it, and its [`admission`](Self::admission), to a listener that must stay
	/// reachable while paused, such as one for an embedder's own internal peers.
	pub fn exempt_from_pause(&self) -> Self {
		Self {
			admission: self.admission.exempt_from_pause(),
			exempt: true,
			..self.clone()
		}
	}

	/// The active pause, from [`Trigger::pause`] until [`Trigger::resume`] or shutdown, or
	/// always `None` for an [exempt](Self::exempt_from_pause) handle.
	pub fn paused(&self) -> Option<Pause> {
		match self.exempt {
			true => None,
			false => self.admission.paused(),
		}
	}

	/// Resolve with the active pause once it differs from `last`. Never resolves for an
	/// [exempt](Self::exempt_from_pause) handle.
	pub async fn pause_changed(&self, last: Option<Pause>) -> Option<Pause> {
		match self.exempt {
			true => std::future::pending().await,
			false => self.admission.pause_changed(last).await,
		}
	}

	/// Resolve once every session a pause waits on has left: no public transport is still
	/// admitted (pending a handshake, a decision, or SETUP, or serving), and every counted
	/// session and dialed link, other than [exempt](Self::exempt_from_pause) ones, has
	/// closed and reported its end. Resolves at once when none is open, paused or not.
	pub async fn paused_drained(&self) {
		self.admission.paused_idle().await;
		let mut state = self.state.subscribe();
		// The sender lives in `self`, so this cannot close.
		let _ = state
			.wait_for(|state| state.tally.open + state.tally.ending == state.exempt)
			.await;
		// Admission may have refilled meanwhile only with exempt arrivals, which a pause admits.
		self.admission.paused_idle().await;
	}

	/// Resolve at the active pause's deadline, for as long as that pause stays active, and
	/// again at each later one. Never resolves for an exempt handle or a pause without one.
	async fn pause_expired(&self) {
		let mut pause = self.paused();
		loop {
			let deadline = pause.and_then(|pause| pause.deadline);
			let changed = self.pause_changed(pause);
			pause = match deadline {
				Some(deadline) => tokio::select! {
					biased;
					() = kio::clock::sleep_until(deadline) => return,
					pause = changed => pause,
				},
				None => changed.await,
			};
		}
	}

	/// Resolve at the drain deadline, or at the active pause's deadline for a handle that
	/// does not ignore pauses: what is still pending by then is cut.
	pub(crate) async fn cutoff(&self) {
		tokio::select! {
			() = self.expired() => {}
			() = self.pause_expired() => {}
		}
	}

	/// Run `work` until the drain deadline (or the active pause's), or `None` if the deadline
	/// passes first. The deadline wins a tie: work that finishes late, polled late, is still late.
	pub async fn until_deadline<T>(&self, work: impl Future<Output = T>) -> Option<T> {
		tokio::select! {
			biased;
			() = self.cutoff() => None,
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
		let window = self.admission.started().await;
		kio::clock::sleep_until(window.deadline).await;
	}

	/// The admission tracker the drain waits on; give it to your own listener's `Config::admission`.
	pub fn admission(&self) -> &moq_tokio::server::Admission {
		&self.admission
	}

	/// When the drain window ends, if [`Trigger::start`] has fired.
	pub(crate) fn deadline(&self) -> Option<Instant> {
		self.admission.shutdown().map(|window| window.deadline)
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
	/// A cluster link the relay dials is counted the same way, from before its first dial.
	pub fn serve(&self) -> Serving {
		self.serve_as(false)
	}

	/// Count a cluster link this relay dials, as [`serve`](Self::serve) does a session.
	pub(crate) fn serve_link(&self) -> Serving {
		self.serve_as(true)
	}

	fn serve_as(&self, link: bool) -> Serving {
		let counted = self.deadline().is_none_or(|deadline| Instant::now() < deadline);
		if counted {
			self.state.send_modify(|state| {
				state.tally.open += 1;
				state.links += usize::from(link);
				state.exempt += usize::from(self.exempt);
			});
		}
		Serving {
			// A pause refuses this for a public session, whose transport's own admission
			// still holds it, from acceptance until the connection ends.
			_active: self.admission.enter(),
			count: match counted {
				true => Count::Open,
				false => Count::Uncounted,
			},
			link,
			shutdown: self.clone(),
		}
	}

	/// Resolve once every accepted session has closed, leaving only dialed links open.
	async fn accepted_left(&self) {
		let mut state = self.state.subscribe();
		// The sender lives in `self`, so this cannot close.
		let _ = state.wait_for(|state| state.tally.open == state.links).await;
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

	pub(crate) fn draining_count(&self) -> usize {
		self.state.borrow().draining
	}

	/// Resolve once the drain is over, logging how it ended: every admitted
	/// connection has left, refusing any that arrives after that, or the deadline
	/// passed and every established session it closed has reported its end.
	///
	/// Pending handshakes and admissions are cut at the deadline rather than waited
	/// for, so they never hold this past it. Waits for [`Trigger::start`] first, and
	/// never resolves for a [`disabled`](Self::disabled) handle.
	pub async fn drained(&self) -> Drained {
		let window = self.admission.started().await;
		let wait_ended = tokio::select! {
			biased;
			closed = self.admission.close() => closed.min(window.deadline),
			() = self.expired() => window.deadline,
		};
		// Either way, wait for the counted sessions: past the deadline they are still
		// reporting their end, and before it one served without an admission still
		// holds the drain. Sessions served after the deadline are not counted, so
		// this only falls.
		let mut state = self.state.subscribe();
		// The sender lives in `self`, so this cannot close.
		let state = *state
			.wait_for(|state| state.tally == Tally::default())
			.await
			.expect("sender held");

		let ended = wait_ended.max(state.last_left.unwrap_or(window.started));
		let drained = Drained {
			forced: state.forced,
			ending: state.ending,
			elapsed: ended.saturating_duration_since(window.started),
		};
		match drained.forced {
			0 => tracing::info!(elapsed = ?drained.elapsed, "drain ended with every session gone; exiting"),
			forced => {
				tracing::warn!(elapsed = ?drained.elapsed, forced, "drain deadline force-closed sessions; exiting")
			}
		}
		drained
	}

	/// Count a session as draining until the returned guard drops, and as forced
	/// if it is still open at `deadline`.
	fn draining(&self, deadline: Instant) -> Draining {
		self.state.send_modify(|state| state.draining += 1);
		Draining {
			state: self.state.clone(),
			deadline,
		}
	}

	/// Drain `session` with an empty-URI GOAWAY ("reconnect to me"), waiting for
	/// the peer to leave.
	///
	/// This force-closes with [`moq_net::Error::GoawayTimeout`] at the drain's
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
		self.drain(session, true).await;
	}

	async fn drain(&self, session: &moq_net::Session, counted: bool) {
		let now = Instant::now();
		let deadline = self.deadline().unwrap_or(now.saturating_add(self.drain_timeout));
		let remaining = deadline.saturating_duration_since(now);
		// Dropped when this returns or is cancelled (a WebSocket driver ending
		// first), so the count holds whichever way the session goes.
		let _draining = counted.then(|| self.draining(deadline));

		// "Reconnect to me": the relay is restarting, not moving. An empty URI is
		// legal from either side, so no error is reachable; the deadline closes the
		// session regardless. A pause may have sent one already, which the peer keeps
		// acting on.
		match session.try_goaway(moq_net::goaway::Goaway::new().with_timeout(Some(remaining))) {
			Ok(true) => {}
			Ok(false) => tracing::debug!("session already sent its GOAWAY; enforcing the drain deadline"),
			Err(err) => tracing::warn!(%err, "failed to drain session"),
		}

		tokio::select! {
			biased;
			_ = session.closed() => return,
			() = kio::clock::sleep_until(deadline) => {}
		}
		tracing::debug!("peer did not leave before the drain deadline; closing");
		session.abort(moq_net::Error::GoawayTimeout);
		session.closed().await;
	}

	/// Drain a cluster link this relay dialed as [`drain`](Self::drain) does an
	/// accepted session: it stops redialing and sends a GOAWAY. A neighbour never
	/// leaves such a link, so it closes once every accepted session has left and
	/// nothing reads through it, or at the deadline. Until then it keeps announcing
	/// the broadcasts of publishers still moving off this relay, so a neighbour whose
	/// only route is this link never sees them withdrawn mid-handover. The GOAWAY
	/// meanwhile moves the neighbour's readers to other routes.
	async fn drain_link(&self, link: moq_tokio::Connection, counted: bool) {
		let now = Instant::now();
		let deadline = self.deadline().unwrap_or(now.saturating_add(self.drain_timeout));
		let _draining = counted.then(|| self.draining(deadline));
		let hold = link.hold();
		let drain = link.drain(deadline.saturating_duration_since(now));
		tokio::pin!(drain);
		let res = tokio::select! {
			biased;
			res = &mut drain => res,
			() = self.accepted_left() => {
				drop(hold);
				drain.await
			}
		};
		if let Err(err) = res {
			tracing::debug!(%err, "dialed link did not leave before the drain deadline");
		}
	}
}

/// A session the drain waits on, from [`Observer::serve`].
#[must_use = "the drain stops waiting for the session once this drops"]
pub struct Serving {
	// `None` only once the drain closed admission, which the connection's own
	// admission prevents while it is held before the SETUP reply.
	_active: Option<moq_tokio::server::Admitted>,
	count: Count,
	/// A cluster link this relay dialed, counted in [`State::links`] while open.
	link: bool,
	pub(crate) shutdown: Observer,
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
	pub(crate) async fn drain(&self, session: &moq_net::Session) {
		let counted = !matches!(self.count, Count::Uncounted);
		self.shutdown.drain(session, counted).await;
	}

	/// Resolve once a pause's deadline must close `session`: each pause sends it one untimed
	/// GOAWAY, and its deadline closes the session only while that pause stays active. A
	/// resume leaves the session draining at its own pace. Never resolves for an exempt
	/// handle, or once shut down, which [`drain`](Self::drain) takes over.
	pub(crate) async fn paused(&self, session: &moq_net::Session) {
		let shutdown = &self.shutdown;
		let mut pause = shutdown.paused();
		loop {
			let Some(active) = pause else {
				pause = shutdown.pause_changed(pause).await;
				continue;
			};
			// Untimed, so a resume leaves no timer behind to close the session; the deadline
			// below is this side's own.
			match session.try_goaway(moq_net::goaway::Goaway::new()) {
				Ok(true) => tracing::info!("relay paused; draining session"),
				Ok(false) => tracing::debug!("session already sent its GOAWAY"),
				Err(err) => tracing::warn!(%err, "failed to drain session"),
			}
			let changed = shutdown.pause_changed(pause);
			pause = match active.deadline {
				Some(deadline) => tokio::select! {
					biased;
					() = kio::clock::sleep_until(deadline) => return,
					pause = changed => pause,
				},
				None => changed.await,
			};
		}
	}

	/// Drain a cluster link this relay dialed; see [`Observer::drain_link`].
	pub(crate) async fn drain_link(&self, link: moq_tokio::Connection) {
		let counted = !matches!(self.count, Count::Uncounted);
		self.shutdown.drain_link(link, counted).await;
	}

	/// The session closed: count it as ending until this drops. Only the first call counts.
	pub(crate) fn closed(&mut self) {
		if !matches!(self.count, Count::Open) {
			return;
		}
		self.count = Count::Ending(Instant::now());
		let link = self.link;
		self.shutdown.state.send_modify(|state| {
			state.tally.open -= 1;
			state.tally.ending += 1;
			state.links -= usize::from(link);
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
		let exempt = self.shutdown.exempt;
		let now = Instant::now();
		let ending = closed
			.zip(self.shutdown.deadline())
			.is_some_and(|(closed, deadline)| closed < deadline && now >= deadline);
		self.shutdown.state.send_modify(|state| {
			match closed {
				Some(_) => state.tally.ending -= 1,
				None => {
					state.tally.open -= 1;
					state.links -= usize::from(self.link);
				}
			}
			state.ending += usize::from(ending);
			state.exempt -= usize::from(exempt);
			state.last_left = Some(state.last_left.map_or(now, |last| last.max(now)));
		});
	}
}

/// A session sent a GOAWAY; see [`Observer::draining`].
struct Draining {
	state: watch::Sender<State>,
	/// When the session counts as forced.
	deadline: Instant,
}

impl Drop for Draining {
	fn drop(&mut self) {
		// The force-close fires at `deadline`, so every session it closes is
		// counted. A peer leaving in that sliver was still there at the deadline too.
		let forced = Instant::now() >= self.deadline;
		self.state.send_modify(|state| {
			state.draining -= 1;
			state.forced += usize::from(forced);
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
mod tests {
	use super::*;

	/// Checking for a signal keeps it for `recv`, so a caller that only looks
	/// before READY still drains on it.
	#[cfg(unix)]
	#[tokio::test]
	async fn a_pending_signal_is_still_received() {
		use futures::FutureExt;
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
		use futures::FutureExt;
		let mut config = crate::Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let shutdown = relay.shutdown().clone();
		let running = tokio::spawn(relay.run());
		let connecting = tokio::spawn(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		});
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
		config.listen.timeout = Some(moq_tokio::cli::Bound::NONE);
		config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
		config.listen.tls.generate = vec!["localhost".into()];
		config.web.ws = true;
		config.web.http.listen = Some("127.0.0.1:0".parse().unwrap());
		config.auth.public = vec![moq_auth::Prefix::all()];
		config.drain_timeout = Some((window).into());
		let relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let addr = relay.web_addrs().http.unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let admission = relay.shutdown().admission.clone();
		let running = tokio::spawn(relay.run());

		// Upgraded, then silent: no MoQ SETUP ever follows.
		let (_session, driver) = qmux::ws::Client::new()
			.with_protocols(moq_net::ALPNS.iter().map(|&a| (a, &[] as &[qmux::Version])))
			.connect(&format!("ws://{addr}/room"))
			.await
			.unwrap();
		tokio::spawn(driver);

		// Only timers decide what follows.
		tokio::time::pause();
		trigger.start();
		kio::clock::timeout(window + Duration::from_secs(1), admission.close())
			.await
			.expect("a withheld SETUP outlived the drain deadline");
		running.await.unwrap().unwrap();
	}

	/// Every trigger clone and the observer's own admission drive the one pause state.
	#[tokio::test(start_paused = true)]
	async fn every_handle_drives_one_pause() {
		let (trigger, observer) = Observer::new(Duration::from_secs(10));
		let other = trigger.clone();
		assert!(observer.admission().pause(Some(Duration::from_secs(1))));
		let pause = observer.paused().expect("paused through the admission");
		assert!(trigger.pause(Duration::from_secs(5)));
		assert_eq!(observer.paused(), Some(pause), "a second pause replaced the first");
		assert!(observer.admission().enter().is_none());
		assert!(other.resume());
		assert_eq!(observer.admission().paused(), None);
		assert!(observer.admission().enter().is_some());
		assert!(observer.admission().pause(None));
		let next = observer.paused().expect("paused again");
		assert_ne!(
			next.generation, pause.generation,
			"a new pause reused the last one's generation"
		);
	}

	/// An admission-only close neither starts the shutdown nor ends the relay, keeps a pause
	/// in force, and leaves the trigger free to shut down later.
	#[tokio::test(start_paused = true)]
	async fn an_admission_only_close_leaves_the_shutdown_to_the_trigger() {
		use futures::FutureExt;
		let mut config = crate::Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let shutdown = relay.shutdown().clone();
		let running = tokio::spawn(relay.run());

		assert!(trigger.pause(Duration::from_secs(1)));
		let pause = shutdown.paused();
		shutdown.admission().close().await;
		assert_eq!(shutdown.paused(), pause, "closing admission dropped the pause");
		assert!(!trigger.resume(), "resumed a closed admission");
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert!(
			shutdown.clone().started().now_or_never().is_none(),
			"closing admission started the shutdown"
		);
		assert!(!running.is_finished(), "closing admission ended the relay");

		trigger.start();
		assert_eq!(shutdown.paused(), None, "the shutdown kept the pause");
		running.await.unwrap().unwrap();
	}

	/// Shutdown supersedes a pause for good: from a pause it keeps refusing arrivals, exempt
	/// ones too, where from open it admits late arrivals to drain them.
	#[tokio::test(start_paused = true)]
	async fn shutdown_supersedes_a_pause() {
		for paused in [false, true] {
			let (trigger, observer) = Observer::new(Duration::from_secs(10));
			let exempt = observer.exempt_from_pause();
			// Holds the drain open, which closes admission once empty.
			let _held = observer.admission().enter().unwrap();
			if paused {
				assert!(trigger.pause(Duration::from_secs(1)));
			}
			trigger.start();
			assert!(!trigger.resume(), "paused={paused}: resumed after shutdown");
			assert!(
				!trigger.pause(Duration::from_secs(1)),
				"paused={paused}: paused after shutdown"
			);
			assert_eq!(observer.paused(), None, "paused={paused}");
			assert_eq!(observer.admission().enter().is_some(), !paused, "paused={paused}");
			assert_eq!(exempt.admission().enter().is_some(), !paused, "paused={paused}: exempt");
		}
	}

	/// An embedder's own listener shares the relay's admission tracking through
	/// [`Observer::admission`], so a connection it holds keeps the drain open.
	#[tokio::test(start_paused = true)]
	async fn embedder_admission_holds_drain() {
		let mut config = crate::Config::default();
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let _admissions = relay.admissions().unwrap();
		let active = relay.shutdown().admission().enter().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(relay.run());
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
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.drain_timeout = Some((window).into());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(relay.run());
		let connecting = tokio::spawn(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		});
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
		config.listen.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut relay = crate::Relay::load(config).await.unwrap().with_signals(false);
		let url: url::Url = format!("tcp://{}/room", relay.tcp_addr().unwrap()).parse().unwrap();
		let mut admissions = relay.admissions().unwrap();
		let trigger = relay.shutdown_trigger().clone();
		let running = tokio::spawn(relay.run());
		let connecting = tokio::spawn(async move {
			moq_tokio::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
				.connect(url)
				.await
		});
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
		use futures::FutureExt;
		let (trigger, shutdown) = Observer::new(Duration::from_secs(10));
		let mut changes = shutdown.clone();
		let first = shutdown.serve();
		let second = shutdown.serve();
		assert_eq!(changes.changed().await, Tally { open: 2, ending: 0 });
		trigger.start();

		let drained = tokio::spawn({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		});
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
			let summary = futures::executor::block_on(shutdown.drained());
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
		let drained = tokio::spawn({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		});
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
		let draining = shutdown.draining(kio::clock::now().saturating_add(window));
		trigger.start();
		kio::clock::sleep(window / 2).await;
		established.closed();
		drop(draining);
		let drained = tokio::spawn({
			let shutdown = shutdown.clone();
			async move { shutdown.drained().await }
		});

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
				ending: 1,
				elapsed: window + Duration::from_secs(1)
			}
		);
		kio::clock::sleep(Duration::from_secs(10)).await;
		drop(late);
		assert_eq!(shutdown.tally(), Tally::default());
		assert_eq!(shutdown.drained().await, summary);
	}

	#[tokio::test(start_paused = true)]
	async fn a_session_open_at_the_deadline_is_forced() {
		let window = Duration::from_secs(10);
		let (trigger, shutdown) = Observer::new(window);
		let mut left_serving = shutdown.serve();
		let mut edge_serving = shutdown.serve();
		trigger.start();
		let deadline = shutdown.deadline().expect("started");

		let left = shutdown.draining(deadline);
		let straggler = shutdown.draining(deadline);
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
				ending: 1,
				elapsed: window
			}
		);
	}
}
