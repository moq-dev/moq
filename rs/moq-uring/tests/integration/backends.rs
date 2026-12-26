//! moq-tokio's transport contract over this crate's own QUIC and WebTransport.
//!
//! Unsupported local kernels skip loudly; CI_STRICT makes CI refuse them.

#![cfg(feature = "quic")]

use std::task::Poll;

use kio::Waiter;
use moq_tokio::quic::driver as tokio_driver;
use moq_uring::quic;

use crate::{
	contract::{Limits, PROTOCOL, Watch, web as server_contract},
	support,
};

impl Watch for quic::web::recv::Stream {
	fn poll_closed(&mut self, waiter: &Waiter) -> Poll<Result<(), Self::Error>> {
		self.poll_closed(waiter)
	}
}

impl Watch for moq_tokio::quic::web::recv::Stream {
	fn poll_closed(&mut self, waiter: &Waiter) -> Poll<Result<(), Self::Error>> {
		self.poll_closed(waiter)
	}
}

fn listen(handle: &moq_uring::Handle, alpn: &str, limits: Limits) -> quic::Endpoint {
	let mut server = quic::server::Config::new(support::certs().expect("certificates").server(&[alpn]));
	limits.apply(&mut server.transport.limits);
	support::listen(handle, server)
}

/// Run `body` on a worker, or skip loudly without io_uring.
fn block_on(body: impl AsyncFnOnce(moq_uring::Handle)) {
	let Some(mut worker) = support::worker("contract") else {
		return;
	};
	let handle = worker.handle();
	worker.block_on(body(handle)).expect("worker");
}

mod raw {
	use super::*;

	fn run(
		limits: Limits,
		forward: impl AsyncFnOnce(quic::web::Session, quic::web::Session),
		backward: impl AsyncFnOnce(quic::web::Session, quic::web::Session),
	) {
		block_on(async |handle| {
			let server = listen(&handle, PROTOCOL, limits);
			let client = support::dialer(&handle);
			let mut config = support::dial_config(PROTOCOL);
			limits.apply(&mut config.transport.limits);
			let connect = async || {
				let dial = client.connect(&config, server.local_addr(), "localhost");
				let (client, server) = futures_util::future::join(dial, server.accept()).await;
				(
					quic::web::Session::raw(client.unwrap()),
					quic::web::Session::raw(server.unwrap()),
				)
			};
			let (client, server) = connect().await;
			forward(client, server).await;
			let (client, server) = connect().await;
			backward(server, client).await;
		});
	}

	session_contract!(run);
	quic_contract!(run);

	#[test]
	fn a_moq_session_delivers() {
		run(Default::default(), moq, moq);
	}
}

/// Run a MoQ session over streams that never leave the worker.
async fn moq<T, R>(tx: T, rx: R)
where
	T: moq_net::transport::poll::Session + 'static,
	R: moq_net::transport::poll::Session + 'static,
	moq_uring::transport::Local<T>: moq_net::transport::poll::Boxable,
	moq_uring::transport::Local<R>: moq_net::transport::poll::Boxable,
{
	use moq_uring::transport::Local;
	crate::contract::a_moq_session_delivers(Local::new(tx), Local::new(rx)).await;
}

/// moq-tokio's client, on a runtime of its own, against this crate's server.
mod webtransport {
	use super::*;

	use moq_tokio::quic::web as tokio_web;

	/// The server, for the contract to dial.
	pub struct Server(quic::Endpoint);

	impl server_contract::Server for Server {
		type Conn = quic::Connection;
		type Request = quic::web::Request;
		type Session = quic::web::Session;

		async fn accept(&self) -> quic::Connection {
			self.0.accept().await.unwrap()
		}

		fn handshake(conn: quic::Connection) -> impl Future<Output = Result<quic::web::Request, String>> {
			// Not an `async fn`, since the future guards the connection before its first poll.
			let accept = quic::web::Request::accept(conn);
			async move { accept.await.map_err(|err| err.to_string()) }
		}

		async fn respond(request: quic::web::Request, protocol: Option<&str>) -> Result<quic::web::Session, String> {
			let mut response = quic::web::ConnectResponse::new(http::StatusCode::OK);
			response.protocol = protocol.map(str::to_string);
			request.respond(response).await.map_err(|err| err.to_string())
		}

		async fn reject(request: quic::web::Request, status: http::StatusCode) -> Result<(), String> {
			request.reject(status).await.map_err(|err| err.to_string())
		}

		fn close(session: &quic::web::Session, code: u64, reason: &str) {
			let code = quic::VarInt::from_u64(code).unwrap();
			session.connection().close(code, reason);
		}

		fn evicted(session: &quic::web::Session) -> u64 {
			session.stats().credit.evicted
		}
	}

	pub fn dial(limits: Limits, body: impl AsyncFnOnce(server_contract::Dial<Server>)) {
		block_on(async |handle| {
			// The client's endpoint runs here, while the worker's thread awaits its sessions.
			let runtime = tokio::runtime::Builder::new_multi_thread()
				.worker_threads(1)
				.enable_all()
				.build()
				.expect("runtime");
			let _entered = runtime.enter();
			let server = listen(&handle, tokio_web::ALPN, limits);
			let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
			let mut config = tokio_driver::client::Config::new(support::client_tls(&[tokio_web::ALPN]));
			limits.apply(&mut config.transport.limits);
			let dial = server_contract::Dial {
				addr: server.local_addr(),
				server: Server(server),
				endpoint: tokio_driver::endpoint::Endpoint::new(Default::default(), socket).expect("endpoint"),
				config,
			};
			body(dial).await;
		});
	}

	fn run(
		limits: Limits,
		forward: impl AsyncFnOnce(tokio_web::Session, quic::web::Session),
		backward: impl AsyncFnOnce(quic::web::Session, tokio_web::Session),
	) {
		dial(limits, async |dial| {
			let connect = async || {
				let (client, server) = dial.connect().await;
				let url: url::Url = "https://localhost/".parse().unwrap();
				let request = tokio_web::ConnectRequest::new(url).with_protocol(PROTOCOL);
				let (client, server) = futures_util::future::join(
					tokio_web::Session::connect(client, request),
					server_contract::serve::<Server>(server),
				)
				.await;
				(client.unwrap(), server)
			};
			let (client, server) = connect().await;
			forward(client, server).await;
			let (client, server) = connect().await;
			backward(server, client).await;
		});
	}

	session_contract!(run);
	quic_contract!(run);

	#[test]
	fn a_moq_session_delivers() {
		run(Default::default(), moq, moq);
	}
}

/// What a peer driving HTTP/3 by hand gets, and what this server adds to the contract: it never
/// leaves a connection behind that another handle still holds.
mod webtransport_server {
	use super::*;

	use futures_util::FutureExt;
	use server_contract::{CROWDED, Peer, Server as _, ended_by, settings, settle};

	use crate::contract::within;

	use super::webtransport::{Server, dial};

	web_contract!(dial);

	/// Naming a subprotocol the peer did not offer fails, and closes the connection the caller
	/// still holds: the peer picks what it offers, so it controls this path.
	#[test]
	fn an_abandoned_handshake_closes_the_connection() {
		dial(CROWDED, async |dial| {
			let (conn, accepted) = dial.connect().await;
			let peer = Peer::new(conn).await;
			let request = within("the CONNECT", Server::handshake(accepted.clone()))
				.await
				.unwrap();
			assert!(Server::respond(request, Some("never-offered")).await.is_err());
			within("our end", accepted.closed()).await;
			within("the peer's end", peer.conn.closed()).await;
		});
	}

	/// A handshake dropped before its first poll, or while it waits for SETTINGS or the CONNECT,
	/// closes the connection the caller still holds.
	#[test]
	fn a_cancelled_handshake_closes_the_connection() {
		dial(CROWDED, async |dial| {
			for (polled, settled) in [(false, false), (true, false), (true, true)] {
				let (conn, accepted) = dial.connect().await;
				let mut handshake = Box::pin(Server::handshake(accepted.clone()));
				if polled {
					assert!((&mut handshake).now_or_never().is_none(), "nothing arrived");
				}
				let mut control = conn.open_uni(Default::default()).await.unwrap();
				if settled {
					control.write_all(&settings()[..]).await.unwrap();
					settle(&conn).await;
					assert!((&mut handshake).now_or_never().is_none(), "no CONNECT arrived");
				}
				drop(handshake);
				within("our end", accepted.closed()).await;
				let err = within("the peer's end", conn.closed()).await;
				let tokio_driver::connection::Error::ApplicationClosed(close) = err else {
					panic!("no application code: {err:?}");
				};
				assert_eq!(close.error_code.into_inner(), 0x101, "H3_GENERAL_PROTOCOL_ERROR");
			}
		});
	}

	/// The request reaches the caller whole, and its query may hold a credential, so it stays out
	/// of `Debug`.
	#[test]
	fn a_request_redacts_its_query() {
		dial(CROWDED, async |dial| {
			let (conn, accepted) = dial.connect().await;
			let _peer = Peer::new(conn).await;
			let request = within("the CONNECT", Server::handshake(accepted)).await.unwrap();
			assert_eq!(request.request().url.path(), "/room");
			assert_eq!(request.request().url.query(), Some("token=abc"));
			assert_eq!(request.request().protocols, [PROTOCOL.to_string()]);
			let debug = format!("{request:?}");
			assert!(
				debug.contains("/room") && !debug.contains("token=abc"),
				"query leaked: {debug}"
			);
		});
	}

	/// The last handle's drop delivers a close capsule by itself.
	#[test]
	fn a_dropped_session_delivers_its_close() {
		dial(CROWDED, async |dial| {
			assert_eq!(ended_by(&dial, drop).await.0, 0);
		});
	}
}
