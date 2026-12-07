//! The tokens a reconnecting connection presents on each session, and the peer's answer.

use std::task::Poll;

use bytes::Bytes;
use url::Url;

use super::{Answer, Handle, State};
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
	pub fn set(&self, tokens: Vec<Token>) {
		let mut state = self.handle.state.lock();
		if state.replace(tokens) {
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
	retiring: Vec<u64>,
	/// The latest dial's session, once it connected.
	session: Option<Connected>,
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

	/// The peer's verdict on the connection credential, `None` while it has none or no
	/// session is live.
	fn credential(&self, state: &State) -> Option<Result<()>> {
		let (link, id) = match self.session.as_ref()? {
			Connected::Slot { link, id } => (link, id),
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
		if let Some(err) = &link.closed {
			// Cut off unanswered, like a session that closed before accepting it.
			return link.cut.contains(id).then(|| Err(err.clone()));
		}
		let slot = link.slots.get(id)?;
		match slot.phase.ended() {
			// The moq-transport SETUP that carried it accepted it before the peer declined AUTH.
			Some(Error::Stream(crate::StreamError::NotSupported)) => Some(Ok(())),
			Some(err) => Some(Err(err.clone())),
			None if slot.phase.answered() => Some(Ok(())),
			// Unanswered, or waiting out a refusal that may pass.
			None => None,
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
		for (_, id) in old {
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
				true => self.configured.as_mut().expect("checked configured").retiring.push(id),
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
		for id in retiring {
			self.withdraw(id);
		}
	}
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
fn jwt(url: &Url) -> Option<String> {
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
mod tests;
