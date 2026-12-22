use super::*;

#[tokio::test]
async fn pull_keeps_the_unread_tail() {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, mut catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let (url, http, mut sessions) = serve_whep(&origin).await;
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let (pull, output) = pull_output(url, ingest).await;
	let mut played = opus_output(&output).await;
	let mut listing = output
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let session = sessions.recv().await.unwrap();
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);
	live.push(NEW_PACKET);
	let _finished = bridge.finish().unwrap();
	catalog.finish().unwrap();

	session.await.unwrap().unwrap();
	while listing.recv_group().await.unwrap().is_some() {}
	assert!(!output.is_closed(), "a clean peer close lingers");
	stop.stop();
	kio::clock::timeout(TIMEOUT, pull).await.unwrap().unwrap().unwrap();
	assert!(output.is_closed());
	assert_eq!(fresh(&mut played, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(played.played().await, None);
	http.abort();
}

#[derive(Clone, Copy)]
enum Endpoint {
	Direct,
	MissingLocation,
	Redirect,
}

#[tokio::test]
async fn publish_deletes_the_resource_and_close_notify_alone_lingers() {
	publish_to(Endpoint::Direct).await;
}

#[tokio::test]
async fn publish_without_location_closes_cleanly_without_delete() {
	publish_to(Endpoint::MissingLocation).await;
}

#[tokio::test]
async fn publish_resolves_location_after_redirect_without_forwarding_credentials() {
	publish_to(Endpoint::Redirect).await;
}

async fn publish_to(endpoint: Endpoint) {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, mut catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let ingest = moq_tokio::origin::spawn();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let (tx, mut deletes) = tokio::sync::mpsc::channel(1);
	// Record DELETE without forwarding it. Only close_notify can finish this ingest.
	let app = Router::new()
		.nest("/whip", server.publish_router(ingest.clone(), Default::default(), None))
		.layer(axum::middleware::from_fn(
			move |req: axum::extract::Request, next: axum::middleware::Next| {
				let tx = tx.clone();
				async move {
					if req.method() == axum::http::Method::DELETE {
						tx.send((req.uri().clone(), req.headers().clone())).await.unwrap();
						return axum::response::Response::default();
					}
					if matches!(endpoint, Endpoint::Redirect) {
						assert!(!req.headers().contains_key(axum::http::header::REFERER));
						assert!(!req.headers().contains_key(axum::http::header::AUTHORIZATION));
					}
					let mut response = next.run(req).await;
					match endpoint {
						Endpoint::Direct => {}
						Endpoint::MissingLocation => {
							response.headers_mut().remove(axum::http::header::LOCATION);
						}
						Endpoint::Redirect => {
							response
								.headers_mut()
								.insert(axum::http::header::LOCATION, "session".parse().unwrap());
						}
					}
					response
				}
			},
		));
	let (address, http) = serve(app).await;
	let (url, redirect) = if matches!(endpoint, Endpoint::Redirect) {
		let target = format!("http://{address}/whip/live");
		let app = Router::new().route(
			"/start",
			axum::routing::post(async move || axum::response::Redirect::temporary(&target)),
		);
		let (entry, redirect) = serve(app).await;
		(format!("http://user:pass@{entry}/start?jwt=a%2Bb"), Some(redirect))
	} else {
		(format!("http://user:pass@{address}/whip/live?jwt=a%2Bb"), None)
	};
	let url = url.parse().unwrap();
	let source = origin.consume();
	let broadcast = source.request("source", None).await.unwrap();
	let push = tokio::spawn(async move {
		Client::new()
			.unwrap()
			.publish(url, moq_mux::Source::new(source, broadcast))
			.await
	});
	let consumer = ingest.consume();
	let broadcast = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut played = opus_output(&broadcast).await;
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);
	live.push(NEW_PACKET);
	let _finished = bridge.finish().unwrap();
	catalog.finish().unwrap();
	push.await.unwrap().unwrap();
	match endpoint {
		Endpoint::Direct => {
			let (uri, headers) = deletes.try_recv().expect("DELETE before publish returns");
			assert_eq!(headers[axum::http::header::AUTHORIZATION], "Basic dXNlcjpwYXNz");
			assert_eq!(uri.query(), Some("jwt=a%2Bb"));
			let id = uri.path().strip_prefix("/whip/live/").unwrap();
			assert!(uuid::Uuid::parse_str(id).is_ok());
		}
		Endpoint::MissingLocation => assert!(deletes.try_recv().is_err()),
		Endpoint::Redirect => {
			let (uri, headers) = deletes.try_recv().expect("DELETE at the redirected endpoint");
			assert_eq!(uri, "/whip/session");
			assert!(!headers.contains_key(axum::http::header::AUTHORIZATION));
			redirect.unwrap().abort();
		}
	}
	assert_eq!(fresh(&mut played, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(played.played().await, None);
	let late = consumer.request("live", None).await.unwrap();
	let mut tail = opus_output(&late).await;
	assert_eq!(fresh(&mut tail, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(tail.played().await, None);
	http.abort();
}

#[tokio::test]
async fn a_vanished_peer_does_not_finish_the_pull() {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let (url, http, mut sessions) = serve_whep(&origin).await;
	let (pull, mut played) = view(url).await;
	let session = sessions.recv().await.unwrap();
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);

	session.abort();
	assert!(session.await.unwrap_err().is_cancelled());
	// No peer remains to answer consent checks. Advance through their deadlines.
	tokio::time::pause();
	assert!(pull.await.unwrap().is_err());
	loop {
		match played.next().await {
			Ok(Some(_)) => continue,
			Ok(None) => panic!("the lost peer finished its track"),
			Err(_) => break,
		}
	}
	http.abort();
}

#[tokio::test]
async fn delete_without_close_notify_finishes_and_lingers() {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let (address, http) = serve(server.publish_router(origin.clone(), ingest, None)).await;
	let mut rtc = crate::session::rtc_with_codecs(&[str0m::format::Codec::Opus]);
	let mut api = rtc.sdp_api();
	api.add_media(
		str0m::media::MediaKind::Audio,
		str0m::media::Direction::SendOnly,
		None,
		None,
		None,
	);
	let (offer, _) = api.apply().unwrap();
	let client = Client::new().unwrap();
	let url = format!("http://{address}/live").parse().unwrap();
	let response = client.exchange(&url, offer).await.unwrap();
	let location = response
		.url()
		.join(response.headers()[reqwest::header::LOCATION].to_str().unwrap())
		.unwrap();
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let mut catalog = broadcast
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	client.delete(location).await.unwrap();
	while catalog.recv_group().await.unwrap().is_some() {}
	assert!(!broadcast.is_closed());
	tokio::select! {
		biased;
		_ = server.wait_ingests() => panic!("drain missed the lingering session"),
		_ = std::future::ready(()) => {}
	}
	stop.stop();
	kio::clock::timeout(TIMEOUT, server.wait_ingests()).await.unwrap();
	assert!(broadcast.is_closed());
	let rejected = reqwest::Client::new().post(url).send().await.unwrap();
	assert_eq!(rejected.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
	http.abort();
}

#[tokio::test]
async fn stop_finishes_whip() {
	kio::clock::host_time();
	let source = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&source, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let origin = moq_tokio::origin::spawn();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let (address, http) = serve(server.publish_router(origin.clone(), ingest, None)).await;
	let url = format!("http://{address}/live").parse().unwrap();
	let consumer = source.consume();
	let broadcast = consumer.request("source", None).await.unwrap();
	let push = tokio::spawn(async move {
		Client::new()
			.unwrap()
			.publish(url, moq_mux::Source::new(consumer, broadcast))
			.await
	});
	let consumer = origin.consume();
	let output = consumer
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	check_stop(&mut live, &output, stop, server.wait_ingests()).await;
	assert!(output.is_closed());
	push.abort();
	http.abort();
}

#[tokio::test]
async fn stop_finishes_whep_pull() {
	kio::clock::host_time();
	let source = moq_tokio::origin::spawn();
	let (_route, mut bridge, _catalog) = publish_opus(&source, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let (url, http, mut sessions) = serve_whep(&source).await;
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	let stop = ingest.stop.clone();
	let (pull, output) = pull_output(url, ingest).await;
	let session = sessions.recv().await.unwrap();
	check_stop(&mut live, &output, stop, async { pull.await.unwrap().unwrap() }).await;
	session.abort();
	http.abort();
}

async fn check_stop(
	live: &mut Live<'_>,
	output: &moq_net::broadcast::Consumer,
	stop: moq_mux::Stop,
	drain: impl Future<Output = ()>,
) {
	let mut played = opus_output(output).await;
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);
	let mut catalog = output
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	assert!(catalog.recv_group().await.unwrap().is_some());
	stop.stop();
	kio::clock::timeout(TIMEOUT, async {
		drain.await;
		while played.next().await.unwrap().is_some() {}
		while catalog.recv_group().await.unwrap().is_some() {}
	})
	.await
	.expect("stop must skip linger");
}

/// Whether the publisher at `path` still caches its catalog and its first rendition's newest group
/// once it settles, looked for until `wait`. With a budget of nothing, each frame written sheds
/// what the other tracks hold.
async fn cached(origin: &moq_net::origin::Consumer, path: &str, wait: Duration) -> bool {
	async fn first(broadcast: &moq_net::broadcast::Consumer, name: &str) -> Option<bytes::Bytes> {
		let mut track = broadcast.track(name).ok()?.subscribe(None).await.ok()?;
		let frame = track.recv_group().await.ok()??.read_frame().await.ok()??;
		Some(frame.payload)
	}
	let probe = async {
		let broadcast = origin.follow(path, None).ok()?.available().await.ok()??;
		kio::clock::sleep(Duration::from_millis(300)).await;
		let listed = first(&broadcast, hang::Catalog::DEFAULT_NAME).await?;
		let catalog = hang::Catalog::<()>::from_slice(&listed).unwrap();
		let mut names = catalog.video.renditions.keys().chain(catalog.audio.renditions.keys());
		first(&broadcast, names.next()?).await
	};
	matches!(kio::clock::timeout(wait, probe).await, Ok(Some(_)))
}

/// A WHIP publish and a WHEP pull each give the publisher the ingest's `live_edges` in place of
/// the caller's budget, which `None` keeps.
#[tokio::test]
async fn every_ingest_applies_its_live_edge_limit() {
	kio::clock::host_time();
	let ingests = [moq_mux::Ingest::default().live_edges, None];
	for (limit, whip) in ingests.into_iter().flat_map(|limit| [(limit, false), (limit, true)]) {
		let source = moq_tokio::origin::spawn();
		let (_route, mut bridge, _catalog) = publish_opus(&source, moq_net::Identity::random());
		let mut live = Live::new(&mut *bridge);
		live.push(OPUS_PACKET);
		let origin = moq_tokio::origin::spawn().with_live_edges(Some(0));
		let mut ingest = moq_mux::Ingest::default();
		ingest.live_edges = limit;
		let (session, http, _sessions) = if whip {
			let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
				.await
				.unwrap();
			let (address, http) = serve(server.publish_router(origin.clone(), ingest, None)).await;
			let url = format!("http://{address}/output").parse().unwrap();
			let consumer = source.consume();
			let broadcast = consumer.request("source", None).await.unwrap();
			let source = moq_mux::Source::new(consumer, broadcast);
			let push = tokio::spawn(async move { Client::new().unwrap().publish(url, source).await });
			(push, http, None)
		} else {
			let (url, http, sessions) = serve_whep(&source).await;
			let publisher = origin.clone();
			let pull = tokio::spawn(async move {
				let mut pull = crate::client::Pull::new(url, &publisher, moq_net::Path::from_static("output"));
				pull.ingest = ingest;
				Client::new().unwrap().pull_ingest(pull).await
			});
			(pull, http, Some(sessions))
		};
		let wait = if limit.is_some() {
			TIMEOUT
		} else {
			Duration::from_secs(1)
		};
		let consumer = origin.consume();
		let kept = live.until(OPUS_PACKET, cached(&consumer, "output", wait)).await;
		assert_eq!(kept, limit.is_some(), "whip {whip}");
		session.abort();
		http.abort();
	}
}
