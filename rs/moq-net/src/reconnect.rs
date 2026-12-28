//! Client connect policy: which of a peer's addresses to dial, how long each dial may
//! take, when to back off and when to give up, and how to follow a GOAWAY.
//!
//! [`Reconnect`] is a poll machine that does no I/O. The caller dials each [`Attempt`]
//! it asks for, reports the result with [`Reconnect::connected`] or
//! [`Reconnect::failed`], and otherwise polls it with the current time. The machine
//! watches each live session for its close and GOAWAY itself, keeps a drained
//! predecessor serving through its handover, and drops neither on the caller's behalf
//! until it reports [`Action::Done`]. A connected session serves only once the machine
//! reports it [`Action::Established`], so a caller never shows a refusal as connected.
//!
//! By default the policy fails fast until a session is established: the peer accepts the connection
//! credential (its SETUP, or on moq-lite-07 the AUTH_OK to the connection's own
//! credential) or drains the session with a GOAWAY. On moq-lite 03/04, which answer the
//! credential with nothing, staying up past [`Config::healthy`] establishes it too; a
//! version with an answer waits for it however long the session stays up. A failed walk,
//! or a session closed before then, ends the policy
//! with [`Action::Done`] carrying that error rather than retrying, so a setup mistake
//! surfaces at once instead of looping. Only a peer closing for lack of capacity
//! ([`Error::busy`]) is retried under [`Backoff`] before then, establishing nothing. Failing
//! fast covers a peer that refuses the session right
//! after connecting, as a relay rejecting a token on moq-lite 03 or later does. A client
//! started before its peer is reachable therefore exits, for its supervisor or app to
//! restart. Once a session has been established, a later failure backs off and retries
//! under [`Backoff`], so restarts and redeploys still recover. A policy given [`Dials`] fails fast
//! the same way; once established, the caller reads why each redial follows a failure on
//! [`Dial::failure`] and ends the policy by failing the dial.
//!
//! A caller whose session landed on a fallback transport says so with
//! [`Reconnect::fallback`]. The machine then asks for [`Action::Probe`]s of the preferred
//! transport on a slow backoff and, once one gets through, moves to it through the same
//! handover a GOAWAY uses: the old session drains, and on lite-07 its live tracks continue on
//! the replacement. lite-05/06 carry no instance, so their tracks end when the old session does.
//!
//! Every handover keeps the old session serving as the [`predecessor`](Reconnect::predecessor),
//! its routes ranked as draining at both ends, until it carries nothing and the replacement
//! holds its peer's initial announcements, or until its handover ends.

mod dials;
#[cfg(feature = "test-support")]
pub mod model;
mod redirect;
#[cfg(test)]
mod tests;

pub use dials::{Dial, Dials};
pub use redirect::Redirect;

use std::{collections::VecDeque, panic::AssertUnwindSafe, task::Poll, time::Duration};

use rand::RngExt;
use url::Url;

use crate::{Error, Session, auth, clock::Instant, goaway};
use redirect::{Redirects, Shown, endpoint};

/// How long one address gets before the walk moves to the peer's next one.
///
/// A black-holed address answers nothing rather than refusing, so without a bound the
/// transport's idle timeout would decide how long the remaining addresses wait. Only an
/// attempt with a later address to fall back on is worth bounding: cutting the last one
/// short just turns a slow connect into a failed one, on every reconnect cycle.
const ATTEMPT: Duration = Duration::from_secs(5);

/// The wait before the first probe of the preferred transport, before jitter.
///
/// Each failed probe doubles it, up to [`PROBE_MAX`]. A brief outage thus ends within
/// seconds to minutes of the preferred transport returning, while a target that never
/// reaches it pays for one handshake attempt every five minutes.
const PROBE_INITIAL: Duration = Duration::from_secs(10);

/// The longest wait between probes of the preferred transport, before jitter.
const PROBE_MAX: Duration = Duration::from_secs(300);

/// When to redial after a failure and when to give up.
///
/// Retries start after the first established session unless enabled earlier
/// with [`Reconnect::with_retry_from_startup`], or the peer closes for lack of capacity
/// ([`Error::busy`]).
///
/// A session is established once the peer accepts the connection credential or drains the
/// session with a GOAWAY, or, on a version with no answer to the credential (moq-lite
/// 03/04), once it stays up past `healthy`.
///
/// `initial` and `multiplier` set the wait before each retry, and `max` caps it. The
/// enclosing [`Config::healthy`] decides which sessions count as failed attempts. The delays carry jitter,
/// so a fleet knocked offline together does not reconnect in lockstep. `timeout` bounds
/// every failure; a settled rejection, malformed protocol input, or invalid local
/// configuration stops retrying. A GOAWAY naming no new URI is no failure: a restarting
/// peer sends one to each session until it goes, and each of those serves, so it
/// restarts the timeout instead.
///
/// A GOAWAY off a healthy session migrates at once, unless the run of redirects, among
/// sessions that each lived less than `max`, has looped back through an endpoint. The loop
/// check keeps one endpoint, so it catches a cycle within a few laps rather than at the
/// first revisit: A to B, B to C, C to B is followed once before it is caught. Peers
/// redirecting in a loop then wait out this backoff and count against the timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub struct Backoff {
	/// Delay before the first redial. Later delays grow from it, so zero turns retry
	/// waiting off entirely; an immediate close still counts as a failed attempt and
	/// spends the timeout. With the default delay (200 ms) and cap, a healthy session's
	/// drop schedules a 50–200 ms wait unless the retry timeout expires first.
	/// Raise the delay to spare a fragile peer.
	pub initial: Duration,
	/// Growth of the delay after each failure. 0 or 1 keeps it constant. Defaults to 2.
	pub multiplier: u32,
	/// Cap on the delay, which caps `initial` too. `None` leaves it uncapped. Defaults to 5 s.
	pub max: Option<Duration>,
	/// How long to keep retrying before giving up. `None` (the default) retries forever, so
	/// an outage of any length recovers on its own; a caller that can react to a persistent
	/// failure sets one. Zero gives up at the first failure.
	///
	/// No new walk of the peer's addresses starts once it has passed, but one under way
	/// finishes: each address but the last gets up to 5 s, and the last runs to
	/// [`Config::timeout`], so a handshake slower than this still lands. Giving up can
	/// therefore take up to one whole walk longer. Resets after a healthy session outside a
	/// redirect loop.
	pub timeout: Option<Duration>,
}

impl Default for Backoff {
	fn default() -> Self {
		Self {
			initial: Duration::from_millis(200),
			multiplier: 2,
			max: Some(Duration::from_secs(5)),
			timeout: None,
		}
	}
}

/// How a connection hands over to a new session after a peer's GOAWAY.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub struct Handover {
	/// What to do with the URI the GOAWAY names. Defaults to [`Redirect::SameHost`].
	pub redirect: Redirect,
	/// The longest the old session keeps serving beside its replacement. Defaults to 10 s.
	///
	/// Counts from when the replacement is established, and starts over with the next one if it
	/// closes. A deadline the peer's GOAWAY names ends it sooner. Until a replacement is
	/// established the old session serves on, unless its peer closes it or the redials give up
	/// (see [`Backoff::timeout`]).
	///
	/// The old session closes sooner, once its replacement is up and holds its peer's initial
	/// announcements, and it carries no subscription or fetch.
	pub handover: Duration,
}

impl Default for Handover {
	fn default() -> Self {
		Self {
			redirect: Redirect::default(),
			handover: Duration::from_secs(10),
		}
	}
}

/// What to do when a peer's GOAWAY names no URI, meaning it is restarting where we reached it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum Restart {
	/// Redial the same addresses at once while the drained session keeps serving. Right for
	/// an address that can lead to another node, such as a fleet name a fresh resolve moves
	/// off the drained one. The default.
	#[default]
	Redial,
	/// Redial the same addresses once, as [`Self::Redial`] does, and keep serving on the
	/// drained session meanwhile. A redial that reaches the draining process again, which
	/// drains it before it is [healthy](Config::healthy), then keeps serving until the peer
	/// closes it, and the connection reconnects as after any drop.
	///
	/// Right for an address that names one node which may start its replacement beside the
	/// draining process, as a relay with `[handoff]` does: the one redial reaches the
	/// replacement. A node that restarts in place costs a single extra session to the
	/// draining process rather than one per backoff. The peer must close the session
	/// itself, as a relay does at its drain deadline.
	Handoff,
}

/// Whether a connection ends after its first session or redials after failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum Mode {
	/// Connect once and end when the session ends.
	Once,
	/// Redial with the configured backoff, GOAWAY handover, and restart policy.
	Redial {
		/// Retry pacing.
		backoff: Backoff,
		/// GOAWAY handover policy.
		goaway: Handover,
		/// Restart handling.
		restart: Restart,
	},
}

impl Default for Mode {
	fn default() -> Self {
		Self::Redial {
			backoff: Backoff::default(),
			goaway: Handover::default(),
			restart: Restart::default(),
		}
	}
}

/// The whole connect policy for one peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub struct Config {
	/// Whether to connect once or redial with the nested policy.
	pub mode: Mode,
	/// The deadline for one dial and its handshake, through the peer's answer to the credential
	/// on a version that has one. `None` waits forever. Defaults to 30 s.
	pub timeout: Option<Duration>,
	/// How long a session must stay up to count as healthy. Must be nonzero. Defaults to 1 s.
	pub healthy: Duration,
	/// Whether the dial pins a certificate fingerprint, which verifies only the host it
	/// was configured for, so a GOAWAY may not move an encrypted dial to another host.
	pub pinned: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			mode: Mode::default(),
			timeout: Some(Duration::from_secs(30)),
			healthy: Duration::from_secs(1),
			pinned: false,
		}
	}
}

impl Config {
	fn once(&self) -> bool {
		matches!(self.mode, Mode::Once)
	}

	fn backoff(&self) -> Backoff {
		match self.mode {
			Mode::Once => Backoff::default(),
			Mode::Redial { backoff, .. } => backoff,
		}
	}

	fn goaway(&self) -> Handover {
		match self.mode {
			Mode::Once => Handover::default(),
			Mode::Redial { goaway, .. } => goaway,
		}
	}

	fn restart(&self) -> Restart {
		match self.mode {
			Mode::Once => Restart::default(),
			Mode::Redial { restart, .. } => restart,
		}
	}

	#[cfg(test)]
	fn backoff_mut(&mut self) -> &mut Backoff {
		if matches!(self.mode, Mode::Once) {
			self.mode = Mode::default();
		}
		let Mode::Redial { backoff, .. } = &mut self.mode else {
			unreachable!()
		};
		backoff
	}

	#[cfg(test)]
	fn goaway_mut(&mut self) -> &mut Handover {
		if matches!(self.mode, Mode::Once) {
			self.mode = Mode::default();
		}
		let Mode::Redial { goaway, .. } = &mut self.mode else {
			unreachable!()
		};
		goaway
	}

	#[cfg(test)]
	fn restart_mut(&mut self) -> &mut Restart {
		if matches!(self.mode, Mode::Once) {
			self.mode = Mode::default();
		}
		let Mode::Redial { restart, .. } = &mut self.mode else {
			unreachable!()
		};
		restart
	}
}

/// Whether [`Reconnect::set_targets`] moves a live session whose target is still listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum TargetSwitch {
	/// Keep the session. The next redial walks the new list.
	#[default]
	Keep,
	/// Hand over when an update lists a target ahead of the session's own that was not ahead of
	/// it before, such as a restored primary.
	Failback,
}

/// One of a peer's addresses, as the caller dials it.
pub trait Target: Clone + From<Url> {
	/// The URL a dial reaches, which a GOAWAY redirect is judged against.
	fn url(&self) -> &Url;

	/// Whether the dial skips resolving the URL for fixed socket addresses, which a
	/// GOAWAY redirect cannot carry over.
	fn fixed(&self) -> bool;
}

impl Target for Url {
	fn url(&self) -> &Url {
		self
	}

	fn fixed(&self) -> bool {
		false
	}
}

/// What a failed dial means for the address walk, judged by the caller from the address
/// and the peer's answer rather than the error's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum Verdict {
	/// This address failed; try the next, then back off and retry.
	Retry,
	/// This address can never work, such as an unsupported scheme. Give up unless
	/// another address fails transiently.
	Unusable,
	/// The peer's answer for every address, such as an HTTP 404: stop the walk, then
	/// back off and retry.
	Settled,
	/// The peer lacks the capacity for now ([`Error::busy`]): as [`Self::Retry`], but the walk
	/// retries even before the first session.
	Busy,
}

/// A failure the policy itself decides on.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[cfg_attr(feature = "test-support", derive(Hash))]
pub enum Failure {
	/// A caller-configured URL carries `?jwt=` beside configured tokens or a dial signer.
	#[error("a caller-configured URL carrying ?jwt= cannot be combined with tokens or dials")]
	UrlJwtWithTokens,
	/// An address with another to fall back on did not connect in time.
	#[error("timed out connecting to {0}")]
	Attempt(String),
	/// A dial and its handshake outlasted [`Config::timeout`].
	#[error("connect timed out after {0:?}")]
	Timeout(Duration),
	/// The retry window ran out; carries the last failure's message.
	#[error("reconnect timed out after {after:?}{}", last.as_ref().map(|last| format!(": {last}")).unwrap_or_default())]
	Exhausted {
		/// The retry window.
		after: Duration,
		/// Why the last attempt failed, if one did.
		last: Option<String>,
	},
	/// Peers redirected the connection around in a loop.
	#[error("redirect loop")]
	Loop,
	/// The peer redirected a session elsewhere before it was healthy.
	#[error("peer redirected immediately")]
	Redirected,
	/// The redirect a GOAWAY named breaks the [`Redirect`] policy; carries why.
	#[error("refused GOAWAY redirect: {0}")]
	Refused(&'static str),
	/// A GOAWAY named a redirect for a target dialing fixed socket addresses.
	#[error("a GOAWAY redirected a target dialing fixed socket addresses")]
	Fixed,
	/// A [`Dial`] was dropped without an answer.
	#[error("a dial was dropped unanswered")]
	Unanswered,
	/// The [`Dials`] given to [`Reconnect::with_dials`] already serve another policy.
	#[error("these dials already serve another connection")]
	Taken,
}

/// Invalid input to [`Reconnect::new`], [`Reconnect::direct`], or [`Reconnect::set_targets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
	/// There is no address to dial.
	#[error("no target to dial")]
	Empty,
	/// A caller-configured URL carries `?jwt=` beside configured tokens or a dial signer.
	#[error("a caller-configured URL carrying ?jwt= cannot be combined with tokens or dials")]
	UrlJwtWithTokens,
	/// [`Config::healthy`] is zero, which would count every session as healthy and reset
	/// the timeout forever under a peer that drops each one on sight.
	#[error("the healthy threshold must be nonzero")]
	Healthy,
}

/// One dial the caller runs for [`Reconnect`].
#[derive(Clone)]
pub struct Attempt<A> {
	target: A,
	/// The connection credential, from [`Reconnect::new`].
	token: Option<String>,
	/// A [`Dials`] signer made `token` for this dial alone.
	signed: Option<Vec<auth::Token>>,
	auth: Option<auth::Handle>,
}

impl<A: std::fmt::Debug> std::fmt::Debug for Attempt<A> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The credential stays out of logs.
		f.debug_struct("Attempt")
			.field("target", &self.target)
			.field("token", &self.token.as_ref().map(|token| token.len()))
			.finish_non_exhaustive()
	}
}

impl<A> Attempt<A> {
	/// The address to dial.
	pub fn target(&self) -> &A {
		&self.target
	}

	/// `client` set up for this dial: the target's URL, the connection credential in SETUP
	/// and, when one of `client`'s versions cannot carry it there, the URL's query, and the
	/// session built on the tokens' handle.
	pub fn client(&self, client: &crate::Client) -> crate::Client
	where
		A: Target,
	{
		let mut client = client.clone();
		let mut url = self.target.url().clone();
		if let Some(token) = &self.token {
			url = auth::locate(&url, token, &client.versions);
			let token = crate::setup::Token {
				kind: crate::setup::Token::OUT_OF_BAND,
				value: token.clone().into_bytes(),
			};
			client = client.with_token(token);
		}
		if let Some(extras) = &self.signed {
			client = client.signed(extras.clone());
		}
		if let Some(auth) = &self.auth {
			client = client.with_auth(auth.clone());
		}
		client.with_url(url)
	}
}

/// What [`Reconnect::poll`] asks of the caller.
///
/// Exhaustive on purpose: a new action is one every driver must handle.
#[derive(Debug)]
pub enum Action<A, E> {
	/// Dial this attempt and report it with [`Reconnect::connected`] or
	/// [`Reconnect::failed`], polling meanwhile. For URL targets build each session's
	/// client with [`Attempt::client`].
	Dial(Attempt<A>),
	/// The live session is established: its peer accepted the connection credential or
	/// drained it with a GOAWAY, or, on a version with no answer (moq-lite 03/04), it stayed
	/// up past [`Config::healthy`]. Until then a
	/// connected session may still be a refusal, so report it as serving only from here.
	/// Carries the live session, even when a GOAWAY will move it on the next poll.
	Established(Box<Session>),
	/// Drop the dial or probe in flight: it ran out its deadline, which already counted as
	/// its failure, the predecessor's peer redirected while it headed for that peer, or
	/// [`Reconnect::set_targets`] or [`Reconnect::redial`] superseded it.
	Abandon,
	/// The [`predecessor`](Reconnect::predecessor) serves while a replacement is dialed: the
	/// live session got a GOAWAY or left a fallback and now drains as it, or the replacement
	/// closed while it still drains.
	Migrating,
	/// The predecessor closed or overstayed its handover. Stop serving it
	/// immediately even if the next poll will also report `Offline(None)`.
	Retired,
	/// Nothing serves anymore: the live session ended with this error, or the predecessor
	/// retired between sessions. A redial follows.
	Offline(Option<E>),
	/// Why the policy is waiting to redial: a walk failed, or a session ended.
	Retrying(E),
	/// Poll again by this instant, or on a wake.
	Wait(Option<Instant>),
	/// The live session runs on a fallback, set by [`Reconnect::fallback`]. Reach this
	/// attempt's peer over the preferred transport alone, without the MoQ handshake, and
	/// report it with [`Reconnect::probed`]. Drop it if the live session ends first: on
	/// [`Action::Migrating`], [`Action::Offline`], or [`Action::Done`].
	Probe(Attempt<A>),
	/// The policy gave up with an error, or ended cleanly. Every later poll waits forever.
	Done(Result<(), E>),
}

/// Client connect policy as a poll machine; see the [module](self) docs.
///
/// `A` is the caller's address type and `E` its error type, which takes the
/// [`Error`] a session closes with and the [`Failure`]s the policy decides on.
pub struct Reconnect<A, E> {
	core: Policy<A, E>,
	redial: bool,
}

type Policy<A, E> = Core<A, E, Watched, dials::Pending<E>, auth::Dial, Runtime<A, E>>;

// Only URL targets sign credentials or accept assignments from the peer.
struct Urls<A> {
	url: fn(&A) -> &Url,
	fixed: fn(&A) -> bool,
	assign: fn(Url) -> A,
}

impl<A: Target> Urls<A> {
	const TARGET: Self = Self {
		url: A::url,
		fixed: A::fixed,
		assign: A::from,
	};
}

struct ShownPeer<'a>(Option<&'a Url>);

impl std::fmt::Display for ShownPeer<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.0 {
			Some(url) => Shown(url).fmt(f),
			None => f.write_str("direct peer"),
		}
	}
}

// The queue holds only status publications. A dial or probe is returned directly
// and never has to be copied (nor does a credential escape into a status).
#[derive(Clone, PartialEq, Eq, Hash)]
enum Change<E> {
	Migrating,
	Retired,
	Offline(Option<E>),
	Retrying(E),
	Done(Result<(), E>),
}

enum Step<A, E, H> {
	Established(H),
	Publish(Change<E>),
	Dial(Attempt<A>),
	Probe(Attempt<A>),
	Abandon,
	Wait(Option<Instant>),
}

/// The policy owns all ordering, including polls that emit more than one action.
/// S is a watched session, P a pending signature, D the credentials previewed
/// for a probe. The environment supplies their observations and consumes effects.
#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq))]
struct Core<A, E, S, P, D, C> {
	io: C,
	retry_from_startup: bool,
	config: Config,
	/// The addresses the next walk dials: the `configured` ones, or the one a peer redirected to.
	targets: Vec<A>,
	/// The caller's current addresses, which a failed walk to a redirect returns to.
	configured: Vec<A>,
	/// While `targets` is a peer's redirect, the configured address that led to that peer.
	redirect_origin: Option<A>,
	/// Why the last attempt or session ended since one was last established, which the next
	/// [`Dial`] reports.
	failure: Option<E>,
	retry: Retry<E>,
	redirects: Redirects,
	phase: Phase<A, S, P, D>,
	/// The latest failure of the walk under way that a retry may repair, with [`Verdict::Busy`]
	/// once any address was busy, else [`Verdict::Retry`].
	walk: Option<(E, Verdict)>,
	/// Whether any session was established: [`Action::Established`] was reported for it. Until
	/// then, a failed walk or a closed session ends the policy by default, unless the peer was busy.
	established: bool,
	/// A [`handover`](Self::handover) waiting on the dial in flight to establish its session, or
	/// on a predecessor still draining, so one successor is dialed at a time. A dial that starts
	/// later takes the latest tokens anyway, so it clears this.
	requested: bool,
	/// An old session kept serving after a handover so its in-flight groups finish.
	predecessor: Option<Predecessor<A, S>>,
	queue: VecDeque<Change<E>>,
	/// Whether an update moves a live session back to an earlier target.
	target_switch: TargetSwitch,
	/// An update dropped the dial or probe in flight, which the caller has yet to hear.
	abandon: bool,
	/// An update replaced the targets since the last walk began, so the next one starts at the
	/// first with a fresh retry window.
	renewed: bool,
}

#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
enum Phase<A, S, P, D> {
	/// Walk the targets, unless the tokens ended.
	Start,
	/// Ask the caller to dial the target at `index`.
	Next {
		index: usize,
	},
	/// Waiting for the [`Dial`] answer for the target at `index`, under the dial's deadline.
	Signing {
		index: usize,
		deadline: Option<(Instant, Failure)>,
		pending: P,
	},
	Dialing(Dialing),
	Live(Box<Live<A, S, P, D>>),
	Backoff {
		until: Instant,
		/// After a restart's wait, the retry window counts from its end.
		restart: bool,
	},
	/// The policy ended; every later poll waits forever.
	Done,
}

#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
struct Dialing {
	index: usize,
	deadline: Option<(Instant, Failure)>,
}

#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
struct Live<A, S, P, D> {
	session: S,
	since: Instant,
	/// Where `target` is in the policy's targets. `None` once an update left it out, even one
	/// listing its `origin`.
	index: Option<usize>,
	/// The address dialed.
	target: A,
	/// The configured address that led here, which a peer may have redirected to `target`.
	origin: A,
	/// An update gave this session up, by listing neither address or by [`TargetSwitch::Failback`].
	/// It serves until a successor can be dialed, and its peer's redirects no longer count.
	superseded: bool,
	/// While superseded, the configured addresses ahead of `origin` that are no reason to leave,
	/// as they were ahead before. Otherwise that is every one ahead of it.
	skipped: Option<Vec<A>>,
	stage: Stage,
	/// Set while the session runs on a fallback transport.
	probe: Option<Probe<P, D>>,
}

impl<A: Clone + PartialEq, S, P, D> Live<A, S, P, D> {
	/// Judge this session by the caller's `configured` targets, which replaced `old`.
	fn update(&mut self, old: &[A], configured: &[A], switch: TargetSwitch) {
		let mut skipped = self.skipped.take().unwrap_or_else(|| {
			let ahead = old.iter().take_while(|target| **target != self.origin);
			ahead.cloned().collect()
		});
		self.index = configured.iter().position(|target| *target == self.target);
		if self.index.is_some() && self.origin != self.target {
			// The list names the redirected address itself. Neither the one that sent us here nor
			// any the old list already put ahead of it is newly preferred.
			skipped.push(std::mem::replace(&mut self.origin, self.target.clone()));
			if let Some(at) = old.iter().position(|target| *target == self.target) {
				skipped.extend_from_slice(&old[..at]);
			}
		}
		let listed = configured.iter().position(|target| *target == self.origin);
		// One that left the list and returned is newly preferred, whether or not this session's
		// own address stayed.
		let ahead = &configured[..listed.unwrap_or(configured.len())];
		skipped.retain(|target| ahead.contains(target));
		let failback = switch == TargetSwitch::Failback && ahead.iter().any(|target| !skipped.contains(target));
		self.superseded = listed.is_none() || failback;
		self.skipped = self.superseded.then_some(skipped);
	}
}

#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
enum Stage {
	/// The dial deadline continues to run until a credential answer.
	Pending(Option<(Instant, Failure)>),
	Serving,
	/// A GOAWAY established the session. Preserve its observation time across
	/// that publication so a late second poll cannot extend the drain deadline.
	Observed(Instant),
	/// Waiting out a restart. The latched GOAWAY would otherwise keep firing.
	Handoff,
}

impl Stage {
	fn established(&self) -> bool {
		!matches!(self, Self::Pending(_))
	}
}

/// Probing the preferred transport while the live session runs on a fallback.
#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
struct Probe<P, D> {
	/// The wait before the next probe, before jitter.
	delay: Duration,
	state: Probing<P, D>,
}

#[cfg_attr(feature = "test-support", derive(Clone, PartialEq, Eq, Hash))]
enum Probing<P, D> {
	/// The next probe is due at this instant.
	Due(Instant),
	/// Waiting for the [`Dial`] answer for the probe, abandoned at its deadline.
	Signing { deadline: Option<Instant>, pending: P },
	/// A probe is in flight, abandoned at its deadline.
	Dialing {
		deadline: Option<Instant>,
		presented: Option<D>,
	},
}

/// What a [`Probe`] asks for at an instant.
enum ProbePoll {
	Wait(Option<Instant>),
	Due,
	/// The probe in flight ran out its deadline and was scored as a failure.
	Abandon,
	/// The probe waits for its [`Dial`] answer until this deadline.
	Signing(Option<Instant>),
}

impl<P, D> Probe<P, D> {
	fn new(now: Instant, jitter: fn(Duration) -> Duration) -> Self {
		Self {
			delay: PROBE_INITIAL,
			state: Probing::Due(now.saturating_add(jitter(PROBE_INITIAL))),
		}
	}

	fn poll(&mut self, now: Instant, jitter: fn(Duration) -> Duration) -> ProbePoll {
		match &self.state {
			Probing::Due(at) if now >= *at => ProbePoll::Due,
			Probing::Due(at) => ProbePoll::Wait(Some(*at)),
			Probing::Dialing { deadline: Some(at), .. } if now >= *at => {
				tracing::debug!("probe of the preferred transport timed out");
				self.failed(now, jitter);
				ProbePoll::Abandon
			}
			Probing::Dialing { deadline, .. } => ProbePoll::Wait(*deadline),
			Probing::Signing { deadline: Some(at), .. } if now >= *at => {
				tracing::debug!("a probe's dial went unanswered past its deadline");
				self.failed(now, jitter);
				self.poll(now, jitter)
			}
			// Polled by the policy, which holds what answers it.
			Probing::Signing { deadline, .. } => ProbePoll::Signing(*deadline),
		}
	}

	/// Schedule the next probe after a failed one, doubling the wait up to the cap.
	fn failed(&mut self, now: Instant, jitter: fn(Duration) -> Duration) {
		self.delay = self.delay.saturating_mul(2).min(PROBE_MAX);
		self.state = Probing::Due(now.saturating_add(jitter(self.delay)));
	}
}

impl<A: Target, E: Clone + std::fmt::Display + From<Error> + From<Failure>> Reconnect<A, E> {
	/// Walk `targets` in order under `config`, presenting `tokens` on every dial.
	pub fn new(config: Config, targets: Vec<A>, tokens: auth::Tokens, now: Instant) -> Result<Self, ConfigError> {
		Self::build(config, targets, now, Some(Urls::TARGET), Some(tokens))
	}

	/// Ask `dials` for the tokens of every dial, as it starts, instead of presenting fixed ones;
	/// see [`Dials`]. Each answer replaces the tokens from [`Reconnect::new`].
	///
	/// They serve one policy: given dials another policy took, even one that ended since, this
	/// one ends at once with [`Failure::Taken`], leaving them to the other.
	///
	/// Applies only to URL targets configured with [`Reconnect::new`].
	pub fn with_dials(mut self, dials: Dials<E>) -> Self {
		if self.core.io.urls.is_none() {
			return self;
		}
		// Dials replaced here end as a policy's would, so their answerer stops.
		if let Some(replaced) = self.core.io.dials.take() {
			replaced.close();
		}
		match dials.claim() {
			true => {
				self.core.io.tokens.as_ref().expect("installed tokens").drive();
				self.core.io.dials = Some(dials);
				if self
					.core
					.configured
					.iter()
					.any(|target| self.core.io.url(target).is_some_and(auth::has_jwt))
				{
					self.core.done(Err(Failure::UrlJwtWithTokens.into()));
				}
			}
			false => self.core.done(Err(Failure::Taken.into())),
		}
		self
	}

	/// Replace the configured targets, keeping the policy, its credentials, and its live session.
	///
	/// A live session stays while the list still names its target, or the one whose peer
	/// redirected it there. Otherwise, or when [`TargetSwitch::Failback`] prefers another, it
	/// serves until a successor from the new list is established, as in any handover. Its own
	/// peer's redirects no longer count then.
	///
	/// With no live session, the new list is walked at once: a dial in flight is dropped with
	/// [`Action::Abandon`], and a backoff ends. That walk gets a fresh [`Backoff::timeout`].
	///
	/// The list replaces a peer's redirect being followed too, but setting the list already
	/// configured does nothing. Fails on an empty list, changing nothing.
	pub fn set_targets(&mut self, targets: Vec<A>) -> Result<(), ConfigError>
	where
		A: PartialEq,
	{
		self.core.set_targets(targets)
	}

	/// Choose whether [`set_targets`](Self::set_targets) moves a live session back to a newly
	/// preferred target. Defaults to [`TargetSwitch::Keep`].
	pub fn with_target_switch(mut self, switch: TargetSwitch) -> Self {
		self.core.target_switch = switch;
		self
	}
}

impl<A: Clone, E: Clone + std::fmt::Display + From<Error> + From<Failure>> Reconnect<A, E> {
	/// Walk the dialer's targets in order without interpreting them as URLs.
	///
	/// The dialer handles credentials. Every GOAWAY is an in-place restart,
	/// even when it names a URI. Direct targets never probe a fallback.
	pub fn direct(config: Config, targets: Vec<A>, now: Instant) -> Result<Self, ConfigError> {
		Self::build(config, targets, now, None, None)
	}

	/// Retry transient failures even before the first session is established.
	///
	/// Defaults to false for both constructors. [`Mode::Once`] and retry deadlines still apply.
	pub fn with_retry_from_startup(mut self, retry: bool) -> Self {
		self.core.retry_from_startup = retry;
		self
	}

	/// Make the error of a dial that ran out its deadline with `expired`, in place of `E::from`.
	///
	/// The caller knows what a dial tried before its deadline, such as an address that refused
	/// it, and the [`Failure`] does not. Called with [`Failure::Timeout`] or [`Failure::Attempt`]
	/// once per expired dial, before [`Action::Abandon`] or, for a session its peer never
	/// answered, before the next dial. The error then stands wherever the policy reports that
	/// failure: [`Action::Retrying`], [`Action::Done`], [`Dial::failure`], and the message in
	/// [`Failure::Exhausted`]. A dial still waiting on its [`Dial`] answer never started, so it
	/// keeps `E::from`.
	pub fn with_expired(mut self, expired: impl FnMut(Failure) -> E + Send + Sync + 'static) -> Self {
		self.core.io.expired = Some(AssertUnwindSafe(Box::new(expired)));
		self
	}

	fn build(
		config: Config,
		targets: Vec<A>,
		now: Instant,
		urls: Option<Urls<A>>,
		tokens: Option<auth::Tokens>,
	) -> Result<Self, ConfigError> {
		let io = Runtime {
			urls,
			tokens,
			dials: None,
			expired: None,
		};
		let mut this = Self {
			core: Core::new(config, targets, now, io)?,
			redial: false,
		};
		if this.core.io.tokens.as_ref().is_some_and(|tokens| !tokens.is_empty())
			&& this
				.core
				.configured
				.iter()
				.any(|target| this.core.io.url(target).is_some_and(auth::has_jwt))
		{
			this.core.done(Err(Failure::UrlJwtWithTokens.into()));
		}
		Ok(this)
	}

	/// The current session from connection until it closes or moves to the predecessor.
	pub fn session(&self) -> Option<&Session> {
		match &self.core.phase {
			Phase::Live(live) => Some(&live.session.session),
			_ => None,
		}
	}

	/// The addresses the next walk dials, in order: the configured ones, or the one a
	/// GOAWAY redirected to.
	pub fn targets(&self) -> &[A] {
		&self.core.targets
	}

	/// The session draining after a handover, and the deadline its handover ends by.
	///
	/// The handover runs only while an established replacement serves, so from
	/// [`Action::Migrating`] until the next [`Action::Established`] the deadline bounds nothing and
	/// may be past.
	// TODO(0.23): return no deadline then.
	pub fn predecessor(&self) -> Option<(&Session, Instant)> {
		self.core
			.predecessor
			.as_ref()
			.map(|predecessor| (&predecessor.session.session, predecessor.cap.at))
	}

	/// Advance to `now`, returning what the caller must do next.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Action<A, E> {
		if std::mem::take(&mut self.redial) {
			self.core.redial(now);
		}
		match self.core.poll(now, waiter) {
			Step::Dial(dial) => Action::Dial(dial),
			Step::Probe(probe) => Action::Probe(probe),
			Step::Abandon => Action::Abandon,
			Step::Wait(at) => Action::Wait(at),
			Step::Established(session) => Action::Established(session),
			Step::Publish(change) => match change {
				Change::Migrating => Action::Migrating,
				Change::Retired => Action::Retired,
				Change::Offline(err) => Action::Offline(err),
				Change::Retrying(err) => Action::Retrying(err),
				Change::Done(result) => Action::Done(result),
			},
		}
	}

	/// Report that the dial asked for connected `session`, at `now`.
	///
	/// Ignored unless a dial is in flight, as after [`Action::Abandon`].
	pub fn connected(&mut self, now: Instant, session: Session) {
		if matches!(self.core.phase, Phase::Dialing(_)) {
			if let Some(tokens) = &self.core.io.tokens {
				tokens.connected(&session);
			}
			self.core.connected(
				now,
				Watched {
					goaway: session.draining(),
					session,
				},
			);
		}
	}

	/// Report that the live session runs on a fallback transport, at `now`.
	///
	/// The policy then asks for [`Action::Probe`] dials of the preferred transport, the
	/// first 5 to 10 s from now and the rest on a doubling backoff capped at one every 5
	/// minutes, until one connects. Only applies to live URL sessions when reconnecting.
	pub fn fallback(&mut self, now: Instant) {
		self.core.fallback(now);
	}

	/// Report whether the probe asked for reached the preferred transport, at `now`.
	///
	/// On `Ok`, the fallback session sends its own GOAWAY and drains as the
	/// [`predecessor`](Self::predecessor), queuing [`Action::Migrating`], and the probe becomes
	/// the dial in flight: finish the MoQ handshake over the transport it reached and report it
	/// with [`connected`](Self::connected) or [`failed`](Self::failed). The fallback drains
	/// first because the tokens back one session at a time, and keeps serving until it carries
	/// nothing and the replacement has its peer's announcements, or its handover ends. Returns
	/// whether the probe became that dial: one reported with none in flight, as after
	/// [`Action::Abandon`], is ignored, and one reported once the peer's GOAWAY arrived yields
	/// to it.
	pub fn probed(&mut self, now: Instant, result: Result<(), E>) -> bool {
		self.core.probed(now, result)
	}

	/// Request a fresh dial, for example after a network or credential change.
	///
	/// Poll again immediately. A backoff wakes without extending its retry window, a pending
	/// dial restarts within that window (drop it on [`Action::Abandon`]), and a serving session hands over under
	/// the usual pacing and drain rules. The next dial takes fresh credentials and respects
	/// the peer's redirect. Does nothing in one-shot mode or after [`Action::Done`].
	pub fn redial(&mut self) {
		self.redial = true;
	}

	/// Hand the live session over to a successor, such as to present renewed tokens.
	///
	/// The session drains as the [`predecessor`](Self::predecessor), as when leaving a fallback,
	/// and the next poll dials the successor with the latest tokens, or asks the [`Dials`] for
	/// them. A successor that fails retries on the [`Backoff`] while the predecessor serves.
	///
	/// During a dial it hands over once that dial's session is established, and while a
	/// predecessor still drains, once it is gone. Calls until then make one handover, and any dial
	/// that starts later meets every call made before it. With neither a session nor a dial, or
	/// connecting once, it does nothing. The successor of a session younger than
	/// [`Config::healthy`] waits out the backoff's next delay, so repeated calls cannot spin-dial.
	#[cfg_attr(
		not(test),
		expect(dead_code, reason = "quest/0.24/connection-credential-switch.md calls it")
	)]
	pub(crate) fn handover(&mut self) {
		self.core.handover();
	}

	/// Report that the dial asked for failed with `err`, judged as `verdict`.
	///
	/// Ignored unless a dial is in flight, as after [`Action::Abandon`].
	pub fn failed(&mut self, now: Instant, err: E, verdict: Verdict) {
		self.core.failed(now, err, verdict);
	}

	/// Report that the peer refused the dial asked for with `err` before any session, such as
	/// with HTTP 401, and why as `refusal`. The connection credential that dial carried takes
	/// `refusal` as its verdict, and the walk settles as for [`Verdict::Settled`].
	///
	/// Ignored unless a dial is in flight, as after [`Action::Abandon`].
	pub fn refused(&mut self, now: Instant, err: E, refusal: Error) {
		if !matches!(self.core.phase, Phase::Dialing(_)) {
			return;
		}
		if let Some(tokens) = &self.core.io.tokens {
			tokens.refused(refusal);
		}
		self.core.fail(now, err, Verdict::Settled);
	}
}

/// Why a live session stopped being the live one.
enum Ended {
	Closed(Error),
	/// The peer sent a GOAWAY; the session is still up and serving.
	Goaway(goaway::Goaway),
}

impl<A, E, S, P, D, C> Core<A, E, S, P, D, C>
where
	A: Clone,
	E: Clone + std::fmt::Display + From<Error> + From<Failure>,
	C: Sessions<S> + Signer<A, E, P, D>,
{
	/// Walk `targets` in order under `config`, starting at `now`.
	fn new(config: Config, targets: Vec<A>, now: Instant, io: C) -> Result<Self, ConfigError> {
		if targets.is_empty() {
			return Err(ConfigError::Empty);
		}
		if config.healthy.is_zero() {
			return Err(ConfigError::Healthy);
		}
		Ok(Self {
			retry: Retry::new(Pacing::new(&config.backoff(), config.healthy).initial, now),
			config,
			configured: targets.clone(),
			targets,
			redirect_origin: None,
			io,
			failure: None,
			redirects: Redirects::default(),
			phase: Phase::Start,
			walk: None,
			established: false,
			retry_from_startup: false,
			requested: false,
			predecessor: None,
			queue: VecDeque::new(),
			target_switch: TargetSwitch::Keep,
			abandon: false,
			renewed: false,
		})
	}

	/// Replace the configured targets; see [`Reconnect::set_targets`].
	fn set_targets(&mut self, targets: Vec<A>) -> Result<(), ConfigError>
	where
		A: PartialEq,
	{
		if targets.is_empty() {
			return Err(ConfigError::Empty);
		}
		if self.configured == targets {
			return Ok(());
		}
		if targets.iter().any(|target| self.refuses(target)) {
			return Err(ConfigError::UrlJwtWithTokens);
		}
		let old = std::mem::replace(&mut self.configured, targets);
		self.targets.clone_from(&self.configured);
		self.redirect_origin = None;
		self.redirects.reset();
		self.walk = None;
		self.renewed = true;

		match &mut self.phase {
			Phase::Live(live) => {
				live.update(&old, &self.configured, self.target_switch);
				if live.superseded && !live.stage.established() {
					// It serves nothing yet, so there is nothing to hand over.
					self.io.timeout(&live.session);
					self.phase = Phase::Start;
				} else if live.superseded
					&& !self.config.once()
					&& let Some(probe) = &mut live.probe
					&& matches!(probe.state, Probing::Dialing { .. })
				{
					// Due at once, in case another update takes the session back.
					probe.state = Probing::Due(Instant::ZERO);
					self.abandon = true;
				}
			}
			Phase::Dialing(_) => {
				self.phase = Phase::Start;
				self.abandon = true;
			}
			// Nothing is in flight for the caller, so there is nothing to abandon.
			Phase::Next { .. } | Phase::Signing { .. } | Phase::Backoff { .. } => self.phase = Phase::Start,
			Phase::Start | Phase::Done => {}
		}

		// A predecessor's late redirect stands in for the next walk, so it counts only while the
		// caller lists that peer and this update did not start a walk of its own.
		let kept = matches!(&self.phase, Phase::Live(live) if !live.superseded);
		if let Some(predecessor) = self.predecessor.as_mut() {
			if self.configured.contains(&predecessor.target) {
				predecessor.origin = predecessor.target.clone();
			}
			if !kept || !self.configured.contains(&predecessor.origin) {
				predecessor.redirect = None;
			}
		}
		Ok(())
	}

	/// Advance to `now`, returning what the caller must do next.
	fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Step<A, E, C::Handle> {
		loop {
			if self.abandon {
				self.abandon = false;
				return Step::Abandon;
			}
			if let Some(action) = self.queue.pop_front() {
				return Step::Publish(action);
			}

			let live = matches!(self.phase, Phase::Live(_));
			// A replacement serves only once established: until then it may be a refusal.
			let serving = matches!(&self.phase, Phase::Live(live) if live.stage.established());
			if let Some(predecessor) = self.predecessor.as_mut() {
				// The replacement serves and holds every route its peer had when it asked, so a
				// predecessor carrying nothing closes now: nothing reads as gone between them.
				// Only polled once it serves, so a refusal never wakes the policy for it. One
				// that closed released its announcements undelivered, so it reads as synced: its
				// own close, handled below, decides what serves instead. A poll late enough to find
				// it closed past the window must not spend the window on it either.
				if let Phase::Live(live) = &self.phase
					&& live.stage.established()
				{
					let synced = self.io.synced(&live.session, waiter);
					if self.io.closed(&live.session, &kio::Waiter::noop()).is_ready() {
						predecessor.cap.stop();
					} else if synced {
						predecessor.poll_idle(&mut self.io, waiter);
					}
				}
				if predecessor.poll(&mut self.io, now, waiter) {
					self.predecessor = None;
					self.queue.push_back(Change::Retired);
					// Nothing is serving once it retires between sessions, so a caller must
					// stop handing out a session that is already closed.
					if !serving {
						self.queue.push_back(Change::Offline(None));
					}
					continue;
				}
			}
			// Until a replacement serves, a redirect the predecessor's peer sends decides where
			// the next dial goes.
			if !live && let Some(action) = self.follow(waiter) {
				return action;
			}
			let handover = self.predecessor.as_ref().and_then(|predecessor| predecessor.cap.due());

			match &mut self.phase {
				Phase::Start => {
					self.renew(now);
					self.start()
				}
				Phase::Next { index } => {
					let index = *index;
					match self.dial(now, index) {
						Some(action) => return action,
						None => continue,
					}
				}
				Phase::Signing { deadline, pending, .. } => {
					if let Some((at, failure)) = deadline
						&& now >= *at
					{
						// Nothing is in flight for the caller, so there is nothing to abandon.
						let failure = failure.clone();
						self.fail(now, failure.into(), Verdict::Retry);
						continue;
					}
					let at = deadline.as_ref().map(|(at, _)| *at);
					match self.io.answer(pending, waiter) {
						Poll::Pending => return Step::Wait(earliest(at, handover)),
						Poll::Ready(Ok(tokens)) => return self.signed(tokens),
						Poll::Ready(Err(err)) => {
							self.done(Err(err));
							continue;
						}
					}
				}
				Phase::Dialing(dialing) => match &dialing.deadline {
					Some((at, failure)) if now >= *at => {
						let err = self.io.expired(failure.clone());
						self.fail(now, err, Verdict::Retry);
						return Step::Abandon;
					}
					deadline => return Step::Wait(earliest(deadline.as_ref().map(|(at, _)| *at), handover)),
				},
				Phase::Live(live) => {
					// Checked before the close, which may follow the peer's acceptance in one wake:
					// a session the peer accepted and then dropped is an outage, not a refusal.
					// Uptime stands in for an answer only on a version that has none: a peer that
					// can answer and has not may still refuse.
					let healthy = self
						.io
						.is_silent(&live.session)
						.then(|| live.since.saturating_add(self.config.healthy));
					let uptime = healthy.is_some_and(|healthy| now >= healthy);
					if !live.stage.established() && (uptime || self.io.accepted(&live.session, waiter)) {
						live.stage = Stage::Serving;
						self.established = true;
						self.failure = None;
						if let Some(predecessor) = self.predecessor.as_mut() {
							predecessor.cap.start(now, self.config.goaway().handover);
						}
						return Step::Established(self.io.handle(&live.session));
					}
					// The GOAWAY is latched. If it establishes this session, publish that
					// first, before retiring any older predecessor or processing a close
					// that arrived in the same wake.
					if !matches!(live.stage, Stage::Handoff)
						&& let Poll::Ready(Ok(msg)) = self.io.goaway(&live.session, waiter)
					{
						if !live.stage.established() {
							self.established = true;
							self.failure = None;
							live.stage = Stage::Observed(now);
							if let Some(predecessor) = self.predecessor.as_mut() {
								predecessor.cap.start(now, self.config.goaway().handover);
							}
							return Step::Established(self.io.handle(&live.session));
						}
						let at = match live.stage {
							Stage::Observed(at) => at,
							_ => now,
						};
						// A young session drained in place reached the restarting process.
						// Another redial would only reach it again.
						let wait = self.config.restart() == Restart::Handoff
							&& at.saturating_duration_since(live.since) < self.config.healthy;
						if wait && !self.config.once() && (self.io.urls().is_none() || msg.uri().is_empty()) {
							tracing::info!("peer is restarting; serving until it closes the session");
							live.stage = Stage::Handoff;
						} else {
							self.end(at, Ended::Goaway(msg));
							continue;
						}
					}
					if let Poll::Ready(err) = self.io.closed(&live.session, waiter) {
						self.end(now, Ended::Closed(err));
						continue;
					}
					// A handover asked for while this session's dial or a predecessor was still under
					// way, now that neither is. A session waiting out a restart keeps it for the
					// redial its peer's close brings, but one an update superseded leaves regardless.
					let superseded = live.superseded && !self.config.once();
					if (superseded || self.requested && !matches!(live.stage, Stage::Handoff))
						&& live.stage.established()
						&& self.predecessor.is_none()
					{
						self.hand_over(now);
						continue;
					}
					// A peer that answers the credential and has not yet spends the dial's deadline,
					// so a handshake that stalls before the peer's SETUP fails like any other. Checked
					// after the GOAWAY and the close, which settle the session first. A silent session
					// is established by uptime instead.
					let deadline = match &live.stage {
						Stage::Pending(deadline) if healthy.is_none() => deadline.as_ref(),
						_ => None,
					};
					if let Some((at, failure)) = deadline
						&& now >= *at
					{
						let err = self.io.expired(failure.clone());
						let index = live.index.filter(|_| !self.renewed);
						self.io.timeout(&live.session);
						self.phase = Phase::Start;
						match index {
							Some(index) => self.attempt_failed(now, index, err, Verdict::Retry),
							// The walk that led here was replaced, so the new one starts.
							None => self.failure = Some(err),
						}
						continue;
					}
					let deadline = deadline.map(|(at, _)| *at);
					// An unestablished session is established by uptime or times out at the latest.
					let handover = match live.stage.established() {
						true => handover,
						false => earliest(earliest(healthy, deadline), handover),
					};
					// Only an established session is left for the preferred transport: one that may
					// still be a refusal is no session to hand over. A predecessor still draining
					// finishes first, since leaving this session would cut it short.
					let probe =
						(live.probe.as_mut()).filter(|_| live.stage.established() && self.predecessor.is_none());
					match probe.map(|probe| probe.poll(now, C::probe_jitter)) {
						None => return Step::Wait(handover),
						Some(ProbePoll::Wait(at)) => return Step::Wait(earliest(at, handover)),
						Some(ProbePoll::Abandon) => return Step::Abandon,
						Some(ProbePoll::Due) => match self.probe(now) {
							Some(action) => return action,
							None => continue,
						},
						Some(ProbePoll::Signing(at)) => match self.probe_signed(now, waiter) {
							Poll::Pending => return Step::Wait(earliest(at, handover)),
							Poll::Ready(Some(action)) => return action,
							Poll::Ready(None) => continue,
						},
					}
				}
				Phase::Backoff { until, restart } => {
					if now < *until {
						return Step::Wait(earliest(Some(*until), handover));
					}
					if *restart {
						// After the wait, so the window counts only the time after the peer
						// stops answering.
						self.retry.start = now;
					} else if let Some(window) = self.config.backoff().timeout
						&& now.saturating_duration_since(self.retry.start) >= window
					{
						// Checked when the wait ends, not when it began, so a late poll (a
						// stalled runtime, a sleeping device) never dials past the window.
						self.done(Err(self.exhausted(window)));
						continue;
					}
					self.retry.delay = Pacing::new(&self.config.backoff(), self.config.healthy).next(self.retry.delay);
					self.phase = Phase::Start;
				}
				Phase::Done => return Step::Wait(None),
			}
		}
	}

	/// Report that the dial asked for connected `session`, at `now`.
	fn connected(&mut self, now: Instant, session: S) {
		if !matches!(self.phase, Phase::Dialing(_)) {
			return;
		}
		let Phase::Dialing(dialing) = std::mem::replace(&mut self.phase, Phase::Start) else {
			unreachable!("checked above");
		};
		self.walk = None;
		let target = self.targets[dialing.index].clone();
		let origin = self.redirect_origin.clone().unwrap_or_else(|| target.clone());
		self.phase = Phase::Live(Box::new(Live {
			stage: Stage::Pending(dialing.deadline),
			session,
			since: now,
			index: Some(dialing.index),
			target,
			origin,
			superseded: false,
			skipped: None,
			probe: None,
		}));
	}

	/// Report that the live session runs on a fallback transport, at `now`.
	fn fallback(&mut self, now: Instant) {
		if self.io.urls().is_none() || self.config.once() {
			return;
		}
		if let Phase::Live(live) = &mut self.phase {
			live.probe = Some(Probe::new(now, C::probe_jitter));
		}
	}

	/// Report whether the probe asked for reached the preferred transport, at `now`.
	fn probed(&mut self, now: Instant, result: Result<(), E>) -> bool {
		let Phase::Live(live) = &mut self.phase else {
			return false;
		};
		let Some(probe) = live.probe.as_mut() else {
			return false;
		};
		let Probing::Dialing { presented, .. } = &mut probe.state else {
			return false;
		};
		if let Err(err) = result {
			tracing::debug!(%err, "preferred transport still unreachable");
			probe.failed(now, C::probe_jitter);
			return false;
		}
		// The peer's GOAWAY wins over a probe that got through with it, so its redirect is
		// never lost: the next poll acts on it.
		if !matches!(live.stage, Stage::Handoff) && self.io.goaway(&live.session, &kio::Waiter::noop()).is_ready() {
			probe.failed(now, C::probe_jitter);
			return false;
		}
		let presented = presented.take();
		tracing::info!(peer = %ShownPeer(self.io.url(&live.target)), "preferred transport reachable; leaving the fallback");
		let (index, target, origin) = (live.index, live.target.clone(), live.origin.clone());
		self.leave(now);
		self.renew(now);
		// The caller lists only the address whose peer sent us to this one, so dial this one as
		// that redirect.
		let index = index.unwrap_or_else(|| {
			self.targets = vec![target];
			self.redirect_origin = Some(origin);
			0
		});
		// Only now, once the fallback stops taking new work: a probe that never gets through
		// leaves the serving session's tokens and their grants alone.
		self.io.commit(presented.as_ref());
		let connect = self.config.timeout;
		self.phase = Phase::Dialing(Dialing {
			index,
			deadline: connect.map(|connect| (now.saturating_add(connect), Failure::Timeout(connect))),
		});
		true
	}

	fn redial(&mut self, now: Instant) {
		if self.config.once() {
			return;
		}
		let waiter = kio::Waiter::noop();
		match &mut self.phase {
			// Expire the wait, keeping the normal retry deadline check in poll.
			Phase::Backoff { until, .. } => *until = Instant::ZERO,
			// An answer or GOAWAY might already be waiting to establish this session.
			// Publish it first and let the peer's redirect take precedence.
			Phase::Live(live)
				if live.stage.established()
					|| self.io.accepted(&live.session, &waiter)
					|| matches!(self.io.goaway(&live.session, &waiter), Poll::Ready(Ok(_))) =>
			{
				self.handover()
			}
			// An in-flight walk may finish past the window, but cannot restart.
			_ if self
				.config
				.backoff()
				.timeout
				.is_some_and(|window| now.saturating_duration_since(self.retry.start) >= window) => {}
			Phase::Live(live) => {
				// As for a target update, release the unanswered session's auth before redialing.
				self.io.timeout(&live.session);
				self.phase = Phase::Start;
			}
			Phase::Signing { .. } | Phase::Dialing(_) => {
				self.abandon = matches!(self.phase, Phase::Dialing(_));
				self.walk = None;
				self.phase = Phase::Start;
			}
			Phase::Start | Phase::Next { .. } | Phase::Done => {}
		}
	}

	/// Hand the live session over to a successor; see [`Reconnect::handover`].
	fn handover(&mut self) {
		// Connecting once, there is no successor to dial.
		if self.config.once() {
			return;
		}
		// The next poll acts on it, once nothing goes first: the peer's own GOAWAY, whose
		// redirect must not be lost, this session's credential answer, or a draining predecessor.
		// The dial any of those leads to instead meets it.
		if matches!(self.phase, Phase::Live(_) | Phase::Dialing(_) | Phase::Signing { .. }) {
			self.requested = true;
		}
	}

	/// Move the established live session to the predecessor and dial its successor, at once or,
	/// for a session younger than the healthy bar, after the backoff's next delay.
	fn hand_over(&mut self, now: Instant) {
		self.requested = false;
		tracing::info!("handing the session over");
		if !self.leave(now) {
			// Paced like a restart: the delay escalates while sessions stay young, and the retry
			// window counts only from the redial, since nothing failed.
			self.back_off(now, None, true, "handing over a young session after backoff");
		}
	}

	/// The established live session leaves for a successor the caller dials, from
	/// [`Phase::Start`] unless it sets another phase: it sends its own GOAWAY and drains as the
	/// predecessor, which serves until the successor is established. Returns whether the live
	/// session served past the healthy bar.
	fn leave(&mut self, now: Instant) -> bool {
		let Phase::Live(old) = std::mem::replace(&mut self.phase, Phase::Start) else {
			unreachable!("only a live session leaves");
		};
		debug_assert!(self.predecessor.is_none(), "a draining predecessor finishes first");
		// The session stops taking new work, which frees the tokens for its successor, and its
		// routes rank as draining at both ends, so readers move to the successor's as they land.
		self.io.drain(&old.session);
		// The session served all along, so a long one still earns the healthy reset. Only an
		// established session leaves, so the policy already is.
		let healthy = self.retry.settle(
			now,
			now.saturating_duration_since(old.since),
			&Pacing::new(&self.config.backoff(), self.config.healthy),
		);
		// Its peer may still redirect us while it drains, which `follow` acts on. A fixed
		// target never moves, so it needs no watch.
		let redirect = self.io.urls().and_then(|urls| {
			let target = &old.target;
			(!old.superseded && !matches!(old.stage, Stage::Handoff) && !(urls.fixed)(target))
				.then(|| (urls.url)(target).clone())
		});
		self.predecessor = Some(Predecessor {
			cap: Cap::new(now.saturating_add(self.config.goaway().handover), None),
			session: old.session,
			closing: false,
			redirect,
			target: old.target,
			origin: old.origin,
		});
		self.queue.push_back(Change::Migrating);
		healthy
	}

	/// Report that the dial asked for failed with `err`, judged as `verdict`.
	fn failed(&mut self, now: Instant, err: E, verdict: Verdict) {
		if matches!(self.phase, Phase::Dialing(_)) {
			self.fail(now, err, verdict);
		}
	}

	/// Give the walk about to start a fresh retry window if an update replaced its targets.
	fn renew(&mut self, now: Instant) {
		if std::mem::take(&mut self.renewed) {
			self.retry = Retry::new(Pacing::new(&self.config.backoff(), self.config.healthy).initial, now);
		}
	}

	/// Whether `target`, one the caller configured, carries a `?jwt=` beside configured tokens
	/// or a signer. A peer's redirect may, so never ask about one.
	fn refuses(&self, target: &A) -> bool {
		self.io.rejects_url_jwt() && self.io.url(target).is_some_and(auth::has_jwt)
	}

	/// Start a walk, unless the tokens ended. Only a retry's backoff checks the window, so
	/// the first dial of a run, a healthy migration, and a restart's redial always happen,
	/// even under a zero window.
	fn start(&mut self) {
		if self.redirect_origin.is_none() && self.configured.iter().any(|target| self.refuses(target)) {
			return self.done(Err(Failure::UrlJwtWithTokens.into()));
		}
		// An ended auth handle refuses every later session, so no dial can recover. A fresh
		// watch only reports an error once its handle has ended.
		if let Some(err) = self.io.ended() {
			return self.done(Err(err.into()));
		}
		self.phase = Phase::Next { index: 0 };
	}

	/// Ask for a probe of the live session's target over the preferred transport, or for its
	/// [`Dial`] answer first, returning `None` while that is pending.
	fn probe(&mut self, now: Instant) -> Option<Step<A, E, C::Handle>> {
		let Phase::Live(live) = &self.phase else {
			unreachable!("only a live session probes");
		};
		let target = live.target.clone();
		// Tokens set since the session was dialed can't join its caller URL's `?jwt=` on a new
		// dial. The serving session does without the probe, which resumes once they are cleared.
		let redirected = self.io.url(&live.origin) != self.io.url(&target);
		if !redirected && self.refuses(&target) {
			tracing::warn!("skipping a probe: {}", Failure::UrlJwtWithTokens);
			if let Phase::Live(live) = &mut self.phase
				&& let Some(probe) = live.probe.as_mut()
			{
				probe.failed(now, C::probe_jitter);
			}
			return None;
		}
		let deadline = self.config.timeout.map(|timeout| now.saturating_add(timeout));
		// The serving session is fine, so the probe reports no failure.
		if let Some(pending) = self.io.request(self.io.url(&target)?, None) {
			self.set_probe(Probing::Signing { deadline, pending });
			return None;
		}
		let (attempt, presented) = self.io.attempt(target, None);
		Some(self.probing(attempt, presented, deadline))
	}

	/// The probe's [`Dial`] answer: the probe with its signed tokens, `None` once it was skipped
	/// for a failed dial, or pending.
	fn probe_signed(&mut self, now: Instant, waiter: &kio::Waiter) -> Poll<Option<Step<A, E, C::Handle>>> {
		let Phase::Live(live) = &self.phase else {
			unreachable!("only a live session probes");
		};
		let Some(Probe {
			state: Probing::Signing { deadline, pending },
			..
		}) = &live.probe
		else {
			unreachable!("polled while signing");
		};
		let deadline = *deadline;
		let answer = std::task::ready!(self.io.answer(pending, waiter));
		match answer {
			Ok(tokens) => {
				let (attempt, presented) = self.io.attempt(live.target.clone(), Some(tokens));
				Poll::Ready(Some(self.probing(attempt, presented, deadline)))
			}
			Err(err) => {
				tracing::warn!(%err, "a probe's dial failed; skipping it");
				if let Phase::Live(live) = &mut self.phase
					&& let Some(probe) = live.probe.as_mut()
				{
					probe.failed(now, C::probe_jitter);
				}
				Poll::Ready(None)
			}
		}
	}

	/// Start `attempt` as the probe in flight, which `presented` presents once it gets through.
	fn probing(
		&mut self,
		attempt: Attempt<A>,
		presented: Option<D>,
		deadline: Option<Instant>,
	) -> Step<A, E, C::Handle> {
		tracing::debug!(peer = %ShownPeer(self.io.url(&attempt.target)), "probing the preferred transport");
		self.set_probe(Probing::Dialing { deadline, presented });
		Step::Probe(attempt)
	}

	fn set_probe(&mut self, state: Probing<P, D>) {
		if let Phase::Live(live) = &mut self.phase
			&& let Some(probe) = live.probe.as_mut()
		{
			probe.state = state;
		}
	}

	/// Ask the caller to dial the target at `index`, or, with [`Dials`], to answer its dial
	/// first, returning `None` while that is pending or once the target's credentials conflict.
	fn dial(&mut self, now: Instant, index: usize) -> Option<Step<A, E, C::Handle>> {
		// Tokens can be set while a walk is under way, after `start` checked its targets.
		if self.redirect_origin.is_none() && self.refuses(&self.targets[index]) {
			self.done(Err(Failure::UrlJwtWithTokens.into()));
			return None;
		}
		// This dial takes the latest tokens, so it is the successor any earlier handover asked for.
		self.requested = false;
		let url = self.io.url(&self.targets[index]);
		// The connect deadline covers the dial and the handshake, for every transport: it is
		// the only bound some of them have. The fixed bound applies only with a fallback.
		// It starts before a dial's answer, so a caller slow to sign spends it too.
		let connect = self.config.timeout;
		let attempt = (index + 1 < self.targets.len()).then_some(ATTEMPT);
		let deadline = match (attempt, connect) {
			(Some(attempt), Some(connect)) if connect <= attempt => {
				Some((now.saturating_add(connect), Failure::Timeout(connect)))
			}
			(Some(attempt), _) => Some((
				now.saturating_add(attempt),
				Failure::Attempt(ShownPeer(url).to_string()),
			)),
			(None, Some(connect)) => Some((now.saturating_add(connect), Failure::Timeout(connect))),
			(None, None) => None,
		};

		if let Some(url) = url
			&& let Some(pending) = self.io.request(url, self.failure.as_ref())
		{
			self.phase = Phase::Signing {
				index,
				deadline,
				pending,
			};
			return None;
		}

		let (dial, presented) = self.io.attempt(self.targets[index].clone(), None);
		Some(self.dialing(dial, presented, index, deadline))
	}

	/// The dial being signed has its answer: present `tokens` on it.
	fn signed(&mut self, tokens: Vec<auth::Token>) -> Step<A, E, C::Handle> {
		let Phase::Signing { index, deadline, .. } = std::mem::replace(&mut self.phase, Phase::Start) else {
			unreachable!("checked by the caller");
		};
		let (dial, presented) = self.io.attempt(self.targets[index].clone(), Some(tokens));
		self.dialing(dial, presented, index, deadline)
	}

	/// Hand the caller `dial`, presenting `presented`, as the dial in flight.
	fn dialing(
		&mut self,
		dial: Attempt<A>,
		presented: Option<D>,
		index: usize,
		deadline: Option<(Instant, Failure)>,
	) -> Step<A, E, C::Handle> {
		self.io.commit(presented.as_ref());
		tracing::info!(peer = %ShownPeer(self.io.url(&dial.target)), "connecting");
		self.phase = Phase::Dialing(Dialing { index, deadline });
		Step::Dial(dial)
	}

	/// The dial in flight failed: move on to the next target, or end the walk.
	fn fail(&mut self, now: Instant, err: E, verdict: Verdict) {
		let index = match std::mem::replace(&mut self.phase, Phase::Start) {
			Phase::Dialing(dialing) => dialing.index,
			Phase::Signing { index, .. } => index,
			_ => unreachable!("checked by the caller"),
		};
		self.attempt_failed(now, index, err, verdict);
	}

	/// The attempt at the target at `index` failed: move on to the next target, or end the walk.
	fn attempt_failed(&mut self, now: Instant, index: usize, err: E, verdict: Verdict) {
		self.failure = Some(err.clone());
		match verdict {
			// The peer's answer, not this address's, so unless it invites another attempt it
			// settles the whole walk. Carrying on would offer the same rejected credentials at
			// the peer's other addresses, and a later transport failure would overwrite the
			// real reason.
			Verdict::Settled => return self.walk_failed(now, err, verdict),
			Verdict::Retry | Verdict::Busy => {
				let verdict = match self.walk {
					Some((_, Verdict::Busy)) => Verdict::Busy,
					_ => verdict,
				};
				self.walk = Some((err.clone(), verdict));
			}
			Verdict::Unusable => {}
		}
		tracing::debug!(peer = %ShownPeer(self.io.url(&self.targets[index])), %err, "address unreachable");

		if index + 1 < self.targets.len() {
			self.phase = Phase::Next { index: index + 1 };
			return;
		}

		// One unusable target must not turn another target's transient failure terminal.
		match self.walk.take() {
			Some((transient, verdict)) => self.walk_failed(now, transient, verdict),
			None => self.walk_failed(now, err, Verdict::Unusable),
		}
	}

	fn fail_fast(&self) -> bool {
		!self.retry_from_startup && !self.established
	}

	fn walk_failed(&mut self, now: Instant, err: E, verdict: Verdict) {
		self.walk = None;
		// Otherwise a walk fails fast until a session was established: a peer that never
		// accepted one is more likely misconfigured (an unknown host, an untrusted certificate,
		// no version in common) than restarting, and only the caller can fix that. A busy one
		// is configured right and frees up. After that, every failure retries, whatever its kind.
		if verdict == Verdict::Unusable || self.config.once() || (self.fail_fast() && verdict != Verdict::Busy) {
			return self.done(Err(err));
		}
		self.queue.push_back(Change::Retrying(err.clone()));
		self.retry.last = Some(err);
		// A redirect target that no longer answers is dropped: the next walk dials the
		// configured addresses, which may still answer.
		self.targets.clone_from(&self.configured);
		self.redirect_origin = None;
		// No URL here: with several targets there isn't one to name, and each attempt
		// already logged the address it tried.
		self.back_off(now, self.config.backoff().timeout, false, "reconnecting after backoff");
	}

	/// Act on a GOAWAY the predecessor's peer sent after we left it, the way
	/// [`end`](Self::end) would have: an accepted redirect becomes the only target, and a dial
	/// still headed for the leaving peer is dropped. Anything else leaves the targets alone,
	/// since the policy is already leaving that session.
	fn follow(&mut self, waiter: &kio::Waiter) -> Option<Step<A, E, C::Handle>> {
		let predecessor = self.predecessor.as_mut()?;
		predecessor.redirect.as_ref()?;
		let Poll::Ready(msg) = self.io.goaway(&predecessor.session, waiter) else {
			return None;
		};
		// No need to establish the policy here: only an established session leaves.
		let redirect = predecessor.redirect.take()?;
		let target = match msg.map(|msg| {
			self.config
				.goaway()
				.redirect
				.target(msg.uri(), &redirect, self.config.pinned)
		}) {
			Ok(Ok(Some(target))) => target,
			// A closed session, a restart in place, or a refused redirect: nothing to follow.
			_ => return None,
		};
		tracing::info!(peer = %Shown(&target), "draining predecessor's peer redirected; following");
		// No loop scoring here: only a session we left leads here, and the probe's backoff or the
		// handover's pacing paces those. The session this dial lands on is scored when it ends.
		self.targets = vec![(self.io.urls()?.assign)(target)];
		self.redirect_origin = Some(predecessor.origin.clone());
		// A walk of the replaced targets gives way to one of the new target.
		if matches!(
			self.phase,
			Phase::Dialing(_) | Phase::Signing { .. } | Phase::Next { .. }
		) {
			self.walk = None;
		}
		match self.phase {
			Phase::Dialing(_) => {
				self.phase = Phase::Start;
				Some(Step::Abandon)
			}
			// An index into the replaced targets; a dial being signed for one is dropped unseen.
			Phase::Next { .. } | Phase::Signing { .. } => {
				self.phase = Phase::Start;
				None
			}
			// A backoff still paces the next dial, which now goes to the new target.
			_ => None,
		}
	}

	/// Score how a live session ended and decide what follows.
	fn end(&mut self, now: Instant, ended: Ended) {
		let Phase::Live(live) = std::mem::replace(&mut self.phase, Phase::Start) else {
			unreachable!("only a live session ends");
		};
		let tenure = now.saturating_duration_since(live.since);
		let target = live.target.clone();
		let url = self.io.url(&target).cloned();
		let pacing = Pacing::new(&self.config.backoff(), self.config.healthy);
		// The connected target owns the policy, including when connecting once. A refused
		// redirect is terminal: the peer is leaving and named somewhere we won't go, so
		// redialing the old address or a fallback would ignore it. Once an update gave the
		// session up, the caller's targets say where to go instead.
		let assigned = match (&ended, &url) {
			(Ended::Goaway(msg), Some(url)) if !live.superseded => {
				match self.config.goaway().redirect.target(msg.uri(), url, self.config.pinned) {
					Ok(assigned) => assigned,
					Err(failure) => return self.done(Err(failure.into())),
				}
			}
			_ => None,
		};
		if assigned.is_some() && self.io.urls().is_some_and(|urls| (urls.fixed)(&target)) {
			return self.done(Err(Failure::Fixed.into()));
		}
		// Connecting once leaves rather than migrating. There is no replacement to dial, and a
		// GOAWAY naming no deadline never force-closes, so the peer stops accepting requests and
		// waits for us. Validate redirects and fixed targets above before ending cleanly.
		if self.config.once() && matches!(ended, Ended::Goaway(_)) {
			return self.done(Ok(()));
		}

		// Two peers that each hold a session past the healthy bar can still bounce us between
		// them forever. Returning to an endpoint that already sent us elsewhere in this run of
		// migrations skips the healthy-session reset, so the backoff escalates and the retry
		// window still applies. A one-way rolling restart never revisits one, and a GOAWAY
		// back to the same place is a restart, not a move, so it never counts. A session that
		// outlived the capped delay already redials no faster than the backoff would allow, so
		// it starts a new run: rolling restarts days apart never add up to a loop.
		if matches!(ended, Ended::Closed(_)) || tenure >= pacing.settled() {
			self.redirects.reset();
		}
		// Only an accepted redirect is a move: an empty or ignored one reconnects in place.
		let looped = assigned.as_ref().zip(url.as_ref()).is_some_and(|(target, url)| {
			let from = endpoint(url);
			let to = endpoint(target);
			to != from && self.redirects.depart(from, &to)
		});

		// Only an established session can reset the retry window. A slow refusal, a short
		// session or a redirect loop counts as a failed attempt.
		let healthy = live.stage.established() && !looped && self.retry.settle(now, tenure, &pacing);

		let msg = match ended {
			Ended::Goaway(msg) => msg,
			Ended::Closed(err) => return self.closed(now, err, healthy, url.as_ref()),
		};

		// An accepted redirect is an assignment: keep dialing it from here on, and only it,
		// until a walk to it fails and `walk_failed` restores the configured addresses. The
		// peer named exactly one place to go, which retires whatever other addresses got us
		// to this session.
		let url = match (assigned, self.io.urls()) {
			(Some(target), Some(urls)) => {
				self.targets = vec![(urls.assign)(target.clone())];
				self.redirect_origin = Some(live.origin.clone());
				Some(target)
			}
			_ => url,
		};

		// Hand over gracefully however the backoff scores this session. The old one keeps
		// serving until it closes or overstays, so its routes stay attached and live tracks
		// splice onto the replacement at a group boundary. Only on lite-07: lite-05/06 carry no
		// instance, so a front stays pinned to the drained session and its tracks end with it.
		tracing::info!(peer = %ShownPeer(url.as_ref()), "upstream GOAWAY; migrating");
		if let Some(old) = self.predecessor.take() {
			self.io.retire(&old.session);
		}
		self.predecessor = Some(Predecessor {
			cap: Cap::new(
				now.saturating_add(self.config.goaway().handover),
				msg.timeout().map(|timeout| now.saturating_add(timeout)),
			),
			session: live.session,
			closing: false,
			// Its GOAWAY was just acted on.
			redirect: None,
			target,
			origin: live.origin,
		});
		self.queue.push_back(Change::Migrating);

		// No backoff: a handover off a healthy session is not a failure.
		if healthy {
			return;
		}

		// Drained almost immediately, or looped back. The backoff still escalates, so the
		// redials cannot hammer the peer, and the old session serves across the wait.
		//
		// A direct target or empty URI means "reconnect to me": the peer is restarting and drains each new
		// session until it goes, which is no failure, since every one serves. A named URI is
		// a redirect, scored as a failed attempt so two peers bouncing us between them
		// eventually give up.
		let restarting = self.io.urls().is_none() || msg.uri().is_empty();
		if !restarting {
			let err: E = if looped { Failure::Loop } else { Failure::Redirected }.into();
			self.failure = Some(err.clone());
			self.queue.push_back(Change::Retrying(err.clone()));
			self.retry.last = Some(err);
		}
		// A restart's pacing is not capped by the window: a delay longer than the window
		// would otherwise spend it all and end the loop without a redial.
		let window = if restarting {
			None
		} else {
			self.config.backoff().timeout
		};
		let reason = if looped {
			"peer redirected back in a loop; retrying after backoff"
		} else {
			"peer drained the session immediately; retrying after backoff"
		};
		self.back_off(now, window, restarting, reason);
	}

	/// The live session closed with `err`.
	fn closed(&mut self, now: Instant, err: Error, healthy: bool, url: Option<&Url>) {
		let busy = err.busy();
		let err = E::from(err);
		self.failure = Some(err.clone());
		// Connecting once, the session ending ends the policy with its close reason.
		if self.config.once() {
			return self.done(Err(err));
		}
		// Until a session was established, a close ends the policy as a failed walk does. It
		// is how a peer refuses a session that is already live, such as a rejected credential
		// on moq-lite 03 or later, closed before the peer's SETUP or AUTH_OK; redialing would
		// offer the same credential forever. Only a busy peer, which judged no credential, is
		// retried, and as for a refused dial, tokens replaced since change nothing.
		if self.fail_fast() && !busy {
			return self.done(Err(err));
		}

		// A predecessor still draining serves again, so this is no outage: the caller moves
		// back onto it. One closing gracefully already carries nothing and takes no new work.
		if let Some(predecessor) = self.predecessor.as_mut().filter(|predecessor| !predecessor.closing) {
			predecessor.cap.stop();
			self.queue.push_back(Change::Migrating);
			self.queue.push_back(Change::Retrying(err.clone()));
		} else {
			self.queue.push_back(Change::Offline(Some(err.clone())));
		}
		if healthy {
			// The window was reset, so a one-off drop reconnects promptly.
			tracing::warn!(peer = %ShownPeer(url), "session closed, reconnecting");
		} else {
			// Connected then dropped almost immediately, such as a server that accepts then
			// resets. Keep the reason so the give-up reports a real cause, and back off so
			// repeated flaps escalate instead of spinning.
			tracing::warn!(peer = %ShownPeer(url), %err, "session severed immediately, retrying");
			self.retry.last = Some(err);
		}
		self.back_off(now, self.config.backoff().timeout, false, "reconnecting after backoff");
	}

	/// Wait out the next jittered delay, capped by what remains of `window`, if any.
	fn back_off(&mut self, now: Instant, window: Option<Duration>, restart: bool, reason: &'static str) {
		let wait = C::retry_jitter(self.retry.delay);
		let wait = match window {
			None => wait,
			Some(window) => match window.checked_sub(now.saturating_duration_since(self.retry.start)) {
				Some(left) => wait.min(left),
				None => return self.done(Err(self.exhausted(window))),
			},
		};
		tracing::warn!(?wait, "{reason}");
		self.phase = Phase::Backoff {
			until: now.saturating_add(wait),
			restart,
		};
	}

	/// Giving up once the retry `window` ran out.
	fn exhausted(&self, window: Duration) -> E {
		Failure::Exhausted {
			after: window,
			last: self.retry.last.as_ref().map(ToString::to_string),
		}
		.into()
	}

	fn done(&mut self, result: Result<(), E>) {
		self.io.close();
		self.predecessor = None;
		self.phase = Phase::Done;
		self.queue.push_back(Change::Done(result));
	}
}

impl<A, E> Drop for Reconnect<A, E> {
	fn drop(&mut self) {
		// Whoever answers the dials stops once nothing will ask again.
		if let Some(dials) = &self.core.io.dials {
			dials.close();
		}
	}
}

/// The tokens a [`Dial`] was answered with, or the error ending the policy: the caller's, or
/// [`Failure::Unanswered`] for a dial dropped unanswered.
fn poll_answer<E: Clone + From<Failure>>(
	pending: &dials::Pending<E>,
	waiter: &kio::Waiter,
) -> Poll<Result<Vec<auth::Token>, E>> {
	let answer = std::task::ready!(pending.poll(waiter, |answer| match &**answer {
		Some(dials::Answer::Present(tokens)) => Poll::Ready(Ok(tokens.clone())),
		Some(dials::Answer::Fail(err)) => Poll::Ready(Err(err.clone())),
		None => Poll::Pending,
	}));
	// Closed unanswered: the dial was dropped.
	Poll::Ready(answer.unwrap_or_else(|_| Err(Failure::Unanswered.into())))
}

/// Effect boundary for a single session. The GOAWAY latch travels with it
/// across a successful probe, even while a replacement is being signed.
trait Sessions<S> {
	type Handle;
	fn handle(&self, peer: &S) -> Self::Handle;
	fn is_silent(&self, peer: &S) -> bool;
	fn accepted(&self, peer: &S, waiter: &kio::Waiter) -> bool;
	fn goaway(&self, peer: &S, waiter: &kio::Waiter) -> Poll<crate::Result<goaway::Goaway>>;
	fn closed(&self, peer: &S, waiter: &kio::Waiter) -> Poll<Error>;
	fn idle(&self, peer: &S, waiter: &kio::Waiter) -> bool;
	/// Whether the session holds its peer's initial announcements, or was released.
	fn synced(&self, peer: &S, waiter: &kio::Waiter) -> bool;
	fn drain(&mut self, peer: &S);
	fn start_close(&mut self, peer: &S);
	fn retire(&mut self, peer: &S);
	fn timeout(&mut self, peer: &S);
}

struct Watched {
	session: Session,
	goaway: goaway::Consumer,
}

impl<A, E> Sessions<Watched> for Runtime<A, E> {
	type Handle = Box<Session>;
	fn handle(&self, peer: &Watched) -> Self::Handle {
		Box::new(peer.session.clone())
	}
	fn is_silent(&self, peer: &Watched) -> bool {
		peer.session.is_silent()
	}
	fn accepted(&self, peer: &Watched, waiter: &kio::Waiter) -> bool {
		peer.session.poll_accepted(waiter).is_ready()
	}
	fn goaway(&self, peer: &Watched, waiter: &kio::Waiter) -> Poll<crate::Result<goaway::Goaway>> {
		peer.goaway.poll(waiter)
	}
	fn closed(&self, peer: &Watched, waiter: &kio::Waiter) -> Poll<Error> {
		peer.session.poll_closed(waiter)
	}
	fn idle(&self, peer: &Watched, waiter: &kio::Waiter) -> bool {
		peer.session.poll_idle(waiter).is_ready()
	}
	fn synced(&self, peer: &Watched, waiter: &kio::Waiter) -> bool {
		peer.session.poll_synced(waiter).is_ready()
	}
	fn drain(&mut self, peer: &Watched) {
		if peer.session.leave().is_err() {
			tracing::debug!("the session was already draining");
		}
	}
	fn start_close(&mut self, peer: &Watched) {
		peer.session.start_close();
	}
	fn retire(&mut self, peer: &Watched) {
		peer.session.abort(Error::Session(crate::SessionError::GoawayTimeout));
	}
	fn timeout(&mut self, peer: &Watched) {
		// Release auth before the next address's session can attach to the same handle.
		peer.session.tokens().close(Error::Timeout);
		peer.session.abort(Error::Timeout);
	}
}

trait Signer<A, E, P, D> {
	fn urls(&self) -> Option<&Urls<A>>;
	fn url<'a>(&self, target: &'a A) -> Option<&'a Url> {
		self.urls().map(|urls| (urls.url)(target))
	}
	fn probe_jitter(delay: Duration) -> Duration;
	fn retry_jitter(delay: Duration) -> Duration;
	fn ended(&self) -> Option<Error>;
	fn rejects_url_jwt(&self) -> bool {
		false
	}
	fn request(&mut self, url: &Url, failure: Option<&E>) -> Option<P>;
	fn answer(&mut self, pending: &P, waiter: &kio::Waiter) -> Poll<Result<Vec<auth::Token>, E>>;
	fn attempt(&mut self, target: A, signed: Option<Vec<auth::Token>>) -> (Attempt<A>, Option<D>);
	fn commit(&mut self, presented: Option<&D>);
	/// The error of a started dial whose deadline passed.
	fn expired(&mut self, failure: Failure) -> E;
	fn close(&mut self);
}

struct Runtime<A, E> {
	urls: Option<Urls<A>>,
	tokens: Option<auth::Tokens>,
	dials: Option<Dials<E>>,
	/// Makes an expired dial's error, from [`Reconnect::with_expired`].
	///
	/// Asserted so the policy stays unwind safe without asking it of the caller: the policy
	/// changes nothing around the call that a panic could leave half done.
	expired: Option<AssertUnwindSafe<Box<Expired<E>>>>,
}

type Expired<E> = dyn FnMut(Failure) -> E + Send + Sync;

impl<A, E: Clone + From<Failure>> Signer<A, E, dials::Pending<E>, auth::Dial> for Runtime<A, E> {
	fn urls(&self) -> Option<&Urls<A>> {
		self.urls.as_ref()
	}
	fn probe_jitter(delay: Duration) -> Duration {
		delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0)
	}
	// Spread retries more widely than probes so the short initial delay doesn't bunch a fleet's redials.
	fn retry_jitter(delay: Duration) -> Duration {
		delay.mul_f64(0.25 + kio::clock::rng().random::<f64>() * 0.75)
	}
	fn ended(&self) -> Option<Error> {
		if let Some(tokens) = &self.tokens
			&& let Poll::Ready(Err(err)) = tokens.handle().grant().poll_changed(&kio::Waiter::noop())
		{
			return Some(err);
		}
		None
	}
	fn rejects_url_jwt(&self) -> bool {
		self.dials.is_some() || self.tokens.as_ref().is_some_and(|tokens| !tokens.is_empty())
	}
	fn request(&mut self, url: &Url, failure: Option<&E>) -> Option<dials::Pending<E>> {
		self.dials
			.as_ref()
			.map(|dials| dials.request(url.clone(), failure.cloned()))
	}
	fn expired(&mut self, failure: Failure) -> E {
		match &mut self.expired {
			Some(expired) => expired(failure),
			None => failure.into(),
		}
	}
	fn answer(&mut self, pending: &dials::Pending<E>, waiter: &kio::Waiter) -> Poll<Result<Vec<auth::Token>, E>> {
		poll_answer(pending, waiter)
	}
	fn close(&mut self) {
		if let Some(dials) = &self.dials {
			dials.close();
		}
	}
	/// The attempt dialing the target at `index`, and the tokens it presents: the `signed` ones
	/// a [`Dial`] answered with, or else the held ones, read without touching the live
	/// session's tokens.
	fn attempt(&mut self, target: A, signed: Option<Vec<auth::Token>>) -> (Attempt<A>, Option<auth::Dial>) {
		let presented = self.url(&target).and_then(|url| match signed {
			Some(tokens) => Some(auth::Tokens::preview_signed(url, tokens)),
			None => self.tokens.as_ref().map(|tokens| tokens.preview(url)),
		});
		let token = presented.as_ref().and_then(|presented| presented.token.clone());
		let auth = self.tokens.as_ref().map(auth::Tokens::handle);
		(
			Attempt {
				target,
				token,
				signed: presented.as_ref().and_then(auth::Dial::extras),
				auth,
			},
			presented,
		)
	}

	/// Make `presented` the tokens' latest dial. Called before the dial's session driver
	/// starts, so a request the session sends early waits on the held tokens' answers rather
	/// than being refused outside the connection credential's grant.
	fn commit(&mut self, presented: Option<&auth::Dial>) {
		if let (Some(tokens), Some(presented)) = (&self.tokens, presented) {
			tokens.commit(presented);
		}
	}
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
	match (a, b) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(a, b) => a.or(b),
	}
}

/// The retry pacing resolved from [`Backoff`].
struct Pacing {
	/// The first delay, already under the cap.
	initial: Duration,
	/// The delay cap, or `None` for uncapped.
	max: Option<Duration>,
	/// At least 1: a multiplier of zero means no growth, not a delay that shrinks to nothing.
	multiplier: u32,
	/// The bar a session must clear to count as healthy.
	healthy: Duration,
}

impl Pacing {
	fn new(backoff: &Backoff, healthy: Duration) -> Self {
		let max = backoff.max;
		Self {
			initial: max.map_or(backoff.initial, |max| backoff.initial.min(max)),
			max,
			multiplier: backoff.multiplier.max(1),
			healthy,
		}
	}

	/// The delay for the attempt after one that waited `delay`.
	fn next(&self, delay: Duration) -> Duration {
		let next = delay.saturating_mul(self.multiplier);
		self.max.map_or(next, |max| next.min(max))
	}

	/// How long a session must last to start a new run of redirects.
	///
	/// One that outlived the capped delay already redials no faster than the backoff would
	/// allow. Uncapped, the healthy bar is the only rate the config names.
	fn settled(&self) -> Duration {
		self.max.unwrap_or(self.healthy)
	}
}

/// The backoff window across a run of failed attempts.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Retry<E> {
	/// The wait before the next attempt, before jitter.
	delay: Duration,
	/// When this run of failures began; the give-up timeout counts from here.
	start: Instant,
	/// The latest failure, so giving up reports a real cause.
	last: Option<E>,
}

impl<E> Retry<E> {
	fn new(initial: Duration, now: Instant) -> Self {
		Self {
			delay: initial,
			start: now,
			last: None,
		}
	}

	/// Score how long a session served: past the healthy bar starts a fresh retry window.
	fn settle(&mut self, now: Instant, tenure: Duration, pacing: &Pacing) -> bool {
		let healthy = tenure >= pacing.healthy;
		if healthy {
			*self = Self::new(pacing.initial, now);
		}
		healthy
	}
}

/// When a predecessor's handover ends.
///
/// It runs only while a successor serves. Until one does, only the predecessor's peer ends it, by
/// closing it: an in-place upgrade or a slow dial must not leave nothing serving.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Cap {
	/// When the handover ends. While it is stopped, the soonest it could.
	at: Instant,
	/// The deadline the peer's GOAWAY named, which a running handover never outlasts. None for one
	/// that named none, as every GOAWAY over moq-lite, or for a session this side left.
	peer: Option<Instant>,
	running: bool,
}

impl Cap {
	/// One not running yet, which `at` is the soonest end of.
	fn new(at: Instant, peer: Option<Instant>) -> Self {
		let at = earliest(Some(at), peer).unwrap_or(at);
		Self {
			at,
			peer,
			running: false,
		}
	}

	/// The instant to end the handover at, while it runs.
	fn due(&self) -> Option<Instant> {
		self.running.then_some(self.at)
	}

	/// The successor was established at `now`.
	fn start(&mut self, now: Instant, handover: Duration) {
		kio::sim_sometimes!("a drained session serves until its replacement does");
		*self = Self {
			running: true,
			..Self::new(now.saturating_add(handover), self.peer)
		};
	}

	/// The successor closed, so the predecessor serves on until another is established.
	fn stop(&mut self) {
		self.running = false;
	}
}

/// An old session kept serving after a handover so its in-flight groups finish.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Predecessor<A, S> {
	session: S,
	cap: Cap,
	/// Whether [`Self::poll_idle`] started the graceful close.
	closing: bool,
	/// Watches for a redirect from the peer, set when we left this session.
	redirect: Option<Url>,
	/// The address dialed, and the configured one that led there, as for [`Live`].
	target: A,
	origin: A,
}

impl<A, S> Predecessor<A, S> {
	/// Close the old session gracefully once it carries no subscription or fetch.
	///
	/// Only while a replacement serves and has synced: until then everything new still lands
	/// here. The handover window still bounds the close.
	fn poll_idle(&mut self, io: &mut impl Sessions<S>, waiter: &kio::Waiter) {
		if self.closing || !io.idle(&self.session, waiter) {
			return;
		}
		tracing::debug!("old session carries nothing after its handover; closing");
		self.closing = true;
		io.start_close(&self.session);
	}

	/// Poll the drain; `true` once it is over.
	fn poll(&mut self, io: &mut impl Sessions<S>, now: Instant, waiter: &kio::Waiter) -> bool {
		if io.closed(&self.session, waiter).is_ready() {
			tracing::debug!("old session drained cleanly after its handover");
			return true;
		}
		if self.cap.due().is_some_and(|at| now >= at) {
			tracing::warn!("old session did not drain in time; closing");
			io.retire(&self.session);
			return true;
		}
		false
	}
}
