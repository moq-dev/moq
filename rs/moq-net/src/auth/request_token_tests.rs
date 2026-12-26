use super::*;
use futures_util::FutureExt;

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
				RequestGrant::new(&runtime, verdict, answer, subscribe_path(), RequestKind::Publish, None).unwrap(),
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

/// A session token's grant joins the scope rather than binding the gate: the request is
/// judged as a tokenless one would be, and the grant outlives it, so a later tokenless
/// request under it is admitted, and an update renews or narrows every request at once.
#[kio::test]
async fn a_session_token_joins_the_scope_and_outlives_its_request() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), subscribe_path(), Direction::Publish);
	assert!(!gate.allows(), "nothing granted yet");
	let verdict = gate
		.present(token(b"room", 0), None, false)
		.expect("an uncovered request waits");
	let issued = requests.next().await.unwrap().accept(subscribe_only("room"));
	gate.admit(verdict.grant().await).unwrap();
	assert!(gate.allows(), "the grant joined the scope");
	drop((gate, verdict));
	assert!(
		issued.closed().now_or_never().is_none(),
		"the request ending withdrew the session token"
	);

	let mut later = Gate::new(handle.clone(), crate::Path::from_static("room/bob"), Direction::Publish);
	assert!(later.allows(), "a tokenless request under the token is admitted");
	let mut epoch = 0;
	assert!(later.poll_denied(&kio::Waiter::noop()).is_pending());
	issued.update(subscribe_only("room/alice"));
	assert!(
		later.poll_denied(&kio::Waiter::noop()).is_ready(),
		"a narrowed grant ends what it no longer covers"
	);
	assert!(later.poll_permit(&mut epoch, &kio::Waiter::noop()).is_ready());

	// The same value again shares the standing verdict rather than verifying twice.
	let again = handle.verify_session(token(b"room", 0), None);
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending(), "verified twice");
	assert_eq!(again.grant().await.unwrap(), subscribe_only("room/alice"));
}

/// A session token only adds to the scope. A request the scope covers goes on without
/// waiting, its token verifying in the background, and that token's refusal leaves it and
/// the scope as they were; one the scope does not cover waits, and takes the refusal.
#[kio::test]
async fn a_refused_session_token_refuses_only_what_nothing_covers() {
	let handle = Link::new(true);
	handle.handle().authorize(&subscribe_only("room"));
	let mut requests = handle.handle().requests();

	let covered = Gate::new(handle.clone(), subscribe_path(), Direction::Publish);
	assert!(
		covered.present(token(b"bad", 0), None, false).is_none(),
		"a covered request waited"
	);
	requests
		.next()
		.await
		.unwrap()
		.reject(SessionError::Unauthorized, "bad token");
	assert!(covered.allows(), "the refusal narrowed the scope");

	let mut uncovered = Gate::new(handle.clone(), crate::Path::from_static("other"), Direction::Publish);
	let verdict = uncovered
		.present(token(b"bad", 0), None, false)
		.expect("an uncovered request waits");
	requests
		.next()
		.await
		.unwrap()
		.reject(SessionError::Unauthorized, "bad token");
	let refusal = uncovered.admit(verdict.grant().await).unwrap_err();
	assert_eq!(refusal.reason, "bad token");

	// A grant that still does not cover the request refuses it as a tokenless one.
	let verdict = uncovered
		.present(token(b"narrow", 0), None, false)
		.expect("an uncovered request waits");
	let _issued = requests.next().await.unwrap().accept(subscribe_only("room"));
	let refusal = uncovered.admit(verdict.grant().await).unwrap_err();
	assert_eq!(refusal.reason, "not granted");
}

/// Where nothing verifies tokens, or tokens decide nothing, a request carrying one is judged
/// as a tokenless one: it never waits, and nothing reaches an acceptor.
#[kio::test]
async fn a_token_nothing_verifies_is_judged_as_none() {
	// Limited, with no acceptor.
	let handle = Link::new(true);
	handle.handle().authorize(&subscribe_only("room"));
	let gate = Gate::new(handle.clone(), subscribe_path(), Direction::Publish);
	assert!(gate.present(token(b"jwt", 0), None, false).is_none());
	let uncovered = Gate::new(handle.clone(), crate::Path::from_static("other"), Direction::Publish);
	assert!(uncovered.present(token(b"jwt", 0), None, false).is_none());
	assert!(!uncovered.allows());

	// Never limited, with an acceptor: everything is allowed, so the token waits on nothing.
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let gate = Gate::new(handle.clone(), subscribe_path(), Direction::Publish);
	assert!(gate.present(token(b"jwt", 0), None, false).is_none());
	assert!(gate.allows());
	let _ = requests.next().await.unwrap();
}

/// The scope holds one request-carried token's grant: the newest the peer presented that
/// the acceptor granted. Granting it withdraws the one before, and one presented earlier
/// but granted later never joins. A request still carrying a replaced token, sent before
/// the rotation, shares its verdict rather than bringing it back.
#[kio::test]
async fn the_newest_request_token_replaces_older_ones() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();

	let first = handle.verify_session(token(b"first", 0), None);
	let late = handle.verify_session(token(b"late", 0), None);
	let second = handle.verify_session(token(b"second", 0), None);
	let first_issued = requests.next().await.unwrap().accept(subscribe_only("room/first"));
	let late_request = requests.next().await.unwrap();
	first.grant().await.unwrap();
	assert!(handle.allows(Direction::Publish, "room/first"));

	let second_issued = requests.next().await.unwrap().accept(subscribe_only("room/second"));
	second.grant().await.unwrap();
	assert!(handle.allows(Direction::Publish, "room/second"));
	assert!(
		!handle.allows(Direction::Publish, "room/first"),
		"the older grant stayed"
	);
	assert!(matches!(
		first_issued.closed().now_or_never(),
		Some(Error::Stream(crate::StreamError::Cancel))
	));
	first_issued.update(Grant::all());
	assert!(
		!handle.allows(Direction::Publish, "room/first"),
		"a replaced grant came back"
	);

	// Presented before the newest, granted after it.
	let late_issued = late_request.accept(subscribe_only("room/late"));
	late.grant().await.unwrap();
	assert!(
		!handle.allows(Direction::Publish, "room/late"),
		"an older token replaced a newer"
	);
	assert!(late_issued.closed().now_or_never().is_some());
	assert!(handle.allows(Direction::Publish, "room/second"));

	// A request still carrying the first token is not verified again.
	drop(first);
	let again = handle.verify_session(token(b"first", 0), None);
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending(), "verified again");
	assert!(again.grant().await.is_ok());
	assert!(handle.allows(Direction::Publish, "room/second"));
	assert!(!handle.allows(Direction::Publish, "room/first"));
	drop(second_issued);
}

/// One token verifies in the background at a time: a newer one replaces it, withdrawing it
/// even once the acceptor took it, so a peer rotating tokens on requests the scope covers
/// never queues work at the acceptor. The newer one's grant joins the scope.
#[kio::test]
async fn a_newer_background_token_withdraws_the_one_verifying() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();

	handle.verify_background(token(b"first", 0));
	let first = requests.next().await.unwrap();
	assert!(first.closed().now_or_never().is_none());
	handle.verify_background(token(b"second", 0));
	assert!(matches!(
		first.closed().now_or_never(),
		Some(Error::Stream(crate::StreamError::Cancel))
	));
	let first = first.accept(subscribe_only("room/first"));
	assert!(
		!handle.allows(Direction::Publish, "room/first"),
		"a withdrawn token joined"
	);
	drop(first);

	let _second = requests.next().await.unwrap().accept(subscribe_only("room/second"));
	assert!(handle.allows(Direction::Publish, "room/second"));
	// The same token again shares its standing verdict.
	handle.verify_background(token(b"second", 0));
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending(), "verified twice");
}

/// A check the acceptor took stays charged until it answers, even once withdrawn: newer
/// tokens wait behind it, only the newest of them, so a peer rotating tokens on covered
/// requests never has more than one check in the acceptor's hands.
#[kio::test]
async fn a_taken_background_check_holds_the_next_until_answered() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();

	handle.verify_background(token(b"first", 0));
	let first = requests.next().await.unwrap();
	handle.verify_background(token(b"second", 0));
	handle.verify_background(token(b"third", 0));
	assert!(
		first.closed().now_or_never().is_some(),
		"a newer token left the old one unwithdrawn"
	);
	assert!(
		requests.poll_next(&kio::Waiter::noop()).is_pending(),
		"a second check reached the acceptor while the first was taken"
	);

	first.reject(SessionError::Unauthorized, "late");
	let third = requests.next().await.unwrap();
	assert_eq!(third.token().as_ref(), b"third", "an older waiting token was verified");
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending(), "verified twice");
	let _third = third.accept(subscribe_only("room/third"));
	assert!(handle.allows(Direction::Publish, "room/third"));
}

/// A token waiting behind a taken check keeps its place in presentation order, so a token
/// a request presented after it, granted first, is never replaced by it.
#[kio::test]
async fn a_waiting_token_keeps_its_presentation_order() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();

	handle.verify_background(token(b"first", 0));
	let first = requests.next().await.unwrap();
	handle.verify_background(token(b"older", 0));
	let _newer = handle.verify_session(token(b"newer", 0), None);
	let newer = requests.next().await.unwrap();
	assert_eq!(newer.token().as_ref(), b"newer");
	let _newer = newer.accept(subscribe_only("room/newer"));

	first.reject(SessionError::Unauthorized, "late");
	let older = requests.next().await.unwrap();
	assert_eq!(older.token().as_ref(), b"older");
	let _older = older.accept(subscribe_only("room/older"));
	assert!(
		handle.allows(Direction::Publish, "room/newer"),
		"a token presented earlier replaced a newer one"
	);
	assert!(!handle.allows(Direction::Publish, "room/older"));
}

/// A late request carrying an answered token leaves the newer one verifying: the old
/// token's grant needs no slot, so it never withdraws the rotation in flight.
#[kio::test]
async fn an_answered_token_leaves_the_one_verifying() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let mut requests = handle.handle().requests();

	handle.verify_background(token(b"old", 0));
	let _old = requests.next().await.unwrap().accept(subscribe_only("room/old"));
	handle.verify_background(token(b"new", 0));
	let new = requests.next().await.unwrap();
	handle.verify_background(token(b"old", 0));
	assert!(
		new.closed().now_or_never().is_none(),
		"a late old token withdrew the new one"
	);
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending(), "verified twice");
	let _new = new.accept(subscribe_only("room/new"));
	assert!(handle.allows(Direction::Publish, "room/new"));
}

/// The session closing ends every session token it holds, so the acceptor lets go.
#[kio::test]
async fn a_session_token_ends_with_its_session() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let verdict = handle.verify_session(token(b"jwt", 0), None);
	let issued = requests.next().await.unwrap().accept(Grant::all());
	drop(verdict);
	handle.close(Error::Stream(crate::StreamError::Cancel));
	assert!(matches!(
		issued.closed().await,
		Error::Stream(crate::StreamError::Cancel)
	));
}

/// A gate bound to a route token reports the token ending as a permit that allows nothing,
/// so a caller reading permits alone stops too.
#[kio::test]
async fn a_bound_token_ending_is_a_new_permit() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::all());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), crate::Path::from_static("room"), Direction::Subscribe);
	let verdict = gate.verify(token(b"room", 0), None);
	let issued = requests.next().await.unwrap().accept(publish_only("room"));
	let answer = verdict.grant().await;
	let bound = RequestGrant::new(
		&runtime,
		verdict,
		answer,
		crate::Path::from_static("room"),
		RequestKind::PublishNamespace,
		None,
	)
	.unwrap();
	gate.bind(bound);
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

/// A gate its route token bound verifies another token as that grant's renewal: one the
/// acceptor granted takes over, rather than the old grant lapsing before it is applied.
#[kio::test]
async fn a_bound_gate_hands_over_to_a_granted_replacement() {
	let runtime = crate::clock::sim();
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::all());
	let mut requests = handle.handle().requests();
	let mut gate = Gate::new(handle.clone(), crate::Path::from_static("room"), Direction::Subscribe);
	let verdict = gate.verify(token(b"jwt", 0), None);
	let _issued = requests.next().await.unwrap().accept(grant_in(60));
	let answer = verdict.grant().await;
	let bound = RequestGrant::new(
		&runtime,
		verdict,
		answer,
		crate::Path::from_static("room"),
		RequestKind::PublishNamespace,
		None,
	)
	.unwrap();
	gate.bind(bound.clone());

	let renewal = gate.verify(token(b"jwt2", 0), None);
	let _issued2 = requests.next().await.unwrap().accept(grant_in(600));
	kio::clock::sleep(Duration::from_secs(61)).await;
	let pending = kio::wait(|waiter| Poll::Ready(gate.poll_token_ended(waiter).is_pending())).await;
	assert!(pending, "the old grant lapsed ahead of its granted replacement");

	let answer = renewal.grant().await;
	bound.renew(renewal, answer).unwrap();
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
	{
		let mut grant = Grant::default();
		grant.publish = Prefixes::new();
		grant.subscribe = crate::Prefix::try_from(prefix).unwrap().into();
		grant.expires = None;
		grant
	}
}

fn publish_only(prefix: &str) -> Grant {
	{
		let mut grant = Grant::default();
		grant.publish = crate::Prefix::try_from(prefix).unwrap().into();
		grant.subscribe = Prefixes::new();
		grant.expires = None;
		grant
	}
}

/// The session's scope is the connection credential's grant and every grant issued to a
/// session token: an AUTH token, or a token a moq-transport read or discovery carried. A
/// route token on one PUBLISH_NAMESPACE or PUBLISH never widens what other requests may do.
#[kio::test]
async fn the_scope_is_session_tokens_only() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	handle.handle().authorize(&subscribe_only("room/alice"));
	assert!(!handle.allows(Direction::Publish, "room/bob"));

	// A route token admits its request, and nothing else.
	let verdict = handle.verify_request(token(b"route", 0), None);
	let _route = requests.next().await.unwrap().accept(subscribe_only("room/bob"));
	verdict.grant().await.expect("granted");
	assert!(
		!handle.allows(Direction::Publish, "room/bob"),
		"a route token widened the scope"
	);

	// A session token on a request joins the scope, and outlives the verdict that read it.
	let verdict = handle.verify_session(token(b"session", 0), None);
	let session = requests.next().await.unwrap().accept(subscribe_only("room/erin"));
	verdict.grant().await.expect("granted");
	drop(verdict);
	assert!(handle.allows(Direction::Publish, "room/erin"));
	session.revoke(SessionError::Expired, "expired");
	assert!(
		!handle.allows(Direction::Publish, "room/erin"),
		"a revoked session token stayed in the scope"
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
	{
		let mut grant = Grant::default();
		grant.publish = Prefixes::all();
		grant.subscribe = Prefixes::all();
		grant.expires = kio::clock::wall().checked_add(Duration::from_secs(secs));
		grant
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
		RequestKind::Publish,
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
	let expired = || {
		let mut grant = grant_in(0);
		grant.expires = Some(kio::clock::wall());
		grant
	};

	let verdict = handle.verify_request(token(b"old", 0), None);
	let _issued = requests.next().await.unwrap().accept(expired());
	let answered = verdict.grant().await;
	let refused = RequestGrant::new(
		&runtime,
		verdict,
		answered,
		subscribe_path(),
		RequestKind::Publish,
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
		RequestKind::Publish,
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
		RequestKind::Publish,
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
		RequestKind::Publish,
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
		RequestKind::Publish,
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
		RequestKind::Publish,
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
		RequestKind::Publish,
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
	let read_only = {
		let mut grant = Grant::default();
		grant.publish = Prefixes::new();
		grant.subscribe = Prefixes::all();
		grant.expires = None;
		grant
	};
	let write_only = {
		let mut grant = Grant::default();
		grant.publish = Prefixes::all();
		grant.subscribe = Prefixes::new();
		grant.expires = None;
		grant
	};
	assert!(RequestKind::Publish.covers(&write_only, "room"));
	assert!(!RequestKind::Publish.covers(&read_only, "room"));
	assert!(RequestKind::PublishNamespace.covers(&write_only, "room"));
	assert!(!RequestKind::PublishNamespace.covers(&read_only, "room"));
}

/// An announce routes its whole namespace, which the prefix naming it covers, and a
/// namespace beneath it too, but not one above it or beside it.
#[test]
fn an_announce_needs_its_whole_subtree() {
	let room = {
		let mut grant = Grant::default();
		grant.publish = crate::Prefix::try_from("room").unwrap().into();
		grant.subscribe = Prefixes::new();
		grant.expires = None;
		grant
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
		RequestKind::Publish,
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
