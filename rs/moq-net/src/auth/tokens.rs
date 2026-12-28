//! The tokens a reconnecting connection presents on each session, and the peer's answer.

use std::task::Poll;

use bytes::Bytes;
use url::Url;

use super::{Answer, Grant, Handle, Selector, State};
use crate::{Error, Result};

#[doc(inline)]
pub use kixel_net::auth::{EmptyToken, Token};

/// The tokens a connection presents on every session it dials, and the peer's answer to them.
///
/// The first is the connection credential, which each dial carries in SETUP or its URL. Every
/// other token rides its own AUTH stream on the sessions of [`handle`](Self::handle), widening
/// the grant. A caller-configured URL carrying `?jwt=` cannot be combined with a non-empty token
/// set. A peer-supplied GOAWAY redirect may carry one, which when non-empty is that dial's
/// connection credential instead, so every token, the first included, rides AUTH. Replacing them presents the new ones on the live session at once, withdrawing the granted
/// ones they replace only after every new one has its answer, so the grant never narrows in
/// between.
///
/// [`Reconnect::with_tokens`](crate::Reconnect::with_tokens) presents them on every dial,
/// whose [`Attempt::client`](crate::reconnect::Attempt::client) builds each session on
/// [`handle`](Self::handle); aborting the handle ends the policy.
///
/// With [per-dial signing](crate::Reconnect::with_dials), each set belongs only to the
/// session it was signed for. Clones observe the latest dial's set.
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

impl Dial {
	pub(crate) fn extras(&self) -> Option<Vec<Token>> {
		let mut extras = dedup(self.signed.as_ref()?);
		extras.retain(|token| Some(token.as_str()) != self.connection.as_deref());
		Some(extras)
	}
}

impl Tokens {
	/// Whether this handle currently has no caller-configured tokens to present.
	pub fn is_empty(&self) -> bool {
		let state = self.handle.state.read();
		state
			.configured
			.as_ref()
			.is_none_or(|configured| configured.tokens.is_empty())
	}

	/// Once a signer owns the set, only a dial can replace it.
	pub(crate) fn drive(&self) {
		let mut state = self.handle.state.lock();
		let configured = state.configured.as_mut().expect("built by Tokens::new");
		configured.driven = true;
		configured.tokens.clear();
		let held = std::mem::take(&mut configured.held);
		let retiring = std::mem::take(&mut configured.retiring);
		for (_, id) in held.into_iter().chain(retiring) {
			state.withdraw(id);
		}
	}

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
	/// With [per-dial signing](crate::Reconnect::with_dials) this does nothing. Each dial
	/// supplies its own tokens, observed through [`answered`](Self::answered) and [`watch`](Self::watch).
	///
	/// On moq-transport the first is also what each new request carries, and every live
	/// subscription and SUBSCRIBE_NAMESPACE is updated with it, unless the dial's URL brought
	/// its own credential.
	pub fn set(&self, tokens: Vec<Token>) {
		let mut state = self.handle.state.lock();
		if !state.configured.as_ref().expect("built by Tokens::new").driven && state.replace(tokens) {
			state.carry();
			state.hold();
		}
	}

	/// The peer's first verdict on the tokens the last [`set`](Self::set) newly presented,
	/// or on the initial tokens before any set: `Ok` once each is granted, in band or as the
	/// connection credential a later dial carried. A successful moq-transport request can
	/// rely on the previous grant, so a replacement may wait until the next dial.
	///
	/// A token the set kept, the connection credential included, counts only once the peer
	/// refuses it. Nothing is re-checked after the answer: a later revocation, or a new
	/// session that refuses a token an earlier one granted, does not change it. With
	/// [per-dial signing](crate::Reconnect::with_dials), each dial starts a fresh verdict
	/// even when the signer repeats the same values.
	///
	/// # Errors
	///
	/// The peer's refusal of a token as [`Error::Session`], [`StreamError::NotSupported`](crate::StreamError::NotSupported) when the
	/// session cannot carry an in-band token, or the connection's end, such as a refused dial.
	#[kio::wrapper]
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

	/// Make `dial` the latest. Fixed extras are held here, signed extras on the new link alone.
	pub(crate) fn commit(&self, dial: &Dial) {
		let mut state = self.handle.state.lock();
		// The verdict so far belongs to the set being replaced, so it is recorded first.
		state.record();
		let configured = state.configured.as_mut().expect("built by Tokens::new");
		if let Some(tokens) = &dial.signed {
			// Even repeated values are new presentations on a different session.
			configured.fresh = dedup(tokens);
			configured.answer = None;
		}
		configured.dialed = Some(dial.connection.clone());
		configured.carried = None;
		configured.session = None;
		configured.kept = None;
		configured.unsupported = false;
		if dial.signed.is_none() {
			state.hold();
		}
	}

	/// The session the latest [`commit`](Self::commit)ted dial built on [`handle`](Self::handle), once it
	/// connected, whose own answer to the connection credential then counts. A session built
	/// on another handle answers nothing here.
	pub(crate) fn connected(&self, session: &crate::Session) {
		if session.auth().state.is_clone(&self.handle.state) {
			self.connect(session.tokens().id(), session.credential());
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
	driven: bool,
	/// Only fixed credentials may be reused by a later unsigned dial.
	tokens: Vec<Token>,
	/// The latest dial's connection credential, never also held in band. `None` before the
	/// first dial.
	dialed: Option<Option<String>>,
	/// The replacement carried by requests, kept pending across a disconnect until redial.
	carried: Option<Token>,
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
		let tokens = if self.driven { &self.fresh } else { &self.tokens };
		tokens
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

	/// Look only on the bound session, even while another session holds the same bytes.
	fn extra<'a>(&self, state: &'a State, token: &Token) -> Option<&'a super::Slot> {
		let link = match self.session.as_ref()? {
			Connected::Slot { link, .. } | Connected::Accepted { link } => state.links.get(link)?,
			Connected::Refused(_) => return None,
		};
		link.slots.get(link.extras.get(token.as_str().as_bytes())?)
	}

	/// Where the peer stands on `token`, for [`Tokens::watch`].
	fn status(&self, state: &State, token: &Token) -> TokenStatus {
		if let Some(slot) = self.extra(state, token) {
			return TokenStatus {
				verdict: slot.verdict.clone().or_else(|| slot.phase.ended().cloned().map(Err)),
				grant: slot.phase.grant().cloned(),
			};
		}
		let find = |list: &[(Token, u64)]| list.iter().find(|(held, _)| held == token).map(|(_, id)| *id);
		let dialed = self.dialed.as_ref().and_then(|dialed| dialed.as_deref()) == Some(token.as_str());
		if let Some(id) = find(&self.held) {
			return held_status(state, id, self.carried.as_ref() == Some(token));
		}
		// A bound session's SETUP verdict on the token it carried outranks a predecessor's
		// AUTH stream still retiring it.
		if dialed && self.session.is_some() {
			return self.credential_status(state);
		}
		if let Some(id) = find(&self.retiring) {
			return held_status(state, id, self.carried.as_ref() == Some(token));
		}
		match dialed {
			true => self.credential_status(state),
			false => TokenStatus::default(),
		}
	}

	/// Where the peer stands on the latest dial's connection credential.
	fn credential_status(&self, state: &State) -> TokenStatus {
		let grant = match self.session.as_ref() {
			Some(&Connected::Slot { link, id }) => Selector::Setup { link, id }.current(state),
			_ => None,
		};
		TokenStatus {
			verdict: self.standing(state),
			grant,
		}
	}

	/// The peer's verdict on a token the set newly presented, `None` while it has none.
	fn verdict(&self, state: &State, token: &Token) -> Option<Result<()>> {
		if let Some(slot) = self.extra(state, token) {
			return slot.verdict.clone().or_else(|| slot.phase.ended().cloned().map(Err));
		}
		if let Some((_, id)) = self.held.iter().find(|(held, _)| held == token) {
			return held_verdict(state.tokens.get(id)?, self.carried.as_ref() == Some(token));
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

impl super::Link {
	/// Only a refusal naming the token on this request settles the replacement.
	pub(crate) fn refused_carried(&self, revision: u64, error: crate::SessionError) {
		self.with_state(|state, link| {
			let session = &state.links[&link];
			if !session.active() || session.carried.revision != revision {
				return;
			}
			let Some(configured) = &state.configured else { return };
			let Some(token) = &configured.carried else { return };
			let Some(&(_, id)) = configured.held.iter().find(|(held, _)| held == token) else {
				return;
			};
			state.end_token(id, Error::Session(error));
		});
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
		let configured = self.configured.as_mut().expect("built by Tokens::new");
		// While offline, a change to the extras cannot answer the pending primary.
		configured.carried = configured
			.carried
			.take()
			.filter(|token| Some(token) == configured.tokens.first());
		let token = configured.tokens.first().map(|token| crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: token.as_str().as_bytes().to_vec(),
		});
		for link in self.links.values_mut() {
			if !link.requests || link.carried.pinned || !link.active() {
				continue;
			}
			configured.carried = configured.tokens.first().cloned();
			if link.carried.token == token {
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
		if configured
			.held
			.iter()
			.any(|(token, held)| *held == id && configured.carried.as_ref() == Some(token))
		{
			return;
		}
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
		// Keep every signed token in the check until all have answered: a revocation
		// before the last answer still refuses the set.
		if configured.driven {
			self.configured.as_mut().expect("checked configured").answer = answer;
			return;
		}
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
	/// The token's status right now, without consuming a change.
	pub fn peek(&self) -> TokenStatus {
		status(&self.handle.state.read(), &self.token)
	}

	/// Read the current status and use it as the baseline for the next change.
	pub fn read(&mut self) -> TokenStatus {
		self.last = self.peek();
		self.last.clone()
	}

	/// The token's status once it differs from the last read, change or initial status.
	///
	/// # Errors
	///
	/// The handle's end, once nothing will change the status again.
	#[kio::wrapper]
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

/// A request can succeed under the old grant. Only a token no request carries is unsupported.
fn held_verdict(entry: &super::Entry, carried: bool) -> Option<Result<()>> {
	match entry.answered.clone()? {
		Ok(Answer::Granted) => Some(Ok(())),
		Ok(Answer::Requests) if carried => None,
		Ok(Answer::Requests) => Some(Err(Error::Stream(crate::StreamError::NotSupported))),
		Err(err) => Some(Err(err)),
	}
}

/// Where the peer stands on the token held as `id`.
fn held_status(state: &State, id: u64, carried: bool) -> TokenStatus {
	let grant = Selector::Token(id).current(state);
	let verdict = state.tokens.get(&id).and_then(|entry| {
		if let Some(err) = &entry.ended {
			return Some(Err(err.clone()));
		}
		// Granted in band by some session, whatever an earlier one first answered.
		if grant.is_some() || entry.inband {
			return Some(Ok(()));
		}
		held_verdict(entry, carried)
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
pub(crate) fn locate(url: &Url, credential: &str, versions: &crate::Versions) -> Url {
	match versions.iter().all(crate::Version::has_setup_token) {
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

/// Whether the URL carries a `jwt` query parameter, including an empty one.
pub fn has_jwt(url: &Url) -> bool {
	let outer = url.query_pairs().any(|(key, _)| key == "jwt");
	let target = target_query(url)
		.is_some_and(|query| url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "jwt"));
	outer || target
}

/// The non-empty `jwt` the URL's request target already carries.
pub(crate) fn jwt(url: &Url) -> Option<String> {
	let query = target_query(url)?;
	url::form_urlencoded::parse(query.as_bytes())
		.find(|(k, v)| k == "jwt" && !v.is_empty())
		.map(|(_, v)| v.into_owned())
}

/// `url` with `jwt` appended to its request target's query.
fn with_jwt(url: &Url, jwt: &str) -> Url {
	let mut url = url.clone();
	if url.scheme() != "unix" {
		let query = append_jwt(url.query().unwrap_or_default(), jwt);
		url.set_query(Some(&query));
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
				let (path, query) = v.split_once('?').unwrap_or((v, ""));
				serializer.append_pair(k, &format!("{path}?{}", append_jwt(query, jwt)));
			}
			false => {
				serializer.append_pair(k, v);
			}
		}
	}
	if !found {
		serializer.append_pair("path", &format!("?{}", append_jwt("", jwt)));
	}
	url.set_query(Some(&serializer.finish()));
	url
}

/// `query` with `jwt` appended. A lone empty `jwt` is dropped first, since the service reads
/// it as no credential but refuses it beside a second one; any other `jwt` stays, so a
/// duplicate is still refused.
fn append_jwt(query: &str, jwt: &str) -> String {
	let is_jwt = |segment: &&str| {
		url::form_urlencoded::parse(segment.as_bytes())
			.next()
			.is_some_and(|(k, _)| k == "jwt")
	};
	let mut existing = query.split('&').filter(is_jwt);
	let lone_empty = match (existing.next(), existing.next()) {
		(Some(only), None) => url::form_urlencoded::parse(only.as_bytes())
			.next()
			.is_some_and(|(_, v)| v.is_empty()),
		_ => false,
	};
	let kept: Vec<&str> = query
		.split('&')
		.filter(|segment| !segment.is_empty() && !(lone_empty && is_jwt(segment)))
		.collect();
	let mut serializer = url::form_urlencoded::Serializer::for_suffix(kept.join("&"), 0);
	serializer.append_pair("jwt", jwt);
	serializer.finish()
}

#[cfg(test)]
mod tests;
