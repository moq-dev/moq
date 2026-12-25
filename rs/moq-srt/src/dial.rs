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

use kodecs_srt::{Dial, MediaDirection, StreamId};

use crate::server::{options, serve_publish, serve_subscribe};
use crate::srt::Connection;
use crate::ts::Join;
use crate::{Config, Encryption, Export, Import, Result};

/// An SRT caller that can publish a MoQ broadcast or pull a remote stream.
#[derive(Debug, Clone)]
pub struct Client {
	/// The remote SRT listener to call.
	addr: SocketAddr,
	/// The resource to request, sent as the stream id's `r=` value.
	resource: String,
	/// The stream id [`publish`](Self::publish) sends.
	publish: StreamId,
	/// The stream id [`pull`](Self::pull) sends.
	request: StreamId,
	/// The latency to request when dialing.
	latency: Duration,
	/// Where the caller's socket binds.
	network: crate::srt::Network,
}

impl Client {
	/// Dial `addr` for `resource`, sent as the stream id's `r=` value, as `config` says.
	///
	/// Fails with [`Error::InvalidResource`](crate::Error::InvalidResource) if `resource`
	/// contains `,` or `=`, which delimit the stream id, or makes a stream id longer than
	/// SRT's 512 bytes.
	pub fn new(addr: SocketAddr, resource: impl Into<String>, config: Config) -> Result<Self> {
		let resource = resource.into();
		if resource.contains([',', '=']) {
			return Err(crate::Error::InvalidResource(resource));
		}
		let stream_id = |mode: Mode| StreamId::try_from(format!("#!::r={resource},m={}", mode.as_str())).ok();
		let (Some(publish), Some(request)) = (stream_id(Mode::Publish), stream_id(Mode::Request)) else {
			return Err(crate::Error::InvalidResource(resource));
		};
		let (latency, network) = config.into_parts();
		Ok(Self {
			addr,
			resource,
			publish,
			request,
			latency,
			network,
		})
	}

	/// Push the [`Export`]'s broadcast out to the remote as MPEG-TS until the broadcast ends.
	///
	/// Unlike [`Played::serve`](crate::Played::serve), this also pushes a broadcast that already
	/// finished, while its publisher still serves it.
	pub async fn publish(&self, export: Export<'_>) -> Result<()> {
		let encryption = export.encryption()?;
		let socket = self.call(Mode::Publish, encryption.as_ref()).await?;
		serve_subscribe(socket, self.addr, export, Join::Any).await
	}

	/// Pull a remote MPEG-TS stream into the [`Import`]'s broadcast, published as its ingest
	/// says, until the remote ends.
	///
	/// The finished broadcast then stays up for the ingest's [linger](moq_mux::Ingest::linger),
	/// as [`Publish::accept`](crate::Publish::accept) describes, and the future resolves after that.
	pub async fn pull(&self, import: Import<'_>) -> Result<()> {
		import.selection()?;
		let encryption = import.encryption()?;
		let socket = tokio::select! {
			biased;
			() = import.ingest.stop.stopped() => return Ok(()),
			result = self.call(Mode::Request, encryption.as_ref()) => result?,
		};
		serve_publish(socket, self.addr, import).await
	}

	/// Call the remote, encrypting with `encryption` when there is one.
	pub(crate) async fn call(&self, mode: Mode, encryption: Option<&Encryption>) -> Result<Connection> {
		let (stream_id, direction) = match mode {
			Mode::Publish => (&self.publish, MediaDirection::Send),
			Mode::Request => (&self.request, MediaDirection::Receive),
		};
		let dial = Dial {
			remote: self.addr,
			local: None,
			stream_id: Some(stream_id.clone()),
			encryption: encryption.map(|encryption| encryption.toward(direction)),
		};
		let socket = crate::srt::call(&self.network, dial, options(self.latency)?).await?;
		let negotiated = socket.negotiated();
		tracing::info!(
			addr = %self.addr,
			resource = %self.resource,
			mode = mode.as_str(),
			encrypted = encryption.is_some(),
			key_size = encryption.map(|encryption| encryption.key_size.as_str()),
			send_latency = ?negotiated.peer_latency(),
			recv_latency = ?negotiated.latency(),
			"SRT caller connected",
		);
		Ok(socket)
	}
}

/// The SRT stream-id `m=` mode sent to the remote, i.e. the remote's role.
#[derive(Clone, Copy)]
pub(crate) enum Mode {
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

	use kodecs_srt::Reason;
	use kodecs_srt::access::{RejectReason, ServerRejectReason};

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

	/// Reject a caller server-side and check the rejection it saw, and the code on the wire.
	async fn rejected(mode: Mode, reason: Reject, expected: ServerRejectReason, code: i32) {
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
			err.get_ref().and_then(|err| err.downcast_ref::<Reason>()),
			Some(&Reason::Refused(RejectReason::Server(expected)))
		);
		assert_eq!(i32::from(RejectReason::Server(expected)), code);
	}

	/// A caller's passphrase and chosen AES key size reach the listener, which connects it.
	#[tokio::test]
	async fn a_passphrase_encrypts_the_call() {
		const PASSPHRASE: &str = "correct horse battery";
		let (mut server, addr) = loopback().await;
		let origin = produce_origin();
		let client = Client::new(addr, "cam0", Config::default()).unwrap();
		for key_size in [crate::KeySize::Aes128, crate::KeySize::Aes192, crate::KeySize::Aes256] {
			let mut encryption = Encryption::new(PASSPHRASE.parse().unwrap());
			encryption.key_size = key_size;
			let (_, called) = kio::clock::timeout(Duration::from_secs(10), async {
				tokio::join!(
					async {
						let Request::Publish(publish) = server.accept().await.expect("a request") else {
							panic!("m=publish must create a publish request");
						};
						let mut import = Import::new(&origin, moq_net::Path::from_static("ingested/cam0"));
						import.ingest.linger = Duration::ZERO;
						import.encryption = Some(Encryption::new(PASSPHRASE.parse().unwrap()));
						// Runs until the caller hangs up, which dropping its socket below does, and
						// then fails for want of any media, which this test does not send.
						publish.accept(import).await.ok();
					},
					async {
						let called = client.call(Mode::Publish, Some(&encryption)).await;
						called.map(drop)
					},
				)
			})
			.await
			.expect("the SRT handshake hung");
			called.unwrap_or_else(|err| panic!("the caller with {key_size:?} failed to connect: {err}"));
		}
	}

	// libsrt puts a rejection on the wire as 1000 plus its reason, so its predefined
	// `SRT_REJX_UNAUTHORIZED` (1401) and `SRT_REJX_DOWN` (1503) travel as 2401 and 2503.

	#[tokio::test]
	async fn publish_rejection_carries_unauthorized_code() {
		rejected(
			Mode::Publish,
			Reject::Unauthorized,
			ServerRejectReason::Unauthorized,
			2401,
		)
		.await;
	}

	#[tokio::test]
	async fn play_rejection_carries_unavailable_code() {
		rejected(Mode::Request, Reject::Unavailable, ServerRejectReason::Down, 2503).await;
	}

	#[test]
	fn a_resource_too_long_for_the_stream_id_is_refused() {
		let addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
		let fits = "a".repeat(512 - "#!::r=,m=publish".len());
		Client::new(addr, fits.clone(), Config::default()).expect("a 512-byte stream id fits");
		let err = Client::new(addr, format!("{fits}a"), Config::default()).unwrap_err();
		assert!(matches!(err, crate::Error::InvalidResource(_)), "{err}");
	}
}

#[cfg(test)]
mod libsrt;
