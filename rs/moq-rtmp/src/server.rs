//! RTMP server: accept connections, and hand each pending request to the caller
//! as a [`Request`] to authorize.
//!
//! [`Server::accept`] runs the RTMP handshake and the connect command exchange
//! for each TCP connection (many concurrently, so a slow client doesn't block
//! others), then yields a [`Request`] once the client issues its `publish` or
//! `play` command. The caller inspects the app and stream key, makes an
//! authorization decision, and either:
//!
//! - **[`Request::Publish`]**: [`Publish::accept`] with an [`Import`] (ingest into
//!   an origin at a path) or [`Publish::reject`]. This is the contribution path
//!   (OBS, ffmpeg).
//! - **[`Request::Play`]**: [`Play::accept`] with an [`Export`] (serve a broadcast
//!   from an origin down to the player) or [`Play::reject`]. This is the egress path: a player
//!   (VLC, ffplay, mpv) pulls `rtmp://host/<app>/<key>` and we stream it back.
//!
//! This mirrors `moq-tokio`'s `Server` / `Request`, so the gateway stays
//! unopinionated about auth: the embedder (e.g. a relay verifying the stream key
//! as a JWT) owns that policy.
//!
//! RTMPS (RTMP over TLS): [`Server::with_tls`] with [`Tls::Optional`] makes the
//! listener terminate TLS before the RTMP handshake for any client that opens with
//! a ClientHello, so `rtmps://` and `rtmp://` clients share one port with no other
//! change; [`Tls::Required`] refuses the plaintext ones.
//! If you'd rather own the transport (custom TLS, a non-TCP socket, a test
//! pipe), accept the connection and complete any handshake yourself, then hand
//! the established stream to [`Request::handshake`]; everything here is generic over
//! the [`Stream`] trait.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::StreamExt;
use futures::future::{AbortHandle, Abortable, BoxFuture};
use futures::stream::FuturesUnordered;
use hang::catalog::{AudioCodec, AudioCodecKind, VideoCodecKind, VideoConfig};
use kodecs_rtmp::amf0::Amf0Value;
use kodecs_rtmp::handshake::{Handshake, HandshakeError, HandshakeStep, PeerType};
use kodecs_rtmp::sessions::{FourCcSupport, ServerSessionConfig, ServerSessionEvent, ServerSessionResult};
use kodecs_rtmp::time::RtmpTimestamp;
use moq_mux::catalog::{CatalogFormat, Stream as CatalogStream};
use moq_mux::container::flv::{Export as FlvExport, Import as FlvImport};
use moq_mux::select;
use moq_net::origin;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

use crate::Result;
use crate::dial::{Forward, Message, MessageKind};
use crate::flv;
use crate::session::ServerSession;
use rand::RngExt;

/// Read buffer size for pulling RTMP chunk-stream bytes off the socket.
const READ_BUFFER: usize = 16 * 1024;

/// How long a connection has to finish the handshake and issue its `publish` or
/// `play` before it is dropped. Bounds the lifetime (and socket / `pending` slot)
/// of a client that connects but never does either, so idle or half-open
/// connections can't accumulate without limit. With TLS this also covers the TLS
/// handshake.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum number of accepted sockets that can be handshaking or waiting for a
/// publish/play request at once; a new socket evicts the oldest waiter.
const MAX_PENDING_REQUESTS: usize = 128;

/// Budget for the TLS and RTMP handshake, before any application request.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum gap between media packets from an accepted publisher or a dialed pull.
///
/// A listener's play session has no equivalent,
/// which is why [`configure_socket`]'s keepalive is not optional.
pub(crate) const PUBLISH_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a play request may wait for its broadcast and initial FLV header
/// before the server rejects it.
const PLAY_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// TCP keepalive idle period before the kernel starts probing a silent peer, and
/// the interval between probes. Once a connection is publishing or playing it can
/// block in a `read` indefinitely, so without keepalive a half-open connection (a
/// peer that vanished without sending a FIN/RST, e.g. a yanked network cable)
/// would pin its broadcast forever.
/// Keepalive lets the kernel surface the dead peer as a read error, tearing the
/// session down. The values are generous enough not to disturb a healthy but
/// momentarily quiet connection.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

// Enhanced-RTMP FourCcInfoMask bit: this gateway forwards the codec. We demux FLV
// into MoQ without decoding, so `CanForward` (not `CanDecode`) is the honest bit.
const FOURCC_CAN_FORWARD: f64 = 0x04 as f64;

// Enhanced-RTMP FourCC codecs the FLV importer accepts on ingest. Keep in sync
// with `moq_mux::container::flv::Import`; an encoder that reads our advertised
// support may gate whether it sends these.
const INGEST_VIDEO_FOURCCS: [&[u8; 4]; 4] = [b"avc1", b"hvc1", b"av01", b"vp09"];
const INGEST_AUDIO_FOURCCS: [&[u8; 4]; 5] = [b"Opus", b"mp4a", b".mp3", b"ac-3", b"ec-3"];

// Enhanced-RTMP `capsEx` (CapsExMask) bit for multitrack audio/video: several
// tracks in one RTMP stream. We ingest and egress multitrack, so we advertise it.
const CAPS_EX_MULTITRACK: u32 = 0x02;

/// The enhanced-RTMP `capsEx` capabilities this gateway supports. We handle
/// multitrack on both ingest (demux several tracks) and egress (mux several
/// renditions); reconnect and the ModEx timestamp extensions are not supported.
const SUPPORTED_CAPS_EX: u32 = CAPS_EX_MULTITRACK;

#[derive(Clone, Debug)]
pub(crate) struct Capabilities {
	multitrack: bool,
	video: FourCcSupport,
	audio: FourCcSupport,
}

impl Default for Capabilities {
	fn default() -> Self {
		Self::new(0, FourCcSupport::default(), FourCcSupport::default())
	}
}

impl Capabilities {
	fn new(caps_ex: u32, mut video: FourCcSupport, mut audio: FourCcSupport) -> Self {
		let multitrack = caps_ex & CAPS_EX_MULTITRACK != 0;
		// Single-track players can also receive classic FLV CodecIDs.
		if !multitrack {
			video.fourccs.push(*b"avc1");
			audio.fourccs.extend([*b"mp4a", *b".mp3"]);
		}
		Self {
			multitrack,
			video,
			audio,
		}
	}

	/// Push sends one rendition per kind. An ingest's explicit list replaces
	/// the classic defaults for that kind, even when the list is empty.
	pub(crate) fn ingest(video: Option<FourCcSupport>, audio: Option<FourCcSupport>) -> Self {
		let classic = Self::default();
		Self {
			multitrack: false,
			video: video.unwrap_or(classic.video),
			audio: audio.unwrap_or(classic.audio),
		}
	}

	fn supports_video(&self, fourcc: &[u8; 4]) -> bool {
		self.video.any || self.video.fourccs.contains(fourcc)
	}

	fn supports_audio(&self, fourcc: &[u8; 4]) -> bool {
		self.audio.any || self.audio.fourccs.contains(fourcc)
	}
}

/// Enhanced-RTMP capabilities to echo in the connect `_result` command object, so
/// an enhanced encoder knows it may send these FourCC codecs on ingest and that
/// multitrack is negotiated.
fn advertised_connect_properties() -> HashMap<String, Amf0Value> {
	fn info_map(fourccs: &[&[u8; 4]]) -> Amf0Value {
		Amf0Value::Object(
			fourccs
				.iter()
				.map(|fourcc| {
					(
						String::from_utf8_lossy(*fourcc).into_owned(),
						Amf0Value::Number(FOURCC_CAN_FORWARD),
					)
				})
				.collect(),
		)
	}

	HashMap::from([
		("videoFourCcInfoMap".to_string(), info_map(&INGEST_VIDEO_FOURCCS)),
		("audioFourCcInfoMap".to_string(), info_map(&INGEST_AUDIO_FOURCCS)),
		("capsEx".to_string(), Amf0Value::Number(SUPPORTED_CAPS_EX as f64)),
	])
}

/// A bidirectional byte stream carrying an RTMP session.
///
/// A plaintext [`tokio::net::TcpStream`] for `rtmp://`, or a TLS stream you've
/// accepted for `rtmps://`. Implemented for every
/// `AsyncRead + AsyncWrite + Unpin + Send`, so [`Request::handshake`] and
/// [`Request`] work over whatever transport you bring.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// An RTMP connection accepted by [`Server`] or dialed by [`crate::Client::connect`]:
/// plaintext RTMP, or RTMPS over TLS.
///
/// This is the stream type behind a [`Server`]-produced [`Request`] (hence
/// `Request<Conn>`). Bring-your-own-transport callers using [`Request::handshake`]
/// keep their own stream type instead.
pub struct Conn(pub(crate) Transport);

/// What carries a [`Conn`].
pub(crate) enum Transport {
	/// A plaintext TCP connection (`rtmp://`).
	Plain(TcpStream),

	/// A TLS connection (`rtmps://`): terminated by [`Server::with_tls`], or dialed with
	/// [`crate::Connect::with_tls`]. Boxed because a `TlsStream` is large relative to a
	/// bare `TcpStream`.
	Tls(Box<tokio_rustls::TlsStream<TcpStream>>),
}

impl AsyncRead for Conn {
	fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		match &mut self.get_mut().0 {
			Transport::Plain(s) => Pin::new(s).poll_read(cx, buf),
			Transport::Tls(s) => Pin::new(s).poll_read(cx, buf),
		}
	}
}

impl AsyncWrite for Conn {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		match &mut self.get_mut().0 {
			Transport::Plain(s) => Pin::new(s).poll_write(cx, buf),
			Transport::Tls(s) => Pin::new(s).poll_write(cx, buf),
		}
	}

	fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match &mut self.get_mut().0 {
			Transport::Plain(s) => Pin::new(s).poll_flush(cx),
			Transport::Tls(s) => Pin::new(s).poll_flush(cx),
		}
	}

	fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match &mut self.get_mut().0 {
			Transport::Plain(s) => Pin::new(s).poll_shutdown(cx),
			Transport::Tls(s) => Pin::new(s).poll_shutdown(cx),
		}
	}
}

/// Backoff bounds after a failed `accept`. The listener is supervised for the process's lifetime,
/// so there is no give-up budget: the descriptor pressure or firewall rule behind a failed accept
/// clears on its own, and the next connection resets the escalation.
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(100);
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(5);

/// Which connections a [`Server`] serves: plaintext `rtmp://`, `rtmps://`, or both on one port.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum Tls {
	/// Plaintext `rtmp://` only.
	#[default]
	Off,
	/// `rtmps://` with this config alongside plaintext `rtmp://`, told apart by the
	/// client's first byte.
	Optional(std::sync::Arc<rustls::ServerConfig>),
	/// `rtmps://` only, so stream keys never cross the network unencrypted: a client
	/// that does not open with a TLS ClientHello is dropped at its first byte.
	Required(std::sync::Arc<rustls::ServerConfig>),
}

/// An RTMP server that yields each connection's pending request as a [`Request`].
///
/// Build it with [`bind`](Self::bind), optionally enable RTMPS with [`with_tls`](Self::with_tls),
/// then loop on [`accept`](Self::accept). The
/// handshake and the connect exchange happen inside `accept`, so a [`Request`] is
/// only produced once a client actually wants to publish or play.
pub struct Server {
	listener: TcpListener,

	/// When set, each accepted connection that opens with a ClientHello is
	/// TLS-terminated (RTMPS) before the RTMP handshake.
	tls: Option<tokio_rustls::TlsAcceptor>,

	/// Whether a connection that is not TLS is served as plaintext RTMP.
	plaintext: bool,

	/// In-flight handshakes; each resolves to a ready [`Request`], or `None` if
	/// the connection closed or errored before issuing a publish or play.
	pending: FuturesUnordered<BoxFuture<'static, (u64, Option<Request<Conn>>)>>,
	pending_order: BTreeMap<u64, AbortHandle>,
	next_pending: u64,

	/// Delay after a failed `accept`, doubling per consecutive failure. Lives on the server rather
	/// than inside [`accept`](Self::accept) so the escalation survives across calls, and resets on
	/// the next connection that does come in.
	accept_delay: Duration,

	/// While set, `accept` stops asking the listener until this instant. In-flight handshakes keep
	/// being polled meanwhile: a connection that already got through must not wait out a backoff
	/// earned by a different one.
	accept_retry: Option<kio::clock::Instant>,
}

impl Server {
	/// Bind an RTMP listener on `addr` (RTMP's well-known port is 1935).
	pub async fn bind(addr: SocketAddr) -> Result<Self> {
		let listener = TcpListener::bind(addr).await?;

		Ok(Self {
			listener,
			tls: None,
			plaintext: true,
			pending: FuturesUnordered::new(),
			pending_order: BTreeMap::new(),
			next_pending: 0,
			accept_delay: ACCEPT_RETRY_MIN,
			accept_retry: None,
		})
	}

	/// Serve RTMPS (`rtmps://`) on this port as `tls` says. The default, [`Tls::Off`],
	/// serves plaintext only. The config usually comes from
	/// `moq_tokio::tls::Listen::server_config` with an empty ALPN list.
	pub fn with_tls(mut self, tls: Tls) -> Self {
		(self.tls, self.plaintext) = match tls {
			Tls::Off => (None, true),
			Tls::Optional(config) => (Some(config.into()), true),
			Tls::Required(config) => (Some(config.into()), false),
		};
		self
	}

	/// The local address the listener is bound to.
	pub fn local_addr(&self) -> Result<SocketAddr> {
		Ok(self.listener.local_addr()?)
	}

	/// Wait for the next connection that wants to publish or play.
	///
	/// New connections are accepted and handshaked concurrently; this returns the
	/// next one to reach its `publish` or `play` command. Connections that close or
	/// error before either are dropped without surfacing here, and a failed accept
	/// backs off and retries, so this only ever resolves to a request.
	pub async fn accept(&mut self) -> Request<Conn> {
		loop {
			// Copied out so the timer arm below doesn't borrow `self` alongside the other two.
			let retry = self.accept_retry;

			tokio::select! {
				biased;
				// Drain cancelled handshakes before accepting another socket, bounding the futures too.
				// A handshake finished: yield its request, or skip a dead connection.
				Some((id, maybe)) = self.pending.next(), if !self.pending.is_empty() => {
					self.pending_order.remove(&id);
					if let Some(request) = maybe {
						return request;
					}
				}
				// A failed accept's backoff elapsed: start asking the listener again.
				() = sleep_until(retry), if retry.is_some() => self.accept_retry = None,

				// A new TCP connection: start its (TLS +) handshake concurrently. Paused while a
				// failed accept is backing off, so a persistent error doesn't busy-spin.
				res = self.listener.accept(), if retry.is_none() => match res {
					Ok((stream, peer)) => {
						// A connection got through, so whatever the last failure was has cleared.
						self.accept_delay = ACCEPT_RETRY_MIN;
						configure_socket(&stream, peer);
						let (tls, plaintext) = (self.tls.clone(), self.plaintext);
						if self.pending_order.len() == MAX_PENDING_REQUESTS {
							let (_, oldest) = self.pending_order.pop_first().unwrap();
							oldest.abort();
						}
						let id = self.next_pending;
						self.next_pending = self.next_pending.wrapping_add(1);
						let (abort, registration) = AbortHandle::new_pair();
						self.pending_order.insert(id, abort);
						self.pending.push(Box::pin(async move {
							let request = Abortable::new(async move {
								// The TLS handshake (if any) and the RTMP handshake share one
								// budget, so a client that stalls either is dropped.
								let outcome = kio::clock::timeout(REQUEST_TIMEOUT, async move {
									let conn = match tls {
										Some(acceptor) if starts_tls(&stream).await? => Conn(Transport::Tls(Box::new(
											kio::clock::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream))
												.await
												.map_err(|_| anyhow::anyhow!("RTMPS handshake timed out"))?
												.map_err(|e| anyhow::anyhow!("rtmps tls handshake: {e}"))?
												.into(),
										))),
										_ if !plaintext => {
											tracing::warn!(%peer, "refusing plaintext RTMP: this listener requires TLS (rtmps://)");
											return Ok(None);
										}
										_ => Conn(Transport::Plain(stream)),
									};
									accept_until_request(conn, peer, advertised_connect_properties).await
								})
								.await;
								match outcome {
									Ok(Ok(request)) => request,
									Ok(Err(err)) => {
										tracing::warn!(%peer, %err, "RTMP connection closed before publish/play");
										None
									}
									Err(_) => {
										tracing::warn!(%peer, "RTMP connection did not publish or play before timeout");
										None
									}
								}
							}, registration).await.ok().flatten();
							(id, request)
						}));
					}
					Err(err) => {
						// A failed accept must not take the listener down: the usual causes
						// (descriptor exhaustion, a connection the firewall dropped mid-handshake)
						// are per-connection or clear on their own, and none of them is a reason to
						// stop serving. Escalate the wait so a persistent one stops busy-spinning
						// instead of retrying ten times a second forever. Recorded as a deadline
						// rather than slept on here, so the loop keeps serving in-flight handshakes
						// through the pause.
						tracing::warn!(%err, "failed to accept RTMP connection; continuing");
						let wait = self.accept_delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0);
						self.accept_delay = (self.accept_delay * 2).min(ACCEPT_RETRY_MAX);
						self.accept_retry = Some(kio::clock::Instant::now().saturating_add(wait));
					}
				},
			}
		}
	}
}

/// The first byte of a TLS record carrying a ClientHello. RTMP's C0 is `0x03` (or `0x06`
/// for the legacy encrypted variant), so one byte tells the two apart.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// Whether the client opened with a TLS ClientHello, peeked without consuming it.
async fn starts_tls(stream: &TcpStream) -> io::Result<bool> {
	let mut first = [0u8; 1];
	if kio::clock::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first))
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS detection timed out"))??
		== 0
	{
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	Ok(first[0] == TLS_HANDSHAKE_RECORD)
}

/// Sleep until `at`, or park forever when there is nothing to wait for.
///
/// The `select!` arm that uses this is guarded on `at` being set; the pending branch keeps the arm
/// well-formed rather than leaving the macro with a `None` to unwrap.
async fn sleep_until(at: Option<kio::clock::Instant>) {
	match at {
		Some(at) => kio::clock::sleep_until(at).await,
		None => std::future::pending().await,
	}
}

/// Tune an RTMP TCP socket (accepted by the server or dialed by the client):
/// Nagle off for latency, keepalive on so a dead peer is reaped rather than
/// pinning a broadcast forever.
///
/// [`Server`] applies this to every socket it accepts. Call it yourself when you own
/// the listener and hand the stream to [`Request::handshake`]: the keepalive is the ONLY
/// thing bounding a play session whose viewer vanished without a FIN while its
/// broadcast was quiet. A media timeout covers the publish direction, but
/// nothing reads or writes on a silent play socket, so it would otherwise live until
/// the process restarted, holding its origin consumer open.
///
/// Both options are best-effort: a failure to set either is logged and ignored rather
/// than dropping an otherwise healthy connection.
pub fn configure_socket(stream: &TcpStream, peer: SocketAddr) {
	// Nagle off: RTMP is latency-sensitive and we write whole packets.
	if let Err(err) = stream.set_nodelay(true) {
		tracing::debug!(%peer, %err, "failed to set TCP_NODELAY");
	}
	let keepalive = TcpKeepalive::new()
		.with_time(KEEPALIVE_IDLE)
		.with_interval(KEEPALIVE_INTERVAL);
	if let Err(err) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
		tracing::debug!(%peer, %err, "failed to set TCP keepalive");
	}
}

/// What an accepted RTMP connection wants: to contribute media ([`Publish`]) or
/// to view it ([`Play`]).
///
/// Yielded by [`Server::accept`] / [`Request::handshake`] once the client issues its
/// `publish` or `play` command. Inspect [`app`](Self::app) /
/// [`stream_key`](Self::stream_key), then match to authorize the right
/// direction. Dropping it without accepting or rejecting closes the connection.
///
/// `S` is the underlying stream: [`Conn`] for a [`Server`]-produced request, or
/// your own transport when built via [`Request::handshake`].
#[non_exhaustive]
pub enum Request<S = Conn> {
	/// A client pushing media in (OBS, ffmpeg). Ingest it with [`Publish::accept`], or
	/// [`Publish::forward`] to also relay it to a remote server.
	Publish(Publish<S>),
	/// A client pulling media out (VLC, ffplay, mpv). Serve it with [`Play::accept`].
	Play(Play<S>),
}

impl<S: Stream> Request<S> {
	/// Run the RTMP handshake and connect exchange on an already-established byte
	/// stream, yielding the pending publish or play.
	///
	/// The bring-your-own-transport entry point: accept the connection (and, for
	/// `rtmps://`, complete the TLS handshake) yourself, then hand the stream here.
	/// When it is a `TcpStream`, call [`configure_socket`] on it first, as [`Server`]
	/// does. `peer` is the remote address, used for logging and [`Request::peer`].
	///
	/// Returns `Ok(None)` if the client disconnects before issuing `publish` or
	/// `play`, or withdraws it in the same read. The handshake must finish in five seconds; wrap the call in
	/// [`kio::clock::timeout`] to also bound the wait for a publish or play request.
	pub async fn handshake(stream: S, peer: SocketAddr) -> Result<Option<Self>> {
		accept_until_request(stream, peer, advertised_connect_properties)
			.await
			.map_err(crate::Error::session)
	}

	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		match self {
			Request::Publish(r) => r.app(),
			Request::Play(r) => r.app(),
		}
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	pub fn stream_key(&self) -> &str {
		match self {
			Request::Publish(r) => r.stream_key(),
			Request::Play(r) => r.stream_key(),
		}
	}

	/// The URL the client dialed, as its `connect` reported it in `tcUrl`.
	pub fn tc_url(&self) -> Option<&str> {
		match self {
			Request::Publish(r) => r.tc_url(),
			Request::Play(r) => r.tc_url(),
		}
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		match self {
			Request::Publish(r) => r.peer(),
			Request::Play(r) => r.peer(),
		}
	}
}

/// A pending RTMP publish (contribution), waiting on the caller to authorize it.
///
/// Inspect [`app`](Self::app) and [`stream_key`](Self::stream_key) (an
/// `rtmp://host/<app>/<key>` URL splits into these), then
/// [`accept`](Self::accept) the publish into an origin at a chosen broadcast
/// path, [`forward`](Self::forward) it there and to a remote server too, or
/// [`reject`](Self::reject) it. Dropping it without any of these closes the
/// connection.
///
/// `S` is the underlying stream: [`Conn`] for a [`Server`]-produced request, or
/// your own transport when built via [`Request::handshake`].
pub struct Publish<S = Conn> {
	stream: S,
	session: ServerSession,
	/// Session results produced alongside the publish command, processed once the
	/// publish is accepted.
	work: VecDeque<ServerSessionResult>,
	/// What the client sent before its publish was accepted, up to [`READ_BUFFER`], handled
	/// once it is.
	early: Vec<u8>,
	app: String,
	stream_key: String,
	tc_url: Option<String>,
	peer: SocketAddr,
}

/// How a failure of one leg of a [`Publish::forward_with`] affects the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Isolation {
	/// Either leg failing ends both, as [`Publish::forward`] does.
	#[default]
	Coupled,
	/// The local broadcast failing leaves the remote running: a refused path, a timestamp
	/// restart, or the broadcast closing. The remote failing still ends both.
	ProtectRemote,
}

/// How each leg of a [`Publish::forward_with`] ended.
///
/// A leg ended by the other's failure, or by the client's connection failing, reports that
/// same error.
#[derive(Clone, Debug)]
#[must_use = "either leg may have failed"]
#[non_exhaustive]
pub struct Forwarded {
	/// The broadcast published into the origin: `Ok` once it finished cleanly.
	pub local: Result<()>,
	/// The publish at the remote server: `Ok` when it ran until the client left or the
	/// [`Stop`](moq_mux::Stop) fired. Unpublishing there afterwards is best effort.
	pub remote: Result<()>,
}

impl Forwarded {
	/// Both legs ended by one failure.
	fn failed(err: crate::Error) -> Self {
		Self {
			local: Err(err.clone()),
			remote: Err(err),
		}
	}

	/// The first failure of either leg.
	fn joined(self) -> Result<()> {
		self.local.and(self.remote)
	}
}

impl<S: Stream> Publish<S> {
	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		&self.app
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	///
	/// Conventionally a publish secret; an embedder can treat it as a token (e.g.
	/// a moq-auth JWT) to authenticate the publish.
	pub fn stream_key(&self) -> &str {
		&self.stream_key
	}

	/// The URL the client dialed (`rtmp://host/<app>`), as its `connect` reported
	/// it in `tcUrl`, or `None` when it sent none. The only place a plaintext RTMP
	/// session carries the hostname it was addressed to; RTMPS has the SNI too.
	pub fn tc_url(&self) -> Option<&str> {
		self.tc_url.as_deref()
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		self.peer
	}

	/// Accept the publish: announce the [`Import`]'s broadcast in its publisher and pump the
	/// RTMP media into it, published as its ingest says, until the client disconnects.
	///
	/// The publisher is whatever the caller wants the media published into (e.g. a
	/// relay's shared origin, optionally re-rooted/scoped per the authenticated
	/// token). This future resolves when the connection ends, so callers usually
	/// run it on its own task.
	///
	/// A client that unpublishes (`deleteStream`) ends cleanly: the finished broadcast
	/// stays up for the ingest's [linger](moq_mux::Ingest::linger), and the future resolves
	/// after that. Dropping the future ends the linger early. A connection that drops without
	/// unpublishing closes the broadcast at once.
	pub async fn accept(self, import: Import<'_>) -> Result<()> {
		self.ingest(
			import,
			None::<std::future::Ready<Result<Forward<Conn>>>>,
			Isolation::Coupled,
		)
		.await
		.joined()
	}

	/// Accept the publish like [`accept`](Self::accept), and relay every message the
	/// client publishes to the remote [`Forward`] as it arrives: audio, video, and AMF0 data
	/// (`onMetaData`, cue points, captions), each with its payload and timestamp as sent,
	/// including script data and malformed tags the [`Import`] skips. The remote must
	/// accept whatever the client sends, its codecs and enhanced-RTMP multitrack included,
	/// since nothing is transcoded for it. A data message that does not decode as AMF0 ends
	/// the publish, as it does for [`accept`](Self::accept).
	///
	/// `dial` opens the remote publish, typically [`Client::forward`](crate::Client::forward)
	/// bounded by the caller's own deadline. It runs while the client waits for its reply, so
	/// the client is told its publish succeeded only once the remote accepted it, and is
	/// rejected when `dial` fails. `dial` starts only once the broadcast path is reserved, so a
	/// refused path never reaches the remote, and a client that leaves first drops `dial`
	/// unfinished, so a remote not yet asked to publish never is for a client already gone. The two legs end together: the remote failing, closing, or
	/// sending an error status closes the client's connection, a failure of the import (such
	/// as a timestamp restart) ends the remote's, and the client unpublishing or
	/// disconnecting does the same to the remote. The client runs at the remote's pace, as it
	/// would dialing the remote itself: a remote slower than the client backpressures it, and
	/// one that takes no data for the media deadline ends both legs. Use
	/// [`forward_with`](Self::forward_with) to keep the remote running when the import fails.
	pub async fn forward<R: Stream>(
		self,
		import: Import<'_>,
		dial: impl Future<Output = Result<Forward<R>>>,
	) -> Result<()> {
		self.forward_with(import, dial, Isolation::Coupled).await.joined()
	}

	/// Accept and relay the publish like [`forward`](Self::forward), with `isolation` deciding
	/// whether one leg outlives the other's failure, and report how each leg ended.
	///
	/// Under [`Isolation::ProtectRemote`] a broadcast path the origin refuses no longer rejects
	/// the client: `dial` runs anyway and the publish is only relayed. A local leg that fails
	/// ends its broadcast at once and is not reopened. The ingest's [`Stop`](moq_mux::Stop)
	/// ends both legs under either policy.
	pub async fn forward_with<R: Stream>(
		self,
		import: Import<'_>,
		dial: impl Future<Output = Result<Forward<R>>>,
		isolation: Isolation,
	) -> Forwarded {
		self.ingest(import, Some(dial), isolation).await
	}

	/// Wait until the client leaves, returning why. Race it against work done before
	/// answering the client, such as dialing the remotes to feed after [`open`](Self::open),
	/// so a client that hangs up cancels that work.
	///
	/// Cancel-safe: whatever the client sends meanwhile is kept and handled once the publish is
	/// accepted. Encoders wait for the reply before sending media, so this also resolves for a
	/// client that fills the read buffer first, rather than buffering without bound or leaving
	/// it unwatched; [`reject`](Self::reject) or drop it. A client that unpublishes without
	/// closing its connection is noticed only after the publish is accepted.
	pub async fn closed(&mut self) -> crate::Error {
		loop {
			let room = READ_BUFFER.saturating_sub(self.early.len());
			if room == 0 {
				return crate::Error::Session(format!(
					"client sent {} bytes before its publish was accepted",
					self.early.len()
				));
			}
			self.early.reserve(room);
			match (&mut self.stream).take(room as u64).read_buf(&mut self.early).await {
				Ok(0) => return crate::Error::Session("client left before its publish was accepted".into()),
				Ok(_) => {}
				Err(err) => return err.into(),
			}
		}
	}

	/// Accept the session, queueing the reply and then whatever [`closed`](Self::closed) read.
	fn start(&mut self) -> Result<()> {
		let results = self
			.session
			.accept()
			.map_err(|e| crate::Error::Session(format!("rtmp accept publish: {e:?}")))?;
		self.work.extend(results);
		let early = std::mem::take(&mut self.early);
		if !early.is_empty() {
			let results = self
				.session
				.handle_input(&early)
				.map_err(|e| crate::Error::Session(format!("rtmp handle_input: {e:?}")))?;
			self.work.extend(results);
		}
		Ok(())
	}

	async fn ingest<R: Stream>(
		mut self,
		import: Import<'_>,
		dial: Option<impl Future<Output = Result<Forward<R>>>>,
		isolation: Isolation,
	) -> Forwarded {
		let peer = self.peer;
		let Import {
			publisher: origin,
			broadcast: path,
			ingest,
		} = import;
		// Reserve the broadcast path before telling the client the publish succeeded:
		// if the origin refuses `path`, reject cleanly instead of accepting and then
		// dropping the connection a moment later. A forward's route stays hidden until the
		// remote accepts, so viewers never switch to a broadcast the remote may refuse.
		let options = match dial {
			Some(_) => moq_net::origin::RouteOptions::hidden(),
			None => moq_net::origin::RouteOptions::default(),
		};
		// A budget of its own, so this publisher's newest groups never crowd out another's.
		let limited = (ingest.live_edges).map(|limit| origin.clone().with_live_edges(Some(limit)));
		let origin = limited.as_ref().unwrap_or(origin);
		let publisher = Publisher::new(origin, path.as_str(), ingest.catalog(), options);
		let mut local = match (publisher, isolation) {
			(Ok(publisher), Isolation::Coupled) => Local::Coupled(publisher),
			(Ok(publisher), Isolation::ProtectRemote) => Local::Isolated(publisher),
			(Err(err), Isolation::ProtectRemote) => {
				tracing::warn!(%peer, %path, %err, "rtmp broadcast unavailable, forwarding only");
				Local::Failed(err)
			}
			(Err(err), Isolation::Coupled) => {
				// Best effort, so a publisher that hung up does not hide why it was refused.
				if let Err(reject) = self.reject("broadcast unavailable").await {
					tracing::debug!(%peer, %reject, "failed to send the RTMP publish rejection");
				}
				return Forwarded::failed(err);
			}
		};

		let mut forward = None;
		if let Some(dial) = dial {
			let dialed = tokio::select! {
				// The client first, so one already gone never advances the dial.
				biased;
				err = self.closed() => return local.failed(err),
				dialed = dial => dialed,
			};
			match dialed {
				Ok(dialed) => forward = Some(dialed),
				Err(err) => {
					// Ends the broadcast before the rejection, which can block.
					let ended = local.failed(err);
					let reason = "the remote refused the publish or was unreachable";
					match kio::clock::timeout(HANDSHAKE_TIMEOUT, self.reject(reason)).await {
						Ok(Ok(())) => {}
						Ok(Err(reject)) => tracing::debug!(%peer, %reject, "failed to send the RTMP publish rejection"),
						Err(_) => tracing::debug!(%peer, "timed out sending the RTMP publish rejection"),
					}
					return ended;
				}
			}
			if let Err(err) = local.attempt(|publisher| publisher.route.announce(), crate::Error::from) {
				return local.failed(err.into());
			}
		}

		if let Err(err) = self.start() {
			return local.failed(err);
		}

		let identity = local
			.publisher()
			.map(|publisher| tracing::field::display(publisher.route.identity()));
		tracing::info!(%peer, %path, identity, forward = forward.is_some(), "rtmp publish accepted");

		let result = pump(
			&mut self.stream,
			&mut self.session,
			&mut self.work,
			&mut local,
			forward.as_mut(),
			peer,
			&ingest.stop,
		)
		.await;

		match result {
			// A clean end: serve the finished broadcast for the linger, so a subscriber that
			// arrives after the end still gets the tail. The encoder is done, so hang up first,
			// and unpublish at the remote as the encoder did here.
			Ok(End::Unpublished) => {
				drop(self.stream);
				// The local broadcast finishes first, so a slow remote cannot delay its end.
				let finished = local
					.into_publisher()
					.and_then(|publisher| publisher.finish(ingest.linger));
				let remote = async {
					if let Some(forward) = forward {
						unpublish(forward, peer, &ingest.stop).await;
					}
				};
				let linger = async {
					let linger = finished?;
					tracing::info!(%peer, %path, linger = ?ingest.linger, "rtmp publish ended, serving the finished broadcast");
					tokio::select! {
						() = linger.wait() => {}
						() = ingest.stop.stopped() => {}
					}
					Ok(())
				};
				let (local, ()) = tokio::join!(linger, remote);
				Forwarded { local, remote: Ok(()) }
			}
			// Stopped locally: end the content where it got to, without the linger.
			Ok(End::Stopped) => {
				drop(self.stream);
				tracing::info!(%peer, %path, "rtmp publish stopped");
				Forwarded {
					local: local.into_publisher().and_then(Publisher::close),
					remote: Ok(()),
				}
			}
			// The connection dropped without unpublishing: flush, then close at once. Dropping
			// the forward drops the remote's connection the same way.
			Ok(End::Disconnected) => Forwarded {
				local: local.into_publisher().and_then(Publisher::close),
				remote: Ok(()),
			},
			// The pump failed (e.g. the client went silent, or the remote ended the forward):
			// drop the publisher's tracks unfinished, then end the remote's leg.
			Err(err) => {
				let ended = local.failed(crate::Error::session(err));
				if let Some(forward) = forward {
					forward.close().await;
				}
				ended
			}
		}
	}

	/// Accept the publish and return a [`Published`] reader yielding every audio, video, and
	/// AMF0 data message the client sends, unchanged.
	///
	/// Unlike [`accept`](Self::accept) and [`forward`](Self::forward), the caller owns fanout
	/// and failure policy: feed messages into any number of [`Importer`]s and [`Forward`]s
	/// independently. The client is told its publish succeeded here, so open the sinks it
	/// needs first ([`Import::open`] reserves the broadcast path) and [`reject`](Self::reject)
	/// when one fails, racing [`closed`](Self::closed) to stop when the client hangs up.
	pub async fn open(mut self) -> Result<Published<S>> {
		self.start()?;

		// Flush the acceptance response (NetStream.Publish.Start) immediately while preserving
		// any already-queued events in FIFO order for `Published::next`.
		let mut remaining = VecDeque::new();
		let mut wrote = false;
		let deadline = kio::clock::Instant::now().saturating_add(HANDSHAKE_TIMEOUT);
		while let Some(result) = self.work.pop_front() {
			match result {
				ServerSessionResult::OutboundResponse(packet) => {
					kio::clock::timeout_at(deadline, self.stream.write_all(&packet.bytes))
						.await
						.map_err(|_| crate::Error::Session("timed out writing RTMP publish acceptance".into()))??;
					wrote = true;
				}
				other => remaining.push_back(other),
			}
		}
		if wrote {
			kio::clock::timeout_at(deadline, self.stream.flush())
				.await
				.map_err(|_| crate::Error::Session("timed out flushing RTMP publish acceptance".into()))??;
		}

		tracing::info!(peer = %self.peer, "rtmp publish opened");

		Ok(Published {
			state: State::Live(Box::new(Live {
				stream: self.stream,
				session: self.session,
				work: remaining,
				reply: None,
				unflushed: false,
				ready: None,
				buffer: vec![0u8; READ_BUFFER].into_boxed_slice(),
				media_deadline: kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT),
			})),
			app: self.app,
			stream_key: self.stream_key,
			tc_url: self.tc_url,
			peer: self.peer,
		})
	}

	/// Reject the publish, sending `reason` back to the client as the
	/// `NetStream.Publish.Denied` description, then close the connection.
	pub async fn reject(mut self, reason: &str) -> Result<()> {
		let results = self
			.session
			.reject("NetStream.Publish.Denied", reason)
			.map_err(|e| crate::Error::Session(format!("rtmp reject publish: {e:?}")))?;

		// Flush any pending writes plus the rejection so it reaches the client.
		for result in self.work.drain(..).chain(results) {
			if let ServerSessionResult::OutboundResponse(packet) = result {
				self.stream.write_all(&packet.bytes).await?;
			}
		}
		// A buffering transport such as TLS sends nothing until flushed.
		self.stream.flush().await?;
		tracing::debug!(peer = %self.peer, %reason, "rtmp publish rejected");
		Ok(())
	}
}

/// An accepted RTMP publish yielding raw audio, video, and AMF0 data [`Message`]s.
///
/// Build it with [`Publish::open`]. Pull messages with [`next`](Self::next) until it
/// returns `Ok(None)`, then check [`unpublished`](Self::unpublished) to distinguish a clean
/// unpublish (`closeStream`/`deleteStream`) from an abrupt disconnect. The connection closes
/// once `next` ends, or when this is dropped.
pub struct Published<S = Conn> {
	state: State<S>,
	app: String,
	stream_key: String,
	tc_url: Option<String>,
	peer: SocketAddr,
}

/// Where a [`Published`] is. Only a live one holds the connection, so ending drops it.
enum State<S> {
	Live(Box<Live<S>>),
	/// The client unpublished cleanly.
	Unpublished,
	/// The client disconnected, or reading failed.
	Ended,
}

/// The connection of a live [`Published`] and what its reader has in flight.
struct Live<S> {
	stream: S,
	session: ServerSession,
	work: VecDeque<ServerSessionResult>,
	/// A control reply being written and how much of it is out, kept here so a
	/// [`Published::next`] cancelled mid-write resumes it instead of losing its tail.
	reply: Option<(Vec<u8>, usize)>,
	/// Replies were written since the last flush.
	unflushed: bool,
	/// What `next` returns once the replies queued ahead of it are flushed, kept here so a
	/// call cancelled during that flush loses nothing.
	ready: Option<Ready>,
	buffer: Box<[u8]>,
	media_deadline: kio::clock::Instant,
}

enum Ready {
	Message(Message),
	Unpublished,
}

/// What [`Live::next`] read.
enum Next {
	Message(Message),
	Unpublished,
	Disconnected,
}

impl<S: Stream> Published<S> {
	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		&self.app
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	pub fn stream_key(&self) -> &str {
		&self.stream_key
	}

	/// The URL the client dialed (`rtmp://host/<app>`), as reported in `tcUrl`, if any.
	pub fn tc_url(&self) -> Option<&str> {
		self.tc_url.as_deref()
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		self.peer
	}

	/// `true` if the stream ended because the client cleanly unpublished (`deleteStream` /
	/// `closeStream`), `false` if it is still running or disconnected abruptly.
	pub fn unpublished(&self) -> bool {
		matches!(self.state, State::Unpublished)
	}

	/// Read the next RTMP media or AMF0 data [`Message`], or `None` once the client finishes
	/// or disconnects. Writes the session's control replies and ends the publish with an
	/// error when no audio or video arrives for the publish idle timeout.
	///
	/// Cancel-safe: a call dropped midway loses no message and the next call resumes any
	/// reply it was writing. An error is terminal; later calls return `Ok(None)`.
	pub async fn next(&mut self) -> Result<Option<Message>> {
		let State::Live(live) = &mut self.state else {
			return Ok(None);
		};
		match live.next(self.peer).await {
			Ok(Next::Message(message)) => Ok(Some(message)),
			Ok(Next::Unpublished) => {
				self.state = State::Unpublished;
				Ok(None)
			}
			Ok(Next::Disconnected) => {
				self.state = State::Ended;
				Ok(None)
			}
			Err(err) => {
				self.state = State::Ended;
				Err(err)
			}
		}
	}
}

impl<S: Stream> Live<S> {
	async fn next(&mut self, peer: SocketAddr) -> Result<Next> {
		let blocked = || crate::Error::Session("peer blocked RTMP control output before the media deadline".into());
		loop {
			// `write` is cancel-safe and the offset lives in `self`, so no reply byte is lost or repeated.
			if let Some((bytes, written)) = &mut self.reply {
				while *written < bytes.len() {
					let n = kio::clock::timeout_at(self.media_deadline, self.stream.write(&bytes[*written..]))
						.await
						.map_err(|_| blocked())??;
					if n == 0 {
						return Err(io::Error::from(io::ErrorKind::WriteZero).into());
					}
					*written += n;
				}
				self.reply = None;
				self.unflushed = true;
			}

			if let Some(ready) = &self.ready {
				if self.unflushed {
					let flushed = kio::clock::timeout_at(self.media_deadline, self.stream.flush()).await;
					// Best effort after an unpublish: the client is done, so a reply it never
					// reads is no failure.
					if matches!(ready, Ready::Message(_)) {
						flushed.map_err(|_| blocked())??;
					}
					self.unflushed = false;
				}
				return Ok(match self.ready.take() {
					Some(Ready::Message(message)) => Next::Message(message),
					_ => Next::Unpublished,
				});
			}

			match self.work.pop_front() {
				Some(ServerSessionResult::OutboundResponse(packet)) => self.reply = Some((packet.bytes, 0)),
				Some(ServerSessionResult::RaisedEvent(event)) => match event {
					ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
						self.ready = Some(Ready::Message(Message::new(MessageKind::Audio, data, timestamp.value)));
					}
					ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
						self.ready = Some(Ready::Message(Message::new(MessageKind::Video, data, timestamp.value)));
					}
					ServerSessionEvent::DataReceived { data, timestamp, .. } => {
						self.ready = Some(Ready::Message(Message::new(MessageKind::Data, data, timestamp.value)));
					}
					ServerSessionEvent::PublishStreamFinished { .. } => self.ready = Some(Ready::Unpublished),
					other => tracing::trace!(%peer, kind = event_kind(&other), "ignoring RTMP event"),
				},
				Some(ServerSessionResult::UnhandleableMessageReceived(_)) => {
					tracing::trace!(%peer, "ignoring unhandleable RTMP message");
				}
				None => {
					if self.unflushed {
						kio::clock::timeout_at(self.media_deadline, self.stream.flush())
							.await
							.map_err(|_| blocked())??;
						self.unflushed = false;
					}
					let idle = || {
						crate::Error::Session(format!("peer {peer} sent no RTMP media for {PUBLISH_IDLE_TIMEOUT:?}"))
					};
					// Past the deadline, only input already waiting is read, and it must carry media
					// or the unpublish: a caller that paused past the deadline still gets what the
					// client sent meanwhile, but input without audio or video cannot hold it open.
					let expired = kio::clock::Instant::now() >= self.media_deadline;
					let n = tokio::select! {
						biased;
						res = self.stream.read(&mut self.buffer) => res?,
						_ = kio::clock::sleep_until(self.media_deadline), if !expired => continue,
						_ = std::future::ready(()), if expired => return Err(idle()),
					};
					if n == 0 {
						return Ok(Next::Disconnected);
					}
					let results = self
						.session
						.handle_input(&self.buffer[..n])
						.map_err(|e| crate::Error::Session(format!("rtmp handle_input: {e:?}")))?;
					// The idle deadline counts from when media arrives, not when the caller takes it.
					let media = results.iter().any(|result| {
						matches!(
							result,
							ServerSessionResult::RaisedEvent(
								ServerSessionEvent::AudioDataReceived { .. }
									| ServerSessionEvent::VideoDataReceived { .. }
							)
						)
					});
					let finished = results.iter().any(|result| {
						matches!(
							result,
							ServerSessionResult::RaisedEvent(ServerSessionEvent::PublishStreamFinished { .. })
						)
					});
					if media {
						self.media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
					} else if expired && !finished {
						return Err(idle());
					}
					self.work.extend(results);
				}
			}
		}
	}
}

/// A pending RTMP play (egress), waiting on the caller to authorize it.
///
/// The viewing counterpart of [`Publish`]: inspect [`app`](Self::app) /
/// [`stream_key`](Self::stream_key), then [`accept`](Self::accept) to serve a
/// broadcast from an origin down to the player, or [`reject`](Self::reject) it.
/// Dropping it without either closes the connection.
///
/// `S` is the underlying stream: [`Conn`] for a [`Server`]-produced request, or
/// your own transport when built via [`Request::handshake`].
pub struct Play<S = Conn> {
	stream: S,
	session: ServerSession,
	/// Session results produced alongside the play command, processed on accept.
	work: VecDeque<ServerSessionResult>,
	app: String,
	stream_key: String,
	tc_url: Option<String>,
	peer: SocketAddr,
	/// Enhanced-RTMP capabilities advertised by the player in its connect object.
	capabilities: Capabilities,
}

impl<S: Stream> Play<S> {
	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		&self.app
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	///
	/// As with a publish, an embedder can treat this as a token to authorize the
	/// viewer.
	pub fn stream_key(&self) -> &str {
		&self.stream_key
	}

	/// The URL the client dialed, as its `connect` reported it in `tcUrl`; see
	/// [`Publish::tc_url`].
	pub fn tc_url(&self) -> Option<&str> {
		self.tc_url.as_deref()
	}

	/// The remote peer address.
	pub fn peer(&self) -> SocketAddr {
		self.peer
	}

	/// Accept the play: subscribe to the [`Export`]'s broadcast in its subscriber, mux it
	/// to FLV, and stream the tags down to the player until either side ends.
	///
	/// Waits for the broadcast to be announced (so a player can connect slightly
	/// before the publisher), cancelling cleanly if the viewer disconnects first.
	/// This future resolves when playback ends, so callers usually run it on its
	/// own task.
	pub async fn accept(mut self, export: Export<'_>) -> Result<()> {
		let Export {
			subscriber: origin,
			broadcast: path,
			delay,
		} = export;
		// The player hears "stream not found" whatever the cause; the caller gets the cause.
		let mut following = match origin.follow(&path, None) {
			Ok(following) => following,
			Err(err) => {
				tracing::debug!(peer = %self.peer, %path, %err, "play broadcast unavailable");
				return self.refuse("stream not found", err.into()).await;
			}
		};
		// Wait for the broadcast before telling the client playback started. Feed the
		// client's bytes through the session (not discard them) so its deserializer
		// stays in sync for everything `play_pump` parses next.
		let broadcast = tokio::select! {
			biased;
			res = feed_input(&mut self.stream, &mut self.session, &mut self.work) => {
				res.map_err(crate::Error::session)?;
				tracing::debug!(peer = %self.peer, %path, "viewer disconnected before play started");
				return Ok(());
			}
			resolved = kio::clock::timeout(PLAY_RESOLVE_TIMEOUT, following.available()) => {
				match resolved {
					Ok(resolved) => resolved,
					Err(_) => {
						tracing::debug!(peer = %self.peer, %path, "play broadcast resolve timed out");
						return self.refuse("stream not found", moq_net::Error::Timeout.into()).await;
					}
				}
			}
		};
		let broadcast = match broadcast {
			Ok(Some(broadcast)) => broadcast,
			Ok(None) => {
				tracing::debug!(peer = %self.peer, %path, "play broadcast unavailable");
				return self
					.refuse(
						"stream not found",
						moq_net::Error::Stream(moq_net::StreamError::NotFound).into(),
					)
					.await;
			}
			Err(err) => {
				tracing::debug!(peer = %self.peer, %path, %err, "play broadcast unavailable");
				return self.refuse("stream not found", err.into()).await;
			}
		};

		// Resolve the catalog and reject the play up front if the client can't handle its
		// codecs, before telling the viewer playback started.
		// Through the source the export reads, so a cold claim is followed onto its job once and
		// both catalog reads answer from it.
		// Opening it waits on the job a cold claim hands off to, so it shares the timeout and the
		// disconnect check with the first snapshot.
		let source = moq_mux::Source::new(origin.clone(), broadcast);
		let check = async {
			let mut check = source
				.catalog::<()>(CatalogFormat::default())
				.await
				.map_err(|e| crate::Error::Session(format!("init catalog check: {e}")))?;
			CatalogStream::next(&mut check)
				.await
				.map_err(|e| crate::Error::Session(format!("play catalog: {e}")))
		};
		let catalog = tokio::select! {
			biased;
			res = feed_input(&mut self.stream, &mut self.session, &mut self.work) => {
				res.map_err(crate::Error::session)?;
				tracing::debug!(peer = %self.peer, %path, "viewer disconnected before play started");
				return Ok(());
			}
			catalog = kio::clock::timeout(PLAY_RESOLVE_TIMEOUT, check) => {
				match catalog {
					Ok(Ok(Some(catalog))) => catalog.value,
					Ok(Ok(None)) => {
						tracing::debug!(peer = %self.peer, %path, "play catalog ended before a snapshot");
						return self.refuse("stream not available", moq_net::Error::Stream(moq_net::StreamError::NotFound).into()).await;
					}
					Ok(Err(e)) => return Err(e),
					Err(_) => {
						tracing::debug!(peer = %self.peer, %path, "play catalog resolve timed out");
						return self.refuse("stream not available", moq_net::Error::Timeout.into()).await;
					}
				}
			}
		};
		let select = match play_selection(&catalog, &self.capabilities) {
			Ok(select) => select,
			Err(reason) => {
				tracing::debug!(peer = %self.peer, %path, %reason, "rejecting RTMP play: unsupported client capabilities");
				return self.refuse(&reason.clone(), crate::Error::Unsupported(reason)).await;
			}
		};

		// The capability check consumed its snapshot, so the export follows a fresh
		// subscription narrowed to what the client can play. It reads the broadcast the
		// check resolved, so a publisher that reconnected since then doesn't split the
		// catalog from its media.
		let stream = source
			.catalog::<()>(CatalogFormat::default())
			.await
			.map_err(|e| crate::Error::Session(format!("init FLV export: {e}")))?
			.select(select);
		let mut export = FlvExport::new(source, stream)
			.with_delay(moq_mux::container::Delay::default().with_min(delay).with_max(delay))
			.with_multitrack(self.capabilities.multitrack);

		// Resolve the catalog and codec headers before Play.Start, too. Otherwise a
		// broadcast that never produces a playable FLV header looks successful to the
		// viewer but never emits media.
		let first_chunk = tokio::select! {
			biased;
			res = feed_input(&mut self.stream, &mut self.session, &mut self.work) => {
				res.map_err(crate::Error::session)?;
				tracing::debug!(peer = %self.peer, %path, "viewer disconnected before play started");
				return Ok(());
			}
			chunk = kio::clock::timeout(PLAY_RESOLVE_TIMEOUT, export.next()) => {
				match chunk {
					Ok(Ok(Some(chunk))) => chunk,
					Ok(Ok(None)) => {
						tracing::debug!(peer = %self.peer, %path, "play broadcast ended before FLV header");
						return self.refuse("stream not available", moq_net::Error::Stream(moq_net::StreamError::NotFound).into()).await;
					}
					Ok(Err(e)) => return Err(e.into()),
					Err(_) => {
						tracing::debug!(peer = %self.peer, %path, "play FLV header resolve timed out");
						return self.refuse("stream not available", moq_net::Error::Timeout.into()).await;
					}
				}
			}
		};

		// Tell the client playback is starting (Play.Reset / Play.Start + StreamBegin).
		let results = self
			.session
			.accept()
			.map_err(|e| crate::Error::Session(format!("rtmp accept play: {e:?}")))?;
		self.work.extend(results);
		flush_outbound(&mut self.stream, &mut self.work)
			.await
			.map_err(crate::Error::session)?;

		tracing::info!(peer = %self.peer, %path, "rtmp play accepted");

		let mut tags = flv::TagReader::new();
		send_flv_chunk(&mut self.stream, &mut self.session, &mut tags, first_chunk).await?;

		let result = play_pump(
			&mut self.stream,
			&mut self.session,
			&mut self.work,
			&mut export,
			tags,
			self.peer,
		)
		.await;

		tracing::debug!(peer = %self.peer, %path, "rtmp play ended");
		result
	}

	/// Reject the play with `reason`, then fail with `err`: what [`accept`](Self::accept)
	/// returns when it cannot serve. The rejection is best effort, since a player that hung
	/// up must not hide why it was refused.
	async fn refuse(self, reason: &str, err: crate::Error) -> Result<()> {
		let peer = self.peer;
		if let Err(reject) = self.reject(reason).await {
			tracing::debug!(%peer, %reject, "failed to send the RTMP play rejection");
		}
		Err(err)
	}

	/// Reject the play, sending `reason` back to the client as the
	/// `NetStream.Play.Failed` description, then close the connection.
	pub async fn reject(mut self, reason: &str) -> Result<()> {
		let results = self
			.session
			.reject("NetStream.Play.Failed", reason)
			.map_err(|e| crate::Error::Session(format!("rtmp reject play: {e:?}")))?;

		for result in self.work.drain(..).chain(results) {
			if let ServerSessionResult::OutboundResponse(packet) = result {
				self.stream.write_all(&packet.bytes).await?;
			}
		}
		// A buffering transport such as TLS sends nothing until flushed.
		self.stream.flush().await?;
		tracing::debug!(peer = %self.peer, %reason, "rtmp play rejected");
		Ok(())
	}
}

/// Where and how [`Publish::accept`] publishes an RTMP publish's media.
#[non_exhaustive]
pub struct Import<'a> {
	/// The producer the media is published into.
	pub publisher: &'a origin::Producer,
	/// The broadcast to publish, relative to the producer's root.
	pub broadcast: moq_net::Path,
	/// How the ingested broadcast is published.
	pub ingest: moq_mux::Ingest,
}

impl<'a> Import<'a> {
	/// Publish into `publisher` under `broadcast` with the default [`Ingest`](moq_mux::Ingest).
	pub fn new(publisher: &'a origin::Producer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			publisher,
			broadcast: broadcast.into(),
			ingest: moq_mux::Ingest::default(),
		}
	}

	/// Reserve the broadcast path and open an [`Importer`] that accepts raw [`Message`]s from
	/// a [`Published`] stream (or cached sequence headers during mid-stream attach).
	pub fn open(self) -> Result<Importer> {
		// A budget of its own, so this publisher's newest groups never crowd out another's.
		let limited = (self.ingest.live_edges).map(|limit| self.publisher.clone().with_live_edges(Some(limit)));
		let origin = limited.as_ref().unwrap_or(self.publisher);
		let publisher = Publisher::new(
			origin,
			self.broadcast.as_str(),
			self.ingest.catalog(),
			moq_net::origin::RouteOptions::default(),
		)?;
		Ok(Importer {
			publisher,
			linger: self.ingest.linger,
		})
	}
}

/// An active RTMP-to-MoQ FLV importer publishing raw [`Message`]s into an origin.
///
/// Build it with [`Import::open`]. Feed audio and video messages with [`push`](Self::push),
/// then end cleanly with [`finish`](Self::finish) (lingering) or [`close`](Self::close)
/// (immediate). Dropping it on failure ends the broadcast's tracks unfinished.
pub struct Importer {
	publisher: Publisher,
	linger: Duration,
}

impl Importer {
	/// Demux one [`Message`] into the broadcast. An `onMetaData` message's frame rate and bitrates
	/// fill the catalog fields the stream leaves unset; any other data message is counted as dropped.
	pub fn push(&mut self, message: &Message) -> Result<()> {
		match message.kind {
			MessageKind::Audio => self
				.publisher
				.push(flv::TAG_AUDIO, message.timestamp, &message.data)
				.map_err(crate::Error::session)?,
			MessageKind::Video => self
				.publisher
				.push(flv::TAG_VIDEO, message.timestamp, &message.data)
				.map_err(crate::Error::session)?,
			MessageKind::Data => {
				if !self
					.publisher
					.describe(message.timestamp, &message.data)
					.map_err(crate::Error::session)?
				{
					self.publisher.metadata.record();
				}
			}
		}
		Ok(())
	}

	/// Finish every track cleanly and serve the finished broadcast for the configured linger.
	pub async fn finish(self) -> Result<()> {
		let linger = self.publisher.finish(self.linger)?;
		linger.wait().await;
		Ok(())
	}

	/// Flush buffered media and close the broadcast immediately without lingering.
	pub fn close(self) -> Result<()> {
		self.publisher.close()
	}
}

/// Where and how [`Play::accept`] reads the broadcast it serves to an RTMP player.
#[non_exhaustive]
pub struct Export<'a> {
	/// The consumer the broadcast is read from.
	pub subscriber: &'a origin::Consumer,
	/// The broadcast to serve, relative to the consumer's root.
	pub broadcast: moq_net::Path,
	/// The FLV release delay and stalled-group budget. Defaults to 500 ms; zero releases
	/// available frames immediately without deadline drops.
	pub delay: Duration,
}

impl<'a> Export<'a> {
	/// Serve `broadcast` from `subscriber` with the default delay.
	pub fn new(subscriber: &'a origin::Consumer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			subscriber,
			broadcast: broadcast.into(),
			delay: crate::DEFAULT_DELAY,
		}
	}
}

/// Narrow a play to what the client can decode, or refuse it.
///
/// A multitrack client receives every enabled rendition, so it must play them all. A
/// single-track client receives the best enabled rendition of each kind it can play.
pub(crate) fn play_selection(
	catalog: &moq_mux::catalog::hang::Catalog,
	capabilities: &Capabilities,
) -> std::result::Result<select::Broadcast, String> {
	let video_playable = |config: &VideoConfig| plays_video(capabilities, config.codec.kind());
	let video_refused = if capabilities.multitrack {
		catalog
			.video
			.enabled()
			.map(|(_, config)| config)
			.find(|config| !video_playable(config))
	} else if catalog.video.enabled().any(|(_, config)| video_playable(config)) {
		None
	} else {
		catalog.video.enabled().next().map(|(_, config)| config)
	};
	if let Some(config) = video_refused {
		return Err(match video_fourcc(config.codec.kind()) {
			Some(fourcc) => format!("peer did not advertise required RTMP FourCC {}", fourcc_label(&fourcc)),
			None => format!("RTMP can't carry video codec {}", config.codec),
		});
	}

	let audio_playable = |config: &hang::catalog::AudioConfig| plays_audio(capabilities, &config.codec);
	let audio_refused = if capabilities.multitrack {
		catalog
			.audio
			.enabled()
			.map(|(_, config)| config)
			.find(|config| !audio_playable(config))
	} else if catalog.audio.enabled().any(|(_, config)| audio_playable(config)) {
		None
	} else {
		catalog.audio.enabled().next().map(|(_, config)| config)
	};
	if let Some(config) = audio_refused {
		return Err(match audio_fourcc(&config.codec) {
			Some(fourcc) => format!("peer did not advertise required RTMP FourCC {}", fourcc_label(&fourcc)),
			None => format!("RTMP can't carry audio codec {}", config.codec),
		});
	}

	let mut video = select::Video::default();
	let mut any_video = false;
	for kind in [
		VideoCodecKind::H264,
		VideoCodecKind::H265,
		VideoCodecKind::AV1,
		VideoCodecKind::VP9,
	] {
		if plays_video(capabilities, kind) {
			video = video.codec(kind);
			any_video = true;
		}
	}
	// An empty codec list would select every codec, so a client that plays none gets no video.
	let mut select = select::Broadcast::default();
	if any_video {
		select = select.video(video);
	}

	let mut audio = select::Audio::default();
	let mut any_audio = false;
	for kind in playable_audio_kinds(capabilities) {
		audio = audio.codec(kind);
		any_audio = true;
	}
	// Same as video: an empty list would keep codecs the client never advertised.
	if any_audio {
		select = select.audio(audio);
	}
	Ok(select)
}

/// Whether a client with `capabilities` can play `codec` over FLV.
fn plays_audio(capabilities: &Capabilities, codec: &AudioCodec) -> bool {
	audio_fourcc(codec).is_some_and(|fourcc| capabilities.supports_audio(&fourcc))
}

fn playable_audio_kinds(capabilities: &Capabilities) -> Vec<AudioCodecKind> {
	let samples = [
		AudioCodec::AAC(hang::catalog::AAC { profile: 2 }),
		AudioCodec::Mp3,
		AudioCodec::Opus,
		AudioCodec::Ac3,
		AudioCodec::Ec3,
	];
	let mut kinds = Vec::new();
	for codec in samples {
		if plays_audio(capabilities, &codec) {
			let kind = codec.kind();
			if !kinds.contains(&kind) {
				kinds.push(kind);
			}
		}
	}
	kinds
}

/// Whether a client with `capabilities` can play `kind` over FLV.
fn plays_video(capabilities: &Capabilities, kind: VideoCodecKind) -> bool {
	video_fourcc(kind).is_some_and(|fourcc| capabilities.supports_video(&fourcc))
}

fn video_fourcc(kind: VideoCodecKind) -> Option<[u8; 4]> {
	match kind {
		VideoCodecKind::H264 => Some(*b"avc1"),
		VideoCodecKind::H265 => Some(*b"hvc1"),
		VideoCodecKind::AV1 => Some(*b"av01"),
		VideoCodecKind::VP9 => Some(*b"vp09"),
		_ => None,
	}
}

fn audio_fourcc(codec: &AudioCodec) -> Option<[u8; 4]> {
	match codec {
		AudioCodec::AAC(_) => Some(*b"mp4a"),
		AudioCodec::Mp3 => Some(*b".mp3"),
		AudioCodec::Opus => Some(*b"Opus"),
		AudioCodec::Ac3 => Some(*b"ac-3"),
		AudioCodec::Ec3 => Some(*b"ec-3"),
		AudioCodec::Flac | AudioCodec::Mp2 | AudioCodec::Unknown(_) => None,
		_ => None,
	}
}

fn fourcc_label(fourcc: &[u8; 4]) -> String {
	String::from_utf8_lossy(fourcc).into_owned()
}

/// The app minus one trailing `/`. kodecs-rtmp reports the app verbatim, and FFmpeg and librtmp
/// dialing `rtmp://host/live//key` send `live/`, which names the same app as `rtmp://host/live/key`.
fn trim_app(mut app: String) -> String {
	if app.ends_with('/') {
		app.pop();
	}
	app
}

// Event fields can contain credentials and media. Only log static variant names.
fn event_kind(event: &ServerSessionEvent) -> &'static str {
	match event {
		ServerSessionEvent::ConnectionRequested { .. } => "ConnectionRequested",
		ServerSessionEvent::PublishStreamRequested { .. } => "PublishStreamRequested",
		ServerSessionEvent::PublishStreamFinished { .. } => "PublishStreamFinished",
		ServerSessionEvent::DataReceived { .. } => "DataReceived",
		ServerSessionEvent::AudioDataReceived { .. } => "AudioDataReceived",
		ServerSessionEvent::VideoDataReceived { .. } => "VideoDataReceived",
		ServerSessionEvent::UnhandleableAmf0Command { .. } => "UnhandleableAmf0Command",
		ServerSessionEvent::UnhandleableAmf0Data { .. } => "UnhandleableAmf0Data",
		ServerSessionEvent::PlayStreamRequested { .. } => "PlayStreamRequested",
		ServerSessionEvent::PlayStreamFinished { .. } => "PlayStreamFinished",
		ServerSessionEvent::AcknowledgementReceived { .. } => "AcknowledgementReceived",
		ServerSessionEvent::PingResponseReceived { .. } => "PingResponseReceived",
	}
}

/// Run one connection's handshake and connect exchange, returning a [`Request`]
/// once the client issues `publish` or `play` (or `None` if it disconnects or withdraws it first).
async fn accept_until_request<S: Stream>(
	mut stream: S,
	peer: SocketAddr,
	properties: impl Fn() -> HashMap<String, Amf0Value>,
) -> anyhow::Result<Option<Request<S>>> {
	let remaining = kio::clock::timeout(HANDSHAKE_TIMEOUT, run_handshake(&mut stream, peer))
		.await
		.map_err(|_| anyhow::anyhow!("RTMP handshake timed out"))??;

	let (mut session, initial) =
		ServerSession::new(ServerSessionConfig::new()).map_err(|e| anyhow::anyhow!("rtmp session init: {e:?}"))?;
	let mut work: VecDeque<ServerSessionResult> = VecDeque::from(initial);

	// Any RTMP bytes bundled with the final handshake packet.
	if !remaining.is_empty() {
		let results = session
			.handle_input(&remaining)
			.map_err(|e| anyhow::anyhow!("rtmp handle_input: {e:?}"))?;
		work.extend(results);
	}

	let mut client_capabilities = Capabilities::default();
	let mut tc_url = None;

	let mut buffer = [0u8; READ_BUFFER];
	loop {
		// A publish or play withdrawn in the input that requested it completes the session,
		// so it is never handed out.
		if session.is_completed() {
			return Ok(None);
		}
		while let Some(result) = work.pop_front() {
			match result {
				ServerSessionResult::OutboundResponse(packet) => {
					stream.write_all(&packet.bytes).await?;
				}
				ServerSessionResult::RaisedEvent(event) => match event {
					// Accept every connect; authorization happens at publish/play time.
					ServerSessionEvent::ConnectionRequested {
						app_name: _,
						tc_url: dialed,
						caps_ex,
						video_fourccs,
						audio_fourccs,
					} => {
						let client_video_fourccs = video_fourccs.fourccs.len();
						let client_audio_fourccs = audio_fourccs.fourccs.len();
						client_capabilities = Capabilities::new(caps_ex, video_fourccs, audio_fourccs);
						tc_url = dialed;
						let tc_url_host = tc_url
							.as_deref()
							.and_then(|dialed| url::Url::parse(dialed).ok())
							.and_then(|dialed| dialed.host_str().map(str::to_owned));
						// `app` and `tcUrl` can carry the encoder's token (OBS's Server field takes a
						// full URL), so log only the dialed host; the embedder gets the rest through
						// `Request` and redacts what it logs.
						tracing::debug!(
							%peer,
							tc_url_host = ?tc_url_host,
							caps_ex,
							client_multitrack = client_capabilities.multitrack,
							client_video_fourccs,
							client_audio_fourccs,
							"rtmp connect"
						);
						// Advertise the enhanced-RTMP codecs we ingest, and our capsEx, in
						// the connect _result.
						session
							.set_connect_response_properties(properties())
							.map_err(|e| anyhow::anyhow!("rtmp connect properties: {e:?}"))?;
						let results = session
							.accept()
							.map_err(|e| anyhow::anyhow!("rtmp accept connect: {e:?}"))?;
						work.extend(results);
					}
					// The client wants to publish: hand control back to the caller.
					ServerSessionEvent::PublishStreamRequested {
						app_name, stream_key, ..
					} => {
						return Ok(Some(Request::Publish(Publish {
							stream,
							session,
							work,
							early: Vec::new(),
							app: trim_app(app_name),
							stream_key,
							tc_url,
							peer,
						})));
					}
					// The client wants to play: hand control back to the caller.
					ServerSessionEvent::PlayStreamRequested {
						app_name, stream_key, ..
					} => {
						return Ok(Some(Request::Play(Play {
							stream,
							session,
							work,
							app: trim_app(app_name),
							stream_key,
							tc_url,
							peer,
							capabilities: client_capabilities.clone(),
						})));
					}
					other => {
						tracing::trace!(%peer, kind = event_kind(&other), "ignoring RTMP event before publish/play")
					}
				},
				ServerSessionResult::UnhandleableMessageReceived(_) => {
					tracing::trace!(%peer, "ignoring unhandleable RTMP message");
				}
			}
		}

		let n = stream.read(&mut buffer).await?;
		if n == 0 {
			return Ok(None);
		}
		let results = session
			.handle_input(&buffer[..n])
			.map_err(|e| anyhow::anyhow!("rtmp handle_input: {e:?}"))?;
		work.extend(results);
	}
}

/// How a publish's connection ended without an error.
#[derive(Debug, PartialEq, Eq)]
enum End {
	/// The client unpublished (`closeStream` or `deleteStream`) after its final media.
	Unpublished,
	/// The connection closed without unpublishing first.
	Disconnected,
	/// The ingest's [`Stop`](moq_mux::Stop) fired.
	Stopped,
}

/// The leg of a publish that feeds the local broadcast.
enum Local {
	/// Its failure ends the whole publish.
	Coupled(Publisher),
	/// Its failure ends only this leg.
	Isolated(Publisher),
	/// An isolated leg that failed, while the publish goes on without it.
	Failed(crate::Error),
}

impl Local {
	/// The publisher, unless the leg failed.
	fn publisher(&mut self) -> Option<&mut Publisher> {
		match self {
			Self::Coupled(publisher) | Self::Isolated(publisher) => Some(publisher),
			Self::Failed(_) => None,
		}
	}

	/// Run `op` on the publisher, if the leg is up. An isolated leg absorbs the failure and
	/// ends its broadcast; a coupled one returns it.
	fn attempt<E>(
		&mut self,
		op: impl FnOnce(&mut Publisher) -> std::result::Result<(), E>,
		wrap: impl FnOnce(E) -> crate::Error,
	) -> std::result::Result<(), E> {
		let Some(Err(err)) = self.publisher().map(op) else {
			return Ok(());
		};
		if matches!(self, Self::Coupled(_)) {
			return Err(err);
		}
		let err = wrap(err);
		tracing::warn!(%err, "local RTMP broadcast failed, forwarding only");
		*self = Self::Failed(err);
		Ok(())
	}

	/// Demux one media message into the broadcast.
	fn push(&mut self, tag_type: u8, timestamp: u32, body: &[u8]) -> anyhow::Result<()> {
		self.attempt(
			|publisher| publisher.push(tag_type, timestamp, body),
			crate::Error::session,
		)
	}

	/// The publisher to end cleanly, or why the leg already failed.
	fn into_publisher(self) -> Result<Publisher> {
		match self {
			Self::Coupled(publisher) | Self::Isolated(publisher) => Ok(publisher),
			Self::Failed(err) => Err(err),
		}
	}

	/// The whole publish failed with `err`: drop the broadcast's tracks unfinished, keeping
	/// this leg's own failure if it came first.
	fn failed(self, err: crate::Error) -> Forwarded {
		Forwarded {
			local: Err(self.into_publisher().err().unwrap_or_else(|| err.clone())),
			remote: Err(err),
		}
	}
}

/// Pump RTMP media into the local leg, and every message to the forward if any, until
/// the client disconnects or finishes, or `stop` fires.
async fn pump<S: Stream, R: Stream>(
	stream: &mut S,
	session: &mut ServerSession,
	work: &mut VecDeque<ServerSessionResult>,
	local: &mut Local,
	mut forward: Option<&mut Forward<R>>,
	peer: SocketAddr,
	stop: &moq_mux::Stop,
) -> anyhow::Result<End> {
	let mut buffer = [0u8; READ_BUFFER];
	let mut media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
	loop {
		let mut finished = false;
		let mut replied = false;
		while let Some(result) = work.pop_front() {
			// Writes to either peer share the media deadline, so neither can stall the other
			// past it by not reading.
			let relayed = match result {
				ServerSessionResult::OutboundResponse(packet) => {
					tokio::select! {
						() = stop.stopped() => return Ok(End::Stopped),
						result = kio::clock::timeout_at(media_deadline, stream.write_all(&packet.bytes)) => {
							result
								.map_err(|_| anyhow::anyhow!("peer blocked RTMP control output before the media deadline"))??;
						}
					}
					replied = true;
					None
				}
				ServerSessionResult::RaisedEvent(event) => match event {
					// A timestamp restart ends the local leg; isolated malformed tags are skipped.
					ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
						media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
						local.push(flv::TAG_AUDIO, timestamp.value, &data)?;
						Some(Message::new(MessageKind::Audio, data, timestamp.value))
					}
					ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
						media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
						local.push(flv::TAG_VIDEO, timestamp.value, &data)?;
						Some(Message::new(MessageKind::Video, data, timestamp.value))
					}
					ServerSessionEvent::PublishStreamFinished { .. } => {
						finished = true;
						None
					}
					// Only the rates in onMetaData are published; the FLV importer reads codec config
					// from the sequence headers. All of it is forwarded.
					ServerSessionEvent::DataReceived { data, timestamp, .. } => {
						local.attempt(
							|publisher| {
								// Only dropped when there is no forward to relay it.
								if !publisher.describe(timestamp.value, &data)? && forward.is_none() {
									publisher.metadata.record();
								}
								anyhow::Ok(())
							},
							crate::Error::session,
						)?;
						Some(Message::new(MessageKind::Data, data, timestamp.value))
					}
					ServerSessionEvent::UnhandleableAmf0Data { .. } => {
						if let Some(publisher) = local.publisher() {
							publisher.metadata.record();
						}
						None
					}
					other => {
						tracing::trace!(%peer, kind = event_kind(&other), "ignoring RTMP event");
						None
					}
				},
				ServerSessionResult::UnhandleableMessageReceived(_) => {
					tracing::trace!(%peer, "ignoring unhandleable RTMP message");
					None
				}
			};
			if let (Some(forward), Some(message)) = (forward.as_deref_mut(), relayed) {
				tokio::select! {
					() = stop.stopped() => return Ok(End::Stopped),
					result = kio::clock::timeout_at(media_deadline, forward.send(&message)) => {
						result
							.map_err(|_| anyhow::anyhow!("remote blocked the RTMP forward before the media deadline"))??;
					}
				}
			}
		}
		// A buffering transport such as TLS can hold a reply the client waits on until flushed.
		if replied {
			tokio::select! {
				() = stop.stopped() => return Ok(End::Stopped),
				result = kio::clock::timeout_at(media_deadline, stream.flush()) => {
					result
						.map_err(|_| anyhow::anyhow!("peer blocked RTMP control output before the media deadline"))??;
				}
			}
		}
		// One flush per batch, so a TLS forward coalesces the batch's messages.
		if let Some(forward) = forward.as_deref_mut() {
			tokio::select! {
				() = stop.stopped() => return Ok(End::Stopped),
				result = kio::clock::timeout_at(media_deadline, forward.flush()) => {
					result
						.map_err(|_| anyhow::anyhow!("remote blocked the RTMP forward before the media deadline"))??;
				}
			}
		}
		if finished {
			tracing::debug!(%peer, "rtmp publish unpublished");
			return Ok(End::Unpublished);
		}

		// Only the reads race, since they are cancel-safe; a write cut short would corrupt
		// its peer's chunk stream.
		let n = tokio::select! {
			() = stop.stopped() => return Ok(End::Stopped),
			res = stream.read(&mut buffer) => Some(res?),
			res = remote_read(forward.as_deref_mut()) => {
				res?;
				None
			}
			_ = kio::clock::sleep_until(media_deadline) => {
				anyhow::bail!("peer {peer} sent no RTMP media for {:?}", PUBLISH_IDLE_TIMEOUT);
			}
		};
		// The remote's input: the batch flush at the top answers it.
		let Some(n) = n else { continue };
		if n == 0 {
			tracing::debug!(%peer, "rtmp connection closed without unpublishing");
			return Ok(End::Disconnected);
		}
		let results = session
			.handle_input(&buffer[..n])
			.map_err(|e| anyhow::anyhow!("rtmp handle_input: {e:?}"))?;
		work.extend(results);
	}
}

/// Unpublish at the remote after the client did, so its ingest ends cleanly too. Best
/// effort: the client ended whatever the remote makes of it.
async fn unpublish<R: Stream>(forward: Forward<R>, peer: SocketAddr, stop: &moq_mux::Stop) {
	match kio::clock::timeout(HANDSHAKE_TIMEOUT, async {
		tokio::select! {
			() = stop.stopped() => Ok(()),
			result = forward.finish() => result,
		}
	})
	.await
	{
		Ok(Ok(())) => {}
		Ok(Err(err)) => tracing::debug!(%peer, %err, "failed to unpublish the RTMP forward"),
		Err(_) => tracing::debug!(%peer, "timed out unpublishing the RTMP forward"),
	}
}

/// Read the forward's remote input, or wait forever without a forward.
async fn remote_read<R: Stream>(forward: Option<&mut Forward<R>>) -> crate::Result<()> {
	match forward {
		Some(forward) => forward.read().await,
		None => std::future::pending().await,
	}
}

/// Stream a broadcast to an RTMP player until the broadcast ends or the viewer
/// stops.
///
/// Pulls FLV from `export`, splits it back into tags, and sends each as an RTMP
/// audio/video message; concurrently it services client input (acknowledgements,
/// pings, `deleteStream`) so a long playback stays healthy. The read and write
/// halves run independently, so media keeps flowing regardless of when the viewer
/// next sends anything.
async fn play_pump<S: Stream, C: CatalogStream>(
	stream: &mut S,
	session: &mut ServerSession,
	work: &mut VecDeque<ServerSessionResult>,
	export: &mut FlvExport<C>,
	mut tags: flv::TagReader,
	peer: SocketAddr,
) -> Result<()> {
	let (mut reader, mut writer) = tokio::io::split(stream);
	let mut buffer = [0u8; READ_BUFFER];

	if flush_play_work(work, &mut writer, peer).await? {
		return Ok(());
	}

	loop {
		if flush_play_work(work, &mut writer, peer).await? {
			return Ok(());
		}
		tokio::select! {
			// Media from the broadcast: split into tags and send each one down.
			chunk = export.next() => match chunk? {
				Some(bytes) => send_flv_chunk(&mut writer, session, &mut tags, bytes).await?,
				// Broadcast ended: tell the player and finish.
				None => {
					let packet = session
						.finish_playing()
						.map_err(|e| crate::Error::Session(format!("rtmp finish play: {e:?}")))?;
					writer.write_all(&packet.bytes).await?;
					return Ok(());
				}
			},
			// Client input: feed the session so it can ack / tear down.
			res = reader.read(&mut buffer) => {
				let n = res?;
				if n == 0 {
					return Ok(());
				}
				let results = session
					.handle_input(&buffer[..n])
					.map_err(|e| crate::Error::Session(format!("rtmp handle_input: {e:?}")))?;
				work.extend(results);
			}
		}
	}
}

/// Flush responses queued by RTMP client input during playback.
async fn flush_play_work<W: AsyncWrite + Unpin>(
	work: &mut VecDeque<ServerSessionResult>,
	writer: &mut W,
	peer: SocketAddr,
) -> Result<bool> {
	while let Some(result) = work.pop_front() {
		match result {
			ServerSessionResult::OutboundResponse(packet) => writer.write_all(&packet.bytes).await?,
			ServerSessionResult::RaisedEvent(ServerSessionEvent::PlayStreamFinished { .. }) => {
				tracing::debug!(%peer, "viewer stopped playback");
				return Ok(true);
			}
			ServerSessionResult::RaisedEvent(other) => {
				tracing::trace!(%peer, kind = event_kind(&other), "ignoring RTMP event during play")
			}
			ServerSessionResult::UnhandleableMessageReceived(_) => {}
		}
	}
	Ok(false)
}

/// Convert one FLV chunk into RTMP media messages.
async fn send_flv_chunk<W: AsyncWrite + Unpin>(
	writer: &mut W,
	session: &mut ServerSession,
	tags: &mut flv::TagReader,
	bytes: bytes::Bytes,
) -> Result<()> {
	tags.push(&bytes);
	while let Some(tag) = tags.next().map_err(crate::Error::session)? {
		let ts = RtmpTimestamp::new(tag.timestamp);
		let packet = match tag.tag_type {
			flv::TAG_VIDEO => session.send_video_data(tag.body, ts, false),
			flv::TAG_AUDIO => session.send_audio_data(tag.body, ts, false),
			_ => continue,
		}
		.map_err(|e| crate::Error::Session(format!("rtmp send media: {e:?}")))?;
		writer.write_all(&packet.bytes).await?;
	}
	Ok(())
}

/// Write every queued [`OutboundResponse`](ServerSessionResult::OutboundResponse)
/// to the client, dropping the other result kinds.
async fn flush_outbound<S: Stream>(stream: &mut S, work: &mut VecDeque<ServerSessionResult>) -> anyhow::Result<()> {
	for result in work.drain(..) {
		if let ServerSessionResult::OutboundResponse(packet) = result {
			stream.write_all(&packet.bytes).await?;
		}
	}
	Ok(())
}

/// Feed client bytes through the session while we wait for the broadcast, until
/// the viewer hangs up or stops.
///
/// Returns `Ok(())` when the client closes the connection (EOF) or issues a
/// `play` teardown, so the caller can abandon the play. Crucially it does *not*
/// discard the bytes: RTMP is a single continuous chunk stream, so skipping any
/// bytes would desynchronize the session's deserializer for everything
/// [`play_pump`] parses afterwards.
///
/// It writes the responses the session owes before reading more, so `work` never
/// holds more than one read's results, and a viewer flooding commands without
/// reading the answers stalls on its own TCP window. A stop ends the wait at once,
/// even queued behind replies; other events are dropped, since nothing before
/// playback acts on them. Each await is a single read or
/// write, which moves bytes only when it completes, so dropping this future when
/// the broadcast arrives loses nothing.
async fn feed_input<S: Stream>(
	stream: &mut S,
	session: &mut ServerSession,
	work: &mut VecDeque<ServerSessionResult>,
) -> anyhow::Result<()> {
	let mut buffer = [0u8; READ_BUFFER];
	loop {
		// The viewer tore down the play before media started: stop waiting, even behind a reply
		// it will never read.
		if work.iter().any(|result| {
			matches!(
				result,
				ServerSessionResult::RaisedEvent(ServerSessionEvent::PlayStreamFinished { .. })
			)
		}) {
			return Ok(());
		}
		match work.front_mut() {
			Some(ServerSessionResult::OutboundResponse(packet)) if !packet.bytes.is_empty() => {
				let n = stream.write(&packet.bytes).await?;
				if n == 0 {
					return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
				}
				packet.bytes.drain(..n);
				continue;
			}
			Some(_) => {
				work.pop_front();
				continue;
			}
			None => {}
		}
		let n = stream.read(&mut buffer).await?;
		if n == 0 {
			return Ok(());
		}
		let results = session
			.handle_input(&buffer[..n])
			.map_err(|e| anyhow::anyhow!("rtmp handle_input: {e:?}"))?;
		work.extend(results);
	}
}

/// Perform the RTMP server handshake, returning any leftover bytes that followed
/// the client's final handshake packet (the start of the chunk stream).
async fn run_handshake<S: Stream>(stream: &mut S, peer: SocketAddr) -> anyhow::Result<Vec<u8>> {
	let handshake = Handshake::new(PeerType::Server);
	let remaining = drive_handshake(stream, |bytes| handshake.process_bytes(bytes))
		.await
		.map_err(|e| e.context(format!("rtmp handshake with {peer}")))?;
	tracing::debug!(%peer, "rtmp handshake complete");
	Ok(remaining)
}

/// Feed the peer's bytes to a handshake, starting with `first` for the first read, writing each
/// response until it completes, and return the bytes read past its end.
pub(crate) async fn drive_handshake<S: Stream>(
	stream: &mut S,
	first: impl FnOnce(&[u8]) -> std::result::Result<HandshakeStep, HandshakeError>,
) -> anyhow::Result<Vec<u8>> {
	let mut buffer = [0u8; 4096];
	let n = stream.read(&mut buffer).await?;
	anyhow::ensure!(n != 0, "rtmp peer closed during handshake");
	let mut step = first(&buffer[..n]).map_err(|e| anyhow::anyhow!("rtmp handshake: {e:?}"))?;
	loop {
		match step {
			HandshakeStep::InProgress {
				handshake,
				response_bytes,
			} => {
				stream.write_all(&response_bytes).await?;
				// A buffering transport such as TLS sends nothing until flushed.
				stream.flush().await?;
				let n = stream.read(&mut buffer).await?;
				anyhow::ensure!(n != 0, "rtmp peer closed during handshake");
				step = handshake
					.process_bytes(&buffer[..n])
					.map_err(|e| anyhow::anyhow!("rtmp handshake: {e:?}"))?;
			}
			HandshakeStep::Completed {
				response_bytes,
				remaining_bytes,
			} => {
				stream.write_all(&response_bytes).await?;
				return Ok(remaining_bytes);
			}
		}
	}
}

/// An active publish: the moq-mux FLV importer, which owns the origin-created
/// [`Route`](moq_net::origin::Route) it publishes into.
/// [`Self::close`] or dropping it closes the broadcast and unannounces the path;
/// [`Self::finish`] hands back the finished broadcast to linger on.
struct Publisher {
	importer: FlvImport,
	// Finished at a clean end, so the finished broadcast keeps serving the catalog.
	catalog: moq_mux::catalog::Producer,
	metadata: crate::metadata::Dropped,
	// Announces the path under this connection's fresh identity, so an encoder reconnecting
	// under the same key replaces this broadcast at once instead of resuming into it.
	// Closing its broadcast retracts it before the importer's fill clone drops.
	route: moq_net::origin::Route,
}

impl Publisher {
	/// Open a broadcast at `path` under a fresh identity and prime the importer with
	/// the FLV file header, so subsequent tags decode against an initialized demuxer.
	fn new(
		origin: &origin::Producer,
		path: &str,
		config: moq_mux::catalog::Config,
		options: moq_net::origin::RouteOptions,
	) -> crate::Result<Self> {
		let route = origin.route(path, options)?;
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), config)?;
		let mut importer = FlvImport::new(route.broadcast().clone(), catalog.reserve());

		// Feed the FLV file header once up front; media tags follow per message.
		importer.decode(&flv::file_header())?;

		Ok(Self {
			importer,
			catalog,
			metadata: crate::metadata::Dropped::new(path),
			route,
		})
	}

	/// Re-wrap one RTMP audio/video message body as an FLV tag and demux it.
	fn push(&mut self, tag_type: u8, timestamp: u32, body: &[u8]) -> anyhow::Result<()> {
		flv::import(&mut self.importer, tag_type, timestamp, body)
	}

	/// Declare the rates an `onMetaData` message states, returning whether `data` was one with any.
	fn describe(&mut self, timestamp: u32, data: &[u8]) -> anyhow::Result<bool> {
		let Some(rates) = crate::metadata::parse(data) else {
			return Ok(false);
		};
		self.push(flv::TAG_SCRIPT, timestamp, &rates.script())?;
		Ok(true)
	}

	/// Flush any buffered media and finish every track, the catalog included, keeping the
	/// finished broadcast up for `linger`.
	fn finish(self, linger: Duration) -> crate::Result<moq_mux::Linger<impl Sized>> {
		let Self {
			importer,
			mut catalog,
			metadata,
			route,
		} = self;
		let importer = importer.finish()?;
		catalog.finish()?;
		let broadcast = route.broadcast().clone();
		Ok(moq_mux::Linger::new(
			[broadcast],
			(importer, catalog, metadata, route),
			linger,
		))
	}

	/// Flush any buffered media, finish the catalog, close out the broadcast's open groups, and end
	/// the broadcast so the origin unannounces it immediately.
	fn close(mut self) -> crate::Result<()> {
		// Held until the broadcast closes, so the route retracts before the tracks drop.
		let _importer = self.importer.finish()?;
		self.catalog.finish()?;
		self.route.broadcast().close();
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	mod identity;
	mod isolation;
	mod publisher;
	mod push;

	#[tokio::test(start_paused = true)]
	async fn a_silent_peer_cannot_hold_a_handshake() {
		let (_client, server) = tokio::io::duplex(4096);
		let start = kio::clock::Instant::now();
		let result = Request::handshake(server, "127.0.0.1:1935".parse().unwrap()).await;
		assert!(result.is_err());
		assert_eq!(start.elapsed(), HANDSHAKE_TIMEOUT);
	}

	#[tokio::test(start_paused = true)]
	async fn blocked_control_output_cannot_bypass_the_publish_idle_budget() {
		let (mut stream, _peer) = tokio::io::duplex(1);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		let (packet, _) = session.send_ping_request().unwrap();
		let mut work = VecDeque::from([ServerSessionResult::OutboundResponse(packet)]);
		let origin = moq_tokio::origin::spawn();
		let mut publisher =
			Local::Coupled(Publisher::new(&origin, "idle", Default::default(), Default::default()).unwrap());
		let start = kio::clock::Instant::now();
		assert!(
			pump(
				&mut stream,
				&mut session,
				&mut work,
				&mut publisher,
				None::<&mut Forward<Conn>>,
				"127.0.0.1:1935".parse().unwrap(),
				&moq_mux::Stop::default(),
			)
			.await
			.is_err()
		);
		assert_eq!(start.elapsed(), PUBLISH_IDLE_TIMEOUT);
		drop(publisher);
	}

	#[tokio::test(start_paused = true)]
	async fn a_stop_interrupts_a_blocked_publish_control_write() {
		let (stream, _peer) = tokio::io::duplex(1);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		let (packet, _) = session.send_ping_request().unwrap();
		let work = VecDeque::from([ServerSessionResult::OutboundResponse(packet)]);
		let origin = moq_tokio::origin::spawn();
		let publisher =
			Local::Coupled(Publisher::new(&origin, "stop", Default::default(), Default::default()).unwrap());
		let stop = moq_mux::Stop::default();
		let signal = stop.clone();
		let task = tokio::spawn(async move {
			let mut stream = stream;
			let mut publisher = publisher;
			let mut work = work;
			pump(
				&mut stream,
				&mut session,
				&mut work,
				&mut publisher,
				None::<&mut Forward<Conn>>,
				"127.0.0.1:1935".parse().unwrap(),
				&stop,
			)
			.await
		});
		tokio::task::yield_now().await;
		signal.stop();
		assert_eq!(task.await.unwrap().unwrap(), End::Stopped);
	}

	/// A viewer waiting for its broadcast that floods input owing replies, without reading
	/// them, stalls on its own TCP window instead of growing the queue of owed replies.
	#[tokio::test(start_paused = true)]
	async fn a_flooding_viewer_cannot_grow_the_pre_play_queue() {
		use kodecs_rtmp::chunk_io::ChunkSerializer;
		use kodecs_rtmp::messages::RtmpMessage;

		let (mut stream, mut viewer) = tokio::io::duplex(1024);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		// A one-byte window makes every read owe an Acknowledgement, so megabytes of input
		// owe more replies than the 1 KiB the viewer leaves unread holds.
		let mut serializer = ChunkSerializer::new();
		let mut window = || {
			let payload = RtmpMessage::WindowAcknowledgement { size: 1 }
				.into_message_payload(RtmpTimestamp::new(0), 0)
				.unwrap();
			serializer.serialize(&payload, false, false).unwrap().bytes
		};
		let flood: Vec<u8> = (0..1_000_000).flat_map(|_| window()).collect();
		let flooder = tokio::spawn(async move {
			viewer.write_all(&flood).await.unwrap();
			viewer
		});

		let mut work = VecDeque::new();
		let fed = kio::clock::timeout(
			Duration::from_secs(60),
			feed_input(&mut stream, &mut session, &mut work),
		)
		.await;
		assert!(fed.is_err(), "the feed ended: {fed:?}");
		assert!(work.len() <= 1, "{} replies queued", work.len());
		assert!(!flooder.is_finished(), "the viewer wrote its whole flood unread");
		flooder.abort();
	}

	/// A viewer that stops before playback ends the wait even behind a reply it never reads.
	#[tokio::test(start_paused = true)]
	async fn a_stop_behind_an_unread_reply_ends_the_wait() {
		let (mut stream, _viewer) = tokio::io::duplex(1);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		let (packet, _) = session.send_ping_request().unwrap();
		let mut work = VecDeque::from([
			ServerSessionResult::OutboundResponse(packet),
			ServerSessionResult::RaisedEvent(ServerSessionEvent::PlayStreamFinished {
				app_name: "live".into(),
				stream_key: "cam".into(),
			}),
		]);
		kio::clock::timeout(
			Duration::from_secs(60),
			feed_input(&mut stream, &mut session, &mut work),
		)
		.await
		.expect("the stop waited on the reply")
		.unwrap();
	}

	#[tokio::test]
	async fn a_full_pending_set_evicts_the_oldest_instead_of_stopping_accepts() {
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		for id in 0..MAX_PENDING_REQUESTS as u64 {
			let (abort, registration) = AbortHandle::new_pair();
			server.pending_order.insert(id, abort);
			server.pending.push(Box::pin(async move {
				let request = Abortable::new(std::future::pending::<Option<Request<Conn>>>(), registration)
					.await
					.ok()
					.flatten();
				(id, request)
			}));
		}
		server.next_pending = MAX_PENDING_REQUESTS as u64;
		let addr = server.local_addr().unwrap();
		let client = tokio::spawn(async move {
			run_client(TcpStream::connect(addr).await.unwrap(), ClientMode::Publish).await;
		});
		let request = server.accept().await;
		assert!(matches!(request, Request::Publish(_)));
		assert_eq!(server.pending_order.len(), MAX_PENDING_REQUESTS - 1);
		assert_eq!(*server.pending_order.first_key_value().unwrap().0, 1);
		assert_eq!(server.pending.len(), MAX_PENDING_REQUESTS - 1);
		drop(request);
		client.await.unwrap();
	}

	#[tokio::test(start_paused = true)]
	async fn a_timestamp_rewind_ends_the_publish() {
		let (mut stream, _peer) = tokio::io::duplex(1024);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		let origin = moq_tokio::origin::spawn();
		let mut publisher =
			Local::Coupled(Publisher::new(&origin, "rewind", Default::default(), Default::default()).unwrap());
		let mut work = VecDeque::new();
		for (timestamp, data) in [
			(0, &[0xaf, 0, 0x12, 0x10][..]),
			(0, &[0xaf, 1, 0][..]),
			(1000, &[0xaf, 1, 0][..]),
			(0, &[0xaf, 1, 0][..]),
		] {
			work.push_back(ServerSessionResult::RaisedEvent(
				ServerSessionEvent::AudioDataReceived {
					app_name: "live".into(),
					stream_key: "rewind".into(),
					data: bytes::Bytes::copy_from_slice(data),
					timestamp: RtmpTimestamp::new(timestamp),
				},
			));
		}
		work.push_back(ServerSessionResult::RaisedEvent(
			ServerSessionEvent::PublishStreamFinished {
				app_name: "live".into(),
				stream_key: "rewind".into(),
			},
		));
		let result = pump(
			&mut stream,
			&mut session,
			&mut work,
			&mut publisher,
			None::<&mut Forward<Conn>>,
			"127.0.0.1:1935".parse().unwrap(),
			&moq_mux::Stop::default(),
		)
		.await;
		drop(publisher);
		assert!(result.is_err(), "a restarted timestamp domain kept publishing");
	}

	#[tokio::test(start_paused = true)]
	#[tracing_test::traced_test]
	async fn publish_metadata_drops_warn_once() {
		let (mut stream, _peer) = tokio::io::duplex(1024);
		let (mut session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		let origin = moq_tokio::origin::spawn();
		let mut publisher =
			Local::Coupled(Publisher::new(&origin, "metadata", Default::default(), Default::default()).unwrap());
		let mut work = VecDeque::from([ServerSessionResult::RaisedEvent(ServerSessionEvent::DataReceived {
			app_name: "live".into(),
			stream_key: "metadata".into(),
			data: bytes::Bytes::new(),
			timestamp: RtmpTimestamp::new(0),
		})]);
		// A custom script message goes through the session's own parser.
		work.extend(session.handle_input(&crate::metadata::cue_point_packet()).unwrap());
		work.push_back(ServerSessionResult::RaisedEvent(
			ServerSessionEvent::PublishStreamFinished {
				app_name: "live".into(),
				stream_key: "metadata".into(),
			},
		));
		pump(
			&mut stream,
			&mut session,
			&mut work,
			&mut publisher,
			None::<&mut Forward<Conn>>,
			"127.0.0.1:1935".parse().unwrap(),
			&moq_mux::Stop::default(),
		)
		.await
		.unwrap();
		let publisher = publisher.into_publisher().ok().unwrap();
		assert_eq!(publisher.metadata.count, 2);
		drop(publisher.finish(Duration::ZERO).unwrap());
		logs_assert(|lines| {
			let warnings = lines
				.iter()
				.filter(|line| line.contains("discarding RTMP stream metadata"))
				.count();
			let summary = lines.iter().any(|line| {
				line.contains("RTMP metadata discard summary")
					&& line.contains("path=metadata")
					&& line.contains("count=2")
			});
			if warnings == 1 && summary {
				Ok(())
			} else {
				Err(format!("warnings={warnings}, summary={summary}"))
			}
		});
	}

	use kodecs_rtmp::sessions::{ClientSessionConfig, ClientSessionEvent, ClientSessionResult, PublishMode};

	use crate::session::ClientSession;

	/// What the test client asks for once connected.
	#[derive(Clone, Copy)]
	enum ClientMode {
		Publish,
		Play,
	}

	/// Drive a real RTMP client over an already-connected `stream` through
	/// handshake -> connect(`live`) -> publish/play(`cam0`), pumping until aborted
	/// by the test. Generic over the transport so the same client exercises both
	/// plaintext RTMP and RTMPS.
	async fn run_client<S: Stream>(mut stream: S, mode: ClientMode) {
		let remaining = client_handshake(&mut stream).await;
		let mut buffer = [0u8; 4096];

		let mut session = ClientSession::new(ClientSessionConfig::new());
		let mut work: VecDeque<ClientSessionResult> = VecDeque::new();
		if !remaining.is_empty() {
			work.extend(session.handle_input(&remaining).unwrap());
		}
		// What FFmpeg sends for `rtmp://host/live//cam0`; requests report the app as `live`.
		work.push_back(session.request_connection("live/".to_string()).unwrap());

		loop {
			while let Some(result) = work.pop_front() {
				match result {
					ClientSessionResult::OutboundResponse(packet) => {
						stream.write_all(&packet.bytes).await.unwrap();
					}
					// Once connected, ask to publish or play; the command is sent
					// automatically as the createStream round trip completes.
					ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => {
						let result = match mode {
							ClientMode::Publish => session
								.request_publishing("cam0".to_string(), PublishMode::Live)
								.unwrap(),
							ClientMode::Play => session.request_playback("cam0".to_string()).unwrap(),
						};
						work.push_back(result);
					}
					_ => {}
				}
			}
			let n = match stream.read(&mut buffer).await {
				Ok(n) => n,
				Err(_) => return,
			};
			if n == 0 {
				return;
			}
			match session.handle_input(&buffer[..n]) {
				Ok(results) => work.extend(results),
				Err(_) => return,
			}
		}
	}

	/// How [`publish_one_keyframe`] leaves once its media is sent.
	enum Leave {
		/// `deleteStream`, then wait for the server to hang up.
		Unpublish,
		/// Keep publishing nothing until the server hangs up.
		Stay,
		/// Close the connection without unpublishing.
		Hangup,
	}

	/// An AVC sequence header and keyframe, each as a video message body.
	fn one_keyframe() -> Vec<Relayed> {
		let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		vseq.extend_from_slice(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x42, 0xc0, 0x1f]);
		vseq.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
		let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00];
		vframe.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);
		[vseq, vframe]
			.map(|body| (MessageKind::Video, bytes::Bytes::from(body), 0))
			.into()
	}

	/// Publish one AVC keyframe as `live/cam0` over `stream`, then leave.
	async fn publish_one_keyframe<S: Stream>(stream: S, leave: Leave) {
		publish_messages(stream, one_keyframe(), leave).await
	}

	/// Publish `messages` as `live/cam0` over `stream`, then leave.
	async fn publish_messages<S: Stream>(mut stream: S, messages: Vec<Relayed>, leave: Leave) {
		let remaining = client_handshake(&mut stream).await;
		let mut session = ClientSession::new(ClientSessionConfig::new());
		let mut work: VecDeque<ClientSessionResult> = VecDeque::new();
		work.extend(session.handle_input(&remaining).unwrap());
		work.push_back(session.request_connection("live".to_string()).unwrap());
		let mut buffer = [0u8; 4096];
		loop {
			while let Some(result) = work.pop_front() {
				match result {
					ClientSessionResult::OutboundResponse(packet) => stream.write_all(&packet.bytes).await.unwrap(),
					ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => work
						.push_back(
							session
								.request_publishing("cam0".to_string(), PublishMode::Live)
								.unwrap(),
						),
					ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestAccepted) => {
						for (kind, data, timestamp) in &messages {
							let (data, timestamp) = (data.clone(), RtmpTimestamp::new(*timestamp));
							let result = match kind {
								MessageKind::Audio => session.publish_audio_data(data, timestamp, false),
								MessageKind::Video => session.publish_video_data(data, timestamp, false),
								MessageKind::Data => session.publish_data(data, timestamp),
							};
							work.push_back(result.unwrap());
						}
						match leave {
							Leave::Unpublish => work.push_back(ClientSessionResult::OutboundResponse(
								session.stop_publishing().unwrap(),
							)),
							Leave::Stay => {}
							Leave::Hangup => {
								for result in work.drain(..) {
									if let ClientSessionResult::OutboundResponse(packet) = result {
										stream.write_all(&packet.bytes).await.unwrap();
									}
								}
								return;
							}
						}
					}
					_ => {}
				}
			}
			match stream.read(&mut buffer).await {
				Ok(0) | Err(_) => return,
				Ok(n) => work.extend(session.handle_input(&buffer[..n]).unwrap()),
			}
		}
	}

	/// Accept the publish arriving on `stream` into `origin` at `live/cam0`, lingering for `linger`.
	async fn accept_publish(stream: tokio::io::DuplexStream, origin: origin::Producer, linger: Duration) {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(publish)) = Request::handshake(stream, peer).await.unwrap() else {
			panic!("expected a publish request");
		};
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = linger;
		publish
			.accept(Import {
				publisher: &origin,
				broadcast: moq_net::Path::from_static("live/cam0"),
				ingest,
			})
			.await
			.unwrap();
	}

	/// A publish withdrawn (`deleteStream`) in the same read as its request is no request.
	#[tokio::test(start_paused = true)]
	async fn a_publish_withdrawn_in_one_read_is_no_request() {
		let (mut client, server) = tokio::io::duplex(64 * 1024);
		let client = tokio::spawn(async move {
			let remaining = client_handshake(&mut client).await;
			let mut session = ClientSession::new(ClientSessionConfig::new());
			let mut work: VecDeque<ClientSessionResult> = session.handle_input(&remaining).unwrap().into();
			work.push_back(session.request_connection("live".to_string()).unwrap());
			let mut buffer = [0u8; 4096];
			loop {
				let mut out = Vec::new();
				while let Some(result) = work.pop_front() {
					match result {
						ClientSessionResult::OutboundResponse(packet) => out.extend_from_slice(&packet.bytes),
						ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => work
							.push_back(
								session
									.request_publishing("cam0".to_string(), PublishMode::Live)
									.unwrap(),
							),
						_ => {}
					}
				}
				// Only once `publish` is queued can it be withdrawn, in the same write.
				if let Ok(packet) = session.stop_publishing() {
					out.extend_from_slice(&packet.bytes);
				}
				client.write_all(&out).await.unwrap();
				match client.read(&mut buffer).await {
					Ok(0) | Err(_) => return,
					Ok(n) => work.extend(session.handle_input(&buffer[..n]).unwrap()),
				}
			}
		});
		let peer = "127.0.0.1:1935".parse().unwrap();
		let request = Request::handshake(server, peer).await.unwrap();
		assert!(request.is_none(), "a withdrawn publish was handed out");
		client.await.unwrap();
	}

	/// Encoders carry tokens in `app`, `tcUrl`, and the stream key, so no
	/// log event may repeat them, whether in the query, the path, or the userinfo.
	#[tokio::test(start_paused = true)]
	#[tracing_test::traced_test]
	async fn connect_and_ignored_event_logs_leak_no_credentials() {
		const SECRET: &str = "s3cr3t-tok3n";

		let (client, server) = tokio::io::duplex(64 * 1024);
		let client = async move {
			let mut stream = client;
			let remaining = client_handshake(&mut stream).await;
			let mut config = ClientSessionConfig::new();
			config.tc_url = Some(format!(
				"rtmp://user:{SECRET}@ingest.test:1935/live/{SECRET}?jwt={SECRET}"
			));
			let mut session = ClientSession::new(config);
			let mut work: VecDeque<ClientSessionResult> = VecDeque::new();
			work.extend(session.handle_input(&remaining).unwrap());
			work.push_back(
				session
					.request_connection(format!("live/{SECRET}?jwt={SECRET}"))
					.unwrap(),
			);
			let mut buffer = [0u8; 4096];
			loop {
				while let Some(result) = work.pop_front() {
					match result {
						ClientSessionResult::OutboundResponse(packet) => stream.write_all(&packet.bytes).await.unwrap(),
						ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => work
							.push_back(
								session
									.request_publishing(format!("private-camera?jwt={SECRET}"), PublishMode::Live)
									.unwrap(),
							),
						ClientSessionResult::RaisedEvent(ClientSessionEvent::PublishRequestAccepted) => {
							stream
								.write_all(&session.stop_publishing().unwrap().bytes)
								.await
								.unwrap();
							return;
						}
						_ => {}
					}
				}
				match stream.read(&mut buffer).await {
					Ok(0) | Err(_) => return,
					Ok(n) => work.extend(session.handle_input(&buffer[..n]).unwrap()),
				}
			}
		};
		let server = async move {
			let peer = "127.0.0.1:1935".parse().unwrap();
			let Some(Request::Publish(publish)) = Request::handshake(server, peer).await.unwrap() else {
				panic!("expected a publish request");
			};
			let mut published = publish.open().await.unwrap();
			let State::Live(live) = &mut published.state else {
				panic!("expected a live publish");
			};
			// Route the client's key-bearing teardown through the playback loop, where it is ignored.
			let mut bytes = Vec::new();
			live.stream.read_to_end(&mut bytes).await.unwrap();
			live.work.extend(live.session.handle_input(&bytes).unwrap());
			flush_play_work(&mut live.work, &mut live.stream, peer).await.unwrap();
		};
		tokio::join!(client, server);

		assert!(logs_contain("rtmp connect"), "the connect event never logged");
		assert!(logs_contain("rtmp publish opened"), "the publish event never logged");
		assert!(logs_contain("ingest.test"), "the dialed host should still be logged");
		assert!(logs_contain("ignoring RTMP event during play"));
		assert!(logs_contain("PublishStreamFinished"));
		assert!(!logs_contain("private-camera"));
		assert!(!logs_contain(SECRET), "a credential reached the logs");
	}

	/// An unpublish is a clean end: the finished broadcast stays up for the linger, then
	/// closes. A hangup without one closes at once.
	#[tokio::test(start_paused = true)]
	async fn an_unpublish_lingers_and_a_hangup_does_not() {
		for (leave, linger) in [
			(Leave::Unpublish, Duration::from_secs(10)),
			(Leave::Hangup, Duration::ZERO),
		] {
			let origin = moq_tokio::origin::spawn();
			let consumer = origin.consume();
			let (client, server) = tokio::io::duplex(64 * 1024);
			let start = kio::clock::now();
			let accept = tokio::spawn(accept_publish(server, origin.clone(), Duration::from_secs(10)));
			// A hangup ends the identity at once, before a follower would hand it out, so this
			// requests it on its announcement instead.
			let mut announced = consumer.announced();
			let broadcast = async {
				announced.next().await.unwrap();
				consumer.request("live/cam0", None).await.unwrap()
			};
			let (broadcast, ()) = tokio::join!(broadcast, publish_one_keyframe(client, leave));

			accept.await.unwrap();
			assert_eq!(start.elapsed(), linger);
			assert!(broadcast.is_closed());
		}
	}

	/// A fired stop ends a live publish cleanly without the linger: the media and catalog
	/// finish where they got to, and the broadcast closes at once.
	#[tokio::test(start_paused = true)]
	async fn a_stop_finishes_the_publish_without_lingering() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (client, server) = tokio::io::duplex(64 * 1024);
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = Duration::from_secs(3600);
		let stop = ingest.stop.clone();
		let accept = tokio::spawn(async move {
			let peer = "127.0.0.1:1935".parse().unwrap();
			let Some(Request::Publish(publish)) = Request::handshake(server, peer).await.unwrap() else {
				panic!("expected a publish request");
			};
			let broadcast = moq_net::Path::from_static("live/cam0");
			publish
				.accept(Import {
					publisher: &origin,
					broadcast,
					ingest,
				})
				.await
		});
		let publishing = tokio::spawn(publish_one_keyframe(client, Leave::Stay));

		let broadcast = consumer
			.follow("live/cam0", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let name = loop {
			let catalog = catalogs.next().await.unwrap().expect("a catalog").value;
			if let Some(name) = catalog.video.renditions.keys().next() {
				break name.clone();
			}
		};
		let mut media = broadcast.track(&name).unwrap().subscribe(None).await.unwrap();
		let mut listing = broadcast
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		assert!(media.recv_group().await.unwrap().is_some(), "the keyframe is published");

		let start = kio::clock::now();
		stop.stop();
		accept.await.unwrap().unwrap();
		assert_eq!(start.elapsed(), Duration::ZERO, "the stop waited through the linger");
		for track in [&mut media, &mut listing] {
			while track.recv_group().await.expect("finished cleanly").is_some() {}
		}
		publishing.await.unwrap();
	}

	/// A hangup ends the catalog too, so a reader sees the publisher go rather than a
	/// producer dropped unfinished.
	#[tokio::test(start_paused = true)]
	async fn a_hangup_ends_the_catalog() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (mut client, server) = tokio::io::duplex(64 * 1024);
		let accept = tokio::spawn(accept_publish(server, origin.clone(), Duration::ZERO));
		let catalog = async {
			let broadcast = consumer
				.follow("live/cam0", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let track = broadcast.track(hang::Catalog::DEFAULT_NAME).unwrap();
			track.subscribe(None).await.unwrap()
		};
		// Holding the stream past the publish keeps the hangup until the catalog is subscribed.
		let (mut catalog, ()) = tokio::join!(catalog, publish_one_keyframe(&mut client, Leave::Hangup));
		drop(client);
		accept.await.unwrap();

		let end = loop {
			match catalog.recv_group().await {
				Ok(Some(_)) => continue,
				end => break end.map(|_| ()),
			}
		};
		assert!(end.is_ok(), "the catalog ends cleanly: {end:?}");
	}

	/// A late subscriber still reads the finished media during the linger, and an encoder
	/// reconnecting under the same key takes the path without ending it.
	#[tokio::test(start_paused = true)]
	async fn a_reconnect_leaves_the_linger_running() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (client, server) = tokio::io::duplex(64 * 1024);
		let accept = tokio::spawn(accept_publish(server, origin.clone(), Duration::from_secs(10)));
		publish_one_keyframe(client, Leave::Unpublish).await;

		kio::clock::sleep(Duration::from_secs(5)).await;
		let finished = consumer.request("live/cam0", None).await.unwrap();
		let mut video = finished.track("0.flv-v").unwrap().subscribe(None).await.unwrap();
		assert!(
			video.recv_group().await.unwrap().is_some(),
			"the late subscriber reads the tail"
		);
		assert!(!accept.is_finished());

		let (client, server) = tokio::io::duplex(64 * 1024);
		let _reconnect = tokio::spawn(accept_publish(server, origin.clone(), Duration::from_secs(10)));
		let _encoder = tokio::spawn(publish_one_keyframe(client, Leave::Hangup));
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!accept.is_finished(), "the newer publisher leaves the linger running");
		assert!(!finished.is_closed());

		let start = kio::clock::now();
		accept.await.unwrap();
		assert_eq!(start.elapsed(), Duration::from_secs(4));
		assert!(finished.is_closed());
	}

	/// One relayed message: its kind, payload, and timestamp.
	type Relayed = (MessageKind, bytes::Bytes, u32);

	/// What a remote ingest saw of a forwarded publish.
	struct Remote {
		stream_key: String,
		messages: Vec<Relayed>,
		unpublished: bool,
	}

	/// How a stand-in remote ingest ends a forwarded publish.
	#[derive(Clone, Copy)]
	enum RemoteEnd {
		/// Only when the publisher leaves.
		Never,
		/// Hang up after this many messages.
		HangUp(usize),
		/// After this many messages, send an error-level status whose code names no
		/// failure, and keep the connection open.
		Refuse(usize),
	}

	/// Accept the publish arriving on `stream` the way a remote ingest would, recording each
	/// message until the publisher leaves or `end` says otherwise.
	async fn remote_ingest(stream: tokio::io::DuplexStream, end: RemoteEnd) -> Remote {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(mut publish)) = Request::handshake(stream, peer).await.unwrap() else {
			panic!("expected a publish request");
		};
		let mut work = std::mem::take(&mut publish.work);
		work.extend(publish.session.accept().unwrap());
		let mut remote = Remote {
			stream_key: publish.stream_key.clone(),
			messages: Vec::new(),
			unpublished: false,
		};
		let mut buffer = [0u8; 4096];
		loop {
			while let Some(result) = work.pop_front() {
				let message = match result {
					ServerSessionResult::OutboundResponse(packet) => {
						publish.stream.write_all(&packet.bytes).await.unwrap();
						continue;
					}
					ServerSessionResult::RaisedEvent(ServerSessionEvent::AudioDataReceived {
						data, timestamp, ..
					}) => (MessageKind::Audio, data, timestamp.value),
					ServerSessionResult::RaisedEvent(ServerSessionEvent::VideoDataReceived {
						data, timestamp, ..
					}) => (MessageKind::Video, data, timestamp.value),
					ServerSessionResult::RaisedEvent(ServerSessionEvent::DataReceived { data, timestamp, .. }) => {
						(MessageKind::Data, data, timestamp.value)
					}
					ServerSessionResult::RaisedEvent(ServerSessionEvent::PublishStreamFinished { .. }) => {
						remote.unpublished = true;
						continue;
					}
					_ => continue,
				};
				remote.messages.push(message);
				match end {
					RemoteEnd::HangUp(n) if n == remote.messages.len() => return remote,
					RemoteEnd::Refuse(n) if n == remote.messages.len() => {
						use kodecs_rtmp::amf0::Amf0Value;
						let status = kodecs_rtmp::messages::RtmpMessage::Amf0Command {
							command_name: "onStatus".into(),
							transaction_id: 0.0,
							command_object: Amf0Value::Null,
							additional_arguments: vec![Amf0Value::Object(
								[
									("level".to_string(), Amf0Value::Utf8String("error".into())),
									(
										"code".to_string(),
										Amf0Value::Utf8String("NetStream.Record.NoAccess".into()),
									),
								]
								.into(),
							)],
						};
						let payload = status.into_message_payload(RtmpTimestamp::new(0), 1).unwrap();
						// A full header, so the client's chunk state needs nothing from the session's.
						let mut serializer = kodecs_rtmp::chunk_io::ChunkSerializer::new();
						let packet = serializer.serialize(&payload, true, false).unwrap();
						publish.stream.write_all(&packet.bytes).await.unwrap();
					}
					_ => {}
				}
			}
			match publish.stream.read(&mut buffer).await {
				Ok(0) | Err(_) => return remote,
				Ok(n) => work.extend(publish.session.handle_input(&buffer[..n]).unwrap()),
			}
		}
	}

	/// Forward the publish arriving on `stream` to the remote ingest on `dialed`, under its
	/// stream key `key?priority=1`, while publishing it into `origin` at `live/cam0`.
	async fn forward_publish(
		stream: tokio::io::DuplexStream,
		dialed: tokio::io::DuplexStream,
		origin: origin::Producer,
	) -> Result<()> {
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(publish)) = Request::handshake(stream, peer).await.unwrap() else {
			panic!("expected a publish request");
		};
		let url = url::Url::parse("rtmp://remote.example/app").unwrap();
		let dial = async move {
			crate::Client::with_stream(dialed, &url)
				.await?
				.forward("key?priority=1")
				.await
		};
		publish.forward(cam0(&origin), dial).await
	}

	/// An import into `origin` at `live/cam0` that ends without lingering.
	fn cam0(origin: &origin::Producer) -> Import<'_> {
		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = Duration::ZERO;
		Import {
			publisher: origin,
			broadcast: moq_net::Path::from_static("live/cam0"),
			ingest,
		}
	}

	/// An encoder that leaves while the remote is still being dialed drops the dial
	/// unfinished, and its broadcast was never announced meanwhile.
	#[tokio::test(start_paused = true)]
	async fn a_client_leaving_during_the_dial_drops_it() {
		let origin = moq_tokio::origin::spawn();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let url = url::Url::parse("rtmp://edge.example/live").unwrap();
		let encoder = tokio::spawn(async move {
			crate::Client::with_stream(encoder, &url)
				.await
				.unwrap()
				.forward("cam0")
				.await
		});
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(publish)) = Request::handshake(edge, peer).await.unwrap() else {
			panic!("expected a publish request");
		};

		let (dialing, mut dropped) = tokio::sync::oneshot::channel::<()>();
		let (polled, started) = tokio::sync::oneshot::channel::<()>();
		let dial = async move {
			let _dialing = dialing;
			polled.send(()).unwrap();
			std::future::pending::<Result<Forward<tokio::io::DuplexStream>>>().await
		};
		let consumer = origin.consume();
		let mut announced = consumer.announced();
		let (forwarded, ()) = tokio::join!(
			kio::clock::timeout(REQUEST_TIMEOUT, publish.forward(cam0(&origin), dial)),
			async {
				started.await.expect("the dial was never polled");
				// The route stays hidden while the remote has yet to accept.
				let wait = kio::clock::timeout(Duration::from_secs(1), announced.next()).await;
				assert!(wait.is_err(), "announced before the remote accepted: {wait:?}");
				// The encoder hangs up while it waits for its reply.
				encoder.abort();
			}
		);
		forwarded
			.expect("the client leaving ends the wait for the remote")
			.expect_err("the client left");
		assert_eq!(
			dropped.try_recv(),
			Err(tokio::sync::oneshot::error::TryRecvError::Closed),
			"the dial was dropped unfinished"
		);
	}

	/// A path the origin refuses rejects the encoder before the remote is dialed, so the
	/// remote never sees a publish for a broadcast that cannot exist here.
	#[tokio::test(start_paused = true)]
	async fn a_refused_path_never_dials() {
		let scope = moq_net::Prefixes::from(moq_net::Prefix::try_from("elsewhere").unwrap());
		let origin = moq_tokio::origin::spawn().scope("", &scope).unwrap();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let url = url::Url::parse("rtmp://edge.example/live").unwrap();
		let encoder = tokio::spawn(async move {
			crate::Client::with_stream(encoder, &url)
				.await
				.unwrap()
				.forward("cam0")
				.await
		});
		let peer = "127.0.0.1:1935".parse().unwrap();
		let Some(Request::Publish(publish)) = Request::handshake(edge, peer).await.unwrap() else {
			panic!("expected a publish request");
		};

		let dialed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let dial = {
			let dialed = dialed.clone();
			async move {
				dialed.store(true, std::sync::atomic::Ordering::SeqCst);
				std::future::pending::<Result<Forward<tokio::io::DuplexStream>>>().await
			}
		};
		publish
			.forward(cam0(&origin), dial)
			.await
			.expect_err("the path is refused");
		assert!(
			!dialed.load(std::sync::atomic::Ordering::SeqCst),
			"the remote was dialed"
		);
		encoder.await.unwrap().err().expect("the encoder was refused");
	}

	/// A forward hands the remote every message the encoder published, payload and timestamp
	/// as sent, script data the import drops included, on the remote's own stream key, and
	/// unpublishes there when the encoder does; the import publishes the same broadcast.
	#[tokio::test(start_paused = true)]
	async fn a_forward_relays_every_message_as_sent() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let (dialed, remote) = tokio::io::duplex(64 * 1024);
		let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::Never));
		let edge = tokio::spawn(forward_publish(edge, dialed, origin.clone()));

		let caption = kodecs_rtmp::amf0::serialize(&vec![
			kodecs_rtmp::amf0::Amf0Value::Utf8String("onCaptionInfo".into()),
			kodecs_rtmp::amf0::Amf0Value::Object(
				[
					(
						"type".to_string(),
						kodecs_rtmp::amf0::Amf0Value::Utf8String("708".into()),
					),
					(
						"data".to_string(),
						kodecs_rtmp::amf0::Amf0Value::Utf8String("AAAA".into()),
					),
				]
				.into(),
			),
		])
		.unwrap();
		let mut messages = one_keyframe();
		messages.insert(1, (MessageKind::Data, caption.into(), 0));
		// An AAC sequence header, at a later timestamp than the video.
		messages.push((
			MessageKind::Audio,
			bytes::Bytes::from_static(&[0xaf, 0x00, 0x12, 0x10]),
			21,
		));

		let mut announced = consumer.announced();
		let ((), announce) = tokio::join!(
			publish_messages(encoder, messages.clone(), Leave::Unpublish),
			announced.next()
		);
		let Some(moq_net::announce::Event::Present(announce)) = announce else {
			panic!("expected the broadcast announced: {announce:?}");
		};
		assert_eq!(announce.prefix.as_str(), "live/cam0");

		let remote = remote.await.unwrap();
		assert_eq!(remote.stream_key, "key?priority=1");
		assert_eq!(remote.messages, messages);
		assert!(remote.unpublished, "the remote saw the encoder unpublish");
		edge.await.unwrap().unwrap();
	}

	/// The remote hanging up mid-publish ends the encoder's connection and its broadcast at
	/// once, while the encoder sends nothing more.
	#[tokio::test(start_paused = true)]
	async fn a_remote_hangup_ends_the_publish() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let (dialed, remote) = tokio::io::duplex(64 * 1024);
		let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::HangUp(1)));
		let edge = tokio::spawn(forward_publish(edge, dialed, origin.clone()));

		// The encoder stays until the edge hangs up on it.
		let start = kio::clock::now();
		let mut announced = consumer.announced();
		let ((), announce) = tokio::join!(publish_messages(encoder, one_keyframe(), Leave::Stay), async {
			announced.next().await.unwrap();
			consumer.request("live/cam0", None).await.unwrap()
		});
		assert_eq!(remote.await.unwrap().messages.len(), 1);
		edge.await.unwrap().expect_err("the remote hung up");
		// At once, not when the encoder's silence runs out the media deadline.
		assert_eq!(start.elapsed(), Duration::ZERO);
		assert!(announce.is_closed(), "the broadcast ended with the forward");
	}

	/// An error-level status ends the forward at once even when its code names no failure
	/// and the remote leaves the connection open.
	#[tokio::test(start_paused = true)]
	async fn a_remote_error_status_ends_the_publish() {
		let origin = moq_tokio::origin::spawn();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let (dialed, remote) = tokio::io::duplex(64 * 1024);
		let _remote = tokio::spawn(remote_ingest(remote, RemoteEnd::Refuse(1)));
		let edge = tokio::spawn(forward_publish(edge, dialed, origin.clone()));

		let start = kio::clock::now();
		publish_messages(encoder, one_keyframe(), Leave::Stay).await;
		let err = edge.await.unwrap().expect_err("the remote refused");
		assert!(err.to_string().contains("NetStream.Record.NoAccess"), "{err}");
		assert_eq!(start.elapsed(), Duration::ZERO);
	}

	/// The client half of the RTMP handshake, returning the bytes read past it.
	async fn client_handshake<S: Stream>(stream: &mut S) -> Vec<u8> {
		crate::dial::client_handshake(stream).await.unwrap()
	}

	/// A received RTMP media message: `is_video` and the message body.
	type Media = (bool, bytes::Bytes);

	fn set_connect_capabilities(session: &mut ClientSession, caps_ex: u32, fourccs: &[&[u8; 4]]) {
		let mut properties = HashMap::new();
		if caps_ex != 0 {
			properties.insert("capsEx".to_string(), Amf0Value::Number(caps_ex as f64));
		}
		if !fourccs.is_empty() {
			properties.insert(
				"fourCcList".to_string(),
				Amf0Value::StrictArray(
					fourccs
						.iter()
						.map(|fourcc| Amf0Value::Utf8String(String::from_utf8_lossy(*fourcc).into_owned()))
						.collect(),
				),
			);
		}
		if !properties.is_empty() {
			session.set_connect_request_properties(properties).unwrap();
		}
	}

	/// Drive an RTMP play client over `stream`, collecting media messages until `want` have
	/// arrived or the server hangs up.
	async fn play_client_collect<S: Stream>(stream: S, want: usize, caps_ex: u32, fourccs: &[&[u8; 4]]) -> Vec<Media> {
		let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
		let client = play_client(stream, caps_ex, fourccs, tx);
		tokio::pin!(client);
		let mut media = Vec::new();
		while media.len() < want {
			tokio::select! {
				Some(next) = rx.recv() => media.push(next),
				() = &mut client => break,
			}
		}
		while media.len() < want
			&& let Ok(next) = rx.try_recv()
		{
			media.push(next);
		}
		media
	}

	/// Drive an RTMP play client over `stream` through handshake -> connect(`live`)
	/// -> play(`cam0`), sending each media message to `media` until the server hangs up.
	async fn play_client<S: Stream>(
		mut stream: S,
		caps_ex: u32,
		fourccs: &[&[u8; 4]],
		media: tokio::sync::mpsc::UnboundedSender<Media>,
	) {
		// Handshake.
		let remaining = client_handshake(&mut stream).await;
		let mut buffer = [0u8; 4096];

		let mut session = ClientSession::new(ClientSessionConfig::new());
		let mut work: VecDeque<ClientSessionResult> = VecDeque::new();
		if !remaining.is_empty() {
			work.extend(session.handle_input(&remaining).unwrap());
		}
		set_connect_capabilities(&mut session, caps_ex, fourccs);
		work.push_back(session.request_connection("live".to_string()).unwrap());

		loop {
			while let Some(result) = work.pop_front() {
				match result {
					ClientSessionResult::OutboundResponse(packet) => {
						stream.write_all(&packet.bytes).await.unwrap();
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => {
						work.push_back(session.request_playback("cam0".to_string()).unwrap());
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::VideoDataReceived { data, .. }) => {
						let _ = media.send((true, data));
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::AudioDataReceived { data, .. }) => {
						let _ = media.send((false, data));
					}
					_ => {}
				}
			}
			let n = stream.read(&mut buffer).await.expect("read RTMP play message");
			if n == 0 {
				return;
			}
			work.extend(session.handle_input(&buffer[..n]).unwrap());
		}
	}

	async fn play_client_first_status<S: Stream>(mut stream: S, caps_ex: u32, fourccs: &[&[u8; 4]]) -> Option<String> {
		fn raw_status(deserializer: &mut kodecs_rtmp::chunk_io::ChunkDeserializer, bytes: &[u8]) -> Option<String> {
			let mut input = bytes;
			while let Some(payload) = deserializer.get_next_message(input).unwrap() {
				input = &[];
				if let Ok(kodecs_rtmp::messages::RtmpMessage::SetChunkSize { size }) = payload.to_rtmp_message() {
					deserializer.set_max_chunk_size(size as usize).unwrap();
				}
				// AMF0 reads through the borrowed views, as the gateway's own sessions do.
				if let Ok(Some(kodecs_rtmp::messages::Amf0Message::Command {
					name, mut arguments, ..
				})) = payload.amf0()
					&& (name == "onStatus" || name == "_error")
					&& let Some(kodecs_rtmp::amf0::Value::Object(properties)) = arguments.next()
					&& let Some(kodecs_rtmp::amf0::Value::Utf8String(code)) = properties.get("code")
				{
					return Some(code.to_owned());
				}
			}
			None
		}

		let remaining = client_handshake(&mut stream).await;
		let mut buffer = [0u8; 4096];

		let mut session = ClientSession::new(ClientSessionConfig::new());
		let mut work: VecDeque<ClientSessionResult> = VecDeque::new();
		let mut deserializer = kodecs_rtmp::chunk_io::ChunkDeserializer::new();
		if let Some(code) = raw_status(&mut deserializer, &remaining) {
			return Some(code);
		}
		if !remaining.is_empty() {
			work.extend(session.handle_input(&remaining).unwrap());
		}
		set_connect_capabilities(&mut session, caps_ex, fourccs);
		work.push_back(session.request_connection("live".to_string()).unwrap());

		loop {
			while let Some(result) = work.pop_front() {
				match result {
					ClientSessionResult::OutboundResponse(packet) => {
						stream.write_all(&packet.bytes).await.unwrap();
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::ConnectionRequestAccepted { .. }) => {
						work.push_back(session.request_playback("cam0".to_string()).unwrap());
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::PlaybackRequestAccepted) => {
						return Some("NetStream.Play.Start".to_string());
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::UnhandleableOnStatusCode { code, .. }) => {
						return Some(code);
					}
					ClientSessionResult::RaisedEvent(ClientSessionEvent::VideoDataReceived { .. })
					| ClientSessionResult::RaisedEvent(ClientSessionEvent::AudioDataReceived { .. }) => {
						return Some("media".to_string());
					}
					_ => {}
				}
			}
			let n = stream.read(&mut buffer).await.unwrap();
			if n == 0 {
				return None;
			}
			if let Some(code) = raw_status(&mut deserializer, &buffer[..n]) {
				return Some(code);
			}
			work.extend(session.handle_input(&buffer[..n]).unwrap());
		}
	}

	/// End-to-end play: publish a real broadcast into an origin (via the FLV importer, so it
	/// carries a catalog + frames), then drive an RTMP play client and assert it receives the
	/// muxed AVC sequence header and keyframe back.
	#[tokio::test]
	async fn play_streams_broadcast_to_client() {
		kio::clock::host_time(); // real TCP sockets
		// An AVC sequence-header tag body: keyframe + AVC CodecID, AVCPacketType 0,
		// composition time 0, then a minimal avcC (one SPS, one PPS).
		let avcc = {
			let sps = [0x67u8, 0x42, 0xc0, 0x1f];
			let mut out = vec![0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe1, 0x00, sps.len() as u8];
			out.extend_from_slice(&sps);
			out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
			out
		};
		let mut vseq = vec![0x17, 0x00, 0x00, 0x00, 0x00];
		vseq.extend_from_slice(&avcc);
		// A keyframe NALU tag body: AVCPacketType 1, then a length-prefixed IDR.
		let mut vframe = vec![0x17, 0x01, 0x00, 0x00, 0x00];
		vframe.extend_from_slice(&[0, 0, 0, 5, 0x65, 0x88, 0x84, 0x21, 0x00]);

		// Publish the broadcast at `live/cam0` by feeding synthetic FLV to the importer.
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route("live/cam0", moq_net::origin::RouteOptions::default())
			.unwrap();
		let catalog =
			moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let mut importer = FlvImport::new(broadcast.broadcast().clone(), catalog.reserve());
		importer.decode(&flv::file_header()).unwrap();
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vseq)).unwrap();
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vframe)).unwrap();
		let _finished = importer.finish().unwrap();

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();
		let consumer = origin.consume();

		// Serve the first (play) request against the populated origin.
		let server_task = tokio::spawn(async move {
			let request = server.accept().await;
			let Request::Play(play) = request else {
				panic!("expected a play request");
			};
			play.accept(Export::new(&consumer, moq_net::Path::from_static("live/cam0")))
				.await
				.unwrap();
		});

		let stream = TcpStream::connect(addr).await.unwrap();
		let media = kio::clock::timeout(Duration::from_secs(5), play_client_collect(stream, 2, 0, &[]))
			.await
			.expect("play client timed out");

		assert!(
			media.len() >= 2,
			"expected the seq header and a keyframe, got {}",
			media.len()
		);
		// First video message is the AVC sequence header (AVCPacketType 0).
		assert!(media[0].0, "first message should be video");
		assert_eq!(media[0].1[0], 0x17);
		assert_eq!(media[0].1[1], 0x00);
		// Second is the keyframe NALU (AVCPacketType 1).
		assert!(media[1].0, "second message should be video");
		assert_eq!(media[1].1[1], 0x01);

		server_task.abort();
	}

	#[tokio::test]
	async fn play_enhanced_codec_rejects_legacy_client() {
		kio::clock::host_time(); // real TCP sockets
		const VP9_KEYFRAME_320X240: &[u8] = &[0x82, 0x49, 0x83, 0x42, 0x20, 0x13, 0xf0, 0x0e, 0xf0, 0x00];

		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route("live/cam0", moq_net::origin::RouteOptions::default())
			.unwrap();
		let catalog =
			moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let mut importer = FlvImport::new(broadcast.broadcast().clone(), catalog.reserve());
		importer.decode(&flv::file_header()).unwrap();

		// Enhanced video CodedFrames keyframe: ex-header, keyframe, packet type 1.
		let mut vp9 = vec![0x80 | (1 << 4) | 1];
		vp9.extend_from_slice(b"vp09");
		vp9.extend_from_slice(VP9_KEYFRAME_320X240);
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &vp9)).unwrap();
		let _finished = importer.finish().unwrap();

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();
		let consumer = origin.consume();

		let server_task = tokio::spawn(async move {
			let request = server.accept().await;
			let Request::Play(play) = request else {
				panic!("expected a play request");
			};
			// The refusal reaches the viewer and the caller both.
			play.accept(Export::new(&consumer, moq_net::Path::from_static("live/cam0")))
				.await
				.unwrap_err();
		});

		let stream = TcpStream::connect(addr).await.unwrap();
		let status = kio::clock::timeout(Duration::from_secs(5), play_client_first_status(stream, 0, &[]))
			.await
			.expect("play client timed out");

		assert_eq!(status.as_deref(), Some("NetStream.Play.Failed"));
		server_task.await.unwrap();
	}

	/// A single-track client gets the best rendition it can decode, whatever the
	/// names; a multitrack client must decode every rendition.
	#[test]
	fn play_selection_picks_the_best_playable_rendition() {
		fn rendition(codec: impl Into<hang::catalog::VideoCodec>, height: u32) -> VideoConfig {
			let mut config = VideoConfig::new(codec);
			config.coded_width = Some(height * 16 / 9);
			config.coded_height = Some(height);
			config
		}
		let h264 = hang::catalog::H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		};

		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		// Name order would pick the lowest rendition.
		catalog
			.video
			.renditions
			.insert("a".to_string(), rendition(h264.clone(), 360));
		catalog.video.renditions.insert(
			"b".to_string(),
			rendition(
				hang::catalog::H265 {
					in_band: false,
					profile_space: 0,
					profile_idc: 1,
					profile_compatibility_flags: [0x60, 0, 0, 0],
					tier: hang::catalog::Tier::Main,
					level_idc: 120,
					constraint_flags: [0x90, 0, 0, 0, 0, 0],
				},
				1080,
			),
		);
		catalog.video.renditions.insert("c".to_string(), rendition(h264, 720));

		fn best(catalog: &moq_mux::catalog::hang::Catalog, capabilities: &Capabilities) -> Option<String> {
			let select = play_selection(catalog, capabilities).unwrap();
			let mut catalog = catalog.clone();
			select.retain(&mut catalog);
			catalog.video.ranked().next().map(|(name, _)| name.clone())
		}

		let legacy = Capabilities::default();
		assert_eq!(best(&catalog, &legacy).as_deref(), Some("c"));

		let hevc = FourCcSupport {
			any: false,
			fourccs: vec![*b"hvc1"],
		};
		let enhanced = Capabilities::new(0, hevc.clone(), FourCcSupport::default());
		assert_eq!(best(&catalog, &enhanced).as_deref(), Some("b"));

		// Multitrack carries every rendition, so one the client can't decode refuses the play.
		let multitrack = Capabilities::new(CAPS_EX_MULTITRACK, hevc.clone(), FourCcSupport::default());
		assert!(play_selection(&catalog, &multitrack).is_err());

		// A disabled rendition is never selected, so a single-track client gets the best enabled
		// one, and a multitrack client that can't decode it still plays the rest.
		catalog.video.renditions.get_mut("c").unwrap().enabled = false;
		assert_eq!(best(&catalog, &legacy).as_deref(), Some("a"));
		let avc = FourCcSupport {
			any: false,
			fourccs: vec![*b"avc1"],
		};
		let h264_only = Capabilities::new(CAPS_EX_MULTITRACK, avc, FourCcSupport::default());
		assert!(
			play_selection(&catalog, &h264_only).is_err(),
			"b is enabled and is H.265"
		);
		catalog.video.renditions.get_mut("b").unwrap().enabled = false;
		assert!(play_selection(&catalog, &h264_only).is_ok());
		assert_eq!(best(&catalog, &h264_only).as_deref(), Some("a"));

		// A single-track client that decodes only a disabled rendition is refused, not
		// accepted with no video: the selection never takes the disabled one.
		catalog.video.renditions.get_mut("b").unwrap().enabled = true;
		catalog.video.renditions.get_mut("a").unwrap().enabled = false;
		let err = play_selection(&catalog, &legacy).expect_err("only disabled renditions are H.264");
		assert!(err.contains("hvc1"), "{err}");
		// With no enabled video at all, there is nothing to refuse.
		catalog.video.renditions.get_mut("b").unwrap().enabled = false;
		assert!(play_selection(&catalog, &legacy).is_ok());
	}

	/// A single-track client gets the best audio rendition it can play, not the first by name.
	/// A multitrack client must still play every rendition.
	#[test]
	fn play_selection_picks_the_best_playable_audio() {
		fn audio(codec: AudioCodec, bitrate: u64) -> hang::catalog::AudioConfig {
			let mut config = hang::catalog::AudioConfig::new(codec, 48_000, 2);
			config.bitrate = Some(bitrate);
			config
		}

		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		// Name order would check Opus first and refuse a legacy client that can play the AAC.
		catalog
			.audio
			.renditions
			.insert("a".to_string(), audio(AudioCodec::Opus, 128_000));
		catalog.audio.renditions.insert(
			"b".to_string(),
			audio(AudioCodec::AAC(hang::catalog::AAC { profile: 2 }), 64_000),
		);

		let legacy = Capabilities::default();
		let select = play_selection(&catalog, &legacy).expect("aac is playable");
		let mut kept = catalog.clone();
		select.retain(&mut kept);
		assert_eq!(
			kept.audio.renditions.keys().map(String::as_str).collect::<Vec<_>>(),
			["b"]
		);

		// Nothing the client can play: cite the best rendition, not the first name.
		let mut unsupported = moq_mux::catalog::hang::Catalog::default();
		unsupported
			.audio
			.renditions
			.insert("a".to_string(), audio(AudioCodec::Opus, 32_000));
		unsupported
			.audio
			.renditions
			.insert("b".to_string(), audio(AudioCodec::Ac3, 128_000));
		let err = play_selection(&unsupported, &legacy).expect_err("no playable audio");
		assert!(err.contains("ac-3"), "{err}");

		// A disabled AAC rendition does not make the play acceptable.
		let mut disabled = catalog.clone();
		disabled.audio.renditions.get_mut("b").unwrap().enabled = false;
		let err = play_selection(&disabled, &legacy).expect_err("the only AAC is disabled");
		assert!(err.contains("Opus"), "{err}");

		// An advertised enhanced codec is kept, but not a sibling codec the client never
		// advertised, even at a higher bitrate: an AC-3 decoder can't play E-AC-3.
		let mut ac3 = moq_mux::catalog::hang::Catalog::default();
		ac3.audio
			.renditions
			.insert("a".to_string(), audio(AudioCodec::Ac3, 128_000));
		ac3.audio
			.renditions
			.insert("b".to_string(), audio(AudioCodec::Ec3, 256_000));
		let support = FourCcSupport {
			any: false,
			fourccs: vec![*b"ac-3"],
		};
		let select = play_selection(&ac3, &Capabilities::new(0, FourCcSupport::default(), support)).unwrap();
		let mut kept = ac3.clone();
		select.retain(&mut kept);
		assert_eq!(
			kept.audio.renditions.keys().map(String::as_str).collect::<Vec<_>>(),
			["a"]
		);

		// Multitrack still requires every rendition.
		let multitrack = Capabilities::new(
			CAPS_EX_MULTITRACK,
			FourCcSupport::default(),
			FourCcSupport {
				any: false,
				fourccs: vec![*b"Opus"],
			},
		);
		assert!(play_selection(&catalog, &multitrack).is_err());
	}

	#[test]
	fn play_capability_check_uses_per_kind_decode_support() {
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		catalog.video.renditions.insert(
			"video".to_string(),
			hang::catalog::VideoConfig::new(hang::catalog::VP9 {
				level: 10,
				bit_depth: 8,
				..Default::default()
			}),
		);

		let video_support = FourCcSupport {
			any: false,
			fourccs: vec![*b"vp09"],
		};
		assert!(play_selection(&catalog, &Capabilities::new(0, video_support, FourCcSupport::default())).is_ok());

		let audio_support = FourCcSupport {
			any: false,
			fourccs: vec![*b"vp09"],
		};
		assert!(play_selection(&catalog, &Capabilities::new(0, FourCcSupport::default(), audio_support)).is_err());

		let wildcard = FourCcSupport {
			any: true,
			fourccs: Vec::new(),
		};
		assert!(play_selection(&catalog, &Capabilities::new(0, wildcard, FourCcSupport::default())).is_ok());
	}

	/// End-to-end multitrack egress: publish a broadcast carrying two H.264
	/// renditions, then a play client that advertised the multitrack `capsEx`
	/// receives enhanced-RTMP multitrack video tags for both track ids. Proves the
	/// negotiation reaches the FLV muxer.
	#[tokio::test]
	async fn play_multitrack_to_capable_client() {
		kio::clock::host_time(); // real TCP sockets
		// Enhanced-RTMP multitrack framing constants, matching moq-mux's FLV muxer.
		const EX: u8 = 0x80;
		const MULTITRACK: u8 = 5;
		const SEQUENCE_START: u8 = 0;
		const CODED_FRAMES: u8 = 1;
		const MANY_TRACKS: u8 = 1;

		let avcc = |level: u8| {
			let sps = [0x67u8, 0x42, 0xc0, level];
			let mut out = vec![0x01, 0x42, 0xc0, level, 0xff, 0xe1, 0x00, sps.len() as u8];
			out.extend_from_slice(&sps);
			out.extend_from_slice(&[0x01, 0x00, 0x04, 0x68, 0xce, 0x3c, 0x80]);
			out
		};

		// Build one ManyTracks multitrack video tag body over two avc1 tracks.
		let multitrack_body = |packet_type: u8, tracks: &[(u8, Vec<u8>)]| {
			let mut body = vec![EX | (1 << 4) | MULTITRACK, (MANY_TRACKS << 4) | packet_type];
			body.extend_from_slice(b"avc1"); // shared codec
			for (track_id, payload) in tracks {
				body.push(*track_id);
				body.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]); // UI24 size
				body.extend_from_slice(payload);
			}
			body
		};

		let seq = multitrack_body(SEQUENCE_START, &[(0, avcc(0x1f)), (1, avcc(0x1e))]);
		// CodedFrames: avc1 prefixes a 3-byte composition time (zero) before the NALU.
		let nalu = |b: u8| vec![0, 0, 0, 0, 0, 5, 0x65, b, 0x84, 0x21, 0x00];
		let frames = multitrack_body(CODED_FRAMES, &[(0, nalu(0x88)), (1, nalu(0x99))]);

		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route("live/cam0", moq_net::origin::RouteOptions::default())
			.unwrap();
		let catalog =
			moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let mut importer = FlvImport::new(broadcast.broadcast().clone(), catalog.reserve());
		importer.decode(&flv::file_header()).unwrap();
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &seq)).unwrap();
		importer.decode(&flv::tag(flv::TAG_VIDEO, 0, &frames)).unwrap();
		let _finished = importer.finish().unwrap();

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();
		let consumer = origin.consume();

		let server_task = tokio::spawn(async move {
			let request = server.accept().await;
			let Request::Play(play) = request else {
				panic!("expected a play request");
			};
			play.accept(Export::new(&consumer, moq_net::Path::from_static("live/cam0")))
				.await
				.unwrap();
		});

		// The player advertises multitrack; collect the four video messages (two
		// sequence headers + two keyframes across the two tracks).
		let stream = TcpStream::connect(addr).await.unwrap();
		let media = kio::clock::timeout(
			Duration::from_secs(5),
			play_client_collect(stream, 4, CAPS_EX_MULTITRACK, &[b"avc1"]),
		)
		.await
		.expect("play client timed out");

		let video: Vec<&bytes::Bytes> = media.iter().filter(|(is_video, _)| *is_video).map(|(_, d)| d).collect();
		assert!(
			video.len() >= 2,
			"expected multitrack video messages, got {}",
			video.len()
		);
		// Every video message uses the multitrack framing (packet type 5) over avc1.
		for data in &video {
			assert_eq!(data[0] & 0x0f, MULTITRACK, "video message should be multitrack-framed");
			assert_eq!(&data[2..6], b"avc1");
		}
		// Both track ids show up (the byte after the FourCC in each OneTrack tag).
		let mut track_ids: Vec<u8> = video.iter().map(|data| data[6]).collect();
		track_ids.sort_unstable();
		track_ids.dedup();
		assert_eq!(
			track_ids,
			vec![0, 1],
			"both renditions should egress as multitrack tracks"
		);

		server_task.abort();
	}

	#[tokio::test]
	async fn play_missing_broadcast_rejects_without_start() {
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();

		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();

		let stream = TcpStream::connect(addr).await.unwrap();
		let client = tokio::spawn(async move {
			run_client(stream, ClientMode::Play).await;
		});
		let request = server.accept().await;
		let Request::Play(play) = request else {
			panic!("expected a play request");
		};

		tokio::time::pause();
		let server_task = tokio::spawn(async move {
			play.accept(Export::new(&consumer, moq_net::Path::from_static("live/missing")))
				.await
				.unwrap_err();
		});

		tokio::task::yield_now().await;
		tokio::time::advance(PLAY_RESOLVE_TIMEOUT + Duration::from_millis(1)).await;
		for _ in 0..10 {
			if server_task.is_finished() {
				break;
			}
			tokio::task::yield_now().await;
		}

		if !server_task.is_finished() {
			client.abort();
			server_task.abort();
			panic!("play accept did not finish after resolve timeout");
		}
		server_task.await.unwrap();
		client.abort();
	}

	#[tokio::test]
	async fn accept_yields_publish_request() {
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();

		let client = tokio::spawn(async move {
			let stream = TcpStream::connect(addr).await.unwrap();
			run_client(stream, ClientMode::Publish).await;
		});

		let request = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.expect("server.accept timed out");

		assert_eq!(request.app(), "live");
		assert_eq!(request.stream_key(), "cam0");

		let Request::Publish(publish) = request else {
			panic!("expected a publish request");
		};
		publish.reject("test rejection").await.unwrap();
		client.abort();
	}

	/// An encoder reconnecting under the same key while its stale connection is still
	/// open restarts the broadcast at once: each connection is its own identity, so a
	/// fresh request reaches the reconnect, while the stale viewer stays on the old one
	/// until it leaves.
	#[tokio::test]
	async fn a_reconnect_replaces_the_stale_publish() {
		kio::clock::host_time(); // real RTMP over TCP
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let server_task = tokio::spawn(async move {
			loop {
				let request = server.accept().await;
				let Request::Publish(publish) = request else {
					panic!("expected a publish request");
				};
				let origin = origin.clone();
				tokio::spawn(async move {
					publish
						.accept(Import::new(&origin, moq_net::Path::from_static("live/cam0")))
						.await
				});
			}
		});

		let stale_client = tokio::spawn(async move {
			run_client(TcpStream::connect(addr).await.unwrap(), ClientMode::Publish).await;
		});
		let stale = consumer
			.follow("live/cam0", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut catalog = stale
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();

		let mut announced = consumer.routes();
		let fresh_client = tokio::spawn(async move {
			run_client(TcpStream::connect(addr).await.unwrap(), ClientMode::Publish).await;
		});
		kio::clock::timeout(Duration::from_secs(5), async {
			while !matches!(
				announced.next().await,
				Some(moq_net::origin::RouteEvent {
					kind: moq_net::origin::RouteKind::Restart,
					..
				})
			) {}
		})
		.await
		.expect("the reconnect restarts the broadcast");

		let stale_viewer = kio::clock::timeout(Duration::from_millis(200), async {
			loop {
				match catalog.recv_group().await {
					Ok(Some(_)) => continue,
					other => return other.map(|_| ()),
				}
			}
		})
		.await;
		assert!(stale_viewer.is_err(), "the stale viewer ended: {stale_viewer:?}");
		assert!(!stale_client.is_finished(), "the stale connection is still open");

		let fresh = consumer.request("live/cam0", None).await.unwrap();
		assert!(!fresh.is_clone(&stale), "viewers reach the reconnected publish");

		stale_client.abort();
		fresh_client.abort();
		server_task.abort();
	}

	/// The connect `_result` should advertise the enhanced-RTMP codecs we ingest
	/// plus our `capsEx` (multitrack), so an enhanced encoder knows what it may
	/// send. Drives a raw client through the handshake, sends `connect` (itself
	/// advertising `capsEx`), and deserializes the server's `_result` to read the
	/// command object (kodecs-rtmp's ClientSession discards those properties).
	#[tokio::test]
	async fn connect_result_advertises_capabilities() {
		use kodecs_rtmp::amf0::Value;
		use kodecs_rtmp::chunk_io::{ChunkDeserializer, ChunkSerializer};
		use kodecs_rtmp::messages::{Amf0Message, RtmpMessage};

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();

		// The server processes the connect while parked in accept() awaiting a
		// publish/play that never comes; abort it once we've read the _result.
		let server_task = tokio::spawn(async move {
			let _ = server.accept().await;
		});

		let mut stream = TcpStream::connect(addr).await.unwrap();

		// Client handshake.
		let remaining = client_handshake(&mut stream).await;
		let mut buffer = [0u8; 4096];

		// Send a `connect` advertising our own capsEx (multitrack).
		let connect = RtmpMessage::Amf0Command {
			command_name: "connect".to_string(),
			transaction_id: 1.0,
			command_object: Amf0Value::Object(HashMap::from([
				("app".to_string(), Amf0Value::Utf8String("live".to_string())),
				("capsEx".to_string(), Amf0Value::Number(CAPS_EX_MULTITRACK as f64)),
			])),
			additional_arguments: Vec::new(),
		};
		let payload = connect.into_message_payload(RtmpTimestamp::new(0), 0).unwrap();
		let packet = ChunkSerializer::new().serialize(&payload, false, false).unwrap();
		stream.write_all(&packet.bytes).await.unwrap();

		// Read inbound and pull out the `_result` command object. Track SetChunkSize
		// so the multi-chunk _result reassembles correctly.
		// The command object's AMF0 reads through the borrowed views, as the gateway's own
		// sessions do, so keep the whole `_result` payload.
		let mut deserializer = ChunkDeserializer::new();
		let mut pending = remaining;
		let result = 'outer: loop {
			let mut input: &[u8] = &pending;
			while let Some(payload) = deserializer.get_next_message(input).unwrap() {
				input = &[];
				if let Ok(RtmpMessage::SetChunkSize { size }) = payload.to_rtmp_message() {
					deserializer.set_max_chunk_size(size as usize).unwrap();
				}
				if let Ok(Some(Amf0Message::Command { name: "_result", .. })) = payload.amf0() {
					break 'outer payload;
				}
			}
			let n = kio::clock::timeout(Duration::from_secs(5), stream.read(&mut buffer))
				.await
				.expect("timed out awaiting connect _result")
				.unwrap();
			assert!(n > 0, "server closed before sending connect _result");
			pending = buffer[..n].to_vec();
		};

		let Ok(Some(Amf0Message::Command { object, .. })) = result.amf0() else {
			unreachable!("the loop broke on this command");
		};
		let Value::Object(properties) = object else {
			panic!("connect _result command object was not an AMF0 object");
		};
		let Some(Value::Object(video)) = properties.get("videoFourCcInfoMap") else {
			panic!("connect _result did not advertise videoFourCcInfoMap");
		};
		assert!(video.get("hvc1").is_some(), "expected hvc1 in videoFourCcInfoMap");
		assert!(video.get("av01").is_some(), "expected av01 in videoFourCcInfoMap");
		let Some(Value::Object(audio)) = properties.get("audioFourCcInfoMap") else {
			panic!("connect _result did not advertise audioFourCcInfoMap");
		};
		assert!(audio.get("Opus").is_some(), "expected Opus in audioFourCcInfoMap");

		// The server echoes its supported capsEx, including the multitrack bit.
		let Some(Value::Number(caps_ex)) = properties.get("capsEx") else {
			panic!("connect _result did not advertise capsEx");
		};
		assert_eq!(
			caps_ex as u32 & CAPS_EX_MULTITRACK,
			CAPS_EX_MULTITRACK,
			"connect _result should advertise the multitrack capsEx bit"
		);

		server_task.abort();
	}

	#[tokio::test]
	async fn accept_yields_play_request() {
		let mut server = Server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
		let addr = server.local_addr().unwrap();

		let client = tokio::spawn(async move {
			let stream = TcpStream::connect(addr).await.unwrap();
			run_client(stream, ClientMode::Play).await;
		});

		let request = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.expect("server.accept timed out");

		assert_eq!(request.app(), "live");
		assert_eq!(request.stream_key(), "cam0");

		let Request::Play(play) = request else {
			panic!("expected a play request");
		};
		play.reject("test rejection").await.unwrap();
		client.abort();
	}

	/// A throwaway self-signed server config for `localhost` plus a client connector that
	/// trusts anything. The cert is generated by the `moq-tokio` dev-dependency.
	fn tls_fixture() -> (std::sync::Arc<rustls::ServerConfig>, tokio_rustls::TlsConnector) {
		use std::sync::Arc;

		use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
		use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
		use rustls::{DigitallySignedStruct, SignatureScheme};

		// Accept any server cert: the tests use a throwaway self-signed cert.
		#[derive(Debug)]
		struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

		impl ServerCertVerifier for NoVerify {
			fn verify_server_cert(
				&self,
				_end_entity: &CertificateDer<'_>,
				_intermediates: &[CertificateDer<'_>],
				_server_name: &ServerName<'_>,
				_ocsp: &[u8],
				_now: UnixTime,
			) -> std::result::Result<ServerCertVerified, rustls::Error> {
				Ok(ServerCertVerified::assertion())
			}

			fn verify_tls12_signature(
				&self,
				message: &[u8],
				cert: &CertificateDer<'_>,
				dss: &DigitallySignedStruct,
			) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
				rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
			}

			fn verify_tls13_signature(
				&self,
				message: &[u8],
				cert: &CertificateDer<'_>,
				dss: &DigitallySignedStruct,
			) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
				rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
			}

			fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
				self.0.signature_verification_algorithms.supported_schemes()
			}
		}

		let provider = Arc::new(rind_rustls::default_provider());

		let mut tls = moq_tokio::tls::Listen::default();
		tls.generate = vec!["localhost".to_string()];
		let server_config = tls.server_config(vec![]).expect("build RTMPS server config");

		let client_config = rustls::ClientConfig::builder_with_provider(provider.clone())
			.with_safe_default_protocol_versions()
			.unwrap()
			.dangerous()
			.with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
			.with_no_client_auth();

		(server_config, tokio_rustls::TlsConnector::from(Arc::new(client_config)))
	}

	/// Publish over TLS: prove the server terminates RTMPS and yields an identical
	/// [`Request`].
	async fn rtmps_publish(server: &mut Server, connector: tokio_rustls::TlsConnector) {
		use rustls::pki_types::ServerName;

		let addr = server.local_addr().unwrap();
		let client = tokio::spawn(async move {
			let tcp = TcpStream::connect(addr).await.unwrap();
			let server_name = ServerName::try_from("localhost").unwrap();
			let stream = connector.connect(server_name, tcp).await.unwrap();
			run_client(stream, ClientMode::Publish).await;
		});

		let request = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.expect("server.accept timed out");

		assert_eq!(request.app(), "live");
		assert_eq!(request.stream_key(), "cam0");

		let Request::Publish(publish) = request else {
			panic!("expected a publish request");
		};
		publish.reject("test rejection").await.unwrap();
		client.abort();
	}

	/// By default a server with TLS terminates RTMPS and still serves a plaintext client on the
	/// same port.
	#[tokio::test]
	async fn rtmps_and_rtmp_share_one_port() {
		let (server_config, connector) = tls_fixture();

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap()
			.with_tls(Tls::Optional(server_config));
		let addr = server.local_addr().unwrap();

		rtmps_publish(&mut server, connector).await;

		let plain = tokio::spawn(async move {
			let stream = TcpStream::connect(addr).await.unwrap();
			run_client(stream, ClientMode::Play).await;
		});
		let request = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.expect("plaintext accept timed out");
		let Request::Play(play) = request else {
			panic!("expected a play request");
		};
		play.reject("test rejection").await.unwrap();
		plain.abort();
	}

	/// With plaintext turned off, a server refuses a plaintext client at its first byte,
	/// without waiting for the request timeout, and keeps serving RTMPS afterwards.
	#[tokio::test]
	async fn rtmps_required_refuses_plaintext() {
		let (server_config, connector) = tls_fixture();

		let mut server = Server::bind("127.0.0.1:0".parse().unwrap())
			.await
			.unwrap()
			.with_tls(Tls::Required(server_config));
		let addr = server.local_addr().unwrap();

		// The connection is handled inside `accept`, so drive it while the plaintext client
		// opens with an RTMP C0.
		let plain = tokio::spawn(async move {
			let mut stream = TcpStream::connect(addr).await.unwrap();
			stream.write_all(&[0x03]).await.unwrap();
			// A refusal closes the socket: EOF, or a reset when unread bytes were pending.
			// A served client would instead be sent the handshake S0/S1.
			let mut buf = [0u8; 1];
			matches!(stream.read(&mut buf).await, Ok(0) | Err(_))
		});

		// The refusal comes well inside REQUEST_TIMEOUT, so a client that stayed open
		// (a bug) fails the outer timeout rather than passing quietly.
		let refused = tokio::select! {
			refused = kio::clock::timeout(Duration::from_secs(5), plain) => refused,
			request = server.accept() => panic!("plaintext client yielded a request from {}", request.peer()),
		};
		assert!(refused.expect("plaintext client was not refused").unwrap());

		rtmps_publish(&mut server, connector).await;
	}

	/// `Publish::open` + `Import::open` + `Forward` let a caller fan out one RTMP publish to
	/// MoQ and a remote RTMP server with independent failure isolation: if the remote drops
	/// mid-stream, the incoming publish and MoQ broadcast finish cleanly.
	#[tokio::test(start_paused = true)]
	async fn open_publish_fans_out_with_isolated_forward_failure() {
		let origin = moq_tokio::origin::spawn();
		let consumer = origin.consume();
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let (dialed, remote) = tokio::io::duplex(64 * 1024);
		let remote = tokio::spawn(remote_ingest(remote, RemoteEnd::HangUp(2)));

		let edge = tokio::spawn(async move {
			let Request::Publish(publish) = Request::handshake(edge, "127.0.0.1:1935".parse().unwrap())
				.await
				.unwrap()
				.unwrap()
			else {
				panic!("expected publish");
			};
			let mut published = publish.open().await.unwrap();
			let mut importer = Import::new(&origin, moq_net::Path::new("live/cam0").unwrap())
				.open()
				.unwrap();
			let mut forward = Some(
				crate::Client::with_stream(dialed, &"rtmp://example.test/app".parse().unwrap())
					.await
					.unwrap()
					.forward("key?priority=1")
					.await
					.unwrap(),
			);

			let mut seen = Vec::new();
			let mut failed_after = None;
			while let Some(msg) = published.next().await.unwrap() {
				importer.push(&msg).unwrap();
				seen.push((msg.kind, msg.data.clone(), msg.timestamp));
				if let Some(fwd) = forward.as_mut() {
					fwd.send(&msg).await.unwrap();
					fwd.flush().await.unwrap();
					// The remote hangs up after its second message: wait until the forward sees
					// it, so every later message reaches the local import with the forward gone.
					if seen.len() == 2 {
						while fwd.read().await.is_ok() && fwd.flush().await.is_ok() {}
						forward.take().unwrap().close().await;
						failed_after = Some(seen.len());
					}
				}
			}
			assert!(published.unpublished(), "encoder unpublished cleanly");
			assert_eq!(failed_after, Some(2), "the remote hangup surfaced on the forward leg");
			assert!(
				seen.len() > 2,
				"the local import kept receiving after the forward failed"
			);
			importer.close().unwrap();
			seen
		});

		let caption = kodecs_rtmp::amf0::serialize(&vec![
			kodecs_rtmp::amf0::Amf0Value::Utf8String("onCaptionInfo".into()),
			kodecs_rtmp::amf0::Amf0Value::Object(
				[(
					"type".to_string(),
					kodecs_rtmp::amf0::Amf0Value::Utf8String("708".into()),
				)]
				.into(),
			),
		])
		.unwrap();
		let mut messages = one_keyframe();
		messages.insert(1, (MessageKind::Data, caption.into(), 0));
		messages.push((
			MessageKind::Audio,
			bytes::Bytes::from_static(&[0xaf, 0x00, 0x12, 0x10]),
			21,
		));

		let mut announced = consumer.announced();
		let ((), announce) = tokio::join!(
			publish_messages(encoder, messages.clone(), Leave::Unpublish),
			announced.next()
		);
		let Some(moq_net::announce::Event::Present(announce)) = announce else {
			panic!("expected broadcast announced: {announce:?}");
		};
		assert_eq!(announce.prefix.as_str(), "live/cam0");

		let remote = remote.await.unwrap();
		assert_eq!(remote.stream_key, "key?priority=1");
		assert_eq!(remote.messages.len(), 2);
		assert_eq!(edge.await.unwrap(), messages);
	}

	/// `Published::next` distinguishes an abrupt disconnect from a clean unpublish and
	/// enforces `PUBLISH_IDLE_TIMEOUT` on a silent publisher.
	#[tokio::test(start_paused = true)]
	async fn open_publish_detects_disconnect_and_idle_timeout() {
		// Abrupt disconnect after media -> Ok(None) with unpublished() == false.
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let edge = tokio::spawn(async move {
			let Request::Publish(publish) = Request::handshake(edge, "127.0.0.1:1935".parse().unwrap())
				.await
				.unwrap()
				.unwrap()
			else {
				panic!("expected publish");
			};
			let mut published = publish.open().await.unwrap();
			let mut count = 0;
			while published.next().await.unwrap().is_some() {
				count += 1;
			}
			(count, published.unpublished())
		});
		publish_messages(encoder, one_keyframe(), Leave::Hangup).await;
		let (count, unpublished) = edge.await.unwrap();
		assert_eq!(count, 2);
		assert!(!unpublished);

		// Silent publisher -> Err after PUBLISH_IDLE_TIMEOUT.
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let edge = tokio::spawn(async move {
			let Request::Publish(publish) = Request::handshake(edge, "127.0.0.1:1935".parse().unwrap())
				.await
				.unwrap()
				.unwrap()
			else {
				panic!("expected publish");
			};
			let mut published = publish.open().await.unwrap();
			let start = kio::clock::Instant::now();
			let err = published.next().await.unwrap_err();
			(start.elapsed(), err)
		});
		let stay = tokio::spawn(publish_messages(encoder, Vec::new(), Leave::Stay));
		let (elapsed, _err) = edge.await.unwrap();
		assert_eq!(elapsed, PUBLISH_IDLE_TIMEOUT);
		stay.abort();
	}

	/// A `Published` reading `messages` from an encoder at the other end of `stream`, with
	/// `work` already queued ahead of them.
	fn published<S: Stream>(stream: S, work: Vec<ServerSessionResult>) -> Published<S> {
		let (session, _) = ServerSession::new(ServerSessionConfig::new()).unwrap();
		Published {
			state: State::Live(Box::new(Live {
				stream,
				session,
				work: work.into(),
				reply: None,
				unflushed: false,
				ready: None,
				buffer: vec![0u8; READ_BUFFER].into_boxed_slice(),
				media_deadline: kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT),
			})),
			app: "live".into(),
			stream_key: "cam0".into(),
			tc_url: None,
			peer: "127.0.0.1:1935".parse().unwrap(),
		}
	}

	/// A `Published::next` cancelled while a control reply is half written resumes it on the
	/// next call, so the encoder receives every reply byte before the message queued behind it.
	#[tokio::test(start_paused = true)]
	async fn open_publish_next_resumes_a_cancelled_reply() {
		let reply: Vec<u8> = (0..100).collect();
		let audio = bytes::Bytes::from_static(&[0xaf, 0x01, 0x21]);
		let (edge, mut encoder) = tokio::io::duplex(16);
		let mut published = published(
			edge,
			vec![
				ServerSessionResult::OutboundResponse(kodecs_rtmp::chunk_io::Packet {
					bytes: reply.clone(),
					can_be_dropped: false,
				}),
				ServerSessionResult::RaisedEvent(ServerSessionEvent::AudioDataReceived {
					app_name: "live".into(),
					stream_key: "cam0".into(),
					data: audio.clone(),
					timestamp: RtmpTimestamp::new(7),
				}),
			],
		);

		// The encoder reads nothing yet, so the reply fills the 16-byte pipe and the call is dropped.
		assert!(
			kio::clock::timeout(Duration::from_secs(1), published.next())
				.await
				.is_err()
		);

		let reader = tokio::spawn(async move {
			let mut received = Vec::new();
			encoder.read_to_end(&mut received).await.unwrap();
			received
		});
		let message = published.next().await.unwrap().unwrap();
		assert_eq!(message, Message::new(MessageKind::Audio, audio, 7));
		drop(published);
		assert_eq!(reader.await.unwrap(), reply);
	}

	/// The idle deadline counts from when media arrives, not when the caller takes it: a
	/// caller that holds a message past the timeout still gets what was already received,
	/// then the idle error at once instead of a fresh timeout, and nothing after it.
	#[tokio::test(start_paused = true)]
	async fn open_publish_idles_from_receipt_not_delivery() {
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let stay = tokio::spawn(publish_messages(encoder, one_keyframe(), Leave::Stay));
		let Request::Publish(publish) = Request::handshake(edge, "127.0.0.1:1935".parse().unwrap())
			.await
			.unwrap()
			.unwrap()
		else {
			panic!("expected publish");
		};
		let mut published = publish.open().await.unwrap();
		assert!(published.next().await.unwrap().is_some());

		let held = PUBLISH_IDLE_TIMEOUT + Duration::from_secs(10);
		kio::clock::sleep(held).await;
		let start = kio::clock::Instant::now();
		assert!(
			published.next().await.unwrap().is_some(),
			"the received keyframe was lost"
		);
		assert!(published.next().await.is_err(), "a silent publisher was not idle");
		assert_eq!(start.elapsed(), Duration::ZERO);
		assert!(published.next().await.unwrap().is_none(), "an error was not terminal");
		stay.abort();
	}

	/// A caller that pauses past the idle deadline, such as while dialing a replacement
	/// target, still gets the media the client sent meanwhile instead of an idle error.
	#[tokio::test(start_paused = true)]
	async fn open_publish_reads_media_waiting_past_the_deadline() {
		let (encoder, edge) = tokio::io::duplex(64 * 1024);
		let stay = tokio::spawn(publish_messages(encoder, one_keyframe(), Leave::Stay));
		let Request::Publish(publish) = Request::handshake(edge, "127.0.0.1:1935".parse().unwrap())
			.await
			.unwrap()
			.unwrap()
		else {
			panic!("expected publish");
		};
		let mut published = publish.open().await.unwrap();
		kio::clock::sleep(PUBLISH_IDLE_TIMEOUT + Duration::from_secs(10)).await;
		assert!(
			published.next().await.unwrap().is_some(),
			"media waiting at the deadline was dropped"
		);
		assert!(published.next().await.unwrap().is_some());
		stay.abort();
	}
}
