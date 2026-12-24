use kodecs_rtmp::server::{Player, Request};

use super::*;
use crate::wire::test as peer;

/// A client over one end of a pipe, and the other end.
async fn client() -> (Client<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
	let (stream, remote) = tokio::io::duplex(64 * 1024);
	let url = "rtmp://127.0.0.1/live".parse().unwrap();
	(Client::with_stream(stream, &url).await.unwrap(), remote)
}

/// Pull `cam0` from the remote into `origin`, without a linger.
fn pull(origin: &origin::Producer) -> Pull<'_> {
	let mut pull = Pull::new("cam0", origin, moq_net::Path::from_static("cam0"));
	pull.ingest.linger = Duration::ZERO;
	pull
}

/// Accept the play a client asks for on `stream`, sending `early` ahead of the acceptance.
async fn player(stream: tokio::io::DuplexStream, early: &[u8]) -> (Wire<tokio::io::DuplexStream>, Player) {
	let (mut wire, Request::Play(play)) = peer::serve(stream).await else {
		panic!("expected a play request");
	};
	wire.stream.write_all(early).await.unwrap();
	let mut player = play.accept(wire.elapsed()).unwrap();
	wire.flush(player.io()).await.unwrap();
	(wire, player)
}

/// A remote that never speaks costs the handshake budget, one that never answers the request
/// costs the request's, and one that plays nothing costs the media deadline.
#[tokio::test(start_paused = true)]
async fn dials_have_finite_budgets() {
	let origin = moq_tokio::origin::spawn();
	for publish in [true, false] {
		for (answers, budget) in [
			(false, crate::server::HANDSHAKE_TIMEOUT),
			(true, crate::server::REQUEST_TIMEOUT),
		] {
			let (client, remote) = client().await;
			let remote = tokio::spawn(async move {
				let _held = match answers {
					true => (Some(peer::serve(remote).await), None),
					false => (None, Some(remote)),
				};
				std::future::pending::<()>().await
			});
			let start = kio::clock::Instant::now();
			match publish {
				true => client.forward("cam0").await.err().expect("the remote never accepted"),
				false => client.pull(pull(&origin)).await.unwrap_err(),
			};
			assert_eq!(start.elapsed(), budget, "publish={publish}");
			remote.abort();
		}
	}

	let (client, remote) = client().await;
	let start = kio::clock::Instant::now();
	let (result, _held) = tokio::join!(client.pull(pull(&origin)), player(remote, &[]));
	result.unwrap_err();
	assert_eq!(start.elapsed(), crate::server::PUBLISH_IDLE_TIMEOUT);
}

/// A stop ends a pull as a closed connection does, finishing and closing the broadcast at once
/// rather than lingering, even while the remote blocks the pull's replies.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_pull_at_once() {
	for pings in [0, 10_000] {
		let origin = moq_tokio::origin::spawn();
		let mut pull = pull(&origin);
		pull.ingest.linger = Duration::from_secs(3600);
		let stop = pull.ingest.stop.clone();
		let consumer = origin.consume();
		// The remote never reads, and the pongs overflow the pipe.
		let (client, remote) = client().await;
		let remote = tokio::spawn(async move {
			let (mut wire, _player) = player(remote, &[]).await;
			let _ = wire.stream.write_all(&peer::ping().repeat(pings)).await;
			std::future::pending::<()>().await
		});
		let start = kio::clock::Instant::now();
		let (result, ()) = tokio::join!(client.pull(pull), async {
			kio::clock::sleep(Duration::from_secs(1)).await;
			consumer.request("cam0", None).await.expect("the pull is live");
			stop.stop();
		});
		result.unwrap();
		assert_eq!(start.elapsed(), Duration::from_secs(1), "{pings} pings");
		remote.abort();
	}
}

/// Script data that states no rate is dropped, wherever it falls around the acceptance.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn pull_metadata_drops_warn_once() {
	let origin = moq_tokio::origin::spawn();
	let (client, remote) = client().await;
	let (result, ()) = tokio::join!(client.pull(pull(&origin)), async {
		let (mut wire, mut player) = player(remote, &peer::data(&peer::cue_point())).await;
		player
			.send_data(peer::described(0.0).into(), RtmpTimestamp::new(0))
			.unwrap();
		let mut io = player.finish(wire.elapsed()).unwrap();
		wire.flush(&mut io).await.unwrap();
	});
	result.unwrap();
	// Those two, and the `|RtmpSampleAccess` and `NetStream.Data.Start` of every acceptance.
	logs_assert(|lines| {
		let warnings = lines
			.iter()
			.filter(|line| line.contains("discarding RTMP stream metadata"))
			.count();
		let summary = lines.iter().any(|line| {
			line.contains("RTMP metadata discard summary") && line.contains("path=cam0") && line.contains("count=4")
		});
		if warnings == 1 && summary {
			Ok(())
		} else {
			Err(format!("warnings={warnings}, summary={summary}"))
		}
	});
}

/// The rates a remote states ahead of its acceptance reach the catalog: the last one it states,
/// not a later description without any.
#[tokio::test(start_paused = true)]
async fn an_early_description_reaches_the_catalog() {
	let origin = moq_tokio::origin::spawn();
	let (client, remote) = client().await;
	let early = [25.0, 30.0, 0.0]
		.map(|rate| peer::data(&peer::described(rate)))
		.concat();
	let remote = async {
		let (mut wire, mut player) = player(remote, &early).await;
		let mut header = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		header.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
		header.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
		let keyframe = vec![0x17, 0x01, 0, 0, 0, 0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00];
		for data in [header, keyframe] {
			player.send_video(data.into(), RtmpTimestamp::new(0)).unwrap();
		}
		wire.flush(player.io()).await.unwrap();

		let consumer = origin.consume();
		let broadcast = consumer
			.follow("cam0", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&broadcast, CatalogFormat::Hang)
			.await
			.unwrap();
		loop {
			let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
			if let Some(video) = catalog.video.renditions.values().next() {
				break video.framerate;
			}
		}
	};
	let framerate = tokio::select! {
		framerate = remote => framerate,
		result = client.pull(pull(&origin)) => panic!("the pull ended: {result:?}"),
	};
	assert_eq!(framerate, Some(30.0));
}

/// `NetStream.Play.Stop` ends a pull cleanly only at a non-error level.
#[tokio::test(start_paused = true)]
async fn pull_fails_on_error_level_completion() {
	for (level, clean) in [("status", true), ("error", false)] {
		let origin = moq_tokio::origin::spawn();
		let (client, remote) = client().await;
		let start = kio::clock::Instant::now();
		let (result, _held) = tokio::join!(client.pull(pull(&origin)), async {
			let (mut wire, player) = player(remote, &[]).await;
			wire.stream
				.write_all(&peer::status(level, "NetStream.Play.Stop"))
				.await
				.unwrap();
			(wire, player)
		});
		assert_eq!(result.is_ok(), clean, "{level}: {result:?}");
		assert_eq!(start.elapsed(), Duration::ZERO, "{level}");
	}
}
