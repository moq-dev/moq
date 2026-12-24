use super::*;

#[kio::test]
async fn a_request_waits_for_an_unanswered_token() {
	let handle = Link::new(true);
	let setup = handle.present(Bytes::new(), true).unwrap();
	handle.grant(setup.presented.id, Grant::default());
	let token = handle.present(Bytes::from_static(b"new"), false).unwrap();
	let mut gate = Gate::new(handle.clone(), crate::Path::from_static("room"), Direction::Subscribe);
	let waiter = kio::Waiter::noop();
	assert!(
		gate.poll_ready(&waiter).is_pending(),
		"request refused before token answered"
	);
	handle.grant(token.presented.id, Grant::moq());
	assert!(gate.poll_ready(&waiter).is_ready());
	assert!(gate.poll_denied(&waiter).is_pending());
}

/// A token waiting out a transient refusal is unanswered, so a publication it might
/// cover waits for the retry instead of being judged unauthorized.
#[test]
fn a_retrying_token_holds_a_publication() {
	let handle = Link::new(true);
	let _token = handle.present(Bytes::from_static(b"jwt"), false).unwrap();
	let id = opened(&handle);
	handle.refused(id, true);
	let busy = Error::Session(SessionError::TooManyRequests);
	assert_eq!(handle.retry(id, &busy), Some(RETRY_INITIAL));

	let mut gate = Gate::new(handle.clone(), crate::Path::from_static("room"), Direction::Publish);
	let waiter = kio::Waiter::noop();
	assert!(
		gate.poll_ready(&waiter).is_pending(),
		"judged before the retry answered"
	);
	handle.reopen(id).unwrap();
	handle.grant(id, Grant::moq());
	assert!(gate.poll_ready(&waiter).is_ready());
	assert!(handle.within_grant(Direction::Publish, "room"));
}

/// A route withdrawn while its request waits on a token ends the wait, and the request
/// is refused against the union as it stands.
#[test]
fn a_withdrawn_route_ends_the_wait() {
	let handle = Link::new(true);
	let setup = handle.present(Bytes::new(), true).unwrap();
	handle.grant(setup.presented.id, Grant::default());
	let _unanswered = handle.present(Bytes::from_static(b"new"), false).unwrap();
	let route = kio::Producer::<()>::default();
	let mut gate = Gate::announced(
		handle,
		crate::Path::from_static("room"),
		Direction::Subscribe,
		route.consume(),
	);
	let waiter = kio::Waiter::noop();
	assert!(gate.poll_ready(&waiter).is_pending(), "waits while the route stands");
	drop(route);
	assert!(gate.poll_ready(&waiter).is_ready(), "a withdrawn route kept the wait");
	assert!(gate.poll_denied(&waiter).is_ready());
}

#[test]
fn an_empty_token_never_holds_a_request() {
	let handle = Link::new(true);
	let _setup = handle.present(Bytes::new(), true).unwrap();
	let mut gate = Gate::new(handle, crate::Path::from_static("room"), Direction::Subscribe);
	assert!(gate.poll_ready(&kio::Waiter::noop()).is_ready());
}

#[test]
fn a_covered_request_never_waits_for_an_unanswered_token() {
	let handle = Link::new(true);
	let first = handle.present(Bytes::from_static(b"first"), false).unwrap();
	handle.grant(first.presented.id, Grant::moq());
	let _unanswered = handle.present(Bytes::from_static(b"renewal"), false).unwrap();
	let mut gate = Gate::new(handle, crate::Path::from_static("room"), Direction::Subscribe);
	assert!(gate.poll_ready(&kio::Waiter::noop()).is_ready());
}

#[test]
fn an_auth_ok_is_queued_after_its_scope_widens() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let serving = Serving::new(handle.clone());
	let request = Request::new(Bytes::from_static(b"token"), serving.issue.clone());
	let _issued = request.accept(Grant::all());
	let issue = serving.issue.read();
	assert!(matches!(issue.outbox.front(), Some(Reply::Grant(_))));
	assert!(handle.within_limit(Direction::Subscribe, "room"));
}

/// A grant the driver refuses to send, as one too large to encode, leaves the scope with
/// the AUTH_ERROR that replaces it.
#[test]
fn a_refused_grant_leaves_the_scope() {
	let handle = Link::new(true);
	handle.handle().authorize(&Grant::default());
	let serving = Serving::new(handle.clone());
	let request = Request::new(Bytes::from_static(b"token"), serving.issue.clone());
	let issued = request.accept(grant(&["room"], &[]));
	assert!(handle.allows(Direction::Subscribe, "room"));
	serving.issue.lock().refused();
	assert!(
		!handle.allows(Direction::Subscribe, "room"),
		"the refused grant still admits"
	);
	issued.update(grant(&["room"], &[]));
	assert!(
		!handle.allows(Direction::Subscribe, "room"),
		"an update revived the refused grant"
	);
}

/// Grants issued while the peer withholds the stream's credit replace the one still
/// queued, and a revocation replaces it too.
#[test]
fn a_blocked_stream_queues_one_grant() {
	let handle = Link::new(true);
	let serving = Serving::new(handle.clone());
	let request = Request::new(Bytes::from_static(b"token"), serving.issue.clone());
	let issued = request.accept(grant(&["0"], &[]));
	for i in 1..100 {
		issued.update(grant(&[&i.to_string()], &[]));
	}
	{
		let issue = serving.issue.read();
		assert_eq!(issue.outbox.len(), 1, "grants piled up");
		assert!(matches!(issue.outbox.front(), Some(Reply::Grant(grant)) if grant.publish == prefixes(&["99"])));
	}
	issued.revoke(SessionError::Unauthorized, "revoked");
	let issue = serving.issue.read();
	assert!(matches!(
		issue.outbox.iter().collect::<Vec<_>>()[..],
		[Reply::Refuse { .. }]
	));
}

/// Handing the queue to a new acceptor refuses the tokens still queued without holding
/// the handle's lock, which refusing an AUTH token takes.
#[test]
fn a_new_acceptor_refuses_the_queue_without_deadlock() {
	let handle = Link::new(true);
	let _requests = handle.handle().requests();
	let serving = Serving::new(handle.clone());
	handle
		.acceptor()
		.unwrap()
		.push(Request::new(Bytes::from_static(b"token"), serving.issue.clone()));
	let _next = handle.handle().requests();
	assert!(matches!(
		serving.issue.read().outbox.front(),
		Some(Reply::Refuse { .. })
	));
}

/// A queued request token keeps its request's slot, so the peer's request credit bounds
/// how many wait; answering it gives the slot back.
#[test]
fn a_queued_request_token_holds_its_slot() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let slot: Hold = std::sync::Arc::new(());
	let token = crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: b"jwt".to_vec(),
	};
	let _verdict = handle.verify_request(token, Some(slot.clone()));
	assert_eq!(
		std::sync::Arc::strong_count(&slot),
		2,
		"queued, the token holds the slot"
	);
	let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop()) else {
		panic!("request token missing")
	};
	assert_eq!(
		std::sync::Arc::strong_count(&slot),
		2,
		"taken, the token still holds the slot"
	);
	let _issued = request.accept(Grant::all());
	assert_eq!(std::sync::Arc::strong_count(&slot), 1, "answered, the slot is released");
}

/// Withdrawn tokens leave the queue as it grows, so a peer that keeps presenting and
/// withdrawing cannot grow it past what its credit holds open.
#[test]
fn withdrawn_tokens_leave_the_queue() {
	let handle = Link::new(true);
	let mut requests = handle.handle().requests();
	let queue = handle.acceptor().unwrap();
	queue.push(Request::new(Bytes::from_static(b"live"), Default::default()));
	let withdrawn = kio::Shared::<Issue>::default();
	withdrawn.lock().peer = Some(Error::Stream(crate::StreamError::Cancel));
	for _ in 0..1000 {
		queue.push(Request::new(Bytes::from_static(b"withdrawn"), withdrawn.clone()));
		assert!(queue.state.read().requests.len() <= 3, "withdrawn tokens piled up");
	}
	let Poll::Ready(Some(request)) = requests.poll_next(&kio::Waiter::noop()) else {
		panic!("live request missing")
	};
	assert_eq!(request.token().as_ref(), b"live");
	assert!(requests.poll_next(&kio::Waiter::noop()).is_pending());
}

fn prefixes(texts: &[&str]) -> Prefixes {
	texts
		.iter()
		.map(|text| crate::Prefix::try_from(*text).unwrap())
		.collect()
}

fn grant(publish: &[&str], subscribe: &[&str]) -> Grant {
	{
		let mut grant = Grant::default();
		grant.publish = prefixes(publish);
		grant.subscribe = prefixes(subscribe);
		grant.expires = None;
		grant
	}
}

/// The subscriber asks within the grant alone. The publisher intersects it
/// with the limit, keeping the deeper member of any two nested prefixes.
#[cfg(feature = "async")]
#[test]
fn regions_follow_the_grant_and_limit() {
	type Regions = Option<&'static [&'static str]>;
	let cases: &[(Regions, Regions)] = &[
		(None, None),
		(None, Some(&["a/b"])),
		(Some(&[""]), Some(&["a"])),
		(Some(&["a"]), None),
		(Some(&["a", "b"]), Some(&["c"])),
		(Some(&["a", "c/d"]), Some(&["a/b", "c", "e"])),
		(Some(&[""]), Some(&[""])),
		(Some(&["a"]), Some(&["b"])),
	];
	for &(granted, limit) in cases {
		let permit = Permit {
			granted: granted.map(prefixes),
			limit: limit.map(prefixes),
		};
		let view = View::from(&permit);
		assert_eq!(view.granted.prefixes(), granted.map_or_else(Prefixes::all, prefixes));
		assert_eq!(
			view.granted.intersect(&view.limit).prefixes(),
			permit.within(Prefixes::all())
		);
	}
}

/// A permit allows within a scope what the scope, the grant, and the limit all allow:
/// the deepest of any nested prefixes.
#[test]
fn a_permit_allows_what_all_three_allow() {
	let permit = |granted: Option<&[&str]>, limit: Option<&[&str]>| Permit {
		granted: granted.map(prefixes),
		limit: limit.map(prefixes),
	};
	let within = |permit: Permit, scope: &[&str]| permit.within(prefixes(scope));
	assert_eq!(within(permit(Some(&["a/b"]), None), &[""]), prefixes(&["a/b"]));
	assert_eq!(within(permit(None, Some(&["a"])), &["a/b", "c"]), prefixes(&["a/b"]));
	assert_eq!(
		within(permit(Some(&["a"]), Some(&["a/b/c"])), &["a/b"]),
		prefixes(&["a/b/c"])
	);
	assert!(within(permit(Some(&["a/x"]), Some(&["a/y"])), &["a"]).is_empty());
	assert_eq!(within(permit(None, None), &["a"]), prefixes(&["a"]));
}

/// A limit replaces the last one, narrower or wider, and applies to a version
/// without AUTH too.
#[test]
fn a_limit_replaces_the_last() {
	let handle = Link::new(false);
	assert!(handle.allows(Direction::Publish, "room/alice/audio"));

	handle.handle().authorize(&grant(&["room/bob"], &["room/alice"]));
	// What we send is what the peer may subscribe to, and the other way around.
	assert!(handle.allows(Direction::Publish, "room/alice/audio"));
	assert!(!handle.allows(Direction::Publish, "room/bob/cam"));
	assert!(handle.allows(Direction::Subscribe, "room/bob/cam"));
	assert!(!handle.allows(Direction::Subscribe, "room/alice/audio"));

	handle.handle().authorize(&grant(&[""], &["room/alice/video"]));
	assert!(!handle.allows(Direction::Publish, "room/alice/audio"));
	assert!(handle.allows(Direction::Publish, "room/alice/video"));
	assert!(handle.allows(Direction::Subscribe, "other"));

	handle.handle().authorize(&Grant::all());
	assert!(handle.allows(Direction::Publish, "room/alice/audio"));
	assert!(handle.allows(Direction::Subscribe, "other"));
}

/// A session admits the whole tree while no scope bounds the peer, or one covers
/// every path in both directions, and not once either leaves a path out.
#[test]
fn a_scope_admits_whole_only_when_it_leaves_nothing_out() {
	let handle = Link::new(false);
	assert!(handle.admits_whole());

	handle.handle().authorize(&grant(&["tenant-a"], &["tenant-a"]));
	assert!(!handle.admits_whole());
	handle.handle().authorize(&grant(&[""], &["tenant-a"]));
	assert!(!handle.admits_whole());
	handle.handle().authorize(&grant(&["tenant-a"], &[""]));
	assert!(!handle.admits_whole());
	handle.handle().authorize(&Grant::default());
	assert!(!handle.admits_whole());

	handle.handle().authorize(&grant(&[""], &[""]));
	assert!(handle.admits_whole());
}

/// Our own grant does not decide what the peer may offer us, only the limit does.
#[test]
fn the_limit_alone_decides_what_the_peer_offers() {
	let handle = Link::new(true);
	let token = handle.present(Bytes::new(), true).unwrap();
	handle.grant(0, grant(&[], &[]));
	assert!(!handle.allows(Direction::Subscribe, "room/bob/cam"));
	assert!(handle.within_limit(Direction::Subscribe, "room/bob/cam"));

	handle.handle().authorize(&grant(&["room/alice"], &[]));
	assert!(!handle.within_limit(Direction::Subscribe, "room/bob/cam"));
	assert!(handle.within_limit(Direction::Subscribe, "room/alice/cam"));
	drop(token);
}

/// The default acceptor answers with its base grant, then with each grant a new
/// limit changes, narrower or wider, and stays quiet on a change that leaves it alone.
#[test]
fn the_default_grant_follows_the_limit() {
	let handle = Link::new(true);
	let mut default = DefaultGrant::new(handle.clone(), grant(&["room"], &["room"]));
	let waiter = kio::Waiter::noop();

	assert_eq!(default.poll(&waiter), Poll::Ready(grant(&["room"], &["room"])));
	assert!(default.poll(&waiter).is_pending());

	handle.handle().authorize(&grant(&["room"], &["room/alice"]));
	assert_eq!(default.poll(&waiter), Poll::Ready(grant(&["room"], &["room/alice"])));

	// Wider again, but never past what the origin handles allow.
	handle.handle().authorize(&Grant::all());
	assert_eq!(default.poll(&waiter), Poll::Ready(grant(&["room"], &["room"])));

	// A limit that leaves the grant as it is: nothing to tell the peer.
	handle.handle().authorize(&grant(&[""], &[""]));
	assert!(default.poll(&waiter).is_pending());
}

/// On moq-transport without AUTH an auth needs no answer: it is kept for the requests
/// that name it, with a grant that stays unknown. moq-lite without AUTH has nothing that
/// could carry it.
#[test]
fn a_request_carries_an_auth_without_the_auth_stream() {
	let ietf = Link::ietf();
	let auth = ietf.present(Bytes::from_static(b"jwt"), false).unwrap();
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Requests))
	));
	assert_eq!(auth.grant().peek(), None);
	assert_eq!(ietf.token(&auth).as_deref(), Some(b"jwt".as_slice()));
	assert!(
		ietf.read(|link, _| link.opening.is_empty()),
		"nothing to open a stream for"
	);

	let lite = Link::new(false);
	let auth = lite.present(Bytes::from_static(b"jwt"), false).unwrap();
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(crate::StreamError::NotSupported)))
	));
}

/// Only the handle that issued an auth carries it: a route naming another session's
/// auth goes out under this session's scope.
#[test]
fn another_handle_does_not_carry_an_auth() {
	let issuer = Link::ietf();
	let auth = issuer.present(Bytes::from_static(b"jwt"), false).unwrap();
	assert_eq!(Link::ietf().token(&auth), None);
}

/// Every clone names one credential, which stays presented until the last drops.
#[test]
fn the_last_clone_withdraws_the_auth() {
	let handle = Link::new(true);
	let auth = handle.present(Bytes::from_static(b"jwt"), false).unwrap();
	let Poll::Ready(Some((id, _))) = handle.poll_opening(&kio::Waiter::noop()) else {
		panic!("nothing to open");
	};
	let clone = auth.clone();
	assert_eq!(clone, auth, "a clone is the same auth");
	assert_ne!(
		handle.present(Bytes::from_static(b"jwt"), false).unwrap(),
		auth,
		"the same bytes presented again are another auth"
	);

	drop(auth);
	assert!(
		handle.poll_withdrawn(id, &kio::Waiter::noop()).is_pending(),
		"withdrawn while a clone lives"
	);
	drop(clone);
	assert!(handle.poll_withdrawn(id, &kio::Waiter::noop()).is_ready());
}

/// An AUTH_OK racing the withdrawal of its token reaches a stream that is closing: it
/// never widens what the session may do.
#[test]
fn a_withdrawn_token_takes_no_grant() {
	let handle = Link::new(true);
	let setup = handle.present(Bytes::new(), true).unwrap();
	handle.grant(setup.presented.id, Grant::default());
	let auth = handle.present(Bytes::from_static(b"jwt"), false).unwrap();
	let id = opened(&handle);
	drop(auth);
	assert!(handle.poll_withdrawn(id, &kio::Waiter::noop()).is_ready());
	handle.granted(id, Grant::moq());
	assert!(!handle.within_grant(Direction::Publish, "room"));
}

#[test]
fn a_late_refusal_cannot_revoke_scope_after_close() {
	let link = Link::new(true);
	let _setup = link.present(Bytes::new(), true).unwrap();
	let id = opened(&link);
	link.close(Error::Stream(crate::StreamError::Cancel));
	link.refused(id, false);
	assert!(link.within_grant(Direction::Publish, "room"));
}

#[test]
fn a_late_refusal_preserves_a_restrictive_grant_after_close() {
	let link = Link::new(true);
	let _setup = link.present(Bytes::new(), true).unwrap();
	let id = opened(&link);
	link.granted(id, grant(&["room"], &[]));
	link.close(Error::Stream(crate::StreamError::Cancel));
	link.refused(id, false);
	assert!(link.within_grant(Direction::Publish, "room"));
	assert!(!link.within_grant(Direction::Publish, "other"));
}

fn opened(link: &Link) -> u64 {
	match link.poll_opening(&kio::Waiter::noop()) {
		Poll::Ready(Some((id, _))) => id,
		_ => panic!("nothing to open"),
	}
}

/// Only the peer's verdict ends a handle's token for good: a session ending leaves it for
/// the next session, which presents it again, and one active session at a time.
#[test]
fn only_a_verdict_ends_a_shared_token() {
	let handle = Handle::new();
	let first = Link::attach(&handle, true, false).unwrap();
	assert!(matches!(Link::attach(&handle, true, false), Err(Error::Duplicate)));
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	let id = opened(&first);
	first.grant(id, Grant::moq());
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Granted))
	));
	assert_eq!(auth.grant().peek(), Some(Grant::moq()));

	first.close(Error::Stream(crate::StreamError::Cancel));
	assert_eq!(auth.grant().peek(), None, "no session is live");
	assert!(Selector::Token(id).ended(&handle.state.read()).is_none());

	let second = Link::attach(&handle, true, false).unwrap();
	assert_eq!(opened(&second), id, "the next session presents it again");
	second.refused(id, false);
	let refused = Error::Session(SessionError::Unauthorized);
	assert_eq!(second.retry(id, &refused), None);
	second.ended(id, refused);
	assert!(matches!(
		Selector::Token(id).ended(&handle.state.read()),
		Some(Error::Session(SessionError::Unauthorized))
	));

	second.close(Error::Stream(crate::StreamError::Cancel));
	let third = Link::attach(&handle, true, false).unwrap();
	assert!(
		third.poll_opening(&kio::Waiter::noop()).is_pending(),
		"a refused token stays ended"
	);
}

/// The answer records how the peer accepted a token, so a grant whose session drops before
/// the caller reads it is still told apart from a token only requests carry.
#[test]
fn the_answer_outlives_its_session() {
	let handle = Handle::new();
	let session = Link::attach(&handle, true, false).unwrap();
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	session.grant(opened(&session), Grant::moq());
	session.close(Error::Stream(crate::StreamError::Cancel));
	assert_eq!(auth.grant().peek(), None);
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Granted))
	));

	let handle = Handle::new();
	let _session = Link::attach(&handle, false, true).unwrap();
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Requests))
	));
}

/// A session's own handle has no successor: a token added after its GOAWAY fails at once,
/// and one whose stream ends without a verdict ends for good.
#[test]
fn a_sessions_own_handle_ends_its_tokens() {
	let link = Link::new(true);
	let auth = link.present(Bytes::from_static(b"jwt"), false).unwrap();
	let id = opened(&link);
	let lost = Error::Stream(crate::StreamError::Internal);
	assert_eq!(link.retry(id, &lost), None, "the application hears of a lost token");
	link.ended(id, lost);
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(_)))
	));

	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	link.drain_with(std::sync::Arc::new(goaway));
	assert!(matches!(
		link.present(Bytes::from_static(b"late"), false),
		Err(Error::GoingAway)
	));
}

/// A token added while a session without AUTH drains rides only its successor, so the
/// draining session cannot end it as unsupported.
#[test]
fn a_draining_session_takes_no_new_token() {
	let handle = Handle::new();
	let draining = Link::attach(&handle, false, false).unwrap();
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	draining.drain_with(std::sync::Arc::new(goaway));
	let successor = Link::attach(&handle, true, false).unwrap();

	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	assert!(Selector::Token(auth.id()).ended(&handle.state.read()).is_none());
	let id = opened(&successor);
	successor.grant(id, Grant::moq());
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Granted))
	));
}

/// What a link grants its peer binds the session over it alone, not the one it replaces nor the
/// next, and no later limit on the handle widens it.
#[test]
fn a_links_grant_binds_its_own_session() {
	let allows = |link: &Link| link.within_limit(Direction::Publish, "room");
	let drain = |link: &Link| {
		let (goaway, _protocol) = crate::goaway::Handle::new(false);
		goaway.send(crate::goaway::Goaway::new()).unwrap();
		link.drain_with(std::sync::Arc::new(goaway));
	};
	let handle = Handle::new();
	let replaced = Link::attach(&handle, true, false).unwrap();
	replaced.authorize(&Grant::moq());
	drain(&replaced);

	// The next link has yet to decide.
	let linked = Link::attach(&handle, true, false).unwrap();
	linked.authorize(&Grant::default());
	assert!(allows(&replaced) && !allows(&linked));
	handle.authorize(&Grant::moq());
	assert!(!allows(&linked));
	linked.authorize(&Grant::moq());
	assert!(allows(&linked));
	drain(&linked);

	let plain = Link::attach(&handle, true, false).unwrap();
	handle.authorize(&Grant::default());
	assert!(allows(&replaced) && allows(&linked) && !allows(&plain));
}

/// A draining session's late refusal ends the token there alone while its successor
/// presents it, so a stale verdict never withdraws a live grant.
#[test]
fn a_draining_refusal_leaves_the_successors_grant() {
	let handle = Handle::new();
	let draining = Link::attach(&handle, true, false).unwrap();
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	let id = opened(&draining);
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	draining.drain_with(std::sync::Arc::new(goaway));

	let successor = Link::attach(&handle, true, false).unwrap();
	assert_eq!(opened(&successor), id);
	successor.grant(id, Grant::moq());
	draining.refused(id, false);
	draining.ended(id, Error::Session(SessionError::Unauthorized));
	assert!(Selector::Token(id).ended(&handle.state.read()).is_none());
	assert_eq!(auth.grant().peek(), Some(Grant::moq()));
}

/// A draining session's late refusal leaves a token its successor is still deciding,
/// including one the successor granted and then transiently refused.
#[test]
fn a_draining_refusal_defers_to_the_successors_retry() {
	let handle = Handle::new();
	let draining = Link::attach(&handle, true, false).unwrap();
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	let id = opened(&draining);
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	draining.drain_with(std::sync::Arc::new(goaway));

	let successor = Link::attach(&handle, true, false).unwrap();
	assert_eq!(opened(&successor), id);
	successor.grant(id, Grant::moq());
	successor.refused(id, true);
	let busy = Error::Session(SessionError::TooManyRequests);
	assert_eq!(successor.retry(id, &busy), Some(RETRY_INITIAL));

	draining.refused(id, false);
	draining.ended(id, Error::Session(SessionError::Unauthorized));
	assert!(Selector::Token(id).ended(&handle.state.read()).is_none());

	assert_eq!(successor.reopen(id).unwrap().as_ref(), b"jwt");
	successor.grant(id, Grant::moq());
	assert_eq!(auth.grant().peek(), Some(Grant::moq()));
}

/// A retry that wakes after this side sent a GOAWAY opens nothing: a successor presents
/// it, and on a session's own handle the token ends as going away, not as a clean close.
#[test]
fn a_draining_session_presents_no_retry() {
	let link = Link::new(true);
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	let goaway = std::sync::Arc::new(goaway);
	link.drain_with(goaway.clone());
	let auth = link.present(Bytes::from_static(b"jwt"), false).unwrap();
	let id = opened(&link);
	link.refused(id, true);
	let busy = Error::Session(SessionError::TooManyRequests);
	assert_eq!(link.retry(id, &busy), Some(RETRY_INITIAL));

	goaway.send(crate::goaway::Goaway::new()).unwrap();
	assert!(!link.active());
	let err = link.reopen(id).unwrap_err();
	assert!(matches!(err, Error::GoingAway), "{err:?}");
	link.ended(id, err);
	assert!(matches!(
		Selector::Token(auth.id()).ended(&link.state().read()),
		Some(Error::GoingAway)
	));
}

/// A shared handle's token whose stream is lost without a verdict is presented again on the
/// same session, doubling its backoff until a grant resets it. A request keeps carrying it
/// meanwhile, and a request it might cover waits for the retry's answer.
#[test]
fn a_lost_stream_is_presented_again() {
	let handle = Handle::new();
	let link = Link::attach(&handle, true, true).unwrap();
	let auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	let id = opened(&link);
	let lost = Error::Stream(crate::StreamError::Internal);

	link.grant(id, Grant::moq());
	assert_eq!(link.retry(id, &lost), Some(RETRY_INITIAL));
	assert_eq!(auth.grant().peek(), None, "the lost stream's grant is gone");
	assert_eq!(link.token(&auth).as_deref(), Some(&b"jwt"[..]));
	let mut gate = Gate::new(link.clone(), crate::Path::from_static("room"), Direction::Publish);
	assert!(gate.poll_ready(&kio::Waiter::noop()).is_pending());

	assert_eq!(link.reopen(id).unwrap().as_ref(), b"jwt");
	assert_eq!(link.retry(id, &lost), Some(RETRY_INITIAL * 2));
	link.reopen(id).unwrap();
	link.grant(id, Grant::moq());
	assert!(gate.poll_ready(&kio::Waiter::noop()).is_ready());
	assert_eq!(link.retry(id, &lost), Some(RETRY_INITIAL), "a grant resets the backoff");
	assert!(Selector::Token(id).ended(&handle.state.read()).is_none());

	// The peer resetting the stream with CANCELLED after a grant is a lost stream too.
	let cancelled = Error::Stream(crate::StreamError::Cancel);
	link.reopen(id).unwrap();
	link.grant(id, Grant::moq());
	assert_eq!(link.retry(id, &cancelled), Some(RETRY_INITIAL));

	// A clean close after a grant is the peer's verdict, not a lost stream.
	link.reopen(id).unwrap();
	link.grant(id, Grant::moq());
	link.finished(id);
	assert_eq!(link.retry(id, &cancelled), None);
	link.ended(id, Error::Stream(crate::StreamError::Cancel));
	assert!(matches!(
		Selector::Token(id).ended(&handle.state.read()),
		Some(Error::Stream(crate::StreamError::Cancel))
	));
}

/// A draining session presents nothing again, and a transient refusal there is no verdict:
/// the token waits for the successor.
#[test]
fn a_draining_session_leaves_an_undecided_token() {
	let handle = Handle::new();
	let draining = Link::attach(&handle, true, false).unwrap();
	let _auth = handle.add(Bytes::from_static(b"jwt")).unwrap();
	let id = opened(&draining);
	let (goaway, _protocol) = crate::goaway::Handle::new(false);
	goaway.send(crate::goaway::Goaway::new()).unwrap();
	draining.drain_with(std::sync::Arc::new(goaway));

	let busy = Error::Session(SessionError::TooManyRequests);
	draining.refused(id, true);
	assert_eq!(draining.retry(id, &busy), None);
	draining.ended(id, busy);
	assert!(Selector::Token(id).ended(&handle.state.read()).is_none());

	let successor = Link::attach(&handle, true, false).unwrap();
	assert_eq!(opened(&successor), id, "the successor presents it");
}

/// A refusal that may pass is presented again after a doubling backoff, and settles nothing.
#[test]
fn a_transient_refusal_backs_off() {
	let link = Link::new(true);
	let auth = link.present(Bytes::from_static(b"jwt"), false).unwrap();
	let id = opened(&link);
	let busy = Error::Session(SessionError::TooManyRequests);

	link.refused(id, true);
	assert_eq!(link.retry(id, &busy), Some(RETRY_INITIAL));
	assert!(auth.poll_answer(&kio::Waiter::noop()).is_pending());
	assert_eq!(link.reopen(id).unwrap().as_ref(), b"jwt");
	link.refused(id, true);
	assert_eq!(link.retry(id, &busy), Some(RETRY_INITIAL * 2));
	assert_eq!(link.retry(id, &busy), None, "only a refusal retries");

	link.reopen(id).unwrap();
	link.grant(id, Grant::moq());
	assert!(matches!(
		auth.poll_answer(&kio::Waiter::noop()),
		Poll::Ready(Ok(Answer::Granted))
	));
}
