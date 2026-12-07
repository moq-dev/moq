//! The auth client never routes a credential-bearing request through an environment proxy.
//!
//! Proxy variables are process-global, so this is its own test binary and its only test.

use moq_auth::{Client, Grant, Prefix, Prefixes, Request, Transport};
use tokio::net::TcpListener;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn environment_proxy_is_ignored() {
	// The proxy is a listener that records any connection; a request sent to it is the bug.
	let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	proxy.set_nonblocking(true).unwrap();
	let proxy_url = format!("http://{}", proxy.local_addr().unwrap());

	// SAFETY: nothing else runs yet: this is the process's only test, and the runtime that
	// spawns threads is built after the environment is set.
	unsafe {
		for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
			std::env::set_var(name, &proxy_url);
		}
		for name in ["NO_PROXY", "no_proxy"] {
			std::env::remove_var(name);
		}
	}

	let runtime = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.unwrap();
	runtime.block_on(async {
		let proxy = TcpListener::from_std(proxy).unwrap();

		let server = MockServer::start().await;
		let grant = Grant::new(Prefixes::from_iter(["".parse::<Prefix>().unwrap()]), Prefixes::new());
		Mock::given(method("POST"))
			.respond_with(ResponseTemplate::new(200).set_body_json(grant))
			.mount(&server)
			.await;

		let client = Client::new(server.uri().parse().unwrap(), None).unwrap();
		let request = Request::new("relay-1", Transport::Quic, "/demo/room");

		// Through the proxy the request would park there unanswered, so race it rather than hang.
		tokio::select! {
			reply = client.connect(request) => {
				reply.expect("the loopback server answers directly");
			}
			_ = proxy.accept() => panic!("the request went through the environment proxy"),
		}
	});
}
