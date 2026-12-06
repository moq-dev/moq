//! SRT client (dial-out): connect to a remote SRT listener and bridge it to MoQ.
//!
//! The mirror of the crate's listener: where that binds a listener and accepts
//! callers, this *dials* a remote `srt://host:port` as an SRT caller and bridges
//! MPEG-TS in one of two directions, selected by the stream-id `m=` mode it sends:
//!
//! - **[`Client::publish`] (push / restream)**: call with `m=publish`, read a MoQ
//!   broadcast from an origin, re-mux it to MPEG-TS with [`moq_mux`], and send it
//!   to the remote listener. This restreams MoQ out to a remote SRT ingest.
//! - **[`Client::pull`] (ingest)**: call with `m=request`, receive the remote's
//!   MPEG-TS, demux it with [`moq_mux`], and publish the result into an origin as
//!   an ordinary MoQ broadcast. This ingests a remote SRT source.
//!
//! It reuses the same MPEG-TS <-> moq bridge and the server's
//! per-frame pacing; only the SRT caller transport is new. The `m=` mode we *send*
//! is the remote's view (it publishes to us on `m=request`, receives from us on
//! `m=publish`), the inverse of the local direction: a local pull asks the remote
//! to send (`m=request`), a local push tells the remote to receive (`m=publish`).

use std::net::SocketAddr;
use std::time::Duration;

use srt_tokio::SrtSocket;
use srt_tokio::options::KeySize;

use crate::server::{configure, serve_publish, serve_subscribe, settled, track};
use crate::{Config, Export, Import, Passphrase, Result};

/// An SRT caller that can publish a MoQ broadcast or pull a remote stream.
#[derive(Debug, Clone)]
pub struct Client {
	/// The remote SRT listener to call.
	addr: SocketAddr,
	/// The resource to request, sent as the stream id's `r=` value.
	resource: String,
	/// The SRT receive latency, which [`publish`](Self::publish) also uses as the MPEG-TS
	/// release delay, but no less than a second.
	latency: Duration,
}

impl Client {
	/// Dial `addr` for `resource`, sent as the stream id's `r=` value, as `config` says.
	///
	/// Fails with [`Error::InvalidResource`](crate::Error::InvalidResource) if `resource`
	/// contains `,` or `=`, which delimit the stream id.
	pub fn new(addr: SocketAddr, resource: impl Into<String>, config: Config) -> Result<Self> {
		let resource = resource.into();
		if resource.contains([',', '=']) {
			return Err(crate::Error::InvalidResource(resource));
		}
		let Config { latency } = config;
		Ok(Self {
			addr,
			resource,
			latency,
		})
	}

	/// Push the [`Export`]'s broadcast out to the remote as MPEG-TS until the broadcast ends.
	pub async fn publish(&self, export: Export<'_>) -> Result<()> {
		let mut socket = self.call(Mode::Publish, export.passphrase.as_ref()).await?;
		let tracking = track(&mut socket, export.wire.clone());
		let options = crate::ts::Options {
			latency: self.latency,
			follow: export.follow,
			stitch: export.stitch,
		};
		settled(
			tracking,
			serve_subscribe(export.subscriber, export.broadcast.as_str(), socket, options),
		)
		.await
	}

	/// Pull a remote MPEG-TS stream into the [`Import`]'s broadcast, published as its ingest
	/// says, until the remote ends.
	///
	/// The finished broadcast then stays up for the ingest's [linger](moq_mux::Ingest::linger),
	/// as [`Publish::accept`](crate::Publish::accept) describes, and the future resolves after that.
	pub async fn pull(&self, import: Import<'_>) -> Result<()> {
		let Import {
			publisher,
			broadcast,
			ingest,
			program,
			wire,
			passphrase,
		} = import;
		let mut socket = self.call(Mode::Request, passphrase.as_ref()).await?;
		let tracking = track(&mut socket, wire);
		settled(
			tracking,
			serve_publish(publisher, broadcast.as_str(), socket, &ingest, program),
		)
		.await
	}

	/// Call the remote, encrypting with `passphrase` when there is one. It advertises AES-128,
	/// the size it keys with, since an srt-protocol listener accepting without a passphrase
	/// panics on a caller that advertises none.
	async fn call(&self, mode: Mode, passphrase: Option<&Passphrase>) -> Result<SrtSocket> {
		let stream_id = format!("#!::r={},m={}", self.resource, mode.as_str());
		let mut builder = SrtSocket::builder().latency(self.latency).set(configure);
		if let Some(passphrase) = passphrase {
			builder = builder.set(|options| {
				options.encryption.key_size = KeySize::AES128;
				options.encryption.passphrase = Some(passphrase.options());
			});
		}
		let socket = builder.call(self.addr, Some(&stream_id)).await?;
		let encrypted = passphrase.is_some();
		tracing::info!(addr = %self.addr, resource = %self.resource, mode = mode.as_str(), encrypted, "SRT caller connected");
		Ok(socket)
	}
}

/// The SRT stream-id `m=` mode sent to the remote, i.e. the remote's role.
#[derive(Clone, Copy)]
enum Mode {
	/// `m=publish`: the remote receives media from us (a local push).
	Publish,
	/// `m=request`: the remote sends media to us (a local pull).
	Request,
}

impl Mode {
	fn as_str(self) -> &'static str {
		match self {
			Mode::Publish => "publish",
			Mode::Request => "request",
		}
	}
}

#[cfg(test)]
mod tests {
	/// Build an origin producer, spawning its driver on the ambient runtime.
	fn produce_origin() -> moq_net::origin::Producer {
		let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		if tokio::runtime::Handle::try_current().is_ok() {
			tokio::spawn(moq_net::clock::run(driver));
		} else {
			// A sync test: nothing polls the driver, and dropping it would tear
			// the origin down, so leak it and rely on the synchronous half.
			std::mem::forget(driver);
		}
		producer
	}

	use std::io;
	use std::net::SocketAddr;
	use std::time::Duration;

	use srt_protocol::protocol::pending_connection::ConnectionReject;
	use srt_tokio::access::RejectReason;

	use super::*;
	use crate::server::{Reject, Request, Server};

	/// An SRT server on an ephemeral loopback port.
	async fn loopback() -> (Server, SocketAddr) {
		kio::clock::host_time(); // real SRT sockets
		let server = Server::bind("127.0.0.1:0".parse().unwrap(), Config::default())
			.await
			.unwrap();
		let addr = server.local_addr();
		(server, addr)
	}

	/// Loopback: dial the crate's own server with `m=publish`. The server classifies it
	/// as a publish, accepts it (completing the SRT handshake), and the caller connects.
	/// Proves the new caller path: handshake + the `#!::r=..,m=publish` stream id routing
	/// to a server [`Request::Publish`]. (A full MoQ->TS->MoQ media round-trip is left to
	/// integration coverage; the TS bridge itself is shared with the tested server path.)
	#[tokio::test]
	async fn publish_caller_connects_and_routes() {
		let (mut server, addr) = loopback().await;

		// Server accepts the publish so the caller's handshake completes; it ingests into
		// a throwaway origin and returns the routed direction + resource.
		let origin = produce_origin();
		let server_task = tokio::spawn(async move {
			let request = server.accept().await.expect("a request");
			let resource = request.resource().to_string();
			let is_publish = matches!(request, Request::Publish(_));
			if let Request::Publish(publish) = request {
				// Runs until the caller disconnects, then closes at once.
				let mut import = Import::new(&origin, moq_net::Path::from_static("ingested/cam0"));
				import.ingest.linger = Duration::ZERO;
				publish.accept(import).await.ok();
			}
			(resource, is_publish)
		});

		// Caller: dial with m=publish, then drop (we only assert connect + routing).
		let caller = tokio::spawn(async move {
			Client::new(addr, "cam0", Config::default())
				.unwrap()
				.call(Mode::Publish, None)
				.await
		});

		let socket = kio::clock::timeout(Duration::from_secs(10), caller)
			.await
			.expect("caller timed out")
			.expect("caller task")
			.expect("SRT caller should connect");
		drop(socket);

		let (resource, is_publish) = kio::clock::timeout(Duration::from_secs(10), server_task)
			.await
			.expect("server timed out")
			.expect("server task");
		assert_eq!(resource, "cam0");
		assert!(is_publish, "m=publish should route to a server Publish request");
	}

	/// Loopback: dial with `m=request`; the server classifies it as a play and
	/// accepts it, so the caller connects. Proves the `#!::r=..,m=request` stream id
	/// routes to a server [`Request::Play`].
	#[tokio::test]
	async fn request_caller_connects_and_routes() {
		let (mut server, addr) = loopback().await;

		// Empty origin: the play accept parks waiting for the broadcast, which is
		// fine -- the caller still connects, and the test aborts the wait.
		let origin = produce_origin();
		let consumer = origin.consume();
		let server_task = tokio::spawn(async move {
			let request = server.accept().await.expect("a request");
			let resource = request.resource().to_string();
			let is_play = matches!(request, Request::Play(_));
			if let Request::Play(play) = request {
				play.accept(Export::new(&consumer, moq_net::Path::from_static("live/cam0")))
					.await
					.ok();
			}
			(resource, is_play)
		});

		let caller = tokio::spawn(async move {
			Client::new(addr, "cam0", Config::default())
				.unwrap()
				.call(Mode::Request, None)
				.await
		});

		let socket = kio::clock::timeout(Duration::from_secs(10), caller)
			.await
			.expect("caller timed out")
			.expect("caller task")
			.expect("SRT caller should connect");
		drop(socket);

		let (resource, is_play) = kio::clock::timeout(Duration::from_secs(10), server_task)
			.await
			.expect("server timed out")
			.expect("server task");
		assert_eq!(resource, "cam0");
		assert!(is_play, "m=request should route to a server Play request");
	}

	/// Reject a caller server-side and hand back the error it saw.
	///
	/// The server is driven inline rather than on its own task: [`Publish::reject`]
	/// only hands the verdict to the listener, so dropping the [`Server`] before the
	/// caller's handshake completes stops the listener that still owes it the
	/// rejection packet, and the caller times out instead.
	async fn rejected(mode: Mode, reason: Reject, code: i32) {
		let (mut server, addr) = loopback().await;
		let client = Client::new(addr, "cam0", Config::default()).unwrap();

		let (_, err) = tokio::join!(
			async {
				match (mode, server.accept().await.expect("a request")) {
					(Mode::Publish, Request::Publish(request)) => request.reject(reason).await.unwrap(),
					(Mode::Request, Request::Play(request)) => request.reject(reason).await.unwrap(),
					_ => panic!("request routed in the wrong direction"),
				}
			},
			client.call(mode, None),
		);

		let err = match err {
			Ok(_) => panic!("rejected SRT caller connected"),
			Err(err) => err,
		};
		let crate::Error::Io(err) = err else {
			panic!("SRT rejection was not an I/O error: {err}");
		};
		assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
		assert_eq!(
			err.get_ref().and_then(|err| err.downcast_ref::<ConnectionReject>()),
			Some(&ConnectionReject::Rejected(RejectReason::CoreUnrecognized(code)))
		);
	}

	/// A caller's passphrase reaches the listener, which connects it.
	#[tokio::test]
	async fn a_passphrase_encrypts_the_call() {
		const PASSPHRASE: &str = "correct horse battery";
		let (mut server, addr) = loopback().await;
		let origin = produce_origin();
		let client = Client::new(addr, "cam0", Config::default()).unwrap();
		let passphrase: Passphrase = PASSPHRASE.parse().unwrap();
		let (_, called) = kio::clock::timeout(Duration::from_secs(10), async {
			tokio::join!(
				async {
					let Request::Publish(publish) = server.accept().await.expect("a request") else {
						panic!("m=publish must create a publish request");
					};
					let mut import = Import::new(&origin, moq_net::Path::from_static("ingested/cam0"));
					import.ingest.linger = Duration::ZERO;
					import.passphrase = Some(PASSPHRASE.parse().unwrap());
					// Runs until the caller hangs up, which dropping its socket below does, and
					// then fails for want of any media, which this test does not send.
					publish.accept(import).await.ok();
				},
				async {
					let called = client.call(Mode::Publish, Some(&passphrase)).await;
					called.map(drop)
				},
			)
		})
		.await
		.expect("the SRT handshake hung");
		called.expect("the caller with the passphrase connects");
	}

	#[tokio::test]
	async fn publish_rejection_carries_unauthorized_code() {
		rejected(Mode::Publish, Reject::Unauthorized, 1401).await;
	}

	#[tokio::test]
	async fn play_rejection_carries_unavailable_code() {
		rejected(Mode::Request, Reject::Unavailable, 1503).await;
	}
}
