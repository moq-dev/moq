use super::*;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use tower::ServiceExt;

fn cors(origins: &[&'static str]) -> Cors {
	Cors {
		origin: origins.iter().copied().map(HeaderValue::from_static).collect(),
	}
}

/// What a listener allowing `origins` answers `method` from `origin`.
async fn answer(origins: &[&'static str], method: Method, origin: &str) -> Response {
	let route = get(async || ([(header::VARY, "accept")], "body")).delete(async || StatusCode::NO_CONTENT);
	let router = cors(origins)
		.layer(Router::new().route("/", route), &[Method::GET, Method::DELETE])
		.unwrap();
	let request = Request::builder()
		.method(method)
		.uri("/")
		.header(header::ORIGIN, origin)
		.body(Body::empty())
		.unwrap();
	router.oneshot(request).await.unwrap()
}

/// Every value of `name`, in order.
fn values(response: &Response, name: header::HeaderName) -> Vec<&str> {
	let values = response.headers().get_all(name).iter();
	values.map(|value| value.to_str().unwrap()).collect()
}

const A: &str = "https://a.example";
const B: &str = "https://b.example";
const EVIL: &str = "https://evil.example";

#[tokio::test]
async fn a_wildcard_allows_every_origin() {
	let response = answer(&["*"], Method::GET, EVIL).await;
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN), ["*"]);
	assert_eq!(values(&response, header::VARY), ["accept"]);
	let body = axum::body::to_bytes(response.into_body(), 16).await.unwrap();
	assert_eq!(body, "body");
}

#[tokio::test]
async fn an_allowlist_echoes_only_its_origins() {
	for origin in [A, B] {
		let response = answer(&[A, B], Method::GET, origin).await;
		assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN), [origin]);
		// A cache must not serve one origin's answer to another.
		assert_eq!(values(&response, header::VARY), ["accept", "origin"]);
	}

	// CORS hides the response from the page; it does not refuse the request.
	for origins in [&[A, B][..], &[]] {
		let response = answer(origins, Method::GET, EVIL).await;
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN), [] as [&str; 0]);
		assert_eq!(values(&response, header::VARY), ["accept", "origin"]);
	}
}

#[tokio::test]
async fn a_preflight_is_answered_before_the_route() {
	for (origins, origin, allowed) in [
		(&["*"][..], EVIL, &["*"][..]),
		(&[A, B], B, &[B]),
		(&[A, B], EVIL, &[]),
		(&[], A, &[]),
	] {
		let response = answer(origins, Method::OPTIONS, origin).await;
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_ORIGIN), allowed);
		assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_METHODS), ["GET,DELETE"]);
		assert_eq!(values(&response, header::ACCESS_CONTROL_ALLOW_HEADERS), ["*"]);
	}
}

#[test]
fn a_wildcard_cannot_join_an_allowlist() {
	let error = cors(&["*", A]).layer(Router::new(), &[Method::GET]).unwrap_err();
	assert!(error.to_string().contains("cannot be combined"), "{error}");
}

/// The WebRTC gateway shares its pending sessions out by client address, so its routes need it
/// through the CORS layer and the listener that serves them.
#[tokio::test]
async fn served_routes_see_the_client_address() {
	use axum::extract::ConnectInfo;
	use std::net::SocketAddr;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	kio::clock::host_time(); // real sockets
	let route = get(async |ConnectInfo(remote): ConnectInfo<SocketAddr>| remote.to_string());
	let app = cors(&["*"])
		.layer(Router::new().route("/", route), &[Method::GET])
		.unwrap();
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	let addr = listener.local_addr().unwrap();
	let serving = tokio::spawn(serve(listener, app, None));

	let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
	let local = client.local_addr().unwrap().to_string();
	let request = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
	client.write_all(request).await.unwrap();
	let mut response = String::new();
	client.read_to_string(&mut response).await.unwrap();
	assert!(response.ends_with(&local), "{response}");
	serving.abort();
}
