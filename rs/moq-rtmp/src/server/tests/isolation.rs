//! Watching a client before its publish is accepted, and what each leg of a forward outlives.

use super::*;

const PEER: &str = "127.0.0.1:1935";

/// A client's pending publish and the client's end of its connection.
pub(super) async fn pending() -> (Publish<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
	let (mut client, server) = tokio::io::duplex(64 * 1024);
	let request = tokio::select! {
		request = Request::handshake(server, PEER.parse().unwrap()) => request.unwrap(),
		() = run_client(&mut client, ClientMode::Publish) => panic!("the client left"),
	};
	let Some(Request::Publish(publish)) = request else {
		panic!("expected a publish request");
	};
	(publish, client)
}

/// Dial the remote ingest on `stream` for stream key `cam0`.
async fn dial(stream: tokio::io::DuplexStream) -> Result<Forward<tokio::io::DuplexStream>> {
	let url = url::Url::parse("rtmp://remote.example/app").unwrap();
	crate::Client::with_stream(stream, &url).await?.forward("cam0").await
}

/// Forward the publish arriving on `edge` to `dialed`, keeping the remote when the import fails.
async fn protect(
	edge: tokio::io::DuplexStream,
	dialed: tokio::io::DuplexStream,
	origin: origin::Producer,
	stop: moq_mux::Stop,
) -> Forwarded {
	let Some(Request::Publish(publish)) = Request::handshake(edge, PEER.parse().unwrap()).await.unwrap() else {
		panic!("expected a publish request");
	};
	let mut import = cam0(&origin);
	import.ingest.stop = stop;
	publish
		.forward_with(import, dial(dialed), Isolation::ProtectRemote)
		.await
}

/// AAC whose timestamps restart partway, which the import refuses.
pub(super) fn rewind() -> Vec<Relayed> {
	[
		(0, &[0xaf, 0, 0x12, 0x10][..]),
		(0, &[0xaf, 1, 0]),
		(1000, &[0xaf, 1, 0]),
		(0, &[0xaf, 1, 0]),
		(20, &[0xaf, 1, 0]),
	]
	.map(|(timestamp, data)| (MessageKind::Audio, bytes::Bytes::from_static(data), timestamp))
	.into()
}

/// A client that hangs up cancels the dial raced against it.
#[tokio::test(start_paused = true)]
async fn a_hangup_before_open_resolves_closed() {
	let (mut publish, client) = pending().await;
	let start = kio::clock::now();
	let (err, ()) = tokio::join!(
		async {
			tokio::select! {
				err = publish.closed() => err,
				() = kio::clock::sleep(REQUEST_TIMEOUT) => panic!("the dial outlived the client"),
			}
		},
		async {
			kio::clock::sleep(Duration::from_secs(1)).await;
			drop(client);
		}
	);
	assert!(err.to_string().contains("client left"), "{err}");
	assert_eq!(start.elapsed(), Duration::from_secs(1));
}

/// What the client sends while it is watched reaches the reader once the publish opens.
#[tokio::test(start_paused = true)]
async fn open_yields_what_closed_read() {
	let (mut publish, mut client) = pending().await;
	client.write_all(&peer::data(&peer::cue_point())).await.unwrap();
	let watched = kio::clock::timeout(Duration::from_secs(1), publish.closed()).await;
	assert!(watched.is_err(), "the client is still there: {watched:?}");

	let mut published = publish.open().await.unwrap();
	let message = published.next().await.unwrap().expect("the early message");
	assert_eq!(message.kind, MessageKind::Data);
	drop(client);
	assert_eq!(published.next().await.unwrap(), None);
}

/// A forward relays what an earlier watch read too.
#[tokio::test(start_paused = true)]
async fn forward_relays_what_closed_read() {
	let (mut publish, mut client) = pending().await;
	client.write_all(&peer::data(&peer::cue_point())).await.unwrap();
	let watched = kio::clock::timeout(Duration::from_secs(1), publish.closed()).await;
	assert!(watched.is_err(), "the client is still there: {watched:?}");

	let origin = moq_tokio::origin::spawn();
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let (forwarded, remote, ()) = tokio::join!(
		publish.forward(cam0(&origin), dial(dialed)),
		remote_ingest(remote, RemoteEnd::Never),
		async {
			kio::clock::sleep(Duration::from_secs(1)).await;
			drop(client);
		}
	);
	forwarded.unwrap();
	assert_eq!(remote.messages.len(), 1);
	assert_eq!(remote.messages[0].0, MessageKind::Data);
}

/// A client cannot grow the early buffer without bound, and stays refused when watched again.
#[tokio::test(start_paused = true)]
async fn a_client_flooding_before_open_resolves_closed() {
	let (mut publish, mut client) = pending().await;
	client.write_all(&[0; READ_BUFFER + 1]).await.unwrap();
	for _ in 0..2 {
		let err = publish.closed().await;
		assert!(err.to_string().contains(&format!("sent {READ_BUFFER} bytes")), "{err}");
	}
}

/// A failed import ends the broadcast at once, while the remote gets the rest of the publish.
#[tokio::test(start_paused = true)]
async fn a_failed_import_leaves_a_protected_remote() {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::Never));
	let edge = tokio::spawn(protect(edge, dialed, origin, Default::default()));
	let mut encoder = dial(encoder).await.unwrap();

	let mut announced = consumer.announced();
	let mut broadcast = None;
	for (sent, (kind, data, timestamp)) in rewind().into_iter().enumerate() {
		if sent == 3 {
			announced.next().await.unwrap();
			broadcast = Some(consumer.request("live/cam0", None).await.unwrap());
		}
		encoder.send(&Message::new(kind, data, timestamp)).await.unwrap();
		encoder.flush().await.unwrap();
	}
	let broadcast = broadcast.unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(broadcast.is_closed(), "the broadcast outlived its import");
	assert!(!edge.is_finished() && !remote.is_finished(), "the remote leg ended");

	drop(encoder);
	let legs = edge.await.unwrap();
	legs.local.expect_err("the timestamps restarted");
	legs.remote.unwrap();
	assert_eq!(remote.await.unwrap().messages, rewind());
}

/// The same failure ends a plain forward before the remote gets the restarted timestamps.
#[tokio::test(start_paused = true)]
async fn a_failed_import_ends_a_coupled_forward() {
	let origin = moq_tokio::origin::spawn();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::Never));
	let edge = tokio::spawn(forward_publish(edge, dialed, origin));

	let start = kio::clock::now();
	publish_messages(encoder, rewind(), Leave::Stay).await;
	edge.await.unwrap().expect_err("the timestamps restarted");
	assert_eq!(remote.await.unwrap().messages, rewind()[..3]);
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// A path the origin refuses leaves the publish relayed, through to its clean unpublish.
#[tokio::test(start_paused = true)]
async fn a_refused_path_leaves_a_protected_remote() {
	let scope = moq_net::Prefixes::from(moq_net::Prefix::try_from("elsewhere").unwrap());
	let origin = moq_tokio::origin::spawn().scope("", &scope).unwrap();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let (legs, remote, ()) = tokio::join!(
		protect(edge, dialed, origin, Default::default()),
		remote_ingest(remote, RemoteEnd::Never),
		publish_one_keyframe(encoder, Leave::Unpublish),
	);
	legs.local.expect_err("the path is refused");
	legs.remote.unwrap();
	assert_eq!(remote.messages, one_keyframe());
	assert!(remote.unpublished, "the remote saw the encoder unpublish");
}

/// Protecting the remote does not protect the broadcast from it: the remote hanging up ends
/// both legs and the client's connection at once.
#[tokio::test(start_paused = true)]
async fn a_protected_remote_failing_ends_the_publish() {
	let origin = moq_tokio::origin::spawn();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let start = kio::clock::now();
	let (legs, _, ()) = tokio::join!(
		protect(edge, dialed, origin, Default::default()),
		remote_ingest(remote, RemoteEnd::HangUp(1)),
		publish_one_keyframe(encoder, Leave::Stay),
	);
	legs.local.expect_err("the remote hung up");
	legs.remote.expect_err("the remote hung up");
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// Each leg keeps its own failure when both fail.
#[tokio::test(start_paused = true)]
async fn each_leg_reports_its_own_failure() {
	let origin = moq_tokio::origin::spawn();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let (legs, _, ()) = tokio::join!(
		protect(edge, dialed, origin, Default::default()),
		remote_ingest(remote, RemoteEnd::Refuse(5)),
		publish_messages(encoder, rewind(), Leave::Stay),
	);
	let (local, remote) = (legs.local.unwrap_err(), legs.remote.unwrap_err());
	assert!(remote.to_string().contains("NetStream.Record.NoAccess"), "{remote}");
	assert_ne!(local.to_string(), remote.to_string());
}

/// The ingest's stop ends the publish even once only the remote leg is left.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_publish_without_its_import() {
	let origin = moq_tokio::origin::spawn();
	let (encoder, edge) = tokio::io::duplex(64 * 1024);
	let (dialed, remote) = tokio::io::duplex(64 * 1024);
	let stop = moq_mux::Stop::default();
	let start = kio::clock::now();
	let (legs, _, (), ()) = tokio::join!(
		protect(edge, dialed, origin, stop.clone()),
		remote_ingest(remote, RemoteEnd::Never),
		publish_messages(encoder, rewind(), Leave::Stay),
		async {
			kio::clock::sleep(Duration::from_secs(1)).await;
			stop.stop();
		}
	);
	legs.local.expect_err("the timestamps restarted");
	legs.remote.unwrap();
	assert_eq!(start.elapsed(), Duration::from_secs(1));
}
