use super::*;

const LOOPBACK: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

async fn server() -> Server {
	Server::bind(LOOPBACK, Config::default()).await.unwrap()
}

/// `Server` stays shareable and unwind safe, as 0.22.0 published it, whatever its mux holds.
#[test]
fn server_is_send_sync_and_unwind_safe() {
	fn assert<T: Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	assert::<Server>();
}

/// A Content-Type with parameters is still SDP; another type is not.
#[cfg(feature = "server")]
#[test]
fn sdp_content_type_ignores_parameters() {
	let sdp = |value: &str| {
		let mut headers = axum::http::HeaderMap::new();
		headers.insert(axum::http::header::CONTENT_TYPE, value.parse().unwrap());
		is_sdp(&headers)
	};
	assert!(sdp("application/sdp"));
	assert!(sdp("Application/SDP; charset=utf-8"));
	assert!(sdp(" application/sdp ;charset=utf-8"));
	assert!(!sdp("application/sdpx"));
	assert!(!sdp("text/plain; application/sdp"));
	assert!(!is_sdp(&axum::http::HeaderMap::new()));
}

/// A port something else holds fails the constructor, before anything reports
/// the server ready, rather than the first WHIP or WHEP request.
#[tokio::test]
async fn bind_fails_on_a_taken_port() {
	let taken = std::net::UdpSocket::bind(LOOPBACK).unwrap();
	let err = Server::bind(taken.local_addr().unwrap(), Config::default())
		.await
		.err()
		.expect("bound a taken port");
	assert!(matches!(err, crate::Error::Io(_)), "{err}");
}

/// The last clone of a server that accepted nothing releases its port.
#[tokio::test]
async fn dropping_the_server_releases_its_port() {
	let server = server().await;
	let addr = server.local_addr();
	let clone = server.clone();
	drop(server);
	std::net::UdpSocket::bind(addr).expect_err("a live clone keeps the port");

	drop(clone);
	// The abort only schedules the demux task to be dropped; yielding lets this
	// current-thread runtime run it, which drops its socket handle.
	tokio::task::yield_now().await;
	std::net::UdpSocket::bind(addr).expect("the dropped server kept its port");
}

/// Only a live session terminates, once.
#[tokio::test]
async fn terminate_finds_only_live_sessions() {
	let server = server().await;
	let id = "11111111-1111-1111-1111-111111111111";
	assert!(!server.terminate(id), "never registered");
	let _cancel = server.register_session(id.to_string());
	assert!(server.terminate(id), "registered");
	assert!(!server.terminate(id), "already terminated");
	let _cancel = server.register_session(id.to_string());
	server.unregister_session(id);
	assert!(!server.terminate(id), "ended on its own");
}

/// A session's `Location` keeps the path the router is mounted under, without the query, and
/// percent-encodes UTF-8.
#[cfg(feature = "server")]
#[test]
fn session_location_extends_the_request_path() {
	for (uri, location) in [
		("/whip/live/cam0?token=secret", "/whip/live/cam0/session-id"),
		("/whip/caf\u{e9}", "/whip/caf%C3%A9/session-id"),
	] {
		let uri: Uri = uri.parse().unwrap();
		assert_eq!(session_location(&uri, "session-id").expect("header value"), location);
	}
}
