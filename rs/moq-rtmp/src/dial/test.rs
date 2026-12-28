use kodecs_rtmp::server::{Player, Request};

use super::*;
use crate::server::{Export, Import, Server};
use crate::test::*;
use crate::wire::test as peer;

/// A client over one end of a pipe, and the other end.
async fn client() -> (Client<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
	let (stream, remote) = pipe();
	let url = "rtmp://127.0.0.1/live".parse().unwrap();
	(Client::with_stream(stream, &url).await.unwrap(), remote)
}

/// Pull from the remote into `origin` at `live/cam0`, without a linger.
fn pull(origin: &origin::Producer) -> Pull<'_> {
	let mut pull = Pull::new("cam0", origin, cam0());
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
			consumer.request("live/cam0", None).await.expect("the pull is live");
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
	logs_assert(|lines| discarded_once(lines, 4));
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
		for message in one_keyframe() {
			player.send_video(message.data, RtmpTimestamp::new(0)).unwrap();
		}
		wire.flush(player.io()).await.unwrap();

		let broadcast = available(&origin.consume()).await;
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

#[test]
fn target_derives_tc_url_without_the_key() {
	let parse = |url: &str| Target::parse(&url.parse().unwrap());
	for (url, secure, port, app, tc_url) in [
		(
			"rtmps://ingest.example.com/live2",
			true,
			443,
			"live2",
			"rtmps://ingest.example.com/live2",
		),
		("rtmp://[::1]:1936/live", false, 1936, "live", "rtmp://[::1]:1936/live"),
		("rtmp://h/live", false, 1935, "live", "rtmp://h/live"),
		// Ingests often display their server URL with a trailing slash.
		("rtmps://h/rtmp/", true, 443, "rtmp", "rtmps://h/rtmp"),
	] {
		let target = parse(url).unwrap();
		assert_eq!((target.secure, target.port), (secure, port), "{url}");
		assert_eq!((target.app.as_str(), target.tc_url.as_str()), (app, tc_url), "{url}");
	}
	for bad in [
		"rtmp://h/live/key",
		"rtmp://h/",
		"http://h/live",
		"rtmp://u:p@h/live",
		"rtmp://h/live?k=v",
	] {
		assert!(parse(bad).is_err(), "{bad}");
	}
}

/// An `rtmps://` dial reaches the RTMP `connect`, advertising the dialed URL, only past a
/// certificate its TLS configuration trusts.
#[tokio::test]
async fn connect_dials_only_a_trusted_rtmps_server() {
	kio::clock::host_time(); // real RTMP over TCP
	let identity = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
	let other = moq_tokio::tls::Identity::generate(["localhost"]).unwrap();
	let pinned = |identity: &moq_tokio::tls::Identity| {
		let mut tls = moq_tokio::tls::Connect::default();
		tls.trust = moq_tokio::tls::Trust::fingerprints([identity.fingerprint()]).unwrap();
		std::sync::Arc::new(tls.build().unwrap())
	};
	for (tls, trusted) in [
		(Some(pinned(&identity)), true),
		(Some(pinned(&other)), false),
		(None, false),
	] {
		let mut listen = moq_tokio::tls::Listen::default();
		listen.identity = Some(identity.clone());
		let config = crate::Config {
			tls: crate::Tls::Optional(listen.server_config(vec![]).unwrap()),
		};
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
		let url = format!("rtmps://localhost:{}/live", server.local_addr().unwrap().port());
		let connect = Connect::new(url.parse().unwrap()).with_tls(tls);
		// The server yields a request at play, so the dial goes on to pull.
		let origin = moq_tokio::origin::spawn();
		let dial = async { Client::connect(connect).await?.pull(pull(&origin)).await };
		tokio::select! {
			result = dial => assert!(!trusted, "the dial ended: {result:?}"),
			request = server.accept() => {
				assert!(trusted, "an untrusted dial reached the RTMP connect");
				assert_eq!(request.tc_url(), Some(url.as_str()));
			}
		}
	}
}

/// Resolve `live/cam0` on `origin` to push it.
async fn exported(origin: &origin::Producer) -> moq_mux::Source {
	let origin = origin.consume();
	let broadcast = origin.request("live/cam0", None).await.unwrap();
	moq_mux::Source::new(origin, broadcast)
}

type Hop = tokio::task::JoinHandle<Result<()>>;

/// Carry `live/cam0` over RTMP from `upstream` into `downstream`, published there as `ingest`
/// says: the client pushes it to the server, or pulls it from there. Returns the sending side, then
/// the ingesting one.
fn hop(upstream: &origin::Producer, downstream: &origin::Producer, ingest: &moq_mux::Ingest, push: bool) -> (Hop, Hop) {
	let (near, far) = pipe();
	let (upstream, downstream, ingest) = (upstream.clone(), downstream.clone(), ingest.clone());
	let dial = async move { Client::with_stream(near, &"rtmp://127.0.0.1/live".parse().unwrap()).await };
	match push {
		true => (
			tokio::spawn(async move { dial.await?.publish(Push::new("cam0", exported(&upstream).await)).await }),
			tokio::spawn(async move {
				let mut import = Import::new(&downstream, cam0());
				import.ingest = ingest;
				publish_request(far).await.accept(import).await
			}),
		),
		false => (
			tokio::spawn(async move {
				let upstream = upstream.consume();
				play_request(far).await.accept(Export::new(&upstream, cam0())).await
			}),
			tokio::spawn(async move {
				let mut pull = Pull::new("cam0", &downstream, cam0());
				pull.ingest = ingest;
				dial.await?.pull(pull).await
			}),
		),
	}
}

/// Publish one AVC keyframe into `origin` with its tracks finished but its catalog open.
fn keyframe(
	origin: &origin::Producer,
) -> (
	origin::Route,
	moq_mux::container::flv::Finished,
	moq_mux::catalog::Producer,
) {
	let (route, importer, catalog) =
		publish_flv(origin, moq_net::Identity::random(), &[&avc_header(), &avc_frame(IDR)]);
	(route, importer.finish().unwrap(), catalog)
}

/// A clean end crosses an RTMP hop in both directions: a finished export unpublishes,
/// so the server it pushes to lingers, and a server whose play completes lets a pull
/// linger. Each lingering side serves its finished copy for its linger.
#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_lingers_across_rtmp() {
	for push in [true, false] {
		let upstream = moq_tokio::origin::spawn();
		let downstream = moq_tokio::origin::spawn();
		let (route, importer, mut catalog) = keyframe(&upstream);
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = Duration::from_secs(10);
		let (sending, ingesting) = hop(&upstream, &downstream, &ingest, push);

		let copy = available(&downstream.consume()).await;
		// The catalog goes out once the keyframe landed, so the copy holds media to linger with.
		let mut listed = subscribe(&copy, hang::Catalog::DEFAULT_NAME).await;
		assert!(listed.recv_group().await.unwrap().is_some());

		let start = kio::clock::Instant::now();
		catalog.finish().unwrap();
		route.broadcast().close();
		drop(importer);
		sending.await.unwrap().unwrap();
		assert!(!copy.is_closed(), "push={push}: the copy lingers");
		ingesting.await.unwrap().unwrap();
		assert_eq!(start.elapsed(), ingest.linger, "push={push}");
		assert!(copy.is_closed());
	}
}

/// Accepting a push, pulling a play, and opening an importer each give the publisher the
/// ingest's `live_edges` in place of the caller's budget, which `None` keeps.
#[tokio::test(start_paused = true)]
async fn every_ingest_applies_its_live_edge_limit() {
	let bounded = moq_mux::Ingest::default();
	let mut inherited = moq_mux::Ingest::default();
	inherited.live_edges = None;
	for ingest in [bounded, inherited] {
		let kept = ingest.live_edges.is_some();
		for push in [true, false] {
			let upstream = moq_tokio::origin::spawn();
			let downstream = moq_tokio::origin::spawn().with_live_edges(Some(0));
			let _broadcast = keyframe(&upstream);
			let (sending, ingesting) = hop(&upstream, &downstream, &ingest, push);
			assert_eq!(cached(&downstream).await, kept, "push={push}");
			sending.abort();
			ingesting.abort();
		}

		let origin = moq_tokio::origin::spawn().with_live_edges(Some(0));
		let mut import = Import::new(&origin, cam0());
		import.ingest = ingest;
		let mut importer = import.open().unwrap();
		for message in one_keyframe() {
			importer.push(&message).unwrap();
		}
		assert_eq!(cached(&origin).await, kept, "an opened importer");
	}
}

/// Whether the publisher at `live/cam0` still caches its catalog and its first rendition's newest
/// group once it settles. With a budget of nothing, each frame written sheds what the other tracks
/// hold.
async fn cached(origin: &origin::Producer) -> bool {
	async fn first(broadcast: &moq_net::broadcast::Consumer, name: &str) -> Option<bytes::Bytes> {
		let mut track = broadcast.track(name).ok()?.subscribe(None).await.ok()?;
		let frame = track.recv_group().await.ok()??.read_frame().await.ok()??;
		Some(frame.payload)
	}
	let probe = async {
		let broadcast = available(&origin.consume()).await;
		kio::clock::sleep(Duration::from_millis(300)).await;
		let listed = first(&broadcast, hang::Catalog::DEFAULT_NAME).await?;
		let catalog = hang::Catalog::<()>::from_slice(&listed).unwrap();
		first(&broadcast, catalog.video.renditions.keys().next()?).await
	};
	matches!(kio::clock::timeout(Duration::from_secs(1), probe).await, Ok(Some(_)))
}

/// A server that answers the publish or play with `_error` fails the client with
/// that error's code and description, not with the server closing afterwards.
#[tokio::test(start_paused = true)]
async fn a_rejected_request_reports_its_code_and_description() {
	let origin = moq_tokio::origin::spawn();
	let _broadcast = keyframe(&origin);
	for (push, expected) in [
		(
			true,
			"rtmp publish rejected by remote: NetStream.Publish.Denied: no ingest here",
		),
		(
			false,
			"rtmp play rejected by remote: NetStream.Play.Failed: no ingest here",
		),
	] {
		let (client, remote) = client().await;
		let reject = async {
			match push {
				true => publish_request(remote).await.reject("no ingest here").await,
				false => play_request(remote).await.reject("no ingest here").await,
			}
		};
		let ask = async {
			match push {
				true => client.publish(Push::new("cam0", exported(&origin).await)).await,
				false => client.pull(pull(&origin)).await,
			}
		};
		let (rejected, result) = tokio::join!(reject, ask);
		rejected.unwrap();
		let err = result.unwrap_err().to_string();
		assert!(err.ends_with(expected), "{err}");
	}
}

/// A push stays on the identity it resolved: a publisher taking over the path never reaches
/// the remote, so the push never splices in another timeline or codec state, and it fails
/// once its identity's route dies.
#[tokio::test(start_paused = true)]
async fn a_push_stays_on_its_identity_until_the_route_dies() {
	let upstream = moq_tokio::origin::spawn();
	let (old_route, mut old, old_catalog) = publish_flv(
		&upstream,
		moq_net::Identity::random(),
		&[&avc_header(), &avc_frame(IDR)],
	);
	let (client, remote) = client().await;
	let source = exported(&upstream).await;
	let pushed = tokio::spawn(async move { client.publish(Push::new("cam0", source)).await });
	let mut received = publish_request(remote).await.open().await.unwrap();
	let mut next = async || received.next().await.unwrap().expect("the push ended").data;
	assert_eq!(next().await, avc_header());
	assert_eq!(next().await, avc_frame(IDR));

	let identity = moq_net::Identity::random();
	let mut identities = upstream.consume().follow("live/cam0", identity.clone()).unwrap();
	let new_idr = avc_frame(&[0x65, 0x99, 0x99, 0x99, 0x99]);
	let _new = publish_flv(&upstream, identity, &[&avc_header(), &new_idr]);
	identities.available().await.unwrap().expect("the new publisher serves");

	let delta = avc_frame(&[0x41, 0x9a, 0x02, 0x03]);
	old.decode(&flv::tag(flv::TAG_VIDEO, 40, &delta)).unwrap();
	assert_eq!(next().await, delta, "the push left its identity");

	drop((old, old_catalog, old_route));
	assert!(pushed.await.unwrap().is_err(), "the push ended cleanly");
}

/// Loopback over TCP: dial the crate's own server and pull a broadcast the server plays
/// out of a populated origin, republishing its catalog and media under another path.
#[tokio::test]
async fn pull_round_trips_a_broadcast() {
	kio::clock::host_time(); // real RTMP over TCP
	let upstream = moq_tokio::origin::spawn();
	let _broadcast = keyframe(&upstream);
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let url = format!("rtmp://{}/live", server.local_addr().unwrap());

	let served = upstream.consume();
	let serve = async {
		let request = server.accept().await;
		assert_eq!(request.tc_url(), Some(url.as_str()));
		let crate::Request::Play(play) = request else {
			panic!("expected a play request");
		};
		play.accept(Export::new(&served, cam0())).await
	};
	let downstream = moq_tokio::origin::spawn();
	let pull = async {
		let client = Client::connect(Connect::new(url.parse().unwrap())).await?;
		client
			.pull(Pull::new(
				"cam0",
				&downstream,
				moq_net::Path::from_static("pulled/cam0"),
			))
			.await
	};
	let read = async {
		let mut following = downstream.consume().follow("pulled/cam0", None).unwrap();
		let broadcast = following.available().await.unwrap().unwrap();
		let mut video = subscribe(&broadcast, "0.flv-v").await;
		let mut group = video.recv_group().await.unwrap().expect("a keyframe");
		group.read_frame().await.unwrap().expect("a frame").payload
	};
	let payload = tokio::select! {
		payload = kio::clock::timeout(Duration::from_secs(5), read) => payload.expect("the pull timed out"),
		result = serve => panic!("the play ended: {result:?}"),
		result = pull => panic!("the pull ended: {result:?}"),
	};
	assert!(payload.ends_with(IDR), "{payload:?}");
}
