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
		self.link.grant(self.credential(), Grant::moq());
	}

	/// The peer refuses or revokes the token presented as `id`, as the driver reports it.
	fn refuse(&self, id: u64, code: SessionError) {
		let reply = crate::lite::AuthError {
			code: crate::lite::error::to_session_code(&code),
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
	set.handle.state.read().tokens.get(&id).is_some()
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
	session.link.grant(old, Grant::moq());
	ok(&set);

	set.set(tokens(&["connection", "new"]));
	assert!(answered(&set).is_pending(), "answered before the replacement was");
	assert!(presented(&set, old), "withdrawn before its replacement was answered");

	session.link.grant(id(&set, "new"), Grant::moq());
	ok(&set);
	assert!(!presented(&set, old), "the replaced token was never withdrawn");
}

/// A dial built on a signed set, as [`dial`] is on the configured one.
fn signed(set: &Tokens, names: &[&str]) -> Session {
	let url = "moqt://relay.example.com/".parse().unwrap();
	let dial = Tokens::preview_signed(&url, tokens(names));
	set.drive();
	set.commit(&dial);
	let link = Link::attach(&set.handle, true, false).unwrap();
	link.signed(&dial.extras().unwrap());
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
	first.refuse(open_extra(&first.link, "extra-1"), SessionError::Unauthorized);
	refused(&set, SessionError::Unauthorized);
	first.lost();

	let second = signed(&set, &["second", "extra-2"]);
	assert!(
		answered(&set).is_pending(),
		"the replaced set's refusal answered the new one"
	);
	second.grant_credential();
	second.link.granted(open_extra(&second.link, "extra-2"), Grant::moq());
	ok(&set);
}

fn open_extra(link: &Link, name: &str) -> u64 {
	let Poll::Ready(Some((id, token))) = link.poll_opening(&kio::Waiter::noop()) else {
		panic!("missing {name}");
	};
	assert_eq!(token.as_ref(), name.as_bytes());
	id
}

#[test]
fn signed_extras_stay_on_their_session_across_failed_and_successful_handovers() {
	let set = Tokens::new(Vec::new());
	let first = signed(&set, &["first", "old"]);
	first.grant_credential();
	let old = open_extra(&first.link, "old");
	first.link.granted(old, Grant::moq());
	ok(&set);
	// A clone used by an unsigned reconnect must not replay either signed value.
	let unsigned = set.preview(&"moqt://relay.example.com/".parse().unwrap());
	assert!(unsigned.token.is_none());
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	first.link.drain_with(std::sync::Arc::new(goaway));

	let url = "moqt://relay.example.com/?jwt=relay".parse().unwrap();
	let failed = Tokens::preview_signed(&url, tokens(&["failed"]));
	set.commit(&failed);
	set.refused(Error::Session(SessionError::Unauthorized));
	assert!(first.link.poll_withdrawn(old, &kio::Waiter::noop()).is_pending());
	assert!(first.link.poll_opening(&kio::Waiter::noop()).is_pending());

	let next = Tokens::preview_signed(&url, tokens(&["one", "two", "two"]));
	set.commit(&next);
	let link = Link::attach(&set.handle, true, false).unwrap();
	link.signed(&next.extras().unwrap());
	set.connect(link.id(), None);
	let watch = set.watch(&"two".parse().unwrap());
	set.set(tokens(&["ignored"]));
	link.granted(open_extra(&link, "one"), Grant::moq());
	assert!(answered(&set).is_pending());
	assert!(watch.peek().verdict.is_none());
	link.granted(open_extra(&link, "two"), Grant::moq());
	ok(&set);
	assert!(matches!(watch.peek().verdict, Some(Ok(()))));
	assert_eq!(watch.peek().grant, Some(Grant::moq()));
	assert!(link.poll_opening(&kio::Waiter::noop()).is_pending());
	assert!(first.link.poll_withdrawn(old, &kio::Waiter::noop()).is_pending());
	assert!(set.watch(&"old".parse().unwrap()).peek().grant.is_none());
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
	session.link.grant(second, Grant::moq());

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
	session.link.grant(old, Grant::moq());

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

	session.link.grant(id(&set, "second"), Grant::moq());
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
	session.link.grant(old, Grant::moq());

	set.set(tokens(&["connection", "new"]));
	assert!(presented(&set, old), "withdrawn before its replacement was answered");
	session.link.grant(id(&set, "new"), Grant::moq());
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
	session.link.grant(old, Grant::moq());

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
	session.link.grant(id(&set, "a"), Grant::moq());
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
	session.link.grant(id(&set, "a"), Grant::moq());
	session.refuse(id(&set, "a"), SessionError::Unauthorized);
	ok(&set);

	set.set(tokens(&["connection", "b"]));
	session.link.grant(id(&set, "b"), Grant::moq());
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
	session.link.grant(id(&set, "a"), Grant::moq());
	session.link.grant(id(&set, "b"), Grant::moq());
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
	session.link.grant(id(&set, "a"), Grant::moq());
	session.link.grant(id(&set, "b"), Grant::moq());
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
	first.link.grant(id(&set, "a"), Grant::moq());
	first.link.grant(id(&set, "b"), Grant::moq());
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
	second.link.grant(id(&set, "a"), Grant::moq());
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
	first.link.grant(id(&set, "new"), Grant::moq());
	first.lost();

	let second = dial(&set, true, false);
	assert_eq!(held(&set), ["pending"]);
	second.link.grant(id(&set, "pending"), Grant::moq());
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

/// A lone empty `jwt` is no credential, so the configured one replaces it rather than
/// appearing beside it as a duplicate the service refuses. Any other `jwt` stays.
#[test]
fn a_configured_credential_replaces_a_lone_empty_jwt() {
	for (url, expected) in [
		(
			"https://relay.example.com/room?jwt=",
			"https://relay.example.com/room?jwt=a",
		),
		(
			"https://relay.example.com/room?x=1&jwt=&y=%2F",
			"https://relay.example.com/room?x=1&y=%2F&jwt=a",
		),
		// Duplicates stay, so the service still refuses them; a lone escaped key is the lone `jwt`.
		(
			"https://relay.example.com/room?jwt=&jwt=",
			"https://relay.example.com/room?jwt=&jwt=&jwt=a",
		),
		(
			"https://relay.example.com/room?j%77t=",
			"https://relay.example.com/room?jwt=a",
		),
	] {
		let url: Url = url.parse().unwrap();
		let set = Tokens::new(tokens(&["a"]));
		let dial = set.preview(&url);
		assert_eq!(dial.token.as_deref(), Some("a"), "{url}");
		let dialed = locate(&url, "a", &crate::Versions::default());
		assert_eq!(dialed.as_str(), expected, "{url}");
	}

	let url: Url = "unix:///tmp/moq.sock?path=%2Froom%3Fjwt%3D%26x%3D1".parse().unwrap();
	let dialed = locate(&url, "a", &crate::Versions::default());
	let path = dialed
		.query_pairs()
		.find(|(k, _)| k == "path")
		.map(|(_, v)| v.into_owned());
	assert_eq!(path.as_deref(), Some("/room?x=1&jwt=a"));
}

#[test]
fn has_jwt_includes_empty_and_unix_request_queries() {
	for url in [
		"https://relay.example.com/room?jwt=",
		"https://relay.example.com/room?j%77t=caller",
		"unix:///tmp/moq.sock?path=%2Froom%3Fjwt%3Dcaller",
	] {
		assert!(has_jwt(&url.parse().unwrap()), "{url}");
	}
	assert!(!has_jwt(&"unix:///tmp/moq.sock?path=%2Froom%3Fx%3D1".parse().unwrap()));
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
	{
		let mut grant = Grant::default();
		grant.subscribe = [path.parse::<crate::Prefix>().unwrap()].into_iter().collect();
		grant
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
	let mut late = set.watch(&token("alpha"));
	let waiter = kio::Waiter::noop();
	assert!(watch.poll_changed(&waiter).is_pending());
	session.link.grant(id(&set, "beta"), room("room"));
	assert!(watch.poll_changed(&waiter).is_pending(), "woke on another token");
	session.link.grant(id(&set, "alpha"), room("room"));
	assert_eq!(late.read().grant, Some(room("room")));
	assert!(late.poll_changed(&waiter).is_pending());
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

#[test]
fn rotated_request_credential_waits_for_the_peers_verdict() {
	for accepted in [true, false] {
		let set = Tokens::new(tokens(&["old"]));
		let first = dial(&set, false, true);
		set.set(tokens(&["new"]));
		let watch = set.watch(&"new".parse().unwrap());
		assert_eq!(carried(&first.link), Some(b"new".to_vec()));
		assert!(watch.peek().verdict.is_none());
		assert!(answered(&set).is_pending());
		first.lost();
		set.set(tokens(&["new", "extra"]));
		assert!(watch.peek().verdict.is_none());
		assert!(answered(&set).is_pending());
		set.set(tokens(&["new"]));
		let next = dial_awaiting_setup(&set);
		assert!(answered(&set).is_pending());
		if accepted {
			next.accepted();
			ok(&set);
			assert!(matches!(watch.peek().verdict, Some(Ok(()))));
		} else {
			next.close(Error::Session(SessionError::Unauthorized));
			refused(&set, SessionError::Unauthorized);
			assert!(matches!(
				watch.peek().verdict,
				Some(Err(Error::Session(SessionError::Unauthorized)))
			));
		}
	}
}

#[test]
fn a_request_refusal_only_answers_its_own_rotation() {
	let set = Tokens::new(tokens(&["old"]));
	let session = dial(&set, false, true);
	set.set(tokens(&["second"]));
	let mut revision = 0;
	session.link.carried(&mut revision);
	set.set(tokens(&["third"]));
	session.link.refused_carried(revision, SessionError::Expired);
	assert!(answered(&set).is_pending());
	session.link.carried(&mut revision);
	session.link.refused_carried(revision, SessionError::Expired);
	refused(&set, SessionError::Expired);
	assert!(matches!(
		set.watch(&"third".parse().unwrap()).peek().verdict,
		Some(Err(Error::Session(SessionError::Expired)))
	));
}
