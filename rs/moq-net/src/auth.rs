//! In-band authorization: present tokens to the peer and learn what they grant.
//!
//! Each side of a session presents the credential its connection
//! already carried (the URL, a client certificate, or nothing) right after
//! setup, and learns the [`Grant`] it earned. `Session::auth`
//! returns the [`Handle`]: [`grant`](Handle::grant) is the union of every token
//! this side presented, and `add` presents another without
//! reconnecting. The returned [`Credential`] is cloneable; dropping its last clone withdraws it.
//! A [`Route`](crate::origin::RouteInfo) can name it, so the request advertising the route
//! carries it too, and swapping it renews that request in place.
//!
//! A handle passed to `Client::with_auth` outlives its sessions: each session built on it
//! presents every token it holds, so a route naming one of its [`Credential`]s keeps it across a
//! reconnect. Only the peer's verdict ends such a token; a session ending leaves it for the
//! next. It backs one active session at a time, plus the ones draining after a GOAWAY.
//!
//! The other direction, answering the peer's tokens, is automatic: the session
//! grants what its own origin handles allow. A server that verifies tokens itself
//! takes the client's from `server::Handshake::requests` before accepting, and then
//! answers every token the client presents. Either way,
//! [`authorize`](Handle::authorize) re-authorizes the peer on a live session, narrower
//! or wider, on every version, whether or not it speaks AUTH.
//!
//! Every token the peer presents is one kind of [`Request`], answered on the same queue,
//! wherever it rode: its own AUTH stream, or a moq-transport `AUTHORIZATION TOKEN` on a
//! request. Requests naming the same token on one session share its verification.
//! The session enforces each grant it issues. An AUTH token's grant, and a moq-transport
//! token's on a SUBSCRIBE, FETCH, TRACK_STATUS, or SUBSCRIBE_NAMESPACE (or an update to one),
//! joins the session's scope, which every request is held to, so a later token renews every
//! request at once. A moq-transport session token only adds to the scope: a request the scope
//! already covers goes on while its token verifies, and a refusal ends nothing else covers.
//! The scope keeps the newest one granted, withdrawing the one before. Only a route's token, on
//! a PUBLISH_NAMESPACE or PUBLISH, holds its request to that token's grant alone and ends with
//! it.
//!
//! Older moq-lite versions and moq-transport carry no AUTH exchange: there the grant stays
//! `None`. On moq-transport a [`Credential`] is still answered, with a grant that stays
//! unknown, since a request that names it carries its token; on moq-lite without AUTH its
//! answer is [`StreamError::NotSupported`](crate::StreamError::NotSupported). moq-lite carries a grant's prefixes as they are, and refuses one
//! too large for a single AUTH_OK rather than trim it.
//!
//! [`Grant::expires`] is enforced by the session; note that only a moq-transport route
//! token's grant ends on its own when its expiry arrives, while a session-scoped grant
//! stays live until re-authorized or revoked.

use std::{
	collections::{BTreeMap, VecDeque},
	task::Poll,
	time::Duration,
};

use bytes::Bytes;

use crate::{Error, Prefixes, Result, SessionError, clock::Instant};

#[cfg(feature = "_fuzz")]
mod bench;
mod map;
use map::Map;
mod tally;
#[cfg(feature = "async")]
pub(crate) use tally::{Delta, Members};
mod tokens;

pub(crate) use crate::extract_jwt as jwt;
#[cfg(feature = "_fuzz")]
pub use bench::TokenBench;
pub(crate) use tokens::{Dial, locate};
pub use tokens::{EmptyToken, Token, TokenStatus, TokenWatch, Tokens};

/// `ready!` for a `kio::Shared` poll, which yields a guard rather than a result.
macro_rules! ready_or {
	($e:expr) => {
		match $e {
			Poll::Ready(guard) => guard,
			Poll::Pending => return Poll::Pending,
		}
	};
}

/// How a peer accepted a token [`Handle::add`] presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	/// Granted on its AUTH stream: its grant joins the union.
	Granted,
	/// Taken only for the requests that name it, on moq-transport without AUTH.
	Requests,
}

#[doc(inline)]
pub use kixel_net::auth::Grant;

/// How long a token refused for a reason that may pass waits before its session presents it
/// again, doubling on each refusal up to [`RETRY_MAX`]. A moq-transport refusal that may pass
/// asks its peer to wait as long.
pub(crate) const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Whether a token's stream ending with `err` is the peer's verdict on it: a final refusal,
/// [`StreamError::NotSupported`], or a clean close after a grant. Anything else, a reset included,
/// left the token undecided.
fn verdict(phase: &Phase, err: &Error) -> bool {
	matches!(phase, Phase::Refused { undecided: false, .. } | Phase::Finished)
		|| matches!(err, Error::Stream(crate::StreamError::NotSupported))
}

/// The shared state behind one [`Handle`]: the tokens it presents, and every session
/// it backs.
#[derive(Default)]
pub(crate) struct State {
	/// Created by a session for itself, so it ends with that session.
	bound: bool,
	/// Set once the handle ends; every waiter resolves with it.
	closed: Option<Error>,
	next_id: u64,
	/// Every token the application added that it has not withdrawn.
	tokens: Map<u64, Entry>,
	next_link: u64,
	/// Every session built on this handle that has not dropped, oldest first.
	links: Map<u64, Attached>,
	/// What the peer's connection credential lets it do, in the peer's terms: `None` (only
	/// the origin handles bound it) until [`Handle::authorize`] sets it; the grant it was
	/// last called with.
	limit: Option<Grant>,
	next_issue: u64,
	acceptor: Acceptor,
	/// The tokens a [`Tokens`] presents on this handle's sessions, when it was built by one.
	configured: Option<tokens::Configured>,
}

/// A token the application added, presented on every session of its handle.
struct Entry {
	value: Bytes,
	/// The first verdict any session's peer gave: how it accepted the token, or why it ended.
	answered: Option<Result<Answer>>,
	/// Why the token ended for good: a peer's refusal or revocation, or the handle's end.
	ended: Option<Error>,
	/// Whether any session's peer granted it in band, whatever it first answered.
	inband: bool,
}

/// One session's side of a handle.
struct Attached {
	/// Whether the negotiated version carries AUTH at all.
	supported: bool,
	/// Whether a request can carry a token itself (moq-transport), so an auth needs no
	/// AUTH stream to be named.
	requests: bool,
	/// Set once the session ends.
	closed: Option<Error>,
	/// The session's GOAWAY: once either side sends one, the session is draining.
	goaway: Option<std::sync::Arc<crate::goaway::Handle>>,
	/// Every token this session presented that has not been withdrawn.
	slots: Map<u64, Slot>,
	/// Signed AUTH tokens belonging only to this session.
	extras: BTreeMap<Bytes, u64>,
	/// Tokens waiting for the driver to open their stream.
	opening: VecDeque<u64>,
	/// The reduced union of open tokens, frozen at session close.
	granted: tally::Tally,
	/// The peer replied to some token, so the union is known even when empty.
	replied: bool,
	/// The grants the application issued to the peer's session tokens, by issue, in the
	/// peer's terms: its AUTH tokens and the moq-transport tokens its requests carry. A route
	/// token, on a PUBLISH_NAMESPACE or PUBLISH, never joins them.
	issued: Map<u64, Grant>,
	/// What the link the session runs over grants the peer, in place of the handle's limit.
	linked: Option<Grant>,
	/// The limit and every issued grant.
	scoped: tally::Tally,
	#[cfg(feature = "_relay")]
	changes: Option<crate::stats::Changes>,
	/// The newest request-carried token granted, by its place in the order the peer
	/// presented them; `0` before any. It and no older one holds a grant in `issued`.
	newest_request: u64,
	/// Issued grants only constrain the peer after the application sets a limit.
	limited: bool,
	/// Bumped whenever the union or the scope changes, so the session's per-stream
	/// gates can skip re-matching paths on every wakeup.
	epoch: u64,
	/// Whether the peer has accepted the connection, credential included: at once, unless
	/// the session [awaits its answer](Link::await_acceptance) or the version
	/// [has none](Link::silent).
	acceptance: Acceptance,
	/// The session credential this side's moq-transport requests carry, if any.
	carried: Carried,
}

/// The session credential a moq-transport dialer copies onto each of its requests, so a peer
/// that reads tokens only from requests admits it.
#[derive(Default)]
struct Carried {
	token: Option<crate::setup::Token>,
	/// The dial's URL brought it, as a cluster peer's does, so a token change leaves it.
	pinned: bool,
	/// Bumped on each change, so the session's live requests renew with the new one.
	revision: u64,
}

/// Whether a session's peer accepted the connection credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Acceptance {
	/// With its handshake, or with the answer the session awaited.
	Accepted,
	/// Not yet: the peer's SETUP (a client without AUTH) or its AUTH_OK to the connection's
	/// own credential (a lite-07 client) is still to come, and the peer can still refuse.
	Awaiting,
	/// Never said: the version has no answer, so the peer refuses only by closing the
	/// session (a lite-03/04 client).
	Silent,
}

/// One token as one session presents it.
struct Slot {
	token: Bytes,
	/// Presented by the session itself at setup, so enforcement waits on it.
	setup: bool,
	phase: Phase,
	/// The peer's latest verdict on this session: `Ok` once granted, or the final refusal,
	/// revocation, or clean close that ended it. A lost stream or the session's close is none.
	verdict: Option<Result<()>>,
}

/// Where one session is with one token. Each `backoff` is the delay before the last retry,
/// which the next one doubles.
enum Phase {
	/// Waiting for the driver to open its AUTH stream: first presented, or between retries.
	Queued { backoff: Option<Duration> },
	/// Its stream is open and the driver owns ending it, but the peer has not replied.
	Pending { backoff: Option<Duration> },
	/// The peer's latest reply on the open stream is this AUTH_OK.
	Granted(Grant),
	/// The peer refused the current attempt with an AUTH_ERROR; the driver retries or ends it.
	/// `undecided` when its code says the acceptor failed to decide, so the token is
	/// presented again rather than ended.
	Refused { backoff: Option<Duration>, undecided: bool },
	/// The last [`Credential`] clone dropped while its stream was open: the driver closes the
	/// stream, and any grant holds until then.
	Withdrawn { grant: Option<Grant> },
	/// Only requests carry it, on a version without AUTH, so nothing will answer.
	Requests,
	/// The peer closed the stream cleanly after a grant: it ended the grant without revoking
	/// it, so the driver ends the token rather than presenting it again.
	Finished,
	/// Over on this session, and why.
	Ended(Error),
}

impl Phase {
	/// The grant the token adds to the union.
	fn grant(&self) -> Option<&Grant> {
		match self {
			Self::Granted(grant) | Self::Withdrawn { grant: Some(grant) } => Some(grant),
			_ => None,
		}
	}

	/// Whether the token has its answer: a grant, an end, or none to wait for.
	fn answered(&self) -> bool {
		!matches!(
			self,
			Self::Queued { .. } | Self::Pending { .. } | Self::Refused { .. } | Self::Withdrawn { grant: None }
		)
	}

	/// Why the token ended here, once it has.
	fn ended(&self) -> Option<&Error> {
		match self {
			Self::Ended(err) => Some(err),
			_ => None,
		}
	}

	/// Still wanted and not over: neither withdrawn nor ended.
	fn live(&self) -> bool {
		!matches!(self, Self::Withdrawn { .. } | Self::Ended(_))
	}
}

/// Who answers the peer's tokens. Decided once, when a driver first runs.
#[derive(Default)]
enum Acceptor {
	/// Nobody asked yet; the app may still take [`Handle::requests`].
	#[default]
	Undecided,
	/// The app answers every token.
	App(Pending),
	/// The session answers from its own origin handles.
	Default,
}

impl Attached {
	fn new(supported: bool, requests: bool, limit: Option<&Grant>) -> Self {
		let mut attached = Self {
			supported,
			requests,
			closed: None,
			goaway: None,
			slots: Map::default(),
			extras: BTreeMap::new(),
			opening: VecDeque::new(),
			granted: tally::Tally::default(),
			replied: false,
			issued: Map::default(),
			linked: None,
			scoped: tally::Tally::default(),
			#[cfg(feature = "_relay")]
			changes: None,
			newest_request: 0,
			limited: false,
			epoch: 0,
			acceptance: Acceptance::Accepted,
			carried: Carried::default(),
		};
		attached.scoped.replace(None, limit);
		attached.rescope(limit.is_some(), true);
		attached
	}

	/// Whether the session still takes new work: open, with no GOAWAY sent or received.
	fn active(&self) -> bool {
		self.closed.is_none() && !self.goaway.as_ref().is_some_and(|goaway| goaway.draining())
	}

	/// Present the handle's token `id` on this session, returning the answer when the
	/// session settles it at once: `Ok` when only a request can carry it, so nothing will
	/// answer, and [`StreamError::NotSupported`] when nothing can.
	///
	/// A draining session takes no new tokens, so its verdict never ends one its successor
	/// carries.
	fn offer(&mut self, id: u64, token: &Bytes) -> Option<Result<()>> {
		if !self.active() {
			return None;
		}
		let (phase, answered) = match (self.supported, self.requests) {
			(true, _) => (Phase::Queued { backoff: None }, None),
			(false, true) => (Phase::Requests, Some(Ok(()))),
			(false, false) => (
				Phase::Ended(Error::Stream(crate::StreamError::NotSupported)),
				Some(Err(Error::Stream(crate::StreamError::NotSupported))),
			),
		};
		self.slots.insert(
			id,
			Slot {
				token: token.clone(),
				setup: false,
				phase,
				verdict: None,
			},
		);
		if self.supported {
			self.opening.push_back(id);
		}
		answered
	}

	/// End token `id` on this session, if it is still live here.
	fn end(&mut self, id: u64, err: &Error) {
		match self.slots.get(&id).map(|slot| &slot.phase) {
			None | Some(Phase::Ended(_)) => return,
			// Nothing will read a withdrawn slot again, and its driver finds it gone.
			Some(Phase::Withdrawn { .. }) => self.remove(id),
			Some(_) => self.set(id, Phase::Ended(err.clone())),
		}
		self.epoch += 1;
	}

	/// The last [`Credential`] clone for token `id` dropped.
	fn withdraw(&mut self, id: u64) {
		let Some(slot) = self.slots.get_mut(&id) else {
			return;
		};
		slot.phase = match &mut slot.phase {
			// The open stream's close is what ends it, and its grant holds until then.
			Phase::Pending { .. } | Phase::Refused { .. } | Phase::Finished => Phase::Withdrawn { grant: None },
			Phase::Granted(grant) => Phase::Withdrawn {
				grant: Some(std::mem::take(grant)),
			},
			Phase::Withdrawn { .. } => return,
			// Already over, or no stream whose close would end it: nothing left to close.
			Phase::Queued { .. } | Phase::Requests | Phase::Ended(_) => {
				self.opening.retain(|opening| *opening != id);
				self.remove(id);
				return;
			}
		};
	}

	/// Move token `id` to `phase`, counting the grant it held out of the union and the one it
	/// now holds in.
	fn set(&mut self, id: u64, phase: Phase) {
		let Some(slot) = self.slots.get_mut(&id) else {
			return;
		};
		let before = std::mem::replace(&mut slot.phase, phase);
		let changed = self.granted.replace(before.grant(), slot.phase.grant());
		if changed {
			self.epoch += 1;
		}
	}

	/// Forget token `id`, counting any grant it held out of the union.
	fn remove(&mut self, id: u64) {
		if let Some(slot) = self.slots.remove(&id) {
			let changed = self.granted.replace(slot.phase.grant(), None);
			if changed {
				self.epoch += 1;
			}
		}
	}

	fn rescope(&mut self, limited: bool, changed: bool) {
		if self.limited != limited || (limited && changed) {
			self.limited = limited;
			self.epoch += 1;
			#[cfg(feature = "_relay")]
			if let Some(changes) = &self.changes {
				changes.notify();
			}
		}
	}

	/// The peer grants what we may do. Our limit names the opposite direction.
	fn parts(&self, direction: Direction) -> (Option<&tally::Counts>, Option<&tally::Counts>) {
		let (grant, limit) = match direction {
			Direction::Publish => (&self.granted.publish, &self.scoped.subscribe),
			Direction::Subscribe => (&self.granted.subscribe, &self.scoped.publish),
		};
		(self.replied.then_some(grant), self.limited.then_some(limit))
	}

	/// What `direction` allows right now.
	fn permit(&self, direction: Direction) -> Permit {
		let (granted, limit) = self.parts(direction);
		Permit {
			granted: granted.map(|c| c.members.prefixes()),
			limit: limit.map(|c| c.members.prefixes()),
		}
	}

	/// Whether `direction` allows `path` right now, without copying the prefixes.
	fn allows(&self, direction: Direction, path: &str) -> bool {
		let (granted, limit) = self.parts(direction);
		granted.is_none_or(|c| c.members.matches(path)) && limit.is_none_or(|c| c.members.matches(path))
	}
}

impl State {
	/// The session the handle backs now: the newest one still open.
	fn live(&self) -> Option<(u64, &Attached)> {
		self.links
			.iter()
			.rev()
			.find(|(_, link)| link.closed.is_none())
			.map(|(&id, link)| (id, link))
	}

	/// What session `id` holds the peer to: its link's grant, or else the handle's limit.
	fn limit(&self, id: u64) -> Option<&Grant> {
		let linked = self.links.get(&id).and_then(|link| link.linked.as_ref());
		linked.or(self.limit.as_ref())
	}

	/// Record a session's answer to token `id`: an acceptance settles [`Credential::answered`],
	/// and a refusal is the verdict that ends the token on every session.
	fn answer(&mut self, id: u64, answer: Result<Answer>) {
		match answer {
			Ok(answer) => {
				if let Some(token) = self.tokens.get_mut(&id) {
					token.answered.get_or_insert(Ok(answer));
					token.inband |= answer == Answer::Granted;
				}
				if answer == Answer::Requests {
					self.unsupported(id);
				}
				self.settle();
			}
			Err(err) => self.end_token(id, err),
		}
	}

	/// End token `id` for good, closing its stream on every session.
	fn end_token(&mut self, id: u64, err: Error) {
		let Some(token) = self.tokens.get_mut(&id) else {
			return;
		};
		if token.ended.is_some() {
			return;
		}
		token.answered.get_or_insert(Err(err.clone()));
		token.ended = Some(err.clone());
		for link in self.links.values_mut() {
			link.end(id, &err);
		}
		if self.closed.is_none() && self.configured(id) {
			match err {
				Error::Stream(crate::StreamError::NotSupported) => self.unsupported(id),
				err => tracing::warn!(%err, "a configured token was refused"),
			}
		}
		self.settle();
	}

	/// Register a token and offer it to every open session.
	fn present(&mut self, token: Bytes) -> u64 {
		let id = self.next_id;
		self.next_id += 1;
		self.tokens.insert(
			id,
			Entry {
				value: token.clone(),
				answered: None,
				ended: None,
				inband: false,
			},
		);
		let answers: Vec<_> = self
			.links
			.values_mut()
			.filter_map(|link| link.offer(id, &token))
			.collect();
		for answer in answers {
			self.answer(id, answer.map(|()| Answer::Requests));
		}
		id
	}

	/// Stop presenting token `id` on every session.
	fn withdraw(&mut self, id: u64) {
		self.tokens.remove(&id);
		for link in self.links.values_mut() {
			link.withdraw(id);
		}
	}

	/// End the handle, returning the application's queue for the caller to close once the
	/// lock is released, since refusing its tokens takes the lock again.
	fn abort(&mut self, err: Error) -> Option<Pending> {
		if self.closed.is_some() {
			return None;
		}
		self.record();
		self.closed = Some(err.clone());
		let ids: Vec<u64> = self.tokens.keys().copied().collect();
		for id in ids {
			self.end_token(id, err.clone());
		}
		match &self.acceptor {
			Acceptor::App(queue) => Some(queue.clone()),
			_ => None,
		}
	}
}

/// A route consumer's last observed members. Unrestricted is the root member.
#[cfg(feature = "async")]
pub(crate) struct View {
	epoch: u64,
	grant_epoch: Option<u64>,
	limit_epoch: Option<u64>,
	pub(crate) granted: Members,
	pub(crate) limit: Members,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl From<&Permit> for View {
	fn from(permit: &Permit) -> Self {
		Self {
			epoch: 0,
			grant_epoch: None,
			limit_epoch: None,
			granted: permit.granted.clone().unwrap_or_else(Prefixes::all).into(),
			limit: permit.limit.clone().unwrap_or_else(Prefixes::all).into(),
		}
	}
}

#[cfg(feature = "async")]
pub(crate) struct Changes {
	pub(crate) granted: Delta,
	pub(crate) limit: Delta,
}

/// What one direction of a session allows: the grant the peer gave this side (the
/// union of its tokens) and the limit this side set on the peer, each `None`
/// while unrestricted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Permit {
	granted: Option<Prefixes>,
	limit: Option<Prefixes>,
}

impl Permit {
	/// A permit limiting the peer to `limit`, with no grant of its own.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn limited(limit: Prefixes) -> Self {
		Self {
			granted: None,
			limit: Some(limit),
		}
	}

	/// A permit the peer granted `granted`, with no limit of our own.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn granting(granted: Prefixes) -> Self {
		Self {
			granted: Some(granted),
			limit: None,
		}
	}

	/// Whether both allow `path`, and so every path beneath it.
	pub(crate) fn matches(&self, path: &str) -> bool {
		self.granted(path) && self.within_limit(path)
	}

	/// The paths `scope` holds that both allow too.
	#[cfg(test)]
	pub(crate) fn within(&self, scope: Prefixes) -> Prefixes {
		[&self.granted, &self.limit]
			.into_iter()
			.flatten()
			.fold(scope, |scope, prefixes| scope.intersect(prefixes))
	}

	/// The paths `scope` holds that the limit allows too: what the peer may offer us there.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn limiting(&self, scope: Prefixes) -> Prefixes {
		match &self.limit {
			Some(limit) => scope.intersect(limit),
			None => scope,
		}
	}

	/// Whether the peer's grant alone allows `path`.
	pub(crate) fn granted(&self, path: &str) -> bool {
		self.granted.as_ref().is_none_or(|granted| granted.matches(path))
	}

	/// Whether the limit alone allows `path`: for what the peer offers us, which our
	/// own grant does not decide.
	pub(crate) fn within_limit(&self, path: &str) -> bool {
		self.limit.as_ref().is_none_or(|limit| limit.matches(path))
	}

	/// Whether this allows everything `other` does.
	pub(crate) fn covers(&self, other: &Self) -> bool {
		let covers = |this: &Option<Prefixes>, other: &Option<Prefixes>| match (this, other) {
			(None, _) => true,
			(Some(_), None) => false,
			(Some(this), Some(other)) => this.covers(other),
		};
		covers(&self.granted, &other.granted) && covers(&self.limit, &other.limit)
	}
}

/// The tokens this side presents and the grant they earn, across every session built on it.
///
/// A session made without one creates its own, returned by `Session::auth`, which ends
/// with that session. Pass one to `Client::with_auth` instead and it outlives its
/// sessions: each presents every token the handle holds, so a [`Credential`] it issued keeps
/// riding a route's announcements across a reconnect. It backs one active session at a
/// time, plus the ones draining after a GOAWAY.
///
/// Cheap to clone; every clone shares the same tokens.
#[derive(Clone, Default)]
pub struct Handle {
	state: kio::Shared<State>,
}

impl Handle {
	/// A handle backing no session yet, for `Client::with_auth`.
	pub fn new() -> Self {
		Self::default()
	}

	/// The union of every grant this side holds on the live session: `None` until its peer
	/// first answers a token (with a grant or a refusal), while no session is live, and
	/// forever on a version without AUTH.
	pub fn grant(&self) -> Watch {
		Watch::new(self.state.clone(), Selector::Union)
	}

	/// Present another token on every session of this handle, returning it at once.
	///
	/// The grant joins the union while any clone of the returned [`Credential`] lives;
	/// dropping the last withdraws it, answered or not. With no session live it waits for the
	/// next one. [`Credential::answered`] resolves on the first verdict. A refusal that may
	/// pass, such as an unreachable auth server, is presented again after a backoff, and so is
	/// a token whose stream the peer drops without a verdict.
	///
	/// # Errors
	///
	/// The handle's end, or [`Error::GoingAway`] when its one session is draining.
	pub fn add(&self, token: impl Into<Bytes>) -> Result<Credential> {
		let token = token.into();
		let mut guard = self.state.lock();
		let state = &mut *guard;
		if let Some(err) = &state.closed {
			return Err(err.clone());
		}
		// A draining session takes no new tokens, and a handle of its own has no successor.
		if state.bound && !state.links.values().any(|link| link.active()) {
			return Err(Error::GoingAway);
		}
		let id = state.present(token);
		Ok(Credential {
			presented: std::sync::Arc::new(Presented {
				state: self.state.clone(),
				id,
				link: None,
			}),
		})
	}

	/// Answer every token the peer presents, instead of the default acceptor; see
	/// [`Handshake::requests`](crate::server::Handshake::requests).
	///
	/// Called before the session's driver first polls, since that decides who answers.
	/// A later call hands the queue to the new [`Requests`], ending the earlier one.
	pub(crate) fn requests(&self) -> Requests {
		let queue = Pending::default();
		let (earlier, closed) = {
			let mut state = self.state.lock();
			debug_assert!(
				!matches!(state.acceptor, Acceptor::Default),
				"the driver already answers the peer's tokens"
			);
			let earlier = std::mem::replace(&mut state.acceptor, Acceptor::App(queue.clone()));
			(earlier, state.closed.is_some())
		};
		// Closed once the lock is released, since refusing its tokens takes the lock again.
		if let Acceptor::App(earlier) = earlier {
			earlier.close();
		}
		if closed {
			queue.close();
		}
		Requests { queue }
	}

	/// Authorize the peer's connection credential for `grant` on every session of this
	/// handle, in the session's own paths. A session over a Kixel link is held to
	/// what its link grants instead. Calling it again re-authorizes, narrower or
	/// wider, replacing the last grant. The session's origin handles still bound it, so it
	/// never grants more than they allow.
	///
	/// The session's scope for the peer is this grant and every grant issued to one of its
	/// session tokens through `server::Handshake::requests`: an AUTH token, or a token a
	/// moq-transport SUBSCRIBE, FETCH, TRACK_STATUS, or SUBSCRIBE_NAMESPACE carried. A session
	/// never authorized is bound only by its origin handles. A PUBLISH_NAMESPACE or PUBLISH
	/// carrying a route's token is decided by that token instead, inside the scope or not.
	///
	/// A narrower scope ends what falls outside at once, with `Error::Stream(StreamError::Unauthorized)`
	/// where it has a reader: announcements to the peer retract, its new requests are
	/// refused, its subscriptions reset, and the broadcasts it published abort. A wider
	/// one brings back what the old scope held back: announcements to the peer are made
	/// again, and so are the peer's announcements it withheld from the origin, and new
	/// requests are accepted. The rest of the session carries on. It works on every
	/// version, since the session enforces it without the peer's help.
	///
	/// When the session answers the peer's connection credential itself, the peer is
	/// told the grant, within what the origin handles allow, `expires` included. An
	/// application answering tokens through `server::Handshake::requests` updates its own
	/// [`Issued`] grants.
	pub fn authorize(&self, grant: &Grant) {
		let mut guard = self.state.lock();
		let state = &mut *guard;
		if state.limit.as_ref() == Some(grant) {
			return;
		}
		let before = state.limit.replace(grant.clone());
		for link in state.links.values_mut().filter(|link| link.linked.is_none()) {
			link.epoch += 1;
			let changed = link.scoped.replace(before.as_ref(), Some(grant));
			link.rescope(true, changed);
		}
	}

	/// End the handle with `err`: every token ends, its sessions stop presenting them, and
	/// the peer's queued tokens are refused. A handle a session created for itself ends
	/// with that session.
	pub fn abort(&self, err: Error) {
		let queue = self.state.lock().abort(err);
		if let Some(queue) = queue {
			queue.close();
		}
	}

	/// Decide who answers the peer's tokens: the app if it took the requests,
	/// otherwise the session itself (`None`). Idempotent.
	fn acceptor(&self) -> Option<Pending> {
		let mut state = self.state.lock();
		match &state.acceptor {
			Acceptor::App(queue) => Some(queue.clone()),
			Acceptor::Default => None,
			Acceptor::Undecided => {
				state.acceptor = Acceptor::Default;
				None
			}
		}
	}
}

/// One session's side of a [`Handle`]: the tokens its driver presents, the peer's tokens
/// it answers, and the grants it enforces.
///
/// Cheap to clone; the session leaves its handle when the last clone drops.
#[derive(Clone)]
pub(crate) struct Link {
	attached: std::sync::Arc<Detach>,
}

/// Removes a session from its handle once nothing holds its [`Link`].
struct Detach {
	bindings: crate::origin::Bindings,
	handle: Handle,
	id: u64,
	/// Route tokens, indexed only while at least one naming request holds them. Kept out of
	/// the handle's state, whose every lock wakes everything waiting on the session's permits.
	request_tokens: std::sync::Mutex<BTreeMap<Bytes, std::sync::Weak<RequestLifetime>>>,
	/// The session tokens moq-transport requests carried, held past their requests while their
	/// verdict or grant stands, since that grant joins the scope.
	session_tokens: std::sync::Mutex<SessionTokens>,
}

/// The session tokens a moq-transport peer's requests carried, by value.
#[derive(Default)]
struct SessionTokens {
	issues: BTreeMap<Bytes, SessionToken>,
	/// How many survived the last prune: pruning again only once the index doubles keeps a
	/// new token amortized O(1).
	survivors: usize,
	/// The token verifying for requests the scope already covered, which went on without it.
	/// A newer token replaces it, withdrawing it unless a waiting request still names it.
	background: Option<RequestVerdict>,
	/// The one background check the acceptor may be working on, charged until it answers or
	/// lets go, so a peer rotating tokens never queues work at the acceptor.
	slot: std::sync::Weak<BackgroundSlot>,
	/// The newest token waiting for [`slot`](Self::slot) to free, with its place in the scope
	/// taken as it arrived, so a token presented after it still replaces it.
	waiting: Option<(Bytes, Scoped)>,
}

/// The [`Hold`] a background check keeps until the acceptor answers or lets go of it, which
/// starts the token waiting behind it.
struct BackgroundSlot {
	attached: std::sync::Weak<Detach>,
}

impl Drop for BackgroundSlot {
	fn drop(&mut self) {
		let Some(attached) = self.attached.upgrade() else {
			return;
		};
		let link = Link { attached };
		let waiting = link.attached.session_tokens.lock().unwrap().waiting.take();
		if let Some((token, scoped)) = waiting
			&& let Some(queue) = link.acceptor()
		{
			link.background(&queue, token, Some(scoped));
		}
	}
}

/// One session token a moq-transport peer's requests carried.
struct SessionToken {
	issue: kio::Shared<Issue>,
	/// The requests naming it until the acceptor answers, which withdraw it if they all end
	/// first; once answered, its verdict outlives them.
	lifetime: std::sync::Weak<RequestLifetime>,
}

impl SessionToken {
	/// The verdict a request naming the token shares, or `None` when it must verify again:
	/// the acceptor finished with it, or every request naming it ended before its answer.
	///
	/// A token a newer one replaced is shared as it stands, its grant outside the scope, so a
	/// request still carrying it, sent before the rotation, never brings it back.
	fn shared(&self) -> Option<(kio::Shared<Issue>, Option<std::sync::Arc<RequestLifetime>>)> {
		let issue = self.issue.read();
		let replaced = issue.scoped.as_ref().is_some_and(Scoped::replaced);
		if !replaced && (issue.done || issue.peer.is_some()) {
			return None;
		}
		match self.lifetime.upgrade() {
			Some(lifetime) => Some((self.issue.clone(), Some(lifetime))),
			None if answered(&issue) => Some((self.issue.clone(), None)),
			// Its last request is ending, which withdraws it.
			None => None,
		}
	}

	/// Whether the index may forget it: the acceptor finished with it, the peer withdrew it, or
	/// a newer token replaced it.
	fn stale(&self) -> bool {
		let issue = self.issue.read();
		issue.done || issue.peer.is_some() || issue.scoped.as_ref().is_some_and(Scoped::replaced)
	}
}

impl Drop for Detach {
	fn drop(&mut self) {
		let queue = {
			let mut state = self.handle.state.lock();
			// The link's credential may hold the answer a token set still waits on.
			state.record();
			state.links.remove(&self.id);
			// Dropped without closing, such as a driver dropped mid-session.
			match state.bound {
				true => state.abort(Error::Stream(crate::StreamError::Cancel)),
				false => None,
			}
		};
		if let Some(queue) = queue {
			queue.close();
		}
	}
}

impl Link {
	/// A session that speaks AUTH (`supported`) or never will, on a handle of its own.
	pub(crate) fn new(supported: bool) -> Self {
		Self::bound(supported, false)
	}

	/// A moq-transport session: it speaks no AUTH, but a request can carry a token itself,
	/// so a token needs no AUTH to be presented.
	pub(crate) fn ietf() -> Self {
		Self::bound(false, true)
	}

	fn bound(supported: bool, requests: bool) -> Self {
		let handle = Handle {
			state: kio::Shared::new(State {
				bound: true,
				..Default::default()
			}),
		};
		Self::attach(&handle, supported, requests).expect("a fresh handle backs no session")
	}

	/// Build a session on `handle`, the moq-transport flavor when `requests`.
	///
	/// # Errors
	///
	/// [`Error::Duplicate`] while the handle backs another active session, or the
	/// handle's end.
	pub(crate) fn attach(handle: &Handle, supported: bool, requests: bool) -> Result<Self> {
		let mut guard = handle.state.lock();
		let state = &mut *guard;
		if let Some(err) = &state.closed {
			return Err(err.clone());
		}
		if state.links.values().any(|link| link.active()) {
			return Err(Error::Duplicate);
		}
		let id = state.next_link;
		state.next_link += 1;
		let mut link = Attached::new(supported, requests, state.limit.as_ref());
		let answers: Vec<_> = state
			.tokens
			.iter()
			.filter(|(_, token)| token.ended.is_none())
			.filter_map(|(token_id, token)| Some((*token_id, link.offer(*token_id, &token.value)?)))
			.collect();
		state.links.insert(id, link);
		for (token_id, answer) in answers {
			state.answer(token_id, answer.map(|()| Answer::Requests));
		}
		Ok(Self {
			attached: std::sync::Arc::new(Detach {
				bindings: Default::default(),
				handle: handle.clone(),
				id,
				request_tokens: Default::default(),
				session_tokens: Default::default(),
			}),
		})
	}

	pub(crate) fn bindings(&self) -> &crate::origin::Bindings {
		&self.attached.bindings
	}

	/// The handle this session is built on.
	pub(crate) fn handle(&self) -> &Handle {
		&self.attached.handle
	}

	fn state(&self) -> &kio::Shared<State> {
		&self.attached.handle.state
	}

	/// Hold the peer to what the link this session runs over grants it, whatever the handle
	/// authorizes. Its other sessions run over links of their own, or none.
	pub(crate) fn authorize(&self, grant: &Grant) {
		self.with_state(|state, id| {
			let link = attached(&mut state.links, id);
			let linked = link.linked.replace(grant.clone());
			let before = linked.as_ref().or(state.limit.as_ref());
			if before == Some(grant) {
				return;
			}
			link.epoch += 1;
			let changed = link.scoped.replace(before, Some(grant));
			link.rescope(true, changed);
		});
	}

	pub(crate) fn id(&self) -> u64 {
		self.attached.id
	}

	#[cfg(feature = "_relay")]
	pub(crate) fn observe(&self, changes: crate::stats::Changes) {
		self.with(|link| link.changes = Some(changes));
	}

	#[cfg(feature = "_relay")]
	pub(crate) fn scope(&self) -> Option<Grant> {
		self.read(|link, _| link.limited.then(|| link.scoped.union()))
	}

	/// Run `f` on this session's side of the handle.
	fn with<R>(&self, f: impl FnOnce(&mut Attached) -> R) -> R {
		self.with_state(|state, id| f(attached(&mut state.links, id)))
	}

	/// Run `f` on the handle's state, with this session's id.
	fn with_state<R>(&self, f: impl FnOnce(&mut State, u64) -> R) -> R {
		f(&mut self.state().lock(), self.id())
	}

	/// Read this session's side of the handle, and the handle's state.
	fn read<R>(&self, f: impl FnOnce(&Attached, &State) -> R) -> R {
		let state = self.state().read();
		let link = state
			.links
			.get(&self.id())
			.expect("a link outlives its session's state");
		f(link, &state)
	}

	/// Retire the session to draining once `goaway` is sent or received, freeing the
	/// handle for a replacement.
	pub(crate) fn drain_with(&self, goaway: std::sync::Arc<crate::goaway::Handle>) {
		self.with(|link| link.goaway = Some(goaway));
	}

	/// Whether the session still takes new work: open, with no GOAWAY sent or received.
	pub(crate) fn active(&self) -> bool {
		self.read(|link, _| link.active())
	}

	/// Queue signed extras before the driver can send a request. They never enter State::tokens.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn signed(&self, extras: &[Token]) {
		self.with_state(|state, id| {
			let link = attached(&mut state.links, id);
			for token in extras {
				let id = state.next_id;
				state.next_id += 1;
				let value = Bytes::copy_from_slice(token.as_str().as_bytes());
				if link.offer(id, &value).is_some() {
					// A signed extra never rides a request, even on moq-transport.
					link.slots.get_mut(&id).expect("offered").verdict =
						Some(Err(Error::Stream(crate::StreamError::NotSupported)));
				}
				link.extras.insert(value, id);
			}
		});
	}

	/// Present a token: the session's own credential at setup, presented on this session
	/// alone, or else one of the handle's, presented on every session.
	pub(crate) fn present(&self, token: Bytes, setup: bool) -> Result<Credential> {
		if !setup {
			return self.handle().add(token);
		}
		let id = self.with_state(|state, link| {
			let id = state.next_id;
			let link = attached(&mut state.links, link);
			if !link.supported && !link.requests {
				return Err(Error::Stream(crate::StreamError::NotSupported));
			}
			if let Some(err) = &link.closed {
				return Err(err.clone());
			}
			// Without AUTH only a request presents it, so nothing will answer.
			let phase = match link.supported {
				true => {
					link.opening.push_back(id);
					Phase::Queued { backoff: None }
				}
				false => Phase::Requests,
			};
			link.slots.insert(
				id,
				Slot {
					token,
					setup: true,
					// Only requests carry it, so the SETUP that carried it accepted it.
					verdict: matches!(phase, Phase::Requests).then_some(Ok(())),
					phase,
				},
			);
			state.next_id += 1;
			Ok(id)
		})?;
		Ok(Credential {
			presented: std::sync::Arc::new(Presented {
				state: self.state().clone(),
				id,
				link: Some(self.id()),
			}),
		})
	}

	/// The token a request carries for `auth`, or `None` when the request goes out unnamed
	/// under the session's scope: `auth` came from another handle, it ended here, or
	/// requests carry no token on this version.
	pub(crate) fn token(&self, auth: &Credential) -> Option<Bytes> {
		if !auth.presented.state.is_clone(self.state()) {
			return None;
		}
		self.read(|link, _| {
			if !link.requests {
				return None;
			}
			let slot = link.slots.get(&auth.presented.id)?;
			slot.phase.ended().is_none().then(|| slot.token.clone())
		})
	}

	/// Carry `token` on this session's moq-transport requests as its session credential: the
	/// one its SETUP carried, or a `pinned` one its URL brought, which a token change leaves.
	/// Only an out-of-band token is carried, the only kind a peer verifies.
	pub(crate) fn carry(&self, token: Option<crate::setup::Token>, pinned: bool) {
		let token = token.filter(|token| token.kind == crate::setup::Token::OUT_OF_BAND && !token.value.is_empty());
		self.with(|link| {
			if !link.requests {
				return;
			}
			link.carried.token = token;
			link.carried.pinned = pinned;
			link.carried.revision += 1;
		});
	}

	/// The session credential a request carries, recording its revision in `seen`, or `None`
	/// on a version where requests carry no token or with no credential to carry.
	pub(crate) fn carried(&self, seen: &mut u64) -> Option<crate::setup::Token> {
		self.read(|link, _| {
			*seen = link.carried.revision;
			link.carried.token.clone()
		})
	}

	/// The session credential once it changed since `seen`, advancing `seen`: `Some` for the
	/// one live requests renew with, `None` when there is none left to carry.
	pub(crate) fn poll_carried(&self, seen: &mut u64, waiter: &kio::Waiter) -> Poll<Option<crate::setup::Token>> {
		let id = self.id();
		let state = ready_or!(self.state().poll(waiter, |state| {
			match state.links.get(&id) {
				Some(link) if link.carried.revision == *seen => Poll::Pending,
				_ => Poll::Ready(()),
			}
		}));
		let Some(link) = state.links.get(&id) else {
			return Poll::Pending;
		};
		*seen = link.carried.revision;
		Poll::Ready(link.carried.token.clone())
	}

	/// Verify a route token once per session while any naming request remains open.
	pub(crate) fn verify_request(&self, token: crate::setup::Token, hold: Option<Hold>) -> RequestVerdict {
		let unsupported = || RequestVerdict {
			issue: None,
			_lifetime: None,
			seen: Default::default(),
		};
		if token.kind != crate::setup::Token::OUT_OF_BAND || token.value.is_empty() {
			return unsupported();
		}
		let Some(queue) = self.acceptor() else {
			return unsupported();
		};
		let token = Bytes::from(token.value);
		// A lifetime this upgrades is dropped only once the index is unlocked, since the last
		// one out removes its entry.
		let mut stale = None;
		let (lifetime, fresh) = {
			let mut tokens = self.attached.request_tokens.lock().unwrap();
			match tokens.get(&token).and_then(std::sync::Weak::upgrade) {
				// A verdict the acceptor already finished with is not shared: the token verifies
				// again.
				Some(lifetime) if !lifetime.issue.read().done => (lifetime, false),
				existing => {
					stale = existing;
					let lifetime = std::sync::Arc::new(RequestLifetime {
						issue: kio::Shared::new(Issue {
							hold,
							..Default::default()
						}),
						route: Some((self.clone(), token.clone())),
					});
					tokens.insert(token.clone(), std::sync::Arc::downgrade(&lifetime));
					(lifetime, true)
				}
			}
		};
		drop(stale);
		if fresh {
			queue.push(Request::new(token, lifetime.issue.clone()));
		}
		RequestVerdict {
			issue: Some(lifetime.issue.clone()),
			_lifetime: Some(lifetime),
			seen: Default::default(),
		}
	}

	/// Verify a session token a moq-transport request carried, once per session while its
	/// verdict or grant stands. Its grant joins the scope like an AUTH token's and, once the
	/// acceptor answered, outlives the request, so a later request under it, tokenless or not,
	/// is admitted by the scope, and a newer token renews every request at once. `hold` is the
	/// request's slot, kept until the acceptor answers; every request naming it ending before
	/// the acceptor answered withdraws it, as a route token is.
	pub(crate) fn verify_session(&self, token: crate::setup::Token, hold: Option<Hold>) -> RequestVerdict {
		let unsupported = || RequestVerdict {
			issue: None,
			_lifetime: None,
			seen: Default::default(),
		};
		if token.kind != crate::setup::Token::OUT_OF_BAND || token.value.is_empty() {
			return unsupported();
		}
		let Some(queue) = self.acceptor() else {
			return unsupported();
		};
		let token = Bytes::from(token.value);
		let (issue, lifetime, fresh) = {
			let mut tokens = self.attached.session_tokens.lock().unwrap();
			match tokens.issues.get(&token).and_then(SessionToken::shared) {
				Some((issue, lifetime)) => (issue, lifetime, false),
				None => {
					let (issue, lifetime) = self.index_session_token(&mut tokens, &token, hold, None);
					(issue, Some(lifetime), true)
				}
			}
		};
		if fresh {
			queue.push(Request::new(token, issue.clone()));
		}
		RequestVerdict {
			issue: Some(issue),
			_lifetime: lifetime,
			seen: Default::default(),
		}
	}

	/// Index a session token not yet verifying, held by `hold` until the acceptor answers, at
	/// the place in the scope `scoped` reserved, or else after every token presented so far.
	fn index_session_token(
		&self,
		tokens: &mut SessionTokens,
		token: &Bytes,
		hold: Option<Hold>,
		scoped: Option<Scoped>,
	) -> (kio::Shared<Issue>, std::sync::Arc<RequestLifetime>) {
		if tokens.issues.len() >= 2 * tokens.survivors.max(1) {
			tokens.issues.retain(|_, token| !token.stale());
			tokens.survivors = tokens.issues.len();
		}
		let issue = kio::Shared::new(Issue {
			hold,
			scoped: Some(scoped.unwrap_or_else(|| Scoped::new(self, true))),
			..Default::default()
		});
		let lifetime = std::sync::Arc::new(RequestLifetime {
			issue: issue.clone(),
			route: None,
		});
		let entry = SessionToken {
			issue: issue.clone(),
			lifetime: std::sync::Arc::downgrade(&lifetime),
		};
		tokens.issues.insert(token.clone(), entry);
		(issue, lifetime)
	}

	/// Verify a session token a request carried that goes on without it: one the scope
	/// already covers, a renewal of a live request, or a discovery request, which the scope
	/// filters rather than refuses. A grant joins the scope for every request; a refusal ends
	/// nothing, so a token only ever adds to what tokenless requests get. Nothing verifies
	/// where tokens decide nothing ([`token_decides`](Self::token_decides)).
	///
	/// One check runs at a time, charged until the acceptor answers or lets go of it even once
	/// withdrawn. A newer token withdraws it and waits behind it, replacing any older one
	/// waiting, so a peer rotating tokens never queues work at the acceptor.
	pub(crate) fn verify_background(&self, token: crate::setup::Token) {
		if !self.token_decides(Direction::Publish)
			|| token.kind != crate::setup::Token::OUT_OF_BAND
			|| token.value.is_empty()
		{
			return;
		}
		let Some(queue) = self.acceptor() else {
			return;
		};
		self.background(&queue, Bytes::from(token.value), None);
	}

	/// [`verify_background`](Self::verify_background) for `token`, at the place in the scope
	/// `reserved` holds when it waited for the slot.
	fn background(&self, queue: &Pending, token: Bytes, reserved: Option<Scoped>) {
		let (fresh, replaced) = {
			let mut tokens = self.attached.session_tokens.lock().unwrap();
			match tokens.issues.get(&token).and_then(SessionToken::shared) {
				// An answered token (a late request carrying an older one) needs nothing: its
				// grant outlives its lifetime, and replacing the background would withdraw a
				// newer one still verifying.
				Some((issue, _)) if answered(&issue.read()) => return,
				// Verifying already, for a request or here: it outlives that request.
				Some((issue, lifetime)) => {
					let verdict = RequestVerdict {
						issue: Some(issue),
						_lifetime: lifetime,
						seen: Default::default(),
					};
					(None, tokens.background.replace(verdict))
				}
				// Counted, not upgraded: a temporary owner could be the slot's last, and its drop
				// takes this lock.
				None if tokens.slot.strong_count() > 0 => {
					let scoped = reserved.unwrap_or_else(|| Scoped::new(self, true));
					tokens.waiting = Some((token, scoped));
					(None, tokens.background.take())
				}
				None => {
					let slot = std::sync::Arc::new(BackgroundSlot {
						attached: std::sync::Arc::downgrade(&self.attached),
					});
					tokens.slot = std::sync::Arc::downgrade(&slot);
					let (issue, lifetime) = self.index_session_token(&mut tokens, &token, Some(slot), reserved);
					let verdict = RequestVerdict {
						issue: Some(issue.clone()),
						_lifetime: Some(lifetime),
						seen: Default::default(),
					};
					(Some(Request::new(token, issue)), tokens.background.replace(verdict))
				}
			}
		};
		// Outside the index's lock: the last lifetime out locks its issue, and a check it
		// withdraws before the acceptor took it frees the slot for the one waiting.
		drop(replaced);
		if let Some(request) = fresh {
			queue.push(request);
		}
	}

	/// Decide who answers the peer's tokens: the app if it took the requests,
	/// otherwise the session itself (`None`). Idempotent.
	pub(crate) fn acceptor(&self) -> Option<Pending> {
		self.handle().acceptor()
	}

	/// The next token to open a stream for, or `Ready(None)` once the session ends.
	pub(crate) fn poll_opening(&self, waiter: &kio::Waiter) -> Poll<Option<(u64, Bytes)>> {
		let id = self.id();
		loop {
			let mut guard = ready_or!(self.state().poll(waiter, |state| {
				match state.links.get(&id) {
					Some(link) if link.opening.is_empty() && link.closed.is_none() => Poll::Pending,
					_ => Poll::Ready(()),
				}
			}));
			// A mutable borrow publishes a change. A closed link stays closed on every poll.
			if guard.links.get(&id).is_none_or(|link| link.closed.is_some()) {
				return Poll::Ready(None);
			}
			let link = guard.links.get_mut(&id).expect("checked under the same lock");
			let token = link.opening.pop_front().expect("checked non-empty");
			// Withdrawn or ended before its stream opened: nothing to present.
			if let Some(slot) = link.slots.get_mut(&token)
				&& let Phase::Queued { backoff } = slot.phase
			{
				slot.phase = Phase::Pending { backoff };
				return Poll::Ready(Some((token, slot.token.clone())));
			}
		}
	}

	/// Whether the token's stream should close: its handle dropped, or it ended, here or
	/// for good on another session.
	pub(crate) fn poll_withdrawn(&self, id: u64, waiter: &kio::Waiter) -> Poll<()> {
		let link = self.id();
		let _ = ready_or!(self.state().poll(waiter, |state| {
			match state.links.get(&link).and_then(|link| link.slots.get(&id)) {
				Some(slot) if slot.phase.live() => Poll::Pending,
				_ => Poll::Ready(()),
			}
		}));
		Poll::Ready(())
	}

	/// Record an AUTH_OK on the token's open stream.
	pub(crate) fn granted(&self, id: u64, grant: Grant) {
		// One parseable line per AUTH_OK, so the grant the peer actually sent is observable
		// without an API; the interop harness checks it against the token it minted.
		let list = |prefixes: &Prefixes| format!("{:?}", prefixes.iter().map(|p| p.to_string()).collect::<Vec<_>>());
		tracing::debug!(
			publish = %list(&grant.publish),
			subscribe = %list(&grant.subscribe),
			"auth granted"
		);
		self.with_state(|state, link| {
			let link = attached(&mut state.links, link);
			let Some(slot) = link.slots.get_mut(&id) else {
				return;
			};
			// Only an open stream carries a reply, and a withdrawn token's grant no longer widens.
			if !matches!(slot.phase, Phase::Pending { .. } | Phase::Granted(_)) {
				return;
			}
			// The answer to the connection's own credential accepts the session.
			if slot.setup && link.acceptance == Acceptance::Awaiting {
				link.acceptance = Acceptance::Accepted;
			}
			slot.verdict = Some(Ok(()));
			if !link.replied {
				link.replied = true;
				link.epoch += 1;
			}
			link.set(id, Phase::Granted(grant));
			state.answer(id, Ok(Answer::Granted));
			// Latch a set this grant completed, before a later revocation can replace its answer.
			state.record();
		});
	}

	/// The peer closed the token's stream cleanly. After a grant, that ends the grant: the
	/// driver's [`retry`](Self::retry) and [`ended`](Self::ended) then read it as the
	/// peer's verdict, where a reset of the same stream leaves the token undecided.
	pub(crate) fn finished(&self, id: u64) {
		self.with(|link| {
			if let Some(slot) = link.slots.get(&id)
				&& let Phase::Granted(_) = slot.phase
			{
				link.set(id, Phase::Finished);
			}
		});
	}

	/// Open the token's stream as the driver does, if it is still queued.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn open(&self, id: u64) {
		self.with(|link| {
			if let Some(slot) = link.slots.get_mut(&id)
				&& let Phase::Queued { backoff } = slot.phase
			{
				link.opening.retain(|opening| *opening != id);
				slot.phase = Phase::Pending { backoff };
			}
		});
	}

	/// Record an AUTH_OK for the token as the driver does: on its stream, opened first if it
	/// is still queued.
	#[cfg(test)]
	pub(crate) fn grant(&self, id: u64, grant: Grant) {
		self.open(id);
		self.granted(id, grant);
	}

	/// Record an AUTH_ERROR for the token: a reply that grants nothing, so a refused
	/// setup token leaves an empty union rather than an unknown (unrestricted) one.
	/// `undecided` is what its code says (see `lite::AuthError::undecided`): the acceptor
	/// failed to decide, so the token is presented again rather than ended.
	/// The driver then calls [`retry`](Self::retry), as on every end of the token's stream.
	pub(crate) fn refused(&self, id: u64, undecided: bool) {
		self.with(|link| {
			let Some(slot) = link.slots.get(&id) else {
				return;
			};
			let phase = match slot.phase {
				Phase::Pending { backoff } | Phase::Refused { backoff, .. } => Phase::Refused { backoff, undecided },
				// A refusal after a grant revokes it.
				Phase::Granted(_) => Phase::Refused {
					backoff: None,
					undecided,
				},
				_ => return,
			};
			if !link.replied {
				link.replied = true;
				link.epoch += 1;
			}
			link.set(id, phase);
		});
	}

	/// The delay before presenting a token again once its stream ended with `err`, or `None`
	/// when the driver should end it instead.
	///
	/// A token still wanted on an active session is presented again when the peer's refusal
	/// left it undecided, or, on a shared handle, when its stream was lost without a
	/// verdict, so the session never runs on without it. A session's own handle ends a lost
	/// token instead, which tells the application. Both back off from [`RETRY_INITIAL`],
	/// doubling until a grant resets it.
	pub(crate) fn retry(&self, id: u64, err: &Error) -> Option<Duration> {
		self.with_state(|state, link| {
			let bound = state.bound;
			let link = attached(&mut state.links, link);
			if !link.active() {
				return None;
			}
			let slot = link.slots.get_mut(&id)?;
			// Only an open stream is presented again; a grant resets the backoff.
			let backoff = match slot.phase {
				Phase::Pending { backoff } | Phase::Refused { backoff, .. } => backoff,
				Phase::Granted(_) => None,
				_ => return None,
			};
			// A protocol violation ends the session anyway.
			if verdict(&slot.phase, err) || matches!(err, Error::ProtocolViolation) {
				return None;
			}
			if bound && !matches!(slot.phase, Phase::Refused { .. }) {
				return None;
			}
			let delay = backoff.map_or(RETRY_INITIAL, |delay| (delay * 2).min(RETRY_MAX));
			// Unanswered again, as on its first presentation: a request or publication the
			// token might cover waits for the retry's verdict rather than being judged without it.
			link.set(id, Phase::Queued { backoff: Some(delay) });
			link.epoch += 1;
			Some(delay)
		})
	}

	/// The token to present again once a [`retry`](Self::retry) delay passes.
	///
	/// # Errors
	///
	/// [`Error::GoingAway`] once the session is draining, so a successor presents it instead
	/// and a handle of the session's own never reads it as the peer's clean close, or
	/// `Error::Stream(StreamError::Cancel)` when it is no longer wanted here.
	pub(crate) fn reopen(&self, id: u64) -> Result<Bytes> {
		self.with(|link| {
			if !link.active() {
				return Err(Error::GoingAway);
			}
			match link.slots.get_mut(&id) {
				Some(slot) if let Phase::Queued { backoff } = slot.phase => {
					slot.phase = Phase::Pending { backoff };
					Ok(slot.token.clone())
				}
				_ => Err(Error::Stream(crate::StreamError::Cancel)),
			}
		})
	}

	/// End the token on this session, once [`retry`](Self::retry) declined to present it
	/// again: refused or revoked by the peer, withdrawn by us, or its stream lost while the
	/// session drains. A token that was never answered records `err` as its answer. The
	/// peer's verdict ends one of the handle's tokens on every session; anything else
	/// leaves it for the next session to present, except on a handle of the session's own.
	pub(crate) fn ended(&self, id: u64, err: Error) {
		self.with_state(|state, link_id| {
			// Latch a set already complete, so this end never replaces its answer.
			state.record();
			// A draining session's verdict is stale while an active session still presents the
			// token: that session's own answer decides, even mid-retry with no grant right now.
			let superseded = !attached(&mut state.links, link_id).active()
				&& state.links.iter().any(|(other, link)| {
					*other != link_id && link.active() && link.slots.get(&id).is_some_and(|slot| slot.phase.live())
				});
			// A handle of the session's own has no next session to present it, so any end is final.
			let bound = state.bound;
			let link = attached(&mut state.links, link_id);
			let Some(slot) = link.slots.get_mut(&id) else {
				return;
			};
			let settled = !slot.setup
				&& !superseded
				&& link.closed.is_none()
				&& slot.phase.live()
				&& (bound || verdict(&slot.phase, &err));
			if slot.phase.live() && verdict(&slot.phase, &err) {
				slot.verdict = Some(Err(err.clone()));
			}
			match slot.phase {
				Phase::Ended(_) => {}
				// The handle is gone and the token is over: nothing will read the slot again.
				Phase::Withdrawn { .. } => link.remove(id),
				_ => link.set(id, Phase::Ended(err.clone())),
			}
			// Even with the union unchanged, a request carrying this token must drop it.
			link.epoch += 1;
			if settled {
				state.end_token(id, err);
			}
		});
	}

	/// Resolve once every token the session presented at setup has its first
	/// reply, so enforcement never waits on a token the app added later.
	pub(crate) fn poll_setup_answered(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_replied(|slot| slot.setup, waiter)
	}

	/// Resolve once every token the session presents has its first reply, so whatever they grant is
	/// known.
	pub(crate) fn poll_answered(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_replied(|_| true, waiter)
	}

	fn poll_replied(&self, among: impl Fn(&Slot) -> bool, waiter: &kio::Waiter) -> Poll<()> {
		let id = self.id();
		let _ = ready_or!(self.state().poll(waiter, |state| {
			let pending = state
				.links
				.get(&id)
				.is_some_and(|link| link.slots.values().any(|slot| among(slot) && !slot.phase.answered()));
			match pending {
				true => Poll::Pending,
				false => Poll::Ready(()),
			}
		}));
		Poll::Ready(())
	}

	/// Wait only when a token already presented might widen the grant for this path.
	fn poll_presented(&self, direction: Direction, path: &str, waiter: &kio::Waiter) -> Poll<()> {
		let id = self.id();
		let _ = ready_or!(self.state().poll(waiter, |state| {
			let Some(link) = state.links.get(&id) else {
				return Poll::Ready(());
			};
			let (granted, _) = link.parts(direction);
			if granted.is_some_and(|c| c.members.matches(path))
				|| !link
					.slots
					.values()
					.any(|slot| !slot.token.is_empty() && !slot.phase.answered() && slot.phase.live())
			{
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}));
		Poll::Ready(())
	}

	/// Read changes against this consumer's last observation, under the epoch lock.
	#[cfg(feature = "async")]
	pub(crate) fn poll_changes(&self, direction: Direction, view: &mut View, waiter: &kio::Waiter) -> Poll<Changes> {
		let state = ready_or!(self.poll_epoch(view.epoch, waiter));
		let link = &state.links[&self.id()];
		view.epoch = link.epoch;
		let (granted, limit) = link.parts(direction);
		let changes = |counts: Option<&tally::Counts>, seen: &mut Option<u64>, members: &Members| {
			counts.map_or_else(Delta::default, |c| c.since(seen, members))
		};
		Poll::Ready(Changes {
			granted: changes(granted, &mut view.grant_epoch, &view.granted),
			limit: changes(limit, &mut view.limit_epoch, &view.limit),
		})
	}

	/// What `direction` allows once it may have changed since `epoch` last saw it,
	/// advancing `epoch`.
	pub(crate) fn poll_permit(&self, direction: Direction, epoch: &mut u64, waiter: &kio::Waiter) -> Poll<Permit> {
		let state = ready_or!(self.poll_epoch(*epoch, waiter));
		let link = &state.links[&self.id()];
		*epoch = link.epoch;
		Poll::Ready(link.permit(direction))
	}

	/// Seed the reader and its cursors from the same version of the link.
	#[cfg(feature = "async")]
	pub(crate) fn view(&self, direction: Direction) -> View {
		self.read(|link, _| {
			let (granted, limit) = link.parts(direction);
			let members =
				|counts: Option<&tally::Counts>| counts.map_or_else(|| Prefixes::all().into(), |c| c.members.clone());
			View {
				epoch: link.epoch,
				grant_epoch: granted.map(|c| c.epoch),
				limit_epoch: limit.map(|c| c.epoch),
				granted: members(granted),
				limit: members(limit),
			}
		})
	}

	/// Whether the scope set for the peer leaves out no path in either direction, as when
	/// none was set and only the origin handles bound it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn admits_whole(&self) -> bool {
		[Direction::Publish, Direction::Subscribe]
			.into_iter()
			.all(|direction| self.within_limit(direction, ""))
	}

	/// The limit once it may have changed since `epoch` last saw it, advancing `epoch`.
	pub(crate) fn poll_limit(&self, epoch: &mut u64, waiter: &kio::Waiter) -> Poll<Option<Grant>> {
		let state = ready_or!(self.poll_epoch(*epoch, waiter));
		*epoch = state.links[&self.id()].epoch;
		Poll::Ready(state.limit(self.id()).cloned())
	}

	fn poll_epoch(&self, seen: u64, waiter: &kio::Waiter) -> Poll<kio::Mut<'_, State>> {
		let id = self.id();
		self.state().poll(waiter, |state| match state.links[&id].epoch != seen {
			true => Poll::Ready(()),
			false => Poll::Pending,
		})
	}

	/// Whether `direction` allows `path` right now: the union (allowing everything
	/// while it is `None`, before an answer or on a version without AUTH) and the
	/// limit both.
	pub(crate) fn allows(&self, direction: Direction, path: &str) -> bool {
		self.read(|link, _| link.allows(direction, path))
	}

	/// Whether a request token decides the request carrying it, rather than the session's
	/// scope: the application verifies every token, or the request is refused as unsupported
	/// without an acceptor, even where the scope already covers it. A token admitted unread
	/// would leave the peer believing it backs a request this side holds to its scope. A side
	/// that neither scopes the peer nor answers tokens has nothing to check one against, and
	/// admits as it would without it.
	pub(crate) fn token_decides(&self, direction: Direction) -> bool {
		self.read(|link, state| {
			let (_, scope) = link.parts(direction);
			scope.is_some() || matches!(state.acceptor, Acceptor::App(_))
		})
	}

	/// Whether the peer's grant alone allows `direction` at `path`, allowing everything
	/// while it is `None`: what bounds this side whatever authorized the request.
	pub(crate) fn within_grant(&self, direction: Direction, path: &str) -> bool {
		self.read(|link, _| {
			let (granted, _) = link.parts(direction);
			granted.is_none_or(|c| c.members.matches(path))
		})
	}

	/// Whether the scope alone allows `direction` at `path`: for a route the peer
	/// offers us, which our own grant does not decide.
	pub(crate) fn within_limit(&self, direction: Direction, path: &str) -> bool {
		self.read(|link, _| {
			let (_, scope) = link.parts(direction);
			scope.is_none_or(|c| c.members.matches(path))
		})
	}

	/// Why the session ended, once it has.
	fn closed(&self) -> Option<Error> {
		self.read(|link, _| link.closed.clone())
	}

	/// The peer accepts the connection credential only with an answer this client reads after
	/// the session is live, while the server can still refuse it: its SETUP on a version
	/// without AUTH, or the AUTH_OK to the connection's own credential on one with it.
	pub(crate) fn await_acceptance(&self) {
		self.with(|link| link.acceptance = Acceptance::Awaiting);
	}

	/// The version never answers the connection credential: the peer refuses it only by
	/// closing the session, however soon.
	pub(crate) fn silent(&self) {
		self.with(|link| link.acceptance = Acceptance::Silent);
	}

	/// Whether the version never answers the connection credential, so only uptime can
	/// suggest the peer took it.
	pub(crate) fn is_silent(&self) -> bool {
		self.read(|link, _| link.acceptance == Acceptance::Silent)
	}

	/// The peer's SETUP arrived, so it accepted the connection credential.
	pub(crate) fn accepted(&self) {
		self.with_state(|state, link| {
			let link = attached(&mut state.links, link);
			if link.acceptance == Acceptance::Awaiting {
				link.acceptance = Acceptance::Accepted;
			}
			// Latch a set this acceptance completed, before a later end can replace its answer.
			state.record();
		});
	}

	/// Ready once the peer said it accepts the connection credential, which a version without
	/// that answer never does. A close afterward leaves it accepted.
	pub(crate) fn poll_accepted(&self, waiter: &kio::Waiter) -> Poll<()> {
		let id = self.id();
		let _ = ready_or!(self.state().poll(waiter, |state| {
			match state.links.get(&id).map(|link| link.acceptance) {
				Some(Acceptance::Accepted) => Poll::Ready(()),
				_ => Poll::Pending,
			}
		}));
		Poll::Ready(())
	}

	/// End the session: fail every pending token here, leaving the handle's tokens for the
	/// next session. A handle the session created for itself ends with it.
	pub(crate) fn close(&self, err: Error) {
		let closing = self.with_state(|state, link| {
			if state.links[&link].closed.is_some() {
				return None;
			}
			// The session's credential may hold the answer a token set still waits on.
			state.record();
			let link = attached(&mut state.links, link);
			link.closed = Some(err.clone());
			link.opening.clear();
			for slot in link.slots.values_mut() {
				if !matches!(slot.phase, Phase::Ended(_)) {
					slot.phase = Phase::Ended(err.clone());
				}
			}
			Some(match state.bound {
				true => state.abort(err.clone()),
				false => None,
			})
		});
		let Some(queue) = closing else {
			return;
		};
		// Collected first: a lifetime dropped here removes its own entry.
		let lifetimes: Vec<_> = (self.attached.request_tokens.lock().unwrap().values())
			.filter_map(std::sync::Weak::upgrade)
			.collect();
		for lifetime in &lifetimes {
			lifetime.issue.lock().peer.get_or_insert(err.clone());
		}
		drop(lifetimes);
		let (sessions, background) = {
			let mut tokens = self.attached.session_tokens.lock().unwrap();
			tokens.waiting = None;
			(std::mem::take(&mut tokens.issues), tokens.background.take())
		};
		for token in sessions.values() {
			token.issue.lock().peer.get_or_insert(err.clone());
		}
		drop(background);
		// Refusing the queued tokens takes the lock again, to drop them from the scope.
		if let Some(queue) = queue {
			queue.close();
		}
	}
}

/// A session's side of the handle, which lives as long as any [`Link`] to it.
fn attached(links: &mut Map<u64, Attached>, id: u64) -> &mut Attached {
	links.get_mut(&id).expect("a link outlives its session's state")
}

/// One credential this side presented, returned by [`Handle`]'s `add`.
///
/// Cheap to clone, and every clone names the same credential. It stays presented on
/// every session of its handle until the last clone drops, which closes its streams and
/// removes its grant from the union. A [`Route`](crate::origin::RouteInfo) holding one keeps
/// it presented while the route stands, across the handle's sessions.
#[derive(Clone)]
pub struct Credential {
	presented: std::sync::Arc<Presented>,
}

#[cfg(any(test, feature = "async"))]
impl Credential {
	/// The id the session presents this credential under.
	pub(crate) fn id(&self) -> u64 {
		self.presented.id
	}
}

/// The token every clone of one [`Credential`] shares, withdrawn when the last drops.
struct Presented {
	state: kio::Shared<State>,
	id: u64,
	/// The one session that presents it: a session's own credential. `None` for a
	/// handle's token, presented on every session.
	link: Option<u64>,
}

impl Presented {
	fn selector(&self) -> Selector {
		match self.link {
			Some(link) => Selector::Setup { link, id: self.id },
			None => Selector::Token(self.id),
		}
	}
}

impl Credential {
	/// This credential's own grant on the live session: `None` until its peer answers,
	/// while no session is live, forever on moq-transport without AUTH, and again once
	/// the credential ends.
	pub fn grant(&self) -> Watch {
		Watch::new(self.presented.state.clone(), self.presented.selector())
	}

	/// Wait for the credential to end for good: a peer's refusal or revocation as
	/// [`Error::Session`], `Error::Stream(StreamError::Cancel)` when the peer closed it without one, or the
	/// handle's end. A session ending is not one: the next session presents it again.
	#[cfg(feature = "async")]
	pub async fn closed(&self) -> Error {
		kio::wait(|waiter| self.poll_closed(waiter)).await
	}

	/// See [`Self::closed`].
	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		let selector = self.presented.selector();
		let state = ready_or!(self.presented.state.poll(waiter, |state| {
			match selector.ended(state) {
				Some(_) => Poll::Ready(()),
				None => Poll::Pending,
			}
		}));
		Poll::Ready(
			selector
				.ended(&state)
				.unwrap_or(Error::Stream(crate::StreamError::Cancel)),
		)
	}

	/// Wait for the peer's first verdict on the token: `Ok` once a peer accepts it, at once on
	/// moq-transport without AUTH, where only a request that names it carries the token.
	///
	/// # Errors
	///
	/// [`StreamError::NotSupported`](crate::StreamError::NotSupported) when neither the session nor its requests can carry a token
	/// (moq-lite without AUTH, or a peer that takes no tokens in band), the peer's refusal as
	/// [`Error::Session`], or the handle's end.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_answered(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		self.poll_answer(waiter).map(|answer| answer.map(drop))
	}

	/// Poll for the first verdict on a handle's token: a grant on any session, or the
	/// refusal or end that settles it.
	fn poll_answer(&self, waiter: &kio::Waiter) -> Poll<Result<Answer>> {
		let id = self.presented.id;
		let answered = |state: &State| match state.tokens.get(&id) {
			Some(token) => token.answered.clone(),
			None => Some(Err(Error::Stream(crate::StreamError::Cancel))),
		};
		let state = ready_or!(self.presented.state.poll(waiter, |state| match answered(state) {
			Some(_) => Poll::Ready(()),
			None => Poll::Pending,
		}));
		Poll::Ready(answered(&state).unwrap_or(Err(Error::Stream(crate::StreamError::Cancel))))
	}
}

impl PartialEq for Credential {
	fn eq(&self, other: &Self) -> bool {
		std::sync::Arc::ptr_eq(&self.presented, &other.presented)
	}
}

impl Credential {
	/// A reference to this credential that keeps nothing presented.
	pub(crate) fn downgrade(&self) -> CredentialRef {
		CredentialRef(std::sync::Arc::downgrade(&self.presented))
	}
}

/// A [`Credential`] held without presenting it: it only tells whether another is the same
/// one, as [`Credential`]'s equality does, and the token withdraws when its last clone drops.
#[derive(Clone)]
pub(crate) struct CredentialRef(std::sync::Weak<Presented>);

impl CredentialRef {
	/// Whether `credential` is the one this refers to.
	pub(crate) fn is(&self, credential: &Credential) -> bool {
		std::ptr::eq(self.0.as_ptr(), std::sync::Arc::as_ptr(&credential.presented))
	}

	/// Whether any clone of the credential is left.
	#[cfg(test)]
	pub(crate) fn presented(&self) -> bool {
		self.0.strong_count() > 0
	}
}

impl Eq for Credential {}

impl std::fmt::Debug for Credential {
	// Never the token: routes are logged, and a credential must not be.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Credential").field(&self.presented.id).finish()
	}
}

impl Drop for Presented {
	fn drop(&mut self) {
		let mut guard = self.state.lock();
		let state = &mut *guard;
		match self.link {
			Some(link) => {
				if let Some(link) = state.links.get_mut(&link) {
					link.withdraw(self.id);
				}
			}
			None => state.withdraw(self.id),
		}
	}
}

/// Which grant a [`Watch`] follows.
#[derive(Clone, Copy)]
enum Selector {
	/// The live session's union.
	Union,
	/// A handle's token, on the live session.
	Token(u64),
	/// A session's own credential, on that session.
	Setup { link: u64, id: u64 },
}

impl Selector {
	/// A handover can replace the session with one at the same union revision.
	fn revision(&self, state: &State) -> Option<(u64, u64)> {
		let Self::Union = self else { return None };
		let (id, link) = state.live()?;
		link.replied.then_some((id, link.granted.revision))
	}

	fn current(&self, state: &State) -> Option<Grant> {
		match *self {
			Self::Union => {
				let (_, link) = state.live()?;
				link.replied.then(|| link.granted.union())
			}
			Self::Token(id) => state.live()?.1.slots.get(&id)?.phase.grant().cloned(),
			Self::Setup { link, id } => state.links.get(&link)?.slots.get(&id)?.phase.grant().cloned(),
		}
	}

	/// Why nothing will change the grant again, once nothing will.
	fn ended(&self, state: &State) -> Option<Error> {
		if let Some(err) = &state.closed {
			return Some(err.clone());
		}
		match *self {
			Self::Union => None,
			Self::Token(id) => match state.tokens.get(&id) {
				Some(token) => token.ended.clone(),
				None => Some(Error::Stream(crate::StreamError::Cancel)),
			},
			Self::Setup { link, id } => match state.links.get(&link).and_then(|link| link.slots.get(&id)) {
				Some(slot) => slot.phase.ended().cloned(),
				None => Some(Error::Stream(crate::StreamError::Cancel)),
			},
		}
	}
}

/// Watches a grant: the live session's union, or one credential's.
///
/// Created by [`Handle::grant`] and [`Credential::grant`].
pub struct Watch {
	state: kio::Shared<State>,
	selector: Selector,
	last: Option<Grant>,
	revision: Option<(u64, u64)>,
}

impl Watch {
	fn new(state: kio::Shared<State>, selector: Selector) -> Self {
		let (last, revision) = {
			let state = state.read();
			(selector.current(&state), selector.revision(&state))
		};
		Self {
			state,
			selector,
			last,
			revision,
		}
	}

	/// The grant right now.
	pub fn peek(&self) -> Option<Grant> {
		self.selector.current(&self.state.read())
	}

	/// Read the current grant and use it as the baseline for the next change.
	pub fn read(&mut self) -> Option<Grant> {
		let state = self.state.read();
		self.last = self.selector.current(&state);
		self.revision = self.selector.revision(&state);
		self.last.clone()
	}

	/// The grant once it differs from the last one this watch returned (or saw at
	/// creation).
	///
	/// # Errors
	///
	/// Once nothing will change it again: the handle ended, or for a token's watch, the
	/// token ended for good.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Grant>>> {
		let selector = self.selector;
		let mut changed = None;
		let state = ready_or!(self.state.poll(waiter, |state| {
			let revision = selector.revision(state);
			if !matches!(selector, Selector::Union) || revision != self.revision {
				let current = selector.current(state);
				if current != self.last {
					changed = Some((current, revision));
					return Poll::Ready(());
				}
				self.revision = revision;
			}
			match selector.ended(state).is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		if let Some((current, revision)) = changed {
			self.revision = revision;
			self.last = current.clone();
			return Poll::Ready(Ok(current));
		}
		Poll::Ready(Err(selector
			.ended(&state)
			.unwrap_or(Error::Stream(crate::StreamError::Cancel))))
	}
}

/// The tokens the peer presents, for an application that answers them itself.
///
/// Returned by `server::Handshake::requests`. Dropping it refuses every later token.
pub struct Requests {
	queue: Pending,
}

impl Requests {
	/// The next token the peer presents, or `None` once the handle ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<Request>> {
		self.queue.poll_next(waiter)
	}
}

impl Drop for Requests {
	fn drop(&mut self) {
		self.queue.close();
	}
}

/// Pending application decisions, bounded by the stream and request credit each one holds.
#[derive(Clone, Default)]
pub(crate) struct Pending {
	state: kio::Shared<PendingState>,
}

#[derive(Default)]
struct PendingState {
	requests: VecDeque<Request>,
	/// How many requests survived the last prune: pruning again only once the queue doubles
	/// keeps a push amortized O(1).
	survivors: usize,
	closed: bool,
}

impl Pending {
	/// Refuse every queued token and every later one. Call it without the handle's lock,
	/// which refusing a token takes.
	fn close(&self) {
		let refused = {
			let mut state = self.state.lock();
			state.closed = true;
			std::mem::take(&mut state.requests)
		};
		drop(refused);
	}

	/// Queue the token for the application, or refuse it when closed.
	pub(crate) fn push(&self, request: Request) {
		let mut state = self.state.lock();
		// Dropping the request refuses it as unanswered.
		if state.closed {
			return;
		}
		// A withdrawn token gave its credit back, so it must not stay queued while the
		// acceptor is busy: that would let a peer that keeps withdrawing grow the queue.
		if state.requests.len() >= 2 * state.survivors.max(1) {
			state.requests.retain(|request| request.issue().read().peer.is_none());
			state.survivors = state.requests.len();
		}
		state.requests.push_back(request);
	}

	fn poll_next(&self, waiter: &kio::Waiter) -> Poll<Option<Request>> {
		loop {
			let mut state = std::task::ready!(self.state.poll(waiter, |state| {
				if state.closed || !state.requests.is_empty() {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			}));
			while let Some(request) = state.requests.pop_front() {
				// Taken under the same lock its withdrawal checks, so from here the application
				// owns the request's slot until it answers.
				let mut issue = request.issue().lock();
				if issue.peer.is_none() {
					issue.taken = true;
					drop(issue);
					return Poll::Ready(Some(request));
				}
			}
			if state.closed {
				return Poll::Ready(None);
			}
		}
	}
}

/// What the acceptor writes on one peer token's stream.
#[derive(Clone)]
pub(crate) enum Reply {
	Grant(Grant),
	Refuse { code: SessionError, reason: String },
}

/// The acceptor's side of one peer token's stream, shared with the driver.
#[derive(Default)]
pub(crate) struct Issue {
	/// Replies for the driver to write, in order: at most a grant the peer has not taken yet
	/// and the refusal ending it.
	outbox: VecDeque<Reply>,
	/// Request-token readers each observe the latest verdict independently.
	latest: Option<Reply>,
	revision: u64,
	/// The app is done with the stream: the driver closes it once the outbox drains.
	done: bool,
	/// Why the stream ended on the peer's side, once it has.
	pub peer: Option<Error>,
	/// A request token's share of its request's slot, held while the application verifies it.
	hold: Option<Hold>,
	/// The application took the token off the queue.
	taken: bool,
	/// A session token's place in the session's scope, which its grant joins: an AUTH token's,
	/// or one a moq-transport request carried. A route token has none: its grant covers only
	/// the requests naming it.
	scoped: Option<Scoped>,
	/// It rode its own AUTH stream, which the driver writes the replies to.
	stream: bool,
}

/// A session token's place in its session's scope.
struct Scoped {
	state: kio::Shared<State>,
	link: u64,
	/// Its place in the order the peer presented the session's tokens.
	id: u64,
	/// A moq-transport request carried it, so a newer one granted replaces it.
	request: bool,
}

impl Scoped {
	/// A fresh place in `link`'s scope, after every token the peer presented before it.
	fn new(link: &Link, request: bool) -> Self {
		let id = {
			let mut state = link.state().lock();
			state.next_issue += 1;
			state.next_issue
		};
		Self {
			state: link.state().clone(),
			link: link.id(),
			id,
			request,
		}
	}

	/// Record the grant the application issued to the token, or forget it with `None`,
	/// resizing the scope. A session already gone has no scope left to resize.
	///
	/// The scope holds one request-carried token's grant: the newest the peer presented that
	/// the acceptor granted, as its dialer carries one credential at a time. Granting it
	/// replaces the one before, and one presented before it is replaced as it is granted, so
	/// a session rotating tokens holds one.
	fn issue(&self, grant: Option<Grant>) {
		let mut guard = self.state.lock();
		let state = &mut *guard;
		let Some(link) = state.links.get_mut(&self.link) else {
			return;
		};
		let forget = |link: &mut Attached, id: u64| {
			(link.issued.remove(&id)).is_some_and(|grant| link.scoped.replace(Some(&grant), None))
		};
		let changed = match grant {
			Some(_) if self.request && self.id < link.newest_request => forget(link, self.id),
			Some(grant) => {
				let mut changed = false;
				if self.request {
					let replaced = std::mem::replace(&mut link.newest_request, self.id);
					if replaced != self.id {
						changed |= forget(link, replaced);
					}
				}
				let before = link.issued.insert(self.id, grant);
				changed | link.scoped.replace(before.as_ref(), link.issued.get(&self.id))
			}
			None => forget(link, self.id),
		};
		link.rescope(link.limited, changed);
	}

	/// Whether a newer request-carried token's grant replaced this one's.
	fn replaced(&self) -> bool {
		self.request && (self.state.read().links.get(&self.link)).is_some_and(|link| link.newest_request > self.id)
	}

	/// Ready once a newer request-carried token's grant replaced this one's.
	fn poll_replaced(&self, waiter: &kio::Waiter) -> Poll<()> {
		if !self.request {
			return Poll::Pending;
		}
		let (link, id) = (self.link, self.id);
		self.state
			.poll(waiter, |state| match state.links.get(&link) {
				Some(link) if link.newest_request > id => Poll::Ready(()),
				_ => Poll::Pending,
			})
			.map(drop)
	}
}

impl Issue {
	/// Push a reply, keeping the session's scope in step with the grant a session token holds.
	/// Called under the issue's lock, so a withdrawal recorded under it is never undone.
	fn reply(&mut self, reply: Reply) {
		if let Some(scoped) = &self.scoped {
			match &reply {
				Reply::Grant(grant) if self.peer.is_none() => scoped.issue(Some(grant.clone())),
				_ => scoped.issue(None),
			}
		}
		self.revision += 1;
		match self.stream {
			true => self.queue(reply),
			false => self.latest = Some(reply),
		}
	}

	/// Queue a reply for the driver to write, unless the stream is done. It replaces a grant
	/// still queued, which the peer never saw, so a peer withholding stream credit cannot
	/// make the outbox grow.
	pub(crate) fn queue(&mut self, reply: Reply) {
		if self.done {
			return;
		}
		match self.outbox.back_mut() {
			Some(queued @ Reply::Grant(_)) => *queued = reply,
			_ => self.outbox.push_back(reply),
		}
	}

	/// The next reply for the driver to write.
	pub(crate) fn next(&mut self) -> Option<Reply> {
		self.outbox.pop_front()
	}

	/// Whether the driver has nothing to do until the acceptor replies again.
	pub(crate) fn idle(&self) -> bool {
		self.outbox.is_empty() && !self.done
	}

	/// The driver refused the token itself, as for a grant too large to encode: nothing
	/// queued goes out, and whatever the token was granted leaves the scope.
	pub(crate) fn refused(&mut self) {
		self.outbox.clear();
		self.finish();
	}

	/// The application is done with the token: its grant leaves the scope.
	pub(crate) fn finish(&mut self) {
		self.done = true;
		if let Some(scoped) = &self.scoped {
			scoped.issue(None);
		}
	}
}

/// A request's slot in the session's count, shared with the application's verification of its
/// token so work still in flight stays counted after the request ends. Opaque here: auth only
/// keeps it alive.
pub(crate) type Hold = std::sync::Arc<dyn std::any::Any + Send + Sync>;

/// The serving task's hold on one peer token's [`Issue`].
///
/// Dropping it settles [`Issued::closed`] with the session's error, unless the task
/// already recorded why the stream ended, so no exit path leaves the acceptor waiting.
pub(crate) struct Serving {
	pub issue: kio::Shared<Issue>,
	handle: Link,
}

impl Serving {
	/// A fresh stream's shared state, settled by the session `handle` if the task drops.
	pub(crate) fn new(handle: Link) -> Self {
		Self {
			issue: kio::Shared::new(Issue {
				scoped: Some(Scoped::new(&handle, false)),
				stream: true,
				..Default::default()
			}),
			handle,
		}
	}

	/// Record why the stream ended on the peer's side; the first reason wins. Whatever it
	/// granted leaves the scope.
	pub(crate) fn end(&self, err: Error) {
		let mut issue = self.issue.lock();
		issue.peer.get_or_insert(err);
		if let Some(scoped) = &issue.scoped {
			scoped.issue(None);
		}
	}
}

impl Drop for Serving {
	fn drop(&mut self) {
		let err = self
			.handle
			.closed()
			.unwrap_or(Error::Stream(crate::StreamError::Cancel));
		self.end(err);
	}
}

/// A token the peer presented, waiting for an answer.
///
/// It arrived on its own AUTH stream, or on one of the peer's moq-transport requests. Either
/// way the grant it earns is enforced by the session: an AUTH token's joins the session's
/// scope, and so does one a SUBSCRIBE, FETCH, TRACK_STATUS, or SUBSCRIBE_NAMESPACE carried,
/// outliving that request. A route's token, on a PUBLISH_NAMESPACE or PUBLISH, admits only the
/// requests naming it, which end with it.
///
/// Dropping it unanswered refuses the token with [`SessionError::Unauthorized`].
pub struct Request {
	token: Bytes,
	issue: Option<kio::Shared<Issue>>,
}

impl Request {
	pub(crate) fn new(token: Bytes, issue: kio::Shared<Issue>) -> Self {
		Self {
			token,
			issue: Some(issue),
		}
	}

	fn issue(&self) -> &kio::Shared<Issue> {
		self.issue.as_ref().expect("unanswered request")
	}

	/// The token the peer presented. Empty means the credential its connection
	/// already carried, or none.
	pub fn token(&self) -> &Bytes {
		&self.token
	}

	/// Wait for the peer to withdraw this unanswered token, end the route request it rode on,
	/// or close the session.
	#[cfg(feature = "async")]
	pub async fn closed(&self) -> Error {
		kio::wait(|waiter| poll_closed(self.issue(), waiter)).await
	}

	/// Grant the token. The grant holds until the returned [`Issued`] is revoked
	/// or dropped, or the peer withdraws the token, ends the last route request naming it,
	/// replaces it with a newer moq-transport session token, or closes the session.
	///
	/// Revoking the grant once `expires` passes is the acceptor's job, for an AUTH token and a
	/// moq-transport session token alike: moq-net ends only a route token's grant, on
	/// `PUBLISH_NAMESPACE` or `PUBLISH`, at `expires` by itself.
	pub fn accept(mut self, grant: Grant) -> Issued {
		let issue = self.issue.take().expect("answered once");
		let mut locked = issue.lock();
		locked.reply(Reply::Grant(grant));
		let hold = locked.hold.take();
		drop(locked);
		// Released outside the issue's lock: a background slot freeing starts the next check.
		drop(hold);
		Issued { issue }
	}

	/// Refuse the token with a session error code and a reason for the peer.
	///
	/// [`SessionError::Internal`], [`SessionError::TooManyRequests`], and
	/// [`SessionError::Timeout`] say this side failed to decide, such as with its auth backend
	/// down, so a moq-lite peer presents the token again after a backoff; any other code ends it.
	pub fn reject(mut self, code: SessionError, reason: impl Into<String>) {
		let issue = self.issue.take().expect("answered once");
		refuse(&issue, code, reason.into());
		let hold = issue.lock().hold.take();
		drop(hold);
	}
}

impl Drop for Request {
	fn drop(&mut self) {
		if let Some(issue) = self.issue.take() {
			refuse(&issue, SessionError::Unauthorized, "unanswered".to_string());
			let hold = issue.lock().hold.take();
			drop(hold);
		}
	}
}

fn refuse(issue: &kio::Shared<Issue>, code: SessionError, reason: String) {
	let mut issue = issue.lock();
	if !issue.done {
		issue.reply(Reply::Refuse { code, reason });
		issue.finish();
	}
}

/// Which kind of moq-transport request a route token rode on. Either way the grant's
/// `publish` prefixes must cover it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RequestKind {
	/// A PUBLISH_NAMESPACE: the peer announces a namespace it will publish under. An announce
	/// routes everything beneath its namespace, which a prefix covering the namespace covers
	/// too.
	PublishNamespace,
	/// A PUBLISH: the peer offers a track.
	Publish,
}

impl RequestKind {
	/// Whether `grant`, issued to the peer that presented the token, covers this request at
	/// `path`: a grant names what its holder may do, so its `publish` prefixes.
	pub(crate) fn covers(self, grant: &Grant, path: &str) -> bool {
		match self {
			Self::Publish | Self::PublishNamespace => grant.publish.matches(path),
		}
	}
}

/// The verdict on a request-borne token, from [`Link::verify_request`] or
/// [`Link::verify_session`].
///
/// For a route token, holding it keeps the request's grant alive; dropping it tells the
/// acceptor the request is over, so the grant lives exactly as long as the request and never
/// outlives it. A session token's grant joins the scope instead, and outlives it.
pub(crate) struct RequestVerdict {
	issue: Option<kio::Shared<Issue>>,
	// Each request owns one reference, independent of its reader's progress.
	_lifetime: Option<std::sync::Arc<RequestLifetime>>,
	seen: std::sync::Mutex<u64>,
}

/// The requests naming one token: the last to end withdraws it. A session token is
/// withdrawn only while the acceptor has yet to answer, since its grant outlives them.
struct RequestLifetime {
	issue: kio::Shared<Issue>,
	/// A route token's session and value, whose index entry the last request removes. `None`
	/// for a session token, whose index never holds its session's link.
	route: Option<(Link, Bytes)>,
}

impl Drop for RequestLifetime {
	fn drop(&mut self) {
		if let Some((handle, token)) = &self.route {
			let mut tokens = handle.attached.request_tokens.lock().unwrap();
			if tokens.get(token).is_some_and(|token| token.strong_count() == 0) {
				tokens.remove(token);
			}
		}
		let mut issue = self.issue.lock();
		if self.route.is_none() && answered(&issue) {
			return;
		}
		issue.peer.get_or_insert(Error::Stream(crate::StreamError::Cancel));
		let hold = match issue.taken {
			true => None,
			false => issue.hold.take(),
		};
		drop(issue);
		drop(hold);
	}
}

/// Why a request token did not authorize its request: the error whose code the peer is
/// sent, and the reason phrase with it, which the acceptor chose when it refused.
#[derive(Debug, Clone)]
pub(crate) struct Refusal {
	pub error: Error,
	pub reason: String,
}

impl Refusal {
	fn new(error: Error, reason: &str) -> Self {
		Self {
			error,
			reason: reason.to_string(),
		}
	}
}

impl From<Error> for Refusal {
	fn from(error: Error) -> Self {
		let reason = error.to_string();
		Self { error, reason }
	}
}

impl RequestVerdict {
	/// Wait for the acceptor's first answer. See [`poll_grant`](Self::poll_grant).
	#[cfg(test)]
	pub(crate) async fn grant(&self) -> std::result::Result<Grant, Refusal> {
		kio::wait(|waiter| self.poll_grant(waiter)).await
	}

	/// Poll for the acceptor's first answer: the grant it issued, or its refusal, which the
	/// caller sends the peer. No consumer is [`StreamError::NotSupported`]; an unanswered (dropped)
	/// request is [`SessionError::Unauthorized`]. Whatever the acceptor did since accepting
	/// is folded in, so a grant already updated, revoked or dropped is never admitted as it
	/// first stood.
	pub(crate) fn poll_grant(&self, waiter: &kio::Waiter) -> Poll<std::result::Result<Grant, Refusal>> {
		let Some(issue) = &self.issue else {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported).into()));
		};
		let guard = ready_or!(issue.poll(waiter, |issue| {
			if issue.latest.is_none() && !issue.done {
				Poll::Pending
			} else {
				Poll::Ready(())
			}
		}));
		*self.seen.lock().unwrap() = guard.revision;
		Poll::Ready(match (&guard.latest, guard.done) {
			(Some(Reply::Refuse { code, reason }), _) => Err(Refusal::new(Error::Session(code.clone()), reason)),
			(Some(Reply::Grant(grant)), false) => Ok(grant.clone()),
			_ => Err(Refusal::new(
				Error::Session(SessionError::Unauthorized),
				"grant dropped",
			)),
		})
	}

	/// Each naming request independently observes replacements and revocation.
	fn poll_reply(&self, waiter: &kio::Waiter) -> Poll<Option<Reply>> {
		let Some(issue) = &self.issue else {
			return Poll::Ready(None);
		};
		let mut seen = self.seen.lock().unwrap();
		let guard = ready_or!(issue.poll(waiter, |issue| {
			if issue.revision == *seen && !issue.done {
				Poll::Pending
			} else {
				Poll::Ready(())
			}
		}));
		if guard.revision != *seen {
			*seen = guard.revision;
			return Poll::Ready(guard.latest.clone());
		}
		Poll::Ready(None)
	}
}

/// A route token's grant, held for the life of the request it authorized (a PUBLISH_NAMESPACE
/// or a PUBLISH). It carries the acceptor's grant and a deadline armed at the grant's
/// expiry, and ends the request when the deadline lapses or the acceptor revokes or drops the
/// grant. A REQUEST_UPDATE the acceptor accepts [`renew`](Self::renew)s it with a fresh grant
/// and expiry; one it refuses is not applied here, and the serve loop ends the request.
///
/// Clones share the grant: the request's [`until`] watches it end while the request renews it.
/// Ending a request grant never touches the session: only that one request ends.
#[derive(Clone)]
pub(crate) struct RequestGrant(std::sync::Arc<std::sync::Mutex<Held>>);

struct Held {
	verdict: RequestVerdict,
	grant: Grant,
	deadline: crate::clock::Deadline,
	/// The request this grant must keep covering: a replacement that no longer does ends it.
	path: crate::Path,
	kind: RequestKind,
	/// The request's slot, shared with a renewal's verification.
	hold: Option<Hold>,
	/// The token of the renewal being verified, until the serve loop applies its verdict.
	renewing: Option<kio::Shared<Issue>>,
	clock: crate::clock::Deadlines,
	epoch: u64,
	/// Why the request ended, once it has. A channel, so every clone waiting on the grant
	/// wakes when [`RequestGrant::poll_ended`] latches it.
	ended: kio::Producer<Option<Refusal>>,
}

impl Held {
	/// See [`RequestGrant::poll_ended`].
	fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<Refusal> {
		loop {
			if let Some(err) = self.verdict.issue.as_ref().and_then(|issue| issue.read().peer.clone()) {
				return Poll::Ready(err.into());
			}
			// The acceptor granted a renewal the serve loop has yet to apply: it takes over rather
			// than the request ending between the two, whether the old grant lapsed or dropped.
			// Watched, so a request that abandons the renewal, such as one cancelled while a
			// joined FETCH outlives it, falls back to the old grant's end.
			let handover = self.renewing.as_ref().is_some_and(|issue| {
				issue
					.poll(waiter, |issue| match granted(issue) {
						true => Poll::Pending,
						false => Poll::Ready(()),
					})
					.is_pending()
			});
			// A grant the acceptor sent is read before the deadline, so an extension that arrived
			// before the old expiry keeps the request even when it is polled only after.
			let ended = match self.verdict.poll_reply(waiter) {
				Poll::Ready(Some(Reply::Grant(grant))) => {
					if !self.kind.covers(&grant, self.path.as_str()) {
						return Poll::Ready(Refusal::new(
							Error::Stream(crate::StreamError::Unauthorized),
							"request token no longer granted",
						));
					}
					self.deadline.set(deadline(&self.clock, grant.expires));
					self.grant = grant;
					self.epoch += 1;
					// Re-poll: the new deadline may already have lapsed, or another reply may
					// be waiting.
					continue;
				}
				Poll::Ready(None) if handover => None,
				Poll::Ready(None) => Some(Refusal::new(
					Error::Session(SessionError::Unauthorized),
					"grant dropped",
				)),
				Poll::Ready(Some(Reply::Refuse { code, reason })) => Some(Refusal::new(Error::Session(code), &reason)),
				Poll::Pending => None,
			};
			// Any other end comes after an expiry that already passed, which it reports.
			if self.deadline.poll(waiter).is_ready() {
				if handover {
					return Poll::Pending;
				}
				return Poll::Ready(Refusal::new(Error::Expired, "request token expired"));
			}
			return match ended {
				Some(refusal) => Poll::Ready(refusal),
				None => Poll::Pending,
			};
		}
	}
}

impl RequestGrant {
	/// Hold the acceptor's first answer `res` for the request's life, armed to lapse at its
	/// expiry, or the refusal to answer the request with: the acceptor's own, or
	/// `Error::Stream(StreamError::Unauthorized)` for a grant that does not cover it or has already expired.
	pub(crate) fn new(
		clock: &crate::clock::Deadlines,
		verdict: RequestVerdict,
		res: std::result::Result<Grant, Refusal>,
		path: crate::Path,
		kind: RequestKind,
		hold: Option<Hold>,
	) -> std::result::Result<Self, Refusal> {
		let grant = res?;
		if !live(clock, kind, path.as_str(), &grant) {
			return Err(Refusal::new(
				Error::Stream(crate::StreamError::Unauthorized),
				"request token not granted",
			));
		}
		let mut lapse = crate::clock::Deadline::new(clock);
		lapse.set(deadline(clock, grant.expires));
		Ok(Self(std::sync::Arc::new(std::sync::Mutex::new(Held {
			verdict,
			grant,
			deadline: lapse,
			path,
			kind,
			hold,
			renewing: None,
			clock: clock.clone(),
			epoch: 1,
			ended: kio::Producer::new(None),
		}))))
	}

	fn held(&self) -> std::sync::MutexGuard<'_, Held> {
		self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// The grant in force right now. Observed by the lifecycle tests.
	#[cfg(test)]
	pub(crate) fn grant(&self) -> Grant {
		self.held().grant.clone()
	}

	/// The request's slot, for re-attaching what it authorized without taking another.
	#[cfg(test)]
	pub(crate) fn hold(&self) -> Option<Hold> {
		self.held().hold.clone()
	}

	/// Start verifying a renewal's token, holding the request's slot while it runs.
	pub(crate) fn verify_renewal(&self, handle: &Link, token: crate::setup::Token) -> RequestVerdict {
		let hold = self.held().hold.clone();
		self.verify_renewal_holding(handle, token, hold)
	}

	/// [`Self::verify_renewal`], holding `hold` instead while it runs. Until the serve loop
	/// applies a granted renewal, it takes over rather than the request ending between the two.
	pub(crate) fn verify_renewal_holding(
		&self,
		handle: &Link,
		token: crate::setup::Token,
		hold: Option<Hold>,
	) -> RequestVerdict {
		let mut held = self.held();
		let verdict = handle.verify_request(token, hold);
		held.renewing = verdict.issue.clone();
		verdict
	}

	/// Apply a renewal's verdict, or return the refusal that ends the request.
	///
	/// A live grant that still covers the request replaces this one: the new verdict is
	/// adopted (dropping the old, which ends the old token) and the deadline re-armed at the
	/// new expiry. A refusal, or a grant that no longer covers the request or has already
	/// expired, changes nothing here; the caller ends only that request.
	pub(crate) fn renew(
		&self,
		verdict: RequestVerdict,
		res: std::result::Result<Grant, Refusal>,
	) -> std::result::Result<(), Refusal> {
		let mut held = self.held();
		held.renewing = None;
		let grant = res?;
		if !live(&held.clock, held.kind, held.path.as_str(), &grant) {
			return Err(Refusal::new(
				Error::Stream(crate::StreamError::Unauthorized),
				"renewal not granted",
			));
		}
		held.verdict = verdict;
		let at = deadline(&held.clock, grant.expires);
		held.deadline.set(at);
		held.grant = grant;
		held.epoch += 1;
		Ok(())
	}

	/// Resolve with the refusal that ends the request: the deadline lapsing
	/// ([`Error::Expired`]), the acceptor revoking or dropping the grant (its code and
	/// reason), or an acceptor-side update that no longer covers the request
	/// (`Error::Stream(StreamError::Unauthorized)`). A covering update, such as a lowered expiry, is folded in and
	/// polling continues. Never resolves while the grant still stands.
	pub(crate) fn poll_ended(&self, waiter: &kio::Waiter) -> Poll<Refusal> {
		let held = &mut *self.held();
		// Latched, as each acceptor reply is read once: every clone watching the grant sees
		// the same end, whichever polled first.
		let latched = match held.ended.poll_ref(waiter, |ended| match &**ended {
			Some(ended) => Poll::Ready(ended.clone()),
			None => Poll::Pending,
		}) {
			Poll::Ready(Ok(ended)) => Some(ended),
			// Never closed: the grant owns its only producer.
			Poll::Ready(Err(_)) | Poll::Pending => None,
		};
		if let Some(ended) = latched {
			return Poll::Ready(ended);
		}
		let ended = std::task::ready!(held.poll_end(waiter));
		latch(&held.ended, ended.clone());
		Poll::Ready(ended)
	}
}

/// Record `refusal` as why a request grant ended, unless an earlier end already is.
fn latch(ended: &kio::Producer<Option<Refusal>>, refusal: Refusal) {
	if let Ok(mut ended) = ended.write()
		&& ended.is_none()
	{
		*ended = Some(refusal);
	}
}

/// Whether `grant` covers a `kind` request at `path` and has not already expired: admitting
/// an expired one until its deadline fires would let others act on it meanwhile.
fn live(clock: &crate::clock::Deadlines, kind: RequestKind, path: &str, grant: &Grant) -> bool {
	kind.covers(grant, path) && deadline(clock, grant.expires).is_none_or(|at| at > clock.now())
}

/// The instant on `clock` a grant expiring at `expires` lapses at: one already past is now, and
/// one beyond the clock's range is never.
fn deadline(clock: &crate::clock::Deadlines, expires: Option<kio::clock::Wall>) -> Option<Instant> {
	// The instant first, so a pause between the two reads shortens the grant instead of
	// extending it.
	let now = clock.now();
	let remaining = expires?.saturating_duration_since(kio::clock::wall());
	now.checked_add(remaining)
}

/// Whether the acceptor granted the token behind `issue` and still holds the grant, for a
/// request still waiting to apply it.
fn granted(issue: &Issue) -> bool {
	issue.peer.is_none() && !issue.done && matches!(issue.latest, Some(Reply::Grant(_)))
}

/// A grant issued to one of the peer's tokens, which the session enforces. Dropping it
/// ends the grant: a session token's leaves the scope, and a route token's ends the
/// requests naming it.
pub struct Issued {
	issue: kio::Shared<Issue>,
}

impl Issued {
	/// Replace the grant, such as with a lowered expiry. A route token whose new grant no
	/// longer covers its request ends it.
	pub fn update(&self, grant: Grant) {
		let mut issue = self.issue.lock();
		if !issue.done {
			issue.reply(Reply::Grant(grant));
		}
	}

	/// Revoke the grant with a session error code and a reason for the peer.
	pub fn revoke(self, code: SessionError, reason: impl Into<String>) {
		refuse(&self.issue, code, reason.into());
	}

	/// Wait for the peer to withdraw the token (`Error::Stream(StreamError::Cancel)`), whether
	/// by ending the route request it rode on or by a newer moq-transport session token's grant
	/// replacing it, or for its stream or the session to end.
	///
	/// The future holds the issue, not the grant, so dropping the grant still ends it.
	#[cfg(feature = "async")]
	pub fn closed(&self) -> impl Future<Output = Error> + Send + 'static {
		let issue = self.issue.clone();
		kio::wait(move |waiter| poll_closed(&issue, waiter))
	}
}

impl Drop for Issued {
	fn drop(&mut self) {
		self.issue.lock().finish();
	}
}

/// Resolve with why the peer ended the token behind `issue`. A newer request-carried token
/// replacing it withdrew it.
fn poll_closed(issue: &kio::Shared<Issue>, waiter: &kio::Waiter) -> Poll<Error> {
	if let Poll::Ready(issue) = issue.poll(waiter, |issue| match issue.peer {
		Some(_) => Poll::Ready(()),
		None => Poll::Pending,
	}) {
		return Poll::Ready(issue.peer.clone().expect("checked above"));
	}
	let issue = issue.read();
	match issue.scoped.as_ref().map(|scoped| scoped.poll_replaced(waiter)) {
		Some(Poll::Ready(())) => Poll::Ready(Error::Stream(crate::StreamError::Cancel)),
		_ => Poll::Pending,
	}
}

/// Whether the acceptor answered the token: granted, refused, or done with it.
fn answered(issue: &Issue) -> bool {
	issue.latest.is_some() || issue.done
}

/// Which way media flows, from this side's view.
#[derive(Clone, Copy)]
pub(crate) enum Direction {
	/// This side sends to the peer: our grant's `publish`, and the limit's `subscribe`.
	Publish,
	/// The peer sends to this side: our grant's `subscribe`, and the limit's `publish`.
	Subscribe,
}

/// Watches whether the session still allows one path, for a request that must end
/// once it does not.
///
/// Create it at the request's first check and hold it to the end, so a change
/// landing in between is never missed. Cheap to poll on every wakeup: the path is
/// only re-matched when the union or the limit changes.
pub(crate) struct Gate {
	handle: Link,
	path: crate::Path,
	direction: Direction,
	epoch: u64,
	part: Part,
	token: Option<RequestGrant>,
	/// Whether the scope allowed the path at the last permit.
	within_limit: bool,
	admitted: bool,
	waiting: Option<Waiting>,
}

/// Log the whole wait once, including when its request is cancelled.
struct Waiting {
	path: crate::Path,
	started: Instant,
}

impl Drop for Waiting {
	fn drop(&mut self) {
		tracing::debug!(path = %self.path, waited = ?self.started.elapsed(), "request waited for authorization");
	}
}

/// Which part of a [`Permit`] a [`Gate`] watches.
#[derive(Clone)]
enum Part {
	// A direct subscriber cannot infer the source from the alias. The peer
	// enforces its own grant. Our limit on what it can publish still applies.
	Direct,
	// The peer granted us publication at the requested path. Its own read
	// permission must cover the source selected for this particular request.
	Unlisted {
		source: crate::Path,
		_binding: std::sync::Arc<crate::origin::Binding>,
	},
	/// The peer's grant and the scope both.
	Both,
	/// The peer's grant, and the scope once the announce that stood in for it closes.
	Announced(kio::Consumer<()>),
}

/// The authority of a subscription a joining FETCH must retain, even if
/// the alias has since been replaced.
#[derive(Clone)]
pub(crate) struct Publication(crate::Path, Part);

impl Publication {
	pub(crate) fn gate(self, handle: Link) -> Gate {
		let mut gate = Gate::new(handle, self.0, Direction::Publish);
		gate.part = self.1;
		gate.within_limit = gate.handle.within_limit(gate.direction, gate.limit_path());
		gate
	}
}

impl Gate {
	pub(crate) fn publication(&self) -> Publication {
		Publication(self.path.clone(), self.part.clone())
	}

	pub(crate) fn direct(handle: Link, path: crate::Path) -> Self {
		Self {
			part: Part::Direct,
			..Self::new(handle, path, Direction::Subscribe)
		}
	}

	pub(crate) fn select(&mut self, source: crate::Path, binding: std::sync::Arc<crate::origin::Binding>) {
		self.within_limit = self.handle.within_limit(self.direction, source.as_str());
		self.part = Part::Unlisted {
			source,
			_binding: binding,
		};
		self.epoch = 0;
	}

	fn limit_path(&self) -> &str {
		match &self.part {
			Part::Unlisted { source, .. } => source.as_str(),
			_ => self.path.as_str(),
		}
	}

	pub(crate) fn new(handle: Link, path: crate::Path, direction: Direction) -> Self {
		let within_limit = handle.within_limit(direction, path.as_str());
		Self {
			handle,
			path,
			direction,
			epoch: 0,
			part: Part::Both,
			token: None,
			within_limit,
			admitted: false,
			waiting: None,
		}
	}

	/// Present a session token a request for what we publish carried. A request the scope
	/// already covers goes on at once, as a tokenless one would, while the token verifies in
	/// the [background](Link::verify_background): `None`. So does one where tokens decide
	/// nothing, or whose token nothing can verify, to be judged as a tokenless one. Otherwise
	/// the request waits on the returned verdict, holding `hold`, then [`admit`](Self::admit)s it.
	pub(crate) fn present(
		&self,
		token: crate::setup::Token,
		hold: Option<Hold>,
		resolving: bool,
	) -> Option<RequestVerdict> {
		debug_assert!(
			matches!(self.direction, Direction::Publish),
			"only a request for what we publish carries a session token"
		);
		if !self.token_decides() {
			return None;
		}
		if !resolving && self.allows() {
			self.handle.verify_background(token);
			return None;
		}
		let verdict = self.handle.verify_session(token, hold);
		verdict.issue.is_some().then_some(verdict)
	}

	/// Judge a request that waited on its session token's verdict, from
	/// [`present`](Self::present): admitted once the scope covers it, a grant having joined it,
	/// and otherwise refused with the token's refusal, or as a tokenless request would be.
	pub(crate) fn admit(&mut self, answer: std::result::Result<Grant, Refusal>) -> std::result::Result<(), Refusal> {
		self.within_limit = self.handle.within_limit(self.direction, self.limit_path());
		if self.allows() {
			return Ok(());
		}
		Err(answer
			.err()
			.unwrap_or_else(|| Refusal::new(Error::Stream(crate::StreamError::Unauthorized), "not granted")))
	}

	/// Replace the session's authority with this request's token alone.
	pub(crate) fn bind(&mut self, token: RequestGrant) {
		self.token = Some(token);
		self.part = Part::Both;
		self.epoch = 0;
	}

	/// Start another request under this session gate, without inheriting a request token.
	pub(crate) fn unnamed(&self) -> Self {
		let mut gate = Self::new(self.handle.clone(), self.path.clone(), self.direction);
		gate.part = self.part.clone();
		gate.within_limit = gate.handle.within_limit(gate.direction, gate.limit_path());
		gate
	}

	/// The token ended, independently of whether its discovery prefix matches a grant.
	pub(crate) fn poll_token_ended(&self, waiter: &kio::Waiter) -> Poll<Refusal> {
		match &self.token {
			Some(token) => token.poll_ended(waiter),
			None => Poll::Pending,
		}
	}

	/// A gate for a request under a namespace the peer announced, while `live` stays open:
	/// the announce stands in for the scope, as its own token may have authorized it.
	pub(crate) fn announced(handle: Link, path: crate::Path, direction: Direction, live: kio::Consumer<()>) -> Self {
		Self {
			part: Part::Announced(live),
			..Self::new(handle, path, direction)
		}
	}

	/// Whether the session allows the path right now.
	pub(crate) fn allows(&self) -> bool {
		let path = self.path.as_str();
		(matches!(self.part, Part::Direct) || self.handle.within_grant(self.direction, path))
			&& match &self.part {
				Part::Both | Part::Direct | Part::Unlisted { .. } => match &self.token {
					Some(token) => {
						let token = token.held();
						match self.direction {
							Direction::Publish => token.grant.subscribe.matches(self.limit_path()),
							Direction::Subscribe => token.grant.publish.matches(path),
						}
					}
					None => self.within_limit,
				},
				Part::Announced(live) => self.within_limit || !live.is_closed(),
			}
	}

	/// Whether the peer's request token must be verified separately from session scope.
	pub(crate) fn token_decides(&self) -> bool {
		self.handle.token_decides(self.direction)
	}

	/// Verify a route token, on what the peer publishes to us, against the local acceptor,
	/// holding `hold` while it runs. Once one bound the gate, another is verified as that
	/// grant's renewal, so a granted replacement takes over rather than the old grant ending
	/// before it is admitted. A session token goes through [`present`](Self::present) instead.
	pub(crate) fn verify(&self, token: crate::setup::Token, hold: Option<Hold>) -> RequestVerdict {
		debug_assert!(
			matches!(self.direction, Direction::Subscribe),
			"only what the peer publishes to us carries a route token"
		);
		match &self.token {
			Some(grant) => grant.verify_renewal_holding(&self.handle, token, hold),
			None => self.handle.verify_request(token, hold),
		}
	}

	/// Verify a session token in the [background](Link::verify_background), for a request
	/// that goes on whatever its verdict.
	pub(crate) fn renew(&self, token: crate::setup::Token) {
		self.handle.verify_background(token);
	}

	/// What the session allows in this gate's direction, once it may have changed since `epoch`.
	pub(crate) fn poll_permit(&self, epoch: &mut u64, waiter: &kio::Waiter) -> Poll<Permit> {
		let Some(token) = &self.token else {
			return self.handle.poll_permit(self.direction, epoch, waiter);
		};
		let ended = token.poll_ended(waiter).is_ready();
		let token = token.held();
		// Read the session's permit with the epoch it stands at, under one lock, then poll again
		// to register the wakeup even when only the token changed this time. A session change
		// between the two is read too, so no epoch is counted without its permit.
		let mut version = u64::MAX;
		let mut permit = None;
		while let Poll::Ready(next) = self.handle.poll_permit(self.direction, &mut version, waiter) {
			permit = Some(next);
		}
		let mut permit = permit.expect("a session epoch is never u64::MAX");
		permit.limit = Some(if ended {
			Prefixes::new()
		} else {
			match self.direction {
				Direction::Publish => token.grant.subscribe.clone(),
				Direction::Subscribe => token.grant.publish.clone(),
			}
		});
		// The token ending empties the limit, so it counts as a change too.
		version += token.epoch + u64::from(ended);
		if version == *epoch {
			return Poll::Pending;
		}
		*epoch = version;
		Poll::Ready(permit)
	}

	/// Preserve setup ordering before the first discovery snapshot.
	pub(crate) fn poll_setup_answered(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.handle.poll_setup_answered(waiter)
	}

	/// Settle tokens that might admit this request before its first wire operation.
	pub(crate) fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.admitted {
			return Poll::Ready(());
		}
		// A withdrawn route ends the wait too: the request is then judged against the union
		// as it stands, so routing can recover instead of parking on a token.
		let withdrawn = matches!(&self.part, Part::Announced(live) if live.poll_closed(waiter).is_ready());
		if !withdrawn
			&& self
				.handle
				.poll_presented(self.direction, self.path.as_str(), waiter)
				.is_pending()
		{
			self.waiting.get_or_insert_with(|| Waiting {
				path: self.path.clone(),
				started: Instant::now(),
			});
			return Poll::Pending;
		}
		drop(self.waiting.take());
		self.admitted = true;
		Poll::Ready(())
	}

	/// Resolve with why an admitted request must stop: its token's refusal once it ended, or
	/// `Error::Stream(StreamError::Unauthorized)` once the session no longer allows the path.
	pub(crate) fn poll_refused(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		// Ahead of the gate it also closes, so a lapsed token is refused as expired.
		if let Poll::Ready(refusal) = self.poll_token_ended(waiter) {
			return Poll::Ready(refusal.error);
		}
		self.poll_denied(waiter)
			.map(|()| Error::Stream(crate::StreamError::Unauthorized))
	}

	/// Resolve once the session no longer allows the path. A union that is still
	/// `None` (no answer yet, or a version without AUTH) and a session never limited
	/// allow everything.
	pub(crate) fn poll_denied(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.poll_token_ended(waiter).is_ready() {
			return Poll::Ready(());
		}
		let path = self.path.as_str();
		// A route token replaces the session limit and may change independently.
		if let Some(token) = &self.token {
			let token = token.held();
			self.within_limit = match self.direction {
				Direction::Publish => token.grant.subscribe.matches(self.limit_path()),
				Direction::Subscribe => token.grant.publish.matches(path),
			};
			if !self.within_limit {
				return Poll::Ready(());
			}
		}
		while let Poll::Ready(state) = self.handle.poll_epoch(self.epoch, waiter) {
			let link = &state.links[&self.handle.id()];
			self.epoch = link.epoch;
			let (grant, limit) = link.parts(self.direction);
			if self.token.is_none() {
				self.within_limit = limit.is_none_or(|c| c.members.matches(self.limit_path()));
			}
			if (!matches!(self.part, Part::Direct) && grant.is_some_and(|c| !c.members.matches(path)))
				|| (!matches!(self.part, Part::Announced(_)) && !self.within_limit)
			{
				return Poll::Ready(());
			}
		}
		match &self.part {
			Part::Announced(live) if !self.within_limit => live.poll_closed(waiter),
			_ => Poll::Pending,
		}
	}
}

/// The default acceptor's answer to the peer's connection credential: the grant
/// the session's origin handles allow, within the limit as it changes.
pub(crate) struct DefaultGrant {
	handle: Link,
	base: Grant,
	epoch: u64,
	/// The grant last handed out, so a limit that leaves it unchanged sends nothing.
	sent: Option<Grant>,
}

impl DefaultGrant {
	pub(crate) fn new(handle: Link, base: Grant) -> Self {
		Self {
			handle,
			base,
			epoch: 0,
			sent: None,
		}
	}

	/// The grant to send next: the first, then each one a new limit changes.
	pub(crate) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Grant> {
		let mut changed = None;
		while let Poll::Ready(limit) = self.handle.poll_limit(&mut self.epoch, waiter) {
			changed = Some(limit);
		}
		// The limit is not kept: this lives as long as the session, and a grant is large.
		let limit = match changed {
			Some(limit) => limit,
			None if self.sent.is_none() => self.handle.state().read().limit(self.handle.id()).cloned(),
			None => return Poll::Pending,
		};
		let grant = match &limit {
			Some(limit) => self.base.intersect(limit),
			None => self.base.clone(),
		};
		if self.sent.as_ref() == Some(&grant) {
			return Poll::Pending;
		}
		self.sent = Some(grant.clone());
		Poll::Ready(grant)
	}
}

/// The reason a peer's request to publish `path` is refused, or ended, outside its grant.
/// [`Error`] carries no payload, so the path travels here, in the session's own terms.
pub(crate) fn unauthorized_reason(path: &crate::Path) -> String {
	format!("unauthorized: {path}")
}

/// Finds a broadcast this side publishes that its grant never covered, so the
/// session can log it instead of leaving it to wait for a subscription that never comes.
///
/// Waits until the tokens the session presented at setup are answered, then checks
/// each broadcast when it is first announced. A grant that later shrinks withdraws what
/// it no longer covers without a report: the union is processed before new
/// announcements, so a revocation is never mistaken for a new unauthorized
/// publication. Only the dialing side enforces, and only from a [`crate::origin::Link::Local`]
/// handle: a server's publish origin is everything the peer may read, and a cluster
/// link's is everything its relay holds, not what either intends to push.
#[derive(Default)]
pub(crate) struct Enforce {
	epoch: u64,
	replied: bool,
	/// Every broadcast admitted or reported so far, still announced. Each is judged once: the
	/// publisher announces and withdraws it as the grant changes, with nothing more to report.
	judged: std::collections::HashSet<crate::Path>,
	setup: bool,
	/// Broadcasts outside the union, still announced, waiting on tokens that might cover
	/// them, in announcement order.
	pending: Vec<Gate>,
}

impl Enforce {
	/// Resolve with the next broadcast announced outside the union, once each until it ends, or
	/// `None` once the origin ends.
	pub(crate) fn poll(
		&mut self,
		handle: &Link,
		announced: &mut crate::origin::Routes,
		waiter: &kio::Waiter,
	) -> Poll<Option<crate::Path>> {
		// A closed session judges nothing: its close ended every token, a wait included,
		// without a verdict, and the driver ends with the close's own reason.
		if handle.closed().is_some() {
			return Poll::Pending;
		}
		if !self.setup {
			ready_or!(handle.poll_setup_answered(waiter));
			self.setup = true;
		}
		while let Poll::Ready(state) = handle.poll_epoch(self.epoch, waiter) {
			let link = &state.links[&handle.id()];
			self.epoch = link.epoch;
			self.replied = link.replied;
		}
		if !self.replied {
			return Poll::Pending;
		}

		// Withdrawals queued behind a wait apply before it is judged, so a broadcast that is
		// no longer published is never reported.
		while let Poll::Ready(event) = announced.poll_next(waiter) {
			let Some(event) = event else {
				return Poll::Ready(None);
			};
			match event {
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::Start | crate::origin::RouteKind::Update,
					announce: update,
				} if !self.judged.contains(&update.prefix) => {
					if self.pending.iter().any(|gate| gate.path == update.prefix) {
						continue;
					}
					let mut gate = Gate::new(handle.clone(), update.prefix, Direction::Publish);
					if gate.poll_ready(waiter).is_pending() {
						self.pending.push(gate);
						continue;
					}
					self.judged.insert(gate.path.clone());
					if !handle.within_grant(Direction::Publish, gate.path.as_str()) {
						return Poll::Ready(Some(gate.path));
					}
				}
				crate::origin::RouteEvent {
					kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
					announce: update,
				} => {
					self.judged.remove(&update.prefix);
					self.pending.retain(|gate| gate.path != update.prefix);
				}
				_ => {}
			}
		}

		while let Some(index) = self
			.pending
			.iter_mut()
			.position(|gate| gate.poll_ready(waiter).is_ready())
		{
			let gate = self.pending.remove(index);
			self.judged.insert(gate.path.clone());
			if !handle.within_grant(Direction::Publish, gate.path.as_str()) {
				return Poll::Ready(Some(gate.path));
			}
		}
		Poll::Pending
	}
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "async"))]
mod request_token_tests;
