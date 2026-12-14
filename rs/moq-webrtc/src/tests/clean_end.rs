use super::*;

#[tokio::test]
async fn pull_keeps_the_unread_tail() {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let (_route, mut bridge, mut catalog) = publish_opus(&origin, moq_net::Identity::random());
	let mut live = Live::new(&mut *bridge);
	live.push(OPUS_PACKET);
	let (url, http, mut sessions) = serve_whep(&origin).await;
	let (pull, mut played) = view(url).await;
	let session = sessions.recv().await.unwrap();
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);
	live.push(NEW_PACKET);
	let _finished = bridge.finish().unwrap();
	catalog.finish().unwrap();

	session.await.unwrap().unwrap();
	pull.await.unwrap().unwrap();
	assert_eq!(fresh(&mut played, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(played.played().await, None);
	http.abort();
}

#[tokio::test]
async fn publish_deletes_the_resource_and_close_notify_alone_lingers() {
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
						tx.send(req.uri().clone()).await.unwrap();
						return axum::response::Response::default();
					}
					next.run(req).await
				}
			},
		));
	let (address, http) = serve(app).await;
	let url = format!("http://{address}/whip/live?jwt=a%2Bb").parse().unwrap();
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
	let uri = deletes.try_recv().expect("DELETE before publish returns");
	assert_eq!(uri.query(), Some("jwt=a%2Bb"));
	let id = uri.path().strip_prefix("/whip/live/").unwrap();
	assert!(uuid::Uuid::parse_str(id).is_ok());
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
	let (address, http) = serve(server.publish_router(origin.clone(), Default::default(), None)).await;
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
	let response = client
		.http()
		.post(format!("http://{address}/live"))
		.header(reqwest::header::CONTENT_TYPE, "application/sdp")
		.body(offer.to_sdp_string())
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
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
	client
		.http()
		.delete(location)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap();
	while catalog.recv_group().await.unwrap().is_some() {}
	assert!(!broadcast.is_closed());
	http.abort();
}
