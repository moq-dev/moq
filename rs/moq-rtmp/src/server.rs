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
//! RTMPS (RTMP over TLS): [`Config::tls`] set to [`Tls::Optional`] makes the
//! listener terminate TLS before the RTMP handshake for any client that opens with
//! a ClientHello, so `rtmps://` and `rtmp://` clients share one port with no other
//! change; [`Tls::Required`] refuses the plaintext ones.
//! If you'd rather own the transport (custom TLS, a non-TCP socket, a test
//! pipe), accept the connection and complete any handshake yourself, then hand
//! the established stream to [`Request::handshake`]; everything here is generic over
//! the [`Stream`] trait.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hang::catalog::{AudioCodec, AudioCodecKind, VideoCodecKind, VideoConfig};
use kodecs_rtmp::FourCcSupport;
use kodecs_rtmp::amf0::Amf0Value;
use kodecs_rtmp::server as rtmp;
use kodecs_rtmp::time::RtmpTimestamp;
use moq_mux::catalog::{CatalogFormat, Stream as CatalogStream};
use moq_mux::container::flv::{Export as FlvExport, Import as FlvImport};
use moq_mux::select;
use moq_net::origin;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

use crate::Result;
use crate::dial::{Forward, Message, MessageKind};
use crate::flv;
use crate::wire::{READ_BUFFER, Wire};
use rand::RngExt;

mod pending;
use pending::Pending;

/// How long a connection has to finish the handshake and issue its `publish` or
/// `play` before it is dropped. Bounds the lifetime (and socket / `pending` slot)
/// of a client that connects but never does either, so idle or half-open
/// connections can't accumulate without limit. With TLS this also covers the TLS
/// handshake.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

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

	/// What a client said it can play in its `connect`.
	fn advertised(connect: &rtmp::Connect) -> Self {
		Self::new(
			connect.caps_ex,
			connect.video_fourccs.clone(),
			connect.audio_fourccs.clone(),
		)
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

	/// A TLS connection (`rtmps://`): terminated by a [`Server`], or dialed with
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

/// How a [`Server`] listens.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Config {
	/// Whether to serve RTMPS (`rtmps://`) on the port. The default, [`Tls::Off`],
	/// serves plaintext only. Build the TLS config with `moq_tokio::tls::Listen::server_config`
	/// and an empty ALPN list (`vec![]`). Its resolver picks up reloaded certificate files
	/// and renewals from a configured ACME resolver on new connections.
	pub tls: Tls,
}

/// An RTMP server that yields each connection's pending request as a [`Request`].
///
/// Build it with [`bind`](Self::bind), then loop on [`accept`](Self::accept). The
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
	pending: Pending<Request<Conn>>,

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
	/// Bind an RTMP listener on `addr` (RTMP's well-known port is 1935), as `config` says.
	pub async fn bind(addr: SocketAddr, config: Config) -> Result<Self> {
		let (tls, plaintext) = match config.tls {
			Tls::Off => (None, true),
			Tls::Optional(config) => (Some(config.into()), true),
			Tls::Required(config) => (Some(config.into()), false),
		};
		let listener = TcpListener::from_std(kuic_sock::bind::tcp(addr)?)?;

		Ok(Self {
			listener,
			tls,
			plaintext,
			pending: Pending::new(),
			accept_delay: ACCEPT_RETRY_MIN,
			accept_retry: None,
		})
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
				Some(maybe) = self.pending.next(), if !self.pending.is_empty() => {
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
						self.pending.push(peer.ip(), async move {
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
								anyhow::Ok(accept_until_request(conn, peer, advertised_connect_properties()).await?)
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
						});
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
/// [`Server`] and [`Request::handshake_tcp`] apply this automatically. Call it yourself
/// before wrapping TCP for [`Request::handshake`]. The keepalive is the only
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
/// Yielded by [`Server::accept`], [`Request::handshake_tcp`], or [`Request::handshake`]
/// once the client issues its `publish` or `play` command. Inspect [`app`](Self::app) /
/// [`stream_key`](Self::stream_key), then [`reject`](Self::reject) or match to authorize
/// the right direction. Dropping it without accepting or rejecting closes the connection.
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

impl Request<TcpStream> {
	/// Run [`Self::handshake`] on a plaintext TCP connection from your own listener.
	///
	/// Calls [`configure_socket`] first to enable keepalive and `TCP_NODELAY`, just as
	/// [`Server`] does. As with [`Self::handshake`], the caller bounds the wait for a
	/// publish or play command after the handshake.
	pub async fn handshake_tcp(stream: TcpStream, peer: SocketAddr) -> Result<Option<Self>> {
		configure_socket(&stream, peer);
		Self::handshake(stream, peer).await
	}
}

impl<S: Stream> Request<S> {
	/// Run the RTMP handshake and connect exchange on an already-established byte
	/// stream, yielding the pending publish or play.
	///
	/// The bring-your-own-transport entry point: accept the connection (and, for
	/// `rtmps://`, complete the TLS handshake) yourself, then hand the stream here.
	/// For plain TCP use [`Request::handshake_tcp`]. For TLS over TCP call [`configure_socket`]
	/// before the TLS handshake. `peer` is the remote address, used for logging and [`Request::peer`].
	///
	/// Returns `Ok(None)` if the client disconnects before issuing `publish` or
	/// `play`, or withdraws it in the same read with no media or data in between. The handshake
	/// must finish in five seconds; wrap the call in [`kio::clock::timeout`] to also bound the
	/// wait for a publish or play request.
	pub async fn handshake(stream: S, peer: SocketAddr) -> Result<Option<Self>> {
		accept_until_request(stream, peer, advertised_connect_properties()).await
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

	/// Send `reason` to the client as the description of `NetStream.Publish.Denied`
	/// or `NetStream.Play.Failed`, then close the connection.
	pub async fn reject(self, reason: &str) -> Result<()> {
		match self {
			Self::Publish(publish) => publish.reject(reason).await,
			Self::Play(play) => play.reject(reason).await,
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
	wire: Wire<S>,
	request: rtmp::Publish,
	peer: SocketAddr,
}

/// How a failure of one leg of a [`Publish::forward`] affects the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Isolation {
	/// Either leg failing ends both, and a broadcast path the origin refuses rejects the
	/// client before the remote is dialed.
	#[default]
	Coupled,
	/// The local broadcast failing leaves the remote running: a refused path, a timestamp
	/// restart, or the broadcast closing. A failed broadcast ends at once and is not
	/// reopened. The remote failing still ends both.
	ProtectRemote,
}

/// How each leg of a [`Publish::forward`] ended.
///
/// A leg ended by the other's failure, or by the client's connection failing, reports that
/// same error. Use [`joined`](Self::joined) when either failing is a failure.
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

	/// `Ok` once both legs ended cleanly, otherwise the local failure, or the remote's when
	/// only it failed.
	pub fn joined(self) -> Result<()> {
		self.local.and(self.remote)
	}
}

impl<S: Stream> Publish<S> {
	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		trim_app(&self.request.connect().app)
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	///
	/// Conventionally a publish secret; an embedder can treat it as a token (e.g.
	/// a moq-auth JWT) to authenticate the publish.
	pub fn stream_key(&self) -> &str {
		self.request.stream_key()
	}

	/// The URL the client dialed (`rtmp://host/<app>`), as its `connect` reported
	/// it in `tcUrl`, or `None` when it sent none. The only place a plaintext RTMP
	/// session carries the hostname it was addressed to; RTMPS has the SNI too.
	pub fn tc_url(&self) -> Option<&str> {
		self.request.connect().tc_url.as_deref()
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
	/// since nothing is transcoded for it. AMF3 data messages are skipped. Returns how each
	/// leg ended.
	///
	/// `dial` opens the remote publish, typically [`Client::forward`](crate::Client::forward)
	/// bounded by the caller's own deadline. It runs while the client waits for its reply, so
	/// the client is told its publish succeeded only once the remote accepted it, and is
	/// rejected when `dial` fails. `dial` starts only once the broadcast path is reserved or
	/// refused, and a client that leaves first drops it unfinished, so a remote not yet asked to
	/// publish never is for a client already gone.
	///
	/// The remote failing, closing, or sending an error status closes the client's connection,
	/// and the client unpublishing or disconnecting does the same to the remote. `isolation`
	/// decides whether a failure of the import (a refused broadcast path, or a timestamp
	/// restart) ends the remote's leg too: under [`Isolation::Coupled`] a refused path rejects
	/// the client without polling `dial`, while under [`Isolation::ProtectRemote`] the publish
	/// is only relayed. The ingest's [`Stop`](moq_mux::Stop) ends both legs under either policy.
	///
	/// The client runs at the remote's pace, as it would dialing the remote itself: a remote
	/// slower than the client backpressures it, and one that takes no data for the media
	/// deadline ends both legs.
	pub async fn forward<R: Stream>(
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
			let early = &mut self.wire.early;
			let room = READ_BUFFER.saturating_sub(early.len());
			if room == 0 {
				return crate::Error::Session(format!(
					"client sent {} bytes before its publish was accepted",
					early.len()
				));
			}
			early.reserve(room);
			match (&mut self.wire.stream).take(room as u64).read_buf(early).await {
				Ok(0) => return crate::Error::Session("client left before its publish was accepted".into()),
				Ok(_) => {}
				Err(err) => return err.into(),
			}
		}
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

		let Self { mut wire, request, .. } = self;
		let mut client = match request.accept(wire.elapsed()) {
			Ok(client) => client,
			Err(err) => return local.failed(crate::wire::rtmp(err)),
		};

		let identity = local
			.publisher()
			.map(|publisher| tracing::field::display(publisher.route.identity()));
		tracing::info!(%peer, %path, identity, forward = forward.is_some(), "rtmp publish accepted");

		let result = pump(&mut wire, &mut client, &mut local, forward.as_mut(), peer, &ingest.stop).await;

		match result {
			// A clean end: serve the finished broadcast for the linger, so a subscriber that
			// arrives after the end still gets the tail. The encoder is done, so hang up first,
			// and unpublish at the remote as the encoder did here.
			Ok(End::Unpublished) => {
				drop(wire);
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
				drop(wire);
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
	pub async fn open(self) -> Result<Published<S>> {
		let (app, stream_key) = (self.app().to_string(), self.stream_key().to_string());
		let tc_url = self.tc_url().map(str::to_string);
		let Self {
			mut wire,
			request,
			peer,
		} = self;
		let mut client = request.accept(wire.elapsed()).map_err(crate::wire::rtmp)?;

		// Tell the client at once, not on the caller's first `next`.
		kio::clock::timeout(HANDSHAKE_TIMEOUT, wire.flush(client.io()))
			.await
			.map_err(|_| crate::Error::Session("timed out writing RTMP publish acceptance".into()))??;

		let mut live = Live {
			wire,
			client,
			messages: VecDeque::new(),
			media_deadline: kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT),
		};
		// What the client sent along with its request.
		live.poll()?;

		tracing::info!(%peer, "rtmp publish opened");

		Ok(Published {
			state: State::Live(Box::new(live)),
			app,
			stream_key,
			tc_url,
			peer,
		})
	}

	/// Reject the publish, sending `reason` back to the client as the
	/// `NetStream.Publish.Denied` description, then close the connection.
	pub async fn reject(mut self, reason: &str) -> Result<()> {
		let mut io = self
			.request
			.reject("NetStream.Publish.Denied", reason, self.wire.elapsed())
			.map_err(crate::wire::rtmp)?;
		self.wire.flush(&mut io).await?;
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
	wire: Wire<S>,
	client: rtmp::Publisher,
	/// What the last read carried, not yet taken by [`Published::next`].
	messages: VecDeque<rtmp::Message>,
	media_deadline: kio::clock::Instant,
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
	/// Decode everything read, returning whether any of it was audio, video, or the unpublish.
	///
	/// The idle deadline counts from here, when media arrives, not when the caller takes it.
	fn poll(&mut self) -> Result<bool> {
		let mut live = false;
		while let Some(message) = self
			.client
			.poll_message(self.wire.elapsed())
			.map_err(crate::wire::rtmp)?
		{
			match &message {
				rtmp::Message::Audio { .. } | rtmp::Message::Video { .. } => {
					self.media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
					live = true;
				}
				rtmp::Message::End => live = true,
				_ => {}
			}
			self.messages.push_back(message);
		}
		Ok(live)
	}

	async fn next(&mut self, peer: SocketAddr) -> Result<Next> {
		loop {
			// Replies go out ahead of what was read with them. A call cancelled here resumes them,
			// since the connection keeps what was not written.
			if self.wire.owes(self.client.io()) {
				let flushed = kio::clock::timeout_at(self.media_deadline, self.wire.flush(self.client.io())).await;
				// Best effort after an unpublish: the client is done, so a reply it never reads is
				// no failure.
				if !matches!(self.messages.front(), Some(rtmp::Message::End)) {
					flushed.map_err(|_| {
						crate::Error::Session("peer blocked RTMP control output before the media deadline".into())
					})??;
				}
			}
			match self.messages.pop_front() {
				Some(rtmp::Message::End) => return Ok(Next::Unpublished),
				Some(message) => match Message::received(message) {
					Some(message) => return Ok(Next::Message(message)),
					None => continue,
				},
				None => {}
			}

			let idle = || crate::Error::Session(format!("peer {peer} sent no RTMP media for {PUBLISH_IDLE_TIMEOUT:?}"));
			// Past the deadline, only input already waiting is read, and it must carry media
			// or the unpublish: a caller that paused past the deadline still gets what the
			// client sent meanwhile, but input without audio or video cannot hold it open.
			let expired = kio::clock::Instant::now() >= self.media_deadline;
			let connected = tokio::select! {
				biased;
				res = self.wire.read(self.client.io()) => res?,
				_ = kio::clock::sleep_until(self.media_deadline), if !expired => continue,
				_ = std::future::ready(()), if expired => return Err(idle()),
			};
			if !connected {
				return Ok(Next::Disconnected);
			}
			if !self.poll()? && expired {
				return Err(idle());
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
	wire: Wire<S>,
	request: rtmp::Play,
	peer: SocketAddr,
}

impl<S: Stream> Play<S> {
	/// The RTMP app name (the path component of `rtmp://host/<app>/<key>`).
	pub fn app(&self) -> &str {
		trim_app(&self.request.connect().app)
	}

	/// The RTMP stream key (the final component of `rtmp://host/<app>/<key>`).
	///
	/// As with a publish, an embedder can treat this as a token to authorize the
	/// viewer.
	pub fn stream_key(&self) -> &str {
		self.request.stream_key()
	}

	/// The URL the client dialed, as its `connect` reported it in `tcUrl`; see
	/// [`Publish::tc_url`].
	pub fn tc_url(&self) -> Option<&str> {
		self.request.connect().tc_url.as_deref()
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
		let capabilities = Capabilities::advertised(self.request.connect());
		// The player hears "stream not found" whatever the cause; the caller gets the cause.
		let mut following = match origin.follow(&path, None) {
			Ok(following) => following,
			Err(err) => {
				tracing::debug!(peer = %self.peer, %path, %err, "play broadcast unavailable");
				return self.refuse("stream not found", err.into()).await;
			}
		};
		// Wait for the broadcast before telling the client playback started, answering the
		// client meanwhile.
		let broadcast = tokio::select! {
			biased;
			res = viewer_left(&mut self.wire, &mut self.request) => {
				res?;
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
			res = viewer_left(&mut self.wire, &mut self.request) => {
				res?;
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
		let select = match play_selection(&catalog, &capabilities) {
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
		let mut export = crate::delayed(FlvExport::new(source, stream), delay).with_multitrack(capabilities.multitrack);

		// Resolve the catalog and codec headers before Play.Start, too. Otherwise a
		// broadcast that never produces a playable FLV header looks successful to the
		// viewer but never emits media.
		let first_chunk = tokio::select! {
			biased;
			res = viewer_left(&mut self.wire, &mut self.request) => {
				res?;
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
		let Self {
			mut wire,
			request,
			peer,
		} = self;
		let mut viewer = request.accept(wire.elapsed()).map_err(crate::wire::rtmp)?;
		wire.flush(viewer.io()).await?;

		tracing::info!(%peer, %path, "rtmp play accepted");

		let mut tags = flv::TagReader::new();
		send_flv_chunk(&mut viewer, &mut tags, first_chunk)?;

		let result = play_pump(&mut wire, viewer, &mut export, tags, peer).await;

		tracing::debug!(%peer, %path, "rtmp play ended");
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
		let mut io = self
			.request
			.reject("NetStream.Play.Failed", reason, self.wire.elapsed())
			.map_err(crate::wire::rtmp)?;
		self.wire.flush(&mut io).await?;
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
	/// How far behind the source each frame is released, and how late a stalled group may fall
	/// before it is skipped. `None`, the default, sizes it from the source: 500 ms past the
	/// largest `delay + jitter` its catalog declares, so one that arrives in bursts, such as HLS
	/// segments, goes out whole. Too short a delay for the source fails with
	/// [`EmptyTrack`](moq_mux::Error::EmptyTrack); zero releases available frames immediately
	/// without deadline drops.
	pub delay: Option<Duration>,
}

impl<'a> Export<'a> {
	/// Serve `broadcast` from `subscriber`, as far behind it as it needs.
	pub fn new(subscriber: &'a origin::Consumer, broadcast: impl Into<moq_net::Path>) -> Self {
		Self {
			subscriber,
			broadcast: broadcast.into(),
			delay: None,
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
	// The export leaves out what a live rendition replaced, so the client needn't play it.
	let mut catalog = catalog.clone();
	catalog.retain_current();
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
			.autoselected()
			.map(|(_, config)| config)
			.find(|config| !audio_playable(config))
	} else if catalog.audio.autoselected().any(|(_, config)| audio_playable(config)) {
		None
	} else {
		catalog.audio.autoselected().next().map(|(_, config)| config)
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
fn trim_app(app: &str) -> &str {
	app.strip_suffix('/').unwrap_or(app)
}

/// Serve one connection until its client asks to `publish` or `play` (or `None` if it disconnects
/// or withdraws it first), advertising `properties` in the connect `_result`.
async fn accept_until_request<S: Stream>(
	stream: S,
	peer: SocketAddr,
	properties: HashMap<String, Amf0Value>,
) -> Result<Option<Request<S>>> {
	let mut config = rtmp::Config::default();
	config.connect_properties = properties;
	let mut wire = Wire::new(stream);
	// Every connect is accepted; authorization happens at publish/play time.
	let mut server = kodecs_rtmp::Server::new(config, kio::clock::rng().random());
	let mut request = loop {
		server = match server.poll_request(wire.elapsed()) {
			rtmp::Step::Pending(server) => server,
			rtmp::Step::Request(request) => break request,
			rtmp::Step::Failed { error, .. } => return Err(crate::wire::rtmp(error)),
		};
		if !wire.exchange(server.io()).await? {
			return Ok(None);
		}
	};

	let connect = request.connect();
	let tc_url_host = connect
		.tc_url
		.as_deref()
		.and_then(|dialed| url::Url::parse(dialed).ok())
		.and_then(|dialed| dialed.host_str().map(str::to_owned));
	// `app` and `tcUrl` can carry the encoder's token (OBS's Server field takes a
	// full URL), so log only the dialed host; the embedder gets the rest through
	// `Request` and redacts what it logs.
	tracing::debug!(
		%peer,
		tc_url_host = ?tc_url_host,
		caps_ex = connect.caps_ex,
		client_multitrack = connect.caps_ex & CAPS_EX_MULTITRACK != 0,
		client_video_fourccs = connect.video_fourccs.fourccs.len(),
		client_audio_fourccs = connect.audio_fourccs.fourccs.len(),
		"rtmp connect"
	);

	// A request withdrawn in the read that made it is not handed out, unless media came between:
	// only an accepted publish reads past that.
	let withdrawn = match &mut request {
		rtmp::Request::Publish(publish) => publish.poll_closed(wire.elapsed()),
		rtmp::Request::Play(play) => play.poll_closed(wire.elapsed()),
	};
	if withdrawn.map_err(crate::wire::rtmp)? {
		return Ok(None);
	}
	Ok(Some(match request {
		rtmp::Request::Publish(request) => Request::Publish(Publish { wire, request, peer }),
		rtmp::Request::Play(request) => Request::Play(Play { wire, request, peer }),
	}))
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
	wire: &mut Wire<S>,
	client: &mut rtmp::Publisher,
	local: &mut Local,
	mut forward: Option<&mut Forward<R>>,
	peer: SocketAddr,
	stop: &moq_mux::Stop,
) -> anyhow::Result<End> {
	let mut media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
	loop {
		let mut finished = false;
		loop {
			let message = client.poll_message(wire.elapsed()).map_err(crate::wire::rtmp)?;
			// Writes to either peer share the media deadline, so neither can stall the other
			// past it by not reading.
			tokio::select! {
				biased;
				() = std::future::ready(()), if !wire.owes(client.io()) => {}
				() = stop.stopped() => return Ok(End::Stopped),
				result = kio::clock::timeout_at(media_deadline, wire.flush(client.io())) => {
					result
						.map_err(|_| anyhow::anyhow!("peer blocked RTMP control output before the media deadline"))??;
				}
			}
			let message = match message {
				Some(rtmp::Message::End) => {
					finished = true;
					break;
				}
				Some(message) => message,
				None => break,
			};
			let Some(message) = Message::received(message) else {
				continue;
			};
			// A timestamp restart ends the local leg; isolated malformed tags are skipped.
			match message.kind {
				MessageKind::Audio | MessageKind::Video => {
					media_deadline = kio::clock::Instant::now().saturating_add(PUBLISH_IDLE_TIMEOUT);
					let tag = match message.kind {
						MessageKind::Audio => flv::TAG_AUDIO,
						_ => flv::TAG_VIDEO,
					};
					local.push(tag, message.timestamp, &message.data)?;
				}
				// Only the rates in onMetaData are published; the FLV importer reads codec config
				// from the sequence headers. All of it is forwarded.
				MessageKind::Data => local.attempt(
					|publisher| {
						// Only dropped when there is no forward to relay it.
						if !publisher.describe(message.timestamp, &message.data)? && forward.is_none() {
							publisher.metadata.record();
						}
						anyhow::Ok(())
					},
					crate::Error::session,
				)?,
			}
			if let Some(forward) = forward.as_deref_mut() {
				tokio::select! {
					() = stop.stopped() => return Ok(End::Stopped),
					result = kio::clock::timeout_at(media_deadline, forward.send(&message)) => {
						result
							.map_err(|_| anyhow::anyhow!("remote blocked the RTMP forward before the media deadline"))??;
					}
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
		let connected = tokio::select! {
			() = stop.stopped() => return Ok(End::Stopped),
			res = wire.read(client.io()) => res?,
			// The remote's input: the batch flush at the top answers it.
			res = remote_read(forward.as_deref_mut()) => {
				res?;
				continue;
			}
			_ = kio::clock::sleep_until(media_deadline) => {
				anyhow::bail!("peer {peer} sent no RTMP media for {:?}", PUBLISH_IDLE_TIMEOUT);
			}
		};
		if !connected {
			tracing::debug!(%peer, "rtmp connection closed without unpublishing");
			return Ok(End::Disconnected);
		}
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
/// audio/video message; between chunks it services client input (acknowledgements,
/// pings, `deleteStream`) so a long playback stays healthy.
async fn play_pump<S: Stream, C: CatalogStream>(
	wire: &mut Wire<S>,
	mut viewer: rtmp::Player,
	export: &mut FlvExport<C>,
	mut tags: flv::TagReader,
	peer: SocketAddr,
) -> Result<()> {
	loop {
		if viewer.poll_closed(wire.elapsed()).map_err(crate::wire::rtmp)? {
			tracing::debug!(%peer, "viewer stopped playback");
			return Ok(());
		}
		// One FLV chunk at a time, so a slow viewer backpressures the export instead of
		// growing the queue.
		wire.flush(viewer.io()).await?;
		tokio::select! {
			chunk = export.next() => match chunk? {
				Some(bytes) => send_flv_chunk(&mut viewer, &mut tags, bytes)?,
				// Broadcast ended: tell the player and finish.
				None => {
					let mut io = viewer.finish(wire.elapsed()).map_err(crate::wire::rtmp)?;
					return Ok(wire.flush(&mut io).await?);
				}
			},
			connected = wire.read(viewer.io()) => {
				if !connected? {
					return Ok(());
				}
			}
		}
	}
}

/// Queue one FLV chunk as RTMP media messages.
fn send_flv_chunk(viewer: &mut rtmp::Player, tags: &mut flv::TagReader, bytes: bytes::Bytes) -> Result<()> {
	tags.push(&bytes);
	while let Some(tag) = tags.next().map_err(crate::Error::session)? {
		let ts = RtmpTimestamp::new(tag.timestamp);
		match tag.tag_type {
			flv::TAG_VIDEO => viewer.send_video(tag.body, ts),
			flv::TAG_AUDIO => viewer.send_audio(tag.body, ts),
			_ => continue,
		}
		.map_err(crate::wire::rtmp)?;
	}
	Ok(())
}

/// Answer a client waiting for its play to start, until it hangs up or stops.
///
/// A stop ends the wait at once, even behind a reply the viewer never reads. A viewer flooding
/// commands without reading the answers stalls on its own TCP window. Dropping this future when
/// the broadcast arrives loses nothing, since each await is cancel-safe.
async fn viewer_left<S: Stream>(wire: &mut Wire<S>, play: &mut rtmp::Play) -> Result<()> {
	loop {
		if play.poll_closed(wire.elapsed()).map_err(crate::wire::rtmp)? {
			return Ok(());
		}
		wire.flush(play.io()).await?;
		if !wire.read(play.io()).await? {
			return Ok(());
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
mod test;
