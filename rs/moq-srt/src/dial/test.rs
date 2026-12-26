use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use kio::clock::sim;
use kodecs_srt::Reason;
use kodecs_srt::access::{RejectReason, ServerRejectReason};

use super::*;
use crate::server::{Reject, Request, Server};

/// The crate's own server on a simulated network, and a client that calls it for `cam0`.
async fn loopback() -> (Server, Client) {
	let network = kuic::sim::udp::Network::new(1);
	let config = |bind: &str| Config {
		sim: Some(crate::sim::Host {
			network: network.clone(),
			bind: bind.parse().unwrap(),
		}),
		..Config::default()
	};
	let addr = "10.0.0.1:9000".parse().unwrap();
	let server = Server::bind(addr, config("10.0.0.1:9000")).await.unwrap();
	(server, Client::new(addr, "cam0", config("10.0.0.2:0")).unwrap())
}

/// An origin driven for the rest of the simulation.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	drop(sim::spawn(moq_net::clock::run(driver)));
	producer
}

/// An import into `origin` that ends with its caller.
fn import(origin: &moq_net::origin::Producer) -> Import<'_> {
	let mut import = Import::new(origin, moq_net::Path::from_static("ingested/cam0"));
	import.ingest.linger = Duration::ZERO;
	import
}

/// A call connects and reaches the server as a request for its resource in its direction: the
/// handshake and the `#!::r=..,m=..` stream id routing. (The media round trip is the server
/// tests', which share the TS bridge.)
#[kio::test]
async fn a_caller_connects_and_routes() {
	for mode in [Mode::Publish, Mode::Request] {
		let (mut server, client) = loopback().await;
		let origin = produce_origin();
		let consumer = origin.consume();
		// Each session runs until the caller hangs up, moving no media.
		let serve = async {
			let request = server.accept().await.expect("a request");
			assert_eq!(request.resource(), "cam0");
			match (mode, request) {
				(Mode::Publish, Request::Publish(publish)) => publish.accept(import(&origin)).await.ok(),
				(Mode::Request, Request::Play(play)) => {
					let export = Export::new(&consumer, moq_net::Path::from_static("live/cam0"));
					play.accept(export).await.ok()
				}
				_ => panic!("m={} routed in the wrong direction", mode.as_str()),
			}
		};
		let dial = async { drop(client.call(mode, None).await.expect("the caller connects")) };
		kio::clock::timeout(Duration::from_secs(10), async { tokio::join!(serve, dial) })
			.await
			.expect("the session outlived its caller");
	}
}

/// A caller sees the listener's rejection, with the code libsrt puts on the wire: 1000 plus its
/// reason, so its predefined `SRT_REJX_UNAUTHORIZED` (1401) and `SRT_REJX_DOWN` (1503) travel as
/// 2401 and 2503.
#[kio::test]
async fn a_rejection_carries_its_code() {
	for (mode, reason, expected, code) in [
		(
			Mode::Publish,
			Reject::Unauthorized,
			ServerRejectReason::Unauthorized,
			2401,
		),
		(Mode::Request, Reject::Unavailable, ServerRejectReason::Down, 2503),
	] {
		let (mut server, client) = loopback().await;
		let reject = async {
			match (mode, server.accept().await.expect("a request")) {
				(Mode::Publish, Request::Publish(request)) => request.reject(reason).await.unwrap(),
				(Mode::Request, Request::Play(request)) => request.reject(reason).await.unwrap(),
				_ => panic!("request routed in the wrong direction"),
			}
		};
		let ((), called) = tokio::join!(reject, client.call(mode, None));
		let err = match called {
			Err(crate::Error::Io(err)) => err,
			Err(err) => panic!("SRT rejection was not an I/O error: {err}"),
			Ok(_) => panic!("rejected SRT caller connected"),
		};
		assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
		assert_eq!(
			err.get_ref().and_then(|err| err.downcast_ref::<Reason>()),
			Some(&Reason::Refused(RejectReason::Server(expected)))
		);
		assert_eq!(i32::from(RejectReason::Server(expected)), code);
	}
}

/// A caller's passphrase and chosen AES key size reach the listener, which connects it.
#[kio::test]
async fn a_passphrase_encrypts_the_call() {
	const PASSPHRASE: &str = "correct horse battery";
	let (mut server, client) = loopback().await;
	let origin = produce_origin();
	for key_size in [crate::KeySize::Aes128, crate::KeySize::Aes192, crate::KeySize::Aes256] {
		let mut encryption = Encryption::new(PASSPHRASE.parse().unwrap());
		encryption.key_size = key_size;
		let accept = async {
			let Request::Publish(publish) = server.accept().await.expect("a request") else {
				panic!("m=publish must create a publish request");
			};
			let mut import = import(&origin);
			import.encryption = Some(Encryption::new(PASSPHRASE.parse().unwrap()));
			// Runs until the caller hangs up, then fails for want of any media.
			publish.accept(import).await.ok();
		};
		let call = async { client.call(Mode::Publish, Some(&encryption)).await.map(drop) };
		let ((), called) = kio::clock::timeout(Duration::from_secs(10), async { tokio::join!(accept, call) })
			.await
			.expect("the SRT handshake hung");
		called.unwrap_or_else(|err| panic!("the caller with {key_size:?} failed to connect: {err}"));
	}
}

#[test]
fn a_resource_too_long_for_the_stream_id_is_refused() {
	let addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
	let fits = "a".repeat(512 - "#!::r=,m=publish".len());
	Client::new(addr, fits.clone(), Config::default()).expect("a 512-byte stream id fits");
	let err = Client::new(addr, format!("{fits}a"), Config::default()).unwrap_err();
	assert!(matches!(err, crate::Error::InvalidResource(_)), "{err}");
}
