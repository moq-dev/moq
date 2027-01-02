use super::*;

use std::future::pending;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn http_error_redacts_url() {
	kio::clock::host_time(); // real sockets
	// A bound, unlistening socket keeps the port reserved while refusing dials with ECONNREFUSED,
	// so reqwest fails with the dialed URL attached without racing parallel tests.
	let socket = tokio::net::TcpSocket::new_v4().expect("socket");
	socket.bind("127.0.0.1:0".parse().expect("address")).expect("bind");
	let address = socket.local_addr().expect("local address");

	let url: Url = format!("http://user:pass@{address}/whep/test?jwt=secret")
		.parse()
		.expect("WHEP URL");
	let client = Client::new(Default::default()).unwrap();
	let bearer = Bearer::new("canary").unwrap();
	let results = [
		pull(&client, url.clone()).await,
		client.delete(url, Some(&bearer)).await,
	];
	drop(socket);

	for result in results {
		let err = result.expect_err("dial a closed port");
		assert!(matches!(err, crate::Error::Http(_)), "unexpected error: {err}");
		let printed = format!("{err} {err:?}");
		for secret in ["jwt", "secret", "user:pass", "canary"] {
			assert!(!printed.contains(secret), "error leaked {secret}: {printed}");
		}
	}
}

#[tokio::test]
async fn exchange_times_out_when_server_is_silent() {
	kio::clock::host_time(); // real sockets
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("http://{}/whep", listener.local_addr().unwrap())
		.parse()
		.unwrap();
	let server = tokio::spawn(async move {
		let (_socket, _) = listener.accept().await.unwrap();
		pending::<()>().await;
	});
	let client = test_client();
	let offer = crate::peer::absent(str0m::media::Direction::SendOnly);
	let result = kio::clock::timeout(Duration::from_secs(1), client.exchange(&url, offer, None))
		.await
		.expect("silent exchange exceeded the test guard");
	assert_http_timeout(result.expect_err("silent exchange succeeded"));
	server.abort();
}

#[tokio::test]
async fn answer_times_out_when_server_stalls_on_body() {
	kio::clock::host_time(); // real sockets
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("http://{}/whip", listener.local_addr().unwrap())
		.parse()
		.unwrap();
	let server = tokio::spawn(async move {
		let (mut socket, _) = listener.accept().await.unwrap();
		socket
			.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nContent-Type: application/sdp\r\n\r\nx")
			.await
			.unwrap();
		pending::<()>().await;
	});
	let client = test_client();
	let offer = crate::peer::absent(str0m::media::Direction::SendOnly);
	let response = kio::clock::timeout(Duration::from_secs(1), client.exchange(&url, offer, None))
		.await
		.expect("stalled answer headers exceeded the test guard")
		.expect("answer exchange failed before returning headers");
	let result = kio::clock::timeout(Duration::from_secs(1), client.answer(response))
		.await
		.expect("stalled answer body exceeded the test guard");
	assert_http_timeout(result.expect_err("stalled answer body succeeded"));
	server.abort();
}

#[tokio::test]
async fn delete_times_out_when_server_is_silent() {
	kio::clock::host_time(); // real sockets
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("http://{}/whip/resource", listener.local_addr().unwrap())
		.parse()
		.unwrap();
	let server = tokio::spawn(async move {
		let (_socket, _) = listener.accept().await.unwrap();
		pending::<()>().await;
	});
	let client = test_client();
	let result = kio::clock::timeout(Duration::from_secs(1), client.delete(url, None))
		.await
		.expect("silent DELETE exceeded the test guard");
	assert_http_timeout(result.expect_err("silent DELETE succeeded"));
	server.abort();
}

fn assert_http_timeout(error: crate::Error) {
	let Error::Http(source) = error else {
		panic!("expected an HTTP timeout error");
	};
	let error = source
		.downcast_ref::<reqwest::Error>()
		.expect("HTTP errors preserve the reqwest source");
	assert!(error.is_timeout(), "expected timeout error, got {error}");
}

fn test_client() -> Client {
	let timeout = Duration::from_millis(100);
	Client::build(DialPolicy::any(), timeout, timeout).unwrap()
}

#[test]
fn bearer_token_is_validated_and_never_printed() {
	let refused = [
		"",
		" ",
		"\t \n",
		"can ary",
		" canary",
		"canary ",
		"can\tary",
		"can\r\nary",
		"can\0ary",
		"can\x7fary",
		"canary\u{e9}",
	];
	for token in refused {
		let err = Bearer::new(token).unwrap_err();
		assert!(matches!(err, Error::InvalidBearerToken), "{token:?}: {err:?}");
		assert_eq!(format!("{err} {err:?}"), "invalid bearer token InvalidBearerToken");
	}

	let bearer = Bearer::new("canary-._~+/=").unwrap();
	assert_eq!(bearer.0, "Bearer canary-._~+/=");
	assert!(bearer.0.is_sensitive());
	let printed = format!("{bearer:?} {bearer:#?}");
	assert!(printed.contains("redacted") && !printed.contains("canary"), "{printed}");
}

#[test]
#[tracing_test::traced_test]
fn connected_logs_only_origin() {
	let url: Url = "https://user:secret@example.com/stream/key?jwt=canary-7f3e"
		.parse()
		.expect("WHEP URL");

	super::whip::log_connected(&url);
	super::whep::log_connected(&url);

	assert!(logs_contain("whip client connected"));
	assert!(logs_contain("whep client connected"));
	assert!(logs_contain("origin=https://example.com"));
	for secret in ["/stream/key", "jwt", "canary-7f3e", "user", "secret", "user:secret"] {
		assert!(!logs_contain(secret), "client logs leaked {secret}");
	}
}

async fn pull(client: &Client, url: Url) -> crate::Result<()> {
	let origin = moq_tokio::origin::spawn();
	client
		.pull(Pull::new(url, &origin, moq_net::Path::from_static("output")))
		.await
}

#[tokio::test]
async fn dial_policy_refuses_before_http() {
	kio::clock::host_time();
	let client = Client::new(Config {
		policy: DialPolicy::public(),
	})
	.unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = listener.local_addr().unwrap().port();
	for host in ["127.0.0.1", "localhost", "[::ffff:127.0.0.1]", "127.1", "0x7f000001"] {
		let url: Url = format!("http://{host}:{port}/whep?token=secret").parse().unwrap();
		tokio::select! {
			result = client.delete(url.clone(), None) => assert!(matches!(result, Err(Error::DialRefused)), "{host}: {result:?}"),
			_ = listener.accept() => panic!("sent DELETE to {host}"),
		}
		tokio::select! {
			result = pull(&client, url) => assert!(matches!(result, Err(Error::DialRefused)), "{host}: {result:?}"),
			_ = listener.accept() => panic!("connected to {host}"),
		}
	}
	let result = pull(&client, "ftp://example.org/".parse().unwrap()).await;
	assert!(matches!(result, Err(Error::DialRefused)), "{result:?}");
}

// Only the test endpoint bypasses DNS filtering. Redirects still go through the real resolver.
#[cfg(feature = "server")]
#[tokio::test]
async fn dial_policy_checks_redirects_and_answers() {
	use axum::{Router, response::Redirect, routing::post};
	use str0m::{Candidate, change::SdpOffer};
	use tokio::net::TcpListener;
	kio::clock::host_time();
	let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = tcp.local_addr().unwrap().port();
	let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let peer = udp.local_addr().unwrap();
	let app = Router::new()
		.route(
			"/literal",
			post(move || async move { Redirect::temporary(&format!("http://127.0.0.1:{port}/")) }),
		)
		.route(
			"/name",
			post(move || async move { Redirect::temporary(&format!("http://localhost:{port}/")) }),
		)
		.route("/scheme", post(|| async { Redirect::temporary("ftp://example.org/") }))
		.route(
			"/ice",
			post(move |body: String| async move {
				let mut rtc = crate::session::rtc_config().build(kio::clock::now().into_std());
				rtc.add_local_candidate(Candidate::host(peer, "udp").unwrap());
				rtc.sdp_api()
					.accept_offer(SdpOffer::from_sdp_string(&body).unwrap())
					.unwrap()
					.to_sdp_string()
			}),
		);
	let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let policy = DialPolicy::public();
	let mut client = Client::new(Config { policy: policy.clone() }).unwrap();
	client.http = builder_with_timeouts(&policy, CONNECT_TIMEOUT, REQUEST_TIMEOUT)
		.resolve("endpoint.test", server.local_addr().unwrap())
		.build()
		.unwrap();
	let serve = axum::serve(server, app);
	let check = async {
		for path in ["literal", "name", "scheme", "ice"] {
			let url = format!("http://endpoint.test/{path}").parse().unwrap();
			let result = pull(&client, url).await;
			assert!(matches!(result, Err(Error::DialRefused)), "{path}: {result:?}");
		}
	};
	let mut buf = [0; 1500];
	tokio::select! {
		_ = serve => panic!("server ended"),
		_ = tcp.accept() => panic!("followed a refused redirect"),
		_ = udp.recv_from(&mut buf) => panic!("checked a refused candidate"),
		_ = check => {}
	}
}

#[test]
fn mixed_ice_candidates() {
	let body = "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
		a=candidate:1 1 udp 123 10.0.0.1 1234 typ host\r\n\
		m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
		a=mid:0\r\na=sendonly\r\na=rtpmap:111 opus/48000/2\r\n\
		a=candidate:2 1 udp 123 1.1.1.1 5678 typ srflx raddr 10.0.0.1 rport 1234\r\n";
	let (unrestricted, _) = answer(body, &DialPolicy::default()).unwrap();
	assert_eq!(unrestricted.session.ice_candidates().count(), 1);
	let (filtered, _) = answer(body, &DialPolicy::public()).unwrap();
	assert_eq!(filtered.session.ice_candidates().count(), 0);
	assert_eq!(
		filtered.media_lines[0].ice_candidates().next().unwrap().addr(),
		"1.1.1.1:5678".parse().unwrap()
	);
}

/// An answer gives the ICE password str0m reads from it, also when str0m reads only part of it.
#[test]
fn an_answer_gives_the_password_str0m_reads() {
	let session = "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n";
	let media = |mid: &str, password: &str| {
		format!(
			"m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=sendonly\r\n\
			a=rtpmap:111 opus/48000/2\r\na=ice-ufrag:u\r\na=ice-pwd:{password}\r\n"
		)
	};
	let password = |body: &str| answer(body, &DialPolicy::default()).unwrap().1;

	let whole = format!("{session}{}", media("0", "section"));
	assert_eq!(password(&whole).as_deref(), Some("section"));

	let (first, rest) = (media("0", "read"), media("1", "dropped"));
	let partial =
		format!("{session}a=group:BUNDLE 1\r\na=ice-ufrag:u\r\na=ice-pwd:session\r\n{first}not sdp\r\n{rest}");
	assert_eq!(crate::sdp::ice_password(&partial), Some("dropped"));
	assert_eq!(password(&partial).as_deref(), Some("session"));
}

/// An answer is bounded as an offer is.
#[test]
fn an_answer_with_101_candidates_is_refused() {
	let parse = |count: u16| {
		let candidates: String = (0..count)
			.map(|n| format!("a=candidate:{n} 1 udp 1 1.1.1.1 {} typ host\r\n", 1000 + n))
			.collect();
		answer(
			&format!("v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n{candidates}"),
			&DialPolicy::default(),
		)
	};
	assert_eq!(parse(100).unwrap().0.session.ice_candidates().count(), 100);
	let refused = parse(101).err().unwrap();
	assert!(matches!(refused, Error::InvalidSdp(_)), "{refused:?}");
}

#[test]
fn mixed_dns_answers() {
	let local = "127.0.0.1:0".parse().unwrap();
	let public = "1.1.1.1:0".parse().unwrap();
	let policy = DialPolicy::public();
	let addrs = resolved([local, public, local].into_iter(), &policy).unwrap();
	assert_eq!(addrs.collect::<Vec<_>>(), [public]);
	assert!(resolved(std::iter::empty(), &policy).unwrap().next().is_none());
}

/// A fresh reqwest client per request would also open a new TCP connection.
#[cfg(feature = "server")]
#[tokio::test]
async fn signaling_reuses_connections_for_deletes_and_bearer_posts() {
	use axum::{Router, extract::ConnectInfo, routing::any};
	use std::net::SocketAddr;
	kio::clock::host_time();
	let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url: Url = format!("http://{}/", server.local_addr().unwrap()).parse().unwrap();
	let app = Router::new().route(
		"/",
		any(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
	);
	let serve = axum::serve(server, app.into_make_service_with_connect_info::<SocketAddr>());
	let check = async {
		let client = Client::new(Default::default()).unwrap();
		let bearer = Bearer::new("token").unwrap();
		for (method, auth) in [(Method::DELETE, None), (Method::POST, Some(&bearer))] {
			let peer = async || {
				let request = client.request(method.clone(), url.clone(), auth).unwrap();
				read_body(request.send().await.unwrap()).await.unwrap()
			};
			assert_eq!(peer().await, peer().await, "{method}");
		}
	};
	tokio::select! {
		_ = serve => panic!("server ended"),
		_ = check => {}
	}
}
