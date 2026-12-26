//! Watching a client before its publish is accepted, and what each leg of a forward outlives.

use super::*;

/// What a remote ingest saw of a forwarded publish.
pub(super) struct Remote {
	pub(super) stream_key: String,
	pub(super) messages: Vec<Message>,
	pub(super) unpublished: bool,
}

/// How a stand-in remote ingest ends a forwarded publish.
#[derive(Clone, Copy, Debug)]
pub(super) enum RemoteEnd {
	/// Only when the publisher leaves.
	Never,
	/// Hang up after this many messages.
	HangUp(usize),
	/// After this many messages, send an error-level status whose code names no
	/// failure, and keep the connection open.
	Refuse(usize),
}

/// Accept the publish arriving on `stream` the way a remote ingest would, recording each
/// message until the publisher leaves or `end` says otherwise.
pub(super) async fn remote_ingest(stream: DuplexStream, end: RemoteEnd) -> Remote {
	let mut published = publish_request(stream).await.open().await.unwrap();
	let mut remote = Remote {
		stream_key: published.stream_key().to_string(),
		messages: Vec::new(),
		unpublished: false,
	};
	while let Ok(Some(message)) = published.next().await {
		remote.messages.push(message);
		match end {
			RemoteEnd::HangUp(n) if n == remote.messages.len() => return remote,
			RemoteEnd::Refuse(n) if n == remote.messages.len() => {
				let State::Live(live) = &mut published.state else {
					panic!("expected a live publish");
				};
				let status = peer::status("error", "NetStream.Record.NoAccess");
				live.wire.stream.write_all(&status).await.unwrap();
			}
			_ => {}
		}
	}
	remote.unpublished = published.unpublished();
	remote
}

/// Publish to the ingest on `stream` under the stream key `key?priority=1`.
pub(super) async fn dial(stream: DuplexStream) -> Result<Forward<DuplexStream>> {
	let url = "rtmp://remote.example/app".parse().unwrap();
	let client = crate::Client::with_stream(stream, &url).await?;
	client.forward("key?priority=1").await
}

/// Forward `publish` under `isolation`. Coupled legs go through [`Publish::forward`], whose one
/// outcome stands for both.
async fn relay(
	publish: Publish<DuplexStream>,
	import: Import<'_>,
	dial: impl Future<Output = Result<Forward<DuplexStream>>>,
	isolation: Isolation,
) -> Forwarded {
	match isolation {
		Isolation::Coupled => {
			let outcome = publish.forward(import, dial).await;
			Forwarded {
				local: outcome.clone(),
				remote: outcome,
			}
		}
		Isolation::ProtectRemote => publish.forward_with(import, dial, isolation).await,
	}
}

/// Send `messages` over a publish [`dial`] opened.
pub(super) async fn send(encoder: &mut Forward<DuplexStream>, messages: &[Message]) {
	for message in messages {
		encoder.send(message).await.unwrap();
	}
	encoder.flush().await.unwrap();
}

/// AAC whose timestamps restart at the fourth message, which the import refuses.
pub(super) fn rewind() -> Vec<Message> {
	[
		(0, &[0xaf, 0, 0x12, 0x10][..]),
		(0, &[0xaf, 1, 0]),
		(1000, &[0xaf, 1, 0]),
		(0, &[0xaf, 1, 0]),
		(20, &[0xaf, 1, 0]),
	]
	.map(|(timestamp, data)| Message::new(MessageKind::Audio, bytes::Bytes::from_static(data), timestamp))
	.into()
}

/// Video, script data the import drops, and audio at a later timestamp.
pub(super) fn every_kind() -> Vec<Message> {
	let mut messages = one_keyframe();
	messages.insert(1, Message::new(MessageKind::Data, peer::cue_point().into(), 0));
	let audio = bytes::Bytes::from_static(&[0xaf, 0x00, 0x12, 0x10]);
	messages.push(Message::new(MessageKind::Audio, audio, 21));
	messages
}

/// An origin that refuses to publish `live/cam0`.
fn refusing() -> origin::Producer {
	let scope = moq_net::Prefixes::from(moq_net::Prefix::try_from("elsewhere").unwrap());
	moq_tokio::origin::spawn().scope("", &scope).unwrap()
}

/// A client that hangs up cancels the dial raced against it.
#[tokio::test(start_paused = true)]
async fn a_hangup_before_open_resolves_closed() {
	let (mut publish, client) = pending().await;
	let start = kio::clock::Instant::now();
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

/// What the client sends while it is watched reaches the reader once the publish opens, and the
/// remote once it is forwarded.
#[tokio::test(start_paused = true)]
async fn what_closed_read_is_not_lost() {
	for forward in [false, true] {
		let (mut publish, mut client) = pending().await;
		client.write_all(&peer::data(&peer::cue_point())).await.unwrap();
		let watched = kio::clock::timeout(Duration::from_secs(1), publish.closed()).await;
		assert!(watched.is_err(), "the client is still there: {watched:?}");

		let hangup = async {
			kio::clock::sleep(Duration::from_secs(1)).await;
			drop(client);
		};
		let messages = if forward {
			let origin = moq_tokio::origin::spawn();
			let (dialed, remote) = pipe();
			let (forwarded, remote, ()) = tokio::join!(
				publish.forward(import(&origin), dial(dialed)),
				remote_ingest(remote, RemoteEnd::Never),
				hangup
			);
			forwarded.unwrap();
			remote.messages
		} else {
			let mut published = publish.open().await.unwrap();
			let message = published.next().await.unwrap().expect("the early message");
			hangup.await;
			assert_eq!(published.next().await.unwrap(), None);
			vec![message]
		};
		let early = Message::new(MessageKind::Data, peer::cue_point().into(), 0);
		assert_eq!(messages, [early], "forward={forward}");
	}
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

/// An encoder that leaves while the remote is still being dialed drops the dial
/// unfinished, and its broadcast was never announced meanwhile.
#[tokio::test(start_paused = true)]
async fn a_client_leaving_during_the_dial_drops_it() {
	let origin = moq_tokio::origin::spawn();
	let (publish, client) = pending().await;
	let (dialing, mut dropped) = tokio::sync::oneshot::channel::<()>();
	let (polled, started) = tokio::sync::oneshot::channel::<()>();
	let dial = async move {
		let _dialing = dialing;
		polled.send(()).unwrap();
		std::future::pending::<Result<Forward<DuplexStream>>>().await
	};
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	let (forwarded, ()) = tokio::join!(
		kio::clock::timeout(REQUEST_TIMEOUT, publish.forward(import(&origin), dial)),
		async {
			started.await.expect("the dial was never polled");
			// The route stays hidden while the remote has yet to accept.
			let wait = kio::clock::timeout(Duration::from_secs(1), announced.next()).await;
			assert!(wait.is_err(), "announced before the remote accepted: {wait:?}");
			drop(client);
		}
	);
	forwarded
		.expect("the client leaving ends the wait for the remote")
		.expect_err("the client left");
	assert_eq!(
		dropped.try_recv(),
		Err(tokio::sync::oneshot::error::TryRecvError::Closed),
		"the dial was dropped unfinished"
	);
}

/// A path the origin refuses rejects the encoder before the remote is dialed, so the remote never
/// sees a publish for a broadcast that cannot exist here. A protected remote gets the publish
/// anyway, through to its clean unpublish.
#[tokio::test(start_paused = true)]
async fn a_refused_path_reaches_only_a_protected_remote() {
	for isolation in [Isolation::Coupled, Isolation::ProtectRemote] {
		let origin = refusing();
		let (encoder, edge) = pipe();
		let encoder = tokio::spawn(async move {
			let mut encoder = dial(encoder).await?;
			for message in one_keyframe() {
				encoder.send(&message).await?;
			}
			encoder.finish().await
		});
		let mut remote = None;
		let dial = async {
			let (dialed, ingest) = pipe();
			remote = Some(tokio::spawn(remote_ingest(ingest, RemoteEnd::Never)));
			dial(dialed).await
		};
		let publish = publish_request(edge).await;
		let legs = relay(publish, import(&origin), dial, isolation).await;
		legs.local.expect_err("the path is refused");
		match isolation {
			Isolation::Coupled => {
				assert!(remote.is_none(), "the remote was dialed");
				encoder.await.unwrap().expect_err("the encoder was accepted");
			}
			Isolation::ProtectRemote => {
				legs.remote.unwrap();
				encoder.await.unwrap().unwrap();
				let remote = remote.expect("the remote was never dialed").await.unwrap();
				assert_eq!(remote.messages, one_keyframe());
				assert!(remote.unpublished, "the remote saw the encoder unpublish");
			}
		}
	}
}

/// A forward hands the remote every message the encoder published, payload and timestamp
/// as sent, script data the import drops included, on the remote's own stream key, and
/// unpublishes there when the encoder does; the import publishes the same broadcast.
#[tokio::test(start_paused = true)]
async fn a_forward_relays_every_message_as_sent() {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let (encoder, edge) = pipe();
	let (dialed, remote) = pipe();
	let encode = async {
		let mut encoder = dial(encoder).await.unwrap();
		available(&consumer).await;
		send(&mut encoder, &every_kind()).await;
		encoder.finish().await.unwrap();
	};
	let (forwarded, remote, ()) = tokio::join!(
		async { publish_request(edge).await.forward(import(&origin), dial(dialed)).await },
		remote_ingest(remote, RemoteEnd::Never),
		encode,
	);
	forwarded.unwrap();
	assert_eq!(remote.stream_key, "key?priority=1");
	assert_eq!(remote.messages, every_kind());
	assert!(remote.unpublished, "the remote saw the encoder unpublish");
}

/// A leg that fails ends the encoder's connection and its broadcast at once, while the encoder
/// sends nothing more: the remote hanging up, its error-level status even when the code names no
/// failure and the connection stays open, and a coupled import before the remote gets the restarted
/// timestamps. Protecting the remote does not protect the broadcast from it, and each leg keeps its
/// own failure when both fail.
#[tokio::test(start_paused = true)]
async fn a_failed_leg_ends_the_forward_at_once() {
	const CLOSED: &str = "remote closed the forwarded publish";
	const REFUSED: &str = "NetStream.Record.NoAccess";
	const RESTARTED: &str = "timestamp";
	use Isolation::{Coupled, ProtectRemote};
	for (isolation, messages, end, relayed, local, remote_err) in [
		(Coupled, one_keyframe(), RemoteEnd::HangUp(1), 1, CLOSED, CLOSED),
		(Coupled, one_keyframe(), RemoteEnd::Refuse(1), 2, REFUSED, REFUSED),
		(Coupled, rewind(), RemoteEnd::Never, 3, RESTARTED, RESTARTED),
		(ProtectRemote, one_keyframe(), RemoteEnd::HangUp(1), 1, CLOSED, CLOSED),
		(ProtectRemote, rewind(), RemoteEnd::Refuse(5), 5, RESTARTED, REFUSED),
	] {
		let case = format!("{isolation:?} {end:?}");
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = pipe();
		let (dialed, remote) = pipe();
		let start = kio::clock::Instant::now();
		let (legs, remote, (broadcast, _encoder)) = tokio::join!(
			async {
				let publish = publish_request(edge).await;
				relay(publish, import(&origin), dial(dialed), isolation).await
			},
			remote_ingest(remote, end),
			async {
				let mut encoder = dial(encoder).await.unwrap();
				let broadcast = available(&consumer).await;
				send(&mut encoder, &messages).await;
				(broadcast, encoder)
			}
		);
		for (leg, expected) in [(legs.local, local), (legs.remote, remote_err)] {
			let err = leg.expect_err(&case).to_string();
			assert!(err.contains(expected), "{case}: {err}");
		}
		assert_eq!(remote.messages, messages[..relayed], "{case}");
		let closed = kio::clock::timeout(Duration::from_secs(1), broadcast.closed()).await;
		assert!(closed.is_ok(), "{case}: the broadcast outlived the forward");
		// At once, not when the encoder's silence runs out the media deadline.
		assert_eq!(start.elapsed(), Duration::ZERO, "{case}");
	}
}

/// A failed import ends the broadcast at once, while a protected remote gets the rest of the
/// publish, until the encoder leaves or the ingest's stop fires.
#[tokio::test(start_paused = true)]
async fn a_failed_import_leaves_a_protected_remote() {
	for stopped in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = pipe();
		let (dialed, remote) = pipe();
		let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::Never));
		let stop = moq_mux::Stop::default();
		let ingest_stop = stop.clone();
		let edge = tokio::spawn(async move {
			let mut import = import(&origin);
			import.ingest.stop = ingest_stop;
			let publish = publish_request(edge).await;
			publish
				.forward_with(import, dial(dialed), Isolation::ProtectRemote)
				.await
		});
		let mut encoder = dial(encoder).await.unwrap();
		let messages = rewind();
		let (before, after) = messages.split_at(3);
		send(&mut encoder, before).await;
		let broadcast = available(&consumer).await;
		send(&mut encoder, after).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(broadcast.is_closed(), "the broadcast outlived its import");
		assert!(!edge.is_finished() && !remote.is_finished(), "the remote leg ended");

		let start = kio::clock::Instant::now();
		let _encoder = match stopped {
			true => {
				stop.stop();
				Some(encoder)
			}
			false => {
				drop(encoder);
				None
			}
		};
		let legs = edge.await.unwrap();
		legs.local.expect_err("the timestamps restarted");
		legs.remote.unwrap();
		assert_eq!(remote.await.unwrap().messages, messages);
		assert_eq!(start.elapsed(), Duration::ZERO, "stopped={stopped}");
	}
}
