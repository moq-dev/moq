//! The shared transport contract over QUIC, WebTransport, and WebSocket, on the simulator.

use std::{net::SocketAddr, sync::Arc, task::Poll, time::Duration};

use kio::Waiter;
use moq_tokio::quic::{
	driver::{client, connection::Connection, endpoint, server, sim},
	web,
};

use crate::contract::{Limits, PROTOCOL, Watch, web as server_contract};

const SERVER: &str = "10.0.0.1:443";

/// A listening server, and a client that dials it over a clean path 20 ms long there and back.
struct Pair {
	server: endpoint::Endpoint,
	client: endpoint::Endpoint,
	config: client::Config,
}

impl Pair {
	fn new(alpn: &str, limits: Limits) -> Self {
		let network = sim::Network::new(1);
		let (server, client): (SocketAddr, SocketAddr) = (SERVER.parse().unwrap(), "10.0.0.2:4433".parse().unwrap());
		for (from, to) in [(client, server), (server, client)] {
			network.path(from, to, |path| path.latency = Duration::from_millis(10));
		}

		let mut tls = moq_tokio::tls::Listen::default();
		tls.generate = vec!["localhost".into()];
		let tls = tls.server_config(vec![alpn.as_bytes().to_vec()]).unwrap();
		let mut accept = server::Config::new(tls);
		limits.apply(&mut accept.transport.limits);

		let mut tls = moq_tokio::tls::Connect::default();
		tls.trust = moq_tokio::tls::Trust::Insecure;
		let mut tls = tls.build().unwrap();
		tls.alpn_protocols = vec![alpn.as_bytes().to_vec()];
		let mut config = client::Config::new(Arc::new(tls));
		limits.apply(&mut config.transport.limits);

		Self {
			server: network
				.endpoint(server, endpoint::Config::default().with_server(accept))
				.unwrap(),
			client: network.endpoint(client, Default::default()).unwrap(),
			config,
		}
	}

	async fn connect(&self) -> (Connection, Connection) {
		let connecting = self
			.client
			.connect(&self.config, SERVER.parse().unwrap(), "localhost")
			.unwrap();
		tokio::join!(async { connecting.await.unwrap() }, accept(&self.server))
	}
}

/// The next connection to finish its handshake; the dialer reports why any other did not.
async fn accept(endpoint: &endpoint::Endpoint) -> Connection {
	loop {
		let incoming = endpoint.accept().await.unwrap();
		if let Ok(connecting) = incoming.accept()
			&& let Ok(connection) = connecting.await
		{
			return connection;
		}
	}
}

impl Watch for web::recv::Stream {
	fn poll_closed(&mut self, waiter: &Waiter) -> Poll<Result<(), Self::Error>> {
		self.poll_closed(waiter)
	}
}

mod quic {
	use super::*;

	fn run(
		limits: Limits,
		forward: impl AsyncFnOnce(web::Session, web::Session),
		backward: impl AsyncFnOnce(web::Session, web::Session),
	) {
		kio::clock::sim::run(async {
			let pair = Pair::new(PROTOCOL, limits);
			let (client, server) = pair.connect().await;
			forward(web::Session::raw(client), web::Session::raw(server)).await;
			let (client, server) = pair.connect().await;
			backward(web::Session::raw(server), web::Session::raw(client)).await;
		});
	}

	session_contract!(run);
	quic_contract!(run);
	cases!(run: a_moq_session_delivers);
}

mod webtransport {
	use super::*;

	async fn sessions(pair: &Pair) -> (web::Session, web::Session) {
		let (client, server) = pair.connect().await;
		let url: url::Url = "https://localhost/".parse().unwrap();
		let request = web::ConnectRequest::new(url).with_protocol(PROTOCOL);
		let (client, server) = tokio::join!(web::Session::connect(client, request), async {
			let request = web::Request::accept(server).await.unwrap();
			let response = web::ConnectResponse::new(http::StatusCode::OK).with_protocol(PROTOCOL);
			request.respond(response).await
		});
		(client.unwrap(), server.unwrap())
	}

	fn run(
		limits: Limits,
		forward: impl AsyncFnOnce(web::Session, web::Session),
		backward: impl AsyncFnOnce(web::Session, web::Session),
	) {
		kio::clock::sim::run(async {
			let pair = Pair::new(web::ALPN, limits);
			let (client, server) = sessions(&pair).await;
			forward(client, server).await;
			let (client, server) = sessions(&pair).await;
			backward(server, client).await;
		});
	}

	session_contract!(run);
	quic_contract!(run);
	cases!(run: a_moq_session_delivers);
}

mod webtransport_server {
	use super::*;

	struct Server(endpoint::Endpoint);

	impl server_contract::Server for Server {
		type Conn = Connection;
		type Request = web::Request;
		type Session = web::Session;

		async fn accept(&self) -> Connection {
			accept(&self.0).await
		}

		async fn handshake(conn: Connection) -> Result<web::Request, String> {
			web::Request::accept(conn).await.map_err(|err| err.to_string())
		}

		async fn respond(request: web::Request, protocol: Option<&str>) -> Result<web::Session, String> {
			let mut response = web::ConnectResponse::new(http::StatusCode::OK);
			response.protocol = protocol.map(str::to_string);
			request.respond(response).await.map_err(|err| err.to_string())
		}

		async fn reject(request: web::Request, status: http::StatusCode) -> Result<(), String> {
			request.reject(status).await.map_err(|err| err.to_string())
		}

		fn close(session: &web::Session, code: u64, reason: &str) {
			session.connection().close(code.try_into().unwrap(), reason);
		}

		fn evicted(session: &web::Session) -> u64 {
			session.stats().credit.evicted
		}
	}

	fn run(limits: Limits, case: impl AsyncFnOnce(server_contract::Dial<Server>)) {
		kio::clock::sim::run(async {
			let pair = Pair::new(web::ALPN, limits);
			let dial = server_contract::Dial {
				server: Server(pair.server.clone()),
				addr: SERVER.parse().unwrap(),
				endpoint: pair.client.clone(),
				config: pair.config.clone(),
			};
			case(dial).await;
		});
	}

	web_contract!(run);
}

mod websocket {
	use super::*;

	async fn sessions(limits: Limits) -> (qmux::Session, qmux::Session, impl Future<Output = ()>) {
		let mut config = qmux::Config::new(qmux::Version::QMux01);
		limits.apply(&mut config.limits);
		let alpn = format!("{}{PROTOCOL}", qmux::Version::QMux01.prefix());
		let (client, server) = tokio::io::duplex(64 * 1024);
		let client = qmux::ws::Upgraded::new(client, &alpn).with_session_config(config.clone());
		let server = qmux::ws::Upgraded::new(server, &alpn).with_session_config(config);
		let (client, server) = tokio::join!(client.connect(), server.accept());
		let ((client, client_driver), (server, server_driver)) = (client.unwrap(), server.unwrap());
		(client, server, async {
			tokio::join!(client_driver, server_driver);
		})
	}

	fn run(
		limits: Limits,
		forward: impl AsyncFnOnce(qmux::Session, qmux::Session),
		backward: impl AsyncFnOnce(qmux::Session, qmux::Session),
	) {
		kio::clock::sim::run(async {
			let (client, server, driver) = sessions(limits).await;
			let _driver = kio::clock::sim::spawn(driver);
			forward(client, server).await;
			let (client, server, driver) = sessions(limits).await;
			let _driver = kio::clock::sim::spawn(driver);
			backward(server, client).await;
		});
	}

	session_contract!(run);
	cases!(run: a_moq_session_delivers);
}
