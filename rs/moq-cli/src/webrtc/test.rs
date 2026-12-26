use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::FutureExt;
use tower::ServiceExt;

use super::*;

/// A WHEP pull keeps its broadcast hidden while the session negotiates, since nothing has
/// published its catalog yet, and never announces a pull that fails before then.
#[tokio::test]
async fn a_whep_pull_hides_its_broadcast_until_the_catalog_exists() {
	kio::clock::host_time(); // real sockets
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let mut announced = consumer.announced();
	// A WHEP endpoint that takes the offer and never answers it.
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/whep", listener.local_addr().unwrap())
		.parse()
		.unwrap();
	let target = ImportTarget {
		origin,
		name: "pulled".to_string(),
		ingest: moq_mux::Ingest::default(),
	};
	let pull = tokio::spawn(connect_import(target, url, moq_net::Identity::random()));

	let (offer, _) = listener.accept().await.unwrap();
	assert!(
		announced.next().now_or_never().is_none(),
		"announced before the catalog exists"
	);

	drop(offer);
	pull.await.unwrap().expect_err("the endpoint hung up without an answer");
	// The origin ends with the pull, so the only announcement left would be the pull's.
	assert!(
		announced.next().now_or_never().flatten().is_none(),
		"announced a failed pull"
	);
}

/// A WebRTC peer's offer of one Opus track in `direction`.
fn offer(direction: &str) -> String {
	let lines = [
		"v=0",
		"o=- 1 2 IN IP4 0.0.0.0",
		"s=-",
		"t=0 0",
		"a=group:BUNDLE 0",
		"a=msid-semantic: WMS *",
		"m=audio 9 UDP/TLS/RTP/SAVPF 111",
		"c=IN IP4 0.0.0.0",
		"a=rtcp:9 IN IP4 0.0.0.0",
		"a=ice-ufrag:abcd",
		"a=ice-pwd:abcdefghijklmnopqrstuvwx",
		"a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF",
		"a=setup:actpass",
		"a=mid:0",
		&format!("a={direction}"),
		"a=rtcp-mux",
		"a=rtpmap:111 opus/48000/2",
		"a=fmtp:111 minptime=10;useinbandfec=1",
	];
	lines.map(|line| format!("{line}\r\n")).concat()
}

async fn post(router: &axum::Router, path: &str, direction: &str) -> StatusCode {
	let request = Request::post(path)
		.header("content-type", "application/sdp")
		.body(Body::from(offer(direction)))
		.unwrap();
	router.clone().oneshot(request).await.unwrap().status()
}

async fn server() -> moq_webrtc::Server {
	let udp = "127.0.0.1:0".parse().unwrap();
	moq_webrtc::Server::bind(udp, moq_webrtc::server::Config::default())
		.await
		.unwrap()
}

/// Paths a listener for `event` answers for nobody: broadcasts beside, above and beneath it.
const OTHERS: [&str; 5] = [
	"/event/nested",
	"/event%2Fnested",
	"/event/.hidden",
	"/eventful",
	"/elsewhere",
];

/// A WHIP listener takes offers for the broadcast it names and announces nothing else.
#[tokio::test]
async fn a_whip_listener_accepts_only_its_broadcast() {
	kio::clock::host_time(); // real sockets
	let origin = moq_tokio::origin::spawn();
	let mut announced = origin.consume().with_hidden(true).announced();
	let target = ImportTarget {
		origin,
		name: "event".to_string(),
		ingest: moq_mux::Ingest::default(),
	};
	let router = whip_router(&server().await, target).unwrap();

	for path in OTHERS {
		assert_eq!(
			post(&router, path, "sendonly").await,
			StatusCode::UNAUTHORIZED,
			"{path}"
		);
	}
	assert_eq!(post(&router, "/event", "sendonly").await, StatusCode::CREATED);
	let Some(moq_net::announce::Event::Present(first)) = announced.next().await else {
		panic!("the accepted offer is not announced");
	};
	assert_eq!(first.prefix.as_str(), "event");
}

/// A WHEP listener plays the broadcast it names, whose rendition lives in a sibling, and no other.
#[tokio::test]
async fn a_whep_listener_serves_only_its_broadcast() {
	kio::clock::host_time(); // real sockets
	let origin = moq_tokio::origin::spawn();
	let _routes = ["event", "event/nested", "event/.hidden", "eventful", "elsewhere"].map(|name| {
		let route = origin.route(name, moq_net::origin::RouteOptions::hidden()).unwrap();
		let mut catalog: hang::Catalog = hang::Catalog::default();
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		if name == "event" {
			audio.broadcast = Some(moq_net::path::Relative::new("./elsewhere").unwrap());
		}
		catalog.audio.renditions.insert("audio".into(), audio);
		let track = route
			.broadcast()
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let mut listing = moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default());
		listing.update(&catalog, moq_net::Timestamp::ZERO).unwrap();
		route.announce().unwrap();
		(route, listing)
	});
	let router = whep_router(&server().await, origin.consume(), "event").unwrap();

	for path in OTHERS {
		assert_eq!(post(&router, path, "recvonly").await, StatusCode::NOT_FOUND, "{path}");
	}
	assert_eq!(post(&router, "/event", "recvonly").await, StatusCode::CREATED);
}
