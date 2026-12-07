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
	assert_eq!(set.handle.state.read().configured.as_ref().unwrap().retiring, [old]);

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
	let set = Tokens::new(tokens(&["connection"]));
	let presented = set.preview(&"moqt://relay.example.com/".parse().unwrap());
	set.commit(&presented);
	let link = Link::attach(&set.handle, false, false).unwrap();
	link.await_acceptance();
	link.close(Error::Session(SessionError::Unauthorized));
	set.connect(link.id(), None);
	refused(&set, SessionError::Unauthorized);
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

#[test]
fn a_token_never_logs_its_value() {
	let token: Token = "secret".parse().unwrap();
	assert_eq!(format!("{token:?}"), "Token(<6 bytes>)");
	assert!("".parse::<Token>().is_err());
}
