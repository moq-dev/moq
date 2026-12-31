//! The reconnect loop around a session, and the [`Monitor`] that observes it.
//!
//! The policy (the connect deadline, the address walk, backoff, and GOAWAY handling) is
//! [`moq_net::Reconnect`]'s; this module dials what it asks for, runs it on a task, and
//! publishes what it does.

use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_net::Version;
use moq_net::bandwidth::{Consumer as BandwidthConsumer, Producer as BandwidthProducer};
use moq_net::reconnect::{Action, Verdict};

use crate::abort::Detached;
use crate::connect::Endpoint;
use crate::{Addrs, Client, Error};

pub use moq_net::reconnect::Restart;

/// Tokens a [`Connection`] asks for at each dial; pass one to [`Credentials::Dials`](crate::client::Credentials::Dials).
pub type Dials = moq_net::reconnect::Dials<Error>;

/// One dial of a [`Connection`], waiting for the tokens it presents.
pub type Dial = moq_net::reconnect::Dial<Error>;

/// Close a predecessor still finishing a handover, aborting it at its deadline.
async fn close_predecessor(predecessor: Option<(moq_net::Session, kio::clock::Instant)>) -> Result<(), moq_net::Error> {
	match predecessor {
		Some((session, deadline)) => close_by(session, deadline).await,
		None => Ok(()),
	}
}

/// Close `session` after draining its queued data, aborting it at `deadline`.
async fn close_by(session: moq_net::Session, deadline: kio::clock::Instant) -> Result<(), moq_net::Error> {
	let abort = session.clone();
	let mut close = std::pin::pin!(session.close());
	tokio::select! {
		res = &mut close => res,
		_ = kio::clock::sleep_until(deadline) => {
			abort.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
			close.await
		}
	}
}

/// How a failed dial to `url` bears on the address walk, for a failure that is no auth
/// rejection ([`Error::connect_error`]): the loop reports those as the peer's refusal, which
/// settles the walk.
///
/// An address no backend of `client` can dial never works. A status the peer actually sent
/// is its answer, not this address's, so unless it invites another attempt it settles the
/// walk. A peer [out of capacity](moq_net::Error::busy) is retried even before the first
/// session. An in-band code with no [`crate::ConnectError`], such as `EXPIRED_AUTH_TOKEN`, walks
/// on like any other failure: settling it too would read the error's kind. Nothing else about
/// the error's kind matters.
fn verdict(client: &Client, url: &url::Url, err: &Error) -> Verdict {
	if client.dialable(url).is_err() {
		return Verdict::Unusable;
	}
	if err.busy() {
		return Verdict::Busy;
	}
	match err
		.status()
		.is_some_and(|status| !crate::error::status_retryable(status))
	{
		true => Verdict::Settled,
		false => Verdict::Retry,
	}
}

/// What the tokens report for `err` ending the connection or refusing a dial.
fn auth_error(err: &Error) -> moq_net::Error {
	match err {
		Error::MoqNet(err) => err.clone(),
		err if err.is_auth() => moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
		err => moq_net::Error::Transport(err.to_string()),
	}
}

/// Exponential backoff configuration for reconnection attempts.
///
/// `initial` and `multiplier` set the wait before each retry, and `max` caps it.
/// [`client::Config::healthy`](crate::client::Config::healthy) decides which sessions count as
/// failed attempts. See [`moq_net::reconnect::Backoff`], which this resolves to, for how
/// the policy applies them. Until the peer has accepted a session's credential or drained a
/// session with a GOAWAY (or, on moq-lite 03/04, which never answer the credential, a session
/// stayed up past `healthy`), a failed dial or a closed session ends the connection instead
/// of retrying, unless the peer closed it for lack of capacity ([`moq_net::Error::busy`]).
#[derive(Clone, PartialEq, Debug, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Backoff {
	/// Delay before the first reconnect attempt. Defaults to 200ms; zero retries at once.
	///
	/// Later delays grow from it, so zero turns retry waiting off entirely: an immediate
	/// close still counts as a failed attempt and spends the timeout.
	#[usage(
		name = "connect-backoff-initial",
		long,
		env = "MOQ_CONNECT_BACKOFF_INITIAL",
		setting = "connect.backoff.initial"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub initial: Option<crate::cli::Duration>,

	/// Multiplier applied to delay after each failure. Defaults to 2; 0 or 1 keeps it constant.
	#[usage(
		name = "connect-backoff-multiplier",
		long,
		env = "MOQ_CONNECT_BACKOFF_MULTIPLIER",
		default = "2",
		setting = "connect.backoff.multiplier"
	)]
	pub multiplier: u32,

	/// Cap on the delay between reconnect attempts. Defaults to 5s; `none` leaves it uncapped,
	/// and zero retries at once.
	///
	/// A cap below `initial` caps the first delay too.
	#[usage(
		name = "connect-backoff-max",
		long,
		env = "MOQ_CONNECT_BACKOFF_MAX",
		setting = "connect.backoff.max"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max: Option<crate::cli::Bound>,

	/// Maximum time to spend retrying before giving up. Unset or `none` retries forever, and
	/// zero gives up at the first failure.
	///
	/// No new walk of the peer's addresses starts once it has passed, but one under way finishes:
	/// each candidate but the last gets up to 5s, and the last runs to `--connect-timeout`,
	/// so a handshake slower than this still lands. Giving up can therefore take up to one whole walk longer.
	///
	/// Resets after a healthy session outside a redirect loop, so a flapping session that
	/// reconnects then immediately drops still counts toward the timeout.
	#[usage(
		name = "connect-backoff-timeout",
		long,
		env = "MOQ_CONNECT_BACKOFF_TIMEOUT",
		setting = "connect.backoff.timeout"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub timeout: Option<crate::cli::Bound>,
}

impl Default for Backoff {
	fn default() -> Self {
		Self {
			initial: None,
			multiplier: moq_net::reconnect::Backoff::default().multiplier,
			max: None,
			timeout: None,
		}
	}
}

impl Backoff {
	/// The configured initial retry delay, or its default; zero retries at once.
	pub fn initial(&self) -> Duration {
		self.resolve().initial
	}

	/// The configured retry-delay cap, or its default; `None` leaves the delay uncapped.
	pub fn max(&self) -> Option<Duration> {
		self.resolve().max
	}

	/// The retry deadline window, or its default; `None` retries forever.
	pub fn timeout(&self) -> Option<Duration> {
		self.resolve().timeout
	}

	/// The policy these knobs configure, with each unset one at its default.
	pub(crate) fn resolve(&self) -> moq_net::reconnect::Backoff {
		let mut backoff = moq_net::reconnect::Backoff::default();
		backoff.multiplier = self.multiplier;
		if let Some(initial) = self.initial {
			backoff.initial = initial.into();
		}
		let bounds = [(&mut backoff.max, self.max), (&mut backoff.timeout, self.timeout)];
		for (bound, set) in bounds {
			if let Some(set) = set {
				*bound = set.into();
			}
		}
		backoff
	}
}

/// What to do with the URI a peer names in its GOAWAY, as `--connect-goaway-redirect`
/// spells it. See [`moq_net::reconnect::Redirect`] for what each one risks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, usage_rs::ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Redirect {
	/// Follow any URI that does not downgrade the scheme, letting the peer name the
	/// host as well as the port. Use it only with an upstream trusted with the local
	/// network and with the tokens on [`Connection::auth`].
	Follow,
	/// Follow only when the host matches the configured URL, so a peer can move us
	/// between ports or schemes but not to another host. The default.
	#[default]
	SameHost,
	/// Ignore the URI and retry the current address list.
	Ignore,
}

impl From<Redirect> for moq_net::reconnect::Redirect {
	fn from(redirect: Redirect) -> Self {
		match redirect {
			Redirect::Follow => Self::Follow,
			Redirect::SameHost => Self::SameHost,
			Redirect::Ignore => Self::Ignore,
		}
	}
}

/// How a reconnect loop hands over to a new session after a peer's GOAWAY.
#[derive(Clone, PartialEq, Debug, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Handover {
	/// What to do with the URI a peer names in its GOAWAY. `same-host` (the
	/// default) lets it move us between ports and schemes on the host we already
	/// chose, `follow` also lets it name the host, and `ignore` redials the
	/// current address list.
	#[usage(
		name = "connect-goaway-redirect",
		long,
		env = "MOQ_CONNECT_GOAWAY_REDIRECT",
		value_enum,
		default = "same-host",
		setting = "connect.goaway.redirect"
	)]
	pub redirect: Redirect,

	/// The longest the old session keeps serving beside its replacement after a GOAWAY,
	/// e.g. "10s" or "500ms". It closes sooner, once it carries no subscription or fetch
	/// or at a deadline the GOAWAY names. Until a replacement is up it serves on, unless
	/// the peer closes it or the redials give up. Defaults to 10 seconds; zero closes the
	/// old session as soon as it is replaced.
	#[usage(
		name = "connect-goaway-handover",
		long,
		env = "MOQ_CONNECT_GOAWAY_HANDOVER",
		setting = "connect.goaway.handover"
	)]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub handover: Option<crate::cli::Duration>,
}

impl Default for Handover {
	fn default() -> Self {
		Self {
			redirect: Redirect::SameHost,
			handover: None,
		}
	}
}

impl Handover {
	/// The policy these knobs configure, with each unset one at its default.
	pub(crate) fn resolve(&self) -> moq_net::reconnect::Handover {
		let mut goaway = moq_net::reconnect::Handover::default();
		goaway.redirect = self.redirect.into();
		if let Some(handover) = self.handover {
			goaway.handover = handover.into();
		}
		goaway
	}
}

/// Shared reconnect state, observed by consumers through a [`kio`] channel.
///
/// The channel closing (all producers dropped) follows [`Lifecycle::Closed`], which
/// every reader checks first.
#[derive(Clone, PartialEq, Eq, Hash)]
struct State<S = Arc<moq_net::Session>, E = Error, I = crate::client::DialInfo> {
	/// Advances on every lifecycle update, including identical failed dials.
	lifecycle_revision: u64,
	/// Address-only updates also advance the full observation revision.
	address_updates: u64,
	/// Where the loop is. Every status, observation, and live-session read derives from it.
	lifecycle: Lifecycle<S, E, I>,
	/// How many sessions have been live on this handle, counting the current one.
	/// Advanced by `Shared::connected` with the same write that publishes the session,
	/// so a reader can't see `Connected` without its count.
	connects: u64,
	last_connected: Option<kio::clock::Instant>,
	/// Sessions replaced or disconnected, even between two polls of the monitor.
	ended: u64,
	/// Sessions that ended with nothing serving in their place: `ended` less the handovers.
	disconnects: u64,
	/// When the last of those ended.
	last_disconnected: Option<kio::clock::Instant>,
}

impl<S, E, I> Default for State<S, E, I> {
	fn default() -> Self {
		Self {
			lifecycle_revision: 0,
			address_updates: 0,
			lifecycle: Lifecycle::Connecting { failure: None },
			connects: 0,
			last_connected: None,
			ended: 0,
			disconnects: 0,
			last_disconnected: None,
		}
	}
}

/// The reconnect loop's lifecycle, as one value so a stopped loop can't also report a session or
/// a redial.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Lifecycle<S, E, I> {
	/// No session has connected yet. `failure` is the latest failed dial.
	Connecting { failure: Option<E> },
	/// A session serves.
	Live(Box<Serving<S, E, I>>),
	/// The last session ended and the loop redials. `failure` is why nothing serves: the last
	/// session's close reason or the latest failed dial.
	Offline {
		failure: Option<E>,
		predecessor: Option<Box<Draining<S, I>>>,
	},
	/// The loop stopped: the error it gave up with, or `None` when stopped locally.
	Closed(Option<E>),
}

/// The session a [`Lifecycle::Live`] loop serves on.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Serving<S, E, I> {
	observed_address: Option<SocketAddr>,
	/// Read by [`Monitor`] to snapshot live connection stats.
	session: S,
	info: I,
	/// Set by a GOAWAY until the replacement connects: this session drains but still serves.
	migrating: Option<Migrating<E>>,
	predecessor: Option<Box<Draining<S, I>>>,
}

/// A GOAWAY handover in progress, from the old session's side.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Migrating<E> {
	/// The latest failed dial of the replacement.
	failure: Option<E>,
}

/// The policy's draining predecessor and its handover deadline, so [`Connection::close`] drains it
/// too without overstaying that window. Boxed: only a migration holds one, and only briefly.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Draining<S, I> {
	session: S,
	/// Runs only while a replacement serves.
	deadline: kio::clock::Instant,
	info: I,
}

impl<S, E, I> Lifecycle<S, E, I> {
	fn live(&self) -> Option<&Serving<S, E, I>> {
		match self {
			Self::Live(live) => Some(live),
			_ => None,
		}
	}

	fn is_closed(&self) -> bool {
		matches!(self, Self::Closed(_))
	}

	/// Why the loop is retrying, while it is.
	fn failure(&self) -> Option<&E> {
		match self {
			Self::Connecting { failure } | Self::Offline { failure, .. } => failure.as_ref(),
			Self::Live(live) => live.migrating.as_ref()?.failure.as_ref(),
			Self::Closed(_) => None,
		}
	}

	fn predecessor(&self) -> Option<&Draining<S, I>> {
		match self {
			Self::Live(live) => live.predecessor.as_deref(),
			Self::Offline { predecessor, .. } => predecessor.as_deref(),
			Self::Connecting { .. } | Self::Closed(_) => None,
		}
	}
}

// Each method is one publication under Shared's write lock. Keep sockets, clocks,
// and bandwidth producers outside these transitions.
impl<S: Clone + PartialEq, E, I: Clone> State<S, E, I> {
	/// `handover` is the deadline of the predecessor this session replaces, which only its connect
	/// settles after leaving a fallback.
	fn connected(
		&mut self,
		session: S,
		info: I,
		observed_address: Option<SocketAddr>,
		handover: Option<kio::clock::Instant>,
		now: kio::clock::Instant,
	) {
		let mut predecessor = match &mut self.lifecycle {
			Lifecycle::Connecting { .. } => None,
			// A migration replaces a live session without a disconnect in between, so
			// its end is counted here, keeping `started - ended` at 1 while connected.
			Lifecycle::Live(live) => {
				self.ended += 1;
				live.predecessor.take()
			}
			Lifecycle::Offline { predecessor, .. } => predecessor.take(),
			Lifecycle::Closed(_) => unreachable!("the loop publishes nothing once it ends"),
		};
		if let (Some(predecessor), Some(handover)) = (&mut predecessor, handover) {
			predecessor.deadline = handover;
		}
		self.lifecycle_revision += 1;
		self.connects += 1;
		self.last_connected = Some(now);
		self.lifecycle = Lifecycle::Live(Box::new(Serving {
			session,
			info,
			observed_address,
			migrating: None,
			predecessor,
		}));
	}

	/// Returns whether a failed replacement handed back to its predecessor.
	fn migrating<T: PartialEq>(
		&mut self,
		session: &T,
		deadline: kio::clock::Instant,
		observed_address: Option<SocketAddr>,
	) -> bool
	where
		S: std::borrow::Borrow<T>,
	{
		self.lifecycle_revision += 1;
		// Only a live session migrates: a GOAWAY or a probe needs one, and so does a
		// replacement closing on top of a predecessor.
		let Lifecycle::Live(live) = &mut self.lifecycle else {
			return false;
		};
		live.migrating = Some(Migrating { failure: None });
		match live
			.predecessor
			.as_ref()
			.filter(|predecessor| predecessor.session.borrow() == session)
		{
			Some(predecessor) => {
				live.session = predecessor.session.clone();
				live.info = predecessor.info.clone();
				live.observed_address = observed_address;
				true
			}
			None => {
				live.predecessor = Some(Box::new(Draining {
					session: live.session.clone(),
					deadline,
					info: live.info.clone(),
				}));
				false
			}
		}
	}

	/// Retiring the session we still serve on must also disconnect it in this write.
	fn retired(&mut self) -> bool {
		match &mut self.lifecycle {
			Lifecycle::Live(live) => {
				live.predecessor = None;
				if live.migrating.is_some() {
					self.offline(None);
					return true;
				}
			}
			Lifecycle::Offline { predecessor, .. } => *predecessor = None,
			Lifecycle::Connecting { .. } | Lifecycle::Closed(_) => {}
		}
		false
	}

	fn offline(&mut self, failure: Option<E>) {
		match &mut self.lifecycle {
			Lifecycle::Live(live) => {
				self.ended += 1;
				self.disconnects += 1;
				self.last_disconnected = Some(kio::clock::now());
				self.lifecycle = Lifecycle::Offline {
					failure: failure.or_else(|| live.migrating.take()?.failure),
					predecessor: live.predecessor.take(),
				};
			}
			Lifecycle::Offline { failure: kept, .. } | Lifecycle::Connecting { failure: kept } => {
				if failure.is_some() {
					*kept = failure;
				}
			}
			Lifecycle::Closed(_) => {}
		}
		self.lifecycle_revision += 1;
	}

	fn retrying(&mut self, err: E) {
		self.lifecycle_revision += 1;
		match &mut self.lifecycle {
			Lifecycle::Connecting { failure } | Lifecycle::Offline { failure, .. } => *failure = Some(err),
			// A live session retries only for its replacement.
			Lifecycle::Live(live) => {
				if let Some(migrating) = &mut live.migrating {
					migrating.failure = Some(err);
				}
			}
			Lifecycle::Closed(_) => {}
		}
	}

	fn end(&mut self, err: Option<E>) -> bool {
		match self.lifecycle {
			Lifecycle::Closed(_) => return false,
			Lifecycle::Live(_) => {
				self.ended += 1;
				self.disconnects += 1;
				self.last_disconnected = Some(kio::clock::now());
			}
			Lifecycle::Connecting { .. } | Lifecycle::Offline { .. } => {}
		}
		self.lifecycle_revision += 1;
		// Drops the predecessor too, including when the task was aborted mid-handover:
		// nothing enforces its deadline anymore, so a parked clone would hold its
		// transport open. A graceful close took its own clones before aborting.
		self.lifecycle = Lifecycle::Closed(err);
		true
	}
}

/// The producer side of everything a [`Connection`] handle can observe.
///
/// These three travel together through the loop, and every lifecycle transition
/// touches more than one of them: leaving a session live in [`State`] while the
/// bandwidth estimates reset (or the reverse) is how a handle ends up reporting a
/// session that is already gone. Keeping them behind one value means a transition
/// is one call rather than a block to remember.
struct Shared {
	state: kio::Producer<State>,
	send_bw: BandwidthProducer,
	recv_bw: BandwidthProducer,
	closed: CloseGuard,
	/// The auth handle every session is built on, ended after the loop and any close drain.
	auth: moq_net::auth::Handle,
}

impl Shared {
	fn address_watch(&self) -> Option<(crate::quic::driver::connection::Watch, Option<SocketAddr>)> {
		let state = self.state.read();
		let live = state.lifecycle.live()?;
		Some((live.info.watch.clone()?, live.observed_address))
	}

	/// A session is live and serving, and the predecessor it replaces drains until `handover`.
	fn connected(
		&self,
		session: &moq_net::Session,
		info: crate::client::DialInfo,
		handover: Option<kio::clock::Instant>,
	) {
		// Held across the publish: see [`CloseGuard`]. A close that already ran is
		// honored here rather than leaving this session parked in the final state.
		let closed = self.closed.lock().unwrap();
		if let CloseState::Closed(err) = &*closed {
			session.abort(err.clone());
			return;
		}
		// Before the state publishes, so a watcher that sees this connect already
		// reads its estimate, and the grants that divide it.
		let observed_address = info.watch.as_ref().and_then(|watch| watch.observed_address());
		let _ = self.send_bw.set(session.send_bandwidth().and_then(|bw| bw.peek()));
		if let Ok(mut state) = self.state.write() {
			state.connected(
				Arc::new(session.clone()),
				info,
				observed_address,
				handover,
				kio::clock::now(),
			);
		}
	}

	/// The policy's predecessor, `session` draining until `deadline`, serves while a
	/// replacement comes up.
	///
	/// Either the live session got the GOAWAY and is that predecessor, so only the status
	/// moves, or the replacement serving on top of the mirrored predecessor closed, and the
	/// handle serves on the predecessor again rather than on a closed session.
	fn migrating(&self, session: &moq_net::Session, deadline: kio::clock::Instant) {
		let watch = self
			.state
			.read()
			.lifecycle
			.live()
			.and_then(|live| live.predecessor.as_ref())
			.filter(|predecessor| *predecessor.session == *session)
			.and_then(|predecessor| predecessor.info.watch.clone());
		let observed_address = watch.and_then(|watch| watch.observed_address());
		let Ok(mut state) = self.state.write() else {
			return;
		};
		if state.migrating(session, deadline, observed_address) {
			// The closed replacement's estimates are gone. Its predecessor may have none until a
			// [`Forward`] has it sample again, which that forward does not report.
			let _ = self.send_bw.set(session.send_bandwidth().and_then(|bw| bw.peek()));
			let _ = self.recv_bw.set(session.recv_bandwidth().and_then(|bw| bw.peek()));
		}
	}

	/// Stop draining the retired predecessor, disconnecting it in the same
	/// write if the replacement has not established yet.
	fn retired(&self) {
		// A write wakes every watcher, so skip one that changes nothing.
		if self.state.read().lifecycle.predecessor().is_none() {
			return;
		}
		let disconnected = self.state.write().is_ok_and(|mut state| state.retired());
		if disconnected {
			let _ = self.send_bw.set(None);
			let _ = self.recv_bw.set(None);
		}
	}

	/// Nothing is live. Clears the session so a handle can't be handed a closed one,
	/// and drops the estimates that belonged to it.
	fn offline(&self, failure: Error) {
		if let Ok(mut state) = self.state.write() {
			state.offline(Some(failure));
		}
		let _ = self.send_bw.set(None);
		let _ = self.recv_bw.set(None);
	}

	/// Record why the loop is retrying, for [`Monitor::failure`].
	fn retrying(&self, err: &Error) {
		if let Ok(mut state) = self.state.write() {
			state.retrying(err.clone());
		}
	}

	/// The loop is over: drop the session and publish the terminal snapshot in one
	/// revision, so a watcher never sees a `Disconnected` the loop will not redial
	/// from. `err` is what it gave up with, for [`Connection::closed`]. Nothing is
	/// retrying anymore, so [`Monitor::failure`] stops reporting.
	fn end(&self, err: Option<Error>) {
		// No session will present the tokens again, so they end with the loop.
		let aborted = match &*self.closed.lock().unwrap() {
			CloseState::Open(_) => None,
			CloseState::Closed(err) => Some(err.clone()),
		};
		// A stop the caller asked for is no failure, even when the loop saw the session
		// it closed end first and gave up with that, before its task was aborted.
		let err = err.filter(|_| aborted.is_none());
		let auth_err = match (aborted, &err) {
			(Some(err), _) => err,
			(None, Some(err)) => auth_error(err),
			(None, None) => moq_net::Error::Closed,
		};
		if let Ok(mut state) = self.state.write()
			&& !state.end(err)
		{
			return;
		}
		let _ = self.send_bw.set(None);
		let _ = self.recv_bw.set(None);
		self.auth.abort(match auth_err {
			// A token reads `Cancel` as its peer ending the grant cleanly, and a session's clean
			// close is the connection ending, not the grant.
			moq_net::Error::Stream(moq_net::StreamError::Cancel)
			| moq_net::Error::Session(moq_net::SessionError::Cancel) => moq_net::Error::Closed,
			err => err,
		});
	}
}

impl Drop for Shared {
	fn drop(&mut self) {
		// The loop is over, including when its task was aborted out from under it.
		// Whoever still holds a consumer keeps the last state readable, so a
		// [`Monitor`] outliving every [`Connection`] would otherwise
		// keep the session clone parked here alive and the transport open with
		// nothing left able to reach it. Releasing it drops the last clone, which
		// is what closes the transport.
		self.end(None);
	}
}

/// A cloneable observer of a [`Connection`] across reconnects.
///
/// Obtained via [`Connection::monitor`]. [`stats`](Self::stats) returns `None` while the loop is
/// between connections (reconnecting), and `Some` snapshot while a session is established.
#[derive(Clone)]
pub struct Monitor {
	state: kio::Consumer<State>,
	last_presence: moq_net::stats::Presence,
}

/// Where a reconnecting connection is, with the data that phase carries.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Phase {
	/// No session has connected yet.
	#[non_exhaustive]
	Connecting {
		/// The latest failed dial, or none before the first one fails.
		failure: Option<Error>,
	},
	/// A session is serving.
	#[non_exhaustive]
	Connected {
		/// The live session's transport.
		transport: crate::Transport,
		/// The live session's negotiated version.
		version: Version,
	},
	/// No session is serving while the connection redials.
	#[non_exhaustive]
	Disconnected {
		/// Why nothing serves: the last session's close reason or the latest failed dial.
		failure: Option<Error>,
	},
	/// The old session serves while its replacement dials.
	#[non_exhaustive]
	Migrating {
		/// The serving session's transport.
		transport: crate::Transport,
		/// The serving session's negotiated version.
		version: Version,
		/// The replacement's latest failed dial.
		failure: Option<Error>,
	},
	/// The reconnect loop has stopped for good.
	#[non_exhaustive]
	Closed {
		/// The error it gave up with, or none when stopped locally.
		failure: Option<Error>,
	},
}

/// One coherent observation of a connection's lifecycle.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Observation {
	/// Our address as reported by the serving QUIC peer, if known. The peer may lie.
	pub observed_address: Option<SocketAddr>,
	/// How many sessions have connected, including replacements.
	pub connects: u64,
	/// When a session last connected, retained while offline.
	pub last_connected: Option<kio::clock::Instant>,
	/// How many sessions ended with nothing serving, so a drop and reconnect between two reads
	/// still shows. A GOAWAY handover is not one.
	pub disconnects: u64,
	/// When the last of those ended, retained after a reconnect.
	pub last_disconnected: Option<kio::clock::Instant>,
	/// The current lifecycle phase and its data, distinct from cumulative statistics presence.
	pub phase: Phase,
}

#[cfg(feature = "_test")]
impl Observation {
	/// A first session serving over `transport` at `version`, for tests standing in for a dial.
	pub fn connected(transport: crate::Transport, version: Version) -> Self {
		Self {
			observed_address: None,
			connects: 1,
			last_connected: Some(kio::clock::now()),
			disconnects: 0,
			last_disconnected: None,
			phase: Phase::Connected { transport, version },
		}
	}

	/// Nothing serving once a first session dropped, for tests standing in for a dial.
	pub fn disconnected() -> Self {
		Self {
			observed_address: None,
			connects: 1,
			last_connected: Some(kio::clock::now()),
			disconnects: 1,
			last_disconnected: Some(kio::clock::now()),
			phase: Phase::Disconnected { failure: None },
		}
	}

	/// Stopped for good once a first session ended, for tests standing in for a dial.
	pub fn closed() -> Self {
		Self {
			phase: Phase::Closed { failure: None },
			..Self::disconnected()
		}
	}
}

impl State {
	fn revision(&self) -> u64 {
		self.lifecycle_revision + self.address_updates
	}

	fn presence(&self) -> moq_net::stats::Presence {
		let mut presence = moq_net::stats::Presence::default();
		presence.sessions_started = self.connects;
		presence.sessions_ended = self.ended;
		presence.subscribers = None;
		presence
	}

	fn observation(&self) -> Observation {
		let phase = match &self.lifecycle {
			Lifecycle::Connecting { failure } => Phase::Connecting {
				failure: failure.clone(),
			},
			Lifecycle::Live(live) => match &live.migrating {
				Some(migrating) => Phase::Migrating {
					transport: live.info.transport,
					version: live.session.version(),
					failure: migrating.failure.clone(),
				},
				None => Phase::Connected {
					transport: live.info.transport,
					version: live.session.version(),
				},
			},
			Lifecycle::Offline { failure, .. } => Phase::Disconnected {
				failure: failure.clone(),
			},
			Lifecycle::Closed(failure) => Phase::Closed {
				failure: failure.clone(),
			},
		};
		Observation {
			observed_address: self.lifecycle.live().and_then(|live| live.observed_address),
			connects: self.connects,
			last_connected: self.last_connected,
			disconnects: self.disconnects,
			last_disconnected: self.last_disconnected,
			phase,
		}
	}
}

impl Monitor {
	/// Our address reported by the serving QUIC peer, or `None` while offline, on
	/// other transports, or before the first report. The peer may lie.
	pub fn observed_address(&self) -> Option<SocketAddr> {
		self.state.read().lifecycle.live()?.observed_address
	}

	/// Read the lifecycle fields together under one lock.
	pub fn state(&self) -> Observation {
		self.state.read().observation()
	}

	/// Watch lifecycle changes (including repeated dial failures) and observed-address reports.
	/// The cursor starts at the current state. Read it with [`Watch::current`].
	pub fn watch(&self) -> Watch {
		Watch::new(&self.state, State::revision)
	}

	/// Like [`Self::watch`], ignoring changes to the observed address alone.
	pub fn lifecycle(&self) -> Watch {
		Watch::new(&self.state, |state| state.lifecycle_revision)
	}

	/// Ready once a session serves and its peer sent all it announces at first, so whatever this
	/// connection replaces may go; see [`moq_net::Session::poll_synced`].
	///
	/// Pending while the connection redials, and an error once the loop stopped.
	#[kio::wrapper]
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<crate::Result<()>> {
		let synced = |state: &State| match &state.lifecycle {
			Lifecycle::Closed(_) => Poll::Ready(Err(terminal(state))),
			// One that closed released its announcements undelivered, which reads as synced.
			Lifecycle::Live(live) => match live.session.poll_synced(waiter) {
				Poll::Ready(()) if live.session.poll_closed(waiter).is_pending() => Poll::Ready(Ok(())),
				_ => Poll::Pending,
			},
			Lifecycle::Connecting { .. } | Lifecycle::Offline { .. } => Poll::Pending,
		};
		match ready!(self.state.poll(waiter, |state| synced(state))) {
			Ok(res) => Poll::Ready(res),
			Err(state) => Poll::Ready(Err(terminal(&state))),
		}
	}

	/// Cumulative connects and disconnects of this reconnect loop, the same shape as a relay's
	/// sessions track: `sessions_started - sessions_ended` is 1 while connected, and a rate is a delta over
	/// any window. The reconnect loop does not measure subscribers.
	pub fn presence(&self) -> moq_net::stats::Presence {
		self.state.read().presence()
	}

	/// Poll until either presence counter moves past what this handle last reported.
	pub fn poll_presence(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<moq_net::stats::Presence>> {
		let last = self.last_presence;
		let presence = match ready!(self.state.poll(waiter, |state| match state.presence() {
			presence if presence != last => Poll::Ready(presence),
			_ => Poll::Pending,
		})) {
			Ok(presence) => presence,
			Err(state) => return Poll::Ready(Err(terminal(&state))),
		};

		self.last_presence = presence;
		Poll::Ready(Ok(presence))
	}

	/// Wait until either presence counter moves past what this handle last reported.
	///
	/// A connect and disconnect that both land before the caller polls still move the counters.
	pub async fn presence_changed(&mut self) -> crate::Result<moq_net::stats::Presence> {
		kio::wait(|waiter| self.poll_presence(waiter)).await
	}

	/// Snapshot the current connection's stats, or `None` if not currently connected.
	pub fn stats(&self) -> Option<moq_net::session::Stats> {
		self.state.read().lifecycle.live().map(|live| live.session.stats())
	}

	/// The implementation the serving session's peer advertised in its SETUP, such as
	/// `moq-net-rs/0.3.10`: [`moq_net::Session::peer_implementation`] without the wait.
	///
	/// `None` while disconnected, before that SETUP arrives, or when the peer advertised none.
	/// Peer-controlled: use it for logs and rollout counts, never to authorize.
	pub fn peer_implementation(&self) -> Option<String> {
		// Cloned out, so the state is not held while the session is polled.
		let session = self.state.read().lifecycle.live()?.session.clone();
		let mut peer = std::pin::pin!(session.peer_implementation());
		match kio::Waiter::noop().poll_future(peer.as_mut()) {
			Poll::Ready(implementation) => implementation,
			Poll::Pending => None,
		}
	}

	/// Why the loop is retrying: the error that ended the last session or failed the
	/// latest dial, or `None` once a session connects.
	///
	/// Read it while the phase is [`Phase::Disconnected`]: a redial that keeps failing
	/// never changes the phase, so this is where its reason shows.
	/// The loop giving up reports through [`Connection::closed`] instead.
	pub fn failure(&self) -> Option<Error> {
		self.state.read().lifecycle.failure().cloned()
	}

	/// Snapshot statistics, transport and protocol together, or `None` while disconnected.
	pub fn snapshot(&self) -> Option<Snapshot> {
		Some(self.state.read().lifecycle.live()?.snapshot())
	}
}

/// An independent cursor over a connection's [`Observation`]s. Clones advance independently.
/// A cursor does not keep the connection alive.
#[derive(Clone)]
pub struct Watch {
	state: kio::Consumer<State>,
	revision: fn(&State) -> u64,
	seen: u64,
}

impl Watch {
	fn new(state: &kio::Consumer<State>, revision: fn(&State) -> u64) -> Self {
		Self {
			state: state.clone(),
			revision,
			seen: revision(&state.read()),
		}
	}

	/// Read the latest state and mark it seen by this cursor.
	pub fn current(&mut self) -> Observation {
		let state = self.state.read();
		self.seen = (self.revision)(&state);
		state.observation()
	}

	/// Wait for the next change and mark it seen. Changes coalesce into the latest observation.
	/// Cancelling a pending wait leaves the cursor unchanged. After the [`Phase::Closed`]
	/// observation, further waits return the terminal error.
	#[kio::wrapper]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Observation>> {
		match ready!(self.state.poll(waiter, |state| {
			let revision = (self.revision)(state);
			if revision != self.seen {
				Poll::Ready(Ok((revision, state.observation())))
			} else if state.lifecycle.is_closed() {
				Poll::Ready(Err(terminal(state)))
			} else {
				Poll::Pending
			}
		})) {
			Ok(Ok((revision, observation))) => {
				self.seen = revision;
				Poll::Ready(Ok(observation))
			}
			Ok(Err(err)) => Poll::Ready(Err(err)),
			Err(state) => Poll::Ready(Err(terminal(&state))),
		}
	}
}

impl Serving<Arc<moq_net::Session>, Error, crate::client::DialInfo> {
	fn snapshot(&self) -> Snapshot {
		Snapshot {
			stats: self.session.stats(),
			transport: self.info.transport,
			version: self.session.version(),
		}
	}
}

/// Statistics, transport and protocol sampled from the same live connection.
#[non_exhaustive]
pub struct Snapshot {
	/// Transport statistics at the time of the snapshot.
	pub stats: moq_net::session::Stats,
	/// The network transport carrying the session that supplied these statistics.
	pub transport: crate::Transport,
	/// Protocol negotiated by the connection that supplied these statistics.
	pub version: Version,
}

/// A snapshot of the session serving at [`Connection::live`], including during handover.
/// Keeping it neither holds the session open nor follows it to a replacement.
#[derive(Clone)]
#[non_exhaustive]
pub struct Live {
	/// Protocol negotiated by this session.
	pub version: Version,
	/// Network transport carrying this session.
	pub transport: crate::Transport,
	/// Our address reported by this QUIC peer, if known. The peer may lie.
	pub observed_address: Option<SocketAddr>,
	/// Server certificate chain verified against [`crate::tls::Connect`]'s trust.
	/// Absent for plaintext, insecure trust or a fingerprint fetched over plaintext.
	pub peer_identity: Option<crate::tls::PeerIdentity>,
	/// Transport statistics at the time of the snapshot.
	pub stats: moq_net::session::Stats,
	/// The peer's latched GOAWAY, also observable in one-shot mode.
	pub draining: moq_net::goaway::Consumer,
	session: Weak<moq_net::Session>,
}

impl Live {
	fn same_session(&self, other: &Self) -> bool {
		self.session.ptr_eq(&other.session)
	}

	/// Abort only the session represented by this snapshot.
	pub fn abort(&self, err: moq_net::Error) {
		if let Some(session) = self.session.upgrade() {
			session.abort(err);
		}
	}

	/// Consume directly without prior announcements or discovery. See [`moq_net::Session::consume_broadcast`].
	/// The broadcast ends with this session. Take a fresh snapshot after reconnecting.
	pub fn consume_broadcast(
		&self,
		path: impl TryInto<moq_net::Path, Error: Into<moq_net::Error>>,
	) -> Result<moq_net::broadcast::Consumer, moq_net::Error> {
		self.session
			.upgrade()
			.ok_or(moq_net::Error::Closed)?
			.consume_broadcast(path)
	}
}

/// Caller updates coalesce until the reconnect task takes them together.
struct Updates {
	/// The caller's latest accepted addresses, which the task applies when `readdress` is set.
	addrs: Addrs,
	/// `addrs` changed since the task last took it.
	readdress: bool,
	redial: bool,
}

/// Handle to a connection maintained by a background task, from an awaited [`Connecting`].
///
/// The first session is established by then. Once it ends, the task (unless reconnecting is
/// disabled, see [`crate::Client::with_reconnect`]) redials with exponential backoff. The read surface
/// mirrors [`moq_net::Session`] so a caller can treat it like a session that transparently reconnects:
/// [`live`](Self::live), [`send_bandwidth`](Self::send_bandwidth),
/// and [`recv_bandwidth`](Self::recv_bandwidth) track the live session and reset while disconnected.
/// The extra toggle a plain session doesn't have is the connection lifecycle: [`connected`](Self::connected) reads the current state synchronously,
/// [`connects`](Self::connects) counts the sessions so far, and [`Watch::changed`] waits for
/// the next change. [`closed`](Self::closed) waits for the loop to stop. Clones share the loop; it
/// stops when the last clone drops (or on an explicit [`abort`](Self::abort)).
#[derive(Clone)]
#[must_use = "dropping the Connection stops the dial; hold it for as long as you want the session"]
pub struct Connection {
	task: std::sync::Arc<Task>,
	state: kio::Consumer<State>,
	updates: kio::Shared<Updates>,
	/// The auth handle every session of the loop is built on.
	auth: moq_net::auth::Handle,
	/// The tokens every dial of the loop presents.
	tokens: moq_net::auth::Tokens,
	/// Whether caller-provided target updates use per-dial signing.
	has_dials: bool,
	/// Persistent send-bitrate estimate, fed by the loop from each live session.
	send_bandwidth: moq_net::bandwidth::Weak,
	/// Divides `send_bandwidth`, and every session the loop dials probes for its reservations.
	bandwidth: moq_net::bandwidth::Allocator,
	/// Persistent recv-bitrate estimate, fed by the loop from each live session.
	recv_bandwidth: moq_net::bandwidth::Weak,
	/// Divides `recv_bandwidth`, and every session the loop dials sends its viewers' target.
	viewers: moq_net::bandwidth::Viewers,
	/// The node id every session of the loop assigns the peer.
	peer_node: moq_net::NodeId,
}

impl std::fmt::Debug for Connection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Connection")
			.field("state", &self.monitor().state())
			.finish()
	}
}

/// A connection's first dial, from [`Client::connect`]: await it for the [`Connection`] once
/// the first session is established.
///
/// The first dial walks the peer's addresses in order. A peer's answer, such as a refused
/// credential, ends the walk with that error; a transient failure or an unusable address moves
/// on to the next one. It resolves to an error once the walk fails or the peer closes a session
/// before establishing it (the peer accepts its credential or drains it with a GOAWAY, or, on
/// moq-lite 03/04, which never answer it, it stays up 1s), and is never retried, even with
/// [`Credentials::Dials`](crate::client::Credentials::Dials): call [`Client::connect`] again. Only an established session
/// reconnects, except that a peer closing for lack of capacity ([`moq_net::Error::busy`]) is
/// redialed on the backoff until it admits the session or [`Backoff::timeout`] runs out.
///
/// Clones share the dial: dropping the last, or [`abort`](Self::abort), cancels it. The handles it exposes are the
/// [`Connection`]'s own, so tracks can reserve bandwidth and a watcher can read progress while
/// the first dial runs.
#[derive(Clone)]
#[must_use = "dropping Connecting cancels the dial; await it for the Connection"]
pub struct Connecting {
	connection: Connection,
}

impl Connecting {
	/// Snapshot the session currently serving, if the first dial has connected.
	pub fn live(&self) -> Option<Live> {
		self.connection.live()
	}

	/// Snapshot the session this connection is replacing, if a GOAWAY handover is in progress.
	pub fn predecessor(&self) -> Option<Live> {
		self.connection.predecessor()
	}

	/// Poll until the first session is established, with the [`Connection`] it serves on.
	///
	/// `Ready(Ok)` once a session is established, even if a one-shot session has already
	/// ended since. `Ready(Err)` once the loop stopped without one, as on a refused credential.
	pub fn poll_established(&self, waiter: &kio::Waiter) -> Poll<crate::Result<Connection>> {
		let res = match ready!(self.connection.state.poll(waiter, |state| match &state.lifecycle {
			Lifecycle::Connecting { .. } => Poll::Pending,
			Lifecycle::Closed(_) => Poll::Ready(stopped(state)),
			// The first session was established, whatever happened to it since.
			Lifecycle::Live(_) | Lifecycle::Offline { .. } => Poll::Ready(Ok(())),
		})) {
			Ok(res) => res,
			Err(state) => stopped(&state),
		};
		Poll::Ready(res.map(|()| self.connection.clone()))
	}

	/// Stop the loop now, for every clone, closing a session already established with `err`;
	/// see [`Connection::abort`]. Awaiting a clone then returns [`Error::Stopped`] if no session
	/// was established.
	pub fn abort(&self, err: moq_net::Error) {
		self.connection.abort(err);
	}

	/// Stop the loop for every clone, closing an established session as
	/// [`Connection::close`] does. A dial still running just stops: a session published before
	/// the close is drained, and one that establishes after it is aborted, never published,
	/// since both are decided under one lock.
	pub async fn close(&self) -> crate::Result<()> {
		self.connection.clone().close().await
	}

	/// Stop the loop for every clone, draining an established session as [`Connection::drain`]
	/// does. A dial still running just stops, decided under the same lock as
	/// [`close`](Self::close): a session published before the drain gets its GOAWAY, and one
	/// that establishes after it is aborted, never published.
	pub async fn drain(&self, timeout: Duration) -> crate::Result<()> {
		self.connection.clone().drain(timeout).await
	}

	/// Stop the reconnect loop and prepare a drain, capturing the live and predecessor snapshots
	/// under the same lock as the stop decision. Inspect the snapshots before awaiting
	/// [`Drain::finish`].
	pub fn start_drain(&self, timeout: Duration) -> Drain {
		self.connection.clone().drain_start(timeout)
	}

	/// See [`Connection::hold`].
	pub fn hold(&self) -> Hold {
		self.connection.hold()
	}

	/// Observe the first dial's progress, and the connection's after it.
	pub fn monitor(&self) -> Monitor {
		self.connection.monitor()
	}

	/// Returns the node id every session of the connection assigns the peer; see
	/// [`Connection::peer_node`].
	pub fn peer_node(&self) -> moq_net::NodeId {
		self.connection.peer_node()
	}

	/// See [`Connection::allocator`].
	pub fn allocator(&self) -> moq_net::bandwidth::Allocator {
		self.connection.allocator()
	}

	/// See [`Connection::send_bandwidth`].
	pub fn send_bandwidth(&self) -> BandwidthConsumer {
		self.connection.send_bandwidth()
	}

	/// See [`Connection::recv_bandwidth`].
	pub fn recv_bandwidth(&self) -> BandwidthConsumer {
		self.connection.recv_bandwidth()
	}

	/// See [`Connection::viewers`].
	pub fn viewers(&self) -> moq_net::bandwidth::Viewers {
		self.connection.viewers()
	}

	/// See [`Connection::tokens`].
	pub fn tokens(&self) -> moq_net::auth::Tokens {
		self.connection.tokens()
	}

	/// See [`Connection::auth`].
	pub fn auth(&self) -> moq_net::auth::Handle {
		self.connection.auth()
	}

	/// Replace the addresses being dialed; see [`Connection::set_addrs`].
	pub fn set_addrs(&self, addrs: impl Into<Addrs>) -> crate::Result<()> {
		self.connection.set_addrs(addrs)
	}
}

impl kio::Task for Connecting {
	type Output = crate::Result<Connection>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_established(waiter)
	}
}

impl std::future::IntoFuture for Connecting {
	type Output = crate::Result<Connection>;
	type IntoFuture = kio::Pending<Self>;

	fn into_future(self) -> Self::IntoFuture {
		kio::Pending::new(self)
	}
}

/// The connection loop, shared by every [`Connection`] clone and aborted when the
/// last one drops.
struct Task {
	handle: Detached,
	/// The loop's resources, which a graceful close retains while its sessions drain.
	running: std::sync::Weak<Shared>,
	closed: CloseGuard,
	/// How many [`Hold`]s keep a drained session open while it is idle.
	holds: kio::Producer<usize>,
}

/// Ready once no [`Hold`] is left and `idle` is ready, checked under the hold count's
/// lock so a [`Hold`] taken meanwhile waits for the decision instead of slipping past it.
fn poll_released(
	holds: &kio::Consumer<usize>,
	waiter: &kio::Waiter,
	idle: impl FnOnce(&kio::Waiter) -> Poll<()>,
) -> Poll<()> {
	let mut idle = Some(idle);
	match holds.poll(waiter, |count| match **count {
		0 => idle.take().expect("polled once")(waiter),
		_ => Poll::Pending,
	}) {
		Poll::Ready(Ok(())) => Poll::Ready(()),
		// Every Hold keeps the count open, so a closed one has none left.
		Poll::Ready(Err(_)) => idle.map_or(Poll::Pending, |idle| idle(waiter)),
		Poll::Pending => Poll::Pending,
	}
}

/// Keeps a [`Connection::drain`] from closing its idle session until this drops.
///
/// From [`Connection::hold`]. The drain still closes the session at its timeout.
#[must_use = "the drain may close the idle session once this drops"]
pub struct Hold {
	holds: kio::Producer<usize>,
}

/// A stopped connection whose captured sessions are still being drained.
///
/// The snapshots are taken atomically with stopping the reconnect loop. This lets a caller revoke
/// a session immediately without a reconnect publication racing between inspection and stop.
#[must_use = "call finish() to complete the drain"]
pub struct Drain {
	live: Option<Live>,
	predecessor: Option<Live>,
	session: Option<moq_net::Session>,
	predecessor_session: Option<(moq_net::Session, kio::clock::Instant)>,
	holds: kio::Consumer<usize>,
	deadline: kio::clock::Instant,
	timeout: Duration,
	running: Option<Arc<Shared>>,
}

impl Drain {
	/// The session snapshot that was serving when the loop stopped.
	pub fn live_snapshot(&self) -> Option<&Live> {
		self.live.as_ref()
	}

	/// The session snapshot draining behind the serving replacement, if any.
	pub fn predecessor_snapshot(&self) -> Option<&Live> {
		match (&self.live, &self.predecessor) {
			(Some(live), Some(predecessor)) if live.same_session(predecessor) => None,
			_ => self.predecessor.as_ref(),
		}
	}

	/// Finish the GOAWAY drain and release the stopped connection's resources.
	pub async fn finish(mut self) -> crate::Result<()> {
		let holds = &self.holds;
		let timeout = self.timeout;
		let deadline = self.deadline;
		let session = async move {
			let Some(session) = self.session.take() else {
				return Ok(());
			};
			if let Err(err) = session.goaway(moq_net::goaway::Goaway::new().with_timeout(Some(timeout))) {
				tracing::warn!(%err, "failed to drain session");
			}
			let abort = session.clone();
			tokio::select! {
				biased;
				_ = session.closed() => Ok(()),
				() = kio::clock::sleep_until(deadline) => {
					abort.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
					session.closed().await;
					Err(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout))
				}
				() = kio::wait(|waiter| poll_released(holds, waiter, |waiter| session.poll_idle(waiter))) => {
					tracing::debug!("drained session carries nothing; closing");
					close_by(session, deadline).await
				}
			}
		};
		let predecessor = close_predecessor(self.predecessor_session.take());
		let (session, predecessor) = crate::runtime::scope(async { tokio::join!(session, predecessor) }).await;
		drop(self.running.take());
		Ok(session.and(predecessor)?)
	}
}

impl Drop for Hold {
	fn drop(&mut self) {
		if let Ok(mut holds) = self.holds.write() {
			*holds -= 1;
		}
	}
}

/// Serializes [`Connection::abort`] and [`Connection::close`] against the loop publishing a fresh session.
///
/// Aborting the task doesn't interrupt it before its next yield, so a redial
/// completing in that window would otherwise hand [`Shared::connected`] a session
/// that `abort` had already looked for and missed, and it would be closed by the
/// refcount drop instead of carrying the caller's error code to the peer. Both
/// sides take this lock around their `state` access, so the session is either
/// published before the close is recorded or refused after it.
pub(crate) type CloseGuard = std::sync::Arc<std::sync::Mutex<CloseState>>;

pub(crate) enum CloseState {
	// Only this loop's connections on a shared listener. Leave other dials
	// on the same client running when a drain interrupts a pending SETUP.
	Open(Vec<crate::quic::driver::connection::Watch>),
	Closed(moq_net::Error),
}

impl Default for CloseState {
	fn default() -> Self {
		Self::Open(Vec::new())
	}
}

impl CloseState {
	pub(crate) fn dialed(&mut self, dial: crate::quic::driver::connection::Watch) {
		match self {
			Self::Open(dials) => {
				dials.retain(|dial| dial.is_live());
				dials.push(dial);
			}
			Self::Closed(_) => drop(dial.close(crate::quic::driver::VarInt::from_u32(0), "client shutdown")),
		}
	}
}

impl Connecting {
	pub(crate) fn new(client: Client, addrs: Addrs) -> Self {
		Self {
			connection: Connection::new(client, addrs),
		}
	}
}

impl Connection {
	fn new(mut client: Client, addrs: Addrs) -> Self {
		let updates = kio::Shared::new(Updates {
			addrs: addrs.clone(),
			readdress: false,
			redial: false,
		});
		let pending = updates.clone();
		let producer = kio::Producer::<State>::default();
		let state = producer.consume();
		let (fixed, dials) = match &client.credentials {
			crate::client::Credentials::Tokens(tokens) => (tokens.clone(), None),
			crate::client::Credentials::Setup(token) => {
				client.moq = client.moq.clone().with_token(token.clone());
				(Vec::new(), None)
			}
			crate::client::Credentials::Dials(dials) => (Vec::new(), Some(dials.clone())),
		};
		let has_dials = dials.is_some();
		let tokens = moq_net::auth::Tokens::new(fixed);
		let auth = tokens.handle();
		// Built before the task, so dials it takes close with it even if the task never runs.
		let policy = Self::policy(&client, &addrs, &tokens, dials);

		// The loop feeds these across every reconnect, so a consumer's handle survives session churn
		// (unlike a session's own bandwidth consumer, which dies with the session).
		let send_bw = BandwidthProducer::new();
		let recv_bw = BandwidthProducer::new();
		let send_bandwidth = send_bw.weak();
		let recv_bandwidth = recv_bw.weak();
		// Holds the estimate passively: only its reservations request it.
		let bandwidth =
			(client.allocator.take()).unwrap_or_else(|| moq_net::bandwidth::Allocator::new(send_bandwidth.consume()));
		let viewers = moq_net::bandwidth::Viewers::new(recv_bandwidth.clone());
		client.moq = client.moq.with_allocator(bandwidth.clone());
		let client = client.with_viewers(viewers.clone());
		// Every session of one connection reaches the same peer, so they share one hop: a
		// route one learned is then never another's to announce, such as a successor's
		// grant check judging what its draining predecessor learned.
		let peer_node = client.peer_node.unwrap_or_else(moq_net::NodeId::random);
		let mut client = client.with_peer_node(peer_node);

		let closed: CloseGuard = Default::default();
		if let Some(quic) = &mut client.quic {
			quic.owner = Some(closed.clone());
		}
		let task_closed = closed.clone();
		// Own final-state publication before spawning: aborting an unpolled task
		// must still drop Shared and publish its terminal revision.
		let shared = Shared {
			state: producer,
			send_bw,
			recv_bw,
			closed: task_closed,
			auth: auth.clone(),
		};

		let running = std::sync::Arc::new(shared);
		let task_running = std::sync::Arc::downgrade(&running);
		let task = Detached::spawn(async move {
			let shared = &*running;
			let reconnect = !matches!(client.policy.mode, moq_net::reconnect::Mode::Once);
			// Isolated inside `shared`, so a panic still records a terminal error
			// instead of closing the channels as if the caller had stopped it.
			let res = crate::panic::isolate(Self::run(shared, client, policy, addrs, pending))
				.await
				.unwrap_or(Err(Error::Panic));
			if let Err(err) = res {
				// In one-shot mode the session ending is the expected lifecycle, and
				// its close reason arrives here; don't dress it up as a loop failure.
				match reconnect {
					true => tracing::error!(%err, "connection loop exited"),
					false => tracing::info!(%err, "connection closed"),
				}
				shared.end(Some(err));
			}
			// A graceful close may retain these producers until its sessions finish draining.
		});
		Self {
			task: std::sync::Arc::new(Task {
				handle: task,
				running: task_running,
				closed,
				holds: kio::Producer::default(),
			}),
			state,
			updates,
			auth,
			tokens,
			has_dials,
			send_bandwidth,
			recv_bandwidth,
			bandwidth,
			viewers,
			peer_node,
		}
	}

	/// Stop the loop now, for every clone, closing the live session with `err`.
	///
	/// `err` is the code the peer sees. Locally this is still a deliberate stop, so
	/// [`closed`](Self::closed) reports `Ok` rather than `err`.
	///
	/// Aborting the task is not enough on its own: it drops the loop's producer, but
	/// the final state stays readable through every surviving handle, and the session
	/// clone parked in it would hold the transport open until the last one went away.
	/// Closing the session here is what makes "stop now" mean it, and closing it with
	/// `err` is what carries the code to the peer, since the drop path only ever
	/// sends a bare `Cancel`.
	pub fn abort(&self, err: moq_net::Error) {
		// Record the close and take the session under one lock, so a redial landing
		// in the abort window is refused rather than parked: see [`CloseGuard`].
		let session = {
			let mut closed = self.task.closed.lock().unwrap();
			*closed = CloseState::Closed(err.clone());
			self.state.read().lifecycle.live().map(|live| live.session.clone())
		};
		if let Some(session) = session {
			session.abort(err);
		}
		self.task.handle.abort();
	}

	/// Replace the addresses this connection dials, such as after a discovery refresh, keeping its
	/// credentials, bandwidth reservations, and live session.
	///
	/// The live session stays while `addrs` still lists its address, or the one whose peer
	/// redirected it there. Otherwise it serves until a session at one of the new addresses
	/// replaces it. [`Client::with_target_switch`] can also move it to a newly preferred address.
	/// With no live session, the new addresses are dialed at once.
	///
	/// A [pinned](crate::connect::Addr::pinned) address is the same one only with the same socket
	/// addresses in the same order, so sort those a resolver returns. Setting the current list
	/// again does nothing. A caller-configured URL carrying `?jwt=` is rejected when this
	/// connection presents non-empty tokens or uses per-dial signing. The current addresses and
	/// live session remain unchanged, and the error is [`Error::UrlJwtWithTokens`]. Tokens set
	/// right after an accepted update can still refuse it before it applies, which logs a warning
	/// and keeps the addresses in use.
	pub fn set_addrs(&self, addrs: impl Into<Addrs>) -> crate::Result<()> {
		let addrs = addrs.into();
		let mut updates = self.updates.lock();
		if updates.addrs == addrs {
			return Ok(());
		}
		if (self.has_dials || !self.tokens.is_empty())
			&& addrs.as_slice().iter().any(|addr| moq_net::auth::has_jwt(addr.url()))
		{
			return Err(Error::UrlJwtWithTokens);
		}
		updates.addrs = addrs;
		updates.readdress = true;
		Ok(())
	}

	/// Request a fresh dial for every clone, for example after a network or credential change.
	/// Wakes backoff or restarts a pending dial. A serving session hands over to its replacement
	/// under the normal drain and pacing rules. Calls coalesce until processed. Does nothing
	/// in one-shot mode or once the loop has stopped.
	pub fn redial(&self) {
		self.updates.lock().redial = true;
	}

	/// Stop the loop for every clone, closing the live session (and any predecessor
	/// still finishing after a GOAWAY) after draining its queued data.
	/// Tokens stay presented until both sessions finish draining.
	///
	/// See [`moq_net::Session::close`]: lite-05 and newer wait for the subscriber to
	/// receive finished tracks' tails; older Lite versions and IETF wait only for
	/// transport ACKs. Announcements are withdrawn first, bounded by a one second deadline
	/// (or a predecessor's remaining handover window, if sooner). Call this before
	/// [`Client::close`], which closes the transport without waiting. Returns `Ok`
	/// when nothing was live, and a session's error if it did not drain.
	pub async fn close(self) -> crate::Result<()> {
		self.end(|session, predecessor| {
			let session = async move {
				match session {
					Some(session) => session.close().await,
					None => Ok(()),
				}
			};
			(session, predecessor)
		})
		.await
	}

	/// Keep a [`drain`](Self::drain) from closing the session for carrying nothing
	/// until the returned guard drops, such as while the session still announces
	/// broadcasts whose publishers have yet to move elsewhere.
	pub fn hold(&self) -> Hold {
		let holds = self.task.holds.clone();
		if let Ok(mut count) = holds.write() {
			*count += 1;
		}
		Hold { holds }
	}

	/// Stop the loop for every clone and drain the live session with an empty-URI
	/// GOAWAY ("reconnect to me"), until the peer closes it or it carries no
	/// subscription or fetch ([`moq_net::Session::idle`]) and no [`Hold`] is left,
	/// when this side closes it as [`close`](Self::close) does. A peer relay never
	/// closes it on its own: it ranks the session's routes as draining, below every eligible
	/// route of their claim that is not, and keeps serving it, so its readers can move to another
	/// route and the session go idle; with no such route, they stay until `timeout`.
	///
	/// At `timeout` the session is closed with [`moq_net::SessionError::GoawayTimeout`] on
	/// this side's own timer, so a peer stalling the GOAWAY's write, or still reading
	/// through the session, cannot hold it open. A predecessor still finishing a
	/// handover closes as in [`close`](Self::close), aborted by `timeout` if its
	/// handover deadline is later, unless no replacement has connected yet and it is
	/// the session that serves. Tokens stay presented until both end. Returns `Ok`
	/// when nothing was live or the peer left before `timeout`, whatever its close
	/// code, the close's result when the session went idle first, and
	/// [`moq_net::SessionError::GoawayTimeout`] when `timeout` closed the session.
	pub async fn drain(self, timeout: Duration) -> crate::Result<()> {
		self.drain_start(timeout).finish().await
	}

	/// Stop the loop and capture its live and predecessor snapshots atomically before draining.
	pub fn start_drain(self, timeout: Duration) -> Drain {
		self.drain_start(timeout)
	}

	/// Stop the loop and capture its sessions and snapshots under one lock.
	fn drain_start(self, timeout: Duration) -> Drain {
		let running = self.task.running.upgrade();
		let holds = self.task.holds.consume();
		let (live, predecessor, session, predecessor_session) = self.stop_with_snapshots();
		let deadline = kio::clock::now().saturating_add(timeout);
		Drain {
			live,
			predecessor,
			session,
			predecessor_session: predecessor_session.map(|(session, handover)| (session, handover.min(deadline))),
			holds,
			deadline,
			timeout,
			running,
		}
	}

	/// [`stop`](Self::stop) the loop, then run `end`'s close of the live session beside the
	/// predecessor it returns, closed by its deadline. Tokens stay presented until both finish.
	async fn end<F>(
		self,
		end: impl FnOnce(
			Option<moq_net::Session>,
			Option<(moq_net::Session, kio::clock::Instant)>,
		) -> (F, Option<(moq_net::Session, kio::clock::Instant)>),
	) -> crate::Result<()>
	where
		F: Future<Output = Result<(), moq_net::Error>>,
	{
		// Abort stops redials, but the sessions still need their token grants until
		// the drain completes. Dropping this owner also ends auth if the close is cancelled.
		let running = self.task.running.upgrade();
		let (session, predecessor) = self.stop();
		let (session, predecessor) = end(session, predecessor);
		let (session, predecessor) =
			crate::runtime::scope(async { tokio::join!(session, close_predecessor(predecessor)) }).await;
		drop(running);
		Ok(session.and(predecessor)?)
	}

	/// Refuse redials for every clone and stop the loop, returning the live session
	/// and any predecessor finishing a handover beside it, with its deadline. While it
	/// has no replacement, the predecessor is the live session itself.
	fn stop(
		&self,
	) -> (
		Option<moq_net::Session>,
		Option<(moq_net::Session, kio::clock::Instant)>,
	) {
		// Refuse redials and take the sessions under one lock: see [`CloseGuard`].
		let (_, _, session, predecessor) = self.stop_with_snapshots();
		(session, predecessor)
	}

	fn stop_with_snapshots(&self) -> StopSnapshots {
		let taken = {
			let mut closed = self.task.closed.lock().unwrap();
			let previous = std::mem::replace(
				&mut *closed,
				CloseState::Closed(moq_net::Error::Stream(moq_net::StreamError::Cancel)),
			);
			let state = self.state.read();
			let live_snapshot = state.lifecycle.live().map(|live| Live {
				version: live.session.version(),
				transport: live.info.transport,
				stats: live.session.stats(),
				observed_address: live.observed_address,
				peer_identity: live.info.identity.clone(),
				draining: live.session.draining(),
				session: Arc::downgrade(&live.session),
			});
			let session = state.lifecycle.live().map(|live| (*live.session).clone());
			let predecessor_snapshot = state.lifecycle.predecessor().map(|predecessor| Live {
				version: predecessor.session.version(),
				transport: predecessor.info.transport,
				stats: predecessor.session.stats(),
				observed_address: None,
				peer_identity: predecessor.info.identity.clone(),
				draining: predecessor.session.draining(),
				session: Arc::downgrade(&predecessor.session),
			});
			let predecessor = state
				.lifecycle
				.predecessor()
				// One that still serves closes as the live session: its handover runs only while a
				// replacement serves, so its deadline says nothing, and may be past.
				.filter(|predecessor| session.as_ref() != Some(predecessor.session.as_ref()))
				.map(|predecessor| ((*predecessor.session).clone(), predecessor.deadline));
			// A published session owns its graceful close. With no session to
			// drain, issue the transport close before abort drops a pending SETUP.
			if session.is_none()
				&& predecessor.is_none()
				&& let CloseState::Open(dials) = previous
			{
				for dial in dials {
					drop(dial.close(crate::quic::driver::VarInt::from_u32(0), "client shutdown"));
				}
			}
			(live_snapshot, predecessor_snapshot, session, predecessor)
		};
		self.task.handle.abort();
		taken
	}

	/// moq-net's policy for `client` dialing `addrs`, presenting `tokens` or the client's dials,
	/// which it takes: they serve one connection.
	fn policy(
		client: &Client,
		addrs: &Addrs,
		tokens: &moq_net::auth::Tokens,
		dials: Option<Dials>,
	) -> crate::Result<moq_net::Reconnect<crate::connect::Addr, Error>> {
		let policy = moq_net::Reconnect::new(
			client.policy,
			addrs.as_slice().to_vec(),
			tokens.clone(),
			kio::clock::now(),
		)
		.map_err(|_| Error::BackoffHealthy)?
		.with_target_switch(client.target_switch);
		Ok(match dials {
			Some(dials) => policy.with_dials(dials),
			None => policy,
		})
	}

	/// Drive moq-net's policy: dial each attempt it asks for and publish what it does.
	async fn run(
		shared: &Shared,
		mut client: Client,
		policy: crate::Result<moq_net::Reconnect<crate::connect::Addr, Error>>,
		// The addresses `policy` holds, which a refused update falls back to.
		mut applied: Addrs,
		updates: kio::Shared<Updates>,
	) -> crate::Result<()> {
		// What failed in the dial in flight, for the error if it runs out its deadline.
		let record = crate::failover::Record::default();
		let mut policy = policy?.with_expired({
			let record = record.clone();
			move |failure| Error::expired(failure, record.take())
		});
		// The dial in flight, and the address it was asked for. It owns its client, so a
		// fresh port can replace the loop's between walks.
		let mut dial: Option<(url::Url, std::pin::Pin<Box<Handshake>>)> = None;
		// The QUIC probe in flight while the live session runs on the WebSocket fallback, and
		// the address whose race that fallback won, which its end makes QUIC's again.
		let (mut probe, mut fallback): (Option<Probing>, Option<url::Url>) = (None, None);
		// Mirrors the estimates of the session serving, which one we left does until its
		// replacement establishes.
		let mut forward: Option<(moq_net::Session, Forward)> = None;
		// Seed the last published address whenever the serving transport changes, including
		// restoration of a predecessor. A weak watch cannot prolong a session.
		let mut address: Option<(crate::quic::driver::connection::Watch, Option<SocketAddr>)> = None;
		// The transport and server identity of the connected session the policy has yet to
		// establish, published only once it does, so a refused session never shows as connected.
		let mut pending = None;
		let mut timer: Option<kio::clock::Sleep> = None;
		// Whether a dial failed since the last session, which tells a failed walk from a
		// session that ended too soon.
		let mut dial_failed = false;

		loop {
			let action = kio::wait(|waiter| {
				loop {
					if let Poll::Ready(mut pending) = updates.poll(waiter, |updates| {
						if updates.readdress || updates.redial {
							Poll::Ready(())
						} else {
							Poll::Pending
						}
					}) {
						let redial = std::mem::take(&mut pending.redial);
						let addrs = std::mem::take(&mut pending.readdress).then(|| pending.addrs.clone());
						drop(pending);
						if let Some(addrs) = addrs {
							match policy.set_targets(addrs.as_slice().to_vec()) {
								Ok(()) => applied = addrs,
								// Tokens set since `set_addrs` accepted these. The policy changed nothing,
								// so the session serves on.
								Err(err) => {
									tracing::warn!(%err, "refused an address update; keeping the current addresses");
									let mut updates = updates.lock();
									// A newer update stands on its own.
									if !updates.readdress {
										updates.addrs = applied.clone();
									}
								}
							}
						}
						if redial {
							policy.redial();
						}
						// Abandon a superseded attempt before polling its completion again.
						match policy.poll(kio::clock::now(), waiter) {
							Action::Wait(_) => continue,
							action => return Poll::Ready(action),
						}
					}
					if let Some((_, attempt)) = dial.as_mut()
						&& let Poll::Ready(res) = waiter.poll_future(attempt.as_mut())
					{
						let (url, _) = dial.take().expect("polled above");
						match res {
							Ok(crate::client::Dialed { session, info }) => {
								let transport = info.transport;
								tracing::info!(peer = %Endpoint(&url), %transport, "connected");
								dial_failed = false;
								pending = Some(info);
								policy.connected(kio::clock::now(), session);
								if client.on_fallback(&url, transport) {
									policy.fallback(kio::clock::now());
									fallback = Some(url);
								}
							}
							Err(err) => {
								dial_failed = true;
								match err.connect_error() {
									// The peer refused the credential this dial carried, which answers it.
									Some(_) => {
										let refusal = auth_error(&err);
										policy.refused(kio::clock::now(), err, refusal);
									}
									None => {
										let verdict = verdict(&client, &url, &err);
										policy.failed(kio::clock::now(), err, verdict);
									}
								}
							}
						}
					}
					if let Some((_, attempt)) = probe.as_mut()
						&& let Poll::Ready(res) = waiter.poll_future(attempt.as_mut())
					{
						let (url, _) = probe.take().expect("polled above");
						// Reaching QUIC moves the policy off the fallback, making the handshake
						// over it the dial in flight.
						match res {
							Ok(handshake) => {
								if policy.probed(kio::clock::now(), Ok(())) {
									tracing::info!(peer = %Endpoint(&url), "QUIC reachable again; leaving the WebSocket fallback");
									// The last dial's failures are not this handshake's.
									record.take();
									dial = Some((url, handshake));
								}
							}
							Err(err) => {
								policy.probed(kio::clock::now(), Err(err));
							}
						}
					}
					if let Some((session, forward)) = &mut forward {
						forward.poll(shared, session, waiter);
					}

					if let Some((watch, previous)) = &mut address {
						while let Poll::Ready(update) = watch.poll_observed_address(waiter, *previous) {
							let Some(addr) = update else {
								address = None;
								break;
							};
							*previous = Some(addr);
							if let Ok(mut state) = shared.state.write()
								&& let Lifecycle::Live(live) = &mut state.lifecycle
							{
								live.observed_address = Some(addr);
								state.address_updates += 1;
							}
						}
					}

					let at = match policy.poll(kio::clock::now(), waiter) {
						Action::Wait(Some(at)) => at,
						Action::Wait(None) => return Poll::Pending,
						action => return Poll::Ready(action),
					};
					let sleep = timer.get_or_insert_with(|| kio::clock::sleep_until(at));
					if sleep.deadline() != at {
						sleep.reset(at);
					}
					if waiter.poll_future(std::pin::Pin::new(sleep)).is_pending() {
						return Poll::Pending;
					}
				}
			})
			.await;

			// A dial can complete between queued actions. Forget a fallback only
			// when its session is gone: Offline(None) can belong to an earlier one.
			if policy.session().is_none() {
				left_fallback(&mut probe, &mut fallback);
			}
			match action {
				Action::Dial(attempt) => {
					let url = attempt.target().url().clone();
					let client = client.clone();
					record.take();
					let record = record.clone();
					dial = Some((url, Box::pin(async move { client.dial(attempt, &record).await })));
				}
				Action::Established(session) => {
					if let Some(info) = pending.take() {
						let handover = policy.predecessor().map(|(_, deadline)| deadline);
						shared.connected(&session, info, handover);
						address = shared.address_watch();
						forward = Some((*session, Forward::default()));
					}
				}
				// The policy already counted the timeout. Dropping the dial cancels it.
				Action::Abandon => {
					if dial.is_some() {
						dial_failed = true;
					}
					dial = None;
					probe = None;
				}
				Action::Probe(attempt) => {
					let url = attempt.target().url().clone();
					let client = client.clone();
					probe = Some((url, Box::pin(async move { client.probe(attempt).await })));
				}
				Action::Migrating => {
					// One write publishes the predecessor with this status, so a close woken by
					// it finds the predecessor and honors its handover deadline.
					if let Some((session, deadline)) = policy.predecessor() {
						// Its replacement closed, so it serves again. Dropped first, so nothing
						// mirrors the closed session over it.
						if forward.as_ref().is_some_and(|(serving, _)| serving != session) {
							forward = Some((session.clone(), Forward::default()));
						}
						shared.migrating(session, deadline);
						address = shared.address_watch();
					}
				}
				Action::Retired => {
					// Unless it was the one serving, whose estimates end with it.
					let left = policy.predecessor().map(|(session, _)| session);
					forward = forward.filter(|(serving, _)| policy.session() == Some(serving) || left == Some(serving));
					shared.retired();
					address = shared.address_watch();
				}
				Action::Offline(Some(failure)) => {
					forward = None;
					address = None;
					shared.offline(failure);
				}
				// Retired already disconnected the serving predecessor atomically.
				Action::Offline(None) => {}
				Action::Retrying(err) => {
					shared.retrying(&err);
					// A failed walk of a QUIC peer: a NAT or path that wedged its flow drops every
					// later packet on it too, so the next walk leaves from another. A failure that
					// was transient costs only the new port.
					if std::mem::take(&mut dial_failed)
						&& policy.targets().iter().any(|addr| quic_scheme(addr.url()))
						&& let Err(err) = client.fresh_port()
					{
						// The old flow may have recovered, so dial it anyway; the next failed walk
						// retries the allocation.
						tracing::warn!(%err, "no fresh UDP port; redialing from the old one");
					}
				}
				// The terminal snapshot does the offline bookkeeping, so a watcher never sees a
				// `Disconnected` the loop will not redial from.
				Action::Done(res) => return res,
				Action::Wait(_) => unreachable!("handled while polling"),
			}
		}
	}

	/// Whether a session is serving and no GOAWAY is migrating it, as [`Phase::Connected`].
	///
	/// [`Watch::changed`] waits for the next change instead.
	pub fn connected(&self) -> bool {
		matches!(&self.state.read().lifecycle, Lifecycle::Live(live) if live.migrating.is_none())
	}

	/// How many sessions have been live on this handle: 1 after the first connect,
	/// one more per reconnect (and per GOAWAY migration, which is a new session too).
	///
	/// Advanced in the same write that publishes [`Phase::Connected`], so reading
	/// after a `Connected` phase never returns a stale count. Never zero on a
	/// [`Connecting`] that resolved.
	pub fn connects(&self) -> u64 {
		self.state.read().connects
	}

	/// Returns the node id every session of this connection assigns the peer, the same
	/// across reconnects; see [`moq_net::Session::peer_node`].
	///
	/// It is the node from [`Client::with_peer_node`], else one drawn at random for this
	/// connection. Routes the peer announces report it from
	/// [`moq_net::origin::RouteInfo::peer_node`] when the subscriber origin is a
	/// [`moq_net::origin::Link::Peer`] or [`moq_net::origin::Link::Upstream`] handle.
	pub fn peer_node(&self) -> moq_net::NodeId {
		self.peer_node
	}

	/// Sample the serving session under one lock, or return `None` while disconnected.
	/// During migration this is the old session until its replacement serves.
	pub fn live(&self) -> Option<Live> {
		let state = self.state.read();
		let live = state.lifecycle.live()?;
		let Snapshot {
			version,
			transport,
			stats,
		} = live.snapshot();
		Some(Live {
			version,
			transport,
			stats,
			observed_address: live.observed_address,
			peer_identity: live.info.identity.clone(),
			draining: live.session.draining(),
			session: Arc::downgrade(&live.session),
		})
	}

	/// Snapshot the session draining behind the live replacement, if any.
	pub fn predecessor(&self) -> Option<Live> {
		let state = self.state.read();
		let predecessor = state.lifecycle.predecessor()?;
		if state
			.lifecycle
			.live()
			.is_some_and(|live| Arc::ptr_eq(&live.session, &predecessor.session))
		{
			return None;
		}
		Some(Live {
			version: predecessor.session.version(),
			transport: predecessor.info.transport,
			stats: predecessor.session.stats(),
			observed_address: None,
			peer_identity: predecessor.info.identity.clone(),
			draining: predecessor.session.draining(),
			session: Arc::downgrade(&predecessor.session),
		})
	}

	/// A consumer for the live session's estimated send bitrate, mirroring
	/// [`moq_net::Session::send_bandwidth`].
	///
	/// Unlike the session's, this handle is persistent: the reconnect loop forwards each session's
	/// estimate into it, so it survives reconnects. Its value is `None` while disconnected or when the
	/// backend has no estimate, and is already set when a watcher holding it sees the connect.
	///
	/// Holding it (or a reservation on [`allocator`](Self::allocator)) is what makes the live
	/// session sample its transport, like holding the session's own. A handle taken while nothing
	/// else held one reads `None` until the loop forwards the live estimate.
	pub fn send_bandwidth(&self) -> BandwidthConsumer {
		self.send_bandwidth.consume()
	}

	/// Divides [`send_bandwidth`](Self::send_bandwidth) among this connection's senders,
	/// mirroring [`moq_net::Session::allocator`].
	///
	/// Persistent like the estimate: every session the loop dials probes for these
	/// reservations, so they survive reconnects. Reservations report `None` while
	/// disconnected, telling a sender to hold its rate. It is
	/// [`Client::with_allocator`](crate::Client::with_allocator)'s when the client was given one.
	pub fn allocator(&self) -> moq_net::bandwidth::Allocator {
		self.bandwidth.clone()
	}

	/// A consumer for the live session's estimated receive bitrate, mirroring
	/// [`moq_net::Session::recv_bandwidth`]. Persistent across reconnects like
	/// [`send_bandwidth`](Self::send_bandwidth); `None` while disconnected or unavailable.
	pub fn recv_bandwidth(&self) -> BandwidthConsumer {
		self.recv_bandwidth.consume()
	}

	/// Divides [`recv_bandwidth`](Self::recv_bandwidth) among the broadcasts watched over
	/// this connection, mirroring [`moq_net::Session::viewers`].
	///
	/// Persistent like the estimate: every session the loop dials sends these viewers'
	/// target, so they survive reconnects. Viewers report `None` while disconnected.
	pub fn viewers(&self) -> moq_net::bandwidth::Viewers {
		self.viewers.clone()
	}

	/// Resolves once the connection loop stops: an error if it permanently gave up (reconnect
	/// timeout exceeded, an auth rejection, or the session ending in one-shot mode), `Ok(())` if
	/// stopped by dropping the handle.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<crate::Result<()>> {
		let err = match ready!(self.state.poll(waiter, |state| match &state.lifecycle {
			Lifecycle::Closed(err) => Poll::Ready(err.clone()),
			_ => Poll::Pending,
		})) {
			Ok(err) => err,
			Err(state) => match &state.lifecycle {
				Lifecycle::Closed(err) => err.clone(),
				_ => unreachable!("the loop closes its lifecycle before its channel"),
			},
		};
		Poll::Ready(err.map_or(Ok(()), Err))
	}

	/// The auth handle every session of this connection is built on: its tokens are
	/// presented on each reconnect, so a route naming one keeps it, and its grant follows
	/// the live session. It ends with the connection: the abort's or [`Error::MoqNet`]'s
	/// error, `moq_net::Error::Stream(StreamError::Unauthorized)` for a rejection, [`moq_net::Error::Transport`]
	/// for any other failure, or [`moq_net::Error::Closed`] for a stop. Never
	/// `moq_net::Error::Stream(StreamError::Cancel)`, which a token reads as its peer ending the grant cleanly.
	/// Aborting it ends the connection at its next reconnect, with the abort's error.
	pub fn auth(&self) -> moq_net::auth::Handle {
		self.auth.clone()
	}

	/// The tokens every dial of this connection presents, seeded from
	/// [`Credentials::Tokens`](crate::client::Credentials::Tokens) and empty otherwise. Set new ones before the old
	/// ones expire, and read the peer's answer from them. With
	/// [`Credentials::Dials`](crate::client::Credentials::Dials), each dial supplies its own tokens
	/// and [`set`](moq_net::auth::Tokens::set) does nothing.
	pub fn tokens(&self) -> moq_net::auth::Tokens {
		self.tokens.clone()
	}

	/// Observe the connection's statistics and presence across reconnects.
	///
	/// The handle keeps working across reconnects without keeping the connection loop alive.
	pub fn monitor(&self) -> Monitor {
		Monitor {
			state: self.state.clone(),
			last_presence: State::default().presence(),
		}
	}
}

type StopSnapshots = (
	Option<Live>,
	Option<Live>,
	Option<moq_net::Session>,
	Option<(moq_net::Session, kio::clock::Instant)>,
);

/// A dial in flight.
pub(crate) type Handshake = dyn Future<Output = crate::Result<crate::client::Dialed>> + Send;

/// A QUIC probe in flight, resolving to the MoQ handshake to finish over what it reached.
type Probe = dyn Future<Output = crate::Result<std::pin::Pin<Box<Handshake>>>> + Send;

/// The address a probe dials, and the probe in flight.
type Probing = (url::Url, std::pin::Pin<Box<Probe>>);

/// The live session left the WebSocket fallback: stop probing, and give QUIC its head start
/// on the next race, since the outage that lost the last one may be over.
fn left_fallback(probe: &mut Option<Probing>, fallback: &mut Option<url::Url>) {
	*probe = None;
	if let Some(url) = fallback.take() {
		crate::websocket::forget(&url);
	}
}

/// Whether a dial to `url` runs over the QUIC endpoint, whose socket a fresh port replaces.
fn quic_scheme(url: &url::Url) -> bool {
	matches!(url.scheme(), "http" | "https" | "moqt" | "moql")
}

/// Mirrors one live session's send and receive estimates into the persistent producers, so
/// [`Connection`] consumers track the live estimates across the connection.
///
/// Each direction holds the session's consumer only while something reads the persistent one: a
/// session samples its transport for as long as its send estimate is wanted, and requests PROBE
/// for as long as its receive estimate is.
#[derive(Default)]
struct Forward {
	send: Mirror,
	recv: Mirror,
}

impl Forward {
	/// A `poll_*` step: on return, `waiter` is registered for the next change.
	fn poll(&mut self, shared: &Shared, session: &moq_net::Session, waiter: &kio::Waiter) {
		self.send.poll(&shared.send_bw, waiter, || session.send_bandwidth());
		self.recv.poll(&shared.recv_bw, waiter, || session.recv_bandwidth());
	}
}

/// Own one live session estimate's consumer only while an external consumer needs it.
#[derive(Default)]
struct Mirror {
	// Watches `out`, taken on the first poll.
	demand: Option<moq_net::bandwidth::Demand>,
	wanted: bool,
	source: Option<BandwidthConsumer>,
}

impl Mirror {
	fn poll(
		&mut self,
		out: &BandwidthProducer,
		waiter: &kio::Waiter,
		source: impl FnOnce() -> Option<BandwidthConsumer>,
	) {
		let demand = self.demand.get_or_insert_with(|| out.demand());
		// Drain every edge, so `waiter` is armed for the next one. Demand can arrive during
		// retirement, which the next turn of the loop reports.
		loop {
			match demand.poll_wanted_changed(waiter) {
				Poll::Pending => break,
				Poll::Ready(Err(_)) => {
					self.source = None;
					return;
				}
				Poll::Ready(Ok(wanted)) => {
					self.wanted = wanted;
					if !wanted {
						self.source = None;
						let _ = out.set(None);
					}
				}
			}
		}
		if !self.wanted {
			return;
		}
		if self.source.is_none() {
			self.source = source();
		}
		poll_forward(&mut self.source, out, waiter);
	}
}

/// Mirror `bw`'s live estimate into `out` for as long as it changes, dropping the source handle once
/// the session's producer is gone so we don't keep polling a dead arm. A `poll_*` step: on return,
/// `waiter` is registered for the next change (unless the source is gone). Seeding is implicit
/// (the first call forwards the current value if there is one).
///
/// A `None` estimate is forwarded but keeps the arm alive: the backend reporting nothing right now
/// isn't the same as the session ending, and the caller resets `out` to `None` on disconnect anyway.
fn poll_forward(bw: &mut Option<BandwidthConsumer>, out: &BandwidthProducer, waiter: &kio::Waiter) {
	loop {
		let Some(consumer) = bw.as_mut() else { return };
		let Poll::Ready(res) = consumer.poll_changed(waiter) else {
			return;
		};
		match res {
			Ok(rate) => {
				let _ = out.set(rate);
			}
			Err(_) => {
				*bw = None;
				return;
			}
		}
	}
}

/// What [`Connecting::poll_established`] reports for a stopped loop: whether any session was.
fn stopped(state: &State) -> crate::Result<()> {
	match state.connects {
		0 => Err(terminal(state)),
		_ => Ok(()),
	}
}

/// The terminal error read from a closed channel's final state.
///
/// No recorded error means the loop was stopped locally rather than giving up, so
/// this reports [`Error::Stopped`]: [`Connection::closed`] treats that as the `Ok`
/// it is, and a watcher that only has an error to go on can still tell it apart
/// from a connection that failed.
fn terminal(state: &State) -> Error {
	match &state.lifecycle {
		Lifecycle::Closed(Some(err)) => err.clone(),
		_ => Error::Stopped,
	}
}

#[cfg(test)]
mod handover;

#[cfg(test)]
mod tests {
	mod invariants;
	use super::*;
	use moq_net::frame::Frame;
	use url::Url;

	/// Wait until the connection's phase matches `want`, or the error once the loop stops.
	async fn reaches(connection: &Connection, want: fn(&Phase) -> bool) -> crate::Result<Phase> {
		let monitor = connection.monitor();
		let mut watch = monitor.watch();
		let mut seen = watch.current();
		while !want(&seen.phase) {
			seen = watch.changed().await?;
		}
		Ok(seen.phase)
	}

	fn connected(phase: &Phase) -> bool {
		matches!(phase, Phase::Connected { .. })
	}

	fn disconnected(phase: &Phase) -> bool {
		matches!(phase, Phase::Disconnected { .. })
	}

	/// A millisecond track: the frames written here carry timestamps.
	fn timed() -> moq_net::track::Info {
		moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
	}

	/// Publish `payload` as a whole group of one frame, one millisecond after the last.
	fn append(track: &moq_net::track::Producer, payload: &[u8]) {
		let millis = track.largest().map_or(0, |largest| largest.group + 1);
		let timestamp = moq_net::Timestamp::from_millis(millis).unwrap();
		let group = track.append_group(Frame::new(timestamp, payload)).unwrap();
		group.finish().unwrap();
	}

	/// Updating with an empty CLI preserves a standing TOML value over typed defaults.
	#[test]
	fn cli_does_not_clobber_toml_backoff() {
		#[derive(usage_rs::Cli)]
		#[usage(unknown_flags = "error", args_override_self = false)]
		#[usage(settings)]
		struct Wrapper {
			#[usage(flatten)]
			backoff: Backoff,
		}

		// Stand in for the TOML layer, then re-apply the CLI with none of the flags set.
		let mut parsed = Wrapper::parse_from(&[]).unwrap();
		parsed.backoff.initial = Some((Duration::from_secs(7)).into());
		parsed.backoff.multiplier = 5;
		parsed.backoff.max = Some((Duration::from_secs(11)).into());
		parsed.backoff.timeout = Some(crate::cli::Bound::NONE);
		parsed.update_from(&[]);

		assert_eq!(parsed.backoff.initial, Some((Duration::from_secs(7)).into()));
		assert_eq!(parsed.backoff.multiplier, 5);
		assert_eq!(parsed.backoff.max, Some((Duration::from_secs(11)).into()));
		assert_eq!(parsed.backoff.timeout(), None, "none means retry forever");

		// With no flags, the parser defaults resolve to the policy's defaults.
		let parsed = Wrapper::parse_from(&[]).unwrap();
		assert_eq!(parsed.backoff.resolve(), moq_net::reconnect::Backoff::default());

		// And a flag still lands where the merge can see it.
		let parsed = Wrapper::parse_from(&[
			std::ffi::OsStr::new("--connect-backoff-initial"),
			std::ffi::OsStr::new("3s"),
		])
		.unwrap();
		assert_eq!(parsed.backoff.resolve().initial, Duration::from_secs(3));
	}

	/// `max` and `timeout` each read unset as the default, `none` as off, and zero as zero,
	/// from a flag and from a config file alike.
	#[test]
	fn a_backoff_bound_is_unset_off_zero_or_a_value() {
		#[derive(usage_rs::Cli)]
		#[usage(unknown_flags = "error", args_override_self = false)]
		#[usage(settings)]
		struct Wrapper {
			#[usage(flatten)]
			backoff: Backoff,
		}

		let defaults = moq_net::reconnect::Backoff::default();
		for field in ["max", "timeout"] {
			let read = |backoff: &moq_net::reconnect::Backoff| match field {
				"max" => backoff.max,
				_ => backoff.timeout,
			};
			let flag = format!("--connect-backoff-{field}");
			for (value, expected) in [
				(None, read(&defaults)),
				(Some("none"), None),
				(Some("0s"), Some(Duration::ZERO)),
				(Some("3s"), Some(Duration::from_secs(3))),
			] {
				let args = value.map_or_else(Vec::new, |value| vec![flag.as_str(), value]);
				let flagged = Wrapper::parse_from(&args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>())
					.unwrap()
					.backoff;
				assert_eq!(read(&flagged.resolve()), expected, "{flag} {value:?}");

				let file = value.map_or_else(String::new, |value| format!("{field} = \"{value}\""));
				let filed: Backoff = toml::from_str(&file).unwrap();
				assert_eq!(read(&filed.resolve()), expected, "{file:?}");
				let saved: Backoff = toml::Value::try_from(&filed).unwrap().try_into().unwrap();
				assert_eq!(read(&saved.resolve()), expected, "{file:?} round-trip");
			}
		}
	}

	/// GOAWAY typed defaults remain overrideable by a standing TOML layer.
	#[test]
	fn cli_does_not_clobber_toml_goaway() {
		#[derive(usage_rs::Cli)]
		#[usage(unknown_flags = "error", args_override_self = false)]
		#[usage(settings)]
		struct Wrapper {
			#[usage(flatten)]
			goaway: Handover,
		}

		// No flags passed: the typed defaults are present.
		let parsed = Wrapper::parse_from(&[]).unwrap();
		assert_eq!(parsed.goaway.redirect, Redirect::SameHost);
		assert_eq!(parsed.goaway.resolve(), moq_net::reconnect::Handover::default());

		// Flags passed: they land where the merge can see them.
		let parsed = Wrapper::parse_from(&[
			std::ffi::OsStr::new("--connect-goaway-redirect"),
			std::ffi::OsStr::new("ignore"),
			std::ffi::OsStr::new("--connect-goaway-handover"),
			std::ffi::OsStr::new("3s"),
		])
		.unwrap();
		assert_eq!(parsed.goaway.redirect, Redirect::Ignore);
		let resolved = parsed.goaway.resolve();
		assert_eq!(resolved.redirect, moq_net::reconnect::Redirect::Ignore);
		assert_eq!(resolved.handover, Duration::from_secs(3));
	}

	/// A client dialing as `connect` says, counting a session as healthy once it outlasts `healthy`.
	fn healthy_after(healthy: Duration, connect: crate::connect::Config) -> crate::Result<crate::Client> {
		crate::client::Config {
			connect,
			healthy: Some(healthy),
			..Default::default()
		}
		.init()
	}

	/// A zero healthy bar would count every session healthy, so it is refused at build.
	#[test]
	fn a_zero_healthy_bar_is_refused() {
		let err = healthy_after(Duration::ZERO, Default::default())
			.err()
			.expect("zero healthy built a client");
		assert!(matches!(err, Error::BackoffHealthy), "{err}");
	}

	#[test]
	fn poll_forward_mirrors_until_the_source_closes() {
		let src = BandwidthProducer::new();
		let out = BandwidthProducer::new();
		let out_rx = out.weak().consume();
		let waiter = kio::Waiter::noop();

		// No estimate yet: nothing forwarded, source retained.
		let mut bw = Some(src.consume());
		poll_forward(&mut bw, &out, &waiter);
		assert_eq!(out_rx.peek(), None);
		assert!(bw.is_some());

		// A value is mirrored through.
		src.set(Some(moq_net::bandwidth::Rate::from_bps(3_000))).unwrap();
		poll_forward(&mut bw, &out, &waiter);
		assert_eq!(out_rx.peek(), Some(moq_net::bandwidth::Rate::from_bps(3_000)));

		// The estimate becoming unavailable is mirrored, but the arm stays: the
		// backend reporting nothing right now is not the session ending.
		src.set(None).unwrap();
		poll_forward(&mut bw, &out, &waiter);
		assert_eq!(out_rx.peek(), None);
		assert!(bw.is_some());

		// So a later value on the same live session still gets through. Dropping the
		// arm on the `None` above would have stranded the estimate at `None` for the
		// rest of the session.
		src.set(Some(moq_net::bandwidth::Rate::from_bps(9_000))).unwrap();
		poll_forward(&mut bw, &out, &waiter);
		assert_eq!(out_rx.peek(), Some(moq_net::bandwidth::Rate::from_bps(9_000)));

		// Closing the source is what retires the arm, so we stop polling a dead one.
		drop(src);
		poll_forward(&mut bw, &out, &waiter);
		assert!(bw.is_none());
	}

	#[test]
	fn demand_is_forwarded_across_sessions_without_becoming_demand() {
		let out = BandwidthProducer::new();
		let handle = out.weak();
		let waiter = kio::Waiter::noop();
		let first = BandwidthProducer::new();
		first.set(Some(moq_net::bandwidth::Rate::from_bps(123))).unwrap();
		let mut forward = Mirror::default();
		forward.poll(&out, &waiter, || Some(first.consume()));
		assert!(!first.demand().wanted(), "the connection handle is not demand");
		let reader = handle.consume();
		forward.poll(&out, &waiter, || Some(first.consume()));
		assert!(first.demand().wanted());
		assert_eq!(reader.peek(), Some(moq_net::bandwidth::Rate::from_bps(123)));
		let clone = reader.clone();
		drop(reader);
		forward.poll(&out, &waiter, || Some(first.consume()));
		assert!(first.demand().wanted(), "a remaining clone is demand");
		drop(clone);
		forward.poll(&out, &waiter, || Some(first.consume()));
		assert!(
			!first.demand().wanted(),
			"the last drop releases the live session's consumer"
		);
		let reader = handle.consume();
		assert_eq!(reader.peek(), None, "an unused estimate is cleared");
		forward.poll(&out, &waiter, || Some(first.consume()));
		assert!(first.demand().wanted(), "demand can resume on the same session");
		drop(forward);
		assert!(!first.demand().wanted());
		out.set(None).unwrap();
		assert_eq!(reader.peek(), None, "disconnected");
		let second = BandwidthProducer::new();
		second.set(Some(moq_net::bandwidth::Rate::from_bps(456))).unwrap();
		let mut forward = Mirror::default();
		forward.poll(&out, &waiter, || Some(second.consume()));
		assert!(
			second.demand().wanted(),
			"the same reader demands the replacement session"
		);
		assert_eq!(reader.peek(), Some(moq_net::bandwidth::Rate::from_bps(456)));
		drop(reader);
		forward.poll(&out, &waiter, || Some(second.consume()));
		assert!(!second.demand().wanted());
	}

	#[test]
	fn demand_arriving_during_retirement_is_forwarded() {
		use std::sync::{Arc, Mutex};
		use std::task::{Wake, Waker};

		struct Demand {
			handle: moq_net::bandwidth::Weak,
			consumer: Mutex<Option<BandwidthConsumer>>,
		}
		impl Wake for Demand {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				*self.consumer.lock().unwrap() = Some(self.handle.consume());
			}
		}

		let out = BandwidthProducer::new();
		out.set(Some(moq_net::bandwidth::Rate::from_bps(123))).unwrap();
		let demand = Arc::new(Demand {
			handle: out.weak(),
			consumer: Mutex::new(None),
		});
		let waiter = kio::Waiter::new(Waker::from(demand.clone()));
		let mut reader = out.weak().consume();
		assert!(reader.poll_changed(&waiter).is_ready());
		assert!(reader.poll_changed(&waiter).is_pending());
		drop(reader);
		let source = BandwidthProducer::new();
		let mut forward = Mirror::default();
		// Clearing the unused estimate wakes the old reader's waiter. It creates
		// fresh demand precisely between the unused and used checks.
		forward.poll(&out, &kio::Waiter::noop(), || Some(source.consume()));
		assert!(demand.consumer.lock().unwrap().is_some());
		assert!(
			source.demand().wanted(),
			"new demand must be forwarded without unrelated activity"
		);
	}

	const WALK_TIMEOUT: Duration = Duration::from_secs(30);

	/// A retry delay and healthy bar short enough to stay out of a test's way.
	const FAST: Duration = Duration::from_millis(50);

	/// Hold the live session past a [`FAST`] healthy bar, so its end retries: until a
	/// session has been healthy, a close ends the loop like a failed first dial.
	async fn outlast_fast() {
		kio::clock::sleep(FAST).await;
	}

	fn url(value: &str) -> Url {
		value.parse().expect("valid url")
	}

	/// A loopback TCP port that hangs up on every connection, so dialing it fails fast.
	///
	/// A dead address that fails fast rather than black-holes is what keeps these
	/// tests fast and deterministic: the walk itself is what's under test, and
	/// bounding a black-holed attempt is covered by
	/// [`only_a_candidate_with_a_fallback_is_bounded`] as a pure function.
	///
	/// It listens rather than leaving the port merely bound: only Linux refuses a
	/// SYN to a socket that is bound but not listening, while macOS drops it and
	/// each attempt waits out its timeout. Listening also keeps the port reserved,
	/// so no other listener (or an ephemeral self-connect) can take it mid-test.
	async fn dead() -> Url {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
		let addr = listener.local_addr().expect("local addr");
		// Dropping each stream unread hangs up before the qmux handshake completes.
		tokio::spawn(crate::runtime::boxed(async move {
			while listener.accept().await.is_ok() {}
		}));
		url(&format!("tcp://{addr}/"))
	}

	/// A bound stream listener and the URL that reaches it.
	async fn live() -> (crate::Listener, Url) {
		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let listener = config
			.init(Default::default())
			.expect("build server")
			.listen()
			.await
			.expect("listen");
		let addr = listener.tcp_local_addr().expect("tcp listener bound");
		(listener, url(&format!("tcp://{addr}/")))
	}

	/// A client that trusts the self-signed [`live`] listener.
	fn client() -> Client {
		crate::crypto::install_default();

		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		config.init(Default::default()).expect("build client")
	}

	#[test]
	fn set_addrs_rejects_url_jwt_without_closing_the_connection() {
		let client = client().with_credentials(vec!["configured".parse().unwrap()]);
		let connecting = client.connect(url("tcp://relay.example.com/room"));
		let err = connecting
			.set_addrs(url("tcp://relay.example.com/room?jwt=caller"))
			.expect_err("URL jwt must be refused alongside configured tokens");
		assert!(matches!(err, Error::UrlJwtWithTokens));
	}

	#[test]
	fn disconnects_count_drops_but_not_handovers() {
		let mut state = State::<u8, (), ()>::default();
		let now = kio::clock::now();
		state.connected(1, (), None, None, now);
		// A GOAWAY handover: the replacement serves in the same write.
		state.connected(2, (), None, None, now);
		assert_eq!((state.disconnects, state.last_disconnected), (0, None));
		// Dropped and back before any reader polls.
		state.offline(None);
		let dropped = state.last_disconnected;
		assert!(dropped.is_some());
		state.connected(3, (), None, None, now);
		assert_eq!((state.connects, state.ended, state.disconnects), (3, 2, 1));
		assert_eq!(state.last_disconnected, dropped, "a reconnect keeps when the drop was");
		state.end(None);
		assert_eq!(state.disconnects, 2);
	}

	#[test]
	fn independent_cursors_never_miss_registration() {
		use std::sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		};
		use std::task::{Wake, Waker};
		struct Wakes(AtomicUsize);
		impl Wake for Wakes {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				self.0.fetch_add(1, Ordering::SeqCst);
			}
		}
		let shared = shared();
		let first = Monitor {
			state: shared.state.consume(),
			last_presence: Default::default(),
		};
		let mut first = first.watch();
		let mut second = first.clone();
		let initial = first.current();
		assert!(matches!(initial.phase, Phase::Connecting { failure: None }));
		assert_eq!(initial.connects, 0);
		let failure = Error::ConnectFailed;
		// The update precedes registration: the cursor must not lose this wake.
		shared.retrying(&failure);
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(next)) = first.poll_changed(&waiter) else {
			panic!("missed earlier update")
		};
		assert!(matches!(next.phase, Phase::Connecting { failure: Some(_) }));
		assert!(
			matches!(second.poll_changed(&waiter), Poll::Ready(Ok(_))),
			"independent observer lost its update"
		);
		// Register first: even another failure with the same diagnostic must wake it.
		let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
		let registered = kio::Waiter::new(Waker::from(wakes.clone()));
		assert!(first.poll_changed(&registered).is_pending());
		shared.retrying(&failure);
		assert!(wakes.0.load(Ordering::SeqCst) > 0);
		let Poll::Ready(Ok(repeated)) = first.poll_changed(&waiter) else {
			panic!("identical failed attempt was hidden")
		};
		assert!(matches!(repeated.phase, Phase::Connecting { failure: Some(_) }));
		assert!(first.poll_changed(&waiter).is_pending());
		shared.end(Some(failure));
		drop(shared);
		let final_state = second.current();
		assert!(
			matches!(final_state.phase, Phase::Closed { failure: Some(_) }),
			"terminal cause must remain observable"
		);
		assert!(
			matches!(first.poll_changed(&waiter), Poll::Ready(Ok(state)) if matches!(state.phase, Phase::Closed { .. }))
		);
		assert!(matches!(first.poll_changed(&waiter), Poll::Ready(Err(_))));
	}

	#[tokio::test]
	async fn cancelled_observation_does_not_advance_another_waiter() {
		let shared = shared();
		let monitor = Monitor {
			state: shared.state.consume(),
			last_presence: Default::default(),
		};
		let mut watch = monitor.watch();
		let mut lifecycle = monitor.lifecycle();
		{
			let mut abandoned = std::pin::pin!(watch.changed());
			assert!(futures_util::poll!(&mut abandoned).is_pending());
		}
		shared.retrying(&Error::ConnectFailed);
		let first = watch.changed().await.unwrap();
		assert!(matches!(first.phase, Phase::Connecting { failure: Some(_) }));
		assert!(matches!(
			lifecycle.changed().await.unwrap().phase,
			Phase::Connecting { failure: Some(_) }
		));

		let mut lifecycle = std::pin::pin!(lifecycle.changed());
		assert!(futures_util::poll!(&mut lifecycle).is_pending());
		shared.retrying(&Error::ConnectFailed);
		let Poll::Ready(Ok(repeated)) = futures_util::poll!(&mut lifecycle) else {
			panic!("identical failed dial must wake lifecycle observers")
		};
		assert!(matches!(repeated.phase, Phase::Connecting { failure: Some(_) }));
		watch.current();
		assert!(watch.poll_changed(&kio::Waiter::noop()).is_pending());
	}

	/// Records the phase a watcher reads the moment it is woken, as one on another thread could.
	struct Woken(Monitor, std::sync::Mutex<Vec<Phase>>);

	impl std::task::Wake for Woken {
		fn wake(self: std::sync::Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &std::sync::Arc<Self>) {
			self.1.lock().unwrap().push(self.0.state().phase);
		}
	}

	impl Woken {
		/// Park on the monitor's current revision, for as long as the returned waiter lives.
		fn watch(monitor: &Monitor) -> (std::sync::Arc<Self>, kio::Waiter) {
			let woken = std::sync::Arc::new(Self(monitor.clone(), Default::default()));
			let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
			assert!(monitor.watch().poll_changed(&waiter).is_pending());
			(woken, waiter)
		}

		fn phases(&self) -> Vec<Phase> {
			self.1.lock().unwrap().clone()
		}
	}

	#[test]
	fn ending_the_loop_never_shows_a_redialing_phase() {
		let shared = shared();
		let monitor = Monitor {
			state: shared.state.consume(),
			last_presence: Default::default(),
		};
		let (woken, _waiter) = Woken::watch(&monitor);
		drop(shared);
		assert!(matches!(woken.phases()[..], [Phase::Closed { .. }]));
	}

	/// The loop can see the session an abort closed end before its task is aborted, and
	/// give up with that error: the abort is still a deliberate stop, so `closed` reports `Ok`.
	#[test]
	fn a_loop_ending_on_an_aborted_session_is_still_a_clean_stop() {
		let shared = shared();
		let state = shared.state.consume();
		*shared.closed.lock().unwrap() = CloseState::Closed(moq_net::Error::Stream(moq_net::StreamError::App(9)));
		shared.end(Some(Error::MoqNet(moq_net::Error::Stream(
			moq_net::StreamError::Cancel,
		))));
		let Lifecycle::Closed(failure) = &state.read().lifecycle else {
			panic!("the loop never published its terminal snapshot")
		};
		assert!(failure.is_none(), "{failure:?}");
	}

	#[tokio::test]
	async fn aborting_before_the_loop_is_polled_publishes_its_final_snapshot() {
		// The current-thread runtime cannot poll the spawned loop before our first await.
		let connection = Connection::new(
			client(),
			Addrs::collect([Url::parse("http://127.0.0.1:1").unwrap()]).unwrap(),
		);
		let monitor = connection.monitor();
		let mut watch = monitor.watch();
		connection.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		connection.closed().await.unwrap();
		let final_state = watch.changed().await.unwrap();
		assert!(matches!(final_state.phase, Phase::Closed { .. }));
		assert_eq!(final_state.connects, 0);
		assert!(watch.changed().await.is_err());
	}

	pub(super) fn shared() -> Shared {
		Shared {
			state: kio::Producer::default(),
			send_bw: BandwidthProducer::new(),
			recv_bw: BandwidthProducer::new(),
			closed: CloseGuard::default(),
			auth: moq_net::auth::Tokens::new(Vec::new()).handle(),
		}
	}

	/// The first address that answers wins, however many dead ones precede it.
	/// This is what keeps a peer reachable when discovery advertises an interface
	/// that doesn't route from here ahead of the one that does.
	#[tokio::test]
	async fn the_walk_lands_past_the_dead_addresses() {
		let (mut server, live) = live().await;
		let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
		tokio::spawn(crate::runtime::boxed(async move {
			while let Ok(request) = server.accept().await {
				// Held open: a session the server drops before the client reads its answer
				// is a refusal.
				let _ = accepted.send(request.ok().await);
			}
		}));

		let dead_a = dead().await;
		let dead_b = dead().await;
		let addrs = Addrs::collect([dead_a, dead_b, live.clone()]).expect("not empty");
		let connection = kio::clock::timeout(WALK_TIMEOUT, client().with_reconnect(false).connect(addrs))
			.await
			.expect("the walk must not hang")
			.expect("the live address must connect");
		assert_eq!(connection.connects(), 1);
		assert!(
			sessions.recv().await.is_some(),
			"the walk must land on the one that answers"
		);
	}

	/// With nothing reachable the walk reports a failure rather than hanging.
	#[tokio::test]
	async fn the_walk_fails_when_nothing_answers() {
		let dead_a = dead().await;
		let dead_b = dead().await;
		let addrs = Addrs::collect([dead_a, dead_b]).expect("not empty");
		let connection = client().with_reconnect(false).connect(addrs);
		let result = kio::clock::timeout(WALK_TIMEOUT, connection)
			.await
			.expect("the walk must not hang");
		assert!(result.is_err(), "every address hung up, so the walk must fail");
	}

	/// Dialing must not write the LAN mesh's membership credential to the log.
	///
	/// The proof rides as a URL path segment, since raw QUIC has no headers to put
	/// it in, and a dial URL logged verbatim would hand a replayable credential to
	/// anyone who can read logs. This drives the real `tracing` stack rather than
	/// [`Endpoint`]'s `Display`, so it also catches a log site that forgot to use
	/// it. moq-net's own log sites have a test of their own.
	#[tracing_test::traced_test]
	#[tokio::test]
	async fn dialing_never_logs_the_credential() {
		const SECRET: &str = "b91d7fe20c4a";

		let mut target = dead().await;
		target.set_path(&format!("/.cluster/{SECRET}"));

		let err = client()
			.with_reconnect(false)
			.connect(target)
			.await
			.expect_err("a dead address must fail");

		// The log line did happen, so the assertion below isn't vacuously true.
		assert!(logs_contain("connection closed"), "the loop never logged at all");
		assert!(!logs_contain(SECRET), "a log line leaked the credential");
		assert!(!format!("{err}").contains(SECRET), "the error leaked it: {err}");
	}

	/// Invalid local configuration must end an unlimited reconnect loop without waiting.
	#[tokio::test(start_paused = true)]
	async fn an_unsupported_scheme_ends_unlimited_reconnects() {
		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		config.backoff.timeout = Some(crate::cli::Bound::NONE);
		let client = config.init(Default::default()).expect("build client");
		let started = kio::clock::now();
		let connection = client.connect(url("moqz://localhost/"));
		let _ = kio::clock::timeout(Duration::from_secs(1), connection)
			.await
			.expect("invalid scheme kept retrying")
			.expect_err("invalid scheme connected");
		assert_eq!(started.elapsed(), Duration::ZERO);
	}

	/// A URL host that parses but can never be a TLS server name ends an unlimited reconnect loop.
	#[tokio::test(start_paused = true)]
	async fn an_invalid_tls_server_name_ends_unlimited_reconnects() {
		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		config.backoff.timeout = Some(crate::cli::Bound::NONE);
		let client = config.init(Default::default()).expect("build client");
		for target in ["https://a!b:1/", "wss://a!b:1/", "moqt://a!b:1/", "tls://a!b:1/"] {
			let connection = client.connect(url(target));
			let _ = kio::clock::timeout(Duration::from_secs(1), connection)
				.await
				.unwrap_or_else(|_| panic!("{target} kept retrying"))
				.expect_err("invalid server name connected");
		}
	}

	/// A refused first dial ends the loop with its error at once, spending none of an
	/// unlimited retry window: a peer that never answered is more likely a setup mistake
	/// than a restart.
	#[tokio::test(start_paused = true)]
	async fn a_refused_first_dial_fails_at_once() {
		// Refusal is what's under test, so this can't use [`dead`]. Only Linux
		// refuses a SYN to a port that is bound but not listening, so only Linux
		// holds it: a released port can become another process's listener mid-test.
		// Elsewhere the port is released, since only a free port refuses there.
		let reserve = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).expect("socket");
		let loopback = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
		reserve.bind(&loopback.into()).expect("bind");
		let addr = reserve
			.local_addr()
			.expect("local addr")
			.as_socket()
			.expect("an inet addr");
		#[cfg(not(target_os = "linux"))]
		drop(reserve);
		// The OS's own wording, which differs on Windows.
		let refused = std::net::TcpStream::connect(addr)
			.expect_err("nothing listens")
			.to_string();

		let mut config = crate::connect::Config::default();
		config.backoff.initial = Some((FAST).into());
		// No give-up, so only the first walk failing fast ends this loop.
		config.backoff.timeout = Some(crate::cli::Bound::NONE);
		// No timer may be pending while a dial is in flight, since the paused clock
		// jumps to it whenever the runtime idles. Linux and macOS refuse a loopback
		// connect inside the call, but Windows reports it later, after retrying the
		// SYN, so the connect deadline or the Happy Eyeballs stagger would fire first.
		config.timeout = Some(crate::cli::Bound::NONE);
		config.race = Some((Duration::ZERO).into());
		let client = config.init(Default::default()).expect("build client");

		let started = kio::clock::now();
		let connection = client.connect(url(&format!("tcp://{addr}/")));
		let err = connection.await.expect_err("refused socket connected");
		assert!(err.to_string().contains(&refused), "{err}");
		// A retry would first wait out a jittered share of `initial`.
		assert_eq!(started.elapsed(), Duration::ZERO, "the first walk backed off");
	}

	/// A connection to `host` that had a session and now redials a [`dead`] address.
	///
	/// A first walk that fails ends the loop rather than retrying, so a test of the retry
	/// loop starts from a healthy session: this serves one past a [`FAST`] healthy bar,
	/// repoints `host` at a dead address, and ends the session from the server. Returns the connection, already reporting
	/// [`Phase::Disconnected`], the live server's address and its later sessions, and the
	/// server task.
	async fn redialing(
		host: &str,
		config: crate::connect::Config,
	) -> (
		Connection,
		std::net::SocketAddr,
		tokio::sync::mpsc::UnboundedReceiver<moq_net::Session>,
		tokio::task::JoinHandle<()>,
	) {
		let (live, mut accepted, task) = serve(crate::origin::spawn()).await;
		crate::resolve::hosts::point(host, [live]);
		let connection = healthy_after(FAST, config)
			.unwrap()
			.connect(url(&format!("tcp://{host}:1/")))
			.await
			.unwrap();
		let session = accepted.recv().await.unwrap();

		// Hold the failing listener until the runtime ends: a released port can
		// become another process's listener while the connection keeps retrying.
		let failing = dead().await.socket_addrs(|| None).unwrap();
		assert!(
			std::net::TcpListener::bind(failing[0]).is_err(),
			"the failing port stays reserved"
		);
		crate::resolve::hosts::point(host, failing);
		outlast_fast().await;
		drop(session);
		reaches(&connection, disconnected).await.unwrap();
		(connection, live, accepted, task)
	}

	/// A redial that keeps failing reports why while it retries, and the connect that
	/// finally lands clears it. Without this a caller only learns the reason once the
	/// loop gives up, which with no retry window is never.
	#[tokio::test]
	async fn a_failing_redial_reports_why_until_it_connects() {
		// Unique to this test: the table is process-wide.
		const HOST: &str = "failing-redial.test";

		let mut config = crate::connect::Config::default();
		config.backoff.initial = Some((FAST).into());
		config.backoff.max = Some((FAST).into());
		config.backoff.timeout = Some(crate::cli::Bound::NONE);
		let (connection, live, mut accepted, _task) = redialing(HOST, config).await;
		let monitor = connection.monitor();

		// The session's end may be reported first; wait for a failed redial's reason.
		let failure = kio::wait(|waiter| {
			monitor.state.poll(waiter, |state| match state.lifecycle.failure() {
				Some(err @ Error::Tcp(_)) => Poll::Ready(err.clone()),
				_ => Poll::Pending,
			})
		})
		.await
		.unwrap_or_else(|_| panic!("the connection ended before reporting its retry reason"));
		assert_eq!(
			monitor
				.failure()
				.expect("the monitor reports the retry reason")
				.to_string(),
			failure.to_string()
		);
		assert!(
			matches!(&failure, Error::Tcp(err) if matches!(err.as_ref(), crate::tcp::Error::Connect(reason) if !reason.is_empty())),
			"{failure}"
		);
		assert!(
			disconnected(&connection.monitor().state().phase),
			"a failed redial changes no phase"
		);

		crate::resolve::hosts::point(HOST, [live]);
		reaches(&connection, connected).await.unwrap();
		assert!(monitor.failure().is_none(), "the connect must clear the failure");
		let _session = accepted.recv().await.unwrap();
	}

	/// Closing a connection between retries ends the retry, so its reason goes with it.
	#[tokio::test]
	async fn closing_between_retries_clears_the_failure() {
		// Unique to this test: the table is process-wide.
		const HOST: &str = "closing-between-retries.test";

		let mut config = crate::connect::Config::default();
		config.backoff.initial = Some((FAST).into());
		config.backoff.max = Some((FAST).into());
		config.backoff.timeout = Some(crate::cli::Bound::NONE);
		let (connection, _live, _accepted, _task) = redialing(HOST, config).await;
		let mut monitor = connection.monitor();

		kio::wait(|waiter| {
			monitor.state.poll(waiter, |state| match state.lifecycle.failure() {
				Some(_) => Poll::Ready(()),
				None => Poll::Pending,
			})
		})
		.await
		.unwrap_or_else(|_| panic!("the connection ended before reporting its retry reason"));
		// The one session's connect and disconnect, both already counted.
		let presence = monitor.presence_changed().await.unwrap();
		assert_eq!((presence.sessions_started, presence.sessions_ended), (1, 1));

		connection.close().await.expect("close");
		// Resolves with an error once the loop's state is final.
		let ended = monitor.presence_changed().await;
		assert!(ended.is_err(), "nothing reconnected, so only the end moves presence");
		assert!(monitor.failure().is_none(), "nothing is retrying");
	}

	/// The connection's auth handle presents its token on every session the loop makes,
	/// without the application adding it again.
	#[tokio::test]
	async fn a_token_is_presented_on_every_session() {
		const WAIT: Duration = Duration::from_secs(10);
		let version: moq_net::Version = "moq-lite-07".parse().unwrap();

		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		config.version = vec![version];
		let mut listener = config.init(Default::default()).unwrap().listen().await.unwrap();
		let addr = listener.tcp_local_addr().unwrap();

		let mut config = crate::connect::Config {
			version: vec![version],
			..Default::default()
		};
		config.backoff.initial = Some((FAST).into());
		config.backoff.max = Some((FAST).into());
		let connection = healthy_after(FAST, config)
			.unwrap()
			.connect(url(&format!("tcp://{addr}/")));
		let auth = connection.auth();
		let added = tokio::spawn(crate::runtime::boxed({
			let auth = auth.clone();
			async move {
				let token = auth.add("token")?;
				token.answered().await.map(|()| token)
			}
		}));

		// Held past each session's abort: dropping a grant closes its stream cleanly, which
		// is the peer's verdict ending the token.
		let mut issued = Vec::new();
		let mut added = Some(added);
		let mut token = None;
		for round in 0..2 {
			let mut request = kio::clock::timeout(WAIT, listener.accept()).await.unwrap().unwrap();
			let mut requests = request.requests();
			let session = request.ok().await.unwrap();
			// Both, in either order: the connection's own credential, whose AUTH_OK establishes
			// the session, and the token.
			let (mut credential, mut presented) = (false, false);
			while !(credential && presented) {
				let request = kio::clock::timeout(WAIT, requests.next()).await.unwrap().unwrap();
				if request.token().is_empty() {
					issued.push(request.accept(moq_net::auth::Grant::default()));
					credential = true;
					continue;
				}
				assert_eq!(request.token().as_ref(), b"token", "round {round}");
				issued.push(request.accept(moq_net::auth::Grant::all()));
				presented = true;
			}
			if let Some(added) = added.take() {
				token = Some(added.await.unwrap().expect("granted"));
			}
			let mut grant = token.as_ref().unwrap().grant();
			while grant.peek() != Some(moq_net::auth::Grant::moq()) {
				kio::clock::timeout(WAIT, grant.changed()).await.unwrap().unwrap();
			}
			outlast_fast().await;
			session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		}
		drop(connection);
		let token = token.unwrap();
		// Not `Cancel`, which reads as the peer ending the grant cleanly.
		let closed = kio::clock::timeout(WAIT, token.closed()).await.unwrap();
		assert!(matches!(closed, moq_net::Error::Closed), "{closed:?}");
	}

	/// Ending the connection's auth handle ends the loop at its next reconnect, rather than
	/// redialing sessions the handle refuses.
	#[tokio::test]
	async fn an_ended_auth_handle_ends_the_loop() {
		const WAIT: Duration = Duration::from_secs(10);

		let (addr, mut accepted, _task) = serve(crate::origin::spawn()).await;
		let mut config = crate::connect::Config::default();
		config.backoff.initial = Some((FAST).into());
		config.backoff.max = Some((FAST).into());
		let connection = healthy_after(FAST, config)
			.unwrap()
			.connect(url(&format!("tcp://{addr}/")));
		let connection = kio::clock::timeout(WAIT, connection).await.unwrap().unwrap();

		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		outlast_fast().await;
		connection
			.auth()
			.abort(moq_net::Error::Stream(moq_net::StreamError::App(9)));
		session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		let closed = kio::clock::timeout(WAIT, connection.closed())
			.await
			.expect("the loop kept redialing on an ended auth handle");
		assert!(
			matches!(
				closed,
				Err(Error::MoqNet(moq_net::Error::Stream(moq_net::StreamError::App(9))))
			),
			"{closed:?}"
		);
	}

	/// A session that ends the loop reports through `closed`, not as a retry reason.
	#[tokio::test]
	async fn a_session_that_ends_the_loop_reports_no_failure() {
		const WAIT: Duration = Duration::from_secs(10);

		let (addr, mut accepted, _task) = serve(crate::origin::spawn()).await;
		let client = crate::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.with_reconnect(false);
		let connection = client.connect(url(&format!("tcp://{addr}/")));
		let connection = kio::clock::timeout(WAIT, connection).await.unwrap().unwrap();
		let monitor = connection.monitor();

		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		let (woken, _waiter) = Woken::watch(&monitor);
		session.abort(moq_net::Error::Stream(moq_net::StreamError::App(7)));
		let closed = kio::clock::timeout(WAIT, connection.closed())
			.await
			.expect("the connection did not close");
		assert!(closed.is_err(), "the abort ends the loop with an error");
		assert!(monitor.failure().is_none(), "nothing is retrying");
		assert!(
			matches!(woken.phases()[..], [Phase::Closed { .. }]),
			"the loop is not redialing"
		);
	}

	/// A loop that gives up reports its error next, never a `Disconnected` it will not redial
	/// from, whether or not a session ever connected.
	#[tokio::test]
	async fn a_stopped_loop_reports_its_error_next() {
		const WAIT: Duration = Duration::from_secs(10);
		let once = || {
			crate::connect::Config::default()
				.init(Default::default())
				.unwrap()
				.with_reconnect(false)
		};

		// The only dial fails, which ends the loop before anything connected.
		let connection = once().connect(dead().await);
		let closed = kio::clock::timeout(WAIT, connection).await.unwrap();
		assert!(closed.is_err(), "{closed:?}");

		// The session ending in one-shot mode ends the loop.
		let (addr, mut accepted, _task) = serve(crate::origin::spawn()).await;
		let connection = once().connect(url(&format!("tcp://{addr}/")));
		let connection = kio::clock::timeout(WAIT, connection).await.unwrap().unwrap();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		session.abort(moq_net::Error::Stream(moq_net::StreamError::App(7)));
		let closed = kio::clock::timeout(WAIT, connection.closed()).await.unwrap();
		assert!(closed.is_err(), "{closed:?}");
	}

	/// A settled answer from one candidate ends the walk instead of being buried.
	///
	/// The walk keeps only the last failure, so without this a `404` from the first
	/// address would be overwritten by a transport error from the second, and the
	/// outer loop would retry the whole list until its budget ran out over a
	/// question the peer had already answered. Only the statuses that invite
	/// another attempt keep the walk going.
	#[test]
	fn a_settled_status_stops_the_walk() {
		let settled = [401, 403, 404, 400, 500];
		for status in settled {
			assert!(
				!crate::error::status_retryable(status),
				"{status} is the peer's answer, so the walk should stop"
			);
		}

		// The ones worth asking again about: request timeout, rate limit, and the
		// gateway/overload statuses. A different address may well do better.
		for status in [408, 429, 502, 503, 504] {
			assert!(
				crate::error::status_retryable(status),
				"{status} invites another attempt, so the walk should continue"
			);
		}
	}

	/// An unreachable scheme is unusable, and every other failure that is no auth rejection, a
	/// protocol violation included, is just a failed dial.
	#[test]
	fn a_verdict_reads_the_address_and_the_answer_not_the_error_kind() {
		let client = client();
		let tcp = url("tcp://localhost:1/");
		let verdict = |err: Error| verdict(&client, &tcp, &err);
		assert_eq!(
			verdict(Error::MoqNet(moq_net::Error::ProtocolViolation)),
			Verdict::Retry
		);
		assert_eq!(verdict(Error::MoqNet(moq_net::Error::Expired)), Verdict::Retry);
		assert_eq!(
			verdict(Error::MoqNet(moq_net::SessionError::TooManyRequests.into())),
			Verdict::Busy
		);
		assert_eq!(verdict(Error::NoBackend("none")), Verdict::Retry);
		let unknown = url("moqz://localhost/");
		{
			let mut config = crate::connect::Config::default();
			config.websocket.enabled = Some(false);
			let client = config.init(Default::default()).expect("build client");
			assert!(
				client.dialable(&url("wss://localhost/")).is_err(),
				"a disabled WebSocket reaches nothing"
			);
		}
		assert_eq!(
			super::verdict(&client, &unknown, &Error::MoqNet(moq_net::Error::Closed)),
			Verdict::Unusable
		);
	}

	/// Relays QUIC datagrams to `server`, holding them all until [`Forwarder::open`].
	///
	/// Holding is what decides the transport race without depending on timing: the
	/// QUIC dial cannot finish until the test says so.
	struct Forwarder {
		gate: tokio::sync::watch::Sender<bool>,
	}

	impl Forwarder {
		async fn start(front: tokio::net::UdpSocket, server: std::net::SocketAddr) -> Self {
			use std::sync::Arc;

			let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
			back.connect(server).await.unwrap();
			let (front, back) = (Arc::new(front), Arc::new(back));
			let (tx, rx) = tokio::sync::watch::channel(false);
			let (client_tx, client_rx) = tokio::sync::watch::channel(None);

			// Each datagram waits for the gate on its own task.
			fn relay(gate: &tokio::sync::watch::Receiver<bool>, send: impl Future<Output = ()> + Send + 'static) {
				let mut gate = gate.clone();
				tokio::spawn(crate::runtime::boxed(async move {
					if gate.wait_for(|open| *open).await.is_ok() {
						send.await;
					}
				}));
			}

			{
				let (front, back, gate) = (front.clone(), back.clone(), rx.clone());
				tokio::spawn(crate::runtime::boxed(async move {
					let mut buf = vec![0; 65536];
					while let Ok((len, from)) = front.recv_from(&mut buf).await {
						client_tx.send_replace(Some(from));
						let packet = buf[..len].to_vec();
						let back = back.clone();
						relay(&gate, async move {
							let _ = back.send(&packet).await;
						});
					}
				}));
			}

			tokio::spawn(crate::runtime::boxed(async move {
				let mut buf = vec![0; 65536];
				while let Ok(len) = back.recv(&mut buf).await {
					let Some(client) = *client_rx.borrow() else { continue };
					let packet = buf[..len].to_vec();
					let front = front.clone();
					relay(&rx, async move {
						let _ = front.send_to(&packet, client).await;
					});
				}
			}));

			Self { gate: tx }
		}

		/// Start forwarding, releasing whatever was held.
		fn open(&self) {
			self.gate.send_replace(true);
		}
	}

	/// When QUIC wins the race the WebSocket dial is cancelled at once: its socket
	/// closes without carrying a session, and the one session runs over QUIC.
	#[tokio::test]
	async fn quic_winning_cancels_the_websocket_dial() {
		use tokio::io::AsyncReadExt;
		const WAIT: Duration = Duration::from_secs(10);

		let mut listen = crate::listen::Config {
			bind: Some("127.0.0.1:0".parse().unwrap()),
			..Default::default()
		};
		listen.tls.generate = vec!["localhost".into()];
		let config = crate::server::Config {
			listen,
			..Default::default()
		};
		let mut server = config.init().unwrap().listen().await.unwrap();
		let server_addr = server.local_addr().unwrap();
		let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
		tokio::spawn(crate::runtime::boxed(async move {
			while let Ok(request) = server.accept().await {
				let transport = request.transport();
				if let Ok(session) = request.ok().await {
					let _ = accepted.send((transport, session));
				}
			}
		}));

		// The fallback dials the URL's port over TCP, and QUIC the same number over UDP,
		// which the forwarder takes. Nothing reserves the pair, so retry on a collision.
		let (fallback, front) = 'bind: {
			for _ in 0..20 {
				let fallback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
				let port = fallback.local_addr().unwrap().port();
				if let Ok(front) = tokio::net::UdpSocket::bind(("127.0.0.1", port)).await {
					break 'bind (fallback, front);
				}
			}
			panic!("could not bind a matching TCP and UDP port after 20 attempts");
		};
		let port = front.local_addr().unwrap().port();
		let forwarder = Forwarder::start(front, server_addr).await;

		// Take the fallback's socket but never answer its upgrade, and only then let QUIC
		// through: QUIC wins with both dials under way. The socket closing is the client
		// cancelling the dial that lost.
		let cancelled = tokio::spawn(crate::runtime::boxed(async move {
			let (mut socket, _) = fallback.accept().await.unwrap();
			forwarder.open();
			let mut buf = [0; 1024];
			while matches!(socket.read(&mut buf).await, Ok(len) if len > 0) {}
		}));

		let mut config = crate::connect::Config::default();
		config.tls.insecure = Some(true);
		config.websocket.delay = Some((Duration::ZERO).into());
		let client = config.init(Default::default()).unwrap();
		let url = url(&format!("http://127.0.0.1:{port}/"));
		let connection = kio::clock::timeout(WAIT, client.connect(url))
			.await
			.expect("never connected")
			.unwrap();
		assert_eq!(connection.live().unwrap().transport, crate::Transport::WebTransport);
		let (transport, _session) = kio::clock::timeout(WAIT, sessions.recv())
			.await
			.expect("the server never accepted a session")
			.unwrap();
		assert_eq!(transport, crate::Transport::WebTransport);

		kio::clock::timeout(WAIT, cancelled)
			.await
			.expect("the WebSocket dial outlived QUIC's win")
			.unwrap();
		assert_eq!(connection.connects(), 1);
	}

	/// A stream-only server on a free loopback port, publishing `origin`.
	///
	/// Returns its address, a receiver yielding each accepted session (so the test
	/// can drain it), and the listener task.
	async fn serve(
		origin: moq_net::origin::Producer,
	) -> (
		std::net::SocketAddr,
		tokio::sync::mpsc::UnboundedReceiver<moq_net::Session>,
		tokio::task::JoinHandle<()>,
	) {
		let mut config = crate::listen::Config::default();
		config.tcp.bind = Some("127.0.0.1:0".parse().unwrap());
		let mut server = config.init(Default::default()).unwrap().listen().await.unwrap();
		let addr = server.tcp_local_addr().expect("tcp listener bound");

		let (accepted, sessions) = tokio::sync::mpsc::unbounded_channel();
		let task = tokio::spawn(crate::runtime::boxed(async move {
			while let Ok(request) = server.accept().await {
				if let Ok(session) = request.with_publisher(&origin).ok().await {
					let _ = accepted.send(session);
				}
			}
		}));
		(addr, sessions, task)
	}

	/// The fleet drain: a relay withdrawn from DNS sends an empty-URI GOAWAY with a
	/// deadline, and the client lands on a healthy relay by resolving the configured
	/// name again. The drained relay still accepts, so a cached resolve would land
	/// right back on it. The drained session keeps delivering the live track until it
	/// closes at our handover cap, well before the peer's own deadline.
	///
	/// The sockets are real but the clock is manual, so the cap passes only when the
	/// test moves it: a slow host cannot close the drained session before it delivers.
	/// Over moq-lite-06 the subscription stays on the drained session, since each
	/// session's announcement serves an identity of its own.
	#[tokio::test]
	async fn a_fleet_drain_redials_through_a_fresh_resolve() {
		use futures_util::FutureExt;
		const HANDOVER: Duration = Duration::from_millis(500);
		const DEADLINE: Duration = Duration::from_secs(30);
		let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());

		// Two relays of one fleet, serving the same live broadcast.
		let origin = crate::origin::spawn();
		let broadcast = origin.route("cam", moq_net::origin::RouteOptions::default()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		let (addr_a, mut accepted_a, _task_a) = serve(origin.clone()).await;
		let (addr_b, mut accepted_b, _task_b) = serve(origin.clone()).await;

		// Unique to this test: the table is process-wide.
		const HOST: &str = "fleet-drain.test";
		crate::resolve::hosts::point(HOST, [addr_a]);

		let subscriber = crate::origin::spawn();
		let mut config = crate::connect::Config::default();
		config.goaway.handover = Some((HANDOVER).into());
		config.backoff.initial = Some((FAST).into());
		let client = healthy_after(FAST, config).unwrap().with_subscriber(subscriber.clone());
		let url: Url = format!("tcp://{HOST}:1/").parse().unwrap();
		let connection = client.connect(url);

		let session_a = accepted_a.recv().await.unwrap();

		let cam = subscriber
			.consume()
			.follow("cam", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut sub = cam.track("video").unwrap().subscribe(None).await.unwrap();

		append(&track, b"g0");
		let g0 = sub.recv_group().await.unwrap().unwrap();
		assert_eq!(g0.start, 0);

		// A session younger than the healthy bar counts as redirected immediately and
		// waits out a backoff, which this test is not about.
		clock.advance(FAST);

		// Withdraw A from DNS, then drain it.
		crate::resolve::hosts::point(HOST, [addr_b]);
		let drained = kio::clock::now();
		session_a
			.goaway(moq_net::goaway::Goaway::new().with_timeout(Some(DEADLINE)))
			.unwrap();

		let _session_b = accepted_b
			.recv()
			.await
			.expect("never redialed through the fresh resolve");
		// The handover runs from here, so the clock must not move first.
		replaced(&connection.monitor()).await;

		append(&track, b"g1");
		let mut g1 = sub.recv_group().await.unwrap().unwrap();
		assert_eq!(g1.start, 1, "delivery continues at the next group during the handover");
		assert_eq!(g1.read_frame().await.unwrap().unwrap().payload[..], b"g1"[..]);
		assert!(
			session_a.closed().now_or_never().is_none(),
			"the drained session closed before its handover cap while still serving"
		);

		clock.advance(HANDOVER);
		session_a.closed().await;
		assert_eq!(
			drained.elapsed(),
			HANDOVER,
			"the old session closed at the handover cap, not the peer's deadline"
		);
		assert!(
			accepted_a.try_recv().is_err(),
			"a cached resolve redialed the drained relay"
		);
	}

	/// A replacement that drops while the drained session still serves leaves the handle
	/// on that session, reporting Migrating rather than a Disconnected that would claim
	/// nothing serves. Its subscription keeps delivering through the handover.
	#[tokio::test]
	async fn a_dropped_replacement_hands_back_to_the_draining_session() {
		kio::clock::host_time(); // real TCP sockets
		const WAIT: Duration = Duration::from_secs(10);

		let origin = crate::origin::spawn();
		let broadcast = origin.route("cam", moq_net::origin::RouteOptions::default()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		let (addr_a, mut accepted_a, _task_a) = serve(origin.clone()).await;
		let (addr_b, mut accepted_b, _task_b) = serve(origin.clone()).await;

		// Unique to this test: the table is process-wide.
		const HOST: &str = "dropped-replacement.test";
		crate::resolve::hosts::point(HOST, [addr_a]);

		let subscriber = crate::origin::spawn();
		let mut config = crate::connect::Config::default();
		// Long enough that only the replacement's drop can change what serves.
		config.goaway.handover = Some((WAIT * 3).into());
		config.backoff.initial = Some((FAST).into());
		let client = healthy_after(FAST, config).unwrap().with_subscriber(subscriber.clone());
		let connection = client.connect(url(&format!("tcp://{HOST}:1/"))).await.unwrap();
		let monitor = connection.monitor();
		let session_a = kio::clock::timeout(WAIT, accepted_a.recv()).await.unwrap().unwrap();

		let cam = kio::clock::timeout(WAIT, subscriber.consume().follow("cam", None).unwrap().available())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let mut sub = cam.track("video").unwrap().subscribe(None).await.unwrap();
		append(&track, b"g0");
		let g0 = kio::clock::timeout(WAIT, sub.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(g0.start, 0);

		crate::resolve::hosts::point(HOST, [addr_b]);
		outlast_fast().await;
		session_a.goaway(moq_net::goaway::Goaway::new()).unwrap();
		let session_b = kio::clock::timeout(WAIT, accepted_b.recv()).await.unwrap().unwrap();
		let mut watch = kio::clock::timeout(WAIT, replaced(&monitor)).await.unwrap();

		// The redial after B's drop fails, so no new session can replace the handed-back one
		// before the checks read it; a failed redial still reports Migrating.
		let dead = dead().await;
		let dead = dead.socket_addrs(|| None).unwrap();
		crate::resolve::hosts::point(HOST, dead);
		session_b.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		let state = kio::clock::timeout(WAIT, watch.changed()).await.unwrap().unwrap();
		assert!(
			matches!(
				state.phase,
				Phase::Migrating {
					transport: crate::Transport::Tcp,
					..
				}
			),
			"{:?}",
			state.phase
		);
		let live = connection.live().expect("the handle dropped the serving session");
		assert!(
			matches!(live.draining.poll(&kio::Waiter::noop()), Poll::Ready(Ok(_))),
			"the handle serves on a session other than the drained one"
		);
		assert!(monitor.stats().is_some());

		append(&track, b"g1");
		let g1 = kio::clock::timeout(WAIT, sub.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(g1.start, 1, "the drained session stopped delivering");
	}

	/// Wait until a second session replaced the first, returning the cursor that saw it.
	async fn replaced(monitor: &Monitor) -> Watch {
		let mut watch = monitor.watch();
		let mut state = watch.current();
		while !matches!(state.phase, Phase::Connected { .. }) || state.connects < 2 {
			state = watch.changed().await.unwrap();
		}
		watch
	}

	/// A subscription to a track `origin` publishes, read through `subscriber`, so the
	/// session carrying it is not idle while the returned subscriber lives.
	async fn reading(
		origin: &moq_net::origin::Producer,
		subscriber: &moq_net::origin::Producer,
		name: &str,
	) -> (
		moq_net::origin::Route,
		moq_net::track::Producer,
		moq_net::track::Subscriber,
	) {
		const WAIT: Duration = Duration::from_secs(10);
		let broadcast = origin.route(name, moq_net::origin::RouteOptions::default()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		let remote = kio::clock::timeout(WAIT, subscriber.consume().follow(name, None).unwrap().available())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
		(broadcast, track, sub)
	}

	/// A drain while a GOAWAY handover still waits for its replacement sends this side's
	/// GOAWAY on the session that serves, which is also the handover's predecessor, and
	/// holds it while it carries a subscription, to the timeout, instead of closing it
	/// as the predecessor.
	#[tokio::test]
	async fn a_drain_mid_handover_holds_the_serving_session() {
		kio::clock::host_time(); // real TCP sockets
		const WAIT: Duration = Duration::from_secs(10);
		const DRAIN: Duration = Duration::from_secs(3);

		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin.clone()).await;

		// Unique to this test: the table is process-wide.
		const HOST: &str = "drain-mid-handover.test";
		crate::resolve::hosts::point(HOST, [addr]);

		let subscriber = crate::origin::spawn();
		let mut config = crate::connect::Config::default();
		config.goaway.handover = Some((WAIT * 3).into());
		config.backoff.initial = Some((FAST).into());
		let connection = healthy_after(FAST, config)
			.unwrap()
			.with_subscriber(subscriber.clone())
			.connect(url(&format!("tcp://{HOST}:1/")))
			.await
			.unwrap();
		let monitor = connection.monitor();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		let _reading = reading(&origin, &subscriber, "cam").await;
		outlast_fast().await;

		// The replacement can never connect, so the drained session keeps serving.
		let dead = dead().await;
		crate::resolve::hosts::point(HOST, dead.socket_addrs(|| None).unwrap());
		session.goaway(moq_net::goaway::Goaway::new()).unwrap();
		let mut watch = monitor.watch();
		let mut state = watch.current();
		while !matches!(state.phase, Phase::Migrating { .. }) {
			state = kio::clock::timeout(WAIT, watch.changed()).await.unwrap().unwrap();
		}
		assert!(
			connection.predecessor().is_none(),
			"the serving session is not yet a predecessor"
		);

		let started = kio::clock::now();
		let drained = tokio::spawn(crate::runtime::boxed(connection.drain(DRAIN)));
		let draining = session.draining();
		kio::clock::timeout(WAIT, kio::wait(|waiter| draining.poll(waiter)))
			.await
			.expect("the peer never heard the GOAWAY")
			.expect("the session closed without one");
		assert!(
			kio::clock::timeout(DRAIN / 2, session.closed()).await.is_err(),
			"the serving session closed as its own predecessor"
		);
		assert!(
			kio::clock::timeout(WAIT, drained).await.unwrap().unwrap().is_err(),
			"the drain timeout did not close the session"
		);
		assert!(started.elapsed() >= DRAIN, "closed after {:?}", started.elapsed());
	}

	/// The stop decision captures the published session under its close lock, so a caller can
	/// revoke that exact session before the drain sends a GOAWAY. The ordinary live view remains
	/// readable through a clone, which is why a pre-stop snapshot alone cannot prove capture.
	#[tokio::test]
	async fn atomic_drain_snapshot_captures_a_just_published_session_before_goaway() {
		kio::clock::host_time();
		const WAIT: Duration = Duration::from_secs(10);
		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin).await;
		let connecting = client().connect(url(&format!("tcp://{addr}/")));
		// Negative control: before the first publication there is no session for a
		// pre-stop live snapshot to capture.
		assert!(
			connecting.live().is_none(),
			"the pre-publication snapshot must be empty"
		);
		let connection = connecting.clone().await.unwrap();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		assert!(connection.live().is_some());
		// The session was published immediately before retirement. The stop lock
		// must capture that exact publication before it can be drained.
		let drain = connecting.start_drain(Duration::from_secs(5));
		assert!(
			connection.live().is_some(),
			"negative control: stopping leaves the ordinary live view observable through a clone"
		);
		let snapshot = drain.live_snapshot().expect("stop captured the published live session");
		snapshot.abort(moq_net::SessionError::Internal.into());
		kio::clock::timeout(WAIT, session.closed()).await.unwrap();
		let _ = drain.finish().await;
	}

	/// A drained session that a peer relay keeps serving closes once nothing reads through
	/// it, well before the drain's timeout, and the drain reports that clean close.
	#[tokio::test]
	async fn a_drain_closes_the_session_once_it_carries_nothing() {
		kio::clock::host_time(); // real TCP sockets
		const WAIT: Duration = Duration::from_secs(10);
		// Far past every wait below, so only the idle close can end the drain in time.
		const DRAIN: Duration = Duration::from_secs(600);

		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin.clone()).await;
		let subscriber = crate::origin::spawn();
		let connection = crate::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.with_subscriber(subscriber.clone())
			.connect(url(&format!("tcp://{addr}/")))
			.await
			.unwrap();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		let reading = reading(&origin, &subscriber, "cam").await;

		let drained = tokio::spawn(crate::runtime::boxed(connection.drain(DRAIN)));
		let draining = session.draining();
		kio::clock::timeout(WAIT, kio::wait(|waiter| draining.poll(waiter)))
			.await
			.expect("the peer never heard the GOAWAY")
			.expect("the session closed without one");
		assert!(
			kio::clock::timeout(Duration::from_millis(500), session.closed())
				.await
				.is_err(),
			"closed while a reader still read through it"
		);

		drop(reading);
		kio::clock::timeout(WAIT, drained)
			.await
			.expect("the idle session was held open")
			.unwrap()
			.expect("the idle close failed");
		kio::clock::timeout(WAIT, session.closed())
			.await
			.expect("the peer still holds the session");
	}

	/// A [`Hold`] keeps a drained session open while it carries nothing, and the drain
	/// closes it once the hold drops.
	#[tokio::test]
	async fn a_hold_keeps_an_idle_drained_session_open() {
		kio::clock::host_time(); // real TCP sockets
		const WAIT: Duration = Duration::from_secs(10);
		const DRAIN: Duration = Duration::from_secs(600);

		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin).await;
		let connection = crate::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.connect(url(&format!("tcp://{addr}/")));
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		let connection = kio::clock::timeout(WAIT, connection).await.unwrap().unwrap();

		let hold = connection.hold();
		let drained = tokio::spawn(crate::runtime::boxed(connection.drain(DRAIN)));
		let draining = session.draining();
		kio::clock::timeout(WAIT, kio::wait(|waiter| draining.poll(waiter)))
			.await
			.expect("the peer never heard the GOAWAY")
			.expect("the session closed without one");
		assert!(
			kio::clock::timeout(Duration::from_millis(500), session.closed())
				.await
				.is_err(),
			"closed while held"
		);

		drop(hold);
		kio::clock::timeout(WAIT, drained)
			.await
			.expect("the released session was held open")
			.unwrap()
			.expect("the idle close failed");
	}

	/// A [`Hold`] taken while a drain decides the session is idle waits for that decision,
	/// so it never slips in between the hold count and the idle check.
	#[test]
	fn a_hold_taken_mid_decision_waits_for_it() {
		let holds = kio::Producer::<usize>::default();
		let consumer = holds.consume();
		let order = std::sync::Mutex::new(Vec::new());
		let (trying, started) = std::sync::mpsc::channel();
		std::thread::scope(|scope| {
			let decided = poll_released(&consumer, &kio::Waiter::noop(), |_| {
				scope.spawn(|| {
					trying.send(()).unwrap();
					*holds.write().ok().unwrap() += 1;
					order.lock().unwrap().push("held");
				});
				started.recv().unwrap();
				// Give the hold every chance to land; it never can while the decision holds the count.
				for _ in 0..10_000 {
					if !order.lock().unwrap().is_empty() {
						break;
					}
					std::thread::yield_now();
				}
				order.lock().unwrap().push("decided");
				Poll::Ready(())
			});
			assert!(decided.is_ready());
		});
		assert_eq!(
			*order.lock().unwrap(),
			["decided", "held"],
			"a hold landed mid-decision"
		);
	}

	/// A [`Hold`] taken once a drain is waiting on a session's last reader still holds the
	/// session open after that reader leaves.
	#[tokio::test]
	async fn a_hold_taken_mid_drain_still_holds() {
		kio::clock::host_time(); // real TCP sockets
		const WAIT: Duration = Duration::from_secs(10);
		const DRAIN: Duration = Duration::from_secs(600);

		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin.clone()).await;
		let subscriber = crate::origin::spawn();
		let connection = crate::connect::Config::default()
			.init(Default::default())
			.unwrap()
			.with_subscriber(subscriber.clone())
			.connect(url(&format!("tcp://{addr}/")))
			.await
			.unwrap();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
		let reading = reading(&origin, &subscriber, "cam").await;

		let clone = connection.clone();
		let drained = tokio::spawn(crate::runtime::boxed(connection.drain(DRAIN)));
		let draining = session.draining();
		kio::clock::timeout(WAIT, kio::wait(|waiter| draining.poll(waiter)))
			.await
			.expect("the peer never heard the GOAWAY")
			.expect("the session closed without one");

		let hold = clone.hold();
		drop(reading);
		assert!(
			kio::clock::timeout(Duration::from_millis(500), session.closed())
				.await
				.is_err(),
			"closed while held"
		);

		drop(hold);
		kio::clock::timeout(WAIT, drained)
			.await
			.expect("the released session was held open")
			.unwrap()
			.expect("the idle close failed");
	}

	/// Under [`Restart::Handoff`] an empty-URI GOAWAY that drains a session before it is
	/// healthy changes nothing while the peer keeps the session: no migration and no redial.
	/// Its close then reconnects like any drop.
	#[tokio::test]
	async fn a_handoff_restart_of_a_young_session_redials_only_once_it_closes() {
		const WAIT: Duration = Duration::from_secs(10);

		let origin = crate::origin::spawn();
		let (addr, mut accepted, _task) = serve(origin.clone()).await;

		let subscriber = crate::origin::spawn();
		let mut config = crate::connect::Config::default();
		config.backoff.initial = Some((FAST).into());
		let client = healthy_after(Duration::from_secs(3600), config)
			.unwrap()
			.with_subscriber(subscriber.clone())
			.with_restart(Restart::Handoff);
		let connection = client.connect(url(&format!("tcp://{addr}/"))).await.unwrap();
		let session = kio::clock::timeout(WAIT, accepted.recv()).await.unwrap().unwrap();

		session.goaway(moq_net::goaway::Goaway::new()).unwrap();

		// A broadcast announced after the GOAWAY still arrives: the drained session serves.
		let _late = origin.route("late", moq_net::origin::RouteOptions::default()).unwrap();
		kio::clock::timeout(WAIT, subscriber.consume().follow("late", None).unwrap().available())
			.await
			.expect("the drained session stopped serving")
			.unwrap()
			.unwrap();
		assert!(
			matches!(
				connection.live().unwrap().draining.poll(&kio::Waiter::noop()),
				Poll::Ready(Ok(_))
			),
			"the GOAWAY never arrived"
		);
		assert!(connection.connected(), "the loop left the session");
		assert!(accepted.try_recv().is_err(), "redialed while the session served");

		outlast_fast().await;
		session.abort(moq_net::Error::Session(moq_net::SessionError::GoawayTimeout));
		kio::clock::timeout(WAIT, reaches(&connection, disconnected))
			.await
			.unwrap()
			.unwrap();
		kio::clock::timeout(WAIT, reaches(&connection, connected))
			.await
			.unwrap()
			.unwrap();
		let _replacement = kio::clock::timeout(WAIT, accepted.recv())
			.await
			.expect("never redialed after the close")
			.unwrap();
	}

	fn fallback_version() -> moq_net::Version {
		"moq-lite-07".parse().unwrap()
	}

	/// A client offering only [`fallback_version`], dialing over in-memory qmux sessions to a
	/// server publishing `origin`, and sending each server session it accepts with whether a
	/// probe reached it.
	///
	/// A dial lands on WebSocket, as the race does while UDP is blocked, and records the win
	/// the way the race would. A probe fails while `blocked` holds and otherwise reaches what
	/// stands in for QUIC.
	pub(super) fn fallback_client(
		origin: moq_net::origin::Producer,
		blocked: std::sync::Arc<std::sync::atomic::AtomicBool>,
		accepted: tokio::sync::mpsc::UnboundedSender<(bool, moq_net::Session)>,
	) -> Client {
		use std::sync::atomic::Ordering;

		// A client qmux session whose server side accepts the MoQ handshake in the background.
		let serve = {
			let (origin, accepted) = (origin.clone(), accepted.clone());
			move |probe: bool| {
				let (origin, accepted) = (origin.clone(), accepted.clone());
				async move {
					let (client, server) = qmux_pair().await;
					tokio::spawn(crate::runtime::boxed(async move {
						let versions = moq_net::Versions::from(fallback_version());
						let server_config = moq_net::Server::new().with_versions(versions).with_publisher(&origin);
						if let Ok((session, driver)) =
							server_config.accept(moq_net::clock::Instant::now(), server).await
						{
							tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
							let _ = accepted.send((probe, session));
						}
					}));
					client
				}
			}
		};

		let config = crate::connect::Config {
			version: vec![fallback_version()],
			..Default::default()
		};
		let mut client = config.init(Default::default()).unwrap();
		let dial = serve.clone();
		client.dialer = Some(std::sync::Arc::new(
			move |addr: crate::connect::Addr, moq: moq_net::Client, _| {
				let transport = dial(false);
				Box::pin(async move {
					let session = connect_session(&moq, transport.await).await?;
					crate::websocket::remember(addr.url());
					Ok(crate::client::Dialed::new(session, crate::Transport::WebSocket, None))
				})
			},
		));
		client.prober = Some(std::sync::Arc::new(move |_addr: crate::connect::Addr| {
			let blocked = blocked.load(Ordering::SeqCst);
			let transport = serve(true);
			Box::pin(async move {
				match blocked {
					true => Err(Error::ConnectFailed),
					false => Ok(transport.await),
				}
			})
		}));
		client
	}

	/// A connected in-memory qmux client and server, negotiating [`fallback_version`].
	pub(super) async fn qmux_pair() -> (qmux::Session, qmux::Session) {
		let versions = moq_net::Versions::from(fallback_version());
		let config = || {
			let mut config = qmux::Config::new(qmux::Version::QMux01);
			config.protocol = qmux::Protocol::Negotiate(versions.alpns().iter().map(|alpn| alpn.to_string()).collect());
			config
		};
		let (client, server) = tokio::io::duplex(64 * 1024);
		let (client, server) = tokio::try_join!(
			qmux::Session::connect(qmux::transport::Stream::new(client), config()),
			qmux::Session::accept(qmux::transport::Stream::new(server), config())
		)
		.unwrap();
		(crate::spawn_qmux(client), crate::spawn_qmux(server))
	}

	/// The MoQ handshake a test dial runs over `transport`.
	async fn connect_session(moq: &moq_net::Client, transport: qmux::Session) -> crate::Result<moq_net::Session> {
		let (session, driver) = moq.connect(moq_net::clock::Instant::now(), transport).await?;
		tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
		Ok(session)
	}

	/// A link that fell back to WebSocket while UDP was blocked moves back to QUIC once a
	/// probe gets through, without dropping the subscription it carries, and gives the race
	/// back QUIC's head start. Until then it stays on WebSocket, probing no faster than the
	/// backoff allows.
	#[tokio::test(start_paused = true)]
	async fn a_websocket_fallback_returns_to_quic_once_udp_works() {
		use std::sync::atomic::{AtomicBool, Ordering};
		const WAIT: Duration = Duration::from_secs(5);
		// Past the first three probes' longest waits (10 s, 20 s, 40 s), short of the fourth.
		const OUTAGE: Duration = Duration::from_secs(71);
		// The longest the fourth probe waits after the third.
		const BOUND: Duration = Duration::from_secs(80);

		let origin = crate::origin::spawn();
		let broadcast = origin.route("cam", moq_net::origin::RouteOptions::default()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		let blocked = std::sync::Arc::new(AtomicBool::new(true));
		let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();

		let subscriber = crate::origin::spawn();
		let client = fallback_client(origin.clone(), blocked.clone(), accepted).with_subscriber(subscriber.clone());
		let url = url("https://fallback-returns.test/");
		let connection = kio::clock::timeout(WAIT, client.connect(url.clone()))
			.await
			.unwrap()
			.unwrap();
		let live = connection.live().unwrap();
		assert_eq!(live.transport, crate::Transport::WebSocket);
		assert_eq!(live.observed_address, None);
		assert!(crate::websocket::won(&url));
		let (probe, fallback) = sessions.recv().await.unwrap();
		assert!(!probe);

		let cam = kio::clock::timeout(WAIT, subscriber.consume().follow("cam", None).unwrap().available())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let mut sub = cam.track("video").unwrap().subscribe(None).await.unwrap();
		append(&track, b"g0");
		let g0 = kio::clock::timeout(WAIT, sub.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(g0.start, 0);

		// Every probe fails while UDP is blocked, and the link keeps serving on WebSocket.
		kio::clock::sleep(OUTAGE).await;
		assert_eq!(connection.live().unwrap().transport, crate::Transport::WebSocket);
		assert_eq!(connection.connects(), 1);
		assert!(sessions.try_recv().is_err(), "a failed probe connected");

		blocked.store(false, Ordering::SeqCst);
		let (probe, _preferred) = kio::clock::timeout(BOUND, sessions.recv())
			.await
			.expect("never probed QUIC within the backoff bound")
			.unwrap();
		assert!(probe, "redialed instead of probing");
		kio::clock::sleep(Duration::from_millis(1)).await;
		assert_eq!(connection.live().unwrap().transport, crate::Transport::WebTransport);
		assert_eq!(connection.connects(), 2);
		assert!(connection.connected(), "the move went through a disconnect");
		assert!(!crate::websocket::won(&url), "the race still skips QUIC's head start");

		append(&track, b"g1");
		let mut g1 = kio::clock::timeout(WAIT, sub.recv_group())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(g1.start, 1, "the subscription dropped across the move");
		assert_eq!(g1.read_frame().await.unwrap().unwrap().payload[..], b"g1"[..]);

		// The fallback session drains, closing within the handover window.
		kio::clock::timeout(Duration::from_secs(11), fallback.closed())
			.await
			.expect("the fallback session outlived its handover");
	}

	/// A fallback session left for a replacement that never comes up serves on past the whole
	/// handover window, and closing the connection then still drains it gracefully.
	#[tokio::test(start_paused = true)]
	async fn closing_a_left_fallback_past_its_handover_drains_it() {
		use std::sync::atomic::{AtomicBool, Ordering};
		const WAIT: Duration = Duration::from_secs(60);
		let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
		let mut client = fallback_client(
			crate::origin::spawn(),
			std::sync::Arc::new(AtomicBool::new(false)),
			accepted,
		);
		// The probe reaches a peer that never answers the MoQ handshake, and every redial fails.
		let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		client.prober = Some(std::sync::Arc::new(move |_addr: crate::connect::Addr| {
			let held = held.clone();
			Box::pin(async move {
				let (client, server) = qmux_pair().await;
				held.lock().unwrap().push(server);
				Ok(client)
			})
		}));
		let dial = client.dialer.take().unwrap();
		let dialed = AtomicBool::new(false);
		client.dialer = Some(std::sync::Arc::new(move |addr, moq, record| {
			match dialed.swap(true, Ordering::SeqCst) {
				false => dial(addr, moq, record),
				true => Box::pin(async { Err(Error::ConnectFailed) }),
			}
		}));

		let connection = kio::clock::timeout(WAIT, client.connect(url("https://fallback-left.test/")))
			.await
			.unwrap()
			.unwrap();
		let (_, server) = sessions.recv().await.unwrap();
		let monitor = connection.monitor();
		let mut watch = monitor.watch();
		let mut state = watch.current();
		while !matches!(state.phase, Phase::Migrating { .. }) {
			state = kio::clock::timeout(WAIT, watch.changed()).await.unwrap().unwrap();
		}
		kio::clock::sleep(Duration::from_secs(30)).await;
		assert!(
			futures_util::FutureExt::now_or_never(server.closed()).is_none(),
			"the only serving session was cut"
		);
		connection
			.close()
			.await
			.expect("the serving session was aborted, not drained");
	}

	/// A WebSocket win is provisional: once the session it brought up ends, the redial
	/// gives QUIC its head start again, since the outage that lost the race may be over.
	#[tokio::test(start_paused = true)]
	async fn a_websocket_session_ending_restores_the_quic_head_start() {
		const WAIT: Duration = Duration::from_secs(5);
		let blocked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
		let (accepted, mut sessions) = tokio::sync::mpsc::unbounded_channel();
		let client = fallback_client(crate::origin::spawn(), blocked, accepted);
		let url = url("https://fallback-ends.test/");
		let connection = kio::clock::timeout(WAIT, client.connect(url.clone()))
			.await
			.unwrap()
			.unwrap();
		let (_, server) = sessions.recv().await.unwrap();
		assert!(crate::websocket::won(&url));

		// Past the default healthy bar, so the end redials rather than ending the loop.
		kio::clock::sleep(Duration::from_secs(1)).await;
		server.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		kio::clock::timeout(WAIT, reaches(&connection, disconnected))
			.await
			.unwrap()
			.unwrap();
		assert!(!crate::websocket::won(&url), "the redial would skip QUIC's head start");
	}

	/// A WebSocket win that stalls before the peer answers its credential is no win: once the
	/// connect deadline fails it, the walk's next address, on the same host and port, gives
	/// QUIC its head start again.
	#[tokio::test(start_paused = true)]
	async fn a_stalled_websocket_session_restores_the_quic_head_start_for_the_next_address() {
		const WAIT: Duration = Duration::from_secs(60);
		let stalled = url("https://fallback-stalls.test/a");
		let next = url("https://fallback-stalls.test/b");
		// Whether each dial, in order, would skip QUIC's head start.
		let (skips, mut skipped) = tokio::sync::mpsc::unbounded_channel();

		let config = crate::connect::Config {
			version: vec![fallback_version()],
			..Default::default()
		};
		let mut client = config.init(Default::default()).unwrap();
		let stall = stalled.clone();
		client.dialer = Some(std::sync::Arc::new(
			move |addr: crate::connect::Addr, moq: moq_net::Client, _| {
				let skips = skips.clone();
				let withhold = addr.url() == &stall;
				Box::pin(async move {
					skips.send(crate::websocket::won(addr.url())).unwrap();
					let (client, server) = qmux_pair().await;
					tokio::spawn(crate::runtime::boxed(async move {
						let versions = moq_net::Versions::from(fallback_version());
						let mut handshake = moq_net::Server::new()
							.with_versions(versions)
							.handshake(moq_net::clock::Instant::now(), server)
							.await
							.unwrap();
						// Taking the requests and never answering them withholds the AUTH_OK.
						let _requests = withhold.then(|| handshake.requests());
						let (_session, driver) = handshake.ok().await.unwrap();
						moq_net::clock::run(driver).await
					}));
					let session = connect_session(&moq, client).await?;
					crate::websocket::remember(addr.url());
					Ok(crate::client::Dialed::new(session, crate::Transport::WebSocket, None))
				})
			},
		));

		let addrs = crate::connect::Addrs::new(stalled).or(next);
		let connection = kio::clock::timeout(WAIT, client.connect(addrs))
			.await
			.expect("never connected to the next address")
			.unwrap();
		assert_eq!(connection.live().unwrap().transport, crate::Transport::WebSocket);
		assert_eq!(skipped.recv().await, Some(false));
		assert_eq!(
			skipped.recv().await,
			Some(false),
			"the next address skipped QUIC's head start"
		);
	}

	/// A dial over in-memory qmux to `server`, which answers each auth request with what `grant`
	/// gives its token, for as long as the session lasts.
	async fn dial_granting(
		moq: moq_net::Client,
		server: moq_net::Server,
		grant: fn(&[u8]) -> moq_net::auth::Grant,
	) -> crate::Result<crate::client::Dialed> {
		let (client, transport) = qmux_pair().await;
		tokio::spawn(crate::runtime::boxed(async move {
			let mut handshake = server
				.with_versions(moq_net::Versions::from(fallback_version()))
				.handshake(moq_net::clock::Instant::now(), transport)
				.await
				.unwrap();
			let mut requests = handshake.requests();
			let (_session, driver) = handshake.ok().await.unwrap();
			tokio::spawn(crate::runtime::boxed(moq_net::clock::run(driver)));
			let mut issued = Vec::new();
			while let Some(request) = requests.next().await {
				let grant = grant(request.token());
				issued.push(request.accept(grant));
			}
		}));
		let session = connect_session(&moq, client).await?;
		Ok(crate::client::Dialed::new(session, crate::Transport::Tcp, None))
	}

	/// A configured token is held before its dial starts the session, so a broadcast
	/// published before the dial, which only that token's grant covers, waits for its
	/// answer instead of closing the session against the connection credential's grant.
	#[tokio::test(start_paused = true)]
	async fn a_publication_waits_for_a_configured_token() {
		let publish = crate::origin::spawn();
		let _route = publish.route("room", moq_net::origin::RouteOptions::default()).unwrap();
		let server_origin = crate::origin::spawn();

		let config = crate::connect::Config {
			version: vec![fallback_version()],
			..Default::default()
		};
		let mut client = config
			.init(Default::default())
			.expect("build client")
			.with_credentials(vec!["connection".parse().unwrap(), "publish".parse().unwrap()]);
		let server_dial = server_origin.clone();
		client.dialer = Some(std::sync::Arc::new(
			move |_addr: crate::connect::Addr, moq: moq_net::Client, _| {
				let server = moq_net::Server::new().with_subscriber(server_dial.clone());
				Box::pin(async move {
					// The connection credential grants nothing; only the configured token
					// covers the broadcast.
					let dialed = dial_granting(moq, server, |token| match token.is_empty() {
						true => moq_net::auth::Grant::default(),
						false => moq_net::auth::Grant::all(),
					})
					.await?;
					// Leave the session the time a multithreaded runtime may give it before the dial
					// returns: on the paused clock, every exchange the session can make lands first,
					// the connection credential's answer included.
					kio::clock::sleep(Duration::from_millis(10)).await;
					Ok(dialed)
				})
			},
		));

		let connection = client
			.with_publisher(&publish)
			.connect("moqt://relay.example.com/".parse::<Url>().unwrap())
			.await
			.expect("the dial failed");

		let mut announced = server_origin.consume().announced();
		let arrived = kio::clock::timeout(Duration::from_secs(5), announced.next())
			.await
			.expect("the broadcast never reached the server")
			.expect("the server's origin closed");
		assert!(matches!(arrived, moq_net::announce::Event::Present(update) if update.prefix.as_str() == "room"));
		assert!(
			connection.connected() && connection.connects() == 1,
			"the session closed before the configured token was answered"
		);
	}

	/// With dials, a peer unreachable at first ends the first connect as fixed tokens do, closing
	/// the dials it took. Connecting again with fresh dials, as an app retries, reaches the peer.
	#[tokio::test(start_paused = true)]
	async fn dials_fail_fast_until_established() {
		let config = crate::connect::Config {
			version: vec![fallback_version()],
			..Default::default()
		};
		let mut client = config.init(Default::default()).expect("build client");
		let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counted = attempts.clone();
		client.dialer = Some(std::sync::Arc::new(
			move |_addr: crate::connect::Addr, moq: moq_net::Client, _| {
				let attempt = counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				Box::pin(async move {
					if attempt == 0 {
						return Err(Error::Io(std::sync::Arc::new(std::io::Error::other("unreachable"))));
					}
					dial_granting(moq, moq_net::Server::new(), |_| moq_net::auth::Grant::all()).await
				})
			},
		));

		// Answer every dial, recording why the last one failed, until the dials end.
		let answer = |dials: &Dials| {
			let answerer = dials.clone();
			tokio::spawn(crate::runtime::boxed(async move {
				let mut failures = Vec::new();
				while let Some(dial) = answerer.next().await {
					failures.push(dial.failure().map(ToString::to_string));
					dial.present(vec![format!("sig-{}", failures.len()).parse().unwrap()]);
				}
				failures
			}))
		};
		let url = "moqt://relay.example.com/".parse::<Url>().unwrap();

		let dials = Dials::new();
		let failures = answer(&dials);
		let err = client
			.clone()
			.with_credentials(dials)
			.connect(url.clone())
			.await
			.expect_err("retried a peer unreachable at first");
		assert!(err.to_string().contains("unreachable"), "{err}");
		assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
		assert_eq!(
			failures.await.unwrap(),
			[None],
			"the failed connect left its dials open"
		);

		let dials = Dials::new();
		let failures = answer(&dials);
		let client = client.with_credentials(dials);
		let connection = client.connect(url.clone()).await.expect("the retry connected");
		// The dials serve one connection: a clone's later one ends instead of sharing them.
		let err = client
			.clone()
			.connect(url)
			.await
			.expect_err("a second connection shared the dials");
		assert_eq!(
			err.to_string(),
			Error::from(moq_net::reconnect::Failure::Taken).to_string()
		);
		connection.close().await.unwrap();
		assert_eq!(failures.await.unwrap(), [None]);
	}
}

#[cfg(test)]
mod duration_tests {
	use super::*;
	crate::cli::duration::test_config_duration!(
		initial_set_in_code_beats_parser_default,
		Backoff,
		initial,
		"--connect-backoff-initial",
		|c: &Backoff| c.initial(),
		|d| d
	);
	crate::cli::duration::test_config_duration!(
		max_set_in_code_beats_parser_default,
		Backoff,
		max,
		"--connect-backoff-max",
		|c: &Backoff| c.max(),
		Some
	);
	crate::cli::duration::test_config_duration!(
		timeout_set_in_code_beats_parser_default,
		Backoff,
		timeout,
		"--connect-backoff-timeout",
		|c: &Backoff| c.timeout(),
		Some
	);
	crate::cli::duration::test_config_duration!(
		handover_set_in_code_beats_parser_default,
		Handover,
		handover,
		"--connect-goaway-handover",
		|c: &Handover| c.resolve().handover,
		|d| d
	);
}
