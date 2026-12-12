//! The auth client never routes a credential-bearing request through an environment proxy.
//!
//! Proxy variables are process-global, so the test runs in a child process given them.

use moq_auth::{Client, Grant, Prefix, Prefixes, Request, Transport};
use tokio::net::TcpListener;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn environment_proxy_is_ignored() {
	// A free port for the proxy, chosen before the child starts with it in its environment.
	let port = std::net::TcpListener::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
		.port();
	let proxy_url = format!("http://127.0.0.1:{port}");

	let env = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
		.into_iter()
		.fold(test_env::Env::without(&["NO_PROXY", "no_proxy"]), |env, name| {
			env.set(name, &proxy_url)
		});
	if !env.isolate() {
		return;
	}
	// The child inherited the parent's choice, so read the port back rather than picking again.
	let port: u16 = std::env::var("HTTP_PROXY")
		.unwrap()
		.rsplit(':')
		.next()
		.unwrap()
		.parse()
		.unwrap();

	let runtime = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.unwrap();
	runtime.block_on(async {
		// The proxy is a listener that fails the test when anything reaches it.
		let proxy = TcpListener::bind(("127.0.0.1", port)).await.unwrap();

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
