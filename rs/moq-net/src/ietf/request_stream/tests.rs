use super::*;

/// A message of type `id` with `version`'s Message Length, as it sits on a request stream.
fn framed(version: Version, id: u8, body: &[u8]) -> Vec<u8> {
	let mut frame = vec![id];
	frame.extend(super::super::message::length_bytes(body.len(), version));
	frame.extend_from_slice(body);
	frame
}

/// A request-stream message counts as its sender counts it: the length and body, not the
/// type that selects it, including a GOAWAY read ahead of the response.
#[kio::test]
async fn request_stream_messages_count_without_their_type() {
	use crate::lite::test_transport::ScriptedSession;
	use crate::stats::{Message, Registry, Tier};
	let registry = Registry::new(Default::default());
	let stats = registry
		.tier(Tier::default())
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("")));
	let version = Version::Draft22;
	let session = ScriptedSession::new(vec![0x10, 0, 2, 0, 0, 0x07, 0, 0]);
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap()
		.with_stats(&stats);
	let mut messages = Messages::new(crate::driver::Transport::new(session.clone()));
	assert_eq!(messages.message(&mut stream.reader).await.unwrap().0, 0x07);
	let rx = |class| {
		let rows = registry.snapshot().control();
		rows.into_iter().find(|row| row.1 == class).map(|row| row.2.rx)
	};
	assert_eq!(rx(Message::Goaway), Some(4));
	assert_eq!(rx(Message::Other), Some(2));
}

#[kio::test]
async fn a_goaway_does_not_cancel_a_pending_request() {
	use crate::lite::test_transport::ScriptedSession;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let session = ScriptedSession::new(framed(version, 0x10, &[0, 0]));
		let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut messages = Messages::new(crate::driver::Transport::new(session.clone()));
		let mut finished = false;
		assert!(
			futures::poll!(kio::wait(|waiter| poll_cancel(
				&mut stream,
				&mut finished,
				&mut messages,
				fin_cancels(version),
				waiter,
			)))
			.is_pending(),
			"{version}"
		);
		assert!(session.log.closes().is_empty());
	}
}

/// A session close racing a request stream FIN reports the session's terminal error.
#[kio::test]
async fn a_session_close_wins_over_a_request_stream_fin() {
	use crate::lite::test_transport::ScriptedSession;

	let session = ScriptedSession::new(Vec::new());
	let transport = crate::driver::Transport::new(session.clone());
	let mut stream = Stream::open(&transport, Version::Draft22).await.unwrap();
	let mut messages = Messages::new(transport);
	crate::transport::poll::Session::close(&session, 0x1, "closed");

	let err = messages.message(&mut stream.reader).await.unwrap_err();
	assert!(matches!(err, Error::Session(_)), "{err:?}");
}

#[test]
fn delivery_timeouts_on_subscription_updates_are_accepted() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// Request ID 2; OBJECT_DELIVERY_TIMEOUT=7, SUBGROUP_DELIVERY_TIMEOUT=9.
		let mut buf = bytes::Bytes::from_static(&[2, 2, 0x02, 7, 0x04, 9]);
		let update = crate::coding::decode_buf(&mut buf, version, Update::decode_body).unwrap();
		assert!(update.refused.is_none(), "{version}: {:?}", update.refused);
	}
}

#[test]
fn track_property_filter_on_subscription_update_is_a_protocol_violation() {
	let version = Version::Draft22;
	let mut buf = bytes::Bytes::from_static(&[2, 1, 0x29, 2, 0, 0]);
	let error = crate::coding::decode_buf(&mut buf, version, Update::decode_body).unwrap_err();
	assert_eq!(
		super::super::error::to_session_code(&crate::SessionError::from(&Error::from(error))),
		0x03
	);
}

/// TRACK_PROPERTY_FILTER (0x29) belongs only to SUBSCRIBE_TRACKS updates, so on a
/// SUBSCRIBE_NAMESPACE's it closes the session.
#[test]
fn track_property_filter_on_namespace_update_closes() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// REQUEST_UPDATE: Request ID 2 and no parameters is a valid update, so the
		// refusal below is the parameter's and not the framing's.
		let mut buf = bytes::Bytes::from(framed(version, 0x02, &[2, 0]));
		let decoded = crate::coding::decode_buf(&mut buf, version, |r, v| NamespaceUpdate::decode(r, v));
		assert!(decoded.is_ok(), "{version}");

		// Request ID 2, one parameter: 0x29 with a two-byte value.
		let mut buf = bytes::Bytes::from(framed(version, 0x02, &[2, 1, 0x29, 2, 0, 0]));
		let decoded = crate::coding::decode_buf(&mut buf, version, |r, v| NamespaceUpdate::decode(r, v));
		assert!(decoded.is_err(), "{version}");
	}
}

/// TRACK_NAMESPACE_PREFIX (0x34) updates a SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS only,
/// so on a subscription's REQUEST_UPDATE it closes the session instead of being acked.
#[test]
fn namespace_prefix_on_subscription_update_closes() {
	// Request ID 2, one parameter: TRACK_NAMESPACE_PREFIX, a one-field namespace "a".
	let mut buf = bytes::Bytes::from_static(&[0x02, 0x01, 0x34, 0x01, 0x01, b'a']);
	assert!(crate::coding::decode_buf(&mut buf, Version::Draft18, Update::decode_body).is_err());

	// The same update with only a priority is accepted.
	let mut buf = bytes::Bytes::from_static(&[0x02, 0x01, 0x20, 0x05]);
	let update = crate::coding::decode_buf(&mut buf, Version::Draft18, Update::decode_body).unwrap();
	assert_eq!(update.priority, Some(5));
	assert!(update.refused.is_none());
}

#[test]
fn deliver_finishes_with_the_message_but_cancel_never_waits_for_credit() {
	use crate::lite::test_transport::{Log, Sent, SinkSend};
	let waiter = kio::Waiter::noop();
	for cancel in [false, true] {
		let gate = kio::Producer::new(false);
		let log = Log::default();
		let send = crate::transport::boxed::SendStream::new(SinkSend::gated(log.clone(), gate.consume()));
		let mut writer = Writer::new(send, Version::Draft22);
		writer.buffer_raw(b"last");
		if cancel {
			assert!(matches!(
				writer.closing(),
				Err(Error::Stream(crate::StreamError::Cancel))
			));
			assert!(log.offers.lock().unwrap().is_empty());
			assert_eq!(log.resets().len(), 1);
		} else {
			let mut deliver = Deliver::new();
			assert!(deliver.poll(&waiter, &mut writer).is_pending());
			*gate.write().ok().unwrap() = true;
			assert!(matches!(deliver.poll(&waiter, &mut writer), Poll::Ready(Ok(()))));
			drop(writer);
			assert_eq!(log.trail(), [(0, Sent::Write(b"last".to_vec())), (0, Sent::Finish)]);
			assert_eq!(*log.offers.lock().unwrap(), [(4, true), (4, true)]);
		}
	}
}

#[test]
fn header_only_progress_parks_without_advancing_payload() {
	use crate::lite::test_transport::{Log, SinkSend};
	let budget = kio::Producer::new(1);
	let log = Log::default();
	let mut writer = Writer::new(SinkSend::stepped(log.clone(), budget.consume()), Version::Draft22);
	writer.buffer_raw(b"head");
	let mut payload = &b"body"[..];
	let waiter = kio::Waiter::noop();
	assert!(writer.poll_write(&waiter, &mut payload).is_pending());
	assert_eq!(writer.written(), 4);
	assert_eq!(payload, b"body");
	*budget.write().ok().unwrap() = 2;
	assert!(matches!(writer.poll_write(&waiter, &mut payload), Poll::Ready(Ok(4))));
	assert!(payload.is_empty());
	assert_eq!(writer.written(), 8);
	assert_eq!(*log.writes.lock().unwrap(), b"headbody");
}
