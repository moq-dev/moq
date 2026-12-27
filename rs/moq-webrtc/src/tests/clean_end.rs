use super::*;

#[tokio::test]
async fn pull_keeps_the_unread_tail() {
	let (origin, mut source) = live();
	let mut gateway = Gateway::new(&origin).await;
	let ingest = lingering();
	let stop = ingest.stop.clone();
	let (pull, output) = view(gateway.url("whep/source"), ingest).await;
	let mut played = opus_output(&output).await;
	let mut listing = listing(&output).await;
	let session = gateway.session().await;
	source.play(OPUS_PACKET, &mut played).await;
	source.finish(NEW_PACKET);
	source.catalog.finish().unwrap();

	session.await.unwrap().unwrap();
	while listing.recv_group().await.unwrap().is_some() {}
	assert!(!output.is_closed(), "a clean peer close lingers");
	stop.stop();
	kio::clock::timeout(TIMEOUT, pull).await.unwrap().unwrap().unwrap();
	assert!(output.is_closed());
	assert_eq!(fresh(&mut played, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(played.played().await, None);
}

#[derive(Clone, Copy)]
enum Endpoint {
	Direct,
	MissingLocation,
	Redirect,
	/// A redirect within the origin, dialed with a bearer token.
	Bearer,
	/// A resource on another origin, dialed with a bearer token.
	BearerForeignLocation,
}

const TOKEN: &str = "canary-7f3e";

fn bearer() -> crate::client::PublishOptions {
	crate::client::PublishOptions::default()
		.with_bearer_token(TOKEN)
		.unwrap()
}

/// Every `Authorization` value in `headers`.
fn authorization(headers: &axum::http::HeaderMap) -> Vec<&str> {
	let values = headers.get_all(axum::http::header::AUTHORIZATION).iter();
	values.map(|value| value.to_str().unwrap()).collect()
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

#[tokio::test]
async fn publish_sends_the_bearer_on_every_request() {
	publish_to(Endpoint::Bearer).await;
}

#[tokio::test]
async fn publish_never_deletes_a_foreign_resource() {
	publish_to(Endpoint::BearerForeignLocation).await;
}

/// A bearer publish fails at a redirect to another origin, at any hop, without dialing it.
#[tokio::test]
async fn publish_refuses_to_redirect_a_bearer_to_another_origin() {
	let (origin, _source) = live();
	let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let target = format!("http://{}/steal", foreign.local_addr().unwrap());
	let (tx, mut requests) = mpsc::unbounded_channel();
	let redirect = |target: String| axum::routing::post(async move || axum::response::Redirect::temporary(&target));
	let app = Router::new()
		.route("/first", redirect(target))
		.route("/second", redirect("/first".into()))
		.layer(axum::middleware::map_request(move |req: axum::extract::Request| {
			tx.send((req.uri().path().to_string(), req.headers().clone())).unwrap();
			std::future::ready(req)
		}));
	let address = serve(app).await;
	for (path, hops) in [("/first", vec!["/first"]), ("/second", vec!["/second", "/first"])] {
		let url = format!("http://user:pass@{address}{path}?jwt=query").parse().unwrap();
		let push = publish_with(&origin, url, bearer()).await;
		let err = tokio::select! {
			result = push => result.unwrap().unwrap_err(),
			_ = foreign.accept() => panic!("dialed another origin from {path}"),
		};
		assert!(matches!(err, crate::Error::Http(_)), "{err:?}");
		let printed = format!("{err} {err:?}");
		assert!(printed.contains("another origin"), "{printed}");
		for secret in [TOKEN, "user", "pass", "query", "steal"] {
			assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
		}
		for hop in hops {
			let (path, headers) = requests.try_recv().unwrap();
			assert_eq!(path, hop);
			assert_eq!(authorization(&headers), [format!("Bearer {TOKEN}")]);
		}
		assert!(requests.try_recv().is_err());
	}
}

async fn publish_to(endpoint: Endpoint) {
	let (origin, mut source) = live();
	let ingest = moq_tokio::origin::spawn();
	let server = bind().await;
	let (tx, mut deletes) = mpsc::channel(1);
	let (post, mut posts) = mpsc::unbounded_channel();
	// Bound but never served, so a request to it would hang the publish.
	let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let foreign_url = format!("http://{}/session", foreign.local_addr().unwrap());
	// Record DELETE without forwarding it. Only close_notify can finish this ingest.
	let app = Router::new()
		.nest("/whip", server.publish_router(ingest.clone(), Default::default(), None))
		.route(
			"/start",
			axum::routing::post(async || axum::response::Redirect::temporary("/whip/live")),
		)
		.layer(axum::middleware::from_fn(
			move |req: axum::extract::Request, next: axum::middleware::Next| {
				let (tx, post, foreign_url) = (tx.clone(), post.clone(), foreign_url.clone());
				async move {
					if req.method() == axum::http::Method::DELETE {
						tx.send((req.uri().clone(), req.headers().clone())).await.unwrap();
						return axum::response::Response::default();
					}
					post.send(req.headers().clone()).unwrap();
					if matches!(endpoint, Endpoint::Redirect) {
						assert!(!req.headers().contains_key(axum::http::header::REFERER));
						assert!(!req.headers().contains_key(axum::http::header::AUTHORIZATION));
					}
					let mut response = next.run(req).await;
					match endpoint {
						Endpoint::Direct | Endpoint::Bearer => {}
						Endpoint::BearerForeignLocation => {
							let location = foreign_url.parse().unwrap();
							response.headers_mut().insert(axum::http::header::LOCATION, location);
						}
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
	let address = serve(app).await;
	let mut url = format!("http://user:pass@{address}/whip/live?jwt=a%2Bb");
	if matches!(endpoint, Endpoint::Redirect) {
		let target = format!("http://{address}/whip/live");
		let app = Router::new().route(
			"/start",
			axum::routing::post(async move || axum::response::Redirect::temporary(&target)),
		);
		url = format!("http://user:pass@{}/start?jwt=a%2Bb", serve(app).await);
	}
	let mut options = Default::default();
	if matches!(endpoint, Endpoint::Bearer | Endpoint::BearerForeignLocation) {
		options = bearer();
	}
	if matches!(endpoint, Endpoint::Bearer) {
		url = format!("http://user:pass@{address}/start?jwt=a%2Bb");
	}
	let push = publish_with(&origin, url.parse().unwrap(), options).await;
	let mut played = opus_output(&follow(&ingest, "live").await).await;
	source.play(OPUS_PACKET, &mut played).await;
	source.finish(NEW_PACKET);
	source.catalog.finish().unwrap();
	tokio::select! {
		result = push => result.unwrap().unwrap(),
		_ = foreign.accept() => panic!("dialed another origin"),
	}
	let posts: Vec<_> = std::iter::from_fn(|| posts.try_recv().ok()).collect();
	let posted: Vec<_> = posts.iter().map(authorization).collect();
	let bearer = format!("Bearer {TOKEN}");
	match endpoint {
		Endpoint::Direct | Endpoint::MissingLocation => assert_eq!(posted, [["Basic dXNlcjpwYXNz"]]),
		Endpoint::Redirect => assert_eq!(posted, [[""; 0]]),
		Endpoint::Bearer => assert_eq!(posted, [[&bearer], [&bearer]]),
		Endpoint::BearerForeignLocation => assert_eq!(posted, [[&bearer]]),
	}
	match endpoint {
		Endpoint::Direct => {
			let (uri, headers) = deletes.try_recv().expect("DELETE before publish returns");
			assert_eq!(headers[axum::http::header::AUTHORIZATION], "Basic dXNlcjpwYXNz");
			assert_eq!(uri.query(), Some("jwt=a%2Bb"));
			let id = uri.path().strip_prefix("/whip/live/").unwrap();
			assert!(uuid::Uuid::parse_str(id).is_ok());
		}
		Endpoint::Bearer => {
			let (uri, headers) = deletes.try_recv().expect("DELETE before publish returns");
			assert_eq!(authorization(&headers), [&bearer]);
			assert_eq!(uri.query(), Some("jwt=a%2Bb"));
		}
		Endpoint::MissingLocation | Endpoint::BearerForeignLocation => assert!(deletes.try_recv().is_err()),
		Endpoint::Redirect => {
			let (uri, headers) = deletes.try_recv().expect("DELETE at the redirected endpoint");
			assert_eq!(uri, "/whip/session");
			assert!(!headers.contains_key(axum::http::header::AUTHORIZATION));
		}
	}
	assert_eq!(fresh(&mut played, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(played.played().await, None);
	let late = ingest.consume().request("live", None).await.unwrap();
	let mut tail = opus_output(&late).await;
	assert_eq!(fresh(&mut tail, Some(OPUS_PACKET)).await.as_deref(), Some(NEW_PACKET));
	assert_eq!(tail.played().await, None);
}

#[tokio::test]
async fn a_vanished_peer_does_not_finish_the_pull() {
	let (origin, mut source) = live();
	let mut gateway = Gateway::new(&origin).await;
	let (pull, output) = view(gateway.url("whep/source"), Default::default()).await;
	let mut played = opus_output(&output).await;
	let session = gateway.session().await;
	source.play(OPUS_PACKET, &mut played).await;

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
}

#[tokio::test]
async fn delete_without_close_notify_finishes_and_lingers() {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let server = bind().await;
	let ingest = lingering();
	let stop = ingest.stop.clone();
	let address = serve(server.publish_router(origin.clone(), ingest, None)).await;
	let offer = crate::peer::absent(str0m::media::Direction::SendOnly);
	let client = Client::new().unwrap();
	let url = format!("http://{address}/live").parse().unwrap();
	let response = client.exchange(&url, offer, None).await.unwrap();
	let location = response
		.url()
		.join(response.headers()[reqwest::header::LOCATION].to_str().unwrap())
		.unwrap();
	let broadcast = origin.consume().request("live", None).await.unwrap();
	let mut catalog = listing(&broadcast).await;
	client.delete(location, None).await.unwrap();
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
}

/// A stopped ingest finishes what it published and closes it at once, without the linger, for a
/// WHIP server and a WHEP client.
#[tokio::test]
async fn stop_finishes_the_ingest() {
	for whip in [true, false] {
		let (origin, mut source) = live();
		let ingest = lingering();
		let stop = ingest.stop.clone();
		let (server, output, session) = if whip {
			let (server, ingested) = (bind().await, moq_tokio::origin::spawn());
			let address = serve(server.publish_router(ingested.clone(), ingest, None)).await;
			let push = publish(&origin, format!("http://{address}/live").parse().unwrap()).await;
			(server, follow(&ingested, "live").await, push)
		} else {
			let gateway = Gateway::new(&origin).await;
			let (pull, output) = view(gateway.url("whep/source"), ingest).await;
			(gateway.server, output, pull)
		};
		let mut played = opus_output(&output).await;
		source.play(OPUS_PACKET, &mut played).await;
		let mut catalog = listing(&output).await;
		assert!(catalog.recv_group().await.unwrap().is_some());
		stop.stop();
		kio::clock::timeout(TIMEOUT, async {
			match whip {
				true => server.wait_ingests().await,
				false => session.await.unwrap().unwrap(),
			}
			while played.next().await.unwrap().is_some() {}
			while catalog.recv_group().await.unwrap().is_some() {}
		})
		.await
		.expect("stop must skip linger");
		assert!(output.is_closed(), "whip {whip}");
	}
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
	let limits = [moq_mux::Ingest::default().live_edges, None];
	let cases = limits.into_iter().flat_map(|limit| [(limit, false), (limit, true)]);
	futures_util::future::join_all(cases.map(async |(limit, whip)| {
		let (origin, mut source) = live();
		let output = moq_tokio::origin::spawn().with_live_edges(Some(0));
		let mut ingest = moq_mux::Ingest::default();
		ingest.live_edges = limit;
		let _gateway = if whip {
			let address = serve(bind().await.publish_router(output.clone(), ingest, None)).await;
			publish(&origin, format!("http://{address}/output").parse().unwrap()).await;
			None
		} else {
			let gateway = Gateway::new(&origin).await;
			pull(&output, gateway.url("whep/source"), ingest);
			Some(gateway)
		};
		let wait = if limit.is_some() {
			TIMEOUT
		} else {
			Duration::from_secs(1)
		};
		let consumer = output.consume();
		let kept = source.until(OPUS_PACKET, cached(&consumer, "output", wait)).await;
		assert_eq!(kept, limit.is_some(), "whip {whip}");
	}))
	.await;
}
