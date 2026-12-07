//! The tokens a reconnecting connection presents on each session, and the peer's answer.

use std::task::Poll;

use bytes::Bytes;
use url::Url;

use super::{Answer, Grant, Handle, Selector, State};
use crate::{Error, Result};

/// A credential to present when dialing, such as a JWT.
///
/// Its `Debug` shows only the length, so a dumped config never leaks it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Token(String);

impl Token {
	/// The credential itself.
	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl std::fmt::Debug for Token {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Token(<{} bytes>)", self.0.len())
	}
}

impl std::str::FromStr for Token {
	type Err = EmptyToken;

	fn from_str(token: &str) -> std::result::Result<Self, Self::Err> {
		Self::try_from(token.to_string())
	}
}

impl TryFrom<String> for Token {
	type Error = EmptyToken;

	fn try_from(token: String) -> std::result::Result<Self, Self::Error> {
		match token.is_empty() {
			true => Err(EmptyToken),
			false => Ok(Self(token)),
		}
	}
}

impl From<Token> for String {
	fn from(token: Token) -> Self {
		token.0
	}
}

/// An empty token, which presents no credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a token cannot be empty")]
#[non_exhaustive]
pub struct EmptyToken;

/// The tokens a connection presents on every session it dials, and the peer's answer to them.
///
/// The first is the connection credential, which each dial carries in SETUP or its URL,
/// unless the URL already has a `?jwt=`. Every other token rides its own AUTH stream on the
/// sessions of [`handle`](Self::handle), widening the grant. Replacing them presents the new
/// ones on the live session at once, withdrawing the granted ones they replace only after
/// every new one has its answer, so the grant never narrows in between.
///
/// [`Reconnect::with_tokens`](crate::Reconnect::with_tokens) presents them on every dial,
/// whose [`Attempt::client`](crate::reconnect::Attempt::client) builds each session on
/// [`handle`](Self::handle); aborting the handle ends the policy.
///
/// Cheap to clone; every clone shares one set.
#[derive(Clone)]
pub struct Tokens {
	handle: Handle,
}

/// What one dial presents, from [`Tokens::preview`].
pub(crate) struct Dial {
	/// The connection credential to present in SETUP and, where an offered version cannot
	/// carry it there, the URL's query ([`locate`]), unless the URL brought its own.
	pub(crate) token: Option<String>,
	/// The connection credential, held out of band rather than in an AUTH stream.
	connection: Option<String>,
	/// The set a [`Dials`](crate::reconnect::Dials) answer signed for this dial alone, which
	/// replaces every token once it is committed.
	signed: Option<Vec<Token>>,
}

impl Tokens {
	/// Present `tokens` on the sessions of a new [`handle`](Self::handle).
	pub fn new(tokens: Vec<Token>) -> Self {
		let handle = Handle::new();
		handle.state.lock().configured = Some(Configured {
			fresh: dedup(&tokens),
			tokens,
			..Default::default()
		});
		Self { handle }
	}

	/// The handle each session is built on, with [`Client::with_auth`](crate::Client::with_auth).
	pub fn handle(&self) -> Handle {
		self.handle.clone()
	}

	/// Replace every token, reaching the live session at once and every later dial.
	///
	/// On moq-transport the first is also what each new request carries, and every live
	/// subscription and SUBSCRIBE_NAMESPACE is updated with it, unless the dial's URL brought
	/// its own credential.
	pub fn set(&self, tokens: Vec<Token>) {
		let mut state = self.handle.state.lock();
		if state.replace(tokens) {
			state.carry();
			state.hold();
		}
	}

	/// The peer's first verdict on the tokens the last [`set`](Self::set) newly presented,
	/// or on the initial tokens before any set: `Ok` once each is granted, in band or as the
	/// connection credential a later dial carried.
	///
	/// A token the set kept, the connection credential included, counts only once the peer
	/// refuses it. Nothing is re-checked after the answer: a later revocation, or a new
	/// session that refuses a token an earlier one granted, does not change it.
	///
	/// # Errors
	///
	/// The peer's refusal of a token as [`Error::Session`], [`StreamError::NotSupported`](crate::StreamError::NotSupported) when the
	/// session cannot carry an in-band token, or the connection's end, such as a refused dial.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_answered(&self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		let answer = |state: &State| {
			state
				.configured
				.as_ref()
				.and_then(|configured| configured.answer(state))
		};
		let mut state = match self.handle.state.poll(waiter, |state| match answer(state) {
			Some(_) => Poll::Ready(()),
			None => Poll::Pending,
		}) {
			Poll::Ready(state) => state,
			Poll::Pending => return Poll::Pending,
		};
		state.record();
		Poll::Ready(answer(&state).expect("checked answered"))
	}

	/// Watch the peer's verdict on `token` and the grant it holds, while it is configured, the
	/// connection credential the latest dial carried, or a replaced token whose grant is still
	/// held. Any other token reads as unanswered with no grant, and is watched again once a set
	/// presents it.
	///
	/// Unlike [`answered`](Self::answered), it follows the token past its first verdict: a
	/// revocation turns it into a refusal, and it presents nothing new to the peer.
	pub fn watch(&self, token: &Token) -> TokenWatch {
		let mut watch = TokenWatch {
			handle: self.handle.clone(),
			token: token.clone(),
			last: TokenStatus::default(),
		};
		watch.last = watch.peek();
		watch
	}

	/// Decide what a dial to `url` would present, leaving the live session's tokens untouched
	/// until [`commit`](Self::commit).
	pub(crate) fn preview(&self, url: &Url) -> Dial {
		let state = self.handle.state.read();
		let configured = state.configured.as_ref().expect("built by Tokens::new");
		let (token, connection) = credential(url, &configured.tokens);
		Dial {
			token,
			connection,
			signed: None,
		}
	}

	/// What a dial to `url` presenting `tokens`, signed for it alone, would present. Committing
	/// it replaces every token, under the same lock that makes it the latest dial, so its
	/// connection credential never rides AUTH on a session still draining.
	pub(crate) fn preview_signed(url: &Url, tokens: Vec<Token>) -> Dial {
		let (token, connection) = credential(url, &tokens);
		Dial {
			token,
			connection,
			signed: Some(tokens),
		}
	}

	/// Make `dial` the latest, holding every token but its connection credential in band on the
	/// session it builds.
	pub(crate) fn commit(&self, dial: &Dial) {
		let mut state = self.handle.state.lock();
		// The verdict so far belongs to the set being replaced, so it is recorded first.
		state.record();
		if let Some(tokens) = &dial.signed {
			state.replace(tokens.clone());
		}
		let configured = state.configured.as_mut().expect("built by Tokens::new");
		configured.dialed = Some(dial.connection.clone());
		configured.session = None;
		configured.kept = None;
		configured.unsupported = false;
		state.hold();
	}

	/// The session the latest [`commit`](Self::commit)ted dial built on [`handle`](Self::handle), once it
	/// connected, whose own answer to the connection credential then counts. A session built
	/// on another handle answers nothing here.
	#[cfg(feature = "async")]
	pub(crate) fn connected(&self, session: &crate::Session) {
		if session.auth().state.is_clone(&self.handle.state) {
			self.connect(session.link().id(), session.credential());
		}
	}

	/// Bind the session on `link`, even one that already closed: that close may be its answer.
	fn connect(&self, link: u64, credential: Option<&super::Credential>) {
		let mut state = self.handle.state.lock();
		state.record();
		let connected = match credential {
			Some(auth) => Connected::Slot {
				link,
				id: auth.presented.id,
			},
			None => Connected::Accepted { link },
		};
		state.configured.as_mut().expect("built by Tokens::new").session = Some(connected);
		// A session that closed before this bound it has its answer already.
		state.record();
	}

	/// The peer refused the latest [`commit`](Self::commit)ted dial with `err` before it built a
	/// session, such as with HTTP 401, which answers the connection credential it carried.
	#[cfg(feature = "async")]
	pub(crate) fn refused(&self, err: Error) {
		let mut state = self.handle.state.lock();
		state.configured.as_mut().expect("built by Tokens::new").session = Some(Connected::Refused(err));
		state.record();
	}
}

/// The configured tokens a [`Tokens`] presents, kept on its handle's state so each verdict
/// a session records reaches them under the same lock.
#[derive(Default)]
pub(super) struct Configured {
	tokens: Vec<Token>,
	/// The latest dial's connection credential, never also held in band. `None` before the
	/// first dial.
	dialed: Option<Option<String>>,
	/// The tokens held on their own AUTH streams, by their id among the handle's tokens.
	held: Vec<(Token, u64)>,
	/// Tokens a change replaced, kept presented until every held token has its answer.
	retiring: Vec<(Token, u64)>,
	/// The latest dial's session, once it connected or the peer refused it.
	session: Option<Connected>,
	/// The latest verdict that session gave the connection credential, kept past its drop.
	kept: Option<Result<()>>,
	/// The tokens the latest sets newly presented whose verdict is not yet known.
	fresh: Vec<Token>,
	/// The first verdict on the latest set.
	answer: Option<Result<()>>,
	/// Whether the latest dial already logged that its session takes no tokens in band.
	unsupported: bool,
}

/// How the latest dial's session answers its connection credential.
enum Connected {
	/// The version has no AUTH, so the peer accepted it with its handshake, or with its
	/// SETUP when the session [awaits it](super::Link::await_acceptance).
	Accepted { link: u64 },
	/// Its own AUTH stream on that session.
	Slot { link: u64, id: u64 },
	/// The peer refused the dial before any session, such as with HTTP 401.
	Refused(Error),
}

impl Configured {
	/// The latest dial's connection credential, when the tokens still name it.
	fn named(&self) -> Option<&str> {
		let connection = self.dialed.as_ref()?.as_deref()?;
		self.tokens
			.iter()
			.any(|token| token.as_str() == connection)
			.then_some(connection)
	}

	/// The answer to the connection credential, even if the session closed after a refusal.
	fn credential(&self, state: &State) -> Option<Result<()>> {
		let (link, id) = match self.session.as_ref()? {
			Connected::Slot { link, id } => (link, id),
			Connected::Refused(err) => return Some(Err(err.clone())),
			Connected::Accepted { link } => {
				let link = state.links.get(link)?;
				let awaiting = link.acceptance == super::Acceptance::Awaiting;
				return match (awaiting, &link.closed) {
					// Accepted, or a version that never answers, whose live session counts as accepting it.
					(false, _) => Some(Ok(())),
					// Closed before accepting it: the close is the answer, since the connection
					// keeps redialing with the same credential and nothing else would answer.
					(true, Some(err)) => Some(Err(err.clone())),
					(true, None) => None,
				};
			}
		};
		let link = state.links.get(link)?;
		match (&link.slots.get(id)?.verdict, &link.closed) {
			// The moq-transport SETUP that carried it accepted it before the peer declined AUTH.
			(Some(Err(Error::Stream(crate::StreamError::NotSupported))), _) => Some(Ok(())),
			(Some(verdict), _) => Some(verdict.clone()),
			// Closed before the peer answered: the close is the answer, since the connection
			// keeps redialing with the same credential and nothing else would answer.
			(None, Some(err)) => Some(Err(err.clone())),
			(None, None) => None,
		}
	}

	/// The latest verdict on the connection credential: [`credential`](Self::credential), kept
	/// past its session's drop until the next dial.
	fn standing(&self, state: &State) -> Option<Result<()>> {
		self.credential(state).or_else(|| self.kept.clone())
	}

	/// Where the peer stands on `token`, for [`Tokens::watch`].
	fn status(&self, state: &State, token: &Token) -> TokenStatus {
		let find = |list: &[(Token, u64)]| list.iter().find(|(held, _)| held == token).map(|(_, id)| *id);
		let dialed = self.dialed.as_ref().and_then(|dialed| dialed.as_deref()) == Some(token.as_str());
		if let Some(id) = find(&self.held) {
			return held_status(state, id);
		}
		// A bound session's SETUP verdict on the token it carried outranks a predecessor's
		// AUTH stream still retiring it.
		if dialed && self.session.is_some() {
			return self.credential_status(state);
		}
		if let Some(id) = find(&self.retiring) {
			return held_status(state, id);
		}
		match dialed {
			true => self.credential_status(state),
			false => TokenStatus::default(),
		}
	}

	/// Where the peer stands on the latest dial's connection credential.
	fn credential_status(&self, state: &State) -> TokenStatus {
		let grant = match self.session.as_ref() {
			Some(&Connected::Slot { link, id }) => Selector::Setup { link, id }.current(state).cloned(),
			_ => None,
		};
		TokenStatus {
			verdict: self.standing(state),
			grant,
		}
	}

	/// The peer's verdict on a token the set newly presented, `None` while it has none.
	fn verdict(&self, state: &State, token: &Token) -> Option<Result<()>> {
		if let Some((_, id)) = self.held.iter().find(|(held, _)| held == token) {
			return match state.tokens.get(id)?.answered.clone()? {
				Ok(Answer::Granted) => Some(Ok(())),
				// Taken only for the requests that name it, and a configured token rides none.
				Ok(Answer::Requests) => Some(Err(Error::Stream(crate::StreamError::NotSupported))),
				Err(err) => Some(Err(err)),
			};
		}
		match self.named() == Some(token.as_str()) {
			true => self.credential(state),
			// Not presented until the first dial.
			false => None,
		}
	}

	/// The answer to the latest set: the first refusal of any token it names, or `Ok` once
	/// every fresh token is granted. `None` while one still waits.
	fn answer(&self, state: &State) -> Option<Result<()>> {
		if let Some(answer) = &self.answer {
			return Some(answer.clone());
		}
		if let Some(err) = &state.closed {
			return Some(Err(err.clone()));
		}
		let held = self
			.held
			.iter()
			.filter_map(|(_, id)| state.tokens.get(id)?.ended.clone());
		let credential = self.named().and_then(|_| self.credential(state)?.err());
		if let Some(err) = held.chain(credential).next() {
			return Some(Err(err));
		}
		let mut waiting = false;
		for token in &self.fresh {
			match self.verdict(state, token) {
				Some(Ok(())) => {}
				Some(Err(err)) => return Some(Err(err)),
				None => waiting = true,
			}
		}
		(!waiting).then_some(Ok(()))
	}
}

impl State {
	/// Replace every configured token with `tokens`, returning whether that changed them. A
	/// token still waiting on its verdict stays fresh when the new set keeps it.
	fn replace(&mut self, tokens: Vec<Token>) -> bool {
		let configured = self.configured.as_ref().expect("built by Tokens::new");
		if configured.tokens == tokens {
			return false;
		}
		let fresh = dedup(&tokens)
			.into_iter()
			.filter(|token| {
				!configured.tokens.contains(token)
					|| (configured.fresh.contains(token) && configured.verdict(self, token).is_none())
			})
			.collect();
		let configured = self.configured.as_mut().expect("built by Tokens::new");
		configured.fresh = fresh;
		configured.tokens = tokens;
		configured.answer = None;
		true
	}

	/// Make the configured connection credential what each active moq-transport session's
	/// requests carry, unless its dial's URL pinned its own.
	fn carry(&mut self) {
		let configured = self.configured.as_ref().expect("built by Tokens::new");
		let token = configured.tokens.first().map(|token| crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: token.as_str().as_bytes().to_vec(),
		});
		for link in self.links.values_mut() {
			if !link.requests || link.carried.pinned || !link.active() || link.carried.token == token {
				continue;
			}
			link.carried.token = token.clone();
			link.carried.revision += 1;
		}
	}

	/// Whether token `id` is one a [`Tokens`] holds in band.
	pub(super) fn configured(&self, id: u64) -> bool {
		self.configured
			.as_ref()
			.is_some_and(|configured| configured.held.iter().any(|(_, held)| *held == id))
	}

	/// Configured token `id` rides nothing on this session, which the latest dial logs once.
	pub(super) fn unsupported(&mut self, id: u64) {
		if !self.configured(id) {
			return;
		}
		let configured = self.configured.as_mut().expect("checked configured");
		if !std::mem::replace(&mut configured.unsupported, true) {
			tracing::debug!("the peer takes no tokens in band; presenting only the connection credential");
		}
	}

	/// Keep each verdict the latest set has so far, before a dial, a new session, or a
	/// dropped one takes away where it came from.
	pub(super) fn record(&mut self) {
		let Some(configured) = &self.configured else { return };
		let kept = configured.standing(self);
		let configured = self.configured.as_mut().expect("checked configured");
		configured.kept = kept;
		let configured = self.configured.as_ref().expect("checked configured");
		if configured.answer.is_some() {
			return;
		}
		let answer = configured.answer(self);
		let granted: Vec<Token> = configured
			.fresh
			.iter()
			.filter(|token| matches!(configured.verdict(self, token), Some(Ok(()))))
			.cloned()
			.collect();
		let configured = self.configured.as_mut().expect("checked configured");
		match answer {
			Some(answer) => {
				if answer.is_ok() {
					configured.fresh.clear();
				}
				configured.answer = Some(answer);
			}
			None => configured.fresh.retain(|token| !granted.contains(token)),
		}
	}

	/// Hold every configured token but the latest dial's connection credential in band,
	/// presenting the new ones and retiring the ones no longer configured.
	pub(super) fn hold(&mut self) {
		let Some(configured) = &self.configured else { return };
		let Some(connection) = configured.dialed.clone() else {
			return;
		};
		let tokens: Vec<Token> = dedup(&configured.tokens)
			.into_iter()
			.filter(|token| Some(token.as_str()) != connection.as_deref())
			.collect();
		let mut held = Vec::with_capacity(tokens.len());
		let mut presented = Vec::new();
		for token in tokens {
			let configured = self.configured.as_ref().expect("checked configured");
			let id = match configured.held.iter().find(|(kept, _)| *kept == token) {
				Some((_, id)) => *id,
				None => {
					let id = self.present(Bytes::from(token.as_str().to_string()));
					presented.push(id);
					id
				}
			};
			held.push((token, id));
		}
		let configured = self.configured.as_mut().expect("checked configured");
		let old = std::mem::replace(&mut configured.held, held);
		for (token, id) in old {
			if self.configured(id) {
				continue;
			}
			// Only a token holding a grant keeps the grant wide; one refused or unanswered, such
			// as one retrying while its backend fails, is withdrawn at once so repeated sets
			// never pile up retrying streams.
			let granted = self
				.links
				.values()
				.any(|link| link.slots.get(&id).is_some_and(|slot| slot.phase.grant().is_some()));

			match granted {
				true => self
					.configured
					.as_mut()
					.expect("checked configured")
					.retiring
					.push((token, id)),
				false => self.withdraw(id),
			}
		}
		// A session without AUTH answers a new token at once, before it was held.
		for id in presented {
			let answered = self.tokens.get(&id).and_then(|entry| entry.answered.as_ref());
			if let Some(Ok(Answer::Requests) | Err(Error::Stream(crate::StreamError::NotSupported))) = answered {
				self.unsupported(id);
			}
		}
		self.settle();
	}

	/// Withdraw the replaced tokens once every held token has its answer.
	pub(super) fn settle(&mut self) {
		let Some(configured) = &self.configured else { return };
		if configured.retiring.is_empty()
			|| configured
				.held
				.iter()
				.any(|(_, id)| self.tokens.get(id).is_some_and(|entry| entry.answered.is_none()))
		{
			return;
		}
		let retiring = std::mem::take(&mut self.configured.as_mut().expect("checked configured").retiring);
		for (_, id) in retiring {
			self.withdraw(id);
		}
	}
}

/// Where the peer stands on one configured token, from [`TokenWatch`].
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct TokenStatus {
	/// The peer's latest verdict: `None` while it has none, such as before the first dial,
	/// `Ok` once granted, in band or as the connection credential a dial carried, and an error
	/// once it ends: the refusal or revocation as [`Error::Session`],
	/// [`StreamError::NotSupported`](crate::StreamError::NotSupported) when the session cannot
	/// carry it in band, the close of a session that never answered the connection credential
	/// it carried, the peer refusing a dial before any session (such as with HTTP 401) for the
	/// connection credential that dial carried, or the handle's end for a token held in band.
	/// Any other dial that fails before it yields a session answers nothing here:
	/// [`answered`](Tokens::answered) reports it.
	pub verdict: Option<Result<()>>,
	/// Its own grant on the live session: `None` until the peer grants it in band, while no
	/// session is live, and once it ends.
	pub grant: Option<Grant>,
}

impl TokenStatus {
	/// Whether `other` reads the same. Errors are compared by outcome alone: a verdict ends a
	/// token for good, and a token presented again reads as unanswered first.
	fn same(&self, other: &Self) -> bool {
		let outcome = |status: &Self| status.verdict.as_ref().map(Result::is_ok);
		outcome(self) == outcome(other) && self.grant == other.grant
	}
}

/// Watches one configured token's [`TokenStatus`], from [`Tokens::watch`].
pub struct TokenWatch {
	handle: Handle,
	token: Token,
	last: TokenStatus,
}

impl TokenWatch {
	/// The token's status right now.
	pub fn peek(&self) -> TokenStatus {
		status(&self.handle.state.read(), &self.token)
	}

	/// The token's status once it differs from the last one this watch returned (or saw at
	/// creation).
	///
	/// # Errors
	///
	/// The handle's end, once nothing will change the status again.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<Result<TokenStatus>> {
		let (token, last) = (&self.token, &self.last);
		let state = match self.handle.state.poll(waiter, |state| {
			match state.closed.is_some() || !status(state, token).same(last) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}) {
			Poll::Ready(state) => state,
			Poll::Pending => return Poll::Pending,
		};
		let current = status(&state, &self.token);
		if !current.same(&self.last) {
			self.last = current.clone();
			return Poll::Ready(Ok(current));
		}
		Poll::Ready(Err(state.closed.clone().expect("checked closed")))
	}
}

/// Where the peer stands on the token held on its own AUTH stream as `id`.
fn held_status(state: &State, id: u64) -> TokenStatus {
	let grant = Selector::Token(id).current(state).cloned();
	let verdict = state
		.tokens
		.get(&id)
		.and_then(|entry| match (&entry.ended, &entry.answered) {
			(Some(err), _) => Some(Err(err.clone())),
			// Granted in band by some session, whatever an earlier one first answered.
			(None, _) if grant.is_some() || entry.inband => Some(Ok(())),
			(None, Some(Ok(Answer::Granted))) => Some(Ok(())),
			// Taken only for the requests that name it, and a configured token rides none.
			(None, Some(Ok(Answer::Requests))) => Some(Err(Error::Stream(crate::StreamError::NotSupported))),
			(None, Some(Err(err))) => Some(Err(err.clone())),
			(None, None) => None,
		});
	TokenStatus { verdict, grant }
}

/// `token`'s status on a handle a [`Tokens`] built.
fn status(state: &State, token: &Token) -> TokenStatus {
	state
		.configured
		.as_ref()
		.expect("built by Tokens::new")
		.status(state, token)
}

/// Each of `tokens` once, in order.
fn dedup(tokens: &[Token]) -> Vec<Token> {
	let mut unique: Vec<Token> = Vec::with_capacity(tokens.len());
	for token in tokens {
		if !unique.contains(token) {
			unique.push(token.clone());
		}
	}
	unique
}

/// What a dial to `url` presents: the URL to dial, the token SETUP carries, and the
/// connection credential, which is never also held in band.
fn credential(url: &Url, tokens: &[Token]) -> (Option<String>, Option<String>) {
	if let Some(jwt) = jwt(url) {
		// The URL's own credential (a cluster's per-peer `?jwt=`) wins, so the tokens all
		// ride AUTH and no second credential reaches SETUP or the query.
		return (None, Some(jwt));
	}
	let first = tokens.first().map(|first| first.as_str().to_string());
	(first.clone(), first)
}

/// `url` for a dial offering `versions` that presents `credential`. The URL is fixed before
/// the version is negotiated, so it carries the credential whenever a version that may be
/// picked could not carry it in SETUP.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
pub(crate) fn locate(url: &Url, credential: &str, versions: &crate::Versions) -> Url {
	match versions.iter().all(|version| version.has_setup_token()) {
		true => url.clone(),
		false => with_jwt(url, credential),
	}
}

/// The request target's query: the URL's own, or for `unix:` the one inside `?path=`.
fn target_query(url: &Url) -> Option<String> {
	match url.scheme() {
		"unix" => url
			.query_pairs()
			.find(|(k, _)| k == "path")
			.and_then(|(_, path)| path.split_once('?').map(|(_, query)| query.to_string())),
		_ => url.query().map(str::to_string),
	}
}

/// The non-empty `jwt` the URL's request target already carries.
pub(crate) fn jwt(url: &Url) -> Option<String> {
	let query = target_query(url)?;
	url::form_urlencoded::parse(query.as_bytes())
		.find(|(k, v)| k == "jwt" && !v.is_empty())
		.map(|(_, v)| v.into_owned())
}

/// `url` with `jwt` appended to its request target's query.
#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
fn with_jwt(url: &Url, jwt: &str) -> Url {
	let mut url = url.clone();
	if url.scheme() != "unix" {
		url.query_pairs_mut().append_pair("jwt", jwt);
		return url;
	}
	// A unix socket's request target is one form-encoded `?path=` value, so the
	// credential joins the query inside it.
	let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
	let mut serializer = url::form_urlencoded::Serializer::new(String::new());
	let mut found = false;
	for (k, v) in &pairs {
		match k == "path" {
			true => {
				found = true;
				let mut target = url::form_urlencoded::Serializer::new(String::new());
				target.append_pair("jwt", jwt);
				let separator = if v.contains('?') { '&' } else { '?' };
				serializer.append_pair(k, &format!("{v}{separator}{}", target.finish()));
			}
			false => {
				serializer.append_pair(k, v);
			}
		}
	}
	if !found {
		let mut target = url::form_urlencoded::Serializer::new(String::new());
		target.append_pair("jwt", jwt);
		serializer.append_pair("path", &format!("?{}", target.finish()));
	}
	url.set_query(Some(&serializer.finish()));
	url
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		SessionError,
		auth::{Credential, Grant, Link},
	};

	fn tokens(names: &[&str]) -> Vec<Token> {
		names.iter().map(|name| name.parse().unwrap()).collect()
	}

	fn versions(names: &[&str]) -> crate::Versions {
		names
			.iter()
			.map(|name| name.parse::<crate::Version>().unwrap())
			.collect::<Vec<_>>()
			.into()
	}

	/// One session a dial built on the handle, with AUTH when `supported`, and moq-transport
	/// requests when `requests`.
	struct Session {
		link: Link,
		credential: Option<Credential>,
	}

	fn dial(set: &Tokens, supported: bool, requests: bool) -> Session {
		let presented = set.preview(&"moqt://relay.example.com/".parse().unwrap());
		set.commit(&presented);
		let link = Link::attach(&set.handle, supported, requests).unwrap();
		let credential = supported.then(|| link.present(Bytes::new(), true).unwrap());
		set.connect(link.id(), credential.as_ref());
		Session { link, credential }
	}

	impl Session {
		fn credential(&self) -> u64 {
			self.credential.as_ref().unwrap().id()
		}

		fn grant_credential(&self) {
			self.link.grant(self.credential(), Grant::all());
		}

		/// The peer refuses or revokes the token presented as `id`, as the driver reports it.
		fn refuse(&self, id: u64, code: SessionError) {
			let reply = crate::lite::AuthError {
				code: crate::lite::error::to_session_code(&code).into(),
				reason: String::new(),
			};
			let err = Error::Session(code);
			self.link.open(id);
			self.link.refused(id, reply.undecided());
			if self.link.retry(id, &err).is_none() {
				self.link.ended(id, err);
			}
		}

		fn lost(self) {
			self.link.close(Error::Transport("lost".into()));
		}
	}

	/// The id a configured token is held under.
	fn id(set: &Tokens, name: &str) -> u64 {
		let state = set.handle.state.read();
		let held = &state.configured.as_ref().unwrap().held;
		held.iter()
			.find(|(token, _)| token.as_str() == name)
			.expect("not held")
			.1
	}

	fn held(set: &Tokens) -> Vec<String> {
		let state = set.handle.state.read();
		let held = &state.configured.as_ref().unwrap().held;
		held.iter().map(|(token, _)| token.as_str().to_string()).collect()
	}

	fn presented(set: &Tokens, id: u64) -> bool {
		set.handle.state.read().tokens.contains_key(&id)
	}

	fn answered(set: &Tokens) -> Poll<Result<()>> {
		set.poll_answered(&kio::Waiter::noop())
	}

	fn ok(set: &Tokens) {
		let answer = answered(set);
		assert!(matches!(answer, Poll::Ready(Ok(()))), "{answer:?}");
	}

	fn refused(set: &Tokens, code: SessionError) {
		let answer = answered(set);
		assert!(
			matches!(&answer, Poll::Ready(Err(Error::Session(refused))) if *refused == code),
			"{answer:?}"
		);
	}

	/// Every token but the connection credential is held in band, each once.
	#[test]
	fn only_the_extra_tokens_ride_auth() {
		let set = Tokens::new(tokens(&["connection", "a", "b", "a"]));
		let _session = dial(&set, true, false);
		assert_eq!(held(&set), ["a", "b"]);
	}

	/// A replaced token is withdrawn only once its replacement has an answer, so the grant
	/// never narrows in between, and that answer is the set's.
	#[test]
	fn a_replacement_retires_what_it_replaced_once_answered() {
		let set = Tokens::new(tokens(&["connection", "old"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		let old = id(&set, "old");
		session.link.grant(old, Grant::all());
		ok(&set);

		set.set(tokens(&["connection", "new"]));
		assert!(answered(&set).is_pending(), "answered before the replacement was");
		assert!(presented(&set, old), "withdrawn before its replacement was answered");

		session.link.grant(id(&set, "new"), Grant::all());
		ok(&set);
		assert!(!presented(&set, old), "the replaced token was never withdrawn");
	}

	/// A dial built on a signed set, as [`dial`] is on the configured one.
	fn signed(set: &Tokens, names: &[&str]) -> Session {
		let url = "moqt://relay.example.com/".parse().unwrap();
		set.commit(&Tokens::preview_signed(&url, tokens(names)));
		let link = Link::attach(&set.handle, true, false).unwrap();
		let credential = Some(link.present(Bytes::new(), true).unwrap());
		set.connect(link.id(), credential.as_ref());
		Session { link, credential }
	}

	/// A refusal of the set a signed dial replaced stays that set's: the new one is judged alone.
	#[test]
	fn a_signed_set_is_judged_apart_from_the_set_it_replaced() {
		let set = Tokens::new(Vec::new());
		let first = signed(&set, &["first", "extra-1"]);
		first.grant_credential();
		first.refuse(id(&set, "extra-1"), SessionError::Unauthorized);
		refused(&set, SessionError::Unauthorized);
		first.lost();

		let second = signed(&set, &["second", "extra-2"]);
		assert!(
			answered(&set).is_pending(),
			"the replaced set's refusal answered the new one"
		);
		second.grant_credential();
		second.link.grant(id(&set, "extra-2"), Grant::all());
		ok(&set);
	}

	/// A signed set replaces the tokens only as its dial commits, so a session still draining
	/// never takes the new connection credential in band, and its own was never held.
	#[test]
	fn a_signed_dial_replaces_the_tokens_as_it_commits() {
		let set = Tokens::new(Vec::new());
		let _draining = dial(&set, true, false);
		let url = "moqt://relay.example.com/".parse().unwrap();
		let signed = Tokens::preview_signed(&url, tokens(&["proof-2", "extra"]));
		assert_eq!(signed.token.as_deref(), Some("proof-2"));
		assert!(held(&set).is_empty(), "a preview changed the held tokens");

		set.commit(&signed);
		assert_eq!(held(&set), ["extra"], "the connection credential rode AUTH");
		let state = set.handle.state.read();
		assert_eq!(state.configured.as_ref().unwrap().tokens, tokens(&["proof-2", "extra"]));
	}

	/// Previewing a dial, as a probe does, leaves the live session's grant alone: a rotated
	/// connection credential it holds in band stays presented until the dial is committed.
	#[test]
	fn a_preview_leaves_the_live_grant_alone() {
		let set = Tokens::new(tokens(&["first", "extra"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		set.set(tokens(&["second", "extra"]));
		let second = id(&set, "second");
		session.link.grant(second, Grant::all());

		let url = "moqt://relay.example.com/".parse().unwrap();
		let preview = set.preview(&url);
		assert!(presented(&set, second), "a preview withdrew a granted token");
		assert_eq!(held(&set), ["second", "extra"]);

		set.commit(&preview);
		assert_eq!(
			held(&set),
			["extra"],
			"the committed dial carries the credential itself"
		);
	}

	/// A replacement replaced again before its answer added nothing to the grant, so it is
	/// withdrawn at once: sets while a backend keeps failing never pile up retrying tokens.
	#[test]
	fn an_unanswered_replacement_is_withdrawn_when_replaced() {
		let set = Tokens::new(tokens(&["connection", "old"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		let old = id(&set, "old");
		session.link.grant(old, Grant::all());

		set.set(tokens(&["connection", "first"]));
		let first = id(&set, "first");
		session.refuse(first, SessionError::Internal);
		set.set(tokens(&["connection", "second"]));
		assert!(!presented(&set, first), "the unanswered replacement is still presented");
		assert!(presented(&set, old), "the granted token was withdrawn before an answer");
		assert_eq!(
			set.handle.state.read().configured.as_ref().unwrap().retiring,
			[(tokens(&["old"]).remove(0), old)]
		);

		session.link.grant(id(&set, "second"), Grant::all());
		ok(&set);
		assert!(!presented(&set, old));
	}

	/// A token first taken only for requests, then granted on a session with AUTH, keeps the
	/// grant wide until its replacement answers.
	#[test]
	fn a_token_granted_after_a_requests_answer_retires() {
		let set = Tokens::new(tokens(&["connection", "old"]));
		let first = dial(&set, false, true);
		let old = id(&set, "old");
		first.lost();
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.grant(old, Grant::all());

		set.set(tokens(&["connection", "new"]));
		assert!(presented(&set, old), "withdrawn before its replacement was answered");
		session.link.grant(id(&set, "new"), Grant::all());
		assert!(!presented(&set, old));
	}

	/// A replacement is authoritative: its refusal is the answer, and still withdraws what it
	/// replaced.
	#[test]
	fn a_refused_replacement_still_retires_what_it_replaced() {
		let set = Tokens::new(tokens(&["connection", "old"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		let old = id(&set, "old");
		session.link.grant(old, Grant::all());

		set.set(tokens(&["connection", "new"]));
		session.refuse(id(&set, "new"), SessionError::Unauthorized);
		refused(&set, SessionError::Unauthorized);
		assert!(
			!presented(&set, old),
			"the replaced token outlived its refused replacement"
		);
	}

	/// An extra token granted first is no answer to a fresh connection credential, whose own
	/// refusal is the answer even while its session stays open.
	#[test]
	fn the_connection_credential_answers_for_itself() {
		let set = Tokens::new(tokens(&["connection", "a"]));
		let session = dial(&set, true, false);
		session.link.grant(id(&set, "a"), Grant::all());
		assert!(answered(&set).is_pending(), "answered before the credential was");

		session.refuse(session.credential(), SessionError::Unauthorized);
		refused(&set, SessionError::Unauthorized);
	}

	/// A refusal that may pass presents the credential again, which answers nothing until
	/// the retry is answered.
	#[test]
	fn a_transient_refusal_of_the_credential_waits_for_its_retry() {
		let set = Tokens::new(tokens(&["connection"]));
		let session = dial(&set, true, false);
		session.refuse(session.credential(), SessionError::Internal);
		assert!(answered(&set).is_pending(), "answered before the retry was");

		session.link.reopen(session.credential()).unwrap();
		session.grant_credential();
		ok(&set);
	}

	/// The first verdict is the answer even when nothing polled it before a revocation or
	/// the connection's end.
	#[test]
	fn a_granted_set_keeps_its_answer_when_revoked_before_it_is_read() {
		let set = Tokens::new(tokens(&["connection", "a"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.grant(id(&set, "a"), Grant::all());
		session.refuse(id(&set, "a"), SessionError::Unauthorized);
		ok(&set);

		set.set(tokens(&["connection", "b"]));
		session.link.grant(id(&set, "b"), Grant::all());
		set.handle().abort(Error::Session(SessionError::Unauthorized));
		ok(&set);
	}

	/// A session without AUTH that awaits the server's SETUP, as a moq-lite-05/06 client does.
	fn dial_awaiting_setup(set: &Tokens) -> Link {
		let presented = set.preview(&"moqt://relay.example.com/".parse().unwrap());
		set.commit(&presented);
		let link = Link::attach(&set.handle, false, false).unwrap();
		link.await_acceptance();
		set.connect(link.id(), None);
		link
	}

	/// Without AUTH, the server's SETUP is what accepts the connection credential.
	#[test]
	fn a_credential_without_auth_is_accepted_by_the_server_setup() {
		let set = Tokens::new(tokens(&["connection"]));
		let link = dial_awaiting_setup(&set);
		assert!(answered(&set).is_pending(), "accepted before the server's SETUP");
		link.accepted();
		ok(&set);
	}

	/// A server that refuses the credential before its SETUP grants nothing, even though
	/// the session was live.
	#[test]
	fn a_credential_refused_before_the_server_setup_is_no_grant() {
		let set = Tokens::new(tokens(&["connection"]));
		let link = dial_awaiting_setup(&set);
		link.close(Error::Session(SessionError::Unauthorized));
		refused(&set, SessionError::Unauthorized);
	}

	/// A refusal that closes the session before the reconnect loop binds it still answers.
	#[test]
	fn a_credential_refused_before_the_session_is_bound_is_no_grant() {
		for auth in [false, true] {
			let set = Tokens::new(tokens(&["connection"]));
			let presented = set.preview(&"moqt://relay.example.com/".parse().unwrap());
			set.commit(&presented);
			let link = Link::attach(&set.handle, auth, false).unwrap();
			link.await_acceptance();
			let credential = auth.then(|| link.present(Bytes::new(), true).unwrap());
			let session = Session { link, credential };
			if auth {
				session.refuse(session.credential(), SessionError::Unauthorized);
				session.link.close(Error::Transport("lost".into()));
			} else {
				session.link.close(Error::Session(SessionError::Unauthorized));
			}
			set.connect(session.link.id(), session.credential.as_ref());
			refused(&set, SessionError::Unauthorized);
		}
	}

	/// The connection credential revoked after its grant refuses a later set that keeps it.
	#[test]
	fn a_kept_credential_revoked_after_its_grant_refuses_the_next_set() {
		let set = Tokens::new(tokens(&["connection", "a", "b"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.grant(id(&set, "a"), Grant::all());
		session.link.grant(id(&set, "b"), Grant::all());
		ok(&set);

		session.refuse(session.credential(), SessionError::Unauthorized);
		set.set(tokens(&["connection", "a"]));
		refused(&set, SessionError::Unauthorized);
	}

	/// A kept token revoked after its grant refuses a later set that keeps it.
	#[test]
	fn a_kept_token_revoked_after_its_grant_refuses_the_next_set() {
		let set = Tokens::new(tokens(&["connection", "a", "b"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.grant(id(&set, "a"), Grant::all());
		session.link.grant(id(&set, "b"), Grant::all());
		ok(&set);

		session.refuse(id(&set, "a"), SessionError::Unauthorized);
		set.set(tokens(&["connection", "a"]));
		refused(&set, SessionError::Unauthorized);
	}

	/// A set that only keeps tokens answers at once after reconnecting to a moq-transport
	/// peer without AUTH, which grants nothing in band.
	#[test]
	fn a_kept_set_answers_at_once_on_a_session_without_auth() {
		let set = Tokens::new(tokens(&["connection", "a", "b"]));
		let first = dial(&set, true, false);
		first.grant_credential();
		first.link.grant(id(&set, "a"), Grant::all());
		first.link.grant(id(&set, "b"), Grant::all());
		first.lost();

		let _second = dial(&set, false, true);
		set.set(tokens(&["connection", "a"]));
		ok(&set);
	}

	/// A kept token counts only by refusal: one a moq-transport session without AUTH took
	/// only for requests is no refusal once a later session grants it.
	#[test]
	fn a_kept_token_is_judged_only_by_refusal() {
		let set = Tokens::new(tokens(&["connection", "a", "b"]));
		let first = dial(&set, false, true);
		let answer = answered(&set);
		assert!(
			matches!(
				answer,
				Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)))
			),
			"a session without AUTH carried a token in band: {answer:?}"
		);
		first.lost();

		let second = dial(&set, true, false);
		second.grant_credential();
		second.link.grant(id(&set, "a"), Grant::all());
		set.set(tokens(&["connection", "a"]));
		ok(&set);
	}

	/// A token set while offline becomes the next dial's connection credential, never also
	/// held in band, and that session's answer to it is the set's.
	#[test]
	fn a_set_while_offline_is_answered_by_the_next_credential() {
		let set = Tokens::new(tokens(&["old"]));
		let first = dial(&set, true, false);
		first.grant_credential();
		first.lost();

		set.set(tokens(&["new"]));
		assert!(answered(&set).is_pending(), "answered while offline");
		let second = dial(&set, true, false);
		assert!(held(&set).is_empty(), "the credential is also held in band");
		assert!(answered(&set).is_pending(), "answered before the credential was");
		second.grant_credential();
		ok(&set);
	}

	/// A token granted in band keeps its verdict when a later dial moves it to SETUP.
	#[test]
	fn a_granted_token_keeps_its_verdict_as_the_next_credential() {
		let set = Tokens::new(tokens(&["old"]));
		let first = dial(&set, true, false);
		first.grant_credential();
		set.set(tokens(&["new", "pending"]));
		first.link.grant(id(&set, "new"), Grant::all());
		first.lost();

		let second = dial(&set, true, false);
		assert_eq!(held(&set), ["pending"]);
		second.link.grant(id(&set, "pending"), Grant::all());
		ok(&set);
	}

	/// A session that takes no token in band answers a new one as unsupported.
	#[test]
	fn a_session_without_auth_is_unsupported() {
		for requests in [false, true] {
			let set = Tokens::new(tokens(&["connection"]));
			let _session = dial(&set, false, requests);
			ok(&set);
			set.set(tokens(&["connection", "a"]));
			let answer = answered(&set);
			assert!(
				matches!(
					answer,
					Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)))
				),
				"requests {requests}: {answer:?}"
			);
		}
	}

	/// The connection's end answers a set no session will.
	#[test]
	fn the_connection_end_answers_a_waiting_set() {
		let set = Tokens::new(tokens(&["connection"]));
		assert!(answered(&set).is_pending());
		set.handle().abort(Error::Session(SessionError::Unauthorized));
		refused(&set, SessionError::Unauthorized);
	}

	/// The first token is the connection credential, presented in SETUP.
	#[test]
	fn the_first_token_is_the_connection_credential() {
		let url: Url = "https://relay.example.com/room".parse().unwrap();
		let (setup, connection) = credential(&url, &tokens(&["a", "b"]));
		assert_eq!(setup.as_deref(), Some("a"));
		assert_eq!(connection.as_deref(), Some("a"));
	}

	/// Only lite-07 and moq-transport carry the credential in SETUP, so the URL stays clean.
	#[test]
	fn setup_versions_keep_the_credential_out_of_the_url() {
		let url: Url = "https://relay.example.com/room".parse().unwrap();
		let dialed = locate(&url, "a", &versions(&["moq-lite-07", "moq-transport-18"]));
		assert_eq!(dialed, url);
	}

	/// An offered version without a SETUP token needs the credential in the query.
	#[test]
	fn an_older_version_puts_the_credential_in_the_url() {
		let url: Url = "https://relay.example.com/room?x=1".parse().unwrap();
		let dialed = locate(&url, "a b", &crate::Versions::default());
		assert_eq!(dialed.as_str(), "https://relay.example.com/room?x=1&jwt=a+b");
	}

	/// A URL credential stays the connection credential, so every token rides AUTH, except
	/// one equal to it, which would be granted twice.
	#[test]
	fn a_url_credential_sends_every_token_on_auth() {
		let url: Url = "moqt://relay.example.com/room?jwt=peer".parse().unwrap();
		let set = Tokens::new(tokens(&["a", "peer", "a"]));
		let dial = set.preview(&url);
		set.commit(&dial);
		assert_eq!(dial.token, None);
		assert_eq!(held(&set), ["a"]);
	}

	#[test]
	fn no_tokens_present_nothing() {
		let url: Url = "https://relay.example.com/room".parse().unwrap();
		assert_eq!(credential(&url, &[]), (None, None));
	}

	/// A unix socket's request target lives in `?path=`, so the credential goes inside it.
	#[test]
	fn a_unix_credential_joins_the_path_target() {
		for (url, expected) in [
			("unix:///tmp/moq.sock?path=%2Froom", "/room?jwt=a"),
			("unix:///tmp/moq.sock?path=%2Froom%3Fx%3D1", "/room?x=1&jwt=a"),
			("unix:///tmp/moq.sock", "?jwt=a"),
		] {
			let url: Url = url.parse().unwrap();
			let dialed = locate(&url, "a", &crate::Versions::default());
			let path = dialed
				.query_pairs()
				.find(|(k, _)| k == "path")
				.map(|(_, v)| v.into_owned());
			assert_eq!(path.as_deref(), Some(expected), "{url}");
			// The rewritten target is read back as already carrying the credential.
			assert_eq!(jwt(&dialed).as_deref(), Some("a"));
		}
	}

	fn token(name: &str) -> Token {
		name.parse().unwrap()
	}

	fn room(path: &str) -> Grant {
		Grant {
			subscribe: [path.parse::<crate::Prefix>().unwrap()].into_iter().collect(),
			..Default::default()
		}
	}

	/// The verdict a watch on `name` reads: `None`, `Some(Ok)`, or the session code refusing it.
	fn verdict(set: &Tokens, name: &str) -> Option<std::result::Result<(), SessionError>> {
		set.watch(&token(name)).peek().verdict.map(|verdict| {
			verdict.map_err(|err| match err {
				Error::Session(code) => code,
				err => panic!("not a refusal: {err:?}"),
			})
		})
	}

	fn grant_of(set: &Tokens, name: &str) -> Option<Grant> {
		set.watch(&token(name)).peek().grant
	}

	/// With another token granting the same path, each configured token reports its own
	/// verdict: a refusal names the refused token alone, and so does a later revocation.
	#[test]
	fn each_configured_token_reports_its_own_verdict() {
		let set = Tokens::new(tokens(&["primary", "alpha", "beta"]));
		let session = dial(&set, true, false);
		assert_eq!(verdict(&set, "alpha"), None);
		session.link.grant(session.credential(), room("room"));
		session.refuse(id(&set, "alpha"), SessionError::Unauthorized);
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
		assert_eq!(grant_of(&set, "primary"), Some(room("room")));
		assert_eq!(verdict(&set, "alpha"), Some(Err(SessionError::Unauthorized)));
		assert_eq!(verdict(&set, "beta"), None, "the refusal of another token answered it");
		assert!(matches!(answered(&set), Poll::Ready(Err(_))));

		// The same with the roles swapped, and a revocation after a grant of the same path.
		let set = Tokens::new(tokens(&["primary", "alpha", "beta"]));
		let session = dial(&set, true, false);
		session.link.grant(session.credential(), room("room"));
		session.link.grant(id(&set, "alpha"), room("room"));
		session.link.grant(id(&set, "beta"), room("room"));
		ok(&set);
		session.refuse(id(&set, "beta"), SessionError::Expired);
		assert_eq!(verdict(&set, "alpha"), Some(Ok(())));
		assert_eq!(grant_of(&set, "alpha"), Some(room("room")));
		assert_eq!(verdict(&set, "beta"), Some(Err(SessionError::Expired)));
		assert_eq!(grant_of(&set, "beta"), None);
		ok(&set);
	}

	/// The connection credential a dial carried reports the session's verdict on it, which a
	/// later revocation turns into a refusal and the session's drop keeps until the next dial.
	#[test]
	fn the_connection_credential_reports_its_verdict() {
		let set = Tokens::new(tokens(&["primary", "alpha"]));
		let session = dial(&set, true, false);
		session.link.grant(session.credential(), room("room"));
		let mut watch = set.watch(&token("primary"));
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
		session.refuse(session.credential(), SessionError::Unauthorized);
		let changed = watch.poll_changed(&kio::Waiter::noop());
		assert!(
			matches!(&changed, Poll::Ready(Ok(status)) if status.verdict.as_ref().is_some_and(Result::is_err)),
			"{changed:?}"
		);
		assert_eq!(verdict(&set, "primary"), Some(Err(SessionError::Unauthorized)));

		session.lost();
		assert_eq!(
			verdict(&set, "primary"),
			Some(Err(SessionError::Unauthorized)),
			"the drop lost the verdict"
		);
		let _next = dial(&set, true, false);
		assert_eq!(verdict(&set, "primary"), None, "the next dial is answered anew");
	}

	/// A session that closes after granting the connection credential keeps that verdict until the
	/// next dial, even once it drops.
	#[test]
	fn a_granted_connection_credential_outlives_its_session() {
		let set = Tokens::new(tokens(&["primary"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.close(Error::Transport("lost".into()));
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
		assert_eq!(grant_of(&set, "primary"), None, "no session is live");
		drop(session);
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
	}

	/// A granted credential whose stream is lost as its session closes, or ends without the
	/// peer's verdict while it drains, stays granted: neither is a refusal.
	#[test]
	fn a_granted_credential_lost_with_its_session_is_no_refusal() {
		let lost = || Error::Transport("lost".into());
		let set = Tokens::new(tokens(&["primary"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		// The stream errors before the close reaches the link, so the driver presents it again.
		assert!(session.link.retry(session.credential(), &lost()).is_some());
		session.link.close(lost());
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
		ok(&set);

		let set = Tokens::new(tokens(&["primary"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.ended(session.credential(), lost());
		session.link.close(lost());
		assert_eq!(verdict(&set, "primary"), Some(Ok(())));
		ok(&set);
	}

	/// A token first taken only for requests, then granted in band, stays granted once that
	/// session drops: the earlier answer is no longer the latest.
	#[test]
	fn a_later_grant_outranks_a_requests_answer() {
		let set = Tokens::new(tokens(&["primary", "old"]));
		dial(&set, false, true).lost();
		assert!(matches!(set.watch(&token("old")).peek().verdict, Some(Err(_))));
		let session = dial(&set, true, false);
		session.link.grant(id(&set, "old"), room("room"));
		session.lost();
		assert_eq!(verdict(&set, "old"), Some(Ok(())));
		assert_eq!(grant_of(&set, "old"), None);
	}

	/// A replaced token stays observable while its grant is held, until its replacement answers.
	#[test]
	fn a_retiring_token_stays_observable_while_its_grant_is_held() {
		let set = Tokens::new(tokens(&["primary", "old"]));
		let session = dial(&set, true, false);
		session.grant_credential();
		session.link.grant(id(&set, "old"), room("room"));
		set.set(tokens(&["primary", "new"]));
		assert_eq!(verdict(&set, "old"), Some(Ok(())));
		assert_eq!(grant_of(&set, "old"), Some(room("room")));
		assert_eq!(verdict(&set, "new"), None);

		session.link.grant(id(&set, "new"), room("room"));
		assert_eq!(verdict(&set, "new"), Some(Ok(())));
		assert_eq!(verdict(&set, "old"), None, "a withdrawn token is no longer presented");
		assert_eq!(grant_of(&set, "old"), None);
	}

	/// A watch wakes on its token's change alone and ends with the handle.
	#[test]
	fn a_watch_follows_its_token_until_the_handle_ends() {
		let set = Tokens::new(tokens(&["primary", "alpha", "beta"]));
		let session = dial(&set, true, false);
		let mut watch = set.watch(&token("alpha"));
		let waiter = kio::Waiter::noop();
		assert!(watch.poll_changed(&waiter).is_pending());
		session.link.grant(id(&set, "beta"), room("room"));
		assert!(watch.poll_changed(&waiter).is_pending(), "woke on another token");
		session.link.grant(id(&set, "alpha"), room("room"));
		let changed = watch.poll_changed(&waiter);
		assert!(
			matches!(&changed, Poll::Ready(Ok(status)) if status.grant == Some(room("room"))),
			"{changed:?}"
		);

		set.handle().abort(Error::Session(SessionError::Unauthorized));
		let ended = watch.poll_changed(&waiter);
		assert!(
			matches!(&ended, Poll::Ready(Ok(status)) if status.verdict.as_ref().is_some_and(Result::is_err)),
			"{ended:?}"
		);
		let ended = watch.poll_changed(&waiter);
		assert!(
			matches!(ended, Poll::Ready(Err(Error::Session(SessionError::Unauthorized)))),
			"{ended:?}"
		);
	}

	#[test]
	fn a_token_never_logs_its_value() {
		let token: Token = "secret".parse().unwrap();
		assert_eq!(format!("{token:?}"), "Token(<6 bytes>)");
		assert!("".parse::<Token>().is_err());
	}

	/// What `link`'s requests carry now.
	fn carried(link: &Link) -> Option<Vec<u8>> {
		link.carried(&mut 0).map(|token| token.value)
	}

	fn oob(value: &str) -> crate::setup::Token {
		crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: value.as_bytes().to_vec(),
		}
	}

	/// A token change becomes what an active moq-transport session's requests carry, and
	/// wakes the requests holding the old one.
	#[test]
	fn a_token_change_renews_the_carried_credential() {
		let set = Tokens::new(tokens(&["first"]));
		let session = dial(&set, false, true);
		session.link.carry(Some(oob("first")), false);
		let mut seen = 0;
		assert_eq!(
			session.link.carried(&mut seen).map(|token| token.value),
			Some(b"first".to_vec())
		);
		assert!(session.link.poll_carried(&mut seen, &kio::Waiter::noop()).is_pending());

		set.set(tokens(&["second"]));
		match session.link.poll_carried(&mut seen, &kio::Waiter::noop()) {
			Poll::Ready(token) => assert_eq!(token.map(|token| token.value), Some(b"second".to_vec())),
			Poll::Pending => panic!("the change renews nothing"),
		}
		assert!(session.link.poll_carried(&mut seen, &kio::Waiter::noop()).is_pending());
	}

	/// A credential the dial's URL brought, as a cluster peer's does, outlives a token change.
	#[test]
	fn a_pinned_credential_outlives_a_token_change() {
		let set = Tokens::new(tokens(&["configured"]));
		let session = dial(&set, false, true);
		session.link.carry(Some(oob("peer")), true);
		set.set(tokens(&["rotated"]));
		assert_eq!(carried(&session.link), Some(b"peer".to_vec()));
	}

	/// A dial that brought no credential carries the first one a token change sets.
	#[test]
	fn an_anonymous_session_carries_the_first_token_set() {
		let set = Tokens::new(vec![]);
		let session = dial(&set, false, true);
		session.link.carry(None, false);
		set.set(tokens(&["first"]));
		assert_eq!(carried(&session.link), Some(b"first".to_vec()));
	}

	/// A version whose requests carry no token, such as moq-lite, carries no credential.
	#[test]
	fn a_session_without_request_tokens_carries_none() {
		let set = Tokens::new(tokens(&["first"]));
		let session = dial(&set, true, false);
		session.link.carry(Some(oob("first")), false);
		set.set(tokens(&["second"]));
		assert_eq!(carried(&session.link), None);
	}
}
