use super::*;

/// A session idle since its last poll still gives the peer the full timeout:
/// the window opens at the poll that observes the send, not the stale last one.
#[test]
fn an_idle_session_gives_the_peer_the_whole_timeout() {
	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
	let (handle, _protocol) = Handle::new(true);
	let mut deadline = handle.deadline(&runtime);
	let waiter = kio::Waiter::noop();
	assert!(deadline.poll(&waiter).is_pending());

	handle
		.send(Goaway::new().with_timeout(Some(Duration::from_secs(1))))
		.unwrap();
	let sent = crate::clock::Instant::ZERO.saturating_add(Duration::from_secs(5));
	runtime.advance(sent);
	assert!(deadline.poll(&waiter).is_pending());
	runtime.advance(
		sent.saturating_add(Duration::from_secs(1))
			.saturating_sub(Duration::from_nanos(1)),
	);
	assert!(deadline.poll(&waiter).is_pending());
	runtime.advance(sent.saturating_add(Duration::from_secs(1)));
	assert_eq!(deadline.poll(&waiter), Poll::Ready(Some(Duration::from_secs(1))));
}

/// A session sends at most one GOAWAY. Handing out the handle is always
/// allowed, so a caller never has to ask whether the slot is free; sending
/// twice is what gets refused, and the first payload is the one kept.
#[test]
fn only_the_first_send_wins() {
	let (handle, protocol) = Handle::new(true);

	handle.send(Goaway::redirect("https://first.example/")).unwrap();

	let err = handle.send(Goaway::redirect("https://second.example/")).unwrap_err();
	assert!(matches!(err, Error::Duplicate));

	assert_eq!(
		protocol.trigger.read().goaway.as_ref().map(|g| g.uri.as_str()),
		Some("https://first.example/"),
		"the peer must not see a URI replaced out from under it"
	);
}

/// Leaving drains the session here without a GOAWAY to encode, and one may still follow.
#[test]
fn leaving_sends_nothing() {
	let (handle, protocol) = Handle::new(false);
	let noop = kio::Waiter::noop();
	assert!(protocol.going_away().poll_sent(&noop).is_pending());
	handle.leave();
	assert!(handle.draining());
	assert!(!protocol.going_away().is_set() && protocol.going_away().is_sent());
	assert!(Draining::new(protocol.going_away().clone(), None).is_set());
	assert!(protocol.going_away().poll_sent(&noop).is_ready());
	assert!(protocol.poll_triggered(&noop).is_pending());
	handle.send(Goaway::new()).unwrap();
	assert!(protocol.poll_triggered(&noop).is_ready());
}

/// A moq-transport client cannot tell a server where to reconnect, so naming a
/// URI is refused locally rather than getting the session closed by the peer.
#[test]
fn client_redirect_is_refused() {
	let (handle, _protocol) = Handle::new(false);
	let err = handle
		.send(Goaway {
			uri: "https://elsewhere.example/".to_string(),
			..Default::default()
		})
		.unwrap_err();
	assert!(matches!(err, Error::ProtocolViolation));

	// An empty URI ("I am going away") is still allowed.
	let (handle, _protocol) = Handle::new(false);
	handle.send(Goaway::default()).unwrap();
}

#[test]
fn timeout_matches_wire_milliseconds() {
	assert_eq!(Goaway::new().with_timeout(None).timeout(), None);
	assert_eq!(
		Goaway::new().with_timeout(Some(Duration::ZERO)).timeout(),
		Some(Duration::ZERO)
	);
	assert_eq!(
		Goaway::new().with_timeout(Some(Duration::from_micros(1))).timeout(),
		Some(Duration::from_millis(1))
	);
	assert_eq!(
		Goaway::new().with_timeout(Some(Duration::MAX)).timeout(),
		Some(Duration::from_millis(MAX_TIMEOUT_MS))
	);
}

/// A zero timeout closes the session at once, not never.
#[test]
fn a_zero_timeout_closes_at_once() {
	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::ZERO);
	let (handle, _protocol) = Handle::new(true);
	let mut deadline = handle.deadline(&runtime);
	let waiter = kio::Waiter::noop();
	handle.send(Goaway::new().with_timeout(Some(Duration::ZERO))).unwrap();
	assert_eq!(deadline.poll(&waiter), Poll::Ready(Some(Duration::ZERO)));
}

/// A URI past the wire cap is refused at the send chokepoint rather than
/// reaching an encoder that would frame it wrong.
#[test]
fn oversized_uri_is_refused() {
	let (handle, _protocol) = Handle::new(true);
	let err = handle.send(Goaway::redirect("x".repeat(MAX_URI + 1))).unwrap_err();
	assert!(matches!(err, Error::ProtocolViolation));

	let (handle, _protocol) = Handle::new(true);
	handle
		.send(Goaway::redirect("x".repeat(MAX_URI)))
		.expect("exactly at the cap is fine");
}

/// `record` refuses a second GOAWAY, which moq-lite closes the session over.
#[test]
fn duplicate_is_a_protocol_violation() {
	let (_handle, protocol) = Handle::new(true);
	protocol.record(Goaway::default()).unwrap();
	let err = protocol.record(Goaway::default()).unwrap_err();
	assert!(matches!(err, Error::ProtocolViolation));
}

/// The consumer reports the recorded GOAWAY once it arrives.
#[test]
fn consumer_observes_the_recorded_goaway() {
	let (handle, protocol) = Handle::new(true);
	let consumer = handle.consumer();
	assert!(consumer.poll(&kio::Waiter::noop()).is_pending());

	let goaway = Goaway {
		uri: "https://elsewhere.example/".to_string(),
		timeout: Some(Duration::from_secs(5)),
	};
	protocol.record(goaway.clone()).unwrap();

	let Poll::Ready(Ok(received)) = consumer.poll(&kio::Waiter::noop()) else {
		panic!("the recorded GOAWAY");
	};
	assert_eq!(received, goaway);
}

/// A session that closes without a GOAWAY resolves the poll rather than parking
/// forever, so a caller watching for one can stop.
#[test]
fn poll_resolves_when_the_session_closes() {
	let (handle, protocol) = Handle::new(true);
	let consumer = handle.consumer();
	drop(protocol);
	assert!(matches!(
		consumer.poll(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Closed))
	));
}
