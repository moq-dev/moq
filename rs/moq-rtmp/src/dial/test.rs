use super::*;
use crate::link::wire;

/// What a remote sends that means nothing here is traced by its code alone.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn ignored_messages_trace_only_the_code() {
	let input = [
		wire::command("private-command-marker", &[]),
		wire::status("status", "NetStream.Play.Ignored"),
		wire::status("status", "NetStream.Play.Stop"),
	]
	.concat();
	let (stream, _peer) = tokio::io::duplex(1024);
	let (_server, mut player) = wire::play();
	player.io().read(&input).unwrap();
	let origin = moq_tokio::origin::spawn();
	let mut publisher = Publisher::new(&origin, "trace", Default::default()).unwrap();
	let mut link = Link::new(stream);
	pull_media(&mut link, &mut player, &mut publisher, &moq_mux::Stop::default())
		.await
		.unwrap();

	let (mut client, _server) = wire::publish();
	let input = [
		wire::command("private-command-marker", &[]),
		wire::status("status", "NetStream.Publish.Ignored"),
	]
	.concat();
	client.io().read(&input).unwrap();
	let mut forward = Forward {
		link,
		publisher: client,
		failed: false,
	};
	forward.flush().await.unwrap();

	assert!(!logs_contain("private-"));
	assert!(logs_contain("during pull code=NetStream.Play.Ignored"));
	assert!(logs_contain("during publish code=NetStream.Publish.Ignored"));
}

/// A send dropped halfway is resumed by the next one, so the remote reads whole messages.
#[tokio::test(start_paused = true)]
async fn a_cancelled_send_resumes() {
	let (stream, mut remote) = tokio::io::duplex(16);
	let (publisher, mut server) = wire::publish();
	let mut forward = Forward {
		link: Link::new(stream),
		publisher,
		failed: false,
	};
	let messages = [1, 2].map(|byte| Message::new(MessageKind::Audio, vec![byte; 100].into(), u32::from(byte)));
	let cancelled = kio::clock::timeout(Duration::from_secs(1), forward.send(&messages[0])).await;
	assert!(cancelled.is_err(), "the pipe holds the whole message");

	let reader = tokio::spawn(async move {
		let mut received = Vec::new();
		tokio::io::AsyncReadExt::read_to_end(&mut remote, &mut received)
			.await
			.unwrap();
		received
	});
	forward.send(&messages[1]).await.unwrap();
	drop(forward);
	server.io().read(&reader.await.unwrap()).unwrap();
	for message in messages {
		let received = server.poll_message(Duration::ZERO).unwrap().and_then(Message::received);
		assert_eq!(received, Some(message));
	}
}
