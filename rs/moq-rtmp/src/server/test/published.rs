//! A publish the caller reads message by message.

use super::*;

/// `Publish::open` + `Import::open` + `Forward` let a caller fan out one RTMP publish to
/// MoQ and a remote RTMP server with independent failure isolation: if the remote drops
/// mid-stream, the incoming publish and MoQ broadcast finish cleanly.
#[tokio::test(start_paused = true)]
async fn open_publish_fans_out_with_isolated_forward_failure() {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (encoder, edge) = pipe();
	let (dialed, remote) = pipe();

	let edge = async {
		let mut published = publish_request(edge).await.open().await.unwrap();
		let mut importer = Import::new(&origin, cam0()).open().unwrap();
		let mut forward = Some(forward::dial(dialed).await.unwrap());

		let mut seen = Vec::new();
		while let Some(message) = published.next().await.unwrap() {
			importer.push(&message).unwrap();
			seen.push(message);
			let Some(remote) = forward.as_mut() else { continue };
			remote.send(seen.last().unwrap()).await.unwrap();
			remote.flush().await.unwrap();
			// The remote hangs up after its second message: wait until the forward sees
			// it, so every later message reaches the local import with the forward gone.
			if seen.len() == 2 {
				while remote.read().await.is_ok() && remote.flush().await.is_ok() {}
				forward.take().unwrap().close().await;
			}
		}
		assert!(published.unpublished(), "encoder unpublished cleanly");
		assert!(forward.is_none(), "the remote hangup never surfaced on the forward leg");
		importer.close().unwrap();
		seen
	};

	let messages = forward::every_kind();
	let encode = async {
		let mut encoder = forward::dial(encoder).await.unwrap();
		available(&consumer).await;
		forward::send(&mut encoder, &messages).await;
		encoder.finish().await.unwrap();
	};
	let remote = forward::remote_ingest(remote, forward::RemoteEnd::HangUp(2));
	let (seen, remote, ()) = tokio::join!(edge, remote, encode);
	assert_eq!(remote.messages, messages[..2]);
	assert_eq!(seen, messages);
}

/// `Published::next` yields what arrived, tells a hangup from an unpublish, and ends a silent
/// publish at the idle deadline. That deadline counts from when media arrives, not when the caller
/// takes it: a caller holding a message past it still gets what was already received, then the idle
/// error at once, while one that has yet to read gets the media that waited.
#[tokio::test(start_paused = true)]
async fn open_publish_ends_by_leave_or_idle_deadline() {
	const HOLD: Duration = PUBLISH_IDLE_TIMEOUT.saturating_add(Duration::from_secs(10));
	// What the client sends and how it leaves, how many messages the caller takes before pausing for
	// `HOLD`, how long it then waits for the end, and whether that end is the idle error.
	for (messages, leave, hold_after, waited, idle) in [
		(one_keyframe(), Leave::Unpublish, None, Duration::ZERO, false),
		(one_keyframe(), Leave::Hangup, None, Duration::ZERO, false),
		(Vec::new(), Leave::Stay, None, PUBLISH_IDLE_TIMEOUT, true),
		(one_keyframe(), Leave::Stay, Some(1), Duration::ZERO, true),
		(one_keyframe(), Leave::Stay, Some(0), PUBLISH_IDLE_TIMEOUT, true),
	] {
		let case = format!("{} messages, held after {hold_after:?}", messages.len());
		let (encoder, edge) = pipe();
		let encoder = tokio::spawn(publish_messages(encoder, messages.clone(), leave));
		let mut published = publish_request(edge).await.open().await.unwrap();
		let mut start = kio::clock::Instant::now();
		let mut seen = Vec::new();
		let end = loop {
			if hold_after == Some(seen.len()) {
				kio::clock::sleep(HOLD).await;
				start = kio::clock::Instant::now();
			}
			match published.next().await {
				Ok(Some(message)) => seen.push(message),
				end => break end,
			}
		};
		assert_eq!(seen, messages, "{case}");
		assert_eq!(end.is_err(), idle, "{case}: {end:?}");
		assert_eq!(start.elapsed(), waited, "{case}");
		assert_eq!(published.unpublished(), matches!(leave, Leave::Unpublish), "{case}");
		assert_eq!(
			published.next().await.unwrap(),
			None,
			"{case}: the end was not terminal"
		);
		encoder.abort();
	}
}

/// A `Published::next` cancelled while a control reply is half written resumes it on the
/// next call, so the encoder receives every reply byte before the message queued behind it.
#[tokio::test(start_paused = true)]
async fn open_publish_next_resumes_a_cancelled_reply() {
	let (publish, client) = pending().await;
	let mut published = publish.open().await.unwrap();
	let State::Live(live) = &mut published.state else {
		panic!("expected a live publish");
	};
	let (mut replies, mut encoder) = tokio::io::split(client);
	// Leave the pong 5 bytes of room, so it is cut short.
	let mut unread = vec![0; 64 * 1024];
	let filled = peer::fill(&mut live.wire.stream);
	replies.read_exact(&mut unread[..5]).await.unwrap();
	let before = 64 * 1024 - filled;

	encoder
		.write_all(&[peer::ping(), peer::data(&peer::cue_point())].concat())
		.await
		.unwrap();
	assert!(
		kio::clock::timeout(Duration::from_secs(1), published.next())
			.await
			.is_err()
	);
	let State::Live(live) = &mut published.state else {
		panic!("the cancelled call ended the publish");
	};
	let unwritten = live.client.io().outgoing().to_vec();
	assert!(!unwritten.is_empty(), "the pong was not cut short");

	let reader = tokio::spawn(async move {
		let mut received = Vec::new();
		replies.read_to_end(&mut received).await.unwrap();
		received
	});
	let message = published.next().await.unwrap().unwrap();
	assert_eq!(message, Message::new(MessageKind::Data, peer::cue_point().into(), 0));
	drop(published);
	let received = reader.await.unwrap();
	// What was already buffered, the 5 bytes of the pong written before the call was
	// cancelled, and then only the rest of it.
	assert_eq!(received.len(), before + filled + unwritten.len());
	assert!(received.ends_with(&unwritten));
	assert!(received.ends_with(&[0, 7, 0, 0, 0, 9]), "not a pong: {unwritten:?}");
}
