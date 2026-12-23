//! HTTP-server side: accept WHIP/WHEP offers from remote clients.
//!
//! Accepts offers that publish into [`moq_net::origin::Producer`] (WHIP
//! / `server publish`) and pull from [`moq_net::origin::Consumer`] (WHEP /
//! `server subscribe`). The HTTP listener itself is the caller's
//! responsibility; the `moq-cli` `rtc` subcommand mounts the bundled axum
//! routers (the `server` feature) under an HTTP server.

pub mod whep;
pub mod whip;

mod mux;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use mux::fuzz::{seeds as stun_seeds, stun};

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

#[cfg(feature = "server")]
use axum::Router;
#[cfg(feature = "server")]
use axum::http::{HeaderValue, StatusCode, Uri};
use tokio::sync::oneshot;

use crate::Result;
use mux::Mux;
pub(crate) use mux::Route;

/// The result of a WHIP/WHEP [`whip::accept`] / [`whep::accept`]: the SDP answer
/// to return to the client, plus an opaque resource id for the `Location` header
/// (the RFC 9725 session resource URL).
pub struct Response {
	/// Opaque id identifying the negotiated session, for the `Location` header.
	pub resource_id: String,
	/// The SDP answer body (`Content-Type: application/sdp`).
	pub answer: String,
	session: AcceptedSession,
}

impl Response {
	/// A handle that tells when the session connects, or that it ended first.
	///
	/// Take it before [`Self::run`], which consumes the response. It resolves only while
	/// `run` is polled, or once the response is dropped.
	pub fn connected(&self) -> Connected {
		Connected(self.session.session.connected())
	}

	/// Run until peer disconnect, DELETE, ingest stop, or error.
	/// A WHEP session also ends `Ok` once its broadcast ends cleanly and it has sent the last
	/// frames, closing the peer connection.
	pub async fn run(self) -> Result<()> {
		self.session.run().await
	}
}

/// Whether an accepted session connected, from [`Response::connected`].
///
/// Connected means ICE connected: the peer completed connectivity checks. It does not confirm
/// that the peer shares the HTTP client's address, and the DTLS handshake may still be
/// unfinished and can still fail.
#[derive(Clone)]
pub struct Connected(kio::Consumer<bool>);

impl Connected {
	/// Wait until the session connects (`true`), or ends without ever connecting (`false`).
	///
	/// A session that connected stays `true`, even for a first wait after it ended.
	/// [`Response::run`] returns why a session ended.
	pub async fn wait(&self) -> bool {
		self.0
			.wait(|connected| if **connected { Poll::Ready(()) } else { Poll::Pending })
			.await
			.is_ok()
	}
}

impl std::fmt::Debug for Connected {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Connected").finish_non_exhaustive()
	}
}

impl std::fmt::Debug for Response {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Response")
			.field("resource_id", &self.resource_id)
			.field("answer", &self.answer)
			.finish_non_exhaustive()
	}
}

/// The negotiated session runner behind [`Response::run`]: holds the mux
/// registration for the session's lifetime, and unregisters the session from
/// the server registry on drop. Built by [`whip::accept`] / [`whep::accept`]
/// (descendant modules, so the private fields are in scope there).
struct AcceptedSession {
	session: crate::session::Session,
	registration: mux::Registration,
	cancel: oneshot::Receiver<()>,
	kind: Kind,
	_resource: Resource,
}

enum Kind {
	Whip { stop: moq_mux::Stop, linger: Duration },
	Whep,
}

impl AcceptedSession {
	async fn run(self) -> Result<()> {
		let Self {
			mut session,
			registration,
			cancel,
			kind,
			_resource,
		} = self;
		let role = match &kind {
			Kind::Whip { .. } => "whip server",
			Kind::Whep => "whep server",
		};
		let stopped = async {
			match &kind {
				Kind::Whip { stop, .. } => stop.stopped().await,
				Kind::Whep => std::future::pending().await,
			}
		};
		tokio::select! {
			biased;
			_ = stopped => {},
			_ = cancel => tracing::debug!(role, "webrtc session terminated by DELETE"),
			res = session.run() => crate::session::end(role, res)?,
		}
		// Release the mux registration before lingering. A DELETE can race ICE loss.
		drop(registration);
		if let Kind::Whip { stop, linger } = kind {
			session.finish_ingest(&stop, linger).await?;
		}
		Ok(())
	}
}

struct Resource {
	server: Server,
	resource_id: String,
}

impl Drop for Resource {
	fn drop(&mut self) {
		self.server.unregister_session(&self.resource_id);
	}
}

/// Build the `Location` header for a negotiated session by appending the
/// resource id to the request path, preserving whatever prefix the router is
/// mounted under.
#[cfg(feature = "server")]
pub(crate) fn session_location(uri: &Uri, resource_id: &str) -> Option<HeaderValue> {
	let base = uri.path().trim_end_matches('/');
	let path = if base.is_empty() {
		format!("/{resource_id}")
	} else {
		format!("{base}/{resource_id}")
	};
	// A request path may carry raw UTF-8, which a header value can't hold, so
	// percent-encode every non-ASCII byte; the router decodes it back.
	let mut encoded = String::with_capacity(path.len());
	for byte in path.bytes() {
		match byte.is_ascii() {
			true => encoded.push(char::from(byte)),
			false => encoded.push_str(&format!("%{byte:02X}")),
		}
	}
	HeaderValue::from_str(&encoded).ok()
}

/// Configuration shared by both `server publish` and `server subscribe`.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Public UDP socket addresses advertised as ICE host candidates, each sent
	/// as given in its own `candidate` line of the SDP answer. A port of 0 takes
	/// the bound port (the shared port's, for [`Server::feed`]), so a public IP can
	/// sit in front of an OS-picked port.
	///
	/// If empty, the server advertises the bound address, substituting loopback
	/// when the socket is bound to an unspecified address. That works for
	/// loopback testing but not behind NAT.
	pub ice_candidates: Vec<SocketAddr>,
}

/// Shared WebRTC media state: the UDP mux and live sessions behind [`whip::accept`] and [`whep::accept`].
#[derive(Clone)]
pub struct Server {
	inner: Arc<Inner>,
}

struct Inner {
	/// The shared media socket and its demux. Every WHIP/WHEP session shares
	/// this one UDP port, demuxed by ICE ufrag, whether bound here or fed from a
	/// port other stacks share.
	mux: Mux,
	/// Live sessions keyed by resource id, each holding a cancel sender the
	/// session task selects on. Lets [`Server::terminate`] (and the bundled
	/// `DELETE` route) end a session by its `Location` id.
	sessions: Mutex<HashMap<String, oneshot::Sender<()>>>,
	/// One consumer per bundled WHIP request, handed to its session on acceptance.
	#[cfg(feature = "server")]
	ingests: kio::Producer<()>,
}

impl Server {
	/// Bind the shared media socket at `addr` and serve WHIP and WHEP sessions on it.
	///
	/// Every session shares this one UDP port, so a deployment opens exactly one
	/// media port in its firewall; port 0 lets the OS pick one. Fails if the
	/// socket cannot be bound, or an advertised candidate is invalid. Dropping
	/// the last clone, and every session it accepted, releases the port.
	pub async fn bind(addr: SocketAddr, config: Config) -> Result<Self> {
		let mux = Mux::bind(addr, &config.ice_candidates).await?;
		Ok(Self::new(mux))
	}

	/// Serve WHIP and WHEP sessions on a UDP port shared with other stacks, such as
	/// a QUIC listener's (`moq_tokio::quic::demux::Demux::webrtc`, or
	/// `moq_relay::Relay::webrtc`).
	///
	/// ICE, DTLS, and RTP arrive from `webrtc`, replies leave from the shared port,
	/// and each session pins the remote its ICE selected to WebRTC until it ends or
	/// ICE moves, so that tuple keeps reaching it whatever its datagrams look like.
	/// [`Self::local_addr`] is the shared port's address. Fails if no listening
	/// socket is attached to the feed yet, or an advertised candidate is invalid.
	/// Once the feed ends (see
	/// [`WebRtc::poll_recv`](moq_tokio::quic::demux::WebRtc::poll_recv)), every
	/// session closes and new ones are refused. Must run inside a tokio runtime,
	/// which reads the feed.
	pub fn feed(webrtc: moq_tokio::quic::demux::WebRtc, config: Config) -> Result<Self> {
		let mux = Mux::feed(webrtc, &config.ice_candidates)?;
		Ok(Self::new(mux))
	}

	#[cfg(feature = "test-support")]
	/// Run a shared WebRTC mux on a simulated socket.
	pub fn simulated(socket: kuic::sim::udp::Socket) -> Result<Self> {
		Ok(Self::new(Mux::simulated(socket)?))
	}

	#[cfg(feature = "test-support")]
	/// Assert that all simulated sessions and mux routes have been released.
	pub fn assert_idle(&self) {
		assert!(self.inner.sessions.lock().unwrap().is_empty());
		self.inner.mux.assert_idle();
	}

	fn new(mux: Mux) -> Self {
		Self {
			inner: Arc::new(Inner {
				mux,
				sessions: Mutex::new(HashMap::new()),
				#[cfg(feature = "server")]
				ingests: kio::Producer::new(()),
			}),
		}
	}

	/// Wait for all sessions started by this server's [`Self::publish_router`] instances.
	///
	/// Fire each router's [`moq_mux::Ingest::stop`] first to prevent further admissions.
	/// Callers of [`whip::accept`] drive and await their own sessions.
	#[cfg(feature = "server")]
	pub async fn wait_ingests(&self) {
		let _ = self.inner.ingests.wanted_changed(true).await;
	}

	/// The shared media mux.
	pub(crate) fn mux(&self) -> &Mux {
		&self.inner.mux
	}

	/// The address the shared media socket is bound to: this server's own, or the
	/// shared port's when [fed](Self::feed).
	pub fn local_addr(&self) -> SocketAddr {
		self.inner.mux.local_addr()
	}

	/// Router for `server publish` (WHIP), publishing each session as `ingest` says and capping
	/// each at `rate` (see [`whip::Request::rate`]). Mount
	/// under whichever HTTP path the deployment prefers (`/whip`, `/`, ...).
	///
	/// The router derives the broadcast name from the request path and performs
	/// no authentication. To own the route and authorize requests yourself
	/// (resolving the broadcast name from a verified token), skip the router and
	/// call [`whip::accept`] directly from your own handler. Only with the `server` feature.
	#[cfg(feature = "server")]
	pub fn publish_router(
		&self,
		publisher: moq_net::origin::Producer,
		ingest: moq_mux::Ingest,
		rate: Option<moq_net::bandwidth::Limit>,
	) -> Router {
		whip::router(self.clone(), publisher, ingest, rate)
	}

	/// Router for `server subscribe` (WHEP). Mount under whichever HTTP path
	/// the deployment prefers (`/whep`, `/`, ...).
	///
	/// The router derives the broadcast name from the request path and performs
	/// no authentication. To own the route and authorize requests yourself
	/// (resolving the broadcast name from a verified token), skip the router and
	/// call [`whep::accept`] directly from your own handler. Only with the `server` feature.
	#[cfg(feature = "server")]
	pub fn subscribe_router(&self, subscriber: moq_net::origin::Consumer) -> Router {
		self.whep_router(whep::Config::new(subscriber))
	}

	/// [`subscribe_router`](Self::subscribe_router) as `config` says, such as resolving catalog
	/// references through a wider origin than it serves. Only with the `server` feature.
	///
	/// # Panics
	///
	/// If [`whep::Config::references`] has another root than [`whep::Config::subscriber`].
	#[cfg(feature = "server")]
	pub fn whep_router(&self, config: whep::Config) -> Router {
		whep::router(self.clone(), config)
	}

	/// Register a session under its resource id, returning the cancel receiver.
	/// Called by [`whip::accept`] / [`whep::accept`] before returning the
	/// negotiated session runner.
	pub(crate) fn register_session(&self, resource_id: String) -> oneshot::Receiver<()> {
		let (tx, rx) = oneshot::channel();
		self.inner.sessions.lock().unwrap().insert(resource_id, tx);
		rx
	}

	/// Drop a session's registry entry once it has ended on its own.
	pub(crate) fn unregister_session(&self, resource_id: &str) {
		self.inner.sessions.lock().unwrap().remove(resource_id);
	}

	/// Terminate a negotiated session by its resource id (the `Location` path
	/// component from the WHIP/WHEP response). Returns `true` if a live session
	/// was found and signalled to stop; the session task then releases its
	/// broadcast announcement and mux registration. Embedders that own their own
	/// HTTP routing call this to honor a WHIP/WHEP `DELETE`; the bundled routers
	/// already wire it to the `DELETE` method.
	pub fn terminate(&self, resource_id: &str) -> bool {
		if let Some(cancel) = self.inner.sessions.lock().unwrap().remove(resource_id) {
			let _ = cancel.send(());
			true
		} else {
			false
		}
	}
}

/// Whether a request's `Content-Type` is `application/sdp`, ignoring any parameters
/// such as `charset`.
#[cfg(feature = "server")]
pub(crate) fn is_sdp(headers: &axum::http::HeaderMap) -> bool {
	headers
		.get(axum::http::header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.split(';').next())
		.is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/sdp"))
}

/// Shared `DELETE` handler for both bundled routers: parse the resource id from
/// the trailing path segment and terminate the matching session.
#[cfg(feature = "server")]
pub(crate) fn delete(server: &Server, path: &str) -> StatusCode {
	match crate::sdp::parse_resource_id(path) {
		Ok(id) if server.terminate(&id.to_string()) => StatusCode::OK,
		Ok(_) => StatusCode::NOT_FOUND,
		Err(_) => StatusCode::BAD_REQUEST,
	}
}

#[cfg(test)]
mod tests {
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

	#[tokio::test]
	async fn terminate_unknown_session_is_false() {
		assert!(!server().await.terminate("00000000-0000-0000-0000-000000000000"));
	}

	#[tokio::test]
	async fn terminate_registered_session_once() {
		let server = server().await;
		let id = "11111111-1111-1111-1111-111111111111";
		let _cancel = server.register_session(id.to_string());
		assert!(server.terminate(id), "first terminate finds the session");
		assert!(!server.terminate(id), "second terminate is a no-op");
	}

	#[tokio::test]
	async fn unregister_drops_the_entry() {
		let server = server().await;
		let id = "22222222-2222-2222-2222-222222222222";
		let _cancel = server.register_session(id.to_string());
		server.unregister_session(id);
		assert!(!server.terminate(id), "unregistered session can't be terminated");
	}

	#[cfg(feature = "server")]
	#[test]
	fn session_location_preserves_mount_path() {
		let uri: Uri = "/whip/live/cam0?token=secret".parse().unwrap();
		let location = session_location(&uri, "session-id").expect("header value");
		assert_eq!(location, "/whip/live/cam0/session-id");
	}

	#[cfg(feature = "server")]
	#[test]
	fn session_location_percent_encodes_utf8_paths() {
		let uri: Uri = "/whip/caf\u{e9}".parse().unwrap();
		let location = session_location(&uri, "session-id").expect("header value");
		assert_eq!(location, "/whip/caf%C3%A9/session-id");
	}
}
