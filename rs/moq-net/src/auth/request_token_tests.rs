use super::*;
use futures::FutureExt;

fn token(value: &[u8], kind: u64) -> crate::setup::Token {
	crate::setup::Token {
		kind,
		value: value.to_vec(),
	}
}

fn subscribe_path() -> crate::Path {
	crate::Path::from_static("room/alice")
}

/// A request token reaches the app's acceptor like any other token, and the grant the
/// app answers is what the verdict resolves to.
#[kio::test]
async fn a_request_token_reaches_the_acceptor() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);

	let request = requests.next().await.expect("a request");
	assert_eq!(request.token().as_ref(), b"jwt");
	let _issued = request.accept(Grant::all());

	let grant = verdict.grant().await.expect("granted");
	assert!(grant.publish.matches("room/alice"));
}

#[kio::test]
async fn naming_requests_share_verification_and_withdraw_together() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let first = handle.verify_request(token(b"shared", 0), None);
	let second = handle.verify_request(token(b"shared", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending());
	first.grant().await.unwrap();
	second.grant().await.unwrap();
	drop(first);
	assert!(issued.closed().now_or_never().is_none());
	drop(second);
	assert!(matches!(
		issued.closed().await,
		Error::Stream(crate::StreamError::Cancel)
	));
	let later = handle.verify_request(token(b"shared", 0), None);
	let _issued = requests.next().await.unwrap().accept(Grant::default());
	assert_eq!(later.grant().await.unwrap(), Grant::default());
}

/// A request naming a token whose grant the acceptor already dropped verifies it again,
/// rather than sharing the finished verdict with a naming request still on its way out.
#[kio::test]
async fn a_token_the_acceptor_dropped_verifies_again() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let first = handle.verify_request(token(b"shared", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	first.grant().await.unwrap();
	drop(issued);
	let later = handle.verify_request(token(b"shared", 0), None);
	let _issued = requests.next().await.unwrap().accept(Grant::default());
	assert_eq!(later.grant().await.unwrap(), Grant::default());
	drop(first);
	let again = handle.verify_request(token(b"shared", 0), None);
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"the live verdict is shared"
	);
	assert_eq!(again.grant().await.unwrap(), Grant::default());
}

#[kio::test]
async fn every_naming_request_observes_updates_revocation_and_expiry() {
	for revoke in [false, true] {
		let runtime = crate::clock::sim();
		let handle = Link::new(true);
		let mut requests = handle.handle().requests();
		let first = handle.verify_request(token(b"shared", 0), None);
		let second = handle.verify_request(token(b"shared", 0), None);
		let issued = requests.next().await.unwrap().accept(grant_in(60));
		let mut grants = Vec::new();
		for verdict in [first, second] {
			let answer = verdict.grant().await;
			grants.push(
				RequestGrant::new(
					&runtime,
					verdict,
					answer,
					subscribe_path(),
					RequestKind::Subscribe,
					None,
				)
				.unwrap(),
			);
		}
		issued.update(grant_in(30));
		for grant in &grants {
			assert!(grant.poll_ended(&kio::Waiter::noop()).is_pending());
			assert_eq!(grant.grant(), grant_in(30));
		}
		if revoke {
			issued.revoke(SessionError::Unauthorized, "revoked");
		} else {
			kio::clock::sleep(Duration::from_secs(30)).await;
		}
		for grant in grants {
			let Poll::Ready(refusal) = grant.poll_ended(&kio::Waiter::noop()) else {
				panic!("token stayed live");
			};
			if revoke {
				assert_eq!(refusal.reason, "revoked");
			} else {
				assert!(matches!(refusal.error, Error::Expired));
			}
		}
	}
}

#[kio::test]
async fn discovery_uses_its_token_alone() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::all());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), crate::Path::default(), Direction::Publish).discovery();
	let verdict = gate.verify(token(b"room", 0), None);
	let issued = requests.next().await.unwrap().accept(subscribe_only("room"));
	let answer = verdict.grant().await;
	gate.admit(&runtime, (verdict, answer)).unwrap();
	let mut epoch = 0;
	let Poll::Ready(permit) = gate.poll_permit(&mut epoch, &kio::Waiter::noop()) else {
		panic!("no initial permit");
	};
	assert!(permit.matches("room/alice"));
	assert!(!permit.matches("elsewhere"));
	issued.update(subscribe_only("room/bob"));
	let Poll::Ready(permit) = gate.poll_permit(&mut epoch, &kio::Waiter::noop()) else {
		panic!("update missed");
	};
	assert!(permit.matches("room/bob"));
	assert!(!permit.matches("room/alice"));
	drop(gate);
	assert!(matches!(
		issued.closed().await,
		Error::Stream(crate::StreamError::Cancel)
	));
}

/// A gate bound to a token reports the token ending as a permit that allows nothing, so a
/// caller reading permits alone stops too.
#[kio::test]
async fn a_bound_token_ending_is_a_new_permit() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::all());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), crate::Path::default(), Direction::Publish).discovery();
	let verdict = gate.verify(token(b"room", 0), None);
	let issued = requests.next().await.unwrap().accept(subscribe_only("room"));
	let answer = verdict.grant().await;
	gate.admit(&runtime, (verdict, answer)).unwrap();
	let mut epoch = 0;
	let Poll::Ready(permit) = gate.poll_permit(&mut epoch, &kio::Waiter::noop()) else {
		panic!("no initial permit");
	};
	assert!(permit.matches("room/alice"));
	issued.revoke(SessionError::Unauthorized, "revoked");
	let Poll::Ready(permit) = gate.poll_permit(&mut epoch, &kio::Waiter::noop()) else {
		panic!("the token's end went unreported");
	};
	assert!(!permit.matches("room/alice"));
	assert!(gate.poll_permit(&mut epoch, &kio::Waiter::noop()).is_pending());
}

/// A gate its token bound verifies another token as that grant's renewal: one the acceptor
/// granted takes over, rather than the old grant lapsing before the gate admits it.
#[kio::test]
async fn a_bound_gate_hands_over_to_a_granted_replacement() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::all());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), crate::Path::default(), Direction::Publish).discovery();
	let verdict = gate.verify(token(b"jwt", 0), None);
	let _issued = requests.next().await.unwrap().accept(grant_in(60));
	let answer = verdict.grant().await;
	gate.admit(&runtime, (verdict, answer)).unwrap();

	let renewal = gate.verify(token(b"jwt2", 0), None);
	let _issued2 = requests.next().await.unwrap().accept(grant_in(600));
	kio::clock::sleep(Duration::from_secs(61)).await;
	let pending = kio::wait(|waiter| Poll::Ready(gate.poll_token_ended(waiter).is_pending())).await;
	assert!(pending, "the old grant lapsed ahead of its granted replacement");

	let answer = renewal.grant().await;
	gate.admit(&runtime, (renewal, answer)).unwrap();
	let pending = kio::wait(|waiter| Poll::Ready(gate.poll_token_ended(waiter).is_pending())).await;
	assert!(pending, "the replacement holds the gate");
}

/// Naming and releasing a request token touches nothing the session's permits watch, so
/// it wakes none of the requests waiting on them: a session with many announces would
/// otherwise poll every one for each token.
#[kio::test]
async fn request_tokens_do_not_wake_permit_waiters() {
	struct Woken(std::sync::atomic::AtomicBool);
	impl std::task::Wake for Woken {
		fn wake(self: std::sync::Arc<Self>) {
			self.0.store(true, std::sync::atomic::Ordering::SeqCst);
		}
	}
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let first = handle.verify_request(token(b"warm", 0), None);
	let _first = requests.next().await.unwrap().accept(Grant::all());
	first.grant().await.unwrap();

	let woken = std::sync::Arc::new(Woken(Default::default()));
	let waiter = kio::Waiter::new(std::task::Waker::from(woken.clone()));
	let mut epoch = 0;
	while handle.poll_permit(Direction::Publish, &mut epoch, &waiter).is_ready() {}
	let second = handle.verify_request(token(b"shared", 0), None);
	let third = handle.verify_request(token(b"shared", 0), None);
	drop((second, third));
	assert!(
		!woken.0.load(std::sync::atomic::Ordering::SeqCst),
		"a request token woke the permit waiters"
	);
}

#[kio::test]
async fn request_tokens_are_scoped_to_one_session_on_a_shared_handle() {
	let handle = Handle::new();
	let first = Link::attach(&handle, false, true).unwrap();
	let mut requests = handle.requests();
	let verdict = first.verify_request(token(b"token", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	verdict.grant().await.unwrap();
	first.close(Error::Stream(crate::StreamError::Cancel));
	let second = Link::attach(&handle, false, true).unwrap();
	let next = second.verify_request(token(b"token", 0), None);
	let _next = requests.next().await.unwrap().accept(Grant::default());
	assert_eq!(next.grant().await.unwrap(), Grant::default());
	assert!(matches!(
		issued.closed().await,
		Error::Stream(crate::StreamError::Cancel)
	));
}

/// An AUTH token has no type, so a request token of any type but out-of-band cannot reach
/// the acceptor as one: it is unsupported, never handed over as if it were a plain token.
#[kio::test]
async fn a_typed_request_token_is_unsupported() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"cat", 1), None);
	let err = verdict.grant().await.expect_err("a typed token");
	assert!(
		matches!(err.error, Error::Stream(crate::StreamError::NotSupported)),
		"{err:?}"
	);
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"nothing reached the acceptor"
	);
}

/// An empty request token is refused before the acceptor, which would read it as the
/// connection's own credential.
#[test]
fn an_empty_request_token_is_unsupported() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"", crate::setup::Token::OUT_OF_BAND), None);
	assert!(matches!(
		verdict.poll_grant(&kio::Waiter::noop()),
		Poll::Ready(Err(Refusal {
			error: Error::Stream(crate::StreamError::NotSupported),
			..
		}))
	));
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"nothing reached the acceptor"
	);
}

/// A request-borne token is verified without AUTH: it rides the request message, so
/// `requests()` stays live on a session that speaks no AUTH, as on moq-transport.
#[kio::test]
async fn a_request_token_is_verified_without_the_auth_stream() {
	let handle = Link::new(false);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let request = requests.next().await.expect("a request reaches the acceptor");
	let _issued = request.accept(Grant::all());
	assert!(
		verdict.grant().await.expect("granted").publish.matches("room/alice"),
		"admitted without AUTH"
	);
}

/// With no `requests()` consumer, a request token cannot be verified in band, so the verdict
/// is Unsupported and the caller refuses the request NOT_SUPPORTED.
#[kio::test]
async fn no_consumer_refuses_a_request_token_as_unsupported() {
	let handle = Link::new(true);
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let err = verdict.grant().await.expect_err("no verifier");
	assert!(
		matches!(err.error, Error::Stream(crate::StreamError::NotSupported)),
		"{err:?}"
	);
}

/// A refused request token resolves to the refusal, which the caller sends the peer as
/// UNAUTHORIZED.
#[kio::test]
async fn a_refused_request_token_is_unauthorized() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	requests.next().await.unwrap().reject(SessionError::Unauthorized, "no");
	let err = verdict.grant().await.expect_err("refused");
	assert!(
		matches!(err.error, Error::Session(SessionError::Unauthorized)),
		"{err:?}"
	);
}

/// A grant the acceptor revoked, dropped or replaced before the verdict was read is admitted
/// as it stands now, never as first issued.
#[kio::test]
async fn a_grant_ended_before_admission_is_refused() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();

	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	issued.revoke(SessionError::Unauthorized, "revoked");
	let err = verdict.grant().await.expect_err("revoked before admission");
	assert_eq!(err.reason, "revoked");
	drop(verdict);

	let verdict = handle.verify_request(token(b"jwt", 0), None);
	drop(requests.next().await.unwrap().accept(Grant::all()));
	let err = verdict.grant().await.expect_err("dropped before admission");
	assert!(
		matches!(err.error, Error::Session(SessionError::Unauthorized)),
		"{err:?}"
	);
	drop(verdict);

	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	issued.update(Grant::default());
	let grant = verdict.grant().await.expect("still granted");
	assert!(
		!grant.publish.matches("room/alice"),
		"the replacement is what is admitted"
	);
}

/// The grant lives exactly as long as the request: dropping the verdict ends the
/// acceptor's issued grant, so it never outlives the request nor joins the union.
#[kio::test]
async fn dropping_the_verdict_ends_the_grant() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	verdict.grant().await.expect("granted");
	drop(verdict);
	let err = issued.closed().await;
	assert!(matches!(err, Error::Stream(crate::StreamError::Cancel)), "{err:?}");
}

/// A request token never joins the session union: the union stays what the connection
/// credential earned, not what a request token granted.
#[kio::test]
async fn a_request_token_never_joins_the_union() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let _issued = requests.next().await.unwrap().accept(Grant::all());
	verdict.grant().await.expect("granted");
	// The union only reflects tokens presented on this side (none here), never a
	// request token the acceptor answered.
	assert_eq!(
		handle.handle().grant().peek(),
		None,
		"a request token must not widen the union"
	);
}

fn subscribe_only(prefix: &str) -> Grant {
	Grant {
		publish: Prefixes::new(),
		subscribe: crate::Prefix::try_from(prefix).unwrap().into(),
		expires: None,
	}
}

/// The session's scope for unnamed requests is the connection credential's grant and every
/// grant issued to an AUTH token, and nothing a request token earned: a token on one
/// request never widens what tokenless requests may do.
#[kio::test]
async fn the_scope_is_session_tokens_only() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	handle.handle().authorize(&subscribe_only("room/alice"));
	assert!(!handle.allows(Direction::Publish, "room/bob"));

	// A token on a request admits that request, and nothing else.
	let verdict = handle.verify_request(token(b"request", 0), None);
	let _request = requests.next().await.unwrap().accept(subscribe_only("room/bob"));
	verdict.grant().await.expect("granted");
	assert!(
		!handle.allows(Direction::Publish, "room/bob"),
		"a request token widened the scope"
	);

	// An AUTH token joins the scope while its grant stands.
	let serving = Serving::new(handle.clone());
	requests
		.queue
		.push(Request::new(Bytes::from_static(b"auth"), serving.issue.clone()));
	let issued = requests.next().await.unwrap().accept(subscribe_only("room/carol"));
	assert!(handle.allows(Direction::Publish, "room/carol"));
	assert!(
		handle.allows(Direction::Publish, "room/alice"),
		"the connection grant still stands"
	);

	issued.update(subscribe_only("room/dave"));
	assert!(
		!handle.allows(Direction::Publish, "room/carol"),
		"the update replaced it"
	);
	assert!(handle.allows(Direction::Publish, "room/dave"));

	// Withdrawn by the peer, the grant leaves the scope, and a late update cannot bring it back.
	serving.end(Error::Stream(crate::StreamError::Cancel));
	assert!(!handle.allows(Direction::Publish, "room/dave"));
	issued.update(subscribe_only("room/dave"));
	assert!(
		!handle.allows(Direction::Publish, "room/dave"),
		"a withdrawn token rejoined the scope"
	);
}

/// Revoking or dropping an AUTH token's grant takes it out of the scope.
#[kio::test]
async fn an_ended_auth_grant_leaves_the_scope() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	handle.handle().authorize(&Grant::default());
	for revoke in [true, false] {
		let serving = Serving::new(handle.clone());
		requests
			.queue
			.push(Request::new(Bytes::from_static(b"auth"), serving.issue.clone()));
		let issued = requests.next().await.unwrap().accept(subscribe_only("room"));
		assert!(handle.allows(Direction::Publish, "room/alice"));
		match revoke {
			true => issued.revoke(SessionError::Unauthorized, "revoked"),
			false => drop(issued),
		}
		assert!(!handle.allows(Direction::Publish, "room/alice"), "revoke={revoke}");
	}
}

/// A session never authorized is bound by its origin handles alone, whatever its AUTH
/// tokens were granted: the scope only exists once the connection credential has a grant.
#[kio::test]
async fn an_unauthorized_session_has_no_scope() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let serving = Serving::new(handle.clone());
	requests
		.queue
		.push(Request::new(Bytes::from_static(b"auth"), serving.issue.clone()));
	let _issued = requests.next().await.unwrap().accept(subscribe_only("room"));
	assert!(handle.allows(Direction::Publish, "other"));
}

use std::time::Duration;

fn grant_in(secs: u64) -> Grant {
	Grant {
		publish: Prefixes::new(),
		subscribe: Prefixes::all(),
		expires: kio::clock::wall().checked_add(Duration::from_secs(secs)),
	}
}

/// The request grant carries the acceptor's expiry, which is the deadline it lapses at.
#[kio::test]
async fn a_request_grant_has_the_acceptors_expiry() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let grant = grant_in(60);
	let expires = grant.expires;
	let _issued = requests.next().await.unwrap().accept(grant);
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();
	assert_eq!(request_grant.grant().expires, expires);
	assert!(expires.is_some());
}

/// A grant that has already expired never admits the request or renews it, even for the
/// moment before its deadline would fire.
#[kio::test]
async fn an_already_expired_grant_is_refused() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let expired = || Grant {
		expires: Some(kio::clock::wall()),
		..grant_in(0)
	};

	let verdict = handle.verify_request(token(b"old", 0), None);
	let _issued = requests.next().await.unwrap().accept(expired());
	let answered = verdict.grant().await;
	let refused = RequestGrant::new(
		&runtime,
		verdict,
		answered,
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	);
	assert!(
		matches!(&refused, Err(refusal) if matches!(refusal.error, Error::Stream(crate::StreamError::Unauthorized))),
		"an expired grant admits nothing"
	);

	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let _issued = requests.next().await.unwrap().accept(grant_in(60));
	let answered = verdict.grant().await;
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		answered,
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();
	let renewal = handle.verify_request(token(b"old2", 0), None);
	let _issued = requests.next().await.unwrap().accept(expired());
	let renewed = renewal.grant().await;
	assert!(
		request_grant.renew(renewal, renewed).is_err(),
		"an expired grant renews nothing"
	);
}

/// With no accepted renewal, the deadline ends the request as Expired, and the
/// session is not closed by it.
#[kio::test]
async fn the_deadline_expires_the_request_without_renewal() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	// Held for the request's life, so only the deadline (not a drop) ends it.
	let _issued = requests.next().await.unwrap().accept(grant_in(60));
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();

	let err = kio::wait(|waiter| request_grant.poll_ended(waiter)).await.error;
	assert!(matches!(err, Error::Expired), "{err:?}");
	assert_eq!(handle.handle().grant().peek(), None, "the session grant is untouched");
}

/// An extension the acceptor sent before the old expiry keeps the request, even when the
/// request reads it only after that expiry passed.
#[kio::test]
async fn an_extension_read_after_the_old_expiry_keeps_the_request() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(grant_in(60));
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();
	let pending = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter).is_pending())).await;
	assert!(pending, "the first grant stands");

	// Extended before the old expiry, and read only after it.
	let extended = grant_in(600);
	let expires = extended.expires;
	issued.update(extended);
	kio::clock::sleep(Duration::from_secs(61)).await;

	let pending = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter).is_pending())).await;
	assert!(pending, "the old expiry ended a request its acceptor had extended");
	assert_eq!(request_grant.grant().expires, expires);

	// The extension's own expiry still ends it.
	kio::clock::sleep(Duration::from_secs(600)).await;
	let ended = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter))).await;
	assert!(matches!(ended, Poll::Ready(refusal) if matches!(refusal.error, Error::Expired)));
}

/// A renewal the acceptor granted before the old deadline lapsed keeps the request, even
/// when the serve loop applies it only after the deadline.
#[kio::test]
async fn a_granted_renewal_outlives_the_old_deadline() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let _issued = requests.next().await.unwrap().accept(grant_in(60));
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();

	let renewal = request_grant.verify_renewal(&handle, token(b"jwt2", 0));
	let second = grant_in(600);
	let second_expires = second.expires;
	let _issued2 = requests.next().await.unwrap().accept(second);
	kio::clock::sleep(Duration::from_secs(61)).await;

	let pending = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter).is_pending())).await;
	assert!(pending, "the lapsed deadline ended a request whose renewal was granted");

	let renewed = renewal.grant().await;
	assert!(request_grant.renew(renewal, renewed).is_ok());
	assert_eq!(request_grant.grant().expires, second_expires);
	let pending = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter).is_pending())).await;
	assert!(pending, "the renewal holds the request");
}

/// A refused renewal verdict is not applied: the request grant it already holds stands
/// untouched and ends only when its own deadline lapses. The serve loops end the request on
/// a refusal separately (a refused renewal ends only that request); this covers only that
/// the grant object is not mutated.
#[kio::test]
async fn a_refused_renewal_leaves_the_grant() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let first = grant_in(60);
	let first_expires = first.expires;
	let _issued = requests.next().await.unwrap().accept(first);
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();

	// The renewal token is refused, so it renews nothing and the old grant is untouched.
	let renewal = handle.verify_request(token(b"bad", 0), None);
	requests
		.next()
		.await
		.unwrap()
		.reject(SessionError::Unauthorized, "bad token");
	let refused = renewal.grant().await;
	assert!(
		matches!(&refused, Err(refusal) if matches!(refusal.error, Error::Session(SessionError::Unauthorized)) && refusal.reason == "bad token"),
		"the acceptor's code and reason reach the caller: {refused:?}"
	);
	assert!(
		request_grant.renew(renewal, refused).is_err(),
		"a refusal does not renew"
	);

	// The old grant still stands with its original expiry, and the request ends only
	// when that lapses.
	assert_eq!(request_grant.grant().expires, first_expires);
	let err = kio::wait(|waiter| request_grant.poll_ended(waiter)).await.error;
	assert!(matches!(err, Error::Expired), "{err:?}");
}

/// An acceptor-side update that no longer covers the request ends it, even when the
/// replacement has no expiry to lapse at; one that still covers it is folded in.
#[kio::test]
async fn an_update_that_stops_covering_ends_the_request() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();

	// A covering update (everything, still unexpiring) leaves the request standing.
	issued.update(Grant::all());
	let pending = kio::wait(|waiter| Poll::Ready(request_grant.poll_ended(waiter).is_pending())).await;
	assert!(pending, "a covering update keeps the request");

	issued.update(Grant::default());
	let err = kio::clock::timeout(
		Duration::from_secs(1),
		kio::wait(|waiter| request_grant.poll_ended(waiter)),
	)
	.await
	.expect("an uncovering update must end the request")
	.error;
	assert!(
		matches!(err, Error::Stream(crate::StreamError::Unauthorized)),
		"{err:?}"
	);
}

/// The grant is the presenting peer's: a read is covered by `subscribe`, an announce by
/// `publish`, never the other way around.
#[test]
fn request_coverage_is_from_the_presenters_side() {
	let read_only = Grant {
		publish: Prefixes::new(),
		subscribe: Prefixes::all(),
		expires: None,
	};
	let write_only = Grant {
		publish: Prefixes::all(),
		subscribe: Prefixes::new(),
		expires: None,
	};
	assert!(RequestKind::Subscribe.covers(&read_only, "room"));
	assert!(!RequestKind::Subscribe.covers(&write_only, "room"));
	assert!(RequestKind::PublishNamespace.covers(&write_only, "room"));
	assert!(!RequestKind::PublishNamespace.covers(&read_only, "room"));
}

/// An announce routes its whole namespace, which the prefix naming it covers, and a
/// namespace beneath it too, but not one above it or beside it.
#[test]
fn an_announce_needs_its_whole_subtree() {
	let room = Grant {
		publish: crate::Prefix::try_from("room").unwrap().into(),
		subscribe: Prefixes::new(),
		expires: None,
	};
	assert!(RequestKind::PublishNamespace.covers(&room, "room"));
	assert!(RequestKind::PublishNamespace.covers(&room, "room/cam"));
	assert!(!RequestKind::PublishNamespace.covers(&room, ""));
	assert!(!RequestKind::PublishNamespace.covers(&room, "other"));
	assert!(!RequestKind::PublishNamespace.covers(&room, "roomy"));
	// A path no prefix can spell is still covered by the prefix above it.
	assert!(RequestKind::PublishNamespace.covers(&room, "room/cam-*"));
}

/// An acceptor-side revoke ends the request before the deadline, and does not close the
/// session.
#[kio::test]
async fn an_acceptor_revoke_ends_the_request() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_request(token(b"jwt", 0), None);
	// A grant that never expires, so only the revoke can end the request.
	let issued = requests.next().await.unwrap().accept(Grant::all());
	let answered = verdict.grant().await.unwrap();
	let request_grant = RequestGrant::new(
		&runtime,
		verdict,
		Ok(answered),
		subscribe_path(),
		RequestKind::Subscribe,
		None,
	)
	.unwrap();

	issued.revoke(SessionError::Unauthorized, "revoked");
	let refusal = kio::wait(|waiter| request_grant.poll_ended(waiter)).await;
	assert!(
		matches!(refusal.error, Error::Session(SessionError::Unauthorized)),
		"{refusal:?}"
	);
	assert_eq!(refusal.reason, "revoked", "the acceptor's reason is kept");
	assert_eq!(handle.handle().grant().peek(), None, "the session grant is untouched");
}
